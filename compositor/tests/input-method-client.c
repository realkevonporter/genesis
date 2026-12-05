/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * input-method-client.c — the input-method / virtual-keyboard / OSK
 * (C12) test client.
 *
 * A Wayland client in four modes, driven by input-method-check.sh
 * against the nested backend's single output (1280x800, SEVYN-1):
 *
 *   field
 *       An xdg toplevel 400x300, filled solid blue, + a
 *       zwp_text_input_v3 object + wl_keyboard. On text-input
 *       `enter` it logs TI ENTER and enables (surrounding text
 *       "hello", cursor 5, anchor 5; content type normal/text;
 *       cursor rectangle (10,10,5,20)) + commit. On `leave` it logs
 *       TI LEAVE and disables + commit. It logs every
 *       commit_string / preedit_string / delete_surrounding_text /
 *       done the IME sends it, and every wl_keyboard key event.
 *
 *   ime
 *       Binds zwp_input_method_v2. Logs IME ACTIVATE / DEACTIVATE /
 *       SURROUNDING / CONTENT / DONE. On activate it requests an
 *       input popup surface (a 200x60 magenta surface) and, on the
 *       first `done`, sends commit_string("hello-ime") +
 *       set_preedit_string("pre", 0, 3) + commit(serial) — the
 *       serial is the count of `done` events received, which is
 *       what Smithay compares against its own done counter.
 *
 *   vk
 *       Binds zwp_virtual_keyboard_manager_v1 + wl_seat, creates a
 *       virtual keyboard, sends the standard US keymap, then sends
 *       key 30 (KEY_A) pressed + released and logs VK SENT. The
 *       keys must arrive at the keyboard-focused field as
 *       wl_keyboard key events.
 *
 *   osk
 *       A bottom-anchored Overlay layer surface 640x200 (namespace
 *       `sevyn-test-osk`, dark slate, exclusive zone 0, keyboard
 *       interactivity none) — the Shell OSK's shape. Logs OSK READY
 *       and OSK PRESS on pointer press. It must never take keyboard
 *       focus: the press goes to it via pointer focus while the
 *       text field keeps keyboard focus.
 *
 * Usage: input-method-client field | ime | vk | osk
 *
 * Exit 0 on the reported outcome, 1 on a setup failure. Runs until
 * killed.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#include "text-input-unstable-v3-client-protocol.h"
#include "input-method-unstable-v2-client-protocol.h"
#include "virtual-keyboard-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"
#ifdef HAVE_WLR_LAYER_SHELL
#include "wlr-layer-shell-unstable-v1-client-protocol.h"
#endif

#define FIELD_COLOR 0xff0055ff
#define FIELD_W 400
#define FIELD_H 300
#define POPUP_W 200
#define POPUP_H 60
#define POPUP_COLOR 0xffff00ff
#define OSK_W 640
#define OSK_H 200
#define OSK_COLOR 0xff2a2f3a

static const char *g_mode = NULL;
static struct wl_display *g_display = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct wl_keyboard *g_keyboard = NULL;
static struct zwp_text_input_manager_v3 *g_ti_manager = NULL;
static struct zwp_input_method_manager_v2 *g_im_manager = NULL;
static struct zwp_virtual_keyboard_manager_v1 *g_vk_manager = NULL;
#ifdef HAVE_WLR_LAYER_SHELL
static struct zwlr_layer_shell_v1 *g_layer_shell = NULL;
static struct zwlr_layer_surface_v1 *g_layer_surface = NULL;
#endif

static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;

/* field mode */
static struct zwp_text_input_v3 *g_text_input = NULL;
static int32_t g_w = FIELD_W, g_h = FIELD_H;
static bool g_configured = false;
/* ime mode */
static struct zwp_input_method_v2 *g_input_method = NULL;
static struct wl_surface *g_popup_surface = NULL;
static struct zwp_input_popup_surface_v2 *g_popup = NULL;
static int g_done_count = 0;
static bool g_ime_committed = false;
/* Whether the IME is currently the active input method. The
 * commit must wait for activation, not just for a `done`: Smithay
 * sends a `done` with every deactivate too (`deactivate_input_method`
 * sends deactivate + done, and it runs on every keyboard-focus
 * gain), and a commit_string sent while inactive is dropped — the
 * text input is not active then. A correct IME only sends text
 * while activated. */
