/* Sparse stereo SLAM. The capture loop owns the map and all scratch space.
 * A keyframe stores its landmarks in its own camera coordinates, so a loop
 * correction moves the entire observation without resampling the images. */
#include "rve.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>

#define W DEPTH_W
#define H DEPTH_H
#define CX ((W - 1) * 0.5f)
#define CY ((H - 1) * 0.5f)
#define BASELINE_MM 79.2325f /* OV9281 centres U3 and U9 on the 4reel PCB */
#define KEYS 48
#define CELL 8
#define POINTS ((W / CELL) * (H / CELL))
#define MIN_TRACKS 9
#define SURFACE_LIMIT 12000
_Static_assert(W % CELL == 0 && W <= 256 && H <= 256 && POINTS <= RVE_POINTS, "RVE corner grid");
_Static_assert(KEYS * POINTS <= UINT16_MAX, "landmark counter");

typedef struct {
    float x, y, z;
} Vec;
typedef struct {
    Vec v;
    float w;
} Quat;
typedef struct {
    Quat q;
    Vec t;
} Pose;
static const Pose identity = {.q.w = 1};

static Vec add(Vec a, Vec b) { return (Vec){a.x + b.x, a.y + b.y, a.z + b.z}; }
static Vec mul(Vec a, float s) { return (Vec){a.x * s, a.y * s, a.z * s}; }
static float dot(Vec a, Vec b) { return a.x * b.x + a.y * b.y + a.z * b.z; }
static float norm2(Vec a) { return dot(a, a); }

static Vec cross(Vec a, Vec b)
{
    return (Vec){a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x};
}

static Quat unit(Vec v, float w)
{
    float scale = copysignf(1.0f / sqrtf(norm2(v) + w * w), w);
    return (Quat){mul(v, scale), w * scale};
}

static Vec rotate(Quat q, Vec p)
{
    Vec t = mul(cross(q.v, p), 2);
    return add(p, add(mul(t, q.w), cross(q.v, t)));
}

static Vec transform(Pose a, Vec p) { return add(rotate(a.q, p), a.t); }

static Pose compose(Pose a, Pose b)
{
    Vec u = a.q.v, v = b.q.v;
    Vec q = add(cross(u, v), add(mul(u, b.q.w), mul(v, a.q.w)));
    return (Pose){unit(q, a.q.w * b.q.w - dot(u, v)), transform(a, b.t)};
}

static Pose inverse(Pose p)
{
    Quat q = {mul(p.q.v, -1), p.q.w};
    return (Pose){q, rotate(q, mul(p.t, -1))};
}

/* Inverse metres. An unmeasured ray has rho=0, so it can constrain
 * rotation but contributes neither translation nor a map point. */
struct Point {
    Vec ray;
    float rho;
    uint8_t x, y, verified;
};

struct Key {
    struct Pyramid image;
    struct Point points[POINTS];
    uint16_t surface[H / MATCH_BLOCK][W / MATCH_BLOCK];
    int count, mapped;
    Pose world; /* world from this keyframe */
};

struct Edge {
    int a, b;
    Pose relative; /* a from b */
};

struct Match {
    const struct Point *point;
    float x, y, disparity;
};

struct Fit {
    Pose camera; /* current camera from reference keyframe */
    int inliers, stereo, verified, available;
    float error, flow, extent;
};

/* The smaller eigenvalue of the image covariance drops to zero if all
 * measurements are on a line. Check this both before and after tracking. */
struct Coverage {
    float x, y, xx, xy, yy;
};

static void include(struct Coverage *c, float u, float v)
{
    c->x += u;
    c->y += v;
    c->xx += u * u;
    c->xy += u * v;
    c->yy += v * v;
}

static float spread(struct Coverage c, int n)
{
    c.xx -= c.x * c.x / n;
    c.xy -= c.x * c.y / n;
    c.yy -= c.y * c.y / n;
    return (c.xx * c.yy - c.xy * c.xy) / (n * (c.xx + c.yy) + 1);
}

static struct Key storage[KEYS], *keys[KEYS], pending;
static struct Edge edges[2 * KEYS];
static int edge_count, reference;
static struct Fit last;
static Pose velocity;
static int64_t previous_dt, last_pose_us, last_depth_us, lost_since_us;
static float focal, bf;

