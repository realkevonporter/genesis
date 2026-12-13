/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * screencopy-client.c — the screencopy (C1) test client.
 *
 * A Wayland client that exercises the compositor's screencopy
 * protocols (`wlr-screencopy` + `ext-image-copy-capture`) against a
 * known scene (the M1 window from test-client.c: subsurface A red
 * at (100,100), B blue at (600,100), the empty desktop's clear
 * colour (13,13,20) at (1000,700)) and prints a verdict per case.
 *
 * Usage: screencopy-client <case>
 *
 *   wlr-output     wlr capture_output, whole output: A red, B blue,
 *                  desktop clear colour, buffer 1280x800.
 *   wlr-region     wlr capture_output_region for subsurface A
 *                  (1,41,400,300): buffer 400x300, all red.
 *   wlr-bad-buffer wlr copy with a wrong-size buffer: the compositor
 *                  must raise the InvalidBuffer protocol error (the
 *                  client is disconnected).
 *   ext-output     ext output source + session + frame + capture:
 *                  same three pixels as wlr-output.
 *   ext-bad-buffer ext attach a wrong-size buffer, then capture:
 *                  the frame must fail with buffer_constraints.
 *   sensitive-wlr  wlr copy while a sensitive layer is visible:
 *                  the frame must fail and the buffer stay zeroed.
 *   sensitive-ext  ext capture while a sensitive layer is visible:
 *                  the frame must fail(unknown) and the buffer stay
 *                  zeroed.
 *   cursor-session ext pointer cursor session: the capture session's
 *                  buffer_size is the cursor image size; the frame
 *                  must become ready with a non-transparent pixel.
 *
 * Exit 0 when the case passes, 1 otherwise. Every case prints
 * "SCREENCOPY <case> PASS" or "SCREENCOPY <case> FAIL: <detail>".
 *
 * The client reads the output size from the wl_output (1280x800 in
 * the check) and the ext session's buffer_size event, so it does not
 * hard-code the output size — only the scene's pixel positions.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <wayland-client.h>

#include "ext-image-capture-source-v1-client-protocol.h"
#include "ext-image-copy-capture-v1-client-protocol.h"
#include "wlr-screencopy-unstable-v1-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_output *g_output = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct zwlr_screencopy_manager_v1 *g_wlr_manager = NULL;
static struct ext_image_copy_capture_manager_v1 *g_ext_manager = NULL;
static struct ext_output_image_capture_source_manager_v1 *g_ext_source_manager = NULL;

static int g_output_width = 0;
static int g_output_height = 0;
static bool g_output_done = false;

/* --- outcome flags, set by the protocol listeners ----------------------- */
static bool g_wlr_buffer_done = false;
static uint32_t g_wlr_buf_w = 0, g_wlr_buf_h = 0, g_wlr_buf_stride = 0;
static bool g_wlr_ready = false;
static bool g_wlr_failed = false;
static bool g_ext_session_done = false;
static uint32_t g_ext_buf_w = 0, g_ext_buf_h = 0;
static bool g_ext_ready = false;
static bool g_ext_failed = false;
static uint32_t g_ext_fail_reason = 0;
static bool g_ext_stopped = false;
static bool g_cursor_entered = false;

static void verdict_pass(void) {
    printf("SCREENCOPY %s PASS\n", g_case);
    fflush(stdout);
}

static void verdict_fail(const char *detail) {
    printf("SCREENCOPY %s FAIL: %s\n", g_case, detail);
    fflush(stdout);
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
    int fd = memfd_create("screencopy-test", MFD_CLOEXEC);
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
    } else if (strcmp(interface, zwlr_screencopy_manager_v1_interface.name) == 0) {
        g_wlr_manager = wl_registry_bind(
            registry, name, &zwlr_screencopy_manager_v1_interface, 3);
    } else if (strcmp(interface, ext_image_copy_capture_manager_v1_interface.name) == 0) {
        g_ext_manager = wl_registry_bind(
            registry, name, &ext_image_copy_capture_manager_v1_interface, 1);
    } else if (strcmp(interface, ext_output_image_capture_source_manager_v1_interface.name) == 0) {
        g_ext_source_manager = wl_registry_bind(
            registry, name, &ext_output_image_capture_source_manager_v1_interface, 1);
    }
    (void)version;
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

