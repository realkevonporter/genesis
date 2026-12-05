/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * fractional-scale-client.c — the fractional-scale (C3) test client.
 *
 * A Wayland client that exercises the compositor's
 * `wp-fractional-scale-v1` protocol against the nested backend's
 * single output (1280x800, SEVYN-1) and prints a verdict per case.
 *
 * Usage: fractional-scale-client <case>
 *
 *   advertise     bind the manager, map an xdg toplevel, get a
 *                 fractional-scale object for its surface: the
 *                 compositor sends preferred_scale 120 (scale 1.0).
 *   scale-1-5     set_scale(1.5) via wlr-output-management + apply:
 *                 succeeded, then preferred_scale 180, the
 *                 wl_output scale event is 2 (the ceiling), and the
 *                 xdg-output logical size is 853x533.
 *   scale-1-25    set_scale(1.25) + apply: succeeded, then
 *                 preferred_scale 150, wl_output scale 2, and the
 *                 xdg-output logical size is 1024x640.
 *   scale-back-1  set_scale(1.0) + apply: succeeded, then
 *                 preferred_scale 120, wl_output scale 1, and the
 *                 xdg-output logical size is 1280x800.
 *   second-surface set_scale(1.5) + apply, then map a second
 *                 toplevel and get a fractional-scale object for
 *                 it: the new object gets preferred_scale 180 at
 *                 once (the compositor resolves a fresh surface's
 *                 output, it does not wait for a scale change).
 *
 * The cases run in order against one compositor instance (see
 * fractional-scale-check.sh), so later cases build on the state
 * earlier ones applied: after scale-1-5 the scale is 1.5, after
 * scale-1-25 it is 1.25, after scale-back-1 it is 1.0 again.
 *
 * Exit 0 when the case passes, 1 otherwise. Every case prints
 * "FRACTIONAL-SCALE <case> PASS" or
 * "FRACTIONAL-SCALE <case> FAIL: <detail>".
 */

#define _GNU_SOURCE
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "fractional-scale-v1-client-protocol.h"
#include "wlr-output-management-unstable-v1-client-protocol.h"
#include "xdg-output-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_output *g_output = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct zxdg_output_manager_v1 *g_xdg_output_manager = NULL;
static struct zwlr_output_manager_v1 *g_om_manager = NULL;
static struct wp_fractional_scale_manager_v1 *g_fs_manager = NULL;

/* --- wl_output state ----------------------------------------------------- */
static int32_t g_wl_mode_w = 0, g_wl_mode_h = 0;
static int32_t g_wl_scale = 0;
static char g_wl_name[64] = "";

/* --- xdg-output state ---------------------------------------------------- */
static int32_t g_logical_w = 0, g_logical_h = 0;

/* --- fractional-scale state (first surface) ------------------------------ */
static int32_t g_preferred_scale = -1;

/* --- fractional-scale state (second surface, second-surface case) -------- */
static int32_t g_preferred_scale_2 = -1;

/* --- output-management state --------------------------------------------- */
static struct zwlr_output_head_v1 *g_head = NULL;
static uint32_t g_serial = 0;
static bool g_succeeded = false;
static bool g_failed = false;
static bool g_cancelled = false;

static void verdict_pass(void) {
    printf("FRACTIONAL-SCALE %s PASS\n", g_case);
    fflush(stdout);
}

static void verdict_fail(const char *detail) {
    printf("FRACTIONAL-SCALE %s FAIL: %s\n", g_case, detail);
    fflush(stdout);
}

/* --- dispatch helpers ---------------------------------------------------- */
/* Dispatch until `*flag` is true or the timeout (seconds) elapses.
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

static int wait_preferred(int32_t scale, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_preferred_scale == scale) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return g_preferred_scale == scale ? 0 : -1;
}

static int wait_preferred_2(int32_t scale, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_preferred_scale_2 == scale) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return g_preferred_scale_2 == scale ? 0 : -1;
}

static int wait_wl_scale(int32_t scale, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_wl_scale == scale) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return g_wl_scale == scale ? 0 : -1;
}

static int wait_logical_size(int32_t w, int32_t h, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_logical_w == w && g_logical_h == h) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (g_logical_w == w && g_logical_h == h) ? 0 : -1;
}

/* --- wl_output ----------------------------------------------------------- */
static void output_geometry(void *data, struct wl_output *output, int32_t x, int32_t y,
                            int32_t physical_width, int32_t physical_height,
                            int32_t subpixel, const char *make, const char *model,
                            int32_t transform) {
    (void)data; (void)output; (void)x; (void)y; (void)physical_width; (void)physical_height;
    (void)subpixel; (void)make; (void)model; (void)transform;
}

