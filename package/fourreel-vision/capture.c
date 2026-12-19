#define _POSIX_C_SOURCE 200809L
#include "vision.h"
#include "detection.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/rkcif-config.h>
#include <linux/videodev2.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define FOCUS_INTERVAL_MS 250
#define MAX_PAIR_DELTA_US 20000
#define HISTORY_TIMEOUT_MS 100

static int xioctl(int fd, unsigned long request, void *arg)
{
    int result;
    do {
        result = ioctl(fd, request, arg);
    } while (result < 0 && errno == EINTR);
    return result;
}

int64_t monotonic_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static int64_t monotonic_us(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000;
}

static void timing_sample(struct TimingMetric *metric, double milliseconds)
{
    if (!metric->samples)
        metric->ms = milliseconds;
    else
        metric->ms += (milliseconds - metric->ms) / 8.0;
    metric->samples++;
}

static void fps_sample(double *fps, uint64_t *samples, int64_t *last_us,
                       int64_t timestamp_us)
{
    if (*last_us && timestamp_us > *last_us) {
        double current = 1000000.0 / (timestamp_us - *last_us);
        if (!*samples)
            *fps = current;
        else
            *fps += (current - *fps) / 8.0;
        (*samples)++;
    }
    *last_us = timestamp_us;
}

static void camera_close(struct Camera *camera)
{
    if (camera->fd >= 0 && camera->streaming) {
        enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        xioctl(camera->fd, VIDIOC_STREAMOFF, &type);
    }
    for (unsigned i = 0; i < MAX_BUFFERS; ++i) {
        if (camera->buffers[i].data) {
            munmap(camera->buffers[i].data, camera->buffers[i].length);
            camera->buffers[i].data = NULL;
            camera->buffers[i].length = 0;
        }
    }
    if (camera->fd >= 0)
        close(camera->fd);
    camera->fd = -1;
    camera->streaming = 0;
    camera->buffer_count = 0;
    camera->fresh = 0;
    camera->unpack_ms = 0;
}

/* These CIF nodes expose a single plane through the multi-plane V4L2 API. */
static struct v4l2_buffer camera_buffer(unsigned index, struct v4l2_plane *plane)
{
    return (struct v4l2_buffer){
        .type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
        .memory = V4L2_MEMORY_MMAP,
        .index = index,
        .m.planes = plane,
        .length = 1,
    };
}

static int camera_queue(struct Camera *camera, unsigned index)
{
    struct v4l2_plane plane = {0};
    struct v4l2_buffer buffer = camera_buffer(index, &plane);
    return xioctl(camera->fd, VIDIOC_QBUF, &buffer);
}

static int check_capabilities(int fd)
{
    struct v4l2_capability capability = {0};
    if (xioctl(fd, VIDIOC_QUERYCAP, &capability) < 0)
        return -1;
    unsigned caps = capability.capabilities & V4L2_CAP_DEVICE_CAPS ?
                    capability.device_caps : capability.capabilities;
    if ((caps & V4L2_CAP_STREAMING) && (caps & V4L2_CAP_VIDEO_CAPTURE_MPLANE))
        return 0;
    errno = ENOTSUP;
    return -1;
}

static int configure_format(struct Camera *camera, int scaled)
{
    unsigned width = scaled ? DEPTH_W : RAW_W;
    unsigned height = scaled ? DEPTH_H : RAW_H;
    camera->scaled = scaled;
    camera->height = height;
    /* A driver without word-aligned RAW10 support falls back to packed pixels. */
    int mode = CSI_LVDS_MEM_WORD_LOW_ALIGN;
    camera->word_raw = !scaled && xioctl(camera->fd, RKCIF_CMD_SET_CSI_MEMORY_MODE, &mode) == 0;

    struct v4l2_format format = {.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE};
    struct v4l2_pix_format_mplane *pixels = &format.fmt.pix_mp;
    pixels->width = width;
    pixels->height = height;
    pixels->pixelformat = V4L2_PIX_FMT_Y10;
    pixels->field = V4L2_FIELD_NONE;
    pixels->num_planes = 1;
    if (xioctl(camera->fd, VIDIOC_S_FMT, &format) < 0)
        return -1;

    unsigned minimum_stride = scaled || camera->word_raw ? width * 2 : width * 5 / 4;
    camera->stride = pixels->plane_fmt[0].bytesperline;
    if (pixels->width != width || pixels->height != height ||
        pixels->pixelformat != V4L2_PIX_FMT_Y10 || pixels->num_planes != 1 ||
        camera->stride < minimum_stride ||
        pixels->plane_fmt[0].sizeimage < (uint64_t)camera->stride * height) {
        errno = EINVAL;
        return -1;
    }
    return 0;
}

