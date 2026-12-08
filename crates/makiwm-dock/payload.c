// makiwm's Dock plug-in payload (MAKI-65 / MAKI-67).
//
// Compiled with clang as an *arm64e* dylib and loaded into Dock.app. The Dock is arm64e and only
// loads arm64e libraries, which is why this is C and not Rust (stable Rust can't emit arm64e).
//
// On load it opens the Unix socket at ~/Library/Application Support/makiwm/dock.sock, speaks the
// makiwm-dock-ipc wire protocol, and moves windows through the Dock's own privileged SkyLight
// connection. The wire format MUST stay in step with crates/makiwm-dock-ipc/src/lib.rs; the
// constants below mirror it.
//
// It runs inside someone else's process, so it is careful never to crash the Dock: the
// constructor only spawns a detached thread, every read is bounds-checked, and a bad request is
// answered with an error rather than acted on.
//
// Build:  see build.sh  (clang -arch arm64e -dynamiclib -framework SkyLight ...)

#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

// ---- wire protocol (mirror of makiwm-dock-ipc) ----
#define PROTOCOL_VERSION 1
#define MAX_BODY_LEN 256
#define CAP_MOVE (1u << 0)

#define OP_HANDSHAKE 0x01
#define OP_MOVE_WINDOW 0x10

// RESP_* names (not R_*) avoid clashing with the POSIX R_OK macro from <unistd.h>.
#define RESP_HANDSHAKE 0x81
#define RESP_OK 0x82
#define RESP_ERROR 0x83

#define ERR_NO_SUCH_WINDOW 1
#define ERR_UNSUPPORTED 2
#define ERR_BAD_REQUEST 3
#define ERR_FAILED 4

// ---- SkyLight (the real move); stubbed out in the standalone self-test ----
typedef struct {
    double x;
    double y;
} mk_point;

#ifndef MAKIWM_DOCK_STANDALONE
extern int SLSMainConnectionID(void);
extern int SLSMoveWindow(int cid, uint32_t wid, mk_point *point);
extern int SLSMoveWindowWithGroup(int cid, uint32_t wid, mk_point *point);

// Moves another app's window with no on-screen/menu-bar clamping, using the Dock's connection.
static int move_window(uint32_t wid, int32_t x, int32_t y) {
    mk_point p = {(double)x, (double)y};
    int cid = SLSMainConnectionID();
    if (SLSMoveWindowWithGroup(cid, wid, &p) == 0) {
        return 1;
    }
    return SLSMoveWindow(cid, wid, &p) == 0;
}
#else
// Self-test build: record the move instead of calling SkyLight.
#include <stdio.h>
static int move_window(uint32_t wid, int32_t x, int32_t y) {
    printf("STUB move wid=%u x=%d y=%d\n", wid, x, y);
    fflush(stdout);
    return 1;
}
#endif

// ---- little-endian readers (bounds already checked by the caller) ----
static uint32_t rd_u32(const uint8_t *b) {
    return (uint32_t)b[0] | ((uint32_t)b[1] << 8) | ((uint32_t)b[2] << 16) | ((uint32_t)b[3] << 24);
}
static int32_t rd_i32(const uint8_t *b) { return (int32_t)rd_u32(b); }

static void wr_u16(uint8_t *b, uint16_t v) {
    b[0] = (uint8_t)v;
    b[1] = (uint8_t)(v >> 8);
}
static void wr_u32(uint8_t *b, uint32_t v) {
    b[0] = (uint8_t)v;
    b[1] = (uint8_t)(v >> 8);
    b[2] = (uint8_t)(v >> 16);
    b[3] = (uint8_t)(v >> 24);
}

// Writes a framed message (4-byte LE length + body). Returns 0 on success.
static int write_frame(int fd, const uint8_t *body, uint32_t len) {
    uint8_t header[4];
    wr_u32(header, len);
    if (write(fd, header, 4) != 4) {
        return -1;
    }
    uint32_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, body + off, len - off);
        if (n <= 0) {
            return -1;
        }
        off += (uint32_t)n;
    }
    return 0;
}

// Reads exactly n bytes. Returns 0 on success, -1 on EOF/error.
static int read_exact(int fd, uint8_t *buf, uint32_t n) {
    uint32_t off = 0;
    while (off < n) {
        ssize_t r = read(fd, buf + off, n - off);
        if (r <= 0) {
            return -1;
        }
        off += (uint32_t)r;
    }
    return 0;
}

