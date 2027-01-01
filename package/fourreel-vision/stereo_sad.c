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
#define COUNT (COLS * ROWS)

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
                        int first, int last, uint16_t *cost)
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
        cost[d - first] = sum;
    }
}

struct Match {
    int16_t disparity;
    uint8_t color;
    uint8_t accepted;
    uint16_t mm;
};

/* Reject a repeated edge if another left block matches the same right
 * patch much better. Reuse the four path costs from this scanline. */
static int better_left_match(const struct Costs *row, int right_x, int score)
{
    enum { MARGIN = 4 * BLOCK * BLOCK * 5 };
    if (score <= MARGIN)
        return 0;
    for (int x = 0; x < COLS; ++x) {
        int d = x * BLOCK - right_x;
        if (d >= row[x].first && d <= row[x].last &&
            row[x].path[d - row[x].first] + MARGIN < score)
            return 1;
    }
    return 0;
}

/* Seven blocks in the 5x5 neighborhood must agree within three pixels. */
static int supported(const struct Match grid[COUNT], int x, int y)
{
    int disparity = grid[y * COLS + x].disparity;
    int votes = 0;
    for (int row = y - 2; row <= y + 2; ++row) {
        if (row < 0 || row >= ROWS)
            continue;
        for (int col = x - 2; col <= x + 2; ++col) {
            if (col < 0 || col >= COLS)
                continue;
            const struct Match *m = &grid[row * COLS + col];
            if (m->color && abs(m->disparity - disparity) <= 3 && ++votes == 7)
                return 1;
        }
    }
    return 0;
}

static void aggregate_path(int block, int step, int length)
{
    enum { SMALL_JUMP = 32, LARGE_JUMP = 24 * BLOCK * BLOCK };
    /* Index by signed disparity. An empty block restarts the path with zero
     * cost. Otherwise shifts outside the preceding block are unavailable. */
    uint16_t rows[2][2 * MAX_DISPARITY + 3] = {0};
    uint16_t previous_min = 0;
    for (int i = 0; i < length; ++i, block += step) {
        struct Costs *c = &block_grid[block];
        const uint16_t *previous = rows[i % 2] + MAX_DISPARITY + 1;
        uint16_t *next = rows[(i + 1) % 2];
        if (c->last < c->first) {
            memset(next, 0, sizeof(rows[0]));
            previous_min = 0;
            continue;
        }
        /* The largest path value is 16*255 + LARGE_JUMP. Leave room
         * for SMALL_JUMP when adding to an unavailable neighbour. */
        memset(next, 0x7f, sizeof(rows[0]));
        uint16_t *current = next + MAX_DISPARITY + 1;
        uint16_t current_min = UINT16_MAX;
        uint16_t limit = previous_min + LARGE_JUMP;
        const int first = c->first, n = c->last - first + 1;
        for (int k = 0; k < n; ++k) {
            int d = first + k;
            uint16_t a = previous[d - 1], b = previous[d + 1];
            uint16_t near = (a < b ? a : b) + SMALL_JUMP;
            uint16_t cost = previous[d] < near ? previous[d] : near;
            if (cost > limit)
                cost = limit;
            cost = cost - previous_min + c->raw[k];
            c->path[k] += cost;
            current[d] = cost;
            if (cost < current_min)
                current_min = cost;
        }
        previous_min = current_min;
    }
}

static int patch_cost(const uint8_t *left, const uint8_t *right)
{
    return abs(left[0] - right[0]) + abs(left[1] - right[1]) +
           abs(left[DEPTH_W] - right[DEPTH_W]) + abs(left[DEPTH_W + 1] - right[DEPTH_W + 1]);
}

/* Compare local candidates at twice the search grid's resolution. A block
 * straddling an edge can put its two halves at different distances. */
static void refine(const struct Match grid[COUNT], const uint8_t *left, const uint8_t *right,
                   int vertical, uint8_t *visual, uint16_t *depth_mm)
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
            const struct Match *candidates[] = {center, h, v};
            const struct Match *best = NULL;
            int limit = 120;
            int p = y * DEPTH_W + x;
            for (int k = 0; k < 3; ++k) {
                const struct Match *m = candidates[k];
                if (!m || !m->accepted || (best && m->disparity == best->disparity))
                    continue;
                int rx = x - m->disparity;
                if (rx < 0 || rx + DEPTH_BLOCK > DEPTH_W)
                    continue;
                int score = patch_cost(left + p, right + ry * DEPTH_W + rx);
                if (score < limit) {
                    best = m;
                    limit = score - (k == 0 ? 12 : 0);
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
                        int min_d, int max_d, int vertical,
                        const struct Calibration *cal,
                        uint8_t *visual, uint16_t *depth_mm)
{
    double start = now_ms();
    struct Match grid[COUNT] = {0};
    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            int i = y * COLS + x;
            struct Costs *c = &block_grid[i];
            c->first = 0;
            c->last = -1;
            /* Flat blocks carry no local position information. Break the
             * matching path here instead of extending an edge across a gap. */
            int lo = 255, hi = 0;
            int origin = y * BLOCK * DEPTH_W + x * BLOCK;
            for (int dy = 0; dy < BLOCK; ++dy)
                for (int dx = 0; dx < BLOCK; ++dx) {
                    int value = left[origin + dy * DEPTH_W + dx];
                    if (value < lo) lo = value;
                    if (value > hi) hi = value;
                }
            int right_y = y * BLOCK + vertical;
            if (hi - lo < 8 || right_y < 0 || right_y + BLOCK > DEPTH_H)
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
            block_costs(left + origin, right + right_y * DEPTH_W + x * BLOCK,
                        first, last, c->raw);
        }
    search_ms = now_ms() - start;
    disparities = max_d - min_d + 1;

    for (int y = 0; y < ROWS; ++y) {
        aggregate_path(y * COLS, 1, COLS);
        aggregate_path((y + 1) * COLS - 1, -1, COLS);
    }
    for (int x = 0; x < COLS; ++x) {
        aggregate_path(x, COLS, ROWS);
        aggregate_path((ROWS - 1) * COLS + x, -COLS, ROWS);
    }
    int calibrated = cal->valid;
    double offset = calibrated ? cal->offset_px : 0;
    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            int i = y * COLS + x;
            const struct Costs *c = &block_grid[i];
            int labels = c->last - c->first + 1;
            if (labels < 3)
                continue;
            const uint16_t *cost = c->path;
            int best = 0;
            for (int d = 1; d < labels; ++d)
                if (cost[d] < cost[best])
                    best = d;
            int right_x = x * BLOCK - (c->first + best);
            if (c->raw[best] > 384 ||
                better_left_match(&block_grid[y * COLS], right_x, cost[best]))
                continue;

            struct Match *m = &grid[i];
            m->disparity = c->first + best;
            /* Adjacent labels belong to the same minimum and refine it
             * to a fractional pixel when both neighbors are available. */
            double disparity = m->disparity;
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
            m->color = 1 + (uint8_t)(fmin(fabs(parallax), DISPLAY_PARALLAX) *
                                     254 / DISPLAY_PARALLAX + 0.5);
            m->mm = mm;
        }

    for (int y = 0; y < ROWS; ++y)
        for (int x = 0; x < COLS; ++x) {
            struct Match *m = &grid[y * COLS + x];
            m->accepted = m->color && supported(grid, x, y);
        }
    refine(grid, left, right, vertical, visual, depth_mm);
}
