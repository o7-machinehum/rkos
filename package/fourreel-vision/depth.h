#ifndef FOURREEL_DEPTH_H
#define FOURREEL_DEPTH_H

#include <stddef.h>
#include <stdint.h>

#define DEPTH_W 160
#define DEPTH_H 100
#define MATCH_BLOCK 4
#define MATCH_COUNT ((DEPTH_W / MATCH_BLOCK) * (DEPTH_H / MATCH_BLOCK))
#define DEPTH_BLOCK 2
#define MAX_DISPARITY (DEPTH_W - MATCH_BLOCK)
/* The preview legend saturates at this parallax. Metric depth continues closer. */
#define DISPLAY_PARALLAX 96

/* Two-distance, approximate rectification; not a camera-intrinsic calibration. */
struct Calibration {
	double offset_px;       /* Disparity at infinite distance. */
	double scale_px_mm;     /* Signed: disparity = offset_px + scale_px_mm / distance_mm. */
	double vertical_px;     /* Right-image y minus left-image y. */
	int valid;
};

struct CalPoint {
	double lx, ly, rx, ry;
	double distance_mm;
};

struct PreviousMatch {
	int16_t disparity;
	uint8_t brightness;
	uint8_t remaining;
};

struct StereoState {
	int vertical_px;
	unsigned frames_until_check;
	int valid;
	struct PreviousMatch history[MATCH_COUNT];
};

/* Returns 0 on success, -1 with an explanation in error on invalid samples. */
int calibration_solve(const struct CalPoint *near, const struct CalPoint *far,
		      struct Calibration *out, char *error, size_t error_size);

/* visual: 0 invalid, 1 far/blue through 255 near/red.
 * depth_mm: 0 invalid/uncalibrated, otherwise approximate metric distance.
 * Pass a zeroed state for a new stream, or NULL to process a single pair.
 * Input frames are contiguous 8-bit grayscale. The function is not reentrant.
 */
void depth_compute(const uint8_t *left, const uint8_t *right,
		   const struct Calibration *cal, struct StereoState *state,
		   uint8_t *visual, uint16_t *depth_mm);

void stereo_sad_compute(const uint8_t *left, const uint8_t *right,
			const uint8_t *image_left, const uint8_t *image_right,
			int min_d, int max_d, int vertical,
			const struct Calibration *cal, struct StereoState *state,
			uint8_t *visual, uint16_t *depth_mm);
double stereo_sad_milliseconds(void);
unsigned stereo_sad_disparities(void);

#endif
