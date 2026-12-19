#include "vision.h"
#include "detection.h"

#include <string.h>

#if defined(__ARM_NEON) || defined(__ARM_NEON__)
#include <arm_neon.h>
#endif

static void unpack_scaled_raw10(uint8_t *destination, const uint8_t *source,
                                unsigned stride)
{
    /* Correct both sensors' horizontal mirroring while converting, before
     * preview, calibration and stereo matching. Keep vertical orientation. */
    for (unsigned y = 0; y < DEPTH_H; ++y) {
        const uint8_t *row = source + y * stride;
        for (unsigned x = 0; x < DEPTH_W; ++x) {
            unsigned sample = row[x * 2] | ((unsigned)row[x * 2 + 1] << 8);
            /* CIF returns sums of 64 RAW10 samples, not averaged RAW10.
             * Divide by 64, then discard the sensor's bottom two bits. */
            destination[y * DEPTH_W + DEPTH_W - 1 - x] = (uint8_t)(sample >> 8);
        }
    }
}

/* Only one CIF scaler is available. Downsample the second sensor in software. */
static void downsample_raw10(uint8_t *destination, const uint8_t *source,
                             unsigned stride)
{
    _Static_assert(RAW_W == DEPTH_W * 8 && RAW_H == DEPTH_H * 8,
                   "8x raw downsampling");
    for (int y = 0; y < DEPTH_H; ++y)
        for (int x = 0; x < DEPTH_W; x += 2) {
            unsigned even = 0, odd = 0;
            /* Match the scaler's Bayer-preserving 2x2 output: each sum
             * samples one parity of a 16x16 input tile, even for mono. */
            for (int dy = 0; dy < 8; ++dy) {
                int row = (y & ~1) * 8 + (y & 1) + dy * 2;
                const uint8_t *p = source + row * stride + x * 10;
                for (int group = 0; group < 4; ++group, p += 5) {
                    even += p[0] | ((p[1] & 3U) << 8);
                    odd += (p[1] >> 2) | ((p[2] & 15U) << 6);
                    even += (p[2] >> 4) | ((p[3] & 63U) << 4);
                    odd += (p[3] >> 6) | ((unsigned)p[4] << 2);
                }
            }
            destination[y * DEPTH_W + DEPTH_W - 1 - x] = even >> 8;
            destination[y * DEPTH_W + DEPTH_W - 2 - x] = odd >> 8;
        }
}

static void downsample_word_raw10(uint8_t *destination, const uint8_t *source,
                                  unsigned stride)
{
    for (int y = 0; y < DEPTH_H; ++y) {
        int first_row = (y & ~1) * 8 + (y & 1);
        for (int x = 0; x < DEPTH_W; x += 2) {
            unsigned even, odd;
#if defined(__ARM_NEON) || defined(__ARM_NEON__)
            uint16x8_t e = vdupq_n_u16(0), o = vdupq_n_u16(0);
            for (int dy = 0; dy < 8; ++dy) {
                const uint16_t *row = (const uint16_t *)(source + (first_row + dy * 2) * stride);
                uint16x8x2_t samples = vld2q_u16(row + x * 8);
                e = vaddq_u16(e, samples.val[0]);
                o = vaddq_u16(o, samples.val[1]);
            }
            uint64x2_t sums_e = vpaddlq_u32(vpaddlq_u16(e));
            uint64x2_t sums_o = vpaddlq_u32(vpaddlq_u16(o));
            even = vgetq_lane_u64(sums_e, 0) + vgetq_lane_u64(sums_e, 1);
            odd = vgetq_lane_u64(sums_o, 0) + vgetq_lane_u64(sums_o, 1);
#else
            even = odd = 0;
            for (int dy = 0; dy < 8; ++dy) {
                const uint16_t *row = (const uint16_t *)(source + (first_row + dy * 2) * stride) + x * 8;
                for (int dx = 0; dx < 16; dx += 2) {
                    even += row[dx];
                    odd += row[dx + 1];
                }
            }
#endif
            destination[y * DEPTH_W + DEPTH_W - 1 - x] = even >> 8;
            destination[y * DEPTH_W + DEPTH_W - 2 - x] = odd >> 8;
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
    for (unsigned y = 0; y < DEPTH_H; ++y)
        for (unsigned x = 0; x < DEPTH_W; ++x)
            state->latest[0][y * DEPTH_W + x] =
                state->focus_bmp[BMP_HEADER_BYTES + (RAW_H - 1 - (y * 8 + 4)) * RAW_W + x * 8 + 4];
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
    if (camera->scaled)
        unpack_scaled_raw10(camera->image, raw, camera->stride);
    else if (camera->word_raw)
        downsample_word_raw10(camera->image, raw, camera->stride);
    else
        downsample_raw10(camera->image, raw, camera->stride);

    if (index == LEFT_CAMERA && state->detection_enabled) {
        uint8_t *input = detection_next_frame(camera->last_frame_ms);
        if (input) {
            make_detection_frame(camera, raw, input);
            detection_submit(camera->last_frame_ms);
        }
    }
}
