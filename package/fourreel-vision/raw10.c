#include "vision.h"
#include "detection.h"

#include <string.h>

/* Both sensors are monochrome. Average a centered 4x4 patch at each output
 * pixel, keeping the same field of view and sampling phase on both sides. */
static unsigned center(unsigned pixel, unsigned input, unsigned output)
{
    return (2 * pixel + 1) * input / (2 * output);
}

static unsigned packed_pixel(const uint8_t *row, unsigned x)
{
    const uint8_t *p = row + x / 4 * 5 + x % 4;
    return ((p[0] | (unsigned)p[1] << 8) >> (2 * (x % 4))) & 1023;
}

static void downsample_raw10(const struct Camera *camera, const uint8_t *source, uint8_t *image)
{
    _Static_assert(RAW_W >= DEPTH_W * 4 && RAW_H >= DEPTH_H * 4, "4x4 sampling");
    for (unsigned y = 0; y < DEPTH_H; ++y) {
        unsigned top = center(y, RAW_H, DEPTH_H) - 2;
        for (unsigned x = 0; x < DEPTH_W; ++x) {
            unsigned left = center(x, RAW_W, DEPTH_W) - 2;
            unsigned sum = 0;
            for (unsigned dy = 0; dy < 4; ++dy) {
                const uint8_t *row = source + (top + dy) * camera->stride;
                if (camera->word_raw) {
                    const uint16_t *p = (const uint16_t *)row + left;
                    sum += p[0] + p[1] + p[2] + p[3];
                } else {
                    for (unsigned dx = 0; dx < 4; ++dx)
                        sum += packed_pixel(row, left + dx);
                }
            }
            image[y * DEPTH_W + DEPTH_W - 1 - x] = sum >> 6;
        }
    }
}

/* Write native pixels directly into the bottom-up BMP, mirroring as in depth mode. */
static void focus_unpack(struct Vision *state, const uint8_t *source,
                         unsigned stride, int word_raw)
{
    for (unsigned y = 0; y < RAW_H; ++y) {
        const uint8_t *p = source + y * stride;
        uint8_t *row = state->focus_bmp + BMP_HEADER_BYTES + (RAW_H - 1 - y) * RAW_W;
        if (word_raw) {
            const uint16_t *samples = (const uint16_t *)p;
            for (unsigned x = 0; x < RAW_W; ++x)
                row[RAW_W - 1 - x] = samples[x] >> 2;
            continue;
        }
        for (unsigned x = 0; x < RAW_W; x += 4, p += 5) {
            row[RAW_W - 1 - x] = (p[0] >> 2) | ((p[1] & 3U) << 6);
            row[RAW_W - 2 - x] = (p[1] >> 4) | ((p[2] & 15U) << 4);
            row[RAW_W - 3 - x] = (p[2] >> 6) | ((p[3] & 63U) << 2);
            row[RAW_W - 4 - x] = p[4];
        }
    }
    /* Reuse the small AE input arrays; in focus mode meter only the active
     * camera, rather than a stale image from the inactive sensor. */
    for (unsigned y = 0; y < DEPTH_H; ++y) {
        unsigned row = RAW_H - 1 - center(y, RAW_H, DEPTH_H);
        for (unsigned x = 0; x < DEPTH_W; ++x)
            state->latest[0][y * DEPTH_W + x] =
                state->focus_bmp[BMP_HEADER_BYTES + row * RAW_W + center(x, RAW_W, DEPTH_W)];
    }
    memcpy(state->latest[1], state->latest[0], PIXELS);
}

static unsigned packed_pair(const uint8_t *group)
{
    return ((group[0] >> 2) | ((group[1] & 3U) << 6)) +
           ((group[1] >> 4) | ((group[2] & 15U) << 4));
}

static void make_detection_frame(const struct Camera *camera, const uint8_t *raw, uint8_t *output)
{
    const uint8_t *levels = gray_levels();
    for (unsigned y = 0; y < DETECTION_HEIGHT; ++y) {
        const uint8_t *top = raw + y * 4 * camera->stride;
        const uint8_t *bottom = top + camera->stride;
        for (unsigned x = 0; x < DETECTION_WIDTH; ++x) {
            unsigned value;
            if (camera->word_raw) {
                const uint16_t *a = (const uint16_t *)top + x * 4;
                const uint16_t *b = (const uint16_t *)bottom + x * 4;
                value = (a[0] + a[1] + b[0] + b[1]) >> 4;
            } else {
                value = (packed_pair(top + x * 5) + packed_pair(bottom + x * 5)) >> 2;
            }
            output[y * DETECTION_WIDTH + DETECTION_WIDTH - 1 - x] = levels[value & 255];
        }
    }
}

void unpack_frame(struct Vision *state, int index, const uint8_t *raw)
{
    struct Camera *camera = &state->cameras[index];
    if (state->focus_mode) {
        focus_unpack(state, raw, camera->stride, camera->word_raw);
        return;
    }
    downsample_raw10(camera, raw, state->latest[index == LEFT_CAMERA ? 0 : 1]);

    if (index == LEFT_CAMERA && state->detection_enabled) {
        uint8_t *input = detection_next_frame(camera->last_frame_ms);
        if (input) {
            make_detection_frame(camera, raw, input);
            detection_submit(camera->last_frame_ms);
        }
    }
}
