/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * pointer-constraints-client.c — the pointer-constraints (C4) test
 * client.
 *
 * A Wayland client that exercises the compositor's
 * `zwp-pointer-constraints-v1` (locked + confined pointer),
 * `zwp-relative-pointer-v1` (relative motion), and
 * `zwp-keyboard-shortcuts-inhibit-v1` (keyboard grabs) against the
 * nested backend's single output (1280x800, SEVYN-1) and prints a
 * verdict per case.
 *
 * Usage: pointer-constraints-client <case>
 *
 *   advertise          bind the three managers, map an xdg toplevel:
 *                      the globals are advertised and the window
 *                      configures.
 *   lock               map a toplevel, lock the pointer (persistent,
 *                      hint 320,240), move the pointer 700,400: the
 *                      client gets the `locked` event, relative
 *                      deltas totalling (700,400), and NO absolute
 *                      motion while locked. Escape destroys the lock:
 *                      the compositor warps the pointer to the hint
 *                      (the script asserts the "POINTER UNLOCK warp
 *                      x=321 y=281" marker), and the next small move
 *                      reports a relative delta of (10,0) — proving
 *                      the warp, since without it the delta would be
 *                      (131,81) from the pre-lock position.
 *   relative           map a toplevel, bind a relative pointer (no
 *                      lock), move 300,100: relative deltas totalling
 *                      (300,100) arrive alongside the absolute motion
 *                      at (499,259) surface-local.
 *   confine            map a toplevel, confine to the surface-local
 *                      region (100,100,200,100), move far outside it:
 *                      the pointer clamps to the region's corner
 *                      (300,200) surface-local, every motion after
 *                      the confine stays inside the region, and the
 *                      relative deltas still report the full
 *                      attempted (800,500) movement.
 *   inhibit            map two toplevels (A first, B second — B is on
 *                      top), focus A, inhibit its shortcuts: the
 *                      inhibitor reports `active`. Focus B: the
 *                      inhibitor reports `inactive`.
 *   already-constrained map a toplevel, lock it, then lock it again
 *                      on the same surface + pointer: the compositor
 *                      posts the AlreadyConstrained protocol error
 *                      and disconnects the client — the client treats
 *                      that disconnect as the expected outcome.
 *
 * The interactive cases (lock, relative, confine, inhibit,
 * already-constrained) are driven by the check script, which moves
 * the pointer with xdotool while the client runs: the client prints
 * a stage marker (READY, LOCKED, MOVED, RELATIVE-READY, CONFINED,
 * ACTIVE) when it is waiting for the next pointer move, and the
 * script polls the client log for it before moving. The client
 * never moves the pointer itself.
 *
 * Geometry the cases rely on (the nested backend, one 1280x800
 * output, first window's client at (1,41), later windows cascading
 * by 48 — see SCOPE.md C4 and the design notes in
 * pointer_constraints.rs): the test window is 640x480, so
 * compositor (200,200) is surface-local (199,159); the lock hint
 * (320,240) is global (321,281); the confine region (100,100,
 * 200,100) is global (101,141)-(301,241); window B's client is at
 * (49,89) and A's frame ends at x=642, so compositor (25,200) is
 * inside A only and (670,300) is inside B but right of A's frame
 * (the A-click raises A above B, so a point inside both windows
 * would hit A again). The script converts compositor points to X
 * points (Weston's title bar shifts Y by +30 — see
 * pointer-constraints-check.sh; the shift varies between runs,
 * so the client asserts move landings relative to its enter
 * position, never as absolute coordinates).
 *
 * Exit 0 when the case passes, 1 otherwise. Every case prints
 * "POINTER-CONSTRAINTS <case> PASS" or
 * "POINTER-CONSTRAINTS <case> FAIL: <detail>".
 */

#define _GNU_SOURCE
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "keyboard-shortcuts-inhibit-unstable-v1-client-protocol.h"
#include "pointer-constraints-unstable-v1-client-protocol.h"
#include "relative-pointer-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct wl_keyboard *g_keyboard = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct zwp_pointer_constraints_v1 *g_constraints = NULL;
static struct zwp_relative_pointer_manager_v1 *g_relative_manager = NULL;
static struct zwp_keyboard_shortcuts_inhibit_manager_v1 *g_inhibit_manager = NULL;

/* --- a mapped toplevel --------------------------------------------------- */
#define MAX_WINDOWS 2
struct test_window {
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    bool configured;
    bool pointer_entered;
    /* Surface-local position of the pointer enter: the script's
     * moves land at compositor points, and the nested window's
     * position inside Weston (the title-bar Y offset) varies
     * between runs, so a case asserts a move's landing relative
     * to this enter position, never as an absolute coordinate. */
    double enter_sx, enter_sy;
    double last_sx, last_sy;
    int motion_count;
};
static struct test_window g_windows[MAX_WINDOWS];
static int g_window_count = 0;

/* --- pointer state ------------------------------------------------------- */
static struct wl_surface *g_pointer_surface = NULL;
static bool g_escape_pressed = false;
static bool g_button_pressed = false;

/* --- relative pointer state (cumulative, from the object's creation) ----- */
static double g_rel_dx = 0, g_rel_dy = 0;
static int g_rel_count = 0;

/* --- constraint state ---------------------------------------------------- */
static bool g_locked = false;
static bool g_confined = false;
static bool g_confine_violation = false;
static bool g_inhibitor_active = false;
static bool g_inhibitor_inactive = false;

/* --- keyboard focus ------------------------------------------------------ */
static struct wl_surface *g_keyboard_surface = NULL;

static void verdict_pass(void) {
    printf("POINTER-CONSTRAINTS %s PASS\n", g_case);
    fflush(stdout);
}

static void verdict_fail(const char *detail) {
    printf("POINTER-CONSTRAINTS %s FAIL: %s\n", g_case, detail);
    fflush(stdout);
}

/* Print a stage marker for the driving script (flushed at once). */
static void stage(const char *name) {
    printf("%s\n", name);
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

/* Dispatch until the accumulated relative deltas are within `tol` of
 * (`dx`, `dy`), or the timeout elapses. The totals only grow while
 * the script moves the pointer, so this is the client's way of
 * waiting for a move it cannot see. */
static int wait_rel_total(double dx, double dy, double tol, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (fabs(g_rel_dx - dx) <= tol && fabs(g_rel_dy - dy) <= tol) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (fabs(g_rel_dx - dx) <= tol && fabs(g_rel_dy - dy) <= tol) ? 0 : -1;
}

/* Dispatch until the keyboard focus is `surface`, or the timeout. */
static int wait_keyboard_focus(struct wl_surface *surface, int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (g_keyboard_surface == surface) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return g_keyboard_surface == surface ? 0 : -1;
}

/* Dispatch until the last absolute motion on `win` is within `tol`
 * of (`sx`, `sy`) surface-local, or the timeout. */
static int wait_motion_at(struct test_window *win, double sx, double sy, double tol,
                          int timeout_s) {
    for (int i = 0; i < timeout_s * 10; i++) {
        if (fabs(win->last_sx - sx) <= tol && fabs(win->last_sy - sy) <= tol) {
            return 0;
        }
        if (wl_display_dispatch(g_display) < 0) {
            return -2;
        }
    }
    return (fabs(win->last_sx - sx) <= tol && fabs(win->last_sy - sy) <= tol) ? 0 : -1;
}

static struct test_window *window_for_surface(struct wl_surface *surface) {
    for (int i = 0; i < g_window_count; i++) {
        if (g_windows[i].surface == surface) {
            return &g_windows[i];
        }
    }
    return NULL;
}

/* --- wl_pointer ---------------------------------------------------------- */
static void pointer_enter(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t sx, wl_fixed_t sy) {
    (void)data; (void)pointer; (void)serial;
    g_pointer_surface = surface;
    struct test_window *win = window_for_surface(surface);
    if (win) {
        win->pointer_entered = true;
        win->enter_sx = wl_fixed_to_double(sx);
        win->enter_sy = wl_fixed_to_double(sy);
        win->last_sx = win->enter_sx;
        win->last_sy = win->enter_sy;
    }
}

static void pointer_leave(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface) {
    (void)data; (void)pointer; (void)serial;
    if (g_pointer_surface == surface) {
        g_pointer_surface = NULL;
    }
}

static void pointer_motion(void *data, struct wl_pointer *pointer, uint32_t time,
                           wl_fixed_t sx, wl_fixed_t sy) {
    (void)data; (void)pointer; (void)time;
    struct test_window *win = window_for_surface(g_pointer_surface);
    if (!win) {
        return;
    }
    win->last_sx = wl_fixed_to_double(sx);
    win->last_sy = wl_fixed_to_double(sy);
    win->motion_count++;
    /* While confined, every motion must stay inside the region
     * (100,100)-(300,200) surface-local; a motion outside it is a
     * compositor bug, recorded here and asserted by the case. */
    if (g_confined && (win->last_sx < 99 || win->last_sx > 301 || win->last_sy < 99 ||
                       win->last_sy > 201)) {
        g_confine_violation = true;
    }
}

static void pointer_button(void *data, struct wl_pointer *pointer, uint32_t serial,
                           uint32_t time, uint32_t button, uint32_t state) {
    (void)data; (void)pointer; (void)serial; (void)time; (void)button;
    if (state == 1) {
        g_button_pressed = true;
    }
}

static void pointer_axis(void *data, struct wl_pointer *pointer, uint32_t time,
                         uint32_t axis, wl_fixed_t value) {
    (void)data; (void)pointer; (void)time; (void)axis; (void)value;
}

static void pointer_frame(void *data, struct wl_pointer *pointer) {
    (void)data; (void)pointer;
}

static void pointer_axis_source(void *data, struct wl_pointer *pointer, uint32_t axis_source) {
    (void)data; (void)pointer; (void)axis_source;
}

static void pointer_axis_stop(void *data, struct wl_pointer *pointer, uint32_t time,
                              uint32_t axis) {
    (void)data; (void)pointer; (void)time; (void)axis;
}

static void pointer_axis_discrete(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t discrete) {
    (void)data; (void)pointer; (void)axis; (void)discrete;
}

static void pointer_axis_value120(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t value120) {
    (void)data; (void)pointer; (void)axis; (void)value120;
}

static void pointer_axis_relative_direction(void *data, struct wl_pointer *pointer,
                                            uint32_t axis, uint32_t direction) {
    (void)data; (void)pointer; (void)axis; (void)direction;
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

/* --- wl_keyboard --------------------------------------------------------- */
static void keyboard_keymap(void *data, struct wl_keyboard *keyboard, uint32_t format,
                            int32_t fd, uint32_t size) {
    (void)data; (void)keyboard; (void)format; (void)fd; (void)size;
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data; (void)keyboard; (void)serial; (void)keys;
    g_keyboard_surface = surface;
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data; (void)keyboard; (void)serial;
    if (g_keyboard_surface == surface) {
        g_keyboard_surface = NULL;
    }
}

static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)data; (void)keyboard; (void)serial; (void)time;
    /* evdev KEY_ESC is 1; state 1 is pressed. */
    if (key == 1 && state == 1) {
        g_escape_pressed = true;
    }
}

static void keyboard_modifiers(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                               uint32_t mods_depressed, uint32_t mods_latched,
                               uint32_t mods_locked, uint32_t group) {
    (void)data; (void)keyboard; (void)serial; (void)mods_depressed; (void)mods_latched;
    (void)mods_locked; (void)group;
}

static void keyboard_repeat_info(void *data, struct wl_keyboard *keyboard, int32_t rate,
                                 int32_t delay) {
    (void)data; (void)keyboard; (void)rate; (void)delay;
}

static const struct wl_keyboard_listener g_keyboard_listener = {
    .keymap = keyboard_keymap,
    .enter = keyboard_enter,
    .leave = keyboard_leave,
    .key = keyboard_key,
    .modifiers = keyboard_modifiers,
    .repeat_info = keyboard_repeat_info,
};

/* --- wl_seat ------------------------------------------------------------- */
static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t capabilities) {
    (void)data; (void)seat;
    if ((capabilities & WL_SEAT_CAPABILITY_POINTER) && !g_pointer) {
        g_pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(g_pointer, &g_pointer_listener, NULL);
    }
    if ((capabilities & WL_SEAT_CAPABILITY_KEYBOARD) && !g_keyboard) {
        g_keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(g_keyboard, &g_keyboard_listener, NULL);
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data; (void)seat; (void)name;
}

static const struct wl_seat_listener g_seat_listener = {
    .capabilities = seat_capabilities,
    .name = seat_name,
};

/* --- relative pointer ---------------------------------------------------- */
static void relative_motion(void *data, struct zwp_relative_pointer_v1 *relative_pointer,
                            uint32_t utime_hi, uint32_t utime_lo, wl_fixed_t dx,
                            wl_fixed_t dy, wl_fixed_t dx_unaccel, wl_fixed_t dy_unaccel) {
    (void)data; (void)relative_pointer; (void)utime_hi; (void)utime_lo;
    (void)dx_unaccel; (void)dy_unaccel;
    g_rel_dx += wl_fixed_to_double(dx);
    g_rel_dy += wl_fixed_to_double(dy);
    g_rel_count++;
}

static const struct zwp_relative_pointer_v1_listener g_relative_listener = {
    .relative_motion = relative_motion,
};

/* --- locked / confined pointer ------------------------------------------- */
static void locked_pointer_locked(void *data, struct zwp_locked_pointer_v1 *locked_pointer) {
    (void)data; (void)locked_pointer;
    g_locked = true;
}

static void locked_pointer_unlocked(void *data, struct zwp_locked_pointer_v1 *locked_pointer) {
    (void)data; (void)locked_pointer;
    /* Destroying the object does not send this (Smithay removes the
     * constraint silently); the case does not wait for it. */
    g_locked = false;
}

static const struct zwp_locked_pointer_v1_listener g_locked_listener = {
    .locked = locked_pointer_locked,
    .unlocked = locked_pointer_unlocked,
};

static void confined_pointer_confined(void *data,
                                      struct zwp_confined_pointer_v1 *confined_pointer) {
    (void)data; (void)confined_pointer;
    g_confined = true;
}

static void confined_pointer_unconfined(void *data,
                                        struct zwp_confined_pointer_v1 *confined_pointer) {
    (void)data; (void)confined_pointer;
    g_confined = false;
}

static const struct zwp_confined_pointer_v1_listener g_confined_listener = {
    .confined = confined_pointer_confined,
    .unconfined = confined_pointer_unconfined,
};

/* --- keyboard shortcuts inhibitor ---------------------------------------- */
static void inhibitor_active(void *data,
                             struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor) {
    (void)data; (void)inhibitor;
    g_inhibitor_active = true;
}

static void inhibitor_inactive(void *data,
                               struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor) {
    (void)data; (void)inhibitor;
    g_inhibitor_inactive = true;
}

static const struct zwp_keyboard_shortcuts_inhibitor_v1_listener g_inhibitor_listener = {
    .active = inhibitor_active,
    .inactive = inhibitor_inactive,
};

/* --- xdg toplevel -------------------------------------------------------- */
static void xdg_toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                                   int32_t width, int32_t height,
                                   struct wl_array *states) {
    (void)toplevel; (void)width; (void)height; (void)states;
    struct test_window *win = data;
    win->configured = true;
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

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface, 7);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 6);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, zwp_pointer_constraints_v1_interface.name) == 0) {
        g_constraints =
            wl_registry_bind(registry, name, &zwp_pointer_constraints_v1_interface, 1);
    } else if (strcmp(interface, zwp_relative_pointer_manager_v1_interface.name) == 0) {
        g_relative_manager = wl_registry_bind(
            registry, name, &zwp_relative_pointer_manager_v1_interface, 1);
    } else if (strcmp(interface, zwp_keyboard_shortcuts_inhibit_manager_v1_interface.name) ==
               0) {
        g_inhibit_manager = wl_registry_bind(
            registry, name, &zwp_keyboard_shortcuts_inhibit_manager_v1_interface, 1);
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
/* Create an xdg toplevel with a 640x480 shm buffer. Returns the
 * window slot, or NULL on failure. */
static struct test_window *create_window(void) {
    if (g_window_count >= MAX_WINDOWS) {
        return NULL;
    }
    struct test_window *win = &g_windows[g_window_count++];
    memset(win, 0, sizeof(*win));
    win->surface = wl_compositor_create_surface(g_compositor);
    if (!win->surface) {
        return NULL;
    }

    int width = 640, height = 480;
    int stride = width * 4;
    int size = stride * height;
    char template[] = "/tmp/pointer-constraints-shm-XXXXXX";
    int fd = mkstemp(template);
    if (fd < 0) {
        return NULL;
    }
    unlink(template);
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return NULL;
    }
    void *pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) {
        close(fd);
        return NULL;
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
    xdg_toplevel_add_listener(win->toplevel, &g_toplevel_listener, win);
    xdg_toplevel_set_title(win->toplevel, "pointer-constraints-test");
    xdg_toplevel_set_app_id(win->toplevel, "pointer-constraints-test");
    wl_surface_attach(win->surface, buffer, 0, 0);
    wl_surface_commit(win->surface);
    return win;
}