static int map_buffers(struct Camera *camera)
{
    struct v4l2_requestbuffers request = {
        .count = 3,
        .type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
        .memory = V4L2_MEMORY_MMAP,
    };
    if (xioctl(camera->fd, VIDIOC_REQBUFS, &request) < 0)
        return -1;
    if (request.count < 3 || request.count > MAX_BUFFERS) {
        errno = ENOMEM;
        return -1;
    }
    camera->buffer_count = request.count;
    for (unsigned i = 0; i < camera->buffer_count; ++i) {
        struct v4l2_plane plane = {0};
        struct v4l2_buffer buffer = camera_buffer(i, &plane);
        if (xioctl(camera->fd, VIDIOC_QUERYBUF, &buffer) < 0)
            return -1;
        void *mapping = mmap(NULL, plane.length, PROT_READ | PROT_WRITE,
                             MAP_SHARED, camera->fd, plane.m.mem_offset);
        if (mapping == MAP_FAILED)
            return -1;
        camera->buffers[i] = (struct CameraBuffer){mapping, plane.length};
        if (camera_queue(camera, i) < 0)
            return -1;
    }
    return 0;
}

static int camera_open(struct Camera *camera, const char *path, int scaled)
{
    camera->fd = open(path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (camera->fd < 0)
        return -1;
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    if (check_capabilities(camera->fd) < 0 || configure_format(camera, scaled) < 0 ||
        map_buffers(camera) < 0 || xioctl(camera->fd, VIDIOC_STREAMON, &type) < 0)
        return -1; /* capture_start unwinds both cameras, including partial mappings. */
    camera->streaming = 1;
    return 0;
}

static int find_camera_nodes(char paths[2][32], int full_resolution)
{
    const char *names[2] = {
        full_resolution ? "stream_cif_mipi_id0" : "rkcif_scale_ch0",
        "stream_cif_mipi_id0",
    };
    const char *buses[2] = {
        "platform:rkcif-mipi-lvds",
        "platform:rkcif-mipi-lvds1",
    };

    paths[0][0] = paths[1][0] = 0;
    for (int number = 0; number < 128; ++number) {
        char sysfs[64];
        char name[64] = {0};
        char device[32];
        struct v4l2_capability capability = {0};

        snprintf(sysfs, sizeof(sysfs),
                 "/sys/class/video4linux/video%d/name", number);
        FILE *input = fopen(sysfs, "r");
        if (!input)
            continue;
        int read_name = fgets(name, sizeof(name), input) != NULL;
        fclose(input);
        if (!read_name)
            continue;
        name[strcspn(name, "\r\n")] = 0;

        if (strcmp(name, names[0]) && strcmp(name, names[1]))
            continue;
        snprintf(device, sizeof(device), "/dev/video%d", number);
        int fd = open(device, O_RDWR | O_NONBLOCK);
        if (fd < 0)
            continue;
        int queried = xioctl(fd, VIDIOC_QUERYCAP, &capability);
        int saved_errno = errno;
        close(fd);
        errno = saved_errno;
        for (int target = 0; target < 2; ++target)
            if (queried == 0 && !strcmp(name, names[target]) &&
                !strcmp((const char *)capability.bus_info, buses[target]))
                snprintf(paths[target], 32, "%s", device);
    }
    if (!paths[0][0] || !paths[1][0]) {
        errno = ENODEV;
        return -1;
    }
    return 0;
}

static int set_sensor_control(const char *path, unsigned id, int value)
{
    int fd = open(path, O_RDWR);
    if (fd < 0)
        return -1;
    struct v4l2_control control = {.id = id, .value = value};
    int result = xioctl(fd, VIDIOC_S_CTRL, &control);
    int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return result;
}

int apply_sensor_settings(int exposure, int gain)
{
    const char *paths[2] = {"/dev/v4l-subdev2", "/dev/v4l-subdev5"};
    for (int i = 0; i < 2; ++i) {
        if (set_sensor_control(paths[i], V4L2_CID_EXPOSURE, exposure) < 0 ||
            set_sensor_control(paths[i], V4L2_CID_ANALOGUE_GAIN, gain) < 0)
            return -1;
    }
    return 0;
}

void capture_stop(struct Vision *state)
{
    camera_close(&state->cameras[0]);
    camera_close(&state->cameras[1]);
    free(state->focus_bmp);
    state->focus_bmp = NULL;
    state->capture = 0;
    state->frame = 0;
    detection_stop();
    state->stereo = (struct StereoState){0};
    state->last_pair_ms = 0;
    state->ae_last_frame = 0;
    state->diagnostics.raw_fps[0] = state->diagnostics.raw_fps[1] = 0;
    state->diagnostics.output_fps = 0;
    state->diagnostics.last_raw_timestamp_us[0] = 0;
    state->diagnostics.last_raw_timestamp_us[1] = 0;
    state->diagnostics.last_output_us = 0;
}

int capture_start(struct Vision *state)
{
    char paths[2][32];

    if (state->capture)
        return 0;
    if (find_camera_nodes(paths, state->focus_mode) < 0 ||
        apply_sensor_settings(state->exposure, state->gain) < 0)
        goto fail;
    if (state->focus_mode) {
        int index = state->focus_side ? RIGHT_CAMERA : LEFT_CAMERA;
        state->focus_bmp = malloc(FOCUS_BMP_BYTES);
        if (!state->focus_bmp)
            goto fail;
        init_focus_bmp(state->focus_bmp);
        if (camera_open(&state->cameras[index], paths[index], 0) < 0)
            goto fail;
    } else if (camera_open(&state->cameras[0], paths[0], 1) < 0 ||
               camera_open(&state->cameras[1], paths[1], 0) < 0) {
        goto fail;
    }
    state->cameras[0].fresh = state->cameras[1].fresh = 0;
    state->cameras[0].last_frame_ms = state->cameras[1].last_frame_ms = monotonic_ms();
    state->diagnostics = (struct Diagnostics){0};
    state->capture = 1;
    state->error[0] = 0;
    return 0;

fail:
    snprintf(state->error, sizeof(state->error), "camera start failed: %s", strerror(errno));
    capture_stop(state);
    return -1;
}

static void finish_frame(struct Vision *state, int64_t start_us, double unpack_ms)
{
    struct Diagnostics *d = &state->diagnostics;
    state->frame++;
    int64_t ae_start_us = monotonic_us();
    auto_exposure_update(state);
    int64_t completed_us = monotonic_us();
    timing_sample(&d->auto_exposure, (completed_us - ae_start_us) / 1000.0);
    timing_sample(&d->unpack_work, unpack_ms);
    timing_sample(&d->process, unpack_ms + (completed_us - start_us) / 1000.0);
    fps_sample(&d->output_fps, &d->output_fps_samples, &d->last_output_us, completed_us);
}

static void pair_if_ready(struct Vision *state)
{
    struct Camera *a = &state->cameras[0];
    struct Camera *b = &state->cameras[1];
    if (!a->fresh || !b->fresh)
        return;
    int64_t delta = a->timestamp_us - b->timestamp_us;
    if (llabs(delta) > MAX_PAIR_DELTA_US) {
        /* Keep the newer frame until its free-running partner catches up. */
        int older = delta < 0 ? 0 : 1;
        state->cameras[older].fresh = 0;
        state->cameras[older].unpack_ms = 0;
        state->diagnostics.sync_dropped[older]++;
        return;
    }
    double unpack_ms = a->unpack_ms + b->unpack_ms;
    a->fresh = b->fresh = 0;
    a->unpack_ms = b->unpack_ms = 0;
    int64_t now = monotonic_ms();
    int64_t process_start_us = monotonic_us();
    const struct Camera *left = &state->cameras[LEFT_CAMERA];
    const struct Camera *right = &state->cameras[RIGHT_CAMERA];
    memcpy(state->latest[0], left->image, PIXELS);
    memcpy(state->latest[1], right->image, PIXELS);
    int64_t depth_start_us = monotonic_us();
    if (now - state->last_pair_ms > HISTORY_TIMEOUT_MS)
        memset(state->stereo.history, 0, sizeof(state->stereo.history));
    depth_compute(state->latest[0], state->latest[1], &state->calibration, &state->stereo,
                  state->depth_visual, state->depth_mm);
    timing_sample(&state->diagnostics.depth,
                  (monotonic_us() - depth_start_us) / 1000.0);
    state->pair_delta_ms = fabs((double)delta) / 1000.0;
    state->last_pair_ms = now;
    finish_frame(state, process_start_us, unpack_ms);
}

static int requeue(struct Vision *state, struct Camera *camera, unsigned index)
{
    if (camera_queue(camera, index) == 0)
        return 0;
    snprintf(state->error, sizeof(state->error), "camera queue failed: %s", strerror(errno));
    return -1;
}

static int process_buffer(struct Vision *state, int index, const struct v4l2_buffer *buffer)
{
    struct Camera *camera = &state->cameras[index];
    struct Diagnostics *d = &state->diagnostics;
    if (buffer->index >= camera->buffer_count) {
        snprintf(state->error, sizeof(state->error), "invalid camera frame");
        return -1;
    }
    int64_t timestamp_us = (int64_t)buffer->timestamp.tv_sec * 1000000 + buffer->timestamp.tv_usec;
    d->raw_frames[index]++;
    fps_sample(&d->raw_fps[index], &d->raw_fps_samples[index],
               &d->last_raw_timestamp_us[index], timestamp_us);
    if (buffer->flags & V4L2_BUF_FLAG_ERROR)
        return requeue(state, camera, buffer->index);

    const struct CameraBuffer *frame = &camera->buffers[buffer->index];
    size_t bytes = buffer->m.planes[0].bytesused;
    if (bytes < (size_t)camera->stride * camera->height || bytes > frame->length) {
        snprintf(state->error, sizeof(state->error), "short camera frame");
        return -1;
    }
    camera->last_frame_ms = monotonic_ms();
    if (state->focus_mode && state->last_pair_ms &&
        camera->last_frame_ms - state->last_pair_ms < FOCUS_INTERVAL_MS) {
        d->skipped_frames[index]++;
        return requeue(state, camera, buffer->index);
    }

    int64_t start_us = monotonic_us();
    unpack_frame(state, index, frame->data);
    camera->unpack_ms = (monotonic_us() - start_us) / 1000.0;
    timing_sample(&d->unpack[index], camera->unpack_ms);
    d->decoded_frames[index]++;
    camera->timestamp_us = timestamp_us;
    camera->fresh = 1;

    /* Return the DMA buffer before doing depth or sensor control work. */
    if (requeue(state, camera, buffer->index) < 0)
        return -1;
    if (state->focus_mode) {
        state->last_pair_ms = monotonic_ms();
        finish_frame(state, monotonic_us(), camera->unpack_ms);
    } else {
        pair_if_ready(state);
    }
    return 0;
}

void camera_drain(struct Vision *state, int index)
{
    struct Camera *camera = &state->cameras[index];
    /* Limit each turn so busy cameras cannot starve commands or the other sensor. */
    for (unsigned i = 0; i < camera->buffer_count; ++i) {
        struct v4l2_plane plane = {0};
        struct v4l2_buffer buffer = camera_buffer(0, &plane);
        if (xioctl(camera->fd, VIDIOC_DQBUF, &buffer) < 0) {
            if (errno == EAGAIN)
                return;
            snprintf(state->error, sizeof(state->error), "camera dequeue failed: %s",
                     strerror(errno));
            capture_stop(state);
            return;
        }
        if (process_buffer(state, index, &buffer) < 0) {
            capture_stop(state);
            return;
        }
    }
}