static bool g_activated = false;
/* vk mode */
static struct zwp_virtual_keyboard_v1 *g_vk = NULL;

static void log_line(const char *prefix, const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    printf("%s ", prefix);
    vprintf(fmt, args);
    printf("\n");
    fflush(stdout);
    va_end(args);
}

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. Returns 0 normally, -1 on display error.
 * (Same shape as drag-drop-client.c: a blocking dispatch would wait
 * forever when no events arrive.) */
static int pump(int timeout_ms) {
    struct pollfd pfd;
    pfd.fd = wl_display_get_fd(g_display);
    pfd.events = POLLIN;
    pfd.revents = 0;
    while (wl_display_prepare_read(g_display) != 0) {
        if (wl_display_dispatch_pending(g_display) < 0) {
            return -1;
        }
    }
    wl_display_flush(g_display);
    int ret = poll(&pfd, 1, timeout_ms);
    if (ret < 0) {
        wl_display_cancel_read(g_display);
        return errno == EINTR ? 0 : -1;
    }
    if (ret == 0) {
        wl_display_cancel_read(g_display);
        return 0;
    }
    if (wl_display_read_events(g_display) < 0) {
        return -1;
    }
    if (wl_display_dispatch_pending(g_display) < 0) {
        return -1;
    }
    return 0;
}

/* Dispatch until `*flag` is true or the timeout (seconds) elapses.
 * Returns 0 on flag, -1 on timeout, -2 on display error/disconnect. */
static int wait_flag(bool *flag, int timeout_s) {
    int waited_ms = 0;
    while (!*flag && waited_ms < timeout_s * 1000) {
        if (pump(100) < 0) {
            return -2;
        }
        waited_ms += 100;
    }
    return *flag ? 0 : -1;
}

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