static void output_mode(void *data, struct wl_output *output, uint32_t flags, int32_t width,
                        int32_t height, int32_t refresh) {
    (void)data; (void)output; (void)flags; (void)refresh;
    g_wl_mode_w = width;
    g_wl_mode_h = height;
}

static void output_done(void *data, struct wl_output *output) {
    (void)data; (void)output;
}

static void output_scale(void *data, struct wl_output *output, int32_t factor) {
    (void)data; (void)output;
    g_wl_scale = factor;
}

static void output_name(void *data, struct wl_output *output, const char *name) {
    (void)data; (void)output;
    snprintf(g_wl_name, sizeof(g_wl_name), "%s", name);
}

static void output_description(void *data, struct wl_output *output, const char *description) {
    (void)data; (void)output; (void)description;
}

static const struct wl_output_listener g_output_listener = {
    .geometry = output_geometry,
    .mode = output_mode,
    .done = output_done,
    .scale = output_scale,
    .name = output_name,
    .description = output_description,
};

/* --- xdg-output ---------------------------------------------------------- */
static void xdg_output_logical_position(void *data, struct zxdg_output_v1 *xdg_output,
                                        int32_t x, int32_t y) {
    (void)data; (void)xdg_output; (void)x; (void)y;
}

static void xdg_output_logical_size(void *data, struct zxdg_output_v1 *xdg_output,
                                    int32_t width, int32_t height) {
    (void)data; (void)xdg_output;
    g_logical_w = width;
    g_logical_h = height;
}

static void xdg_output_done(void *data, struct zxdg_output_v1 *xdg_output) {
    (void)data; (void)xdg_output;
}

static void xdg_output_name(void *data, struct zxdg_output_v1 *xdg_output, const char *name) {
    (void)data; (void)xdg_output; (void)name;
}

static void xdg_output_description(void *data, struct zxdg_output_v1 *xdg_output,
                                   const char *description) {
    (void)data; (void)xdg_output; (void)description;
}

static const struct zxdg_output_v1_listener g_xdg_output_listener = {
    .logical_position = xdg_output_logical_position,
    .logical_size = xdg_output_logical_size,
    .done = xdg_output_done,
    .name = xdg_output_name,
    .description = xdg_output_description,
};

/* --- fractional scale ---------------------------------------------------- */
static void fs_preferred_scale(void *data, struct wp_fractional_scale_v1 *fs, uint32_t scale) {
    int32_t *slot = data;
    *slot = (int32_t)scale;
    (void)fs;
}

static const struct wp_fractional_scale_v1_listener g_fs_listener = {
    .preferred_scale = fs_preferred_scale,
};

/* --- xdg toplevel -------------------------------------------------------- */
static bool g_configured = false;

static void xdg_toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                                   int32_t width, int32_t height,
                                   struct wl_array *states) {
    (void)data; (void)toplevel; (void)width; (void)height; (void)states;
    g_configured = true;
}

static void xdg_toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data; (void)toplevel;
}

static void xdg_toplevel_configure_bounds(void *data, struct xdg_toplevel *toplevel,
                                          int32_t width, int32_t height) {
    (void)data; (void)toplevel; (void)width; (void)height;
}

static void xdg_toplevel_wm_capabilities(void *data, struct xdg_toplevel *toplevel,
                                         struct wl_array *capabilities) {
    (void)data; (void)toplevel; (void)capabilities;
}

static const struct xdg_toplevel_listener g_toplevel_listener = {
    .configure = xdg_toplevel_configure,
    .close = xdg_toplevel_close,
    .configure_bounds = xdg_toplevel_configure_bounds,
    .wm_capabilities = xdg_toplevel_wm_capabilities,
};

