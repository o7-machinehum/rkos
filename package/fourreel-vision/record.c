#define _POSIX_C_SOURCE 200809L
#include "vision.h"

#include <dirent.h>
#include <errno.h>
#include <inttypes.h>
#include <string.h>
#include <sys/statvfs.h>
#include <unistd.h>

#define TAKE_FILE "stereo-%u.y4m"

static uint8_t pair[DEPTH_H][2 * DEPTH_W];

unsigned latest_take(void)
{
    DIR *dir = opendir("/root");
    if (!dir)
        return 0;
    unsigned last = 0, id;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        int n = 0;
        if (sscanf(entry->d_name, TAKE_FILE "%n", &id, &n) == 1 && !entry->d_name[n] && id > last)
            last = id;
    }
    closedir(dir);
    return last;
}

/* Leave room on the SD root filesystem for the running system. */
static int space_available(void)
{
    struct statvfs fs;
    return statvfs("/root", &fs) == 0 && (uint64_t)fs.f_bavail * fs.f_frsize > 64 * 1024 * 1024;
}

/* Fixed width lets us replace the nominal playback rate when the take ends.
 * SLAM replay uses the sensor timestamp on each frame, including skipped pairs. */
static int header(FILE *file, unsigned milli_fps)
{
    return fprintf(file, "YUV4MPEG2 W%d H%d F%08u:1000 Ip A1:1 Cmono XCOLORRANGE=FULL\n",
                   2 * DEPTH_W, DEPTH_H, milli_fps);
}

struct Reply record_set(struct Vision *s, int enabled)
{
    const struct Reply ok = {VISION_OK, NULL, 0};
    if (enabled == (s->recording != NULL))
        return ok;
    if (!enabled) {
        FILE *file = s->recording;
        s->recording = NULL;
        int64_t elapsed = s->last_record_us - s->first_record_us;
        int failed = ferror(file);
        if (!failed && s->recorded_frames > 1 && elapsed > 0) {
            unsigned rate = (s->recorded_frames - 1) * 1000000000ULL / elapsed;
            failed = fseek(file, 0, SEEK_SET) || header(file, rate) < 0;
        }
        failed = failed || fflush(file) || fsync(fileno(file));
        if (fclose(file) || failed)
            return reply_error(VISION_IO_ERROR, "Could not finish recording");
        return ok;
    }
    if (!s->capture || s->focus_mode)
        return reply_error(VISION_CONFLICT, "Start depth capture before recording");
    if (!space_available())
        return reply_error(VISION_IO_ERROR, "Low SD card space");
    char path[64];
    do {
        snprintf(path, sizeof(path), "/root/" TAKE_FILE, ++s->take);
        s->recording = fopen(path, "wxe");
    } while (!s->recording && errno == EEXIST);
    if (!s->recording) {
        s->take = latest_take();
        return reply_error(VISION_IO_ERROR, "Could not create stereo recording");
    }
    s->recorded_frames = 0;
    s->error[0] = 0;
    if (header(s->recording, 30000) < 0)
        return record_set(s, 0);
    return ok;
}

void record_pair(struct Vision *s, int64_t timestamp_us)
{
    for (int y = 0; y < DEPTH_H; ++y) {
        memcpy(pair[y], s->latest[0] + y * DEPTH_W, DEPTH_W);
        memcpy(pair[y] + DEPTH_W, s->latest[1] + y * DEPTH_W, DEPTH_W);
    }
    if ((s->recorded_frames % 30 == 0 && !space_available()) ||
        fprintf(s->recording, "FRAME XUS=%" PRId64 " XID=%" PRIu64 "\n",
                timestamp_us, s->frame + 1) < 0 ||
        fwrite(pair, sizeof(pair), 1, s->recording) != 1) {
        record_set(s, 0);
        snprintf(s->error, sizeof(s->error), "Recording stopped. Check SD card space.");
        return;
    }
    if (!s->recorded_frames++)
        s->first_record_us = timestamp_us;
    s->last_record_us = timestamp_us;
}

