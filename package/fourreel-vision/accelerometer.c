#define _POSIX_C_SOURCE 200809L
#include "vision.h"

#include <math.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

static struct {
    pthread_mutex_t lock;
    pthread_t thread;
    char path[128];
    double values[3];
    int valid, stop, started;
} accelerometer = {.lock = PTHREAD_MUTEX_INITIALIZER};

static int read_number(const char *path, double *value)
{
    FILE *input = fopen(path, "r");
    if (!input)
        return -1;
    int result = fscanf(input, "%lf", value);
    fclose(input);
    return result == 1 && isfinite(*value) ? 0 : -1;
}

static void find_accelerometer(void)
{
    for (int i = 0; i < 16; ++i) {
        char path[160];
        snprintf(path, sizeof(path), "/sys/bus/iio/devices/iio:device%d/name", i);
        FILE *input = fopen(path, "r");
        if (!input)
            continue;
        char name[64] = {0};
        int found = fgets(name, sizeof(name), input) && strstr(name, "lis2hh12");
        fclose(input);
        if (found) {
            snprintf(accelerometer.path, sizeof(accelerometer.path),
                     "/sys/bus/iio/devices/iio:device%d", i);
            return;
        }
    }
}

static int read_accelerometer(double values[3])
{
    if (!accelerometer.path[0])
        return -1;
    const char *axis[3] = {"x", "y", "z"};
    for (int i = 0; i < 3; ++i) {
        char path[192];
        double raw, scale;
        snprintf(path, sizeof(path), "%s/in_accel_%s_raw", accelerometer.path,
                 axis[i]);
        if (read_number(path, &raw) < 0)
            return -1;
        snprintf(path, sizeof(path), "%s/in_accel_%s_scale", accelerometer.path,
                 axis[i]);
        if (read_number(path, &scale) < 0)
            return -1;
        values[i] = raw * scale;
    }
    return 0;
}

/* The IIO driver's one-shot reads sleep for sensor startup on every axis.
 * Never perform them in the capture event loop. */
static void *accelerometer_worker(void *argument)
{
    (void)argument;
    for (;;) {
        pthread_mutex_lock(&accelerometer.lock);
        int stop = accelerometer.stop;
        pthread_mutex_unlock(&accelerometer.lock);
        if (stop)
            break;
        double values[3];
        int valid = read_accelerometer(values) == 0;
        pthread_mutex_lock(&accelerometer.lock);
        accelerometer.valid = valid;
        if (valid)
            memcpy(accelerometer.values, values, sizeof(values));
        pthread_mutex_unlock(&accelerometer.lock);
        struct timespec interval = {.tv_sec = 1};
        nanosleep(&interval, NULL);
    }
    return NULL;
}

int cached_accelerometer(double values[3])
{
    pthread_mutex_lock(&accelerometer.lock);
    int valid = accelerometer.valid;
    memcpy(values, accelerometer.values, sizeof(accelerometer.values));
    pthread_mutex_unlock(&accelerometer.lock);
    return valid ? 0 : -1;
}

void accelerometer_start(void)
{
    find_accelerometer();
    if (!accelerometer.path[0])
        return;

    pthread_attr_t attr;
    int result = pthread_attr_init(&attr);
    if (!result) {
        result = pthread_attr_setstacksize(&attr, 64 * 1024);
        if (!result)
            result = pthread_create(&accelerometer.thread, &attr, accelerometer_worker, NULL);
        pthread_attr_destroy(&attr);
    }
    accelerometer.started = result == 0;
    if (result)
        fprintf(stderr, "accelerometer worker: %s\n", strerror(result));
}

void accelerometer_stop(void)
{
    if (!accelerometer.started)
        return;
    pthread_mutex_lock(&accelerometer.lock);
    accelerometer.stop = 1;
    pthread_mutex_unlock(&accelerometer.lock);
    pthread_join(accelerometer.thread, NULL);
}