static void xdg_surface_configure(void *data, struct xdg_surface *surface, uint32_t serial) {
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

/* --- output management (head + configuration) ---------------------------- */
static void om_head_name(void *data, struct zwlr_output_head_v1 *head, const char *name) {
    (void)data; (void)head; (void)name;
}

static void om_head_description(void *data, struct zwlr_output_head_v1 *head,
                                const char *description) {
    (void)data; (void)head; (void)description;
}

static void om_head_physical_size(void *data, struct zwlr_output_head_v1 *head,
                                  int32_t width, int32_t height) {
    (void)data; (void)head; (void)width; (void)height;
}

static void om_head_mode(void *data, struct zwlr_output_head_v1 *head,
                         struct zwlr_output_mode_v1 *mode) {
    (void)data; (void)head; (void)mode;
}

static void om_head_enabled(void *data, struct zwlr_output_head_v1 *head, int32_t enabled) {
    (void)data; (void)head; (void)enabled;
}

static void om_head_current_mode(void *data, struct zwlr_output_head_v1 *head,
                                 struct zwlr_output_mode_v1 *mode) {
    (void)data; (void)head; (void)mode;
}

static void om_head_position(void *data, struct zwlr_output_head_v1 *head,
                             int32_t x, int32_t y) {
    (void)data; (void)head; (void)x; (void)y;
}

static void om_head_transform(void *data, struct zwlr_output_head_v1 *head, int32_t transform) {
    (void)data; (void)head; (void)transform;
}

static void om_head_scale(void *data, struct zwlr_output_head_v1 *head, wl_fixed_t scale) {
    (void)data; (void)head; (void)scale;
}

static void om_head_finished(void *data, struct zwlr_output_head_v1 *head) {
    (void)data; (void)head;
}

static void om_head_make(void *data, struct zwlr_output_head_v1 *head, const char *make) {
    (void)data; (void)head; (void)make;
}

static void om_head_model(void *data, struct zwlr_output_head_v1 *head, const char *model) {
    (void)data; (void)head; (void)model;
}

static void om_head_serial_number(void *data, struct zwlr_output_head_v1 *head,
                                  const char *serial_number) {
    (void)data; (void)head; (void)serial_number;
}

static void om_head_adaptive_sync(void *data, struct zwlr_output_head_v1 *head,
                                  uint32_t state) {
    (void)data; (void)head; (void)state;
}

static const struct zwlr_output_head_v1_listener g_om_head_listener = {
    .name = om_head_name,
    .description = om_head_description,
    .physical_size = om_head_physical_size,
    .mode = om_head_mode,
    .enabled = om_head_enabled,
    .current_mode = om_head_current_mode,
    .position = om_head_position,
    .transform = om_head_transform,
    .scale = om_head_scale,
    .finished = om_head_finished,
    .make = om_head_make,
    .model = om_head_model,
    .serial_number = om_head_serial_number,
    .adaptive_sync = om_head_adaptive_sync,
};

static void om_manager_head(void *data, struct zwlr_output_manager_v1 *manager,
                            struct zwlr_output_head_v1 *head) {
    (void)data; (void)manager;
    g_head = head;
    zwlr_output_head_v1_add_listener(head, &g_om_head_listener, NULL);
}

static void om_manager_done(void *data, struct zwlr_output_manager_v1 *manager,
                            uint32_t serial) {
    (void)data; (void)manager;
    g_serial = serial;
}

static void om_manager_finished(void *data, struct zwlr_output_manager_v1 *manager) {
    (void)data; (void)manager;
}

static const struct zwlr_output_manager_v1_listener g_om_manager_listener = {
    .head = om_manager_head,
    .done = om_manager_done,
    .finished = om_manager_finished,
};

static void om_config_succeeded(void *data, struct zwlr_output_configuration_v1 *config) {
    (void)data; (void)config;
    g_succeeded = true;
}

static void om_config_failed(void *data, struct zwlr_output_configuration_v1 *config) {
    (void)data; (void)config;
    g_failed = true;
}

static void om_config_cancelled(void *data, struct zwlr_output_configuration_v1 *config) {
    (void)data; (void)config;
    g_cancelled = true;
}

static const struct zwlr_output_configuration_v1_listener g_om_config_listener = {
    .succeeded = om_config_succeeded,
    .failed = om_config_failed,
    .cancelled = om_config_cancelled,
};

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, wl_output_interface.name) == 0) {
        g_output = wl_registry_bind(registry, name, &wl_output_interface, 4);
        wl_output_add_listener(g_output, &g_output_listener, NULL);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 6);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, zxdg_output_manager_v1_interface.name) == 0) {
        g_xdg_output_manager =
            wl_registry_bind(registry, name, &zxdg_output_manager_v1_interface, 3);
    } else if (strcmp(interface, zwlr_output_manager_v1_interface.name) == 0) {
        g_om_manager = wl_registry_bind(registry, name, &zwlr_output_manager_v1_interface, 4);
        zwlr_output_manager_v1_add_listener(g_om_manager, &g_om_manager_listener, NULL);
    } else if (strcmp(interface, wp_fractional_scale_manager_v1_interface.name) == 0) {
        g_fs_manager =
            wl_registry_bind(registry, name, &wp_fractional_scale_manager_v1_interface, 1);
    }
    (void)version;
}

