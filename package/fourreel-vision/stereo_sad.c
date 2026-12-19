#define _POSIX_C_SOURCE 200809L
#include "depth.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifdef __ARM_FEATURE_SIMD32
#include <arm_acle.h>
#endif

#define BLOCK MATCH_BLOCK
#define COLS (DEPTH_W / BLOCK)
#define ROWS (DEPTH_H / BLOCK)
#define COUNT MATCH_COUNT
#define INVALID_COST 4095

_Static_assert(DEPTH_W % BLOCK == 0 && DEPTH_H % BLOCK == 0, "SAD block alignment");
_Static_assert(BLOCK == 4 && DEPTH_BLOCK == 2, "2x2 refinement of packed 4x4 matches");

/* A left block has at most DEPTH_W - BLOCK + 1 right origins, even
 * when the calibrated search spans both signs of disparity. */
struct Costs {
    int16_t first, last;
    uint16_t raw[MAX_DISPARITY + 1];
    uint16_t path[MAX_DISPARITY + 1];
};

static struct Costs block_grid[COUNT];
static double search_ms;
static unsigned disparities;

double stereo_sad_milliseconds(void) { return search_ms; }
unsigned stereo_sad_disparities(void) { return disparities; }

static double now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec * 1000.0 + now.tv_nsec / 1000000.0;
}

static void block_costs(const uint8_t *left, const uint8_t *right,
                        int first, int last, int min_d, uint16_t *cost)
{
#ifdef __ARM_FEATURE_SIMD32
    /* One packed SAD instruction per row. memcpy permits unaligned right
     * pixels and lets ARMv7 load the four bytes as a single word. */
    uint32_t a[BLOCK];
    for (int y = 0; y < BLOCK; ++y)
        memcpy(&a[y], left + y * DEPTH_W, BLOCK);
#endif
    for (int d = first; d <= last; ++d) {
        unsigned sum = 0;
        for (int y = 0; y < BLOCK; ++y) {
            const uint8_t *b = right + y * DEPTH_W - d;
#ifdef __ARM_FEATURE_SIMD32
            uint32_t row;
            memcpy(&row, b, BLOCK);
            sum = __usada8(a[y], row, sum);
#else
            for (int x = 0; x < BLOCK; ++x)
                sum += abs(left[y * DEPTH_W + x] - b[x]);
#endif
        }
        cost[d - min_d] = sum;
    }
}

/* Check only accepted blocks, using the exact right patch even when its
 * origin falls between grid points. Reversing the views negates disparity. */
static int reverse_match(const uint8_t *left_row, const uint8_t *right_row,
                         int x, int disparity, int min_d, int max_d)
{
    int rx = x - disparity;
    int first = rx + BLOCK - DEPTH_W;
    int last = rx;
    /* Let distant features near zero shift veto a false close match even
     * when the calibrated distance range excluded them from the forward pass. */
    if (max_d < 2) max_d = 2;
    if (min_d > -2) min_d = -2;
    if (first < -max_d) first = -max_d;
    if (last > -min_d) last = -min_d;
    uint16_t costs[MAX_DISPARITY + 1];
    block_costs(right_row + rx, left_row + rx, first, last, first, costs);

    int same = INVALID_COST, other = INVALID_COST;
    for (int d = first; d <= last; ++d) {
        int cost = costs[d - first];
        if (abs(d + disparity) <= 1) {
            if (cost < same) same = cost;
        } else if (cost < other) {
            other = cost;
        }
    }
    return same < other;
}

/* Local contrast normalization can make a dark edge match a bright one.
 * Allow a black-level difference of 10 and 1/8 of the mean brightness. */
static int similar_brightness(const uint8_t *left, const uint8_t *right)
{
    int a = 0, b = 0;
    for (int y = 0; y < BLOCK; ++y)
        for (int x = 0; x < BLOCK; ++x) {
            a += left[y * DEPTH_W + x];
            b += right[y * DEPTH_W + x];
        }
    return abs(a - b) <= 10 * BLOCK * BLOCK + (a + b) / 16;
}

struct Match {
    int16_t disparity;
    uint8_t textured;
    uint8_t confirmed;
    uint8_t color;
    uint8_t supported;
    uint8_t recent;
    uint8_t accepted;
    uint16_t mm;
};

/* A single repeated edge can pass the reverse check. Require local support
 * at the same disparity, but let adjacent blocks share reverse evidence. */