/* --- shm buffer ---------------------------------------------------------- */
static struct wl_buffer *create_buffer(int32_t w, int32_t h, uint32_t color) {
    int size = w * h * 4;
    int fd = memfd_create("sevyn-input-method-shm", MFD_CLOEXEC);
    if (fd < 0) {
        return NULL;
    }
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return NULL;
    }
    uint32_t *pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) {
        close(fd);
        return NULL;
    }
    for (int i = 0; i < w * h; i++) {
        pixels[i] = color;
    }
    munmap(pixels, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer =
        wl_shm_pool_create_buffer(pool, 0, w, h, w * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    return buffer;
}

static void commit_buffer(struct wl_surface *surface, int32_t w, int32_t h,
                          uint32_t color) {
    struct wl_buffer *buffer = create_buffer(w, h, color);
    if (buffer == NULL) {
        fprintf(stderr, "IM FAIL: shm buffer creation failed\n");
        exit(1);
    }
    wl_surface_attach(surface, buffer, 0, 0);
    wl_surface_commit(surface);
    wl_display_flush(g_display);
}

/* --- field: text input ---------------------------------------------------- */
static void ti_enter(void *data, struct zwp_text_input_v3 *ti,
                     struct wl_surface *surface) {
    (void)data;
    (void)ti;
    (void)surface;
    log_line("TI", "ENTER");
    zwp_text_input_v3_enable(g_text_input);
    zwp_text_input_v3_set_surrounding_text(g_text_input, "hello", 5, 5);
    zwp_text_input_v3_set_content_type(
        g_text_input, ZWP_TEXT_INPUT_V3_CONTENT_HINT_NONE,
        ZWP_TEXT_INPUT_V3_CONTENT_PURPOSE_NORMAL);
    zwp_text_input_v3_set_cursor_rectangle(g_text_input, 10, 10, 5, 20);
    zwp_text_input_v3_commit(g_text_input);
    wl_display_flush(g_display);
}

static void ti_leave(void *data, struct zwp_text_input_v3 *ti,
                     struct wl_surface *surface) {
    (void)data;
    (void)ti;
    (void)surface;
    log_line("TI", "LEAVE");
    zwp_text_input_v3_disable(g_text_input);
    zwp_text_input_v3_commit(g_text_input);
    wl_display_flush(g_display);
}

static void ti_preedit_string(void *data, struct zwp_text_input_v3 *ti,
                              const char *text, int32_t cursor_begin,
                              int32_t cursor_end) {
    (void)data;
    (void)ti;
    log_line("TI", "PREEDIT text=%s cursor=%d,%d", text ? text : "",
             cursor_begin, cursor_end);
}

static void ti_commit_string(void *data, struct zwp_text_input_v3 *ti,
                             const char *text) {
    (void)data;
    (void)ti;
    log_line("TI", "COMMIT text=%s", text ? text : "");
}

static void ti_delete_surrounding_text(void *data, struct zwp_text_input_v3 *ti,
                                       uint32_t before_length,
                                       uint32_t after_length) {
    (void)data;
    (void)ti;
    log_line("TI", "DELETE before=%u after=%u", before_length, after_length);
}

static void ti_done(void *data, struct zwp_text_input_v3 *ti, uint32_t serial) {
    (void)data;
    (void)ti;
    log_line("TI", "DONE serial=%u", serial);
}

static const struct zwp_text_input_v3_listener g_ti_listener = {
    .enter = ti_enter,
    .leave = ti_leave,
    .preedit_string = ti_preedit_string,
    .commit_string = ti_commit_string,
    .delete_surrounding_text = ti_delete_surrounding_text,
    .done = ti_done,
};

/* --- field: keyboard ------------------------------------------------------ */
static void keyboard_keymap(void *data, struct wl_keyboard *keyboard,
                            uint32_t format, int32_t fd, uint32_t size) {
    (void)data;
    (void)keyboard;
    (void)format;
    (void)size;
    close(fd);
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    (void)keys;
    log_line("TI", "KEYBOARD ENTER");
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    log_line("TI", "KEYBOARD LEAVE");
}

static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)time;
    log_line("TI", "KEY key=%u state=%s", key,
             state == WL_KEYBOARD_KEY_STATE_PRESSED ? "pressed" : "released");
}

static void keyboard_modifiers(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                               uint32_t mods_depressed, uint32_t mods_latched,
                               uint32_t mods_locked, uint32_t group) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)mods_depressed;
    (void)mods_latched;
    (void)mods_locked;
    (void)group;
}

static void keyboard_repeat_info(void *data, struct wl_keyboard *keyboard, int32_t rate,
                                 int32_t delay) {
    (void)data;
    (void)keyboard;
    (void)rate;
    (void)delay;
}

static const struct wl_keyboard_listener g_keyboard_listener = {
    .keymap = keyboard_keymap,
    .enter = keyboard_enter,
    .leave = keyboard_leave,
    .key = keyboard_key,
    .modifiers = keyboard_modifiers,
    .repeat_info = keyboard_repeat_info,
};

/* --- ime ------------------------------------------------------------------ */
/* Forward declaration: the popup listener is defined below the IME
 * listener, but `im_activate` requests the popup surface. */
static const struct zwp_input_popup_surface_v2_listener g_popup_listener;

static void im_activate(void *data, struct zwp_input_method_v2 *im) {
    (void)data;
    (void)im;
    g_activated = true;
    log_line("IME", "ACTIVATE");
    if (g_popup == NULL) {
        g_popup_surface = wl_compositor_create_surface(g_compositor);
        if (g_popup_surface == NULL) {
            log_line("IME", "FAIL: popup surface creation failed");
            return;
        }
        g_popup = zwp_input_method_v2_get_input_popup_surface(im, g_popup_surface);
        zwp_input_popup_surface_v2_add_listener(g_popup, &g_popup_listener, NULL);
        commit_buffer(g_popup_surface, POPUP_W, POPUP_H, POPUP_COLOR);
        log_line("IME", "POPUP REQUESTED");
    }
}

static void im_deactivate(void *data, struct zwp_input_method_v2 *im) {
    (void)data;
    (void)im;
    g_activated = false;
    log_line("IME", "DEACTIVATE");
}

