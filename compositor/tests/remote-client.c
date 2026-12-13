/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * remote-client.c — the remote-desktop (C16) test client.
 *
 * A Wayland client that acts as a remote-desktop client: it binds
 * `zwlr_virtual_pointer_manager_v1` (pointer injection),
 * `ext-image-copy-capture` (screencast) and
 * `zwp_virtual_keyboard_manager_v1` (key injection), and drives
 * the compositor the way a remote-access transport daemon would.
 * The app window under test is test-client.c (the M1 window:
 * 800x300 at (1,41), subsurface A red at (100,100), B blue at
 * (600,100), the empty desktop's clear colour (13,13,20) at
 * (1000,700)).
 *
 * Usage: remote-client <case>
 *
 *   global-advertised  bind the three managers, create a virtual
 *                  pointer + an ext session + a virtual keyboard:
 *                  the manager is advertised at v2 and all three
 *                  objects create.
 *   inject-motion  motion_absolute onto the M1 window: the app must
 *                  see PTR ENTER (the check reads the app log).
 *   inject-click   motion_absolute + BTN_LEFT press/release on the
 *                  M1 window: the app must see PTR BUTTON pressed
 *                  + released.
 *   inject-key     virtual-keyboard key 30 press/release: the app
 *                  must see KEY key=30 pressed + released (runs
 *                  after inject-click, which focuses the window).
 *   inject-scroll  motion_absolute onto the window, then axis +
 *                  axis_discrete + frame: the app must see PTR
 *                  AXIS, and the compositor must log AXIS VERTICAL.
 *   capture        ext output source + session + frame + capture:
 *                  the same three scene pixels as screencopy S4.
 *   wlr-no-session wlr capture_output + copy: the one-shot capture
 *                  completes with the right pixels — and creates
 *                  NO remote session (the check reads remote-state).
 *   disconnect-clean
 *                  press BTN_LEFT and destroy the virtual pointer
 *                  WITHOUT releasing: the app must still see a
 *                  PTR BUTTON released (release-on-destroy), and
 *                  the session must end when the client exits.
 *   revoke         create a pointer + an ext session, then wait to
 *                  be disconnected: the check sends remote-revoke
 *                  over the bridge while this client runs, and the
 *                  client must log REMOTE DISCONNECTED and exit 0.
 *
 * Exit 0 when the case passes, 1 otherwise. Every case prints
 * "REMOTE <case> PASS" or "REMOTE <case> FAIL: <detail>".
 *
 * The client reads the output size from the wl_output (1280x800 in
 * the check) and the ext session's buffer_size event, so it does not
 * hard-code the output size — only the scene's pixel positions and
 * the pointer target (output (200,150), inside subsurface A).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#include "ext-image-capture-source-v1-client-protocol.h"
#include "ext-image-copy-capture-v1-client-protocol.h"
#include "wlr-screencopy-unstable-v1-client-protocol.h"
#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"
#include "virtual-keyboard-unstable-v1-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_output *g_output = NULL;
static struct wl_seat *g_seat = NULL;
static struct zwlr_virtual_pointer_manager_v1 *g_vp_manager = NULL;
static uint32_t g_vp_manager_version = 0;
static struct ext_image_copy_capture_manager_v1 *g_ext_manager = NULL;
static struct ext_output_image_capture_source_manager_v1 *g_ext_source_manager = NULL;
static struct zwp_virtual_keyboard_manager_v1 *g_vk_manager = NULL;
static struct zwlr_screencopy_manager_v1 *g_wlr_manager = NULL;

static int g_output_width = 0;
static int g_output_height = 0;
static bool g_output_done = false;

/* --- outcome flags, set by the protocol listeners ----------------------- */
static bool g_ext_session_done = false;
static uint32_t g_ext_buf_w = 0, g_ext_buf_h = 0;
static bool g_ext_ready = false;
static bool g_ext_failed = false;
static uint32_t g_ext_fail_reason = 0;
static bool g_wlr_buffer_done = false;
static uint32_t g_wlr_buf_w = 0, g_wlr_buf_h = 0;
static bool g_wlr_ready = false;
static bool g_wlr_failed = false;