// Handles one request body, writing the response. Returns 0 to keep the connection open.
static int handle_body(int fd, const uint8_t *body, uint32_t len) {
    uint8_t resp[8];
    if (len == 0) {
        resp[0] = RESP_ERROR;
        resp[1] = ERR_BAD_REQUEST;
        return write_frame(fd, resp, 2);
    }
    switch (body[0]) {
        case OP_HANDSHAKE:
            resp[0] = RESP_HANDSHAKE;
            wr_u16(resp + 1, PROTOCOL_VERSION);
            wr_u32(resp + 3, CAP_MOVE);
            return write_frame(fd, resp, 7);
        case OP_MOVE_WINDOW:
            // opcode + u32 wid + i32 x + i32 y = 13 bytes
            if (len != 13) {
                resp[0] = RESP_ERROR;
                resp[1] = ERR_BAD_REQUEST;
                return write_frame(fd, resp, 2);
            }
            {
                uint32_t wid = rd_u32(body + 1);
                int32_t x = rd_i32(body + 5);
                int32_t y = rd_i32(body + 9);
                resp[0] = RESP_OK;
                if (!move_window(wid, x, y)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_FAILED;
                    return write_frame(fd, resp, 2);
                }
                return write_frame(fd, resp, 1);
            }
        default:
            // Everything else (move-to-space, opacity, shadow, order) is a later subtask.
            resp[0] = RESP_ERROR;
            resp[1] = ERR_UNSUPPORTED;
            return write_frame(fd, resp, 2);
    }
}

// Serves one connection until the peer disconnects.
static void handle_conn(int fd) {
    for (;;) {
        uint8_t header[4];
        if (read_exact(fd, header, 4) != 0) {
            return;
        }
        uint32_t len = rd_u32(header);
        if (len > MAX_BODY_LEN) {
            return;
        }
        uint8_t body[MAX_BODY_LEN];
        if (len > 0 && read_exact(fd, body, len) != 0) {
            return;
        }
        if (handle_body(fd, body, len) != 0) {
            return;
        }
    }
}

// Builds ~/Library/Application Support/makiwm/dock.sock into out (size cap). Returns 0 on success.
static int socket_path(char *out, size_t cap) {
    const char *home = getenv("HOME");
    if (!home || !*home) {
        return -1;
    }
    int n = snprintf(out, cap, "%s/Library/Application Support/makiwm/dock.sock", home);
    return (n > 0 && (size_t)n < cap) ? 0 : -1;
}

static void make_parent_dir(void) {
    const char *home = getenv("HOME");
    if (!home || !*home) {
        return;
    }
    char dir[1024];
    if (snprintf(dir, sizeof(dir), "%s/Library/Application Support/makiwm", home) >= (int)sizeof(dir)) {
        return;
    }
    mkdir(dir, 0755);  // ignore failure (already exists)
}

static int errno_is_retryable(void) { return errno == EINTR || errno == ECONNABORTED; }

static void *serve_thread(void *arg) {
    (void)arg;
    char path[1024];
    if (socket_path(path, sizeof(path)) != 0) {
        return NULL;
    }
    make_parent_dir();
    unlink(path);  // clear any stale socket from a previous load

    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0) {
        return NULL;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);
    if (bind(srv, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(srv);
        return NULL;
    }
    chmod(path, 0600);
    if (listen(srv, 4) != 0) {
        close(srv);
        return NULL;
    }
    for (;;) {
        int fd = accept(srv, NULL, NULL);
        if (fd < 0) {
            if (errno_is_retryable()) {
                continue;
            }
            break;
        }
        handle_conn(fd);
        close(fd);
    }
    close(srv);
    return NULL;
}


#ifndef MAKIWM_DOCK_STANDALONE
// Runs when the Dock dlopens us. Spawn a detached server thread and return at once.
__attribute__((constructor)) static void makiwm_dock_init(void) {
    pthread_t t;
    if (pthread_create(&t, NULL, serve_thread, NULL) == 0) {
        pthread_detach(t);
    }
}
#else
// Self-test: run the server in the foreground (plain arch, SLS stubbed) so a host-side test can
// drive it over the socket.
int main(void) {
    serve_thread(NULL);
    return 0;
}
#endif
