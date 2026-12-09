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
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

// ---- wire protocol (mirror of makiwm-dock-ipc) ----
#define PROTOCOL_VERSION 1
#define MAX_BODY_LEN 256
#define MAX_CLIENTS 8
#define FRAME_BUF_SIZE (4 + MAX_BODY_LEN)
#define CAP_MOVE (1u << 0)
#define CAP_MOVE_TO_SPACE (1u << 1)
#define CAP_OPACITY (1u << 2)
#define CAP_SHADOW (1u << 3)
#define CAP_SLIDE (1u << 5)

#define OP_HANDSHAKE 0x01
#define OP_MOVE_WINDOW 0x10
#define OP_MOVE_WINDOW_TO_SPACE 0x11
#define OP_SET_OPACITY 0x12
#define OP_SET_SHADOW 0x13
#define OP_SLIDE_WINDOW 0x15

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

typedef struct {
    double a, b, c, d, tx, ty;
} mk_affine;

#ifndef MAKIWM_DOCK_STANDALONE
#include <CoreFoundation/CoreFoundation.h>
#include <math.h>

extern int SLSMainConnectionID(void);
extern int SLSMoveWindow(int cid, uint32_t wid, mk_point *point);
extern int SLSMoveWindowWithGroup(int cid, uint32_t wid, mk_point *point);
extern void SLSMoveWindowsToManagedSpace(int cid, CFArrayRef window_list, uint64_t sid);
extern int SLSSetWindowAlpha(int cid, uint32_t wid, float alpha);
extern int SLSSetWindowTags(int cid, uint32_t wid, const uint64_t *tags, int maxTagSize);
extern int SLSClearWindowTags(int cid, uint32_t wid, const uint64_t *tags, int maxTagSize);
extern int SLSGetWindowTransform(int cid, uint32_t wid, mk_affine *out);
extern int SLSSetWindowTransform(int cid, uint32_t wid, mk_affine transform);

// Moves another app's window with no on-screen/menu-bar clamping, using the Dock's connection.
// Also ensures WindowServer's transform stays in sync with (-x, -y) in case a prior transform
// left the visual surface detached from the window's bounds.
static int move_window(uint32_t wid, int32_t x, int32_t y) {
    mk_point p = {(double)x, (double)y};
    int cid = SLSMainConnectionID();
    int ok = (SLSMoveWindowWithGroup(cid, wid, &p) == 0) || (SLSMoveWindow(cid, wid, &p) == 0);
    if (ok) {
        mk_affine cur;
        if (SLSGetWindowTransform(cid, wid, &cur) == 0) {
            double want_tx = -(double)x;
            double want_ty = -(double)y;
            if (cur.a != 1.0 || cur.b != 0.0 || cur.c != 0.0 || cur.d != 1.0 ||
                fabs(cur.tx - want_tx) > 1.0 || fabs(cur.ty - want_ty) > 1.0) {
                mk_affine fix = {1.0, 0.0, 0.0, 1.0, want_tx, want_ty};
                SLSSetWindowTransform(cid, wid, fix);
            }
        }
    }
    return ok;
}

// Moves another app's window to the target managed desktop Space using the Dock's connection.
static int move_window_to_space(uint32_t wid, uint64_t space_id) {
    if (wid == 0 || space_id == 0) {
        return 0;
    }
    int32_t wid_i32 = (int32_t)wid;
    CFNumberRef num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &wid_i32);
    if (!num) {
        return 0;
    }
    const void *values[1] = {num};
    CFArrayRef arr = CFArrayCreate(kCFAllocatorDefault, values, 1, &kCFTypeArrayCallBacks);
    if (!arr) {
        CFRelease(num);
        return 0;
    }
    SLSMoveWindowsToManagedSpace(SLSMainConnectionID(), arr, space_id);
    CFRelease(arr);
    CFRelease(num);
    return 1;
}

// Sets another app's window alpha (0.0 = invisible, 1.0 = opaque) via the Dock's connection.
static int set_opacity(uint32_t wid, float opacity) {
    if (wid == 0) {
        return 0;
    }
    return SLSSetWindowAlpha(SLSMainConnectionID(), wid, opacity) == 0;
}

// Turns another app's native WindowServer drop shadow on or off via the Dock's connection.
// Bit 35 (1 << 3 in the upper 32-bit word of the 64-bit tag mask) disables the window shadow;
// clearing it restores the default shadow.
static int set_shadow(uint32_t wid, int shadow) {
    if (wid == 0) {
        return 0;
    }
    uint64_t tag = 1ULL << 35;
    int cid = SLSMainConnectionID();
    int err = shadow ? SLSClearWindowTags(cid, wid, &tag, 64)
                     : SLSSetWindowTags(cid, wid, &tag, 64);
    return err == 0;
}