/* Compensate for exposure changes before tracking. Subtract a 16x16
 * running mean with replicated borders and limit the contrast at lights. */
static const uint8_t *normalize(const uint8_t *raw)
{
    static uint8_t gray[PIXELS], dst[PIXELS], levels[256];
    if (!levels[255])
        for (int i = SENSOR_BLACK_LEVEL + 1; i < 256; ++i) {
            float light = (float)(i - SENSOR_BLACK_LEVEL) / (255 - SENSOR_BLACK_LEVEL);
            levels[i] = lroundf(255 * powf(light, .55f));
        }
    for (int i = 0; i < PIXELS; ++i)
        gray[i] = levels[raw[i]];
    int rows[W];
    for (int x = 0; x < W; ++x)
        rows[x] = 16 * gray[x];
    for (int y = -8; y < H; ++y) {
        int bottom = (y + 8 < H ? y + 8 : H - 1) * W;
        int top = (y < 8 ? 0 : y - 8) * W;
        for (int x = 0; x < W; ++x)
            rows[x] += gray[bottom + x] - gray[top + x];
        if (y < 0)
            continue;
        int sum = 16 * rows[0];
        for (int x = -8; x < W; ++x) {
            sum += rows[x + 8 < W ? x + 8 : W - 1] - rows[x < 8 ? 0 : x - 8];
            if (x < 0)
                continue;
            int d = 2 * (gray[y * W + x] - ((sum + 128) >> 8));
            dst[y * W + x] = d < -64 ? 64 : d > 64 ? 192 : 128 + d;
        }
    }
    return dst;
}

/* Keep the strongest corner in each cell, preferring a measured depth.
 * Seed stereo flow from block depth or from a nominal 2 m search centre.
 * Only independent agreement at the point itself creates a map landmark. */
static int landmarks(const struct Vision *state, struct Key *key)
{
    uint32_t best[POINTS] = {0};
    unsigned n;
    const uint32_t *corners = rve_corners(&n);
    for (unsigned i = 0; i < n; ++i) {
        int x = corners[i] & 2047, y = (corners[i] >> 11) & 2047;
        if (x < 5 || y < 5 || x >= W - 5 || y >= H - 5)
            continue;
        int k = (y / CELL) * (W / CELL) + x / CELL;
        int mm = state->depth_mm[y * W + x];
        uint32_t rank = corners[i] & 0x3fffffff;
        if (mm >= 150 && mm <= 6500)
            rank |= 1u << 31;
        if (rank > best[k])
            best[k] = rank;
    }
    const struct Calibration *cal = &state->calibration;
    float dx = cal->offset_px, dy = cal->vertical_px;
    float scale = cal->scale_px_mm / 1000;
    struct Flow flow[POINTS];
    struct Coverage coverage = {0};
    key->count = key->mapped = 0;
    int count = 0;
    for (int i = 0; i < POINTS; ++i) {
        if (!best[i])
            continue;
        int x = best[i] & 2047, y = (best[i] >> 11) & 2047;
        float rho = best[i] >> 31 ? 1000.f / state->depth_mm[y * W + x] : 0;
        Vec ray = {(x - CX) / focal, (y - CY) / focal, 1};
        key->points[count] = (struct Point){ray, rho, x, y, 0};
        float shift = dx + scale * (rho ? rho : .5f);
        flow[count++] = (struct Flow){x, y, x - shift, y + dy, 0};
        include(&coverage, x - CX, y - CY);
    }
    if (count < 14 || spread(coverage, count) < 60 ||
        !rve_stereo(normalize(state->latest[1]), flow, count))
        return 0;
    int depths = 0;
    for (int i = 0; i < count; ++i) {
        struct Point *p = &key->points[i];
        struct Flow f = flow[i];
        float d = p->x - dx - f.u;
        float rho = d / scale;
        if (f.error <= 15 && f.u >= 4 && f.u < W - 4 && fabsf(p->y + dy - f.v) <= 1 &&
            rho >= 1 / 6.5f && rho <= 1 / .15f && (!p->rho || fabsf(p->rho * scale - d) <= 2)) {
            p->verified = p->rho > 0;
            key->mapped += p->verified;
            p->rho = rho;
        }
        depths += p->rho > 0;
    }
    if (depths < 8)
        return 0;
    key->count = count;
    return 1;
}

