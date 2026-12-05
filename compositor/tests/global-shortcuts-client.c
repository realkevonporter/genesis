// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * global-shortcuts-client.c — the global shortcuts check client
 * (Phase C10).
 *
 * The window-policy client (red/blue solid toplevel, 640x480, every
 * configure applied and logged) plus two things the C10 cases need:
 *
 * - every key press/release is logged (`KEY evdev=<n> state=<0|1>`,
 *   evdev codes: Left 105, Right 106, Up 103, Down 108, q 16, l 38),
 *   so the check can prove a key reached the app (forwarded) or did
 *   not (swallowed by a global shortcut);
 * - an optional `inhibit` fifth argument creates a
 *   keyboard-shortcuts inhibitor for the surface, so the check can
 *   prove the conflict rule's inhibitor arm (and that the lock key
 *   bypasses it). The inhibitor's active/inactive events are logged.
 *
 * Usage:
 *   sevyn-global-shortcuts-client <red|blue> <app-id> <title> [inhibit]
 *
 * Logs (stdout, unbuffered):
 *   GLOBAL-SHORTCUTS READY pid=<pid> color=<color>   (after the first configure)
 *   CONFIGURE w=<w> h=<h> activated=<0|1>
 *   KEY evdev=<n> state=<0|1>
 *   INHIBITOR ACTIVE / INHIBITOR INACTIVE
 *   CLOSE-RECEIVED                              (a close request is ignored)
 */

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
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>
#include <wayland-client.h>

#include "keyboard-shortcuts-inhibit-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_keyboard *g_keyboard = NULL;
static struct zwp_keyboard_shortcuts_inhibit_manager_v1 *g_inhibit_manager = NULL;
static struct zwp_keyboard_shortcuts_inhibitor_v1 *g_inhibitor = NULL;
static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;

/* The fill colour (XRGB): red 0xffff0000, blue 0xff0000ff. */
static uint32_t g_colour = 0xffff0000;
static const char *g_colour_name = "red";
static int32_t g_w = 640;
static int32_t g_h = 480;
static bool g_configured = false;
static bool g_activated = false;
static bool g_want_inhibit = false;
static bool g_inhibitor_active = false;

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. A blocking `wl_display_dispatch` would wait
 * forever when no events arrive, so the configure wait pumps with a
 * timeout instead (see window-ops-client.c). */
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

static void log_line(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
    fputc('\n', stdout);
    fflush(stdout);
}

/* --- shm buffer ---------------------------------------------------------- */
static struct wl_buffer *create_buffer(int32_t w, int32_t h) {
    int size = w * h * 4;
    char template[] = "/tmp/sevyn-global-shortcuts-shm-XXXXXX";
    int fd = mkstemp(template);
    if (fd < 0) {
        return NULL;
    }
    unlink(template);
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
        pixels[i] = g_colour;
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
    log_line("CONFIGURE w=%d h=%d activated=%d", g_w, g_h, activated ? 1 : 0);
    commit_buffer();
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
    /* Ignored on purpose: the check kills the client itself. */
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

/* --- keyboard ------------------------------------------------------------ */
static void keyboard_keymap(void *data, struct wl_keyboard *keyboard, uint32_t format,
                            int32_t fd, uint32_t size) {
    (void)data;
    (void)keyboard;
    (void)format;
    (void)fd;
    (void)size;
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    (void)keys;
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
}

/* Log every key: the check's proof that a key reached the app
 * (forwarded) or did not (swallowed by a global shortcut). The key
 * is the evdev code (Left 105, Right 106, Up 103, Down 108, q 16,
 * l 38); state 1 is pressed, 0 released. */
static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)time;
    log_line("KEY evdev=%u state=%u", key, state);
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

static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t capabilities) {
    (void)data;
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

/* --- keyboard-shortcuts inhibitor ---------------------------------------- */
static void inhibitor_active(void *data,
                             struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor) {
    (void)data;
    (void)inhibitor;
    g_inhibitor_active = true;
    log_line("INHIBITOR ACTIVE");
}

static void inhibitor_inactive(void *data,
                               struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor) {
    (void)data;
    (void)inhibitor;
    g_inhibitor_active = false;
    log_line("INHIBITOR INACTIVE");
}

static const struct zwp_keyboard_shortcuts_inhibitor_v1_listener g_inhibitor_listener = {
    .active = inhibitor_active,
    .inactive = inhibitor_inactive,
};

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry,
                            uint32_t name, const char *interface,
                            uint32_t version) {
    (void)data;
    (void)version;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface, 5);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
    } else if (strcmp(interface, zwp_keyboard_shortcuts_inhibit_manager_v1_interface.name) == 0) {
        g_inhibit_manager = wl_registry_bind(
            registry, name, &zwp_keyboard_shortcuts_inhibit_manager_v1_interface, 1);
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

int main(int argc, char **argv) {
    if (argc < 4 || argc > 5) {
        fprintf(stderr, "usage: %s <red|blue> <app-id> <title> [inhibit]\n", argv[0]);
        return 2;
    }
    if (strcmp(argv[1], "red") == 0) {
        g_colour = 0xffff0000;
        g_colour_name = "red";
    } else if (strcmp(argv[1], "blue") == 0) {
        g_colour = 0xff0000ff;
        g_colour_name = "blue";
    } else {
        fprintf(stderr, "unknown colour: %s\n", argv[1]);
        return 2;
    }
    const char *app_id = argv[2];
    const char *title = argv[3];
    if (argc == 5) {
        if (strcmp(argv[4], "inhibit") != 0) {
            fprintf(stderr, "unknown fifth argument: %s (want 'inhibit')\n", argv[4]);
            return 2;
        }
        g_want_inhibit = true;
    }

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "wl_display_connect failed: %s\n", strerror(errno));
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_wm_base == NULL || g_seat == NULL) {
        fprintf(stderr, "missing globals: compositor=%p shm=%p wm_base=%p seat=%p\n",
                (void *)g_compositor, (void *)g_shm, (void *)g_wm_base, (void *)g_seat);
        return 1;
    }
    if (g_want_inhibit && g_inhibit_manager == NULL) {
        fprintf(stderr, "inhibit requested but no shortcuts-inhibit manager global\n");
        return 1;
    }
    xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);

    g_surface = wl_compositor_create_surface(g_compositor);
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, app_id);
    xdg_toplevel_set_title(g_toplevel, title);
    wl_surface_commit(g_surface);
    wl_display_flush(g_display);

    /* Wait for the first configure (up to 10 s), then report ready. */
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "no configure in 10 s\n");
        return 1;
    }
    /* The inhibitor is created after the surface exists; it
     * activates at once when this surface is the keyboard focus,
     * else on focus arrival (the focus hook). */
    if (g_want_inhibit) {
        g_inhibitor = zwp_keyboard_shortcuts_inhibit_manager_v1_inhibit_shortcuts(
            g_inhibit_manager, g_surface, g_seat);
        zwp_keyboard_shortcuts_inhibitor_v1_add_listener(
            g_inhibitor, &g_inhibitor_listener, NULL);
        wl_display_flush(g_display);
    }
    log_line("GLOBAL-SHORTCUTS READY pid=%d color=%s", getpid(), g_colour_name);
    (void)g_activated;

    while (wl_display_dispatch(g_display) != -1) {
        /* The configure / key handlers do the work. */
    }
    return 0;
}