static void im_surrounding_text(void *data, struct zwp_input_method_v2 *im,
                                const char *text, uint32_t cursor, uint32_t anchor) {
    (void)data;
    (void)im;
    log_line("IME", "SURROUNDING text=%s cursor=%u anchor=%u", text ? text : "",
             cursor, anchor);
}

static void im_text_change_cause(void *data, struct zwp_input_method_v2 *im,
                                 uint32_t cause) {
    (void)data;
    (void)im;
    log_line("IME", "CHANGE_CAUSE cause=%u", cause);
}

static void im_content_type(void *data, struct zwp_input_method_v2 *im, uint32_t hint,
                            uint32_t purpose) {
    (void)data;
    (void)im;
    log_line("IME", "CONTENT hint=%u purpose=%u", hint, purpose);
}

static void im_done(void *data, struct zwp_input_method_v2 *im) {
    (void)data;
    (void)im;
    g_done_count++;
    log_line("IME", "DONE count=%d", g_done_count);
    if (!g_activated || g_ime_committed) {
        return;
    }
    g_ime_committed = true;
    /* The commit serial is the count of `done` events received —
     * Smithay compares it against its own done counter and
     * discards the state on a mismatch, so the commit must wait
     * for a `done` that follows activation, not ride on activate
     * itself (and never on a deactivate's `done`, which arrives
     * while the text input is inactive). */
    zwp_input_method_v2_commit_string(im, "hello-ime");
    zwp_input_method_v2_set_preedit_string(im, "pre", 0, 3);
    zwp_input_method_v2_commit(im, (uint32_t)g_done_count);
    wl_display_flush(g_display);
    log_line("IME", "COMMITTED serial=%d", g_done_count);
}

static void im_unavailable(void *data, struct zwp_input_method_v2 *im) {
    (void)data;
    (void)im;
    log_line("IME", "UNAVAILABLE");
}

static const struct zwp_input_method_v2_listener g_im_listener = {
    .activate = im_activate,
    .deactivate = im_deactivate,
    .surrounding_text = im_surrounding_text,
    .text_change_cause = im_text_change_cause,
    .content_type = im_content_type,
    .done = im_done,
    .unavailable = im_unavailable,
};

static void popup_text_input_rectangle(void *data,
                                       struct zwp_input_popup_surface_v2 *popup,
                                       int32_t x, int32_t y, int32_t width,
                                       int32_t height) {
    (void)data;
    (void)popup;
    log_line("IME", "POPUP RECT x=%d y=%d w=%d h=%d", x, y, width, height);
}

static const struct zwp_input_popup_surface_v2_listener g_popup_listener = {
    .text_input_rectangle = popup_text_input_rectangle,
};

/* --- pointer (osk only) --------------------------------------------------- */
static void pointer_enter(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    (void)x;
    (void)y;
}

static void pointer_leave(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
}

static void pointer_motion(void *data, struct wl_pointer *pointer, uint32_t time,
                           wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)x;
    (void)y;
}

static void pointer_button(void *data, struct wl_pointer *pointer, uint32_t serial,
                           uint32_t time, uint32_t button, uint32_t state) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)time;
    if (button != 272 || state != WL_POINTER_BUTTON_STATE_PRESSED) {
        return;
    }
    log_line("OSK", "PRESS");
}

static void pointer_axis(void *data, struct wl_pointer *pointer, uint32_t time,
                         uint32_t axis, wl_fixed_t value) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)axis;
    (void)value;
}

static void pointer_frame(void *data, struct wl_pointer *pointer) {
    (void)data;
    (void)pointer;
}

static void pointer_axis_source(void *data, struct wl_pointer *pointer,
                                uint32_t axis_source) {
    (void)data;
    (void)pointer;
    (void)axis_source;
}

static void pointer_axis_stop(void *data, struct wl_pointer *pointer, uint32_t time,
                              uint32_t axis) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)axis;
}

static void pointer_axis_discrete(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t discrete) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)discrete;
}

static void pointer_axis_value120(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t value120) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)value120;
}

