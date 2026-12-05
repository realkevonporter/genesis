// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * window-policy-client.c — the window switcher + overview + workspaces
 * check client (Phase C6).
 *
 * Maps one xdg toplevel filled solid with the given colour (red or
 * blue) at 640x480, with the given app id + title, and holds it:
 * every configure is applied (resize + recommit) and logged, so the
 * check can prove activation changes (a configure with
 * activated=1/0) as well as the screencopy pixel proofs.
 *
 * Usage:
 *   sevyn-window-policy-client <red|blue> <app-id> <title>
 *
 * Logs (stdout, unbuffered):
 *   WINDOW-POLICY READY pid=<pid> color=<color>   (after the first configure)
 *   CONFIGURE w=<w> h=<h> activated=<0|1>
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

#include "xdg-shell-client-protocol.h"

static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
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
    char template[] = "/tmp/sevyn-window-policy-shm-XXXXXX";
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
    if (argc != 4) {
        fprintf(stderr, "usage: %s <red|blue> <app-id> <title>\n", argv[0]);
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

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "wl_display_connect failed: %s\n", strerror(errno));
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_wm_base == NULL) {
        fprintf(stderr, "missing globals: compositor=%p shm=%p wm_base=%p\n",
                (void *)g_compositor, (void *)g_shm, (void *)g_wm_base);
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
    log_line("WINDOW-POLICY READY pid=%d color=%s", getpid(), g_colour_name);
    (void)g_activated;

    while (wl_display_dispatch(g_display) != -1) {
        /* The configure handler does the work. */
    }
    return 0;
}
