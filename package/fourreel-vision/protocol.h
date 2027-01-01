#ifndef FOURREEL_PROTOCOL_H
#define FOURREEL_PROTOCOL_H

#include <stdint.h>
#include "depth.h"

/* Local SOCK_STREAM connection: one request, one reply header, then length bytes.
 * Both services ship together. Regenerate the Rust bindings after layout changes. */
#define VISION_SOCKET "/run/4reel-vision.sock"
#define VISION_MAX_PAYLOAD 1048576

#define VISION_STATUS 1
#define VISION_PREVIEW 2
#define VISION_DETECTIONS 3
#define VISION_FOCUS_BMP 4
#define VISION_CAMERA_BMP 5
#define VISION_DEPTH_BMP 6
#define VISION_DEPTH_PGM 7
#define VISION_SNAPSHOT_BMP 8
#define VISION_CAPTURE 9
#define VISION_DETECTION 10
#define VISION_SETTINGS 11
#define VISION_SNAPSHOT 12
#define VISION_CALIBRATE 13
#define VISION_SLAM 14
#define VISION_SLAM_RESET 15
#define VISION_SLAM_MAP 16
#define VISION_RECORD 17
#define VISION_REPLAY 18

#define VISION_SLAM_OFF 0
#define VISION_SLAM_INITIALIZING 1
#define VISION_SLAM_TRACKING 2
#define VISION_SLAM_LOST 3

/* The sensor shows alternating-row artifacts near its nominal 3652-line limit. */
#define VISION_MIN_EXPOSURE 4
#define VISION_MAX_EXPOSURE 3500
#define VISION_MIN_GAIN 16
#define VISION_MAX_GAIN 248

struct VisionRequest {
    uint32_t operation;
    int32_t enabled;
    int32_t focus;
    int32_t right;
    int32_t far_slot;
    int32_t exposure;
    int32_t gain;
    int32_t auto_exposure;
    struct CalPoint near_point;
    struct CalPoint far_point;
};

/* Successful controls return no payload. Errors carry a UTF-8 description. */
#define VISION_OK 0
#define VISION_INVALID 1
#define VISION_CONFLICT 2
#define VISION_UNAVAILABLE 3
#define VISION_IO_ERROR 4

struct VisionReply {
    uint32_t result;
    uint32_t length;
};

/* The pose takes a point from the left camera into this map's first keyframe.
 * Only TRACKING has a current pose. Coordinates are right, down, forward. */
struct VisionSlam {
    uint64_t timestamp_us;
    float position_m[3];
    float orientation_xyzw[4];
    float error_px;
    float processing_ms;
    uint32_t state;
    uint16_t inliers;
    uint16_t stereo_inliers;
    uint16_t keyframes;
    uint16_t landmarks;
    uint32_t loops;
    uint32_t relocalizations;
    uint32_t revision;
    uint32_t map_id;
};

/* Followed by camera centres, landmarks and surface points, each float[3] in metres. */
struct VisionMap {
    uint32_t revision;
    uint32_t keyframes;
    uint32_t landmarks;
    uint32_t surface;
    uint32_t map_id;
};

/* Counters use physical left/right order. NaN marks an unsampled metric. */
struct VisionStatus {
    uint64_t frame;
    struct VisionSlam slam;
    uint64_t raw[2];
    uint64_t decoded[2];
    uint64_t skipped[2];
    uint64_t sync_dropped[2];
    double raw_fps[2];
    double output_fps;
    double unpack_ms[2];
    double unpack_work_ms;
    double depth_ms;
    double ae_ms;
    double process_ms;
    double sad_ms;
    double pair_delta_ms;
    double ae_clipped_percent;
    double offset_px;
    double scale_px_mm;
    double vertical_px;
    double auto_vertical_px;
    double accel[3];
    uint32_t sad_passes;
    int32_t capture;
    int32_t focus;
    int32_t right;
    int32_t word_raw;
    int32_t detection_enabled;
    int32_t detection_failed;
    int32_t exposure;
    int32_t gain;
    int32_t auto_exposure;
    int32_t ae_level[2];
    int32_t calibrated;
    int32_t accel_valid;
    uint32_t recording;
    uint32_t recorded_frames;
    uint32_t take;
    uint32_t replay;
    uint32_t tracked;
    uint32_t losses;
    uint32_t maps;
    uint32_t replay_ms;
    uint8_t error[128];
};

#define VISION_RAW_W 1280
#define VISION_RAW_H 800

#endif