static void pointer_axis_relative_direction(void *data, struct wl_pointer *pointer,
                                            uint32_t axis, uint32_t direction) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)direction;
}

static const struct wl_pointer_listener g_pointer_listener = {
    .enter = pointer_enter,
    .leave = pointer_leave,
    .motion = pointer_motion,
    .button = pointer_button,
    .axis = pointer_axis,
    .frame = pointer_frame,
    .axis_source = pointer_axis_source,
    .axis_stop = pointer_axis_stop,
    .axis_discrete = pointer_axis_discrete,
    .axis_value120 = pointer_axis_value120,
    .axis_relative_direction = pointer_axis_relative_direction,
};

/* --- seat ----------------------------------------------------------------- */
static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t caps) {
    (void)data;
    bool want_pointer = strcmp(g_mode, "osk") == 0;
    bool want_keyboard = strcmp(g_mode, "field") == 0;
    if (want_pointer && (caps & WL_SEAT_CAPABILITY_POINTER) && g_pointer == NULL) {
        g_pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(g_pointer, &g_pointer_listener, NULL);
    }
    if (want_keyboard && (caps & WL_SEAT_CAPABILITY_KEYBOARD) && g_keyboard == NULL) {
        g_keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(g_keyboard, &g_keyboard_listener, NULL);
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data;
    (void)seat;
    (void)name;
}

static const struct wl_seat_listener g_seat_listener = {
    .capabilities = seat_capabilities,
    .name = seat_name,
};

/* --- xdg toplevel (field) ------------------------------------------------- */
static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height,
                               struct wl_array *states) {
    (void)data;
    (void)toplevel;
    (void)states;
    if (width > 0) {
        g_w = width;
    }
    if (height > 0) {
        g_h = height;
    }
    g_configured = true;
    log_line("TI", "CONFIGURE w=%d h=%d", g_w, g_h);
    commit_buffer(g_surface, g_w, g_h, FIELD_COLOR);
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
    log_line("TI", "CLOSE-RECEIVED");
}

static void toplevel_configure_bounds(void *data, struct xdg_toplevel *toplevel,
                                      int32_t width, int32_t height) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
}

static void toplevel_wm_capabilities(void *data, struct xdg_toplevel *toplevel,
                                     struct wl_array *capabilities) {
    (void)data;
    (void)toplevel;
    (void)capabilities;
}

static const struct xdg_toplevel_listener g_toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
    .configure_bounds = toplevel_configure_bounds,
    .wm_capabilities = toplevel_wm_capabilities,
};

static void xdg_surface_configure(void *data, struct xdg_surface *surface,
                                  uint32_t serial) {
    (void)data;
    xdg_surface_ack_configure(surface, serial);
}

static const struct xdg_surface_listener g_xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}

static const struct xdg_wm_base_listener g_wm_base_listener = {
    .ping = wm_base_ping,
};

#ifdef HAVE_WLR_LAYER_SHELL
/* --- layer surface (osk) -------------------------------------------------- */
static void layer_configure(void *data, struct zwlr_layer_surface_v1 *layer_surface,
                            uint32_t serial, uint32_t width, uint32_t height) {
    (void)data;
    zwlr_layer_surface_v1_ack_configure(layer_surface, serial);
    log_line("OSK", "CONFIGURE width=%u height=%u", width, height);
    if (width == 0 || height == 0) {
        return;
    }
    if (g_configured && g_w == (int32_t)width && g_h == (int32_t)height) {
        return;
    }
    g_w = (int32_t)width;
    g_h = (int32_t)height;
    g_configured = true;
    commit_buffer(g_surface, g_w, g_h, OSK_COLOR);
}

static void layer_closed(void *data, struct zwlr_layer_surface_v1 *layer_surface) {
    (void)data;
    (void)layer_surface;
    log_line("OSK", "CLOSED");
}

static const struct zwlr_layer_surface_v1_listener g_layer_surface_listener = {
    .configure = layer_configure,
    .closed = layer_closed,
};
#endif /* HAVE_WLR_LAYER_SHELL */

