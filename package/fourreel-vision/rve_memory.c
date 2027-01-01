/* The vendor library expects Rockit MMZ for images and DRM for commands.
 * Back both interfaces with the RV1103 kernel's contiguous DMA heap. */
#define _GNU_SOURCE
#include "rve.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/dma-buf.h>
#include <linux/dma-heap.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

struct Block {
    struct Block *next;
    void *address;
    uint64_t physical;
    unsigned size;
    int fd;
};
static struct Block *blocks;

int RK_MPI_MMZ_Alloc(void **handle, uint32_t size, uint32_t flags)
{
    (void)flags;
    int heap = open("/dev/dma_heap/reserved", O_RDWR | O_CLOEXEC);
    if (heap < 0)
        return -1;
    struct dma_heap_allocation_data a = {.len = size, .fd_flags = O_RDWR | O_CLOEXEC};
    int ret = ioctl(heap, DMA_HEAP_IOCTL_ALLOC, &a);
    struct dma_heap_phys_data p = {.fd = a.fd};
    if (!ret && ioctl(heap, DMA_HEAP_IOCTL_GET_PHYS, &p) < 0) {
        close(a.fd);
        ret = -1;
    }
    close(heap);
    if (ret)
        return -1;
    struct Block *b = malloc(sizeof(*b));
    void *v = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, a.fd, 0);
    if (!b || v == MAP_FAILED) {
        if (v != MAP_FAILED)
            munmap(v, size);
        close(a.fd);
        free(b);
        return -1;
    }
    *b = (struct Block){blocks, v, p.paddr, size, a.fd};
    *handle = blocks = b;
    return 0;
}

int RK_MPI_MMZ_Free(void *handle)
{
    struct Block **cursor = &blocks;
    while (*cursor && *cursor != handle)
        cursor = &(*cursor)->next;
    struct Block *b = *cursor;
    if (!b)
        return -1;
    *cursor = b->next;
    munmap(b->address, b->size);
    close(b->fd);
    free(b);
    return 0;
}

void *RK_MPI_MB_VirAddr2Handle(void *address)
{
    for (struct Block *b = blocks; b; b = b->next)
        if ((uintptr_t)address - (uintptr_t)b->address < b->size)
            return b;
    return NULL;
}

uint64_t RK_MPI_MB_Handle2PhysAddr(struct Block *b) { return b->physical; }
void *RK_MPI_MB_Handle2VirAddr(struct Block *b) { return b->address; }
uint64_t RK_MPI_MMZ_GetSize(struct Block *b) { return b->size; }
int RK_MPI_MMZ_Handle2Fd(struct Block *b) { return b->fd; }

int rve_sync(void *address, int end)
{
    struct Block *b = RK_MPI_MB_VirAddr2Handle(address);
    if (!b)
        return -1;
    struct dma_buf_sync sync = {.flags = DMA_BUF_SYNC_RW | (end ? DMA_BUF_SYNC_END : DMA_BUF_SYNC_START)};
    int ret;
    do {
        ret = ioctl(b->fd, DMA_BUF_IOCTL_SYNC, &sync);
    } while (ret < 0 && errno == EINTR);
    return ret;
}

int RK_MPI_MMZ_FlushCacheVaddrStart(void *v, unsigned n, unsigned f)
{ (void)n; (void)f; return rve_sync(v, 0); }
int RK_MPI_MMZ_FlushCacheVaddrEnd(void *v, unsigned n, unsigned f)
{ (void)n; (void)f; return rve_sync(v, 1); }
int RVE_DRM_MmzFlush_Start(void *v, int fd) { (void)fd; return rve_sync(v, 0); }
int RVE_DRM_MmzFlush_End(void *v, int fd) { (void)fd; return rve_sync(v, 1); }
int RVE_SYS_MmzFlush_Start(void *v, int fd) { return RVE_DRM_MmzFlush_Start(v, fd); }
int RVE_SYS_MmzFlush_End(void *v, int fd) { return RVE_DRM_MmzFlush_End(v, fd); }
int rve_drm_init(void) { return 0; }
int rve_drm_deinit(void) { return 0; }

int RVE_DRM_MmzAlloc(uint64_t *physical, void **address, uint32_t size)
{
    void *handle;
    if (RK_MPI_MMZ_Alloc(&handle, size, 0))
        return -1;
    struct Block *b = handle;
    *physical = b->physical;
    *address = b->address;
    return 0;
}

int RVE_DRM_MmzFree(void *v) { return RK_MPI_MMZ_Free(RK_MPI_MB_VirAddr2Handle(v)); }

IVE_MEM_INFO_S rve_alloc(unsigned size)
{
    void *address;
    uint64_t physical;
    if (RVE_DRM_MmzAlloc(&physical, &address, size))
        return (IVE_MEM_INFO_S){0};
    return (IVE_MEM_INFO_S){physical, (uintptr_t)address, size, 0};
}

void rve_free_all(void)
{
    while (blocks)
        RK_MPI_MMZ_Free(blocks);
}

/* uClibc assertion entry point used by the static SDK. */
_Noreturn void __assert(const char *expr, const char *file, unsigned line, const char *fn)
{
    fprintf(stderr, "RVE assertion %s in %s (%s:%u)\n", expr, fn, file, line);
    abort();
}