static Vec project(Pose pose, const struct Point *p)
{
    return add(rotate(pose.q, p->ray), mul(pose.t, p->rho));
}

/* A null target means the live image. To check a fit in reverse, track
 * fresh corners back into the stored image and use its sampled depths. */
static int correspondences(const struct Vision *state, const struct Key *key,
                           const struct Key *target, Pose guess, struct Match *out)
{
    struct Flow points[POINTS];
    for (int i = 0; i < key->count; ++i) {
        const struct Point *p = &key->points[i];
        Vec q = project(guess, p);
        float u = CX + focal * q.x / q.z, v = CY + focal * q.y / q.z;
        if (!(q.z > .05f && u >= -W && u <= W * 2 && v >= -H && v <= H * 2)) {
            u = p->x;
            v = p->y;
        }
        points[i] = (struct Flow){p->x, p->y, u, v, 0};
    }
    const struct Pyramid *stored = target ? &target->image : &key->image;
    if (!rve_flow(stored, points, key->count, target != NULL))
        return 0;
    int n = 0;
    for (int i = 0; i < key->count; ++i) {
        float u = points[i].u, v = points[i].v;
        if (u < 3 || u >= W - 3 || v < 3 || v >= H - 3 || points[i].error >= 24)
            continue;
        int mm = target ? target->surface[(int)v / MATCH_BLOCK][(int)u / MATCH_BLOCK]
                        : state->depth_mm[(int)(v + .5f) * W + (int)(u + .5f)];
        const struct Point *p = &key->points[i];
        out[n++] = (struct Match){p, u, v, p->rho && mm ? bf * 1000 / mm : 0};
    }
    return n;
}

/* Accumulate the upper triangle of the weighted normal equations. */
static void observe(float a[6][7], const float j[6], float residual, float weight)
{
    for (int row = 0; row < 6; ++row) {
        float r = weight * j[row];
        for (int col = row; col < 6; ++col)
            a[row][col] += r * j[col];
        a[row][6] += r * residual;
    }
}

static int solve(float a[6][7], float delta[6])
{
    for (int i = 0; i < 6; ++i) {
        if (!(a[i][i] > 1e-4f))
            return 0;
        for (int j = i + 1; j < 6; ++j) {
            float factor = a[i][j] / a[i][i];
            for (int k = j; k <= 6; ++k)
                a[j][k] -= factor * a[i][k];
        }
    }
    for (int i = 5; i >= 0; --i) {
        float v = a[i][6];
        for (int k = i + 1; k < 6; ++k)
            v -= a[i][k] * delta[k];
        delta[i] = v / a[i][i];
    }
    return 1;
}

/* Robust motion-only bundle adjustment in pixel units. When too few
 * depths agree we lean on predicted translation and allow 2D bearings
 * to steer the rotation. Shrink the search radius after the coarse fit. */