// Visually slides a window's top-left corner to (x, y) in global screen coordinates using a
// WindowServer transform without moving its AppKit backing bounds. This lets animations glide
// cleanly above the menu bar and past screen edges at 120 fps with zero AppKit snap-back, zero
// 32 px bottom strip, and zero AXMoved feedback. Calling move_window(wid, x, y) on settle moves
// backing bounds to (x, y) and resets the transform to exact identity (-x, -y).
static int slide_window(uint32_t wid, int32_t x, int32_t y) {
    if (wid == 0) {
        return 0;
    }
    mk_affine t = {1.0, 0.0, 0.0, 1.0, -(double)x, -(double)y};
    return SLSSetWindowTransform(SLSMainConnectionID(), wid, t) == 0;
}
#else
// Self-test build: record the calls instead of calling SkyLight.
#include <stdio.h>
static int move_window(uint32_t wid, int32_t x, int32_t y) {
    printf("STUB move wid=%u x=%d y=%d\n", wid, x, y);
    fflush(stdout);
    return 1;
}

static int move_window_to_space(uint32_t wid, uint64_t space_id) {
    printf("STUB move_to_space wid=%u space=%llu\n", wid, (unsigned long long)space_id);
    fflush(stdout);
    return 1;
}

static int set_opacity(uint32_t wid, float opacity) {
    printf("STUB opacity wid=%u alpha=%.3f\n", wid, opacity);
    fflush(stdout);
    return 1;
}

static int set_shadow(uint32_t wid, int shadow) {
    printf("STUB shadow wid=%u shadow=%d\n", wid, shadow);
    fflush(stdout);
    return 1;
}

static int slide_window(uint32_t wid, int32_t x, int32_t y) {
    printf("STUB slide wid=%u x=%d y=%d\n", wid, x, y);
    fflush(stdout);
    return 1;
}
#endif

// ---- little-endian readers (bounds already checked by the caller) ----
static uint32_t rd_u32(const uint8_t *b) {
    return (uint32_t)b[0] | ((uint32_t)b[1] << 8) | ((uint32_t)b[2] << 16) | ((uint32_t)b[3] << 24);
}
static int32_t rd_i32(const uint8_t *b) { return (int32_t)rd_u32(b); }
static uint64_t rd_u64(const uint8_t *b) {
    return (uint64_t)rd_u32(b) | ((uint64_t)rd_u32(b + 4) << 32);
}
static float rd_f32(const uint8_t *b) {
    uint32_t bits = rd_u32(b);
    float f;
    memcpy(&f, &bits, sizeof(f));
    return f;
}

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
    uint32_t off = 0;
    while (off < 4) {
        ssize_t n = write(fd, header + off, 4 - off);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            return -1;
        }
        off += (uint32_t)n;
    }
    off = 0;
    while (off < len) {
        ssize_t n = write(fd, body + off, len - off);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            return -1;
        }
        off += (uint32_t)n;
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
            wr_u32(resp + 3, CAP_MOVE | CAP_MOVE_TO_SPACE | CAP_OPACITY | CAP_SHADOW | CAP_SLIDE);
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
        case OP_MOVE_WINDOW_TO_SPACE:
            // opcode + u32 wid + u64 space = 13 bytes
            if (len != 13) {
                resp[0] = RESP_ERROR;
                resp[1] = ERR_BAD_REQUEST;
                return write_frame(fd, resp, 2);
            }
            {
                uint32_t wid = rd_u32(body + 1);
                uint64_t space = rd_u64(body + 5);
                resp[0] = RESP_OK;
                if (!move_window_to_space(wid, space)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_FAILED;
                    return write_frame(fd, resp, 2);
                }
                return write_frame(fd, resp, 1);
            }
        case OP_SET_OPACITY:
            // opcode + u32 wid + f32 opacity = 9 bytes
            if (len != 9) {
                resp[0] = RESP_ERROR;
                resp[1] = ERR_BAD_REQUEST;
                return write_frame(fd, resp, 2);
            }
            {
                uint32_t wid = rd_u32(body + 1);
                float opacity = rd_f32(body + 5);
                if (!(opacity >= 0.0f && opacity <= 1.0f)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_BAD_REQUEST;
                    return write_frame(fd, resp, 2);
                }
                resp[0] = RESP_OK;
                if (!set_opacity(wid, opacity)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_FAILED;
                    return write_frame(fd, resp, 2);
                }
                return write_frame(fd, resp, 1);
            }
        case OP_SET_SHADOW:
            // opcode + u32 wid + u8 shadow = 6 bytes
            if (len != 6 || body[5] > 1) {
                resp[0] = RESP_ERROR;
                resp[1] = ERR_BAD_REQUEST;
                return write_frame(fd, resp, 2);
            }
            {
                uint32_t wid = rd_u32(body + 1);
                int shadow = body[5] != 0;
                resp[0] = RESP_OK;
                if (!set_shadow(wid, shadow)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_FAILED;
                    return write_frame(fd, resp, 2);
                }
                return write_frame(fd, resp, 1);
            }
        case OP_SLIDE_WINDOW:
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
                if (!slide_window(wid, x, y)) {
                    resp[0] = RESP_ERROR;
                    resp[1] = ERR_FAILED;
                    return write_frame(fd, resp, 2);
                }
                return write_frame(fd, resp, 1);
            }
        default:
            // Order is a later subtask.
            resp[0] = RESP_ERROR;
            resp[1] = ERR_UNSUPPORTED;
            return write_frame(fd, resp, 2);
    }
}