/* The pointer target: output (200,150) — inside subsurface A (the M1
 * window's left half, compositor (1,41,400,300)). The absolute
 * extents are 10000, so the wire values are 200*10000/1280 and
 * 150*10000/800. */
#define TARGET_X 200
#define TARGET_Y 150
#define ABS_EXTENT 10000

static void verdict_pass(void) {
    printf("REMOTE %s PASS\n", g_case);
    fflush(stdout);
}

static void verdict_fail(const char *detail) {
    printf("REMOTE %s FAIL: %s\n", g_case, detail);
    fflush(stdout);
}

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

/* --- shm buffer ---------------------------------------------------------- */
struct shm_buf {
    int fd;
    void *data;
    size_t size;
    struct wl_buffer *buffer;
};

static bool shm_buf_create(struct shm_buf *out, uint32_t w, uint32_t h) {
    size_t size = (size_t)w * h * 4;
    int fd = memfd_create("remote-test", MFD_CLOEXEC);
    if (fd < 0) {
        return false;
    }
    if (ftruncate(fd, (off_t)size) < 0) {
        close(fd);
        return false;
    }
    void *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) {
        close(fd);
        return false;
    }
    memset(data, 0, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, (int32_t)size);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(
        pool, 0, (int32_t)w, (int32_t)h, (int32_t)w * 4, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    out->fd = fd;
    out->data = data;
    out->size = size;
    out->buffer = buffer;
    return true;
}

static void shm_buf_destroy(struct shm_buf *buf) {
    if (buf->buffer) {
        wl_buffer_destroy(buf->buffer);
    }
    if (buf->data) {
        munmap(buf->data, buf->size);
    }
    if (buf->fd >= 0) {
        close(buf->fd);
    }
}

/* Read one pixel from an Argb8888 shm buffer (memory order B,G,R,A). */
static void pixel_at(const struct shm_buf *buf, uint32_t w, uint32_t x, uint32_t y,
                     uint8_t *r, uint8_t *g, uint8_t *b, uint8_t *a) {
    const uint8_t *p = (const uint8_t *)buf->data + ((size_t)y * w + x) * 4;
    *b = p[0];
    *g = p[1];
    *r = p[2];
    *a = p[3];
}

static bool pixel_near(const struct shm_buf *buf, uint32_t w, uint32_t x, uint32_t y,
                       uint8_t want_r, uint8_t want_g, uint8_t want_b, uint8_t tol) {
    uint8_t r, g, b, a;
    pixel_at(buf, w, x, y, &r, &g, &b, &a);
    return abs((int)r - want_r) <= tol && abs((int)g - want_g) <= tol &&
           abs((int)b - want_b) <= tol && a == 255;
}

/* Subsurface A (red) at (100,100), B (blue) at (600,100), the empty
 * desktop's clear colour (13,13,20) at (1000,700) — the same scene
 * as screencopy-check.sh S1/S4. */
