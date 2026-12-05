/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * always-on-top-client.c — the always-on-top (C8) test client.
 *
 * A Wayland client that maps one xdg toplevel against the nested
 * backend's single output (1280x800, SEVYN-1) and lets the check
 * script drive it through the bridge. The window fills its buffer
 * solid in its color (red / green / blue) so a screencopy can tell
 * at a glance which window is on top at the overlap point.
 *
 * Usage: always-on-top-client <red|green|blue>
 *
 *   Maps a 640x480 window (app_id sevyn.always-on-top, title
 *   "Always On Top <color>"), prints ALWAYS-ON-TOP READY pid=<pid>,
 *   then keeps running: every configure is acked and committed at
 *   the configured size, and every configure is logged
 *   (ALWAYS-ON-TOP CONFIGURE w=.. h=.. activated=..), so the check
 *   can see which window holds keyboard focus.
 *
 * Exit 0 on the reported outcome, 1 on a setup failure. Runs until
 * killed.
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

#include "xdg-shell-client-protocol.h"

static struct wl_display *g_display = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;

static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;

/* Current content size (the last configured size, or the initial one). */
static int32_t g_w = 640, g_h = 480;
/* Last configure's activation, for the focus verdicts. */
static bool g_activated = false;
static bool g_configured = false;
/* The solid fill color, XRGB8888. */
static uint32_t g_color = 0xffff0000;

static void log_line(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    printf("ALWAYS-ON-TOP ");
    vprintf(fmt, args);
    printf("\n");
    fflush(stdout);
    va_end(args);
}

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. Returns 0 normally, -1 on display error.
 * A blocking `wl_display_dispatch` would wait forever when no events
 * arrive — the initial-configure wait must time out instead, so the
 * check fails fast when the compositor never configures. */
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
    char template[] = "/tmp/sevyn-always-on-top-shm-XXXXXX";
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
    if (argc < 2) {
        fprintf(stderr, "usage: always-on-top-client <red|green|blue>\n");
        return 1;
    }
    const char *color = argv[1];
    if (strcmp(color, "red") == 0) {
        g_color = 0xffff0000;
    } else if (strcmp(color, "green") == 0) {
        g_color = 0xff00ff00;
    } else if (strcmp(color, "blue") == 0) {
        g_color = 0xff0000ff;
    } else {
        fprintf(stderr, "ALWAYS-ON-TOP FAIL: unknown color %s\n", color);
        return 1;
    }

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "ALWAYS-ON-TOP FAIL: cannot connect to Wayland\n");
        return 1;
    }
    struct wl_registry *registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_wm_base == NULL) {
        fprintf(stderr, "ALWAYS-ON-TOP FAIL: missing globals\n");
        return 1;
    }

    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "ALWAYS-ON-TOP FAIL: surface creation failed\n");
        return 1;
    }
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.always-on-top");
    char title[64];
    snprintf(title, sizeof(title), "Always On Top %s", color);
    xdg_toplevel_set_title(g_toplevel, title);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "ALWAYS-ON-TOP FAIL: no initial configure\n");
        return 1;
    }
    log_line("READY pid=%d", (int)getpid());
    for (;;) {
        if (wl_display_dispatch(g_display) < 0) {
            return 0;
        }
    }
}