/* --- cases --------------------------------------------------------------- */
static int case_advertise(void) {
    struct test_window *win = create_window();
    if (!win) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_flag(&win->configured, 30) != 0) {
        verdict_fail("toplevel never configured");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_lock(void) {
    struct test_window *win = create_window();
    if (!win) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_flag(&win->configured, 30) != 0) {
        verdict_fail("toplevel never configured");
        return 1;
    }
    /* The script moves the pointer onto the surface and clicks.
     * The click is waited for (not just keyboard focus — a new
     * toplevel takes keyboard focus on map, so that would return
     * before the script has clicked): the lock must come after
     * the click, the way a game clicks and then locks, so no
     * button press lands while the pointer is already locked. */
    stage("READY");
    if (wait_flag(&win->pointer_entered, 30) != 0) {
        verdict_fail("pointer never entered the surface");
        return 1;
    }
    if (wait_flag(&g_button_pressed, 30) != 0) {
        verdict_fail("no button press arrived on the surface");
        return 1;
    }
    if (wait_keyboard_focus(win->surface, 30) != 0) {
        verdict_fail("surface never took keyboard focus");
        return 1;
    }
    struct zwp_relative_pointer_v1 *relative =
        zwp_relative_pointer_manager_v1_get_relative_pointer(g_relative_manager, g_pointer);
    zwp_relative_pointer_v1_add_listener(relative, &g_relative_listener, NULL);
    struct zwp_locked_pointer_v1 *locked = zwp_pointer_constraints_v1_lock_pointer(
        g_constraints, win->surface, g_pointer, NULL,
        ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT);
    zwp_locked_pointer_v1_add_listener(locked, &g_locked_listener, NULL);
    /* The hint is surface-local (320,240) — global (321,281) for
     * the first window's client at (1,41). It is pending until the
     * next commit, so commit here. */
    zwp_locked_pointer_v1_set_cursor_position_hint(
        locked, wl_fixed_from_int(320), wl_fixed_from_int(240));
    wl_surface_commit(win->surface);
    if (wait_flag(&g_locked, 30) != 0) {
        verdict_fail("locked event never arrived");
        return 1;
    }
    int motion_at_lock = win->motion_count;
    double rel_dx_at_lock = g_rel_dx, rel_dy_at_lock = g_rel_dy;
    stage("LOCKED");
    /* The script moves the pointer (200,200) -> (900,600): the
     * relative total must reach (700,400), and no absolute motion
     * may arrive while locked. */
    if (wait_rel_total(rel_dx_at_lock + 700, rel_dy_at_lock + 400, 2, 30) != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "relative total is (%.1f,%.1f), expected (%.1f,%.1f)", g_rel_dx, g_rel_dy,
                 rel_dx_at_lock + 700, rel_dy_at_lock + 400);
        verdict_fail(detail);
        return 1;
    }
    if (win->motion_count != motion_at_lock) {
        char detail[128];
        snprintf(detail, sizeof(detail), "%d absolute motion events arrived while locked",
                 win->motion_count - motion_at_lock);
        verdict_fail(detail);
        return 1;
    }
    stage("MOVED");
    /* The script sends Escape: destroy the lock. No `unlocked`
     * event is sent on destroy (Smithay removes the constraint
     * silently) — the unlock is observed through the warp: the
     * script waits for the compositor's "POINTER UNLOCK warp"
     * marker, then moves the pointer a little, and the relative
     * delta of that move must be (10,0) from the warped position
     * (321,281), not (131,81) from the pre-lock (200,200). */
    if (wait_flag(&g_escape_pressed, 30) != 0) {
        verdict_fail("Escape never arrived");
        return 1;
    }
    zwp_locked_pointer_v1_destroy(locked);
    wl_display_flush(g_display);
    if (wait_rel_total(rel_dx_at_lock + 710, rel_dy_at_lock + 400, 2, 30) != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "relative total after unlock is (%.1f,%.1f), expected (%.1f,%.1f) — "
                 "the unlock warp did not happen",
                 g_rel_dx, g_rel_dy, rel_dx_at_lock + 710, rel_dy_at_lock + 400);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_relative(void) {
    struct test_window *win = create_window();
    if (!win) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_flag(&win->configured, 30) != 0) {
        verdict_fail("toplevel never configured");
        return 1;
    }
    stage("READY");
    if (wait_flag(&win->pointer_entered, 30) != 0) {
        verdict_fail("pointer never entered the surface");
        return 1;
    }
    struct zwp_relative_pointer_v1 *relative =
        zwp_relative_pointer_manager_v1_get_relative_pointer(g_relative_manager, g_pointer);
    zwp_relative_pointer_v1_add_listener(relative, &g_relative_listener, NULL);
    double rel_dx_at_start = g_rel_dx, rel_dy_at_start = g_rel_dy;
    stage("RELATIVE-READY");
    /* The script moves the pointer (200,200) -> (500,300). */
    if (wait_rel_total(rel_dx_at_start + 300, rel_dy_at_start + 100, 2, 30) != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "relative total is (%.1f,%.1f), expected (%.1f,%.1f)", g_rel_dx, g_rel_dy,
                 rel_dx_at_start + 300, rel_dy_at_start + 100);
        verdict_fail(detail);
        return 1;
    }
    /* The script moves the pointer (200,200) -> (500,300): the
     * landing is asserted relative to the enter position (the
     * nested window's Y offset inside Weston varies between runs,
     * so the absolute landing does too — the delta is what is
     * exact). */
    if (wait_motion_at(win, win->enter_sx + 300, win->enter_sy + 100, 2, 30) != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "last absolute motion is (%.1f,%.1f), expected enter + (300,100) = "
                 "(%.1f,%.1f)",
                 win->last_sx, win->last_sy, win->enter_sx + 300, win->enter_sy + 100);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_confine(void) {
    struct test_window *win = create_window();
    if (!win) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_flag(&win->configured, 30) != 0) {
        verdict_fail("toplevel never configured");
        return 1;
    }
    stage("READY");
    if (wait_flag(&win->pointer_entered, 30) != 0) {
        verdict_fail("pointer never entered the surface");
        return 1;
    }
    if (wait_keyboard_focus(win->surface, 30) != 0) {
        verdict_fail("surface never took keyboard focus");
        return 1;
    }
    struct zwp_relative_pointer_v1 *relative =
        zwp_relative_pointer_manager_v1_get_relative_pointer(g_relative_manager, g_pointer);
    zwp_relative_pointer_v1_add_listener(relative, &g_relative_listener, NULL);
    /* The region is surface-local (100,100,200,100) — global
     * (101,141)-(301,241) for the first window's client at (1,41).
     * The initial region is current at creation (Smithay stores it
     * as both current and pending), so no commit is needed for it. */
    struct wl_region *region = wl_compositor_create_region(g_compositor);
    wl_region_add(region, 100, 100, 200, 100);
    struct zwp_confined_pointer_v1 *confined = zwp_pointer_constraints_v1_confine_pointer(
        g_constraints, win->surface, g_pointer, region,
        ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT);
    zwp_confined_pointer_v1_add_listener(confined, &g_confined_listener, NULL);
    wl_surface_commit(win->surface);
    if (wait_flag(&g_confined, 30) != 0) {
        verdict_fail("confined event never arrived");
        return 1;
    }
    double rel_dx_at_confine = g_rel_dx, rel_dy_at_confine = g_rel_dy;
    stage("CONFINED");
    /* The script moves the pointer far outside the region, to
     * (1000,700): it must clamp to the region's corner (300,200)
     * surface-local, and the relative deltas must still report the
     * full attempted (800,500) movement. */
    if (wait_motion_at(win, 300, 200, 1, 30) != 0) {
        char detail[128];
        snprintf(detail, sizeof(detail),
                 "last absolute motion is (%.1f,%.1f), expected the region corner (300,200)",
                 win->last_sx, win->last_sy);
        verdict_fail(detail);
        return 1;
    }
    if (g_confine_violation) {
        verdict_fail("an absolute motion after the confine left the region");
        return 1;
    }
    if (wait_rel_total(rel_dx_at_confine + 800, rel_dy_at_confine + 500, 2, 30) != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "relative total is (%.1f,%.1f), expected (%.1f,%.1f) — the confined "
                 "pointer did not report the full attempted movement",
                 g_rel_dx, g_rel_dy, rel_dx_at_confine + 800, rel_dy_at_confine + 500);
        verdict_fail(detail);
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_inhibit(void) {
    struct test_window *win_a = create_window();
    if (!win_a) {
        verdict_fail("could not create window A");
        return 1;
    }
    if (wait_flag(&win_a->configured, 30) != 0) {
        verdict_fail("window A never configured");
        return 1;
    }
    struct test_window *win_b = create_window();
    if (!win_b) {
        verdict_fail("could not create window B");
        return 1;
    }
    if (wait_flag(&win_b->configured, 30) != 0) {
        verdict_fail("window B never configured");
        return 1;
    }
    /* The script clicks A (compositor (25,200) is inside A only —
     * B's frame starts at x=48, so x=25 is left of it; the earlier
     * (200,60) landed on B's title bar, which spans y 48..88). */
    stage("READY");
    if (wait_keyboard_focus(win_a->surface, 30) != 0) {
        verdict_fail("window A never took keyboard focus");
        return 1;
    }
    struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor =
        zwp_keyboard_shortcuts_inhibit_manager_v1_inhibit_shortcuts(g_inhibit_manager,
                                                                     win_a->surface, g_seat);
    zwp_keyboard_shortcuts_inhibitor_v1_add_listener(inhibitor, &g_inhibitor_listener, NULL);
    if (wait_flag(&g_inhibitor_active, 30) != 0) {
        verdict_fail("inhibitor never reported active");
        return 1;
    }
    stage("ACTIVE");
    /* The script clicks B (compositor (670,300) — inside B's client
     * but right of A's frame, which ends at x=642: the A-click raised
     * A above B, so a point inside both windows would hit A again). */
    if (wait_keyboard_focus(win_b->surface, 30) != 0) {
        verdict_fail("window B never took keyboard focus");
        return 1;
    }
    if (wait_flag(&g_inhibitor_inactive, 30) != 0) {
        verdict_fail("inhibitor never reported inactive after focus moved to B");
        return 1;
    }
    verdict_pass();
    return 0;
}