static int fit_pose(const struct Match *matches, int n, Pose pose, struct Fit *fit)
{
    enum { FINAL = 7, STRONG = 26 };
    const Pose seed = pose;
    int available = 0;
    for (int i = 0; i < n; ++i)
        available += matches[i].point->verified;
    int refined = available >= STRONG;
    for (int iter = 0; iter <= FINAL; ++iter) {
        float a[6][7] = {0}, step[6];
        int count = 0, stereo = 0, depths = 0, verified = 0;
        struct Coverage coverage = {0}, support = {0};
        float error = 0, flow = 0;
        float radius = iter < 3 ? 35 : iter < 5 ? 7 : refined ? 2 : 3.8f;
        for (int i = 0; i < n; ++i) {
            struct Match m = matches[i];
            const struct Point *point = m.point;
            Vec p = project(pose, point);
            if (!(p.z > 0.1f))
                continue;
            float ratio = 1 / p.z, iz = point->rho * ratio;
            float x = p.x * ratio, y = p.y * ratio;
            float du = m.x - CX - focal * x, dv = m.y - CY - focal * y;
            float e = du * du + dv * dv, d = bf * iz;
            float dd = m.disparity - d;
            if (e > radius * radius)
                continue;
            int stereo_ok = m.disparity && fabsf(dd) < 2 + 0.06f * d;
            if (iter >= 5 && m.disparity && fabsf(dd) > 4 + 0.20f * d)
                continue;
            stereo += stereo_ok;
            depths += point->rho > 0;
            verified += point->verified && e < 9;
            ++count;
            if (iter == FINAL) {
                include(&coverage, m.x - CX, m.y - CY);
                if (point->verified && e < 9)
                    include(&support, m.x - CX, m.y - CY);
                float dx = m.x - point->x, dy = m.y - point->y;
                flow += sqrtf(dx * dx + dy * dy);
                error += e;
                continue;
            }
            float w = 1 / (1 + e / (iter < 3 ? 25 : 1));
            if (!point->rho)
                w *= refined ? 0 : .2f;
            else if (!point->verified)
                w *= refined ? .03f : .6f;
            if (!w)
                continue;
            float f = focal;
            float ju[] = {f * iz, 0, -f * x * iz, -f * x * y, f * (1 + x * x), -f * y};
            float jv[] = {0, f * iz, -f * y * iz, -f * (1 + y * y), f * x * y, f * x};
            float jd[] = {0, 0, -d * iz, -d * y, d * x, 0};
            float right = stereo_ok ? .25f : 0;
            observe(a, ju, du, w);
            observe(a, jv, dv, w);
            if (stereo_ok)
                observe(a, jd, dd, w * right);
            if (refined) {
                /* Eliminate the unknown keyframe disparity (one pixel
                 * uncertainty) without growing the 6x6 pose system. */
                float dx = f * (pose.t.x - x * pose.t.z) * ratio / bf;
                float dy = f * (pose.t.y - y * pose.t.z) * ratio / bf;
                float dz = (1 - pose.t.z * iz) * ratio;
                float jac[6];
                for (int k = 0; k < 6; ++k)
                    jac[k] = dx * ju[k] + dy * jv[k] + right * dz * jd[k];
                float var = 1 + dx * dx + dy * dy + right * dz * dz;
                observe(a, jac, dx * du + dy * dv + right * dz * dd, -w / var);
            }
        }
        if (count < MIN_TRACKS)
            return 0;
        if (iter == FINAL) {
            /* Give extra weight to support from both depth images.
             * With very little depth, require broad 2D support. */
            int evidence = count + (stereo < verified ? stereo : verified);
            if (depths < 3 || (depths < 6 && (count < 20 || count * 3 < n)) ||
                (evidence * 6 < n && evidence < 30) ||
                (stereo < count / 4 && count < 15) || spread(coverage, count) < 40)
                return 0;
            *fit = (struct Fit){pose, count, stereo, verified, available,
                                sqrtf(error / count), flow / count,
                                verified ? spread(support, verified) : 0};
            return 1;
        }
        if (iter == 2)
            refined = verified >= STRONG;
        float lambda = !refined ? 120 * depths : verified < STRONG ? 150 * depths : 8 * verified;
        for (int k = 0; k < 3; ++k)
            a[k][k] += lambda;
        if (!refined) {
            Vec diff = add(seed.t, mul(pose.t, -1));
            a[0][6] += diff.x * lambda;
            a[1][6] += diff.y * lambda;
            a[2][6] += diff.z * lambda;
        }
        if (!solve(a, step))
            return 0;
        Vec dt = {step[0], step[1], step[2]};
        Vec dr = {step[3], step[4], step[5]};
        if (!(norm2(dt) < 0.16f && norm2(dr) < 0.09f))
            return 0;
        pose = compose((Pose){unit(dr, 2), dt}, pose);
    }
    return 0;
}

static int track(const struct Vision *state, const struct Key *key, Pose guess, struct Fit *fit)
{
    struct Match matches[POINTS];
    int n = correspondences(state, key, NULL, guess, matches);
    return n >= MIN_TRACKS && fit_pose(matches, n, guess, fit);
}

/* Repeated patterns can support a plausible pose in just one direction.
 * The two independent fits should take us back to the same camera. */
static int reverse_fit(const struct Vision *state, const struct Key *key,
                       const struct Key *current, Pose camera, Pose *reverse)
{
    if (current->mapped < 12)
        return 0;
    struct Match matches[POINTS];
    Pose guess = inverse(camera);
    int n = correspondences(state, current, key, guess, matches);
    struct Fit back;
    if (n < MIN_TRACKS || !fit_pose(matches, n, guess, &back) || back.verified < 12)
        return 0;
    *reverse = back.camera;
    Pose delta = compose(back.camera, camera);
    return norm2(delta.t) < .14f * .14f && norm2(delta.q.v) < .026f * .026f; /* 14 cm, 3° */
}