static bool check_scene_pixels(const struct shm_buf *buf, uint32_t w) {
    if (!pixel_near(buf, w, 100, 100, 64, 32, 32, 0)) {
        return false;
    }
    if (!pixel_near(buf, w, 600, 100, 32, 32, 64, 0)) {
        return false;
    }
    if (!pixel_near(buf, w, 1000, 700, 13, 13, 20, 2)) {
        return false;
    }
    return true;
}

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 1);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, wl_output_interface.name) == 0) {
        g_output = wl_registry_bind(registry, name, &wl_output_interface, 2);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface, 1);
    } else if (strcmp(interface, zwlr_virtual_pointer_manager_v1_interface.name) == 0) {
        g_vp_manager_version = version < 2 ? version : 2;
        g_vp_manager = wl_registry_bind(
            registry, name, &zwlr_virtual_pointer_manager_v1_interface, g_vp_manager_version);
        printf("REMOTE VIRTUAL POINTER MANAGER version=%u\n", version);
        fflush(stdout);
    } else if (strcmp(interface, ext_image_copy_capture_manager_v1_interface.name) == 0) {
        g_ext_manager = wl_registry_bind(
            registry, name, &ext_image_copy_capture_manager_v1_interface, 1);
        printf("REMOTE EXT CAPTURE MANAGER version=%u\n", version);
        fflush(stdout);
    } else if (strcmp(interface, ext_output_image_capture_source_manager_v1_interface.name) == 0) {
        g_ext_source_manager = wl_registry_bind(
            registry, name, &ext_output_image_capture_source_manager_v1_interface, 1);
        printf("REMOTE EXT SOURCE MANAGER version=%u\n", version);
        fflush(stdout);
    } else if (strcmp(interface, zwp_virtual_keyboard_manager_v1_interface.name) == 0) {
        g_vk_manager = wl_registry_bind(
            registry, name, &zwp_virtual_keyboard_manager_v1_interface, 1);
        printf("REMOTE VIRTUAL KEYBOARD MANAGER version=%u\n", version);
        fflush(stdout);
    } else if (strcmp(interface, zwlr_screencopy_manager_v1_interface.name) == 0) {
        g_wlr_manager = wl_registry_bind(
            registry, name, &zwlr_screencopy_manager_v1_interface, 3);
        printf("REMOTE WLR SCREENSHOT MANAGER version=%u\n", version);
        fflush(stdout);
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

/* --- wl_output ----------------------------------------------------------- */
static void output_geometry(void *data, struct wl_output *output, int32_t x, int32_t y,
                            int32_t physical_width, int32_t physical_height, int32_t subpixel,
                            const char *make, const char *model, int32_t transform) {
    (void)data;
    (void)output;
    (void)x;
    (void)y;
    (void)physical_width;
    (void)physical_height;
    (void)subpixel;
    (void)make;
    (void)model;
    (void)transform;
}

static void output_mode(void *data, struct wl_output *output, uint32_t flags, int32_t width,
                        int32_t height, int32_t refresh) {
    (void)data;
    (void)output;
    (void)flags;
    (void)refresh;
    g_output_width = width;
    g_output_height = height;
}

static void output_done(void *data, struct wl_output *output) {
    (void)data;
    (void)output;
    g_output_done = true;
}

static void output_scale(void *data, struct wl_output *output, int32_t factor) {
    (void)data;
    (void)output;
    (void)factor;
}

static void output_name(void *data, struct wl_output *output, const char *name) {
    (void)data;
    (void)output;
    (void)name;
}

static void output_description(void *data, struct wl_output *output, const char *description) {
    (void)data;
    (void)output;
    (void)description;
}

static const struct wl_output_listener output_listener = {
    .geometry = output_geometry,
    .mode = output_mode,
    .done = output_done,
    .scale = output_scale,
    .name = output_name,
    .description = output_description,
};

/* --- ext session / frame --------------------------------------------------- */
static void ext_session_buffer_size(void *data, struct ext_image_copy_capture_session_v1 *session,
                                    uint32_t width, uint32_t height) {
    (void)data;
    (void)session;
    g_ext_buf_w = width;
    g_ext_buf_h = height;
}

static void ext_session_shm_format(void *data, struct ext_image_copy_capture_session_v1 *session,
                                   uint32_t format) {
    (void)data;
    (void)session;
    (void)format;
}

static void ext_session_dmabuf_device(void *data, struct ext_image_copy_capture_session_v1 *session,
                                      struct wl_array *device) {
    (void)data;
    (void)session;
    (void)device;
}

static void ext_session_dmabuf_format(void *data, struct ext_image_copy_capture_session_v1 *session,
                                      uint32_t format, struct wl_array *modifiers) {
    (void)data;
    (void)session;
    (void)format;
    (void)modifiers;
}

static void ext_session_done(void *data, struct ext_image_copy_capture_session_v1 *session) {
    (void)data;
    (void)session;
    g_ext_session_done = true;
}

static void ext_session_stopped(void *data, struct ext_image_copy_capture_session_v1 *session) {
    (void)data;
    (void)session;
}

static const struct ext_image_copy_capture_session_v1_listener ext_session_listener = {
    .buffer_size = ext_session_buffer_size,
    .shm_format = ext_session_shm_format,
    .dmabuf_device = ext_session_dmabuf_device,
    .dmabuf_format = ext_session_dmabuf_format,
    .done = ext_session_done,
    .stopped = ext_session_stopped,
};

static void ext_frame_transform(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                                uint32_t transform) {
    (void)data;
    (void)frame;
    (void)transform;
}

static void ext_frame_damage(void *data, struct ext_image_copy_capture_frame_v1 *frame, int32_t x,
                             int32_t y, int32_t width, int32_t height) {
    (void)data;
    (void)frame;
    (void)x;
    (void)y;
    (void)width;
    (void)height;
}

static void ext_frame_presentation_time(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                                        uint32_t tv_sec_hi, uint32_t tv_sec_lo, uint32_t tv_nsec) {
    (void)data;
    (void)frame;
    (void)tv_sec_hi;
    (void)tv_sec_lo;
    (void)tv_nsec;
}

static void ext_frame_ready(void *data, struct ext_image_copy_capture_frame_v1 *frame) {
    (void)data;
    (void)frame;
    g_ext_ready = true;
}

static void ext_frame_failed(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                             uint32_t reason) {
    (void)data;
    (void)frame;
    g_ext_failed = true;
    g_ext_fail_reason = reason;
}

static const struct ext_image_copy_capture_frame_v1_listener ext_frame_listener = {
    .transform = ext_frame_transform,
    .damage = ext_frame_damage,
    .presentation_time = ext_frame_presentation_time,
    .ready = ext_frame_ready,
    .failed = ext_frame_failed,
};

/* --- wlr frame ------------------------------------------------------------- */
static void wlr_frame_buffer(void *data, struct zwlr_screencopy_frame_v1 *frame,
                             uint32_t format, uint32_t width, uint32_t height, uint32_t stride) {
    (void)data;
    (void)frame;
    (void)format;
    (void)stride;
    g_wlr_buf_w = width;
    g_wlr_buf_h = height;
}

static void wlr_frame_buffer_done(void *data, struct zwlr_screencopy_frame_v1 *frame) {
    (void)data;
    (void)frame;
    g_wlr_buffer_done = true;
}

static void wlr_frame_flags(void *data, struct zwlr_screencopy_frame_v1 *frame, uint32_t flags) {
    (void)data;
    (void)frame;
    (void)flags;
}

static void wlr_frame_ready(void *data, struct zwlr_screencopy_frame_v1 *frame, uint32_t tv_sec_hi,
                            uint32_t tv_sec_lo, uint32_t tv_nsec) {
    (void)data;
    (void)frame;
    (void)tv_sec_hi;
    (void)tv_sec_lo;
    (void)tv_nsec;
    g_wlr_ready = true;
}

static void wlr_frame_failed(void *data, struct zwlr_screencopy_frame_v1 *frame) {
    (void)data;
    (void)frame;
    g_wlr_failed = true;
}

static void wlr_frame_damage(void *data, struct zwlr_screencopy_frame_v1 *frame, uint32_t x,
                             uint32_t y, uint32_t width, uint32_t height) {
    (void)data;
    (void)frame;
    (void)x;
    (void)y;
    (void)width;
    (void)height;
}

static void wlr_frame_linux_dmabuf(void *data, struct zwlr_screencopy_frame_v1 *frame,
                                   uint32_t format, uint32_t width, uint32_t height) {
    (void)data;
    (void)frame;
    (void)format;
    (void)width;
    (void)height;
}

static const struct zwlr_screencopy_frame_v1_listener wlr_frame_listener = {
    .linux_dmabuf = wlr_frame_linux_dmabuf,
    .buffer = wlr_frame_buffer,
    .buffer_done = wlr_frame_buffer_done,
    .flags = wlr_frame_flags,
    .ready = wlr_frame_ready,
    .failed = wlr_frame_failed,
    .damage = wlr_frame_damage,
};

/* --- dispatch helpers ------------------------------------------------------ */
/* Dispatch one pending batch, waiting at most `wait_ms` for data.
 * `wl_display_dispatch` blocks until an event arrives — a remote
 * client that only SENDS (motion/buttons/axis) would hang in it
 * forever, because the server never sends it anything back. So the
 * waits below poll the display fd with a deadline instead. Note
 * `wl_display_dispatch_pending` never READS from the socket: the
 * read happens here, via prepare_read / poll / read_events (the
 * plain dispatch_pending + poll version silently drops every event
 * — the done/buffer_done waits never fire). Returns -2 on display
 * error/disconnect, 0 otherwise. */
static int dispatch_wait(int wait_ms) {
    if (wl_display_dispatch_pending(g_display) < 0) {
        return -2;
    }
    /* Take the read lock; prepare_read fails while events are already
     * queued, so dispatch those first and retry. */
    while (wl_display_prepare_read(g_display) != 0) {
        if (wl_display_dispatch_pending(g_display) < 0) {
            return -2;
        }
    }
    /* Flush the outbound queue BEFORE polling, exactly as
     * wl_display_dispatch does: without this, a request queued just
     * before the wait (e.g. create_session) is never sent, so the
     * event it is waiting for can never arrive. */
    while (wl_display_flush(g_display) == -1 && errno == EAGAIN) {
        /* Retry a would-block flush. */
    }
    if (wl_display_get_error(g_display) != 0) {
        wl_display_cancel_read(g_display);
        return -2;
    }
    struct pollfd pfd = {
        .fd = wl_display_get_fd(g_display),
        .events = POLLIN,
        .revents = 0,
    };
    int r = poll(&pfd, 1, wait_ms);
    if (r < 0) {
        wl_display_cancel_read(g_display);
        return (errno == EINTR) ? 0 : -2;
    }
    if (r == 0) {
        /* Timeout: release the read lock, nothing arrived. */
        wl_display_cancel_read(g_display);
        return 0;
    }
    if (wl_display_read_events(g_display) < 0) {
        return -2;
    }
    if (wl_display_dispatch_pending(g_display) < 0) {
        return -2;
    }
    return (wl_display_get_error(g_display) != 0) ? -2 : 0;
}

/* Dispatch until `*flag` is set or the timeout (seconds) elapses.
 * Returns 0 on flag, -1 on timeout, -2 on display error/disconnect. */
static int wait_flag(bool *flag, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (*flag) {
            return 0;
        }
        if (dispatch_wait(100) == -2) {
            return -2;
        }
    }
    return *flag ? 0 : -1;
}

