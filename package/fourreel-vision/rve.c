/* RV1103 vision engine. One blocking pipeline owned by the capture loop. */
#include "rve.h"

#include <math.h>
#include <string.h>

#define W DEPTH_W
#define H DEPTH_H
#define ADDRESS(m) ((void *)(uintptr_t)(m).u64VirAddr)

/* The pinned library programs the second pyramid's row strides correctly
 * only with all four levels. Point coordinates and errors have 7 fraction bits. */
static IVE_MEM_INFO_S left, other;
static IVE_IMAGE_S current[4], previous[4];
static IVE_MEM_INFO_S input, corners, from, to, status, error;
static IVE_HANDLE handle;
static int started;

void rve_stop(void)
{
    if (started)
        RK_MPI_IVE_Deinit();
    started = 0;
    rve_free_all();
}

static int start(void)
{
    if (RK_MPI_IVE_Init())
        return 0;
    started = 1;
    /* The SDK's size estimate omits padding at the smaller levels.
     * Allocate the padded pyramid plus one full plane of workspace. */
    left = rve_alloc(sizeof(struct Pyramid) + PIXELS);
    other = rve_alloc(left.u32Size);
    input = rve_alloc(PIXELS);
    corners = rve_alloc(2 * PIXELS + sizeof(IVE_ST_CANDI_STACK_SIZE_S));
    from = rve_alloc(RVE_POINTS * sizeof(IVE_POINT_S25Q7_S));
    to = rve_alloc(from.u32Size);
    status = rve_alloc(RVE_POINTS);
    error = rve_alloc(2 * RVE_POINTS);
    if (!ADDRESS(left) || !ADDRESS(other) || !ADDRESS(input) ||
        !ADDRESS(corners) || !ADDRESS(from) || !ADDRESS(to) || !ADDRESS(status) || !ADDRESS(error)) {
        rve_stop();
        return 0;
    }
    return 1;
}

static int upload(IVE_MEM_INFO_S mem, const void *src, size_t size)
{
    if (rve_sync(ADDRESS(mem), 0))
        return -1;
    memcpy(ADDRESS(mem), src, size);
    return rve_sync(ADDRESS(mem), 1);
}

static int build(const uint8_t *image, IVE_MEM_INFO_S memory, IVE_IMAGE_S levels[4])
{
    if (upload(input, image, PIXELS))
        return 0;
    IVE_IMAGE_S src = {.au64PhyAddr = {input.u64PhyAddr}, .au64VirAddr = {input.u64VirAddr},
                       .au32Stride = {W}, .u32Width = W, .u32Height = H};
    IVE_PYRAMID_CTRL_S ctrl = {.stPyramidMem = memory, .level = 3};
    return !RK_MPI_IVE_Pyramid_Create(&handle, &src, levels, &ctrl, true);
}

const struct Pyramid *rve_pyramid(const uint8_t *image)
{
    static struct Pyramid copy;
    if ((!started && !start()) || !build(image, left, current) || rve_sync(ADDRESS(left), 0))
        return NULL;
    memcpy(&copy, ADDRESS(left), sizeof(copy));
    return rve_sync(ADDRESS(left), 1) ? NULL : &copy;
}

const uint32_t *rve_corners(unsigned *count)
{
    /* The hardware packs x, y, score from the low bit upward. The SDK's
     * C bitfields are reversed on this target. Count follows the stack. */
    static uint32_t copy[PIXELS / 2];
    IVE_ST_CANDI_CORNER_CTRL_S ctrl = {.u0q8QualityLevel = 1};
    *count = 0;
    if (RK_MPI_IVE_STCandiCorner(&handle, current, &corners, &ctrl, true) ||
        rve_sync(ADDRESS(corners), 0))
        return NULL;
    const uint32_t *data = ADDRESS(corners);
    unsigned n = data[PIXELS / 2];
    if (n <= PIXELS / 2)
        memcpy(copy, data, n * sizeof(*data));
    if (rve_sync(ADDRESS(corners), 1) || n > PIXELS / 2)
        return NULL;
    *count = n;
    return copy;
}

static IVE_POINT_S25Q7_S fixed(float x, float y)
{
    return (IVE_POINT_S25Q7_S){lroundf(x * 128), lroundf(y * 128)};
}

static int flow(IVE_IMAGE_S *src, IVE_IMAGE_S *dst, struct Flow *points, int count)
{
    IVE_LK_OPTICAL_FLOW_PYR_CTRL_S ctrl = {
        .enOutMode = IVE_LK_OPTICAL_FLOW_PYR_OUT_MODE_BOTH, .bUseInitFlow = true,
        .u16PtsNum = count, .u8MaxLevel = 3, .u0q8MinEigThr = 10, .u8IterCnt = 15, .u0q11Eps = 8};
    IVE_POINT_S25Q7_S *a = ADDRESS(from), *b = ADDRESS(to);
    if (count <= 0 || count > RVE_POINTS || rve_sync(a, 0) || rve_sync(b, 0))
        return 0;
    for (int i = 0; i < count; ++i) {
        a[i] = fixed(points[i].x, points[i].y);
        b[i] = fixed(points[i].u, points[i].v);
    }
    if (rve_sync(a, 1) || rve_sync(b, 1) ||
        RK_MPI_IVE_LKOpticalFlowPyr(&handle, src, dst, &from, &to, &status, &error, &ctrl, true))
        return 0;
    if (rve_sync(b, 0) || rve_sync(ADDRESS(status), 0) || rve_sync(ADDRESS(error), 0))
        return 0;
    const uint8_t *ok = ADDRESS(status);
    const uint16_t *err = ADDRESS(error);
    for (int i = 0; i < count; ++i) {
        points[i].u = b[i].s25q7X / 128.f;
        points[i].v = b[i].s25q7Y / 128.f;
        points[i].error = ok[i] ? err[i] / 128.f : INFINITY;
    }
    if (rve_sync(b, 1) || rve_sync(ADDRESS(status), 1) || rve_sync(ADDRESS(error), 1))
        return 0;
    return 1;
}

int rve_flow(const struct Pyramid *key, struct Flow *points, int count, int reverse)
{
    if (upload(other, key, sizeof(*key)))
        return 0;
    for (int i = 0; i < 4; ++i) {
        previous[i] = current[i];
        previous[i].au64PhyAddr[0] += other.u64PhyAddr - left.u64PhyAddr;
        previous[i].au64VirAddr[0] += other.u64VirAddr - left.u64VirAddr;
    }
    return reverse ? flow(current, previous, points, count) : flow(previous, current, points, count);
}

int rve_stereo(const uint8_t *right, struct Flow *points, int count)
{
    return build(right, other, previous) && flow(current, previous, points, count);
}
