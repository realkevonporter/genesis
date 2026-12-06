/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * overlay-layer-client.c — the overlay-layer (P9a) test client.
 *
 * A Wayland client with two modes, both solid-filled so a screencopy
 * can tell at a glance which surface is on top at a probe point:
 *
 *   toplevel <red|green|blue>
 *       One xdg toplevel, 1280x700 at the cascade origin (client area
 *       (1,41): the 40px title bar + 1px border sit above it), like
 *       always-on-top-client.c. Every configure is logged
 *       (CONFIGURE w=.. h=.. activated=..), so the check can see
 *       which window holds keyboard focus and whether the toplevel
 *       was ever resized.
 *
 *   layer <red|green|blue>
 *       One Overlay layer surface (namespace "sevyn-ai-overlay", the
 *       namespace the SevynOS AI overlay will use), anchor TOP|RIGHT,
 *       size 360x768, margin-top 32 (clears the top bar, like the
 *       real overlay's 32px), exclusive zone 0 (floats without
 *       reserving space), keyboard interactivity EXCLUSIVE (the
 *       sidebar has a TextInput). Its input region is the TOP HALF
 *       only (360x384), so the bottom half of its rect proves
 *       click-through: a click there must reach the toplevel below.
 *       Pointer button / keyboard enter / key events are logged, so
 *       the check can see input land on the layer.
 *
 * Usage: overlay-layer-client toplevel <color> | layer <color>
 *
 *   Prints OVERLAY-LAYER READY pid=<pid> after the first configure,
 *   then keeps running until killed. Exit 0 on the reported outcome,
 *   1 on a setup failure.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "wlr-layer-shell-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

/* The layer geometry (the P9a overlay's): 360 wide, full height minus
 * the 32px top bar, right-anchored with a 32px top margin. The input
 * region covers the top half only (the click-through proof). */
#define LAYER_W 360
#define LAYER_H 768
#define LAYER_MARGIN_TOP 32
#define LAYER_REGION_H 384

static struct wl_display *g_display = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct zwlr_layer_shell_v1 *g_layer_shell = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct wl_keyboard *g_keyboard = NULL;

static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;
static struct zwlr_layer_surface_v1 *g_layer_surface = NULL;

static bool g_is_layer = false;
/* Current content size (the last configured size, or the initial one). */
static int32_t g_w = 1280, g_h = 700;
/* Last toplevel configure's activation, for the focus verdicts. */
static bool g_activated = false;
static bool g_configured = false;
/* The solid fill color, XRGB8888. */
static uint32_t g_color = 0xffff0000;

static void log_line(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    printf("OVERLAY-LAYER ");
    vprintf(fmt, args);
    printf("\n");
    fflush(stdout);
    va_end(args);
}

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. Returns 0 normally, -1 on display error.
 * (Same shape as always-on-top-client.c: a blocking
 * wl_display_dispatch would wait forever when no events arrive.) */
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