/* --- registry ------------------------------------------------------------- */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface,
                                        version < 4 ? version : 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface,
                                  version < 5 ? version : 5);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
    } else if (strcmp(interface, zwp_text_input_manager_v3_interface.name) == 0) {
        g_ti_manager = wl_registry_bind(
            registry, name, &zwp_text_input_manager_v3_interface,
            version < 1 ? version : 1);
    } else if (strcmp(interface, zwp_input_method_manager_v2_interface.name) == 0) {
        g_im_manager = wl_registry_bind(
            registry, name, &zwp_input_method_manager_v2_interface,
            version < 1 ? version : 1);
    } else if (strcmp(interface, zwp_virtual_keyboard_manager_v1_interface.name) == 0) {
        g_vk_manager = wl_registry_bind(
            registry, name, &zwp_virtual_keyboard_manager_v1_interface,
            version < 1 ? version : 1);
#ifdef HAVE_WLR_LAYER_SHELL
    } else if (strcmp(interface, zwlr_layer_shell_v1_interface.name) == 0) {
        g_layer_shell = wl_registry_bind(registry, name,
                                         &zwlr_layer_shell_v1_interface,
                                         version < 1 ? version : 1);
#endif
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

static const struct wl_registry_listener g_registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

/* --- modes ---------------------------------------------------------------- */
static int run_field(void) {
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "IM FAIL: surface creation failed\n");
        return 1;
    }
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.input-method");
    xdg_toplevel_set_title(g_toplevel, "Input Method Field");
    if (g_ti_manager == NULL) {
        fprintf(stderr, "IM FAIL: no text-input manager global\n");
        return 1;
    }
    g_text_input = zwp_text_input_manager_v3_get_text_input(g_ti_manager, g_seat);
    zwp_text_input_v3_add_listener(g_text_input, &g_ti_listener, NULL);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "IM FAIL: no initial configure\n");
        return 1;
    }
    log_line("TI", "READY pid=%d", (int)getpid());
    for (;;) {
        if (pump(1000) < 0) {
            return 0;
        }
    }
}

static int run_ime(void) {
    if (g_im_manager == NULL) {
        fprintf(stderr, "IM FAIL: no input-method manager global\n");
        return 1;
    }
    g_input_method = zwp_input_method_manager_v2_get_input_method(g_im_manager, g_seat);
    zwp_input_method_v2_add_listener(g_input_method, &g_im_listener, NULL);
    wl_display_flush(g_display);
    log_line("IME", "READY pid=%d", (int)getpid());
    for (;;) {
        if (pump(1000) < 0) {
            return 0;
        }
    }
}

/* The standard US keymap, by include (resolves against the system
 * xkb data, as the compositor's own keymap does). The virtual
 * keyboard must send a keymap before any key, or the compositor
 * posts a NoKeymap error. */
static const char VK_KEYMAP[] =
    "xkb_keymap {\n"
    "  xkb_keycodes \"evdev+aliases(qwerty)\" { include \"evdev+aliases(qwerty)\" };\n"
    "  xkb_types \"complete\" { include \"complete\" };\n"
    "  xkb_compat \"complete\" { include \"complete\" };\n"
    "  xkb_symbols \"pc+us+inet(evdev)\" { include \"pc+us+inet(evdev)\" };\n"
    "};\n";