static int supported(const struct Match grid[COUNT], int x, int y)
{
    const struct Match *center = &grid[y * COLS + x];
    int count = 0, confirmed = 0;
    for (int dy = -2; dy <= 2; ++dy) {
        if (y + dy < 0 || y + dy >= ROWS)
            continue;
        for (int dx = -2; dx <= 2; ++dx) {
            if (x + dx < 0 || x + dx >= COLS)
                continue;
            const struct Match *m = &grid[(y + dy) * COLS + x + dx];
            if (!m->textured || !m->color || abs(m->disparity - center->disparity) > 2)
                continue;
            /* A smooth block can use its own match but cannot vote for
             * itself or its neighbors. Two votes must match both ways. */
            ++count;
            confirmed += m->confirmed;
            if (count >= 4 && confirmed >= 2)
                return 1;
        }
    }
    return 0;
}

/* Require two close neighbors for a weak match. A distinctive match or
 * one confirmed recently still needs a supported neighbor in this pair. */
static int neighbors_agree(const struct Match grid[COUNT], int x, int y)
{
    const struct Match *center = &grid[y * COLS + x];
    int weak = !center->textured && !center->recent;
    int needed = weak ? 2 : 1;
    int tolerance = weak ? 1 : 2;
    for (int dy = -1; dy <= 1; ++dy) {
        if (y + dy < 0 || y + dy >= ROWS)
            continue;
        for (int dx = -1; dx <= 1; ++dx) {
            if (x + dx < 0 || x + dx >= COLS || (!dx && !dy))
                continue;
            const struct Match *m = &grid[(y + dy) * COLS + x + dx];
            if (!m->textured || !m->supported ||
                abs(m->disparity - center->disparity) > tolerance)
                continue;
            if (--needed == 0)
                return 1;
        }
    }
    return 0;
}

static void aggregate_path(int block, int step, int length, const uint8_t tone[COUNT])
{
    enum { SMALL_JUMP = 32, EDGE_JUMP = 14 * BLOCK * BLOCK, FLAT_JUMP = 24 * BLOCK * BLOCK };
    /* Index path history by signed disparity. Neighboring blocks generally
     * have different ranges because the matching patch must fit both views. */
    uint16_t rows[2][2 * MAX_DISPARITY + 3];
    uint16_t *previous = rows[0] + MAX_DISPARITY + 1;
    uint16_t *current = rows[1] + MAX_DISPARITY + 1;
    unsigned previous_min = UINT16_MAX;
    for (int i = 0; i < length; ++i, block += step) {
        struct Costs *c = &block_grid[block];
        unsigned current_min = UINT16_MAX;
        if (previous_min == UINT16_MAX) {
            for (int d = c->first; d <= c->last; ++d) {
                unsigned cost = c->raw[d - c->first];
                c->path[d - c->first] += cost;
                current[d] = cost;
                if (cost < current_min)
                    current_min = cost;
            }
        } else {
            /* Pad only the part of the previous row that this step can
             * read outside its bounds, including the d +/- 1 transitions. */
            const struct Costs *prev = &block_grid[block - step];
            for (int d = c->first - 1; d < prev->first; ++d)
                previous[d] = UINT16_MAX;
            for (int d = c->last + 1; d > prev->last; --d)
                previous[d] = UINT16_MAX;

            unsigned jump = abs(tone[block] - tone[block - step]) >= 12 ? EDGE_JUMP : FLAT_JUMP;
            for (int d = c->first; d <= c->last; ++d) {
                unsigned cost = previous_min + jump;
                if (previous[d] < cost)
                    cost = previous[d];
                if (previous[d - 1] + (unsigned)SMALL_JUMP < cost)
                    cost = previous[d - 1] + SMALL_JUMP;
                if (previous[d + 1] + (unsigned)SMALL_JUMP < cost)
                    cost = previous[d + 1] + SMALL_JUMP;
                cost = cost - previous_min + c->raw[d - c->first];
                c->path[d - c->first] += cost;
                current[d] = cost;
                if (cost < current_min)
                    current_min = cost;
            }
        }
        uint16_t *next = previous;
        previous = current;
        current = next;
        previous_min = current_min;
    }
}

/* Score a 2x2 patch against a disparity supported by the wider search.
 * Include raw brightness to avoid matching similarly shaped, unrelated edges. */