/* Search the smallest pyramid images by normalized correlation. Use a
 * wide window to recover a fast turn and a small one to recognize places.
 * This only seeds flow. Every match must still pass geometric verification. */
static float align(const struct Pyramid *src, const struct Pyramid *image, int wide, Pose *guess)
{
    enum { COLS = W / 8, ROWS = H / 8 };
    int width = wide ? 2 * COLS / 3 : 4, height = wide ? 2 * ROWS / 3 : 4;
    int step = wide ? 1 : 2;
    float high = 0;
    for (int dy = -height; dy <= height; dy += step)
        for (int dx = -width; dx <= width; dx += step) {
            int x0 = dx < 0 ? -dx : 0, y0 = dy < 0 ? -dy : 0;
            int x1 = dx > 0 ? COLS - dx : COLS, y1 = dy > 0 ? ROWS - dy : ROWS;
            if ((x1 - x0) * (y1 - y0) < COLS * ROWS / 3)
                continue;
            int a = 0, b = 0, aa = 0, bb = 0, ab = 0, n = 0;
            for (int y = y0; y < y1; y += step)
                for (int x = x0; x < x1; ++x) {
                    int l = src->eighth[y][x] - 128;
                    int r = image->eighth[y + dy][x + dx] - 128;
                    a += l;
                    b += r;
                    aa += l * l;
                    bb += r * r;
                    ab += l * r;
                    ++n;
                }
            float cov = ab * (float)n - (float)a * b;
            float var = (aa * (float)n - (float)a * a) * (bb * (float)n - (float)b * b);
            float score = cov / sqrtf(var + 1);
            if (wide)
                score *= sqrtf(n);
            if (score > high) {
                high = score;
                guess->q = unit((Vec){-8 * dy / focal, 8 * dx / focal, 0}, 2);
            }
        }
    return high;
}

static Pose pan_guess(const struct Pyramid *src, const struct Pyramid *image)
{
    Pose guess = identity;
    align(src, image, 1, &guess);
    return guess;
}

static int follow(const struct Vision *state, const struct Pyramid *image, int64_t dt, struct Fit *fit)
{
    const struct Key *key = keys[reference];
    /* Capture drains to the latest pair. Scale the motion prediction by
     * the actual sensor interval when pairs are skipped. */
    if (previous_dt > 0) {
        float ratio = (float)dt / previous_dt;
        Pose motion = {unit(mul(velocity.q.v, ratio), velocity.q.w), mul(velocity.t, ratio)};
        if (track(state, key, compose(motion, last.camera), fit))
            return 1;
        /* A longer interval can hide an accelerating turn. Try a wider
         * rotation seed before falling back to the last measured pose. */
        if (ratio >= 1.5f) {
            motion.q = unit(mul(velocity.q.v, 1.5f * ratio), velocity.q.w);
            if (track(state, key, compose(motion, last.camera), fit))
                return 1;
        }
    }
    if (track(state, key, last.camera, fit))
        return 1;
    return track(state, key, pan_guess(&key->image, image), fit);
}

static Pose halfway(Pose a, Pose b)
{
    float sign = dot(a.q.v, b.q.v) + a.q.w * b.q.w < 0 ? -1 : 1;
    Quat q = unit(add(a.q.v, mul(b.q.v, sign)), a.q.w + sign * b.q.w);
    return (Pose){q, mul(add(a.t, b.t), 0.5f)};
}

static int connected(int a, int b)
{
    for (int i = 0; i < edge_count; ++i) {
        const struct Edge *e = &edges[i];
        if ((e->a == a && e->b == b) || (e->a == b && e->b == a))
            return 1;
    }
    return 0;
}

/* Each edge holds a measured rigid transform independent of the world
 * estimates. Relax inconsistent cycles in both directions, fixing node 0. */
static void close_loop(struct VisionSlam *s, int other, Pose relative)
{
    edges[edge_count++] = (struct Edge){reference, other, relative};
    for (int pass = 0; pass < 24; ++pass)
        for (int i = 0; i < edge_count; ++i) {
            struct Edge e = edges[pass % 2 ? edge_count - 1 - i : i];
            Pose a = keys[e.a]->world, b = keys[e.b]->world;
            if (e.a)
                keys[e.a]->world = halfway(a, compose(b, inverse(e.relative)));
            if (e.b)
                keys[e.b]->world = halfway(b, compose(a, e.relative));
        }
    ++s->loops;
    ++s->revision;
}