static int run_vk(void) {
    if (g_vk_manager == NULL) {
        fprintf(stderr, "IM FAIL: no virtual-keyboard manager global\n");
        return 1;
    }
    g_vk = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(g_vk_manager, g_seat);
    size_t keymap_len = strlen(VK_KEYMAP);
    int fd = memfd_create("sevyn-vk-keymap", MFD_CLOEXEC);
    if (fd < 0) {
        fprintf(stderr, "IM FAIL: vk keymap memfd failed\n");
        return 1;
    }
    if (ftruncate(fd, (off_t)keymap_len) < 0 ||
        write(fd, VK_KEYMAP, keymap_len) != (ssize_t)keymap_len) {
        fprintf(stderr, "IM FAIL: vk keymap write failed\n");
        close(fd);
        return 1;
    }
    zwp_virtual_keyboard_v1_keymap(g_vk, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd,
                                   (uint32_t)keymap_len);
    close(fd);
    wl_display_flush(g_display);
    log_line("VK", "READY pid=%d", (int)getpid());
    /* The field is focused by the time the harness starts this
     * client; a short delay lets the keymap land first. */
    pump(500);
    uint32_t t = now_ms();
    zwp_virtual_keyboard_v1_key(g_vk, t, 30, WL_KEYBOARD_KEY_STATE_PRESSED);
    wl_display_flush(g_display);
    pump(200);
    zwp_virtual_keyboard_v1_key(g_vk, now_ms(), 30, WL_KEYBOARD_KEY_STATE_RELEASED);
    wl_display_flush(g_display);
    log_line("VK", "SENT key=30");
    for (;;) {
        if (pump(1000) < 0) {
            return 0;
        }
    }
}

#ifdef HAVE_WLR_LAYER_SHELL
static int run_osk(void) {
    if (g_layer_shell == NULL) {
        fprintf(stderr, "IM FAIL: no layer shell global\n");
        return 1;
    }
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "IM FAIL: surface creation failed\n");
        return 1;
    }
    g_layer_surface = zwlr_layer_shell_v1_get_layer_surface(
        g_layer_shell, g_surface, NULL, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY,
        "sevyn-test-osk");
    zwlr_layer_surface_v1_add_listener(g_layer_surface, &g_layer_surface_listener,
                                       NULL);
    /* Compact floating (decision 5): an explicit 640x200, bottom
     * anchored only (centered horizontally), exclusive zone 0 so it
     * overlays without reserving space (decision 6), and no
     * keyboard interactivity so taps never steal focus. */
    zwlr_layer_surface_v1_set_size(g_layer_surface, OSK_W, OSK_H);
    zwlr_layer_surface_v1_set_anchor(g_layer_surface,
                                     ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM);
    zwlr_layer_surface_v1_set_exclusive_zone(g_layer_surface, 0);
    zwlr_layer_surface_v1_set_keyboard_interactivity(
        g_layer_surface, ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "IM FAIL: no layer configure\n");
        return 1;
    }
    log_line("OSK", "READY pid=%d", (int)getpid());
    for (;;) {
        if (pump(1000) < 0) {
            return 0;
        }
    }
}
#endif /* HAVE_WLR_LAYER_SHELL */

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: input-method-client field | ime | vk | osk\n");
        return 1;
    }
    g_mode = argv[1];
    bool is_field = strcmp(g_mode, "field") == 0;
    bool is_ime = strcmp(g_mode, "ime") == 0;
    bool is_vk = strcmp(g_mode, "vk") == 0;
    bool is_osk = strcmp(g_mode, "osk") == 0;
    if (!is_field && !is_ime && !is_vk && !is_osk) {
        fprintf(stderr, "usage: input-method-client field | ime | vk | osk\n");
        return 1;
    }

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "IM FAIL: cannot connect to Wayland\n");
        return 1;
    }
    struct wl_registry *registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_seat == NULL) {
        fprintf(stderr, "IM FAIL: missing globals\n");
        return 1;
    }
    if (is_field && (g_wm_base == NULL || g_ti_manager == NULL)) {
        fprintf(stderr, "IM FAIL: field needs xdg-shell + text-input\n");
        return 1;
    }
    if (is_ime && g_im_manager == NULL) {
        fprintf(stderr, "IM FAIL: ime needs input-method manager\n");
        return 1;
    }
    if (is_vk && g_vk_manager == NULL) {
        fprintf(stderr, "IM FAIL: vk needs virtual-keyboard manager\n");
        return 1;
    }
    wl_display_flush(g_display);

    if (is_field) {
        return run_field();
    }
    if (is_ime) {
        return run_ime();
    }
    if (is_vk) {
        return run_vk();
    }
#ifdef HAVE_WLR_LAYER_SHELL
    return run_osk();
#else
    fprintf(stderr, "IM FAIL: osk needs HAVE_WLR_LAYER_SHELL\n");
    return 1;
#endif
}
