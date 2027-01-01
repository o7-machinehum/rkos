#ifndef FOURREEL_VISION_H
#define FOURREEL_VISION_H

#include "protocol.h"
#include <stdio.h>

#define RAW_W VISION_RAW_W
#define RAW_H VISION_RAW_H
#define BMP_HEADER_BYTES 1078
#define PIXELS (DEPTH_W * DEPTH_H)
#define MAX_BUFFERS 4
#define BMP_BYTES (BMP_HEADER_BYTES + PIXELS)
#define FOCUS_BMP_BYTES (BMP_HEADER_BYTES + RAW_W * RAW_H)
/* Sensor indices in physical left/right order. */
#define LEFT_CAMERA 1
#define RIGHT_CAMERA 0
#define SENSOR_BLACK_LEVEL 16

struct CameraBuffer {
    void *data;
    size_t length;
};

struct Camera {
    int fd;
    int streaming;
    unsigned buffer_count;
    unsigned stride;
    int word_raw;
    struct CameraBuffer buffers[MAX_BUFFERS];
    int pending; /* Dequeued buffer index, or -1. */
    int64_t timestamp_us;
    int64_t last_frame_ms;
};

struct TimingMetric {
    double ms;
    uint64_t samples;
};

struct Diagnostics {
    uint64_t raw_frames[2];
    uint64_t decoded_frames[2];
    uint64_t skipped_frames[2];
    uint64_t sync_dropped[2];
    int64_t last_raw_timestamp_us[2];
    int64_t last_output_us;
    double raw_fps[2];
    double output_fps;
    uint64_t raw_fps_samples[2];
    uint64_t output_fps_samples;
    struct TimingMetric unpack[2];
    struct TimingMetric unpack_work;
    struct TimingMetric depth;
    struct TimingMetric auto_exposure;
    struct TimingMetric process;
};

struct Replay {
    FILE *file;
    int capture, slam;
    int64_t start_ms, first_us, next_us;
    unsigned tracked, losses, first_map, elapsed_ms;
};

/* Only the capture loop mutates the cameras, measurements and frame buffers. */
struct Vision {
    struct Camera cameras[2];
    uint8_t latest[2][PIXELS];
    uint8_t snapshots[2][2][PIXELS];
    int snapshot_valid[2];
    uint8_t depth_visual[PIXELS];
    uint16_t depth_mm[PIXELS];
    struct Calibration calibration;
    struct StereoState stereo;
    struct VisionSlam slam;
    struct Replay replay;
    FILE *recording;
    unsigned take, recorded_frames;
    int64_t first_record_us, last_record_us;
    uint64_t frame;
    int64_t last_focus_ms;
    double pair_delta_ms;
    int capture;
    int focus_mode;
    int focus_side;
    uint8_t *focus_bmp;
    int detection_enabled;
    int exposure;
    int gain;
    int auto_exposure;
    int ae_level[2];
    double ae_clipped_percent;
    uint64_t ae_last_frame;
    char error[128];
    struct Diagnostics diagnostics;
};

int64_t monotonic_ms(void);
int capture_start(struct Vision *state);
void capture_stop(struct Vision *state);
void camera_drain(struct Vision *state, int index);
int apply_sensor_settings(int exposure, int gain);
void unpack_frame(struct Vision *state, int index, const uint8_t *raw);
void auto_exposure_update(struct Vision *state);

void settings_load(struct Vision *state);
int save_vision_settings(int detection, int slam);
int save_calibration(const struct Calibration *calibration);

void accelerometer_start(void);
void accelerometer_stop(void);
int cached_accelerometer(double values[3]);

void images_init(void);
void init_focus_bmp(uint8_t *out);
const uint8_t *gray_levels(void);

/* Borrowed payloads remain valid until the next camera update or command. */
struct Reply {
    uint32_t result;
    const void *data;
    size_t length;
};

struct Reply reply_error(uint32_t result, const char *message);
struct Reply record_set(struct Vision *state, int enabled);
void record_pair(struct Vision *state, int64_t timestamp_us);
unsigned latest_take(void);
struct Reply replay_set(struct Vision *state, int enabled);
int replay_step(struct Vision *state);
void process_stereo(struct Vision *state, int64_t timestamp_us);
void slam_pause(struct VisionSlam *slam);
void slam_reset(struct VisionSlam *slam);
void slam_update(struct Vision *state, int64_t timestamp_us);
struct Reply slam_map(const struct VisionSlam *slam);
struct Reply image_request(const struct Vision *state, const struct VisionRequest *request);
struct Reply run_command(struct Vision *state, const struct VisionRequest *request);

#endif
