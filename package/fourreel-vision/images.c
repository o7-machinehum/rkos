#include "vision.h"
#include "detection.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PREVIEW_HEADER_BYTES (8 + 2 * 1024)
static uint8_t gray_bmp[BMP_BYTES], color_bmp[BMP_BYTES];
static uint8_t preview[PREVIEW_HEADER_BYTES + 3 * PIXELS];
static uint8_t depth_pgm[32 + PIXELS * 2];
static uint8_t levels[256];

static void put16(uint8_t *out, uint16_t value)
{
    out[0] = value & 255;
    out[1] = value >> 8;
}

static void put32(uint8_t *out, uint32_t value)
{
    put16(out, value & 65535);
    put16(out + 2, value >> 16);
}

static void init_bmp(uint8_t *out, unsigned width, unsigned height, int depth_palette)
{
    memset(out, 0, BMP_HEADER_BYTES);
    out[0] = 'B';
    out[1] = 'M';
    put32(out + 2, BMP_HEADER_BYTES + width * height);
    put32(out + 10, BMP_HEADER_BYTES);
    put32(out + 14, 40);
    put32(out + 18, width);
    put32(out + 22, height);
    put16(out + 26, 1);
    put16(out + 28, 8);
    put32(out + 34, width * height);
    put32(out + 46, 256);
    for (int i = 0; i < 256; ++i) {
        uint8_t *entry = out + 54 + i * 4;
        if (depth_palette && i) {
            entry[0] = 255 - i;
            entry[1] = 255 - abs(2 * i - 255);
            entry[2] = i;
        } else if (!depth_palette) {
            entry[0] = entry[1] = entry[2] = levels[i];
        }
    }
}

void images_init(void)
{
    /* Preview and YOLO inputs share the sensor black level and display gamma. */
    for (int i = SENSOR_BLACK_LEVEL + 1; i < 256; ++i) {
        double signal = (double)(i - SENSOR_BLACK_LEVEL) / (255 - SENSOR_BLACK_LEVEL);
        levels[i] = (uint8_t)(pow(signal, 0.45) * 255.0 + 0.5);
    }
    init_bmp(gray_bmp, DEPTH_W, DEPTH_H, 0);
    init_bmp(color_bmp, DEPTH_W, DEPTH_H, 1);
}

const uint8_t *gray_levels(void)
{
    return levels;
}

void init_focus_bmp(uint8_t *out)
{
    init_bmp(out, RAW_W, RAW_H, 0);
}

static const uint8_t *make_bmp(const uint8_t *image, int depth_palette)
{
    uint8_t *bmp = depth_palette ? color_bmp : gray_bmp;
    for (int y = 0; y < DEPTH_H; ++y)
        memcpy(bmp + BMP_HEADER_BYTES + y * DEPTH_W,
               image + (DEPTH_H - 1 - y) * DEPTH_W, DEPTH_W);
    return bmp;
}

static void make_preview(const struct Vision *state)
{
    /* Little-endian frame ID, width, height, two BMP palettes, then
     * contiguous top-down left, right and depth planes from one pair. */
    put32(preview, (uint32_t)state->frame);
    put16(preview + 4, DEPTH_W);
    put16(preview + 6, DEPTH_H);
    memcpy(preview + 8, gray_bmp + 54, 1024);
    memcpy(preview + 8 + 1024, color_bmp + 54, 1024);
    memcpy(preview + PREVIEW_HEADER_BYTES, state->latest, 2 * PIXELS);
    memcpy(preview + PREVIEW_HEADER_BYTES + 2 * PIXELS, state->depth_visual, PIXELS);
}

static const uint8_t *make_depth_pgm(const struct Vision *state, size_t *length)
{
    int header = snprintf((char *)depth_pgm, 32, "P5\n%d %d\n65535\n",
                          DEPTH_W, DEPTH_H);
    for (int i = 0; i < PIXELS; ++i) {
        uint16_t value = state->depth_mm[i];
        depth_pgm[header + i * 2] = value >> 8;
        depth_pgm[header + i * 2 + 1] = value & 255;
    }
    *length = header + PIXELS * 2;
    return depth_pgm;
}

static struct Reply stereo_image(const struct Vision *state, const struct VisionRequest *request)
{
    if (state->focus_mode)
        return reply_error(VISION_CONFLICT, "stereo depth capture is paused for focus");

    if (request->operation == VISION_DEPTH_PGM) {
        if (!state->frame || !state->calibration.valid)
            return reply_error(VISION_CONFLICT, "calibrated depth is not ready");
        size_t length;
        const uint8_t *pgm = make_depth_pgm(state, &length);
        return (struct Reply){VISION_OK, pgm, length};
    }
    if (!state->frame)
        return reply_error(VISION_UNAVAILABLE, "image not available yet");
    int depth = request->operation == VISION_DEPTH_BMP;
    const uint8_t *image = depth ? state->depth_visual : state->latest[request->right];
    return (struct Reply){VISION_OK, make_bmp(image, depth), BMP_BYTES};
}

struct Reply image_request(const struct Vision *state, const struct VisionRequest *request)
{
    size_t length;
    const uint8_t *image;
    switch (request->operation) {
    case VISION_PREVIEW:
        if ((!state->capture && !state->replay.file) || state->focus_mode || !state->frame)
            return reply_error(VISION_CONFLICT, "stereo preview is unavailable");
        make_preview(state);
        return (struct Reply){VISION_OK, preview, sizeof(preview)};
    case VISION_DETECTIONS:
        image = detection_preview(&length);
        return (struct Reply){VISION_OK, image, length};
    case VISION_FOCUS_BMP:
        if (!state->capture || !state->focus_mode || !state->frame || !state->focus_bmp)
            return reply_error(VISION_CONFLICT, "start focus capture and wait for an image");
        return (struct Reply){VISION_OK, state->focus_bmp, FOCUS_BMP_BYTES};
    case VISION_SNAPSHOT_BMP:
        if (!state->snapshot_valid[request->far_slot])
            return reply_error(VISION_UNAVAILABLE, "image not available yet");
        image = state->snapshots[request->far_slot][request->right];
        return (struct Reply){VISION_OK, make_bmp(image, 0), BMP_BYTES};
    case VISION_CAMERA_BMP:
    case VISION_DEPTH_BMP:
    case VISION_DEPTH_PGM:
        return stereo_image(state, request);
    default:
        return reply_error(VISION_INVALID, "unknown operation");
    }
}