static int case_already_constrained(void) {
    struct test_window *win = create_window();
    if (!win) {
        verdict_fail("could not create the test window");
        return 1;
    }
    if (wait_flag(&win->configured, 30) != 0) {
        verdict_fail("toplevel never configured");
        return 1;
    }
    stage("READY");
    if (wait_flag(&win->pointer_entered, 30) != 0) {
        verdict_fail("pointer never entered the surface");
        return 1;
    }
    struct zwp_locked_pointer_v1 *first = zwp_pointer_constraints_v1_lock_pointer(
        g_constraints, win->surface, g_pointer, NULL,
        ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT);
    zwp_locked_pointer_v1_add_listener(first, &g_locked_listener, NULL);
    wl_surface_commit(win->surface);
    if (wait_flag(&g_locked, 30) != 0) {
        verdict_fail("first lock never reported locked");
        return 1;
    }
    /* A second lock on the same surface + pointer is a protocol
     * error (AlreadyConstrained): the compositor disconnects the
     * client, and that disconnect is the expected outcome. */
    zwp_pointer_constraints_v1_lock_pointer(g_constraints, win->surface, g_pointer, NULL,
                                            ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT);
    wl_display_flush(g_display);
    for (int i = 0; i < 10 * 10; i++) {
        if (wl_display_dispatch(g_display) < 0) {
            if (wl_display_get_error(g_display) != 0) {
                verdict_pass();
                return 0;
            }
            verdict_fail("disconnected without a protocol error");
            return 1;
        }
    }
    verdict_fail("second lock did not produce a protocol error");
    return 1;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: pointer-constraints-client <case>\n");
        return 1;
    }
    g_case = argv[1];

    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "POINTER-CONSTRAINTS %s FAIL: cannot connect to the display\n", g_case);
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    if (wl_display_roundtrip(g_display) < 0) {
        fprintf(stderr, "POINTER-CONSTRAINTS %s FAIL: registry roundtrip failed\n", g_case);
        return 1;
    }
    if (!g_compositor || !g_shm || !g_seat || !g_wm_base || !g_constraints ||
        !g_relative_manager || !g_inhibit_manager) {
        verdict_fail("a required global is missing (compositor/shm/seat/xdg/"
                     "pointer-constraints/relative-pointer/keyboard-shortcuts-inhibit)");
        return 1;
    }
    if (wl_display_roundtrip(g_display) < 0) {
        verdict_fail("second roundtrip failed");
        return 1;
    }
    if (!g_pointer || !g_keyboard) {
        verdict_fail("the seat has no pointer and keyboard");
        return 1;
    }

    if (strcmp(g_case, "advertise") == 0) {
        return case_advertise();
    }
    if (strcmp(g_case, "lock") == 0) {
        return case_lock();
    }
    if (strcmp(g_case, "relative") == 0) {
        return case_relative();
    }
    if (strcmp(g_case, "confine") == 0) {
        return case_confine();
    }
    if (strcmp(g_case, "inhibit") == 0) {
        return case_inhibit();
    }
    if (strcmp(g_case, "already-constrained") == 0) {
        return case_already_constrained();
    }
    fprintf(stderr, "unknown case: %s\n", g_case);
    return 1;
}