static int wait_either(bool *a, bool *b, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (*a || *b) {
            return 0;
        }
        if (dispatch_wait(100) == -2) {
            return -2;
        }
    }
    return (*a || *b) ? 0 : -1;
}

/* Dispatch for `timeout_s` seconds, ignoring events; returns -2 on
 * display error/disconnect, 0 otherwise. */
static int pump(int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (dispatch_wait(100) == -2) {
            return -2;
        }
    }
    return 0;
}

/* --- shared builders ------------------------------------------------------- */
/* Create a virtual pointer (v2, with the seat). NULL when the manager
 * is missing. */
static struct zwlr_virtual_pointer_v1 *make_pointer(void) {
    if (!g_vp_manager) {
        return NULL;
    }
    return zwlr_virtual_pointer_manager_v1_create_virtual_pointer(g_vp_manager, g_seat);
}

/* Move the virtual pointer onto the M1 window (absolute). The
 * target is an output point; the wire value rounds to nearest —
 * truncating (200,150) lands at output x=199.9, which the app sees
 * as surface-local 198, one pixel short of the asserted 199. */
static void move_to_window(struct zwlr_virtual_pointer_v1 *pointer) {
    uint32_t x = (uint32_t)(((uint64_t)TARGET_X * ABS_EXTENT + (uint32_t)g_output_width / 2) /
                            (uint32_t)g_output_width);
    uint32_t y = (uint32_t)(((uint64_t)TARGET_Y * ABS_EXTENT + (uint32_t)g_output_height / 2) /
                            (uint32_t)g_output_height);
    zwlr_virtual_pointer_v1_motion_absolute(pointer, now_ms(), x, y, ABS_EXTENT, ABS_EXTENT);
    wl_display_flush(g_display);
}

