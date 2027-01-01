#define _POSIX_C_SOURCE 200809L
#include "ipc.h"
#include "rve.h"

#include <errno.h>
#include <signal.h>
#include <stdio.h>

static volatile sig_atomic_t stopping;

static void on_signal(int signal_number)
{
    (void)signal_number;
    stopping = 1;
}

static void service_cameras(struct Vision *state, const struct pollfd cameras[2])
{
    for (int i = 0; i < 2 && state->capture; ++i) {
        if (cameras[i].revents & (POLLIN | POLLERR | POLLHUP))
            camera_drain(state, i);
        if (state->cameras[i].fd >= 0 &&
            monotonic_ms() - state->cameras[i].last_frame_ms > 2000) {
            snprintf(state->error, sizeof(state->error),
                     "camera %d: no valid frames for 2 seconds", i);
            capture_stop(state);
        }
    }
}

static int capture_loop(struct Vision *state, struct pollfd fds[IPC_FDS + 2])
{
    struct pollfd *cameras = fds + IPC_FDS;
    while (!stopping) {
        /* poll ignores the closed camera (-1) in single-sensor focus mode. */
        for (int i = 0; i < 2; ++i)
            cameras[i] = (struct pollfd){.fd = state->cameras[i].fd, .events = POLLIN};
        int timeout = state->replay.next_us ? replay_step(state) : 250;
        if (poll(fds, IPC_FDS + 2, timeout) < 0) {
            if (errno == EINTR)
                continue;
            perror("poll");
            return 1;
        }
        service_cameras(state, cameras);
        ipc_service(fds, state);
    }
    return 0;
}

static void start_vision(struct Vision *state)
{
    state->cameras[0].fd = state->cameras[1].fd = -1;
    state->exposure = 3000;
    state->gain = 128;
    state->auto_exposure = 1;
    images_init();
    settings_load(state);
    state->take = latest_take();
    slam_reset(&state->slam);
    accelerometer_start();
    if ((state->detection_enabled || state->slam.state != VISION_SLAM_OFF) &&
        capture_start(state) < 0)
        fprintf(stderr, "Starting stereo capture: %s\n", state->error);
}

int main(void)
{
    /* Assign defaults at startup so the frame arrays stay in zero-filled BSS. */
    static struct Vision state;
    struct pollfd fds[IPC_FDS + 2] = {0};
    if (ipc_open(fds) < 0) {
        perror(VISION_SOCKET);
        return 1;
    }
    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);
    start_vision(&state);

    int result = capture_loop(&state, fds);
    if (state.replay.file)
        fclose(state.replay.file);
    capture_stop(&state);
    rve_stop();
    accelerometer_stop();
    ipc_close(fds);
    return result;
}
