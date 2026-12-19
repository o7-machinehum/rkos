#include "depth.h"

#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PIXELS (DEPTH_W * DEPTH_H)
#define SEARCH_NEAR_MM 75.0
#define SEARCH_FAR_MM 5000.0
#define SEARCH_MARGIN_PX 2
#define ALIGNMENT_LIMIT 12

static inline void consider_match(int disparity, int cost, int *best,
				  int *second, int *best_disparity)
{
	if (cost < *best) {
		*second = *best;
		*best = cost;
		*best_disparity = disparity;
	} else if (cost < *second) {
		*second = cost;
	}
}

static int invalid(char *error, size_t size, const char *message)
{
	if (error && size)
		snprintf(error, size, "%s", message);
	return -1;
}

static int point_valid(const struct CalPoint *p)
{
	return p && isfinite(p->lx) && isfinite(p->ly) &&
		isfinite(p->rx) && isfinite(p->ry) &&
		isfinite(p->distance_mm) && p->distance_mm > 0 &&
		p->lx >= 0 && p->lx < DEPTH_W &&
		p->rx >= 0 && p->rx < DEPTH_W &&
		p->ly >= 0 && p->ly < DEPTH_H &&
		p->ry >= 0 && p->ry < DEPTH_H;
}

int calibration_solve(const struct CalPoint *near, const struct CalPoint *far,
		      struct Calibration *out, char *error, size_t error_size)
{
	double near_d, far_d, scale, offset, vertical;

	if (out)
		out->valid = 0;
	if (!out || !point_valid(near) || !point_valid(far))
		return invalid(error, error_size, "Both points must be inside the stereo images and have positive finite distances.");
	if (near->distance_mm >= far->distance_mm)
		return invalid(error, error_size, "Near distance must be smaller than far distance.");

	near_d = near->lx - near->rx;
	far_d = far->lx - far->rx;
	if (fabs(near_d - far_d) <= 1.0)
		return invalid(error, error_size, "Near and far disparities must differ by more than one pixel; select matching features at distinct distances.");
	vertical = ((near->ry - near->ly) + (far->ry - far->ly)) * 0.5;
	if (fabs(vertical) > ALIGNMENT_LIMIT ||
	    fabs((near->ry - near->ly) - (far->ry - far->ly)) > 4.0)
		return invalid(error, error_size, "Vertical offsets disagree or exceed 12 pixels; align the stereo images first.");

	scale = (near_d - far_d) /
		(1.0 / near->distance_mm - 1.0 / far->distance_mm);
	offset = near_d - scale / near->distance_mm;
	if (!isfinite(scale) || !isfinite(offset) || scale == 0 ||
	    offset < -MAX_DISPARITY || offset > MAX_DISPARITY ||
	    near_d < -MAX_DISPARITY || near_d > MAX_DISPARITY ||
	    far_d < -MAX_DISPARITY || far_d > MAX_DISPARITY)
		return invalid(error, error_size, "Calibration implies a disparity outside the stereo overlap.");

	out->offset_px = offset;
	out->scale_px_mm = scale;
	out->vertical_px = vertical;
	out->valid = 1;
	if (error && error_size)
		error[0] = '\0';
	return 0;
}

static void update_alignment(const uint8_t *left, const uint8_t *right,
			     struct StereoState *alignment)
{
	enum { PATCH_STEP = 2, TILE = 8, REVERSE_SEARCH = 8, MAX_PATCH_COST = 540 };
	int score[2 * ALIGNMENT_LIMIT + 1] = {0};
	int samples = 0;