typedef struct {
    int fd;
    uint8_t buf[FRAME_BUF_SIZE];
    uint32_t used;
} client_t;

static void close_client(client_t *c) {
    if (c->fd >= 0) {
        close(c->fd);
        c->fd = -1;
    }
    c->used = 0;
}

// Reads available bytes from a client and dispatches every complete frame. Closes the slot on EOF,
// oversize frame, or write failure.
static void pump_client(client_t *c) {
    for (;;) {
        if (c->used >= FRAME_BUF_SIZE) {
            close_client(c);
            return;
        }
        ssize_t n = recv(c->fd, c->buf + c->used, FRAME_BUF_SIZE - c->used, MSG_DONTWAIT);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                return;
            }
            close_client(c);
            return;
        }
        if (n == 0) {
            close_client(c);
            return;
        }
        c->used += (uint32_t)n;

        while (c->used >= 4) {
            uint32_t len = rd_u32(c->buf);
            if (len > MAX_BODY_LEN) {
                close_client(c);
                return;
            }
            uint32_t frame_len = 4 + len;
            if (c->used < frame_len) {
                break;
            }
            if (handle_body(c->fd, c->buf + 4, len) != 0) {
                close_client(c);
                return;
            }
            uint32_t rem = c->used - frame_len;
            if (rem > 0) {
                memmove(c->buf, c->buf + frame_len, rem);
            }
            c->used = rem;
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

static void configure_client_fd(int fd) {
    // Prevent SIGPIPE from killing the Dock if a client disconnects mid-write.
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
    // Bound writes so a wedged client can't stall other clients.
    struct timeval tv = {.tv_sec = 0, .tv_usec = 50000};
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
}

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
    if (listen(srv, MAX_CLIENTS) != 0) {
        close(srv);
        return NULL;
    }

    client_t clients[MAX_CLIENTS];
    for (int i = 0; i < MAX_CLIENTS; i++) {
        clients[i].fd = -1;
        clients[i].used = 0;
    }

    // Serve multiple concurrent clients (e.g. the daemon holding a persistent connection while
    // `makiwm plugin status` probes) without spawning extra threads inside the Dock.
    for (;;) {
        struct pollfd pfds[1 + MAX_CLIENTS];
        int slot_for[1 + MAX_CLIENTS];
        nfds_t nfds = 0;

        pfds[nfds].fd = srv;
        pfds[nfds].events = POLLIN;
        pfds[nfds].revents = 0;
        slot_for[nfds] = -1;
        nfds++;

        for (int i = 0; i < MAX_CLIENTS; i++) {
            if (clients[i].fd >= 0) {
                pfds[nfds].fd = clients[i].fd;
                pfds[nfds].events = POLLIN;
                pfds[nfds].revents = 0;
                slot_for[nfds] = i;
                nfds++;
            }
        }

        int ready = poll(pfds, nfds, -1);
        if (ready < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }

        if (pfds[0].revents & POLLIN) {
            int fd = accept(srv, NULL, NULL);
            if (fd < 0) {
                if (!errno_is_retryable()) {
                    break;
                }
            } else {
                configure_client_fd(fd);
                int placed = 0;
                for (int i = 0; i < MAX_CLIENTS; i++) {
                    if (clients[i].fd < 0) {
                        clients[i].fd = fd;
                        clients[i].used = 0;
                        placed = 1;
                        break;
                    }
                }
                if (!placed) {
                    close(fd);
                }
            }
        }

        for (nfds_t k = 1; k < nfds; k++) {
            short re = pfds[k].revents;
            if (re == 0) {
                continue;
            }
            client_t *c = &clients[slot_for[k]];
            if (re & POLLIN) {
                pump_client(c);
            }
            if (c->fd >= 0 && (re & (POLLHUP | POLLERR | POLLNVAL))) {
                close_client(c);
            }
        }
    }

    for (int i = 0; i < MAX_CLIENTS; i++) {
        close_client(&clients[i]);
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