/* --- shm buffer ---------------------------------------------------------- */
static struct wl_buffer *create_buffer(int32_t w, int32_t h) {
    int size = w * h * 4;
    char template[] = "/tmp/sevyn-overlay-layer-shm-XXXXXX";
    int fd = mkstemp(template);
    if (fd < 0) {
        return NULL;
    }
    unlink(template);
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return NULL;
    }
    uint32_t *pixels =
        mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) {
        close(fd);
        return NULL;
    }
    for (int i = 0; i < w * h; i++) {
        pixels[i] = g_color;
    }
    munmap(pixels, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer =
        wl_shm_pool_create_buffer(pool, 0, w, h, w * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    return buffer;
}

static void commit_buffer(void) {
    struct wl_buffer *buffer = create_buffer(g_w, g_h);
    if (buffer == NULL) {
        log_line("FAIL: shm buffer creation failed");
        exit(1);
    }
    wl_surface_attach(g_surface, buffer, 0, 0);
    wl_surface_commit(g_surface);
    wl_display_flush(g_display);
}

/* --- xdg toplevel -------------------------------------------------------- */
static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height,
                               struct wl_array *states) {
    (void)data;
    (void)toplevel;
    bool activated = false;
    uint32_t *state;
    wl_array_for_each(state, states) {
        if (*state == XDG_TOPLEVEL_STATE_ACTIVATED) {
            activated = true;
        }
    }
    if (width > 0) {
        g_w = width;
    }
    if (height > 0) {
        g_h = height;
    }
    g_activated = activated;
    g_configured = true;
    log_line("CONFIGURE w=%d h=%d activated=%d", g_w, g_h,
             activated ? 1 : 0);
    commit_buffer();
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
    log_line("CLOSE-RECEIVED");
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
    (void) surface;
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

/* --- layer surface -------------------------------------------------------- */
static void layer_configure(void *data,
                            struct zwlr_layer_surface_v1 *layer_surface,
                            uint32_t serial, uint32_t width, uint32_t height) {
    (void)data;
    zwlr_layer_surface_v1_ack_configure(layer_surface, serial);
    log_line("CONFIGURE w=%u h=%u", width, height);
    if (width == 0 || height == 0) {
        return;
    }
    if (g_configured && g_w == (int32_t)width && g_h == (int32_t)height) {
        return;
    }
    g_w = (int32_t)width;
    g_h = (int32_t)height;
    g_configured = true;
    commit_buffer();
}

static void layer_closed(void *data,
                         struct zwlr_layer_surface_v1 *layer_surface) {
    (void)data;
    (void)layer_surface;
    log_line("CLOSED");
}

static const struct zwlr_layer_surface_v1_listener g_layer_surface_listener = {
    .configure = layer_configure,
    .closed = layer_closed,
};

/* --- seat: pointer + keyboard -------------------------------------------- */
static void pointer_enter(void *data, struct wl_pointer *pointer,
                          uint32_t serial, struct wl_surface *surface,
                          wl_fixed_t sx, wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    log_line("POINTER-ENTER x=%d y=%d", wl_fixed_to_int(sx),
             wl_fixed_to_int(sy));
}

static void pointer_leave(void *data, struct wl_pointer *pointer,
                          uint32_t serial, struct wl_surface *surface) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    log_line("POINTER-LEAVE");
}

static void pointer_motion(void *data, struct wl_pointer *pointer,
                           uint32_t time, wl_fixed_t sx, wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)sx;
    (void)sy;
}

static void pointer_button(void *data, struct wl_pointer *pointer,
                           uint32_t serial, uint32_t time, uint32_t button,
                           uint32_t state) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)time;
    log_line("POINTER-BUTTON button=%u state=%s", button,
             state == WL_POINTER_BUTTON_STATE_PRESSED ? "pressed"
                                                      : "released");
}

static void pointer_axis(void *data, struct wl_pointer *pointer,
                         uint32_t time, uint32_t axis, wl_fixed_t value) {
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

static void pointer_axis_stop(void *data, struct wl_pointer *pointer,
                              uint32_t time, uint32_t axis) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)axis;
}

static void pointer_axis_discrete(void *data, struct wl_pointer *pointer,
                                  uint32_t axis, int32_t discrete) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)discrete;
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
};

static void keyboard_keymap(void *data, struct wl_keyboard *keyboard,
                            uint32_t format, int32_t fd, uint32_t size) {
    (void)data;
    (void)keyboard;
    (void)format;
    (void)size;
    close(fd);
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard,
                           uint32_t serial, struct wl_surface *surface,
                           struct wl_array *keys) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    (void)keys;
    log_line("KEYBOARD-ENTER");
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard,
                           uint32_t serial, struct wl_surface *surface) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    log_line("KEYBOARD-LEAVE");
}

static void keyboard_key(void *data, struct wl_keyboard *keyboard,
                         uint32_t serial, uint32_t time, uint32_t key,
                         uint32_t state) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)time;
    log_line("KEY key=%u state=%s", key,
             state == WL_KEYBOARD_KEY_STATE_PRESSED ? "pressed" : "released");
}

static void keyboard_modifiers(void *data, struct wl_keyboard *keyboard,
                               uint32_t serial, uint32_t mods_depressed,
                               uint32_t mods_latched, uint32_t mods_locked,
                               uint32_t group) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)mods_depressed;
    (void)mods_latched;
    (void)mods_locked;
    (void)group;
}