/* --- wl_seat / wl_pointer -------------------------------------------------- */
static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t capabilities) {
    (void)data;
    if ((capabilities & WL_SEAT_CAPABILITY_POINTER) && !g_pointer) {
        g_pointer = wl_seat_get_pointer(seat);
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data;
    (void)seat;
    (void)name;
}

static const struct wl_seat_listener seat_listener = {
    .capabilities = seat_capabilities,
    .name = seat_name,
};

/* --- wlr frame ------------------------------------------------------------- */
static void wlr_frame_buffer(void *data, struct zwlr_screencopy_frame_v1 *frame,
                             uint32_t format, uint32_t width, uint32_t height, uint32_t stride) {
    (void)data;
    (void)frame;
    (void)format;
    g_wlr_buf_w = width;
    g_wlr_buf_h = height;
    g_wlr_buf_stride = stride;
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

/* --- ext session ----------------------------------------------------------- */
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
    g_ext_stopped = true;
}

static const struct ext_image_copy_capture_session_v1_listener ext_session_listener = {
    .buffer_size = ext_session_buffer_size,
    .shm_format = ext_session_shm_format,
    .dmabuf_device = ext_session_dmabuf_device,
    .dmabuf_format = ext_session_dmabuf_format,
    .done = ext_session_done,
    .stopped = ext_session_stopped,
};

/* --- ext frame ------------------------------------------------------------- */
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

/* --- ext cursor session ---------------------------------------------------- */
static void cursor_session_enter(void *data, struct ext_image_copy_capture_cursor_session_v1 *session) {
    (void)data;
    (void)session;
    g_cursor_entered = true;
}

static void cursor_session_leave(void *data, struct ext_image_copy_capture_cursor_session_v1 *session) {
    (void)data;
    (void)session;
    g_cursor_entered = false;
}

static void cursor_session_position(void *data, struct ext_image_copy_capture_cursor_session_v1 *session,
                                    int32_t x, int32_t y) {
    (void)data;
    (void)session;
    (void)x;
    (void)y;
}

static void cursor_session_hotspot(void *data, struct ext_image_copy_capture_cursor_session_v1 *session,
                                   int32_t x, int32_t y) {
    (void)data;
    (void)session;
    (void)x;
    (void)y;
}

static const struct ext_image_copy_capture_cursor_session_v1_listener cursor_session_listener = {
    .enter = cursor_session_enter,
    .leave = cursor_session_leave,
    .position = cursor_session_position,
    .hotspot = cursor_session_hotspot,
};

/* --- dispatch helpers ------------------------------------------------------ */
/* Dispatch until `*flag` is set or the timeout (seconds) elapses.
 * Returns 0 on flag, -1 on timeout, -2 on display error/disconnect. */
static int wait_flag(bool *flag, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (*flag) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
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
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (*a || *b) ? 0 : -1;
}

/* --- the scene's expected pixels ------------------------------------------- */
/* Subsurface A (red) at (100,100), B (blue) at (600,100), the empty
 * desktop's clear colour (13,13,20) at (1000,700) — the same scene
 * as capture-check.sh C1. */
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

/* --- cases ----------------------------------------------------------------- */
static int case_wlr_output(void) {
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
    if (g_wlr_buf_w != (uint32_t)g_output_width || g_wlr_buf_h != (uint32_t)g_output_height) {
        verdict_fail("wlr buffer size is not the output size");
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

static int case_wlr_region(void) {
    if (!g_wlr_manager || !g_output) {
        verdict_fail("wlr manager or output missing");
        return 1;
    }
    /* Subsurface A: the M1 window's left half, compositor (1,41,400,300). */
    struct zwlr_screencopy_frame_v1 *frame =
        zwlr_screencopy_manager_v1_capture_output_region(g_wlr_manager, 0, g_output, 1, 41, 400, 300);
    zwlr_screencopy_frame_v1_add_listener(frame, &wlr_frame_listener, NULL);
    if (wait_flag(&g_wlr_buffer_done, 10) != 0) {
        verdict_fail("no buffer_done for the wlr region frame");
        return 1;
    }
    if (g_wlr_buf_w != 400 || g_wlr_buf_h != 300) {
        verdict_fail("wlr region buffer size is not 400x300");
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
        verdict_fail(g_wlr_failed ? "wlr region frame failed" : "no ready for the wlr region frame");
        shm_buf_destroy(&buf);
        return 1;
    }
    /* The whole region is subsurface A (red). */
    bool ok = pixel_near(&buf, g_wlr_buf_w, 0, 0, 64, 32, 32, 0) &&
              pixel_near(&buf, g_wlr_buf_w, 99, 59, 64, 32, 32, 0) &&
              pixel_near(&buf, g_wlr_buf_w, 399, 299, 64, 32, 32, 0);
    shm_buf_destroy(&buf);
    if (!ok) {
        verdict_fail("wlr region pixels wrong");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_wlr_bad_buffer(void) {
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
    /* A buffer of the wrong size: the compositor must raise the
     * InvalidBuffer protocol error, which disconnects this client. */
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, 640, 400)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    zwlr_screencopy_frame_v1_copy(frame, buf.buffer);
    /* Dispatch until the display errors (protocol error) or a
     * ready/failed arrives (wrong: the buffer is invalid). */
    for (int i = 0; i < 100; i++) {
        if (g_wlr_ready || g_wlr_failed) {
            verdict_fail("wlr copy with a bad buffer got ready/failed instead of a protocol error");
            shm_buf_destroy(&buf);
            return 1;
        }
        if (wl_display_dispatch(g_display) < 0) {
            /* Disconnected: the protocol error fired as expected. */
            verdict_pass();
            return 0;
        }
    }
    verdict_fail("no protocol error for the wlr bad buffer");
    shm_buf_destroy(&buf);
    return 1;
}

static struct ext_image_capture_source_v1 *make_output_source(void) {
    if (!g_ext_source_manager || !g_output) {
        return NULL;
    }
    return ext_output_image_capture_source_manager_v1_create_source(g_ext_source_manager, g_output);
}

static int case_ext_output(void) {
    if (!g_ext_manager) {
        verdict_fail("ext manager missing");
        return 1;
    }
    struct ext_image_capture_source_v1 *source = make_output_source();
    if (!source) {
        verdict_fail("ext output source missing");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session =
        ext_image_copy_capture_manager_v1_create_session(g_ext_manager, source, 0);
    ext_image_copy_capture_session_v1_add_listener(session, &ext_session_listener, NULL);
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    if (g_ext_buf_w != (uint32_t)g_output_width || g_ext_buf_h != (uint32_t)g_output_height) {
        verdict_fail("ext session buffer size is not the output size");
        return 1;
    }
    struct ext_image_copy_capture_frame_v1 *frame =
        ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &ext_frame_listener, NULL);
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, g_ext_buf_w, g_ext_buf_h)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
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
        verdict_fail("ext output pixels wrong");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_ext_bad_buffer(void) {
    if (!g_ext_manager) {
        verdict_fail("ext manager missing");
        return 1;
    }
    struct ext_image_capture_source_v1 *source = make_output_source();
    if (!source) {
        verdict_fail("ext output source missing");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session =
        ext_image_copy_capture_manager_v1_create_session(g_ext_manager, source, 0);
    ext_image_copy_capture_session_v1_add_listener(session, &ext_session_listener, NULL);
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    struct ext_image_copy_capture_frame_v1 *frame =
        ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &ext_frame_listener, NULL);
    /* A buffer of the wrong size: capture must fail with
     * buffer_constraints (reason 1), not a protocol error. */
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, 640, 400)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    ext_image_copy_capture_frame_v1_attach_buffer(frame, buf.buffer);
    ext_image_copy_capture_frame_v1_capture(frame);
    int rc = wait_either(&g_ext_ready, &g_ext_failed, 10);
    shm_buf_destroy(&buf);
    if (rc != 0 || !g_ext_failed) {
        verdict_fail(g_ext_ready ? "ext bad buffer got ready" : "no failed for the ext bad buffer");
        return 1;
    }
    if (g_ext_fail_reason != 1) {
        verdict_fail("ext bad buffer failed with the wrong reason");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_sensitive_wlr(void) {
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
    if (rc != 0 || !g_wlr_failed) {
        verdict_fail(g_wlr_ready ? "sensitive wlr copy got ready" : "no failed for the sensitive wlr copy");
        shm_buf_destroy(&buf);
        return 1;
    }
    /* The buffer must stay zeroed: nothing was written. */
    const uint8_t *bytes = buf.data;
    bool untouched = true;
    for (size_t i = 0; i < buf.size; i++) {
        if (bytes[i] != 0) {
            untouched = false;
            break;
        }
    }
    shm_buf_destroy(&buf);
    if (!untouched) {
        verdict_fail("sensitive wlr copy wrote pixels");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_sensitive_ext(void) {
    if (!g_ext_manager) {
        verdict_fail("ext manager missing");
        return 1;
    }
    struct ext_image_capture_source_v1 *source = make_output_source();
    if (!source) {
        verdict_fail("ext output source missing");
        return 1;
    }
    struct ext_image_copy_capture_session_v1 *session =
        ext_image_copy_capture_manager_v1_create_session(g_ext_manager, source, 0);
    ext_image_copy_capture_session_v1_add_listener(session, &ext_session_listener, NULL);
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the ext session");
        return 1;
    }
    struct ext_image_copy_capture_frame_v1 *frame =
        ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &ext_frame_listener, NULL);
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, g_ext_buf_w, g_ext_buf_h)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    ext_image_copy_capture_frame_v1_attach_buffer(frame, buf.buffer);
    ext_image_copy_capture_frame_v1_capture(frame);
    int rc = wait_either(&g_ext_ready, &g_ext_failed, 10);
    if (rc != 0 || !g_ext_failed) {
        verdict_fail(g_ext_ready ? "sensitive ext capture got ready" : "no failed for the sensitive ext capture");
        shm_buf_destroy(&buf);
        return 1;
    }
    if (g_ext_fail_reason != 0) {
        verdict_fail("sensitive ext capture failed with the wrong reason");
        shm_buf_destroy(&buf);
        return 1;
    }
    const uint8_t *bytes = buf.data;
    bool untouched = true;
    for (size_t i = 0; i < buf.size; i++) {
        if (bytes[i] != 0) {
            untouched = false;
            break;
        }
    }
    shm_buf_destroy(&buf);
    if (!untouched) {
        verdict_fail("sensitive ext capture wrote pixels");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_cursor_session(void) {
    if (!g_ext_manager || !g_pointer) {
        verdict_fail("ext manager or pointer missing");
        return 1;
    }
    struct ext_image_capture_source_v1 *source = make_output_source();
    if (!source) {
        verdict_fail("ext output source missing");
        return 1;
    }
    struct ext_image_copy_capture_cursor_session_v1 *cursor_session =
        ext_image_copy_capture_manager_v1_create_pointer_cursor_session(g_ext_manager, source, g_pointer);
    ext_image_copy_capture_cursor_session_v1_add_listener(cursor_session, &cursor_session_listener, NULL);
    struct ext_image_copy_capture_session_v1 *session =
        ext_image_copy_capture_cursor_session_v1_get_capture_session(cursor_session);
    ext_image_copy_capture_session_v1_add_listener(session, &ext_session_listener, NULL);
    if (wait_flag(&g_ext_session_done, 10) != 0) {
        verdict_fail("no done for the cursor capture session");
        return 1;
    }
    if (g_ext_buf_w == 0 || g_ext_buf_h == 0) {
        verdict_fail("cursor capture session buffer size is empty");
        return 1;
    }
    struct ext_image_copy_capture_frame_v1 *frame =
        ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &ext_frame_listener, NULL);
    struct shm_buf buf = {.fd = -1};
    if (!shm_buf_create(&buf, g_ext_buf_w, g_ext_buf_h)) {
        verdict_fail("shm buffer creation failed");
        return 1;
    }
    ext_image_copy_capture_frame_v1_attach_buffer(frame, buf.buffer);
    ext_image_copy_capture_frame_v1_capture(frame);
    int rc = wait_either(&g_ext_ready, &g_ext_failed, 10);
    if (rc != 0 || !g_ext_ready) {
        verdict_fail(g_ext_failed ? "cursor frame failed" : "no ready for the cursor frame");
        shm_buf_destroy(&buf);
        return 1;
    }
    /* The cursor sprite has at least one non-transparent pixel. */
    bool any_visible = false;
    for (uint32_t y = 0; y < g_ext_buf_h && !any_visible; y++) {
        for (uint32_t x = 0; x < g_ext_buf_w; x++) {
            uint8_t r, g, b, a;
            pixel_at(&buf, g_ext_buf_w, x, y, &r, &g, &b, &a);
            (void)r;
            (void)g;
            (void)b;
            if (a > 0) {
                any_visible = true;
                break;
            }
        }
    }
    shm_buf_destroy(&buf);
    if (!any_visible) {
        verdict_fail("cursor frame is fully transparent");
        return 1;
    }
    verdict_pass();
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s <case>\n", argv[0]);
        return 1;
    }
    g_case = argv[1];

    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "screencopy-client: cannot connect to the display\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_output) {
        wl_output_add_listener(g_output, &output_listener, NULL);
    }
    if (g_seat) {
        wl_seat_add_listener(g_seat, &seat_listener, NULL);
    }
    /* A second roundtrip so the output mode + seat capabilities arrive. */
    wl_display_roundtrip(g_display);
    if (!g_output_done || g_output_width == 0 || g_output_height == 0) {
        fprintf(stderr, "screencopy-client: no output mode\n");
        return 1;
    }
    if (!g_shm) {
        fprintf(stderr, "screencopy-client: no wl_shm\n");
        return 1;
    }

    int rc = 1;
    if (strcmp(g_case, "wlr-output") == 0) {
        rc = case_wlr_output();
    } else if (strcmp(g_case, "wlr-region") == 0) {
        rc = case_wlr_region();
    } else if (strcmp(g_case, "wlr-bad-buffer") == 0) {
        rc = case_wlr_bad_buffer();
    } else if (strcmp(g_case, "ext-output") == 0) {
        rc = case_ext_output();
    } else if (strcmp(g_case, "ext-bad-buffer") == 0) {
        rc = case_ext_bad_buffer();
    } else if (strcmp(g_case, "sensitive-wlr") == 0) {
        rc = case_sensitive_wlr();
    } else if (strcmp(g_case, "sensitive-ext") == 0) {
        rc = case_sensitive_ext();
    } else if (strcmp(g_case, "cursor-session") == 0) {
        rc = case_cursor_session();
    } else {
        fprintf(stderr, "screencopy-client: unknown case %s\n", g_case);
        rc = 1;
    }
    wl_display_disconnect(g_display);
    return rc;
}