/* Remove a redundant observation when the map fills. Contract its incident
 * edges onto a neighbour and move pointers, never the image buffers. */
static void make_room(struct VisionSlam *s)
{
    int drop = 1, keep = 0;
    float best = INFINITY;
    for (int i = 0; i < edge_count; ++i) {
        struct Edge e = edges[i];
        int newer = e.a > e.b ? e.a : e.b;
        if (newer == reference || newer == KEYS - 1)
            continue;
        /* Views without confirmed landmarks only bridge short gaps. */
        float cost = keys[newer]->mapped ? norm2(e.relative.t) + 4 * norm2(e.relative.q.v) : 0;
        if (cost < best) {
            best = cost;
            drop = newer;
            keep = e.a + e.b - newer;
        }
    }
    Pose from_drop = compose(inverse(keys[keep]->world), keys[drop]->world);
    int out = 0;
    for (int i = 0; i < edge_count; ++i) {
        struct Edge e = edges[i];
        if (e.a == drop) {
            e.a = keep;
            e.relative = compose(from_drop, e.relative);
        }
        if (e.b == drop) {
            e.b = keep;
            e.relative = compose(e.relative, inverse(from_drop));
        }
        if (e.a == e.b)
            continue;
        e.a -= e.a > drop;
        e.b -= e.b > drop;
        edges[out++] = e;
    }
    edge_count = out;
    struct Key *free_key = keys[drop];
    memmove(keys + drop, keys + drop + 1, (KEYS - drop - 1) * sizeof(*keys));
    keys[KEYS - 1] = free_key;
    reference -= reference > drop;
    s->landmarks -= free_key->mapped;
    --s->keyframes;
}

/* Keep one measured depth per matching block for drawing the scene.
 * Store camera-space depths so graph corrections move these points too. */
static void remember(struct Key *key, const struct Vision *state, const struct Pyramid *image)
{
    key->image = *image;
    for (int y = 0; y < H / MATCH_BLOCK; ++y)
        for (int x = 0; x < W / MATCH_BLOCK; ++x) {
            int u = x * MATCH_BLOCK + MATCH_BLOCK / 2;
            int v = y * MATCH_BLOCK + MATCH_BLOCK / 2;
            int mm = state->depth_mm[v * W + u];
            key->surface[y][x] = mm >= 150 && mm <= 6500 ? mm : 0;
        }
}

/* Keep searching the current map while verifying a possible new origin.
 * A blank or blurred view must never erase the last good map. */
static int bootstrap(struct Vision *state, const struct Pyramid *image)
{
    struct VisionSlam *s = &state->slam;
    struct Fit fit;
    if (pending.count && track(state, &pending, pan_guess(&pending.image, image), &fit) &&
        fit.verified >= 6 && fit.stereo >= 6 && fit.inliers * 6 >= pending.count) {
        *s = (struct VisionSlam){.timestamp_us = s->timestamp_us, .keyframes = 1,
                                 .landmarks = pending.mapped, .revision = s->revision + 1,
                                 .map_id = s->map_id + 1};
        pending.world = identity;
        *keys[0] = pending;
        reference = edge_count = 0;
        previous_dt = 0;
        last = fit;
        return 1;
    }
    if (landmarks(state, &pending) && pending.mapped >= 8)
        remember(&pending, state, image);
    else
        pending.count = 0;
    return 0;
}

static void insert(struct Vision *state, const struct Pyramid *image, Pose camera)
{
    struct VisionSlam *s = &state->slam;
    if (!landmarks(state, &pending))
        return;
    if (s->keyframes == KEYS)
        make_room(s);
    int k = s->keyframes++;
    struct Key *key = keys[k];
    remember(key, state, image);
    key->count = pending.count;
    key->mapped = pending.mapped;
    memcpy(key->points, pending.points, key->count * sizeof(*key->points));
    /* Average the two directions when the incoming view can also
     * measure the motion. Both poses must be in the same coordinates. */
    Pose relative = inverse(camera), reverse;
    if (reverse_fit(state, keys[reference], key, camera, &reverse))
        relative = halfway(relative, reverse);
    key->world = compose(keys[reference]->world, relative);
    edges[edge_count++] = (struct Edge){reference, k, relative};
    s->landmarks += key->mapped;
    ++s->revision;
    reference = k;
    last.camera = identity;
}