static void keyboard_repeat_info(void *data, struct wl_keyboard *keyboard,
                                 int32_t rate, int32_t delay) {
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

static void seat_capabilities(void *data, struct wl_seat *seat,
                              uint32_t capabilities) {
    (void)data;
    if ((capabilities & WL_SEAT_CAPABILITY_POINTER) && g_pointer == NULL) {
        g_pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(g_pointer, &g_pointer_listener, NULL);
    }
    if ((capabilities & WL_SEAT_CAPABILITY_KEYBOARD) && g_keyboard == NULL) {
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
    } else if (strcmp(interface, zwlr_layer_shell_v1_interface.name) == 0) {
        g_layer_shell = wl_registry_bind(registry, name,
                                         &zwlr_layer_shell_v1_interface,
                                         version < 4 ? version : 4);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface,
                                  version < 5 ? version : 5);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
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

static int run_toplevel(const char *color) {
    g_w = 1280;
    g_h = 700;
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: surface creation failed\n");
        return 1;
    }
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.overlay-layer");
    char title[64];
    snprintf(title, sizeof(title), "Overlay Layer %s", color);
    xdg_toplevel_set_title(g_toplevel, title);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: no initial configure\n");
        return 1;
    }
    log_line("READY pid=%d", (int)getpid());
    for (;;) {
        if (wl_display_dispatch(g_display) < 0) {
            return 0;
        }
    }
}

static int run_layer(void) {
    if (g_layer_shell == NULL) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: no layer shell global\n");
        return 1;
    }
    g_w = LAYER_W;
    g_h = LAYER_H;
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: surface creation failed\n");
        return 1;
    }
    g_layer_surface = zwlr_layer_shell_v1_get_layer_surface(
        g_layer_shell, g_surface, NULL, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY,
        "sevyn-ai-overlay");
    zwlr_layer_surface_v1_add_listener(g_layer_surface,
                                       &g_layer_surface_listener, NULL);
    /* The P9a overlay geometry: explicit 360x768, TOP|RIGHT anchored
     * with a 32px top margin (clears the top bar), exclusive zone 0
     * so it floats without reserving space, keyboard EXCLUSIVE so
     * the sidebar's TextInput takes keys. */
    zwlr_layer_surface_v1_set_size(g_layer_surface, LAYER_W, LAYER_H);
    zwlr_layer_surface_v1_set_anchor(
        g_layer_surface, ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP |
                             ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT);
    zwlr_layer_surface_v1_set_margin(g_layer_surface, LAYER_MARGIN_TOP, 0, 0, 0);
    zwlr_layer_surface_v1_set_exclusive_zone(g_layer_surface, 0);
    zwlr_layer_surface_v1_set_keyboard_interactivity(
        g_layer_surface,
        ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_EXCLUSIVE);
    /* Input region = the top half only: a click in the bottom half
     * of the layer's rect must fall through to the toplevel below. */
    struct wl_region *region = wl_compositor_create_region(g_compositor);
    wl_region_add(region, 0, 0, LAYER_W, LAYER_REGION_H);
    wl_surface_set_input_region(g_surface, region);
    wl_region_destroy(region);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: no layer configure\n");
        return 1;
    }
    log_line("READY pid=%d", (int)getpid());
    for (;;) {
        if (pump(1000) < 0) {
            return 0;
        }
    }
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr,
                "usage: overlay-layer-client toplevel <red|green|blue> | "
                "layer <red|green|blue>\n");
        return 1;
    }
    const char *mode = argv[1];
    const char *color = argv[2];
    if (strcmp(color, "red") == 0) {
        g_color = 0xffff0000;
    } else if (strcmp(color, "green") == 0) {
        g_color = 0xff00ff00;
    } else if (strcmp(color, "blue") == 0) {
        g_color = 0xff0000ff;
    } else {
        fprintf(stderr, "OVERLAY-LAYER FAIL: unknown color %s\n", color);
        return 1;
    }
    g_is_layer = strcmp(mode, "layer") == 0;
    if (!g_is_layer && strcmp(mode, "toplevel") != 0) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: unknown mode %s\n", mode);
        return 1;
    }

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: cannot connect to Wayland\n");
        return 1;
    }
    struct wl_registry *registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_wm_base == NULL) {
        fprintf(stderr, "OVERLAY-LAYER FAIL: missing globals\n");
        return 1;
    }

    return g_is_layer ? run_layer() : run_toplevel(color);
}