/* Create an ext capture session for the output. Returns NULL (and sets
 * *session_out) when a manager is missing; the caller owns the session
 * and must destroy it. */
static struct ext_image_copy_capture_session_v1 *make_ext_session(void) {
    if (!g_ext_manager || !g_ext_source_manager || !g_output) {
        return NULL;
    }
    struct ext_image_capture_source_v1 *source =
        ext_output_image_capture_source_manager_v1_create_source(g_ext_source_manager, g_output);
    struct ext_image_copy_capture_session_v1 *session =
        ext_image_copy_capture_manager_v1_create_session(g_ext_manager, source, 0);
    ext_image_copy_capture_session_v1_add_listener(session, &ext_session_listener, NULL);
    ext_image_capture_source_v1_destroy(source);
    return session;
}

/* The standard US keymap, by include (resolves against the system
 * xkb data, as the compositor's own keymap does). The virtual
 * keyboard must send a keymap before any key, or the compositor
 * posts a NoKeymap error. Copied from input-method-client.c. */
static const char VK_KEYMAP[] =
    "xkb_keymap {\n"
    "  xkb_keycodes \"evdev+aliases(qwerty)\" { include \"evdev+aliases(qwerty)\" };\n"
    "  xkb_types \"complete\" { include \"complete\" };\n"
    "  xkb_compat \"complete\" { include \"complete\" };\n"
    "  xkb_symbols \"pc+us+inet(evdev)\" { include \"pc+us+inet(evdev)\" };\n"
    "};\n";

