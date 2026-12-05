/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * output-management-client.c — the output-management (C2) test client.
 *
 * A Wayland client that exercises the compositor's
 * `wlr-output-management` protocol (version 4) against the nested
 * backend's single output (1280x800, SEVYN-1) and prints a verdict
 * per case.
 *
 * Usage: output-management-client <case>
 *
 *   advertise     bind the manager: exactly one head (SEVYN-1),
 *                 enabled, one mode 1280x800@60000 (preferred),
 *                 current_mode set, scale 1.0, transform normal,
 *                 position (0,0).
 *   scale-apply   set_scale(2.0) + apply: succeeded, then a new
 *                 done advertises scale 2.0 (and the wl_output
 *                 scale event is 2).
 *   transform-apply set_transform(90) + apply: succeeded, then a
 *                 new done advertises transform 90 (and the
 *                 wl_output transform event is 90).
 *   custom-mode   set_custom_mode(640, 400, 0) + apply: succeeded,
 *                 then a new done advertises current_mode 640x400
 *                 (and the wl_output mode event is 640x400).
 *   test-only     set_scale(1.0) + test: succeeded, and the head
 *                 scale stays 2.0 (the test changed nothing).
 *   stale-serial  create_configuration with serial 0 + apply: the
 *                 configuration is cancelled.
 *   bad-scale     set_scale(0) + apply: the compositor raises the
 *                 InvalidScale protocol error (the client is
 *                 disconnected).
 *   omitted-head  apply with no head configured: the compositor
 *                 raises the UnconfiguredHead protocol error (the
 *                 client is disconnected).
 *
 * The cases run in order against one compositor instance (see
 * output-management-check.sh), so later cases build on the state
 * earlier ones applied: after scale-apply the scale is 2.0, after
 * transform-apply the transform is 90, after custom-mode the mode
 * is 640x400.
 *
 * Exit 0 when the case passes, 1 otherwise. Every case prints
 * "OUTPUT-MANAGEMENT <case> PASS" or
 * "OUTPUT-MANAGEMENT <case> FAIL: <detail>".
 */

#define _GNU_SOURCE
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>

#include "wlr-output-management-unstable-v1-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_output *g_output = NULL;
static struct zwlr_output_manager_v1 *g_manager = NULL;

/* --- wl_output state (the compositor's own output object) ------------- */
static int32_t g_wl_mode_w = 0, g_wl_mode_h = 0, g_wl_mode_refresh = 0;
static int32_t g_wl_scale = 0;
static int32_t g_wl_transform = 0;
static char g_wl_name[64] = "";

/* --- output-management state ------------------------------------------- */
#define MAX_MODES 16
struct om_mode {
    struct zwlr_output_mode_v1 *obj;
    int32_t w, h, refresh;
    bool preferred;
    bool finished;
};
static struct zwlr_output_head_v1 *g_head = NULL;
static char g_head_name[64] = "";
static int g_head_count = 0;
static bool g_head_enabled = false;
static struct om_mode g_modes[MAX_MODES];
static int g_mode_count = 0;
static struct zwlr_output_mode_v1 *g_current_mode = NULL;
static int32_t g_pos_x = 0, g_pos_y = 0;
static int32_t g_transform = 0;
static double g_scale = 0.0;
static uint32_t g_serial = 0;
static int g_done_count = 0;

/* --- configuration outcome flags --------------------------------------- */
static bool g_succeeded = false;
static bool g_failed = false;
static bool g_cancelled = false;

static void verdict_pass(void) {
    printf("OUTPUT-MANAGEMENT %s PASS\n", g_case);
    fflush(stdout);
}

static void verdict_fail(const char *detail) {
    printf("OUTPUT-MANAGEMENT %s FAIL: %s\n", g_case, detail);
    fflush(stdout);
}

/* --- dispatch helpers ---------------------------------------------------- */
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

/* Wait for a done whose serial is newer than `serial`. */
static int wait_new_done(uint32_t serial, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_done_count > 0 && g_serial != serial) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (g_done_count > 0 && g_serial != serial) ? 0 : -1;
}

/* Wait for the wl_output state to reach the expected values. The
 * compositor broadcasts the new head state (done) before the
 * backend loop applies the runtime to the wl output, so the
 * wl_output events lag the done — waiting on the done alone is
 * too early. */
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

static int wait_wl_transform(int32_t transform, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_wl_transform == transform) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return g_wl_transform == transform ? 0 : -1;
}