	/* Camera geometry stays fixed for the capture session. */
	if (alignment->valid)
		return;
	if (alignment->frames_until_check) {
		--alignment->frames_until_check;
		return;
	}
	alignment->frames_until_check = 15;
	/* Score each vertical shift by the best horizontal patch match at
	 * corners spread across the overlap. Clip outliers from occlusions. */
	for (int row = ALIGNMENT_LIMIT + 4; row + TILE + ALIGNMENT_LIMIT + PATCH_STEP <= DEPTH_H; row += 10) {
		for (int col = 42; col + TILE + REVERSE_SEARCH + PATCH_STEP <= DEPTH_W; col += 11) {
			int x = col, y = row, strongest = 11;
			for (int iy = row; iy < row + TILE; ++iy)
				for (int ix = col; ix < col + TILE; ++ix) {
					const uint8_t *p = &left[iy * DEPTH_W + ix];
					int gx = abs(p[PATCH_STEP] - p[-PATCH_STEP]);
					int gy = abs(p[PATCH_STEP * DEPTH_W] - p[-PATCH_STEP * DEPTH_W]);
					int strength = gx < gy ? gx : gy;
					if (strength > strongest) {
						strongest = strength;
						x = ix;
						y = iy;
					}
				}
			if (strongest < 12)
				continue;
			++samples;
			for (int dy = -ALIGNMENT_LIMIT; dy <= ALIGNMENT_LIMIT; ++dy) {
				int best = MAX_PATCH_COST;
				int last = x - PATCH_STEP < MAX_DISPARITY ? x - PATCH_STEP : MAX_DISPARITY;
				for (int d = -REVERSE_SEARCH; d <= last; ++d) {
					int cost = 0;
					for (int py = -PATCH_STEP; py <= PATCH_STEP; py += PATCH_STEP) {
						const uint8_t *a = left + (y + py) * DEPTH_W + x;
						const uint8_t *b = right + (y + py + dy) * DEPTH_W + x - d;
						cost += abs(a[-PATCH_STEP] - b[-PATCH_STEP]) +
							abs(a[0] - b[0]) + abs(a[PATCH_STEP] - b[PATCH_STEP]);
					}
					if (cost < best)
						best = cost;
				}
				score[dy + ALIGNMENT_LIMIT] += best;
			}
		}
	}
	int best = INT_MAX, second = INT_MAX, offset = 0;
	for (int dy = -ALIGNMENT_LIMIT; dy <= ALIGNMENT_LIMIT; ++dy)
		consider_match(dy, score[dy + ALIGNMENT_LIMIT], &best, &second, &offset);
	if (samples >= 8 && best < MAX_PATCH_COST * samples * 2 / 3 &&
	    second - best >= 10 * samples &&
	    best * 10 < second * 9) {
		alignment->vertical_px = offset;
		alignment->valid = 1;
	}
}

void depth_compute(const uint8_t *left, const uint8_t *right,
		   const struct Calibration *cal, struct StereoState *state,
		   uint8_t *visual,
		   uint16_t *depth_mm)
{
	int min_d = 0, max_d = MAX_DISPARITY, vertical = 0;

	memset(visual, 0, PIXELS);
	memset(depth_mm, 0, PIXELS * sizeof(*depth_mm));
	if (!cal->valid) {
		update_alignment(left, right, state);
		vertical = state->vertical_px;
	} else {
		vertical = (int)round(cal->vertical_px);
		/* Camera order determines the sign of scale, not physical distance. */
		double near_d = cal->offset_px + cal->scale_px_mm / SEARCH_NEAR_MM;
		double far_d = cal->offset_px + cal->scale_px_mm / SEARCH_FAR_MM;
		double lower = floor(fmin(near_d, far_d)) - SEARCH_MARGIN_PX;
		double upper = ceil(fmax(near_d, far_d)) + SEARCH_MARGIN_PX;
		if (!isfinite(lower) || !isfinite(upper))
			return;
		min_d = (int)fmax(-MAX_DISPARITY, fmin(MAX_DISPARITY, lower));
		max_d = (int)fmax(-MAX_DISPARITY, fmin(MAX_DISPARITY, upper));
	}

	stereo_sad_compute(left, right, min_d, max_d, vertical, cal, visual, depth_mm);
}