static void registry_global_remove(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data; (void)registry; (void)name;
}

static const struct wl_registry_listener g_registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

/* --- a mapped toplevel --------------------------------------------------- */
/* Create an xdg toplevel with a small shm buffer (so the window is a
 * real mapped window with content) and a fractional-scale object for
 * its surface. `slot` receives the preferred_scale events for this
 * surface. Returns 0 on setup, -1 on failure. */
struct test_window {
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wp_fractional_scale_v1 *fs;
    int32_t *slot;
};

static int create_window(int32_t *slot, struct test_window *win) {
    win->slot = slot;
    win->surface = wl_compositor_create_surface(g_compositor);
    if (!win->surface) {
        return -1;
    }
    win->fs = wp_fractional_scale_manager_v1_get_fractional_scale(g_fs_manager, win->surface);
    if (!win->fs) {
        return -1;
    }
    wp_fractional_scale_v1_add_listener(win->fs, &g_fs_listener, slot);

    /* A small shm buffer so the window has content. */
    int width = 200, height = 150;
    int stride = width * 4;
    int size = stride * height;
    char template[] = "/tmp/fractional-scale-shm-XXXXXX";
    int fd = mkstemp(template);
    if (fd < 0) {
        return -1;
    }
    unlink(template);
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return -1;
    }
    void *pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) {
        close(fd);
        return -1;
    }
    memset(pixels, 0x40, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer =
        wl_shm_pool_create_buffer(pool, 0, width, height, stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);

    win->xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, win->surface);
    xdg_surface_add_listener(win->xdg_surface, &g_xdg_surface_listener, NULL);
    win->toplevel = xdg_surface_get_toplevel(win->xdg_surface);
    xdg_toplevel_add_listener(win->toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_title(win->toplevel, "fractional-scale-test");
    xdg_toplevel_set_app_id(win->toplevel, "fractional-scale-test");
    wl_surface_attach(win->surface, buffer, 0, 0);
    wl_surface_commit(win->surface);
    return 0;
}

/* --- output-management scale apply --------------------------------------- */
/* Apply a fractional scale to the head via wlr-output-management.
 * Returns 0 when the configuration succeeded, -1 otherwise. */
static int apply_scale(double scale) {
    if (!g_head) {
        return -1;
    }
    g_succeeded = false;
    g_failed = false;
    g_cancelled = false;
    struct zwlr_output_configuration_v1 *config =
        zwlr_output_manager_v1_create_configuration(g_om_manager, g_serial);
    if (!config) {
        return -1;
    }
    zwlr_output_configuration_v1_add_listener(config, &g_om_config_listener, NULL);
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    if (!head_config) {
        return -1;
    }
    /* set_scale takes a wl_fixed_t, not a double: a bare 1.5 would
     * truncate to the integer 1 (fixed 1/256), and the compositor
     * would apply a 1/256 scale and report preferred_scale 0. */
    zwlr_output_configuration_head_v1_set_scale(head_config, wl_fixed_from_double(scale));
    zwlr_output_configuration_v1_apply(config);
    if (wait_flag(&g_succeeded, 30) != 0) {
        return -1;
    }
    return 0;
}

