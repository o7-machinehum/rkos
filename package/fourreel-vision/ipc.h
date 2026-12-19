#ifndef FOURREEL_IPC_H
#define FOURREEL_IPC_H

#include <poll.h>
#include "vision.h"

/* Reserve one listener and a bounded number of in-flight frame copies. */
#define IPC_CLIENTS 3
#define IPC_FDS (1 + IPC_CLIENTS)

int ipc_open(struct pollfd fds[IPC_FDS]);
void ipc_service(struct pollfd fds[IPC_FDS], struct Vision *state);
void ipc_close(struct pollfd fds[IPC_FDS]);

#endif