static int patch_cost(const uint8_t *left, const uint8_t *right,
                      const uint8_t *image_left, const uint8_t *image_right,
                      int l, int r)
{
    int sad = 0, difference = 0;
    for (int y = 0; y < DEPTH_BLOCK; ++y) {
        for (int x = 0; x < DEPTH_BLOCK; ++x) {
            sad += abs(left[l + x] - right[r + x]);
            difference += image_left[l + x] - image_right[r + x];
        }
        l += DEPTH_W;
        r += DEPTH_W;
    }
    return sad + abs(difference);
}

/* Compare local candidates at twice the search grid's resolution. A block
 * straddling an edge can put its two halves at different distances. */
static void refine(const struct Match grid[COUNT], const uint8_t *left, const uint8_t *right,
                   const uint8_t *image_left, const uint8_t *image_right, int vertical,
                   uint8_t *visual, uint16_t *depth_mm)
{
    for (int y = 0; y < DEPTH_H; y += DEPTH_BLOCK) {
        int ry = y + vertical;
        if (ry < 0 || ry + DEPTH_BLOCK > DEPTH_H)
            continue;
        int row = y / BLOCK;
        int ny = row + (y % BLOCK ? 1 : -1);
        for (int x = 0; x < DEPTH_W; x += DEPTH_BLOCK) {
            int col = x / BLOCK;
            int nx = col + (x % BLOCK ? 1 : -1);
            const struct Match *center = &grid[row * COLS + col];
            const struct Match *h = nx >= 0 && nx < COLS ? &grid[row * COLS + nx] : NULL;
            const struct Match *v = ny >= 0 && ny < ROWS ? &grid[ny * COLS + col] : NULL;
            if (!center->accepted && (!h || !h->accepted || !v || !v->accepted ||
                                      abs(h->disparity - v->disparity) > 2))
                continue;
            const struct Match *candidates[] = {center, h, v};
            const struct Match *best = NULL;
            /* Require a closer fit when both neighbors bridge a gap.
             * Favor the center by seven intensity units per pixel. */
            int limit = center->accepted ? 200 : 84;
            int p = y * DEPTH_W + x;
            for (int k = 0; k < 3; ++k) {
                const struct Match *m = candidates[k];
                if (!m || !m->accepted || (best && m->disparity == best->disparity))
                    continue;
                int rx = x - m->disparity;
                if (rx < 0 || rx + DEPTH_BLOCK > DEPTH_W)
                    continue;
                int score = patch_cost(left, right, image_left, image_right, p, ry * DEPTH_W + rx);
                if (score < limit) {
                    best = m;
                    limit = score - (k == 0 ? 28 : 0);
                    if (limit <= 0)
                        break;
                }
            }
            if (best) {
                for (int dy = 0; dy < DEPTH_BLOCK; ++dy)
                    for (int dx = 0; dx < DEPTH_BLOCK; ++dx) {
                        int q = p + dy * DEPTH_W + dx;
                        visual[q] = best->color;
                        depth_mm[q] = best->mm;
                    }
            }
        }
    }
}