static int64_t next_timestamp(FILE *file)
{
    char line[96];
    int64_t us;
    if (!fgets(line, sizeof(line), file))
        return feof(file) ? 0 : -1;
    return sscanf(line, "FRAME XUS=%" SCNd64, &us) == 1 && us > 0 ? us : -1;
}

struct Reply replay_set(struct Vision *s, int enabled)
{
    const struct Reply ok = {VISION_OK, NULL, 0};
    struct Replay *r = &s->replay;
    if (!enabled) {
        if (!r->file)
            return ok;
        fclose(r->file);
        int resume = r->capture;
        if (!r->slam)
            s->slam.state = VISION_SLAM_OFF;
        *r = (struct Replay){0};
        slam_reset(&s->slam);
        s->frame = 0;
        s->stereo = (struct StereoState){0};
        if (resume && capture_start(s) < 0)
            return reply_error(VISION_UNAVAILABLE, s->error);
        return ok;
    }
    if (s->recording || s->focus_mode || !s->calibration.valid)
        return reply_error(VISION_CONFLICT, "Stop recording and use calibrated stereo mode");
    char path[64], line[128];
    snprintf(path, sizeof(path), "/root/" TAKE_FILE, s->take);
    FILE *file = fopen(path, "re");
    if (!file)
        return reply_error(VISION_UNAVAILABLE, "Record a stereo take first");
    int w, h;
    int64_t first;
    if (!fgets(line, sizeof(line), file) || sscanf(line, "YUV4MPEG2 W%d H%d", &w, &h) != 2 ||
        w != 2 * DEPTH_W || h != DEPTH_H || (first = next_timestamp(file)) <= 0) {
        fclose(file);
        return reply_error(VISION_INVALID, "No stereo pairs in this take");
    }
    int resume = r->file ? r->capture : s->capture;
    int slam = r->file ? r->slam : s->slam.state != VISION_SLAM_OFF;
    if (r->file)
        fclose(r->file);
    capture_stop(s);
    s->error[0] = 0;
    s->slam.state = VISION_SLAM_INITIALIZING;
    slam_reset(&s->slam);
    *r = (struct Replay){.file = file, .capture = resume, .slam = slam, .first_map = s->slam.map_id,
                         .start_ms = monotonic_ms(), .first_us = first, .next_us = first};
    return ok;
}

/* Pace the preview by sensor time. If processing falls behind, run the next
 * pair immediately. Every recorded pair still reaches the live pipeline. */
int replay_step(struct Vision *s)
{
    struct Replay *r = &s->replay;
    int64_t wait = (r->next_us - r->first_us) / 1000 - (monotonic_ms() - r->start_ms);
    if (wait > 0)
        return wait > 250 ? 250 : (int)wait;
    if (fread(pair, sizeof(pair), 1, r->file) != 1)
        goto invalid;
    for (int y = 0; y < DEPTH_H; ++y) {
        memcpy(s->latest[0] + y * DEPTH_W, pair[y], DEPTH_W);
        memcpy(s->latest[1] + y * DEPTH_W, pair[y] + DEPTH_W, DEPTH_W);
    }
    int tracking = s->slam.state == VISION_SLAM_TRACKING;
    process_stereo(s, r->next_us);
    ++s->frame;
    r->tracked += s->slam.state == VISION_SLAM_TRACKING;
    r->losses += tracking && s->slam.state == VISION_SLAM_LOST;
    r->elapsed_ms = monotonic_ms() - r->start_ms;
    int64_t next = next_timestamp(r->file);
    if (next && next <= r->next_us)
        goto invalid;
    r->next_us = next;
    return 0;

invalid:
    r->next_us = 0;
    snprintf(s->error, sizeof(s->error), "Incomplete stereo recording at pair %" PRIu64, s->frame + 1);
    return 0;
}