/* --- cases --------------------------------------------------------------- */
static int case_advertise(void) {
    struct test_window win;
    if (create_window(&g_preferred_scale, &win) != 0) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_preferred(120, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail), "preferred_scale is %d, expected 120",
                 g_preferred_scale);
        verdict_fail(detail);
        return 1;
    }
    if (g_wl_scale != 1) {
        char detail[128];
        snprintf(detail, sizeof(detail), "wl_output scale is %d, expected 1", g_wl_scale);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_scale(double scale, int32_t preferred, int32_t wl_scale, int32_t logical_w,
                      int32_t logical_h) {
    struct test_window win;
    if (create_window(&g_preferred_scale, &win) != 0) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (apply_scale(scale) != 0) {
        verdict_fail("output-management apply did not succeed");
        return 1;
    }
    if (wait_preferred(preferred, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail), "preferred_scale is %d, expected %d",
                 g_preferred_scale, preferred);
        verdict_fail(detail);
        return 1;
    }
    if (wait_wl_scale(wl_scale, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail), "wl_output scale is %d, expected %d", g_wl_scale,
                 wl_scale);
        verdict_fail(detail);
        return 1;
    }
    if (wait_logical_size(logical_w, logical_h, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail), "xdg-output logical size is %dx%d, expected %dx%d",
                 g_logical_w, g_logical_h, logical_w, logical_h);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_second_surface(void) {
    if (apply_scale(1.5) != 0) {
        verdict_fail("output-management apply did not succeed");
        return 1;
    }
    if (wait_wl_scale(2, 30) != 0) {
        verdict_fail("wl_output scale never became 2 after the 1.5 apply");
        return 1;
    }
    struct test_window first;
    if (create_window(&g_preferred_scale, &first) != 0) {
        verdict_fail("could not create the first test window");
        return 1;
    }
    if (wait_preferred(180, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail),
                 "first surface preferred_scale is %d, expected 180", g_preferred_scale);
        verdict_fail(detail);
        return 1;
    }
    struct test_window second;
    if (create_window(&g_preferred_scale_2, &second) != 0) {
        verdict_fail("could not create the second test window");
        return 1;
    }
    if (wait_preferred_2(180, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail),
                 "second surface preferred_scale is %d, expected 180", g_preferred_scale_2);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: fractional-scale-client <case>\n");
        return 1;
    }
    g_case = argv[1];

    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "FRACTIONAL-SCALE %s FAIL: cannot connect to the display\n", g_case);
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    if (wl_display_roundtrip(g_display) < 0) {
        fprintf(stderr, "FRACTIONAL-SCALE %s FAIL: registry roundtrip failed\n", g_case);
        return 1;
    }
    if (!g_compositor || !g_shm || !g_output || !g_wm_base || !g_xdg_output_manager ||
        !g_om_manager || !g_fs_manager) {
        verdict_fail("a required global is missing (compositor/shm/output/xdg/xdg-output/"
                     "output-manager/fractional-scale)");
        return 1;
    }
    /* The xdg-output object for the compositor's output. */
    struct zxdg_output_v1 *xdg_output =
        zxdg_output_manager_v1_get_xdg_output(g_xdg_output_manager, g_output);
    zxdg_output_v1_add_listener(xdg_output, &g_xdg_output_listener, NULL);
    if (wl_display_roundtrip(g_display) < 0) {
        verdict_fail("second roundtrip failed");
        return 1;
    }
    if (!g_head) {
        verdict_fail("the output manager advertised no head");
        return 1;
    }

    if (strcmp(g_case, "advertise") == 0) {
        return case_advertise();
    }
    if (strcmp(g_case, "scale-1-5") == 0) {
        return case_scale(1.5, 180, 2, 853, 533);
    }
    if (strcmp(g_case, "scale-1-25") == 0) {
        return case_scale(1.25, 150, 2, 1024, 640);
    }
    if (strcmp(g_case, "scale-back-1") == 0) {
        return case_scale(1.0, 120, 1, 1280, 800);
    }
    if (strcmp(g_case, "second-surface") == 0) {
        return case_second_surface();
    }
    fprintf(stderr, "unknown case: %s\n", g_case);
    return 1;
}
