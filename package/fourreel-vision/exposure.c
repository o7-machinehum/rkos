#include "vision.h"

#include <errno.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

#define AE_TARGET 128
#define AE_LOW 110
#define AE_HIGH 145
#define AE_CLIP_PERCENT 0.5
#define AE_DARK_CLIP_PERCENT 2.5
#define AE_MOTION_EXPOSURE 900
#define AE_INTERVAL_FRAMES 5

static int image_percentile(const uint8_t *image, unsigned percentile,
                            double *clipped_percent)
{
    uint32_t histogram[256] = {0};
    unsigned samples = 0;
    unsigned clipped = 0;

    for (unsigned y = DEPTH_H / 10; y < DEPTH_H * 9 / 10; y += 2) {
        for (unsigned x = DEPTH_W / 10; x < DEPTH_W * 9 / 10; x += 2) {
            uint8_t value = image[y * DEPTH_W + x];
            histogram[value]++;
            samples++;
            if (value >= 250)
                clipped++;
        }
    }

    unsigned threshold = (samples * percentile + 99) / 100;
    unsigned accumulated = 0;
    for (unsigned value = 0; value < 256; ++value) {
        accumulated += histogram[value];
        if (accumulated >= threshold) {
            *clipped_percent = 100.0 * clipped / samples;
            return (int)value;
        }
    }
    *clipped_percent = 0;
    return 255;
}

/* Prefer short exposures until gain reaches 128, then trade motion blur for less noise. */
static void exposure_gain_for_product(double product, int *exposure, int *gain)
{
    if (product <= AE_MOTION_EXPOSURE * VISION_MIN_GAIN) {
        *gain = VISION_MIN_GAIN;
        *exposure = (int)(product / *gain + 0.5);
    } else if (product <= AE_MOTION_EXPOSURE * 128.0) {
        *exposure = AE_MOTION_EXPOSURE;
        *gain = (int)(product / *exposure + 0.5);
    } else if (product <= VISION_MAX_EXPOSURE * 128.0) {
        *gain = 128;
        *exposure = (int)(product / *gain + 0.5);
    } else {
        *exposure = VISION_MAX_EXPOSURE;
        *gain = (int)(product / *exposure + 0.5);
    }
    if (*exposure < VISION_MIN_EXPOSURE)
        *exposure = VISION_MIN_EXPOSURE;
    if (*exposure > VISION_MAX_EXPOSURE)
        *exposure = VISION_MAX_EXPOSURE;
    if (*gain < VISION_MIN_GAIN)
        *gain = VISION_MIN_GAIN;
    if (*gain > VISION_MAX_GAIN)
        *gain = VISION_MAX_GAIN;
}

static double exposure_factor(int level, double clipped_percent, int focus)
{
    double factor = 1;
    if (level < AE_LOW || level > AE_HIGH)
        factor = (double)(AE_TARGET - SENSOR_BLACK_LEVEL) /
                 (level > SENSOR_BLACK_LEVEL ? level - SENSOR_BLACK_LEVEL : 1);
    if (focus)
        return fmax(0.5, fmin(2.0, factor));

    if (clipped_percent > 0) {
        /* A doorway can clip while the rest of the image is dark. The
         * fraction clipped can double after only a small exposure change.
         * Dampen the correction and hold near the limit to avoid hunting. */
        double shadow = fmax(0, fmin(1, (AE_LOW - level) /
                                     (double)(AE_LOW - SENSOR_BLACK_LEVEL)));
        double limit = AE_CLIP_PERCENT + shadow * (AE_DARK_CLIP_PERCENT - AE_CLIP_PERCENT);
        double ratio = clipped_percent / limit;
        double ceiling = ratio >= 0.8 && ratio <= 1.2 ? 1 : 1 + 0.12 * (1 - ratio);
        factor = fmin(factor, ceiling);
    }
    return fmax(0.8, fmin(1.25, factor));
}

void auto_exposure_update(struct Vision *state)
{
    double clipped[2];
    unsigned interval_frames = state->focus_mode ? 1 : AE_INTERVAL_FRAMES;
    int level;
    int exposure;
    int gain;

    if (!state->auto_exposure ||
        (state->ae_last_frame &&
         state->frame - state->ae_last_frame < interval_frames))
        return;
    state->ae_last_frame = state->frame;
    for (int i = 0; i < 2; ++i)
        state->ae_level[i] = image_percentile(state->latest[i], 75, &clipped[i]);
    state->ae_clipped_percent = clipped[0] > clipped[1] ? clipped[0] : clipped[1];
    level = state->ae_level[0] < state->ae_level[1] ?
        state->ae_level[0] : state->ae_level[1];

    double factor = exposure_factor(level, state->ae_clipped_percent, state->focus_mode);
    if (factor == 1)
        return;

    exposure_gain_for_product((double)state->exposure * state->gain * factor,
                              &exposure, &gain);
    if (exposure == state->exposure && gain == state->gain)
        return;
    if (apply_sensor_settings(exposure, gain) < 0) {
        int saved_errno = errno;
        apply_sensor_settings(state->exposure, state->gain);
        state->auto_exposure = 0;
        snprintf(state->error, sizeof(state->error),
                 "auto exposure disabled: %s", strerror(saved_errno));
        return;
    }
    state->exposure = exposure;
    state->gain = gain;
}