static int wait_wl_mode(int32_t w, int32_t h, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_wl_mode_w == w && g_wl_mode_h == h) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (g_wl_mode_w == w && g_wl_mode_h == h) ? 0 : -1;
}

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    (void)version;
    if (strcmp(interface, wl_output_interface.name) == 0) {
        /* Version 4: Smithay sends the wl_output name event only
         * for version >= 4 on bind. */
        g_output = wl_registry_bind(registry, name, &wl_output_interface, 4);
    } else if (strcmp(interface, zwlr_output_manager_v1_interface.name) == 0) {
        g_manager = wl_registry_bind(
            registry, name, &zwlr_output_manager_v1_interface, 4);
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
    /* The wl_output transform arrives in the geometry event —
     * there is no separate transform event. */
    g_wl_transform = transform;
}

static void output_mode(void *data, struct wl_output *output, uint32_t flags, int32_t width,
                        int32_t height, int32_t refresh) {
    (void)data;
    (void)output;
    (void)flags;
    g_wl_mode_w = width;
    g_wl_mode_h = height;
    g_wl_mode_refresh = refresh;
}

static void output_done(void *data, struct wl_output *output) {
    (void)data;
    (void)output;
}

static void output_scale(void *data, struct wl_output *output, int32_t factor) {
    (void)data;
    (void)output;
    g_wl_scale = factor;
}