/* Create a virtual keyboard with the US keymap. NULL when the manager
 * is missing. */
static struct zwp_virtual_keyboard_v1 *make_keyboard(void) {
    if (!g_vk_manager) {
        return NULL;
    }
    struct zwp_virtual_keyboard_v1 *vk =
        zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(g_vk_manager, g_seat);
    size_t keymap_len = strlen(VK_KEYMAP);
    int fd = memfd_create("remote-vk-keymap", MFD_CLOEXEC);
    if (fd < 0) {
        return NULL;
    }
    if (ftruncate(fd, (off_t)keymap_len) < 0 ||
        write(fd, VK_KEYMAP, keymap_len) != (ssize_t)keymap_len) {
        close(fd);
        return NULL;
    }
    zwp_virtual_keyboard_v1_keymap(vk, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd,
                                   (uint32_t)keymap_len);
    close(fd);
    wl_display_flush(g_display);
    return vk;
}

/* --- cases ----------------------------------------------------------------- */
static int case_global_advertised(void) {
    if (!g_vp_manager || g_vp_manager_version != 2) {
        verdict_fail("virtual pointer manager not advertised at v2");
        return 1;
    }
    if (!g_ext_manager || !g_ext_source_manager) {
        verdict_fail("ext capture managers missing");
        return 1;
    }
    if (!g_vk_manager) {
        verdict_fail("virtual keyboard manager missing");
        return 1;
    }
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("create_virtual_pointer returned NULL");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session = make_ext_session();
    if (!session) {
        verdict_fail("ext create_session returned NULL");
        return 1;
    }
    struct zwp_virtual_keyboard_v1 *vk = make_keyboard();
    if (!vk) {
        verdict_fail("create_virtual_keyboard returned NULL");
        return 1;
    }
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    if (g_ext_buf_w != (uint32_t)g_output_width || g_ext_buf_h != (uint32_t)g_output_height) {
        verdict_fail("ext session buffer_size is not the output size");
        return 1;
    }
    printf("REMOTE READY pointer+session+keyboard\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_inject_motion(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("no virtual pointer manager");
        return 1;
    }
    move_to_window(pointer);
    if (pump(1) == -2) {
        verdict_fail("disconnected while moving");
        return 1;
    }
    printf("REMOTE MOTION SENT\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_inject_click(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("no virtual pointer manager");
        return 1;
    }
    move_to_window(pointer);
    if (pump(1) == -2) {
        verdict_fail("disconnected while moving");
        return 1;
    }
    /* BTN_LEFT (272). */
    zwlr_virtual_pointer_v1_button(pointer, now_ms(), 272,
                                   WL_POINTER_BUTTON_STATE_PRESSED);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after press");
        return 1;
    }
    zwlr_virtual_pointer_v1_button(pointer, now_ms(), 272,
                                   WL_POINTER_BUTTON_STATE_RELEASED);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after release");
        return 1;
    }
    printf("REMOTE CLICK SENT\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_inject_key(void) {
    struct zwp_virtual_keyboard_v1 *vk = make_keyboard();
    if (!vk) {
        verdict_fail("no virtual keyboard manager");
        return 1;
    }
    if (pump(1) == -2) {
        verdict_fail("disconnected while the keymap landed");
        return 1;
    }
    /* evdev key 30 ('a'). */
    zwp_virtual_keyboard_v1_key(vk, now_ms(), 30, WL_KEYBOARD_KEY_STATE_PRESSED);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after key press");
        return 1;
    }
    zwp_virtual_keyboard_v1_key(vk, now_ms(), 30, WL_KEYBOARD_KEY_STATE_RELEASED);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after key release");
        return 1;
    }
    printf("REMOTE KEY SENT key=30\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_inject_scroll(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("no virtual pointer manager");
        return 1;
    }
    move_to_window(pointer);
    if (pump(1) == -2) {
        verdict_fail("disconnected while moving");
        return 1;
    }
    zwlr_virtual_pointer_v1_axis(pointer, now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL,
                                 wl_fixed_from_double(10.0));
    zwlr_virtual_pointer_v1_axis_discrete(pointer, now_ms(),
                                          WL_POINTER_AXIS_VERTICAL_SCROLL,
                                          wl_fixed_from_double(10.0), 120);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after the scroll frame");
        return 1;
    }
    printf("REMOTE SCROLL SENT\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_capture(void) {
    struct ext_image_copy_capture_session_v1 *session = make_ext_session();
    if (!session) {
        verdict_fail("ext managers or output missing");
        return 1;
    }
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, g_ext_buf_w, g_ext_buf_h)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    struct ext_image_copy_capture_frame_v1 *frame =
        ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &ext_frame_listener, NULL);
    ext_image_copy_capture_frame_v1_attach_buffer(frame, buf.buffer);
    ext_image_copy_capture_frame_v1_capture(frame);
    int rc = wait_either(&g_ext_ready, &g_ext_failed, 10);
    if (rc != 0 || !g_ext_ready) {
        verdict_fail(g_ext_failed ? "ext frame failed" : "no ready for the ext frame");
        shm_buf_destroy(&buf);
        return 1;
    }
    bool ok = check_scene_pixels(&buf, g_ext_buf_w);
    shm_buf_destroy(&buf);
    if (!ok) {
        verdict_fail("ext capture pixels wrong");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_wlr_no_session(void) {
    if (!g_wlr_manager || !g_output) {
        verdict_fail("wlr manager or output missing");
        return 1;
    }
    struct zwlr_screencopy_frame_v1 *frame =
        zwlr_screencopy_manager_v1_capture_output(g_wlr_manager, 0, g_output);
    zwlr_screencopy_frame_v1_add_listener(frame, &wlr_frame_listener, NULL);
    if (wait_flag(&g_wlr_buffer_done, 10) != 0) {
        verdict_fail("no buffer_done for the wlr frame");
        return 1;
    }
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, g_wlr_buf_w, g_wlr_buf_h)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    zwlr_screencopy_frame_v1_copy(frame, buf.buffer);
    int rc = wait_either(&g_wlr_ready, &g_wlr_failed, 10);
    if (rc != 0 || !g_wlr_ready) {
        verdict_fail(g_wlr_failed ? "wlr frame failed" : "no ready for the wlr frame");
        shm_buf_destroy(&buf);
        return 1;
    }
    bool ok = check_scene_pixels(&buf, g_wlr_buf_w);
    shm_buf_destroy(&buf);
    if (!ok) {
        verdict_fail("wlr output pixels wrong");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_disconnect_clean(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("no virtual pointer manager");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session = make_ext_session();
    if (!session) {
        verdict_fail("ext managers or output missing");
        return 1;
    }
    move_to_window(pointer);
    if (pump(1) == -2) {
        verdict_fail("disconnected while moving");
        return 1;
    }
    /* Press and HOLD — no release. Destroying the pointer must
     * release the button synthetically (the check reads the app
     * log for the release). */
    zwlr_virtual_pointer_v1_button(pointer, now_ms(), 272,
                                   WL_POINTER_BUTTON_STATE_PRESSED);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after press");
        return 1;
    }
    zwlr_virtual_pointer_v1_destroy(pointer);
    wl_display_flush(g_display);
    printf("REMOTE POINTER DESTROYED (button held)\n");
    fflush(stdout);
    if (pump(1) == -2) {
        verdict_fail("disconnected after the pointer destroy");
        return 1;
    }
    ext_image_copy_capture_session_v1_destroy(session);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("disconnected after the session destroy");
        return 1;
    }
    printf("REMOTE SESSION DESTROYED\n");
    fflush(stdout);
    verdict_pass();
    return 0;
}