void stereo_sad_compute(const uint8_t *left, const uint8_t *right,
                        const uint8_t *image_left, const uint8_t *image_right,
                        int min_d, int max_d, int vertical,
                        const struct Calibration *cal, struct StereoState *state,
                        uint8_t *visual, uint16_t *depth_mm)
{
    double start = now_ms();
    struct Match grid[COUNT] = {0};
    uint8_t tone[COUNT], brightness[COUNT];
    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            int i = y * COLS + x;
            struct Costs *c = &block_grid[i];
            c->first = 0;
            c->last = -1;
            int lo = 255, hi = 0, sum = 0, original = 0;
            const uint8_t *a = left + y * BLOCK * DEPTH_W + x * BLOCK;
            const uint8_t *image = image_left + y * BLOCK * DEPTH_W + x * BLOCK;
            for (int dy = 0; dy < BLOCK; ++dy)
                for (int dx = 0; dx < BLOCK; ++dx) {
                    int value = a[dy * DEPTH_W + dx];
                    if (value < lo) lo = value;
                    if (value > hi) hi = value;
                    sum += value;
                    original += image[dy * DEPTH_W + dx];
                }
            grid[i].textured = hi - lo >= 12;
            tone[i] = sum / (BLOCK * BLOCK);
            brightness[i] = original / (BLOCK * BLOCK);
            int right_y = y * BLOCK + vertical;
            if (right_y < 0 || right_y + BLOCK > DEPTH_H)
                continue;
            int first = x * BLOCK + BLOCK - DEPTH_W;
            int last = x * BLOCK;
            if (first < min_d) first = min_d;
            if (last > max_d) last = max_d;
            if (last < first)
                continue;
            c->first = first;
            c->last = last;
            memset(c->path, 0, (last - first + 1) * sizeof(c->path[0]));
            block_costs(a, right + right_y * DEPTH_W + x * BLOCK,
                        first, last, first, c->raw);
        }
    search_ms = now_ms() - start;
    disparities = max_d - min_d + 1;

    for (int y = 0; y < ROWS; ++y) {
        aggregate_path(y * COLS, 1, COLS, tone);
        aggregate_path((y + 1) * COLS - 1, -1, COLS, tone);
    }
    for (int x = 0; x < COLS; ++x) {
        aggregate_path(x, COLS, ROWS, tone);
        aggregate_path((ROWS - 1) * COLS + x, -COLS, ROWS, tone);
    }
    int calibrated = cal && cal->valid;
    double offset = calibrated ? cal->offset_px : 0;
    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            int i = y * COLS + x;
            const struct Costs *c = &block_grid[i];
            int labels = c->last - c->first + 1;
            if (labels < 3)
                continue;
            const uint16_t *raw = c->raw;
            const uint16_t *cost = c->path;
            int best = 0;
            for (int d = 1; d < labels; ++d)
                if (cost[d] < cost[best])
                    best = d;
            int alternative = UINT16_MAX;
            for (int d = 0; d < labels; ++d)
                if (abs(d - best) > 1 && cost[d] < alternative)
                    alternative = cost[d];
            if (raw[best] > 384 || alternative == UINT16_MAX)
                continue;

            /* Only distinctive, textured matches vote. A weaker minimum
             * needs independent support from the current stereo pair. */
            int gap = alternative - cost[best];
            int strong = gap >= 128 && alternative * 100 >= cost[best] * 112;
            struct Match *m = &grid[i];
            m->disparity = c->first + best;
            m->textured = m->textured && strong;
            if (state) {
                const struct PreviousMatch *prev = &state->history[i];
                m->recent = prev->remaining && abs(prev->disparity - m->disparity) <= 1 &&
                            abs(prev->brightness - brightness[i]) <= 6;
            }
            if (m->recent ? gap < 8 : (gap < 20 || alternative * 100 < cost[best] * 102))
                continue;

            int lx = x * BLOCK;
            int rx = lx - (c->first + best);
            int ly = y * BLOCK;
            int ry = ly + vertical;
            if (!similar_brightness(image_left + ly * DEPTH_W + lx,
                                    image_right + ry * DEPTH_W + rx))
                continue;

            /* Adjacent labels belong to the same minimum and refine it
             * to a fractional pixel when both neighbors are available. */
            double disparity = c->first + best;
            if (best > 0 && best + 1 < labels) {
                int low = cost[best - 1], high = cost[best + 1];
                int curvature = low + high - 2 * cost[best];
                if (curvature > 0)
                    disparity += (low - high) / (2.0 * curvature);
            }
            double parallax = disparity - offset;
            if (parallax == 0 || (!calibrated && parallax < 0))
                continue;
            uint16_t mm = 0;
            if (calibrated) {
                double distance = cal->scale_px_mm / parallax;
                if (!isfinite(distance) || distance < 1 || distance > 65535)
                    continue;
                mm = (uint16_t)(distance + 0.5);
            }
            if (m->textured)
                m->confirmed = reverse_match(left + ly * DEPTH_W, right + ry * DEPTH_W,
                                             lx, m->disparity, min_d, max_d);
            m->color = 1 + (uint8_t)(fmin(fabs(parallax), DISPLAY_PARALLAX) *
                                     254 / DISPLAY_PARALLAX + 0.5);
            m->mm = mm;
        }

    /* Validate before pruning isolated matches so scan order cannot erase edges. */
    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            struct Match *m = &grid[y * COLS + x];
            m->supported = m->color && supported(grid, x, y);
        }

    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            int i = y * COLS + x;
            struct Match *m = &grid[i];
            m->accepted = m->color && (m->supported || m->recent) && neighbors_agree(grid, x, y);
            if (state) {
                /* History only relaxes the threshold on a fresh match.
                 * Never copy an old distance or let weak matches renew it. */
                struct PreviousMatch *prev = &state->history[i];
                if (m->accepted && m->supported && m->textured)
                    *prev = (struct PreviousMatch){m->disparity, brightness[i], 2};
                else if (m->accepted && m->recent)
                    --prev->remaining;
                else
                    prev->remaining = 0;
            }
        }

    refine(grid, left, right, image_left, image_right, vertical, visual, depth_mm);
}
