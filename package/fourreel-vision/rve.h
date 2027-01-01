#ifndef FOURREEL_RVE_H
#define FOURREEL_RVE_H

#include "vision.h"
#include <rve/rk_mpi_ive.h>

/* RVE rounds each row up to a multiple of 16 bytes. Keyframes live in
 * regular RAM. Only the two images being matched need DMA memory. */
#define RVE_STRIDE(w) (((w) + 15) & ~15)
#define RVE_POINTS 500

struct Pyramid {
    uint8_t full[PIXELS], half[PIXELS / 4];
    uint8_t quarter[DEPTH_H / 4][RVE_STRIDE(DEPTH_W / 4)];
    /* LK reads the last partial row even though the SDK reports 17 rows. */
    uint8_t eighth[(DEPTH_H + 7) / 8][RVE_STRIDE(DEPTH_W / 8)];
};

struct Flow {
    float x, y, u, v, error;
};

IVE_MEM_INFO_S rve_alloc(unsigned size);
int rve_sync(void *address, int end);
void rve_free_all(void);

const struct Pyramid *rve_pyramid(const uint8_t *image);
const uint32_t *rve_corners(unsigned *count);
int rve_flow(const struct Pyramid *key, struct Flow *points, int count, int reverse);
int rve_stereo(const uint8_t *right, struct Flow *points, int count);
void rve_stop(void);

#endif