static int case_revoke(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("no virtual pointer manager");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session = make_ext_session();
    if (!session) {
        verdict_fail("ext managers or output missing");
        return 1;
    }
    /* The session's done proves the server created it — the check
     * queries remote-state as soon as READY appears, so READY must
     * not precede the server-side creation. */
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    printf("REMOTE READY pointer+session\n");
    fflush(stdout);
    /* Wait to be disconnected (the check sends remote-revoke over
     * the bridge while this client runs). The kill closes the
     * connection, so wl_display_dispatch fails. The check enforces
     * the timeout from outside; this loop just waits for the error. */
    for (;;) {
        if (wl_display_dispatch(g_display) < 0) {
            printf("REMOTE DISCONNECTED\n");
            fflush(stdout);
            verdict_pass();
            return 0;
        }
    }
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s <case>\n", argv[0]);
        return 1;
    }
    g_case = argv[1];

    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "remote-client: cannot connect to the display\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_output) {
        wl_output_add_listener(g_output, &output_listener, NULL);
    }
    /* A second roundtrip so the output mode arrives. */
    wl_display_roundtrip(g_display);
    if (!g_output_done || g_output_width == 0 || g_output_height == 0) {
        fprintf(stderr, "remote-client: no output mode\n");
        return 1;
    }
    if (!g_shm) {
        fprintf(stderr, "remote-client: no wl_shm\n");
        return 1;
    }

    int rc = 1;
    if (strcmp(g_case, "global-advertised") == 0) {
        rc = case_global_advertised();
    } else if (strcmp(g_case, "inject-motion") == 0) {
        rc = case_inject_motion();
    } else if (strcmp(g_case, "inject-click") == 0) {
        rc = case_inject_click();
    } else if (strcmp(g_case, "inject-key") == 0) {
        rc = case_inject_key();
    } else if (strcmp(g_case, "inject-scroll") == 0) {
        rc = case_inject_scroll();
    } else if (strcmp(g_case, "capture") == 0) {
        rc = case_capture();
    } else if (strcmp(g_case, "wlr-no-session") == 0) {
        rc = case_wlr_no_session();
    } else if (strcmp(g_case, "disconnect-clean") == 0) {
        rc = case_disconnect_clean();
    } else if (strcmp(g_case, "revoke") == 0) {
        rc = case_revoke();
    } else {
        fprintf(stderr, "remote-client: unknown case %s\n", g_case);
        rc = 1;
    }
    wl_display_disconnect(g_display);
    return rc;
}