/* Keep the map when toggling the feature or switching to single-camera
 * focus. The next stereo pair must localize before publishing a pose. */
void slam_pause(struct VisionSlam *s)
{
    last_pose_us = lost_since_us = 0;
    pending.count = 0;
    s->timestamp_us = 0;
    s->state = s->keyframes ? VISION_SLAM_LOST : VISION_SLAM_INITIALIZING;
}

void slam_reset(struct VisionSlam *s)
{
    uint32_t initial = s->state == VISION_SLAM_OFF ? VISION_SLAM_OFF : VISION_SLAM_INITIALIZING;
    *s = (struct VisionSlam){.state = initial, .revision = s->revision + 1, .map_id = s->map_id};
    reference = edge_count = 0;
    for (int i = 0; i < KEYS; ++i)
        keys[i] = &storage[i];
}

/* A confirmed place can close a loop during tracking or restore a lost
 * pose. Reserve one graph edge per future keyframe for odometry. */
static int revisit(const struct Vision *state, const struct Pyramid *image,
                   const struct Fit *current, struct Fit *found)
{
    int count = state->slam.keyframes;
    if (current && edge_count >= KEYS + count - 1)
        return -1;
    int candidate = -1;
    float best = .25f;
    Pose guess = identity;
    for (int i = 0; i < count; ++i) {
        if (keys[i]->mapped < 20 || (current && abs(i - reference) < 5))
            continue;
        Pose offset = identity;
        float score = align(&keys[i]->image, image, 0, &offset);
        if (score > best) {
            best = score;
            guess = offset;
            candidate = i;
        }
    }
    if (candidate < 0 || (current && connected(reference, candidate)))
        return -1;
    const struct Key *key = keys[candidate];
    if (!track(state, key, guess, found) || found->inliers * 3 < key->count ||
        found->verified < 20 || found->verified * 2 < found->available ||
        found->extent < 80 || found->stereo < 12 || found->error >= 1.3f ||
        (current && found->flow >= current->flow + 10))
        return -1;
    struct Key fresh;
    Pose reverse;
    if (!landmarks(state, &fresh) || !reverse_fit(state, key, &fresh, found->camera, &reverse))
        return -1;
    found->camera = halfway(found->camera, inverse(reverse));
    return candidate;
}

static int localize(struct Vision *state, const struct Pyramid *image, int64_t dt)
{
    struct VisionSlam *s = &state->slam;
    struct Fit current;
    /* A missed measurement does not invalidate the last pose immediately. */
    int tracked = last_pose_us && dt <= 250000 && follow(state, image, dt, &current);
    /* Keep bearing tracks over a brief gap in depth. After half a second
     * require a match against the map before reporting another pose. */
    if (tracked && current.stereo < 3 && current.verified < 3 &&
        (int64_t)s->timestamp_us - last_depth_us > 500000)
        tracked = 0;
    int points = keys[reference]->count;
    int need_key = tracked && (current.flow > 20 ||
                               (current.flow > 2 && current.inliers * 3 < points) ||
                               (current.flow > 6 && current.inliers * 2 < points));
    if (!tracked || need_key) {
        struct Fit found;
        int candidate = revisit(state, image, tracked ? &current : NULL, &found);
        if (candidate >= 0) {
            if (tracked)
                close_loop(s, candidate, compose(inverse(current.camera), found.camera));
            reference = candidate;
            last = found;
            previous_dt = 0;
            return 1;
        }
    }
    if (!tracked)
        return 0;
    velocity = compose(current.camera, inverse(last.camera));
    previous_dt = dt;
    last = current;
    if (need_key)
        insert(state, image, current.camera);
    return 1;
}