static void output_name(void *data, struct wl_output *output, const char *name) {
    (void)data;
    (void)output;
    snprintf(g_wl_name, sizeof(g_wl_name), "%s", name);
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

/* --- output mode --------------------------------------------------------- */
static void om_mode_size(void *data, struct zwlr_output_mode_v1 *mode, int32_t width,
                         int32_t height) {
    struct om_mode *m = data;
    (void)mode;
    m->w = width;
    m->h = height;
}

static void om_mode_refresh(void *data, struct zwlr_output_mode_v1 *mode, int32_t refresh) {
    struct om_mode *m = data;
    (void)mode;
    m->refresh = refresh;
}

static void om_mode_preferred(void *data, struct zwlr_output_mode_v1 *mode) {
    struct om_mode *m = data;
    (void)mode;
    m->preferred = true;
}

static void om_mode_finished(void *data, struct zwlr_output_mode_v1 *mode) {
    struct om_mode *m = data;
    (void)mode;
    m->finished = true;
}

static const struct zwlr_output_mode_v1_listener om_mode_listener = {
    .size = om_mode_size,
    .refresh = om_mode_refresh,
    .preferred = om_mode_preferred,
    .finished = om_mode_finished,
};

/* --- output head --------------------------------------------------------- */
static void om_head_name(void *data, struct zwlr_output_head_v1 *head, const char *name) {
    (void)data;
    (void)head;
    snprintf(g_head_name, sizeof(g_head_name), "%s", name);
}

static void om_head_description(void *data, struct zwlr_output_head_v1 *head,
                                const char *description) {
    (void)data;
    (void)head;
    (void)description;
}

static void om_head_physical_size(void *data, struct zwlr_output_head_v1 *head, int32_t width,
                                  int32_t height) {
    (void)data;
    (void)head;
    (void)width;
    (void)height;
}

static void om_head_mode(void *data, struct zwlr_output_head_v1 *head,
                         struct zwlr_output_mode_v1 *mode) {
    (void)data;
    (void)head;
    if (g_mode_count >= MAX_MODES) {
        return;
    }
    struct om_mode *m = &g_modes[g_mode_count++];
    memset(m, 0, sizeof(*m));
    m->obj = mode;
    zwlr_output_mode_v1_add_listener(mode, &om_mode_listener, m);
}

static void om_head_enabled(void *data, struct zwlr_output_head_v1 *head, int32_t enabled) {
    (void)data;
    (void)head;
    g_head_enabled = enabled != 0;
}

static void om_head_current_mode(void *data, struct zwlr_output_head_v1 *head,
                                 struct zwlr_output_mode_v1 *mode) {
    (void)data;
    (void)head;
    g_current_mode = mode;
}

static void om_head_position(void *data, struct zwlr_output_head_v1 *head, int32_t x, int32_t y) {
    (void)data;
    (void)head;
    g_pos_x = x;
    g_pos_y = y;
}

static void om_head_transform(void *data, struct zwlr_output_head_v1 *head, int32_t transform) {
    (void)data;
    (void)head;
    g_transform = transform;
}

static void om_head_scale(void *data, struct zwlr_output_head_v1 *head, wl_fixed_t scale) {
    (void)data;
    (void)head;
    g_scale = wl_fixed_to_double(scale);
}

static void om_head_finished(void *data, struct zwlr_output_head_v1 *head) {
    (void)data;
    (void)head;
}

static void om_head_make(void *data, struct zwlr_output_head_v1 *head, const char *make) {
    (void)data;
    (void)head;
    (void)make;
}

static void om_head_model(void *data, struct zwlr_output_head_v1 *head, const char *model) {
    (void)data;
    (void)head;
    (void)model;
}

static void om_head_serial_number(void *data, struct zwlr_output_head_v1 *head,
                                  const char *serial_number) {
    (void)data;
    (void)head;
    (void)serial_number;
}

static void om_head_adaptive_sync(void *data, struct zwlr_output_head_v1 *head, uint32_t state) {
    (void)data;
    (void)head;
    (void)state;
}

static const struct zwlr_output_head_v1_listener om_head_listener = {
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

/* --- output manager ------------------------------------------------------ */
static void om_manager_head(void *data, struct zwlr_output_manager_v1 *manager,
                            struct zwlr_output_head_v1 *head) {
    (void)data;
    (void)manager;
    g_head = head;
    g_head_count++;
    zwlr_output_head_v1_add_listener(head, &om_head_listener, NULL);
}

static void om_manager_done(void *data, struct zwlr_output_manager_v1 *manager,
                            uint32_t serial) {
    (void)data;
    (void)manager;
    g_serial = serial;
    g_done_count++;
}

static void om_manager_finished(void *data, struct zwlr_output_manager_v1 *manager) {
    (void)data;
    (void)manager;
}

static const struct zwlr_output_manager_v1_listener om_manager_listener = {
    .head = om_manager_head,
    .done = om_manager_done,
    .finished = om_manager_finished,
};

/* --- configuration ------------------------------------------------------- */
static void om_config_succeeded(void *data,
                                struct zwlr_output_configuration_v1 *configuration) {
    (void)data;
    (void)configuration;
    g_succeeded = true;
}

static void om_config_failed(void *data, struct zwlr_output_configuration_v1 *configuration) {
    (void)data;
    (void)configuration;
    g_failed = true;
}

static void om_config_cancelled(void *data, struct zwlr_output_configuration_v1 *configuration) {
    (void)data;
    (void)configuration;
    g_cancelled = true;
}

static const struct zwlr_output_configuration_v1_listener om_config_listener = {
    .succeeded = om_config_succeeded,
    .failed = om_config_failed,
    .cancelled = om_config_cancelled,
};

/* --- helpers ------------------------------------------------------------- */
static struct om_mode *find_mode(struct zwlr_output_mode_v1 *obj) {
    for (int i = 0; i < g_mode_count; i++) {
        if (g_modes[i].obj == obj) {
            return &g_modes[i];
        }
    }
    return NULL;
}

/* Make a configuration for the head with the current serial. */
static struct zwlr_output_configuration_v1 *new_config(void) {
    struct zwlr_output_configuration_v1 *config =
        zwlr_output_manager_v1_create_configuration(g_manager, g_serial);
    zwlr_output_configuration_v1_add_listener(config, &om_config_listener, NULL);
    return config;
}

/* Wait for the configuration outcome (succeeded/failed/cancelled). */
static int wait_config_outcome(int timeout_s) {
    int rc = wait_either(&g_succeeded, &g_failed, timeout_s);
    if (rc != 0) {
        rc = wait_flag(&g_cancelled, 1);
    }
    return rc;
}

/* --- cases ----------------------------------------------------------------- */
static int case_advertise(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    if (g_head_count != 1) {
        verdict_fail("expected exactly one head");
        return 1;
    }
    if (strcmp(g_head_name, "SEVYN-1") != 0) {
        verdict_fail("head name is not SEVYN-1");
        return 1;
    }
    if (!g_head_enabled) {
        verdict_fail("head is not enabled");
        return 1;
    }
    if (g_mode_count != 1) {
        verdict_fail("expected exactly one mode");
        return 1;
    }
    struct om_mode *m = &g_modes[0];
    if (m->w != 1280 || m->h != 800) {
        verdict_fail("mode size is not 1280x800");
        return 1;
    }
    if (m->refresh != 60000) {
        verdict_fail("mode refresh is not 60000 mHz");
        return 1;
    }
    if (!m->preferred) {
        verdict_fail("mode is not preferred");
        return 1;
    }
    if (g_current_mode != m->obj) {
        verdict_fail("current_mode is not the advertised mode");
        return 1;
    }
    if (g_scale != 1.0) {
        verdict_fail("head scale is not 1.0");
        return 1;
    }
    if (g_transform != 0) {
        verdict_fail("head transform is not normal");
        return 1;
    }
    if (g_pos_x != 0 || g_pos_y != 0) {
        verdict_fail("head position is not (0,0)");
        return 1;
    }
    if (strcmp(g_wl_name, "SEVYN-1") != 0) {
        verdict_fail("wl_output name is not SEVYN-1");
        return 1;
    }
    if (g_wl_mode_w != 1280 || g_wl_mode_h != 800) {
        verdict_fail("wl_output mode is not 1280x800");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_scale_apply(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    uint32_t serial = g_serial;
    struct zwlr_output_configuration_v1 *config = new_config();
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    zwlr_output_configuration_head_v1_set_scale(head_config, wl_fixed_from_double(2.0));
    zwlr_output_configuration_v1_apply(config);
    if (wait_config_outcome(10) != 0 || !g_succeeded) {
        verdict_fail(g_failed ? "scale apply failed" : "no outcome for the scale apply");
        return 1;
    }
    if (wait_new_done(serial, 10) != 0) {
        verdict_fail("no new done after the scale apply");
        return 1;
    }
    if (g_scale != 2.0) {
        verdict_fail("head scale is not 2.0 after the apply");
        return 1;
    }
    if (wait_wl_scale(2, 10) != 0) {
        verdict_fail("wl_output scale is not 2 after the apply");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_transform_apply(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    uint32_t serial = g_serial;
    struct zwlr_output_configuration_v1 *config = new_config();
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    zwlr_output_configuration_head_v1_set_transform(
        head_config, WL_OUTPUT_TRANSFORM_90);
    zwlr_output_configuration_v1_apply(config);
    if (wait_config_outcome(10) != 0 || !g_succeeded) {
        verdict_fail(g_failed ? "transform apply failed" : "no outcome for the transform apply");
        return 1;
    }
    if (wait_new_done(serial, 10) != 0) {
        verdict_fail("no new done after the transform apply");
        return 1;
    }
    if (g_transform != WL_OUTPUT_TRANSFORM_90) {
        verdict_fail("head transform is not 90 after the apply");
        return 1;
    }
    if (wait_wl_transform(WL_OUTPUT_TRANSFORM_90, 10) != 0) {
        verdict_fail("wl_output transform is not 90 after the apply");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_custom_mode(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    uint32_t serial = g_serial;
    struct zwlr_output_configuration_v1 *config = new_config();
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    zwlr_output_configuration_head_v1_set_custom_mode(head_config, 640, 400, 0);
    zwlr_output_configuration_v1_apply(config);
    if (wait_config_outcome(10) != 0 || !g_succeeded) {
        verdict_fail(g_failed ? "custom mode apply failed" : "no outcome for the custom mode apply");
        return 1;
    }
    if (wait_new_done(serial, 10) != 0) {
        verdict_fail("no new done after the custom mode apply");
        return 1;
    }
    struct om_mode *current = find_mode(g_current_mode);
    if (!current || current->w != 640 || current->h != 400) {
        verdict_fail("current_mode is not 640x400 after the apply");
        return 1;
    }
    if (wait_wl_mode(640, 400, 10) != 0) {
        verdict_fail("wl_output mode is not 640x400 after the apply");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_test_only(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    /* The scale is 2.0 from scale-apply; a test for 1.0 must
     * succeed without changing it. */
    if (g_scale != 2.0) {
        verdict_fail("precondition: head scale is not 2.0 before the test");
        return 1;
    }
    struct zwlr_output_configuration_v1 *config = new_config();
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    zwlr_output_configuration_head_v1_set_scale(head_config, wl_fixed_from_double(1.0));
    zwlr_output_configuration_v1_test(config);
    if (wait_config_outcome(10) != 0 || !g_succeeded) {
        verdict_fail(g_failed ? "test failed" : "no outcome for the test");
        return 1;
    }
    /* A roundtrip: no new done (a test broadcasts nothing) and the
     * scale is still 2.0. */
    wl_display_roundtrip(g_display);
    if (g_scale != 2.0) {
        verdict_fail("test changed the head scale");
        return 1;
    }
    if (g_wl_scale != 2) {
        verdict_fail("test changed the wl_output scale");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_stale_serial(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    struct zwlr_output_configuration_v1 *config =
        zwlr_output_manager_v1_create_configuration(g_manager, 0);
    zwlr_output_configuration_v1_add_listener(config, &om_config_listener, NULL);
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    zwlr_output_configuration_head_v1_set_scale(head_config, wl_fixed_from_double(1.0));
    zwlr_output_configuration_v1_apply(config);
    if (wait_flag(&g_cancelled, 10) != 0) {
        verdict_fail(g_succeeded ? "stale serial apply succeeded"
                                 : "no cancelled for the stale serial apply");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_bad_scale(void) {
    if (!g_manager || !g_head) {
        verdict_fail("output manager or head missing");
        return 1;
    }
    struct zwlr_output_configuration_v1 *config = new_config();
    struct zwlr_output_configuration_head_v1 *head_config =
        zwlr_output_configuration_v1_enable_head(config, g_head);
    /* A scale of 0 is not a valid integer scale: the compositor
     * must raise the InvalidScale protocol error, which
     * disconnects this client. */
    zwlr_output_configuration_head_v1_set_scale(head_config, wl_fixed_from_double(0.0));
    zwlr_output_configuration_v1_apply(config);
    for (int i = 0; i < 100; i++) {
        if (g_succeeded || g_failed || g_cancelled) {
            verdict_fail("bad scale got a configuration outcome instead of a protocol error");
            return 1;
        }
        if (wl_display_dispatch(g_display) < 0) {
            verdict_pass();
            return 0;
        }
    }
    verdict_fail("no protocol error for the bad scale");
    return 1;
}

static int case_omitted_head(void) {
    if (!g_manager) {
        verdict_fail("output manager missing");
        return 1;
    }
    struct zwlr_output_configuration_v1 *config = new_config();
    /* No head enabled or disabled: the compositor must raise the
     * UnconfiguredHead protocol error, which disconnects this
     * client. */
    zwlr_output_configuration_v1_apply(config);
    for (int i = 0; i < 100; i++) {
        if (g_succeeded || g_failed || g_cancelled) {
            verdict_fail("omitted head got a configuration outcome instead of a protocol error");
            return 1;
        }
        if (wl_display_dispatch(g_display) < 0) {
            verdict_pass();
            return 0;
        }
    }
    verdict_fail("no protocol error for the omitted head");
    return 1;
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s <case>\n", argv[0]);
        return 1;
    }
    g_case = argv[1];

    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "output-management-client: cannot connect to the display\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_output) {
        wl_output_add_listener(g_output, &output_listener, NULL);
    }
    if (g_manager) {
        zwlr_output_manager_v1_add_listener(g_manager, &om_manager_listener, NULL);
    }
    /* Two more roundtrips so the head, its modes, and the first done
     * all arrive. */
    wl_display_roundtrip(g_display);
    wl_display_roundtrip(g_display);
    if (!g_manager || !g_head || g_done_count == 0) {
        fprintf(stderr, "output-management-client: no output manager head\n");
        return 1;
    }
    if (g_mode_count == 0) {
        fprintf(stderr, "output-management-client: head has no modes\n");
        return 1;
    }

    int rc = 1;
    if (strcmp(g_case, "advertise") == 0) {
        rc = case_advertise();
    } else if (strcmp(g_case, "scale-apply") == 0) {
        rc = case_scale_apply();
    } else if (strcmp(g_case, "transform-apply") == 0) {
        rc = case_transform_apply();
    } else if (strcmp(g_case, "custom-mode") == 0) {
        rc = case_custom_mode();
    } else if (strcmp(g_case, "test-only") == 0) {
        rc = case_test_only();
    } else if (strcmp(g_case, "stale-serial") == 0) {
        rc = case_stale_serial();
    } else if (strcmp(g_case, "bad-scale") == 0) {
        rc = case_bad_scale();
    } else if (strcmp(g_case, "omitted-head") == 0) {
        rc = case_omitted_head();
    } else {
        fprintf(stderr, "output-management-client: unknown case %s\n", g_case);
        rc = 1;
    }
    wl_display_disconnect(g_display);
    return rc;
}
