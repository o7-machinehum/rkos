#include "vision.h"
#include "detection.h"

#include <math.h>
#include <stdio.h>
#include <string.h>

static const struct Reply ok = {VISION_OK, NULL, 0};

struct Reply reply_error(uint32_t result, const char *message)
{
    return (struct Reply){result, message, strlen(message)};
}

static double measured(struct TimingMetric metric)
{
    return metric.samples ? metric.ms : NAN;
}

static void diagnostics(const struct Vision *state, struct VisionStatus *out)
{
    const struct Diagnostics *d = &state->diagnostics;
    const int sensors[] = {LEFT_CAMERA, RIGHT_CAMERA};
    for (int side = 0; side < 2; ++side) {
        int index = sensors[side];
        out->raw[side] = d->raw_frames[index];
        out->decoded[side] = d->decoded_frames[index];
        out->skipped[side] = d->skipped_frames[index];
        out->sync_dropped[side] = d->sync_dropped[index];
        out->raw_fps[side] = d->raw_fps_samples[index] ? d->raw_fps[index] : NAN;
        out->unpack_ms[side] = measured(d->unpack[index]);
    }
    out->output_fps = d->output_fps_samples ? d->output_fps : NAN;
    out->unpack_work_ms = measured(d->unpack_work);
    out->depth_ms = measured(d->depth);
    out->ae_ms = measured(d->auto_exposure);
    out->process_ms = measured(d->process);
    out->sad_ms = state->focus_mode ? 0 : stereo_sad_milliseconds();
    out->sad_passes = state->focus_mode ? 0 : stereo_sad_disparities();
}

static struct Reply status_reply(const struct Vision *state)
{
    static struct VisionStatus status;
    status = (struct VisionStatus){
        .frame = state->frame,
        .capture = state->capture,
        .focus = state->focus_mode,
        .right = state->focus_side,
        .word_raw = state->cameras[0].word_raw && state->cameras[1].word_raw,
        .pair_delta_ms = state->frame && !state->focus_mode ? state->pair_delta_ms : -1,
        .detection_enabled = state->detection_enabled,
        .detection_failed = detection_failed(),
        .exposure = state->exposure,
        .gain = state->gain,
        .auto_exposure = state->auto_exposure,
        .ae_level = {state->ae_level[0], state->ae_level[1]},
        .ae_clipped_percent = state->ae_clipped_percent,
        .calibrated = state->calibration.valid,
        .offset_px = state->calibration.offset_px,
        .scale_px_mm = state->calibration.scale_px_mm,
        .vertical_px = state->calibration.vertical_px,
        .auto_vertical_px = state->stereo.valid && !state->calibration.valid ?
                            state->stereo.vertical_px : NAN,
    };
    status.accel_valid = cached_accelerometer(status.accel) == 0;
    snprintf((char *)status.error, sizeof(status.error), "%s", state->error);
    diagnostics(state, &status);
    return (struct Reply){VISION_OK, &status, sizeof(status)};
}

static struct Reply set_capture(struct Vision *state, const struct VisionRequest *request)
{
    if (!request->enabled) {
        capture_stop(state);
        return ok;
    }
    int side = request->focus && request->right;
    if (state->focus_mode != request->focus || state->focus_side != side)
        capture_stop(state);
    state->focus_mode = request->focus;
    state->focus_side = side;
    if (capture_start(state) < 0)
        return reply_error(VISION_UNAVAILABLE, state->error);
    return ok;
}

static struct Reply set_detection(struct Vision *state, int enabled)
{
    int start_capture = enabled && !state->capture && !state->focus_mode;
    if (start_capture && capture_start(state) < 0)
        return reply_error(VISION_UNAVAILABLE, state->error);
    if (enabled == state->detection_enabled)
        return ok;
    if (save_detection_enabled(enabled) < 0) {
        if (start_capture)
            capture_stop(state);
        return reply_error(VISION_IO_ERROR, "could not save detection setting");
    }
    state->detection_enabled = enabled;
    if (!enabled)
        detection_stop();
    return ok;
}

static struct Reply set_controls(struct Vision *state, const struct VisionRequest *request)
{
    if (request->exposure < VISION_MIN_EXPOSURE || request->exposure > VISION_MAX_EXPOSURE ||
        request->gain < VISION_MIN_GAIN || request->gain > VISION_MAX_GAIN)
        return reply_error(VISION_INVALID, "invalid exposure, gain, or auto exposure");

    if (state->capture && apply_sensor_settings(request->exposure, request->gain) < 0) {
        apply_sensor_settings(state->exposure, state->gain);
        return reply_error(VISION_UNAVAILABLE, "could not set sensor controls");
    }
    state->exposure = request->exposure;
    state->gain = request->gain;
    state->auto_exposure = request->auto_exposure;
    state->ae_last_frame = 0;
    return ok;
}

static struct Reply take_snapshot(struct Vision *state, int slot)
{
    if (state->focus_mode)
        return reply_error(VISION_CONFLICT, "start stereo depth capture before taking calibration snapshots");
    if (!state->capture || !state->frame)
        return reply_error(VISION_UNAVAILABLE, "start capture and wait for a stereo pair");
    memcpy(state->snapshots[slot], state->latest, sizeof(state->latest));
    state->snapshot_valid[slot] = 1;
    return ok;
}

static struct Reply calibrate(struct Vision *state, const struct VisionRequest *request)
{
    if (!state->snapshot_valid[0] || !state->snapshot_valid[1])
        return reply_error(VISION_INVALID, "take both near and far snapshots first");

    static char error[160];
    struct Calibration calibration;
    if (calibration_solve(&request->near_point, &request->far_point, &calibration,
                          error, sizeof(error)) < 0)
        return reply_error(VISION_INVALID, error);
    if (save_calibration(&calibration) < 0)
        return reply_error(VISION_IO_ERROR, "could not save calibration");

    /* Discard matches from the previous calibration before recomputing depth. */
    state->calibration = calibration;
    state->stereo = (struct StereoState){0};
    if (state->frame && !state->focus_mode)
        depth_compute(state->latest[0], state->latest[1], &state->calibration, &state->stereo,
                      state->depth_visual, state->depth_mm);
    return ok;
}

struct Reply run_command(struct Vision *state, const struct VisionRequest *request)
{
    if (request->version != VISION_VERSION)
        return reply_error(VISION_INVALID, "unsupported protocol version");
    /* Other local clients can bypass the dashboard's validation. */
    if ((unsigned)request->enabled > 1 || (unsigned)request->focus > 1 ||
        (unsigned)request->right > 1 || (unsigned)request->far_slot > 1 ||
        (unsigned)request->auto_exposure > 1)
        return reply_error(VISION_INVALID, "invalid flag or image index");

    switch (request->operation) {
    case VISION_STATUS:
        return status_reply(state);
    case VISION_CAPTURE:
        return set_capture(state, request);
    case VISION_DETECTION:
        return set_detection(state, request->enabled);
    case VISION_SETTINGS:
        return set_controls(state, request);
    case VISION_SNAPSHOT:
        return take_snapshot(state, request->far_slot);
    case VISION_CALIBRATE:
        return calibrate(state, request);
    default:
        return image_request(state, request);
    }
}
