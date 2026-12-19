#define _POSIX_C_SOURCE 200809L
#include "vision.h"

#include <math.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define SETTINGS_DIR "/config"
#define DETECTION_FILE SETTINGS_DIR "/vision.json"
#define CALIBRATION_FILE SETTINGS_DIR "/4reel-web.calibration"

/* Keep the original 4REELCAL3 pixel units on NOR, including on recalibration. */
#define CAL_W 160
#define CAL_H 100
#define CAL_SCALE ((double)DEPTH_W / CAL_W)
_Static_assert(DEPTH_W * CAL_H == DEPTH_H * CAL_W, "calibration aspect ratio");

static int settings_mounted(void)
{
    struct stat settings, root;
    return stat(SETTINGS_DIR, &settings) == 0 && stat("/", &root) == 0 &&
           settings.st_dev != root.st_dev;
}

static int load_detection_enabled(void)
{
    FILE *input = fopen(DETECTION_FILE, "r");
    if (!input)
        return 0;
    /* The device writes the enable flag first, including in existing settings. */
    char value[6] = "";
    int parsed = fscanf(input, " { \"enabled\" : %5[a-z]", value);
    fclose(input);
    return parsed == 1 && !strcmp(value, "true");
}

/* Write beside the original so a failed update never replaces valid settings. */
static int save_file(const char *path, const char *temporary, const char *data)
{
    if (!settings_mounted())
        return -1;
    FILE *output = fopen(temporary, "w");
    if (!output)
        return -1;
    int failed = fputs(data, output) < 0 || fflush(output) != 0 || fsync(fileno(output)) != 0;
    if (fclose(output) != 0 || failed || rename(temporary, path) != 0) {
        unlink(temporary);
        return -1;
    }
    return 0;
}

int save_detection_enabled(int enabled)
{
    return save_file(DETECTION_FILE, DETECTION_FILE ".new",
                     enabled ? "{\"enabled\":true}\n" : "{\"enabled\":false}\n");
}

int save_calibration(const struct Calibration *cal)
{
    char data[160];
    int length = snprintf(data, sizeof(data), "4REELCAL3 %d %d %d %.17g %.17g %.17g 1\n",
                          CAL_W, CAL_H, cal->valid, cal->offset_px / CAL_SCALE,
                          cal->scale_px_mm / CAL_SCALE, cal->vertical_px / CAL_SCALE);
    if (length < 0 || (size_t)length >= sizeof(data))
        return -1;
    return save_file(CALIBRATION_FILE, CALIBRATION_FILE ".tmp", data);
}

static void load_calibration(struct Vision *state)
{
    FILE *input = fopen(CALIBRATION_FILE, "r");
    if (!input)
        return;
    struct Calibration calibration = {0};
    int width = 0, height = 0, valid = 0, swapped = 0;
    /* v3 coordinates include horizontal correction; reject mirrored v2 data. */
    if (fscanf(input, "4REELCAL3 %d %d %d %lf %lf %lf %d",
               &width, &height, &valid,
               &calibration.offset_px, &calibration.scale_px_mm,
               &calibration.vertical_px, &swapped) == 7 &&
        width == CAL_W && height == CAL_H &&
        /* Calibration from the old unchecked order needs new snapshots. */
        (valid == 0 || valid == 1) && swapped == 1 &&
        isfinite(calibration.offset_px) &&
        isfinite(calibration.scale_px_mm) &&
        isfinite(calibration.vertical_px) &&
        (!valid || calibration.scale_px_mm != 0)) {
        calibration.offset_px *= CAL_SCALE;
        calibration.scale_px_mm *= CAL_SCALE;
        calibration.vertical_px *= CAL_SCALE;
        calibration.valid = valid;
        state->calibration = calibration;
    }
    fclose(input);
}

void settings_load(struct Vision *state)
{
    load_calibration(state);
    state->detection_enabled = load_detection_enabled();
}
