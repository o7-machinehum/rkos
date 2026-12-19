#define _GNU_SOURCE
#include "ipc.h"

#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define CLIENT_TIMEOUT_MS 2000

struct Client {
    struct VisionRequest request;
    size_t received;
    uint8_t *output;
    size_t length;
    size_t sent;
    int64_t deadline_ms;
};

static struct Client clients[IPC_CLIENTS];

/* Only remove a stale socket. Never take a live daemon's address on restart. */
static int bind_socket(int fd, const struct sockaddr_un *address)
{
    const struct sockaddr *addr = (const struct sockaddr *)address;
    if (bind(fd, addr, sizeof(*address)) == 0)
        return 0;
    if (errno != EADDRINUSE)
        return -1;

    struct stat info;
    if (lstat(address->sun_path, &info) < 0 || !S_ISSOCK(info.st_mode)) {
        errno = EADDRINUSE;
        return -1;
    }
    int probe = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (probe < 0)
        return -1;
    int stale = connect(probe, addr, sizeof(*address)) < 0 && errno == ECONNREFUSED;
    close(probe);
    if (!stale) {
        errno = EADDRINUSE;
        return -1;
    }
    if (unlink(address->sun_path) < 0)
        return -1;
    return bind(fd, addr, sizeof(*address));
}

int ipc_open(struct pollfd fds[IPC_FDS])
{
    const struct sockaddr_un address = {.sun_family = AF_UNIX, .sun_path = VISION_SOCKET};
    int listener = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (listener < 0)
        return -1;
    /* Restrict sensor controls to processes running as the service user. */
    mode_t previous = umask(0077);
    int result = bind_socket(listener, &address);
    umask(previous);
    if (result < 0 || listen(listener, IPC_CLIENTS) < 0) {
        int error = errno;
        close(listener);
        errno = error;
        return -1;
    }
    fds[0] = (struct pollfd){.fd = listener, .events = POLLIN};
    for (int i = 1; i < IPC_FDS; ++i)
        fds[i].fd = -1;
    return 0;
}

static void disconnect(struct pollfd *fd, struct Client *client)
{
    close(fd->fd);
    fd->fd = -1;
    free(client->output);
    *client = (struct Client){0};
}

static int would_retry(void)
{
    return errno == EAGAIN || errno == EINTR;
}

/* Copy the reply before returning to capture, which reuses the image buffers. */
static int prepare_reply(struct Client *client, struct Reply reply)
{
    if (reply.length > VISION_MAX_PAYLOAD)
        return -1;
    struct VisionReply header = {VISION_VERSION, reply.result, reply.length};
    client->length = sizeof(header) + reply.length;
    client->output = malloc(client->length);
    if (!client->output)
        return -1;
    memcpy(client->output, &header, sizeof(header));
    if (reply.length)
        memcpy(client->output + sizeof(header), reply.data, reply.length);
    return 0;
}

/* Never wait for a reader. A focus frame can exceed the kernel socket buffer. */
static int service_client(struct pollfd *fd, struct Client *client, struct Vision *state)
{
    if (!client->output) {
        uint8_t *input = (uint8_t *)&client->request;
        ssize_t count = recv(fd->fd, input + client->received,
                             sizeof(client->request) - client->received, 0);
        if (count <= 0)
            return count < 0 && would_retry();
        client->received += count;
        if (client->received < sizeof(client->request))
            return 1;
        if (prepare_reply(client, run_command(state, &client->request)) < 0)
            return 0;
        fd->events = POLLOUT;
    }
    ssize_t count = send(fd->fd, client->output + client->sent,
                         client->length - client->sent, MSG_NOSIGNAL);
    if (count <= 0)
        return count < 0 && would_retry();
    client->sent += count;
    return client->sent < client->length;
}

void ipc_service(struct pollfd fds[IPC_FDS], struct Vision *state)
{
    int64_t now = monotonic_ms();
    /* Serve requests queued during depth computation before the next pair.
     * Poll the listener only while a slot is free. All sockets are nonblocking. */
    fds[0].events = 0;
    for (int i = 0; i < IPC_CLIENTS; ++i) {
        struct pollfd *fd = &fds[i + 1];
        struct Client *client = &clients[i];
        if (fd->fd < 0) {
            int peer = accept4(fds[0].fd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
            if (peer < 0) {
                fds[0].events = POLLIN;
                continue;
            }
            *fd = (struct pollfd){.fd = peer, .events = POLLIN};
            client->deadline_ms = now + CLIENT_TIMEOUT_MS;
        }
        if (now >= client->deadline_ms || !service_client(fd, client, state)) {
            disconnect(fd, client);
            fds[0].events = POLLIN;
        }
    }
}

void ipc_close(struct pollfd fds[IPC_FDS])
{
    for (int i = 0; i < IPC_CLIENTS; ++i)
        if (fds[i + 1].fd >= 0)
            disconnect(&fds[i + 1], &clients[i]);
    unlink(VISION_SOCKET);
    close(fds[0].fd);
}