void slam_update(struct Vision *state, int64_t timestamp_us)
{
    struct VisionSlam *s = &state->slam;
    int64_t dt = timestamp_us - (int64_t)s->timestamp_us;
    if (!s->timestamp_us || dt <= 0 || dt > 250000)
        slam_pause(s);
    s->timestamp_us = timestamp_us;
    s->error_px = 0;
    s->inliers = s->stereo_inliers = 0;
    bf = fabs(state->calibration.scale_px_mm) / 1000;
    focal = 1000 * bf / BASELINE_MM;
    if (!state->calibration.valid || !(focal >= 20 && focal <= 2000) ||
        fabs(state->calibration.vertical_px) >= H || fabs(state->calibration.offset_px) >= W) {
        slam_pause(s);
        return;
    }
    /* Starting a map requires measured depths. In darkness there is no
     * reason to build pyramids and track hundreds of noise corners. */
    if (!s->keyframes) {
        int depths = 0;
        for (int i = 0; i < PIXELS && depths < 8; ++i)
            depths += state->depth_mm[i] >= 150 && state->depth_mm[i] <= 6500;
        if (depths < 8) {
            pending.count = 0;
            return;
        }
    }
    const struct Pyramid *image = rve_pyramid(normalize(state->latest[0]));
    if (!image) {
        slam_pause(s);
        snprintf(state->error, sizeof(state->error), "SLAM vision engine unavailable");
        return;
    }

    if (s->keyframes && localize(state, image, timestamp_us - last_pose_us)) {
        if (s->state == VISION_SLAM_LOST)
            ++s->relocalizations;
    } else {
        if (s->keyframes) {
            s->state = VISION_SLAM_LOST;
            if (!lost_since_us)
                lost_since_us = timestamp_us;
            if (timestamp_us - lost_since_us < 3000000)
                return;
        }
        if (!bootstrap(state, image))
            return;
    }
    last_pose_us = timestamp_us;
    if (last.stereo >= 3 || last.verified >= 3)
        last_depth_us = timestamp_us;
    lost_since_us = 0;
    pending.count = 0;
    Pose world = compose(keys[reference]->world, inverse(last.camera));
    s->state = VISION_SLAM_TRACKING;
    s->inliers = last.inliers;
    s->stereo_inliers = last.stereo;
    s->error_px = last.error;
    s->position_m[0] = world.t.x;
    s->position_m[1] = world.t.y;
    s->position_m[2] = world.t.z;
    s->orientation_xyzw[0] = world.q.v.x;
    s->orientation_xyzw[1] = world.q.v.y;
    s->orientation_xyzw[2] = world.q.v.z;
    s->orientation_xyzw[3] = world.q.w;
}

struct Reply slam_map(const struct VisionSlam *s)
{
    static struct {
        struct VisionMap header;
        Vec points[KEYS * (1 + POINTS) + SURFACE_LIMIT];
    } map;
    _Static_assert(sizeof(Vec) == 3 * sizeof(float), "packed map coordinates");
    map.header = (struct VisionMap){s->revision, s->keyframes, s->landmarks, 0, s->map_id};
    size_t n = s->keyframes;
    for (unsigned i = 0; i < s->keyframes; ++i) {
        const struct Key *k = keys[i];
        map.points[i] = k->world.t;
        for (int j = 0; j < k->count; ++j) {
            const struct Point *p = &k->points[j];
            if (p->verified)
                map.points[n++] = transform(k->world, mul(p->ray, 1 / p->rho));
        }
    }
    /* Bound the transfer as the map grows. Stagger samples across views. */
    unsigned stride = 1 + s->keyframes * (H / MATCH_BLOCK) * (W / MATCH_BLOCK) / SURFACE_LIMIT;
    for (unsigned i = 0; i < s->keyframes; ++i) {
        const struct Key *k = keys[i];
        if (!k->mapped)
            continue;
        for (int y = 0; y < H / MATCH_BLOCK; ++y)
            for (int x = (i + y) % stride; x < W / MATCH_BLOCK; x += stride) {
                int mm = k->surface[y][x];
                if (!mm || map.header.surface == SURFACE_LIMIT)
                    continue;
                float z = 0.001f * mm;
                Vec p = {(x * MATCH_BLOCK + MATCH_BLOCK / 2 - CX) * z / focal,
                         (y * MATCH_BLOCK + MATCH_BLOCK / 2 - CY) * z / focal, z};
                map.points[n++] = transform(k->world, p);
                ++map.header.surface;
            }
    }
    return (struct Reply){VISION_OK, &map, sizeof(map.header) + n * sizeof(Vec)};
}
