/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * c18-client.c — the Phase C18 polish-gaps test client.
 *
 * A Wayland client that proves the C18 wiring with a real client
 * against the nested backend's single output (1280x800, SEVYN-1):
 *
 *   scroll-wheel  map a 400x300 toplevel, move the virtual pointer
 *                  onto it, inject a wheel axis event (value 10.0)
 *                  with a discrete step (120) + frame: the client
 *                  (seat bound at v9) must receive PTR AXIS
 *                  VALUE120 value120=120 and PTR AXIS SOURCE
 *                  source=1 (wheel). Prints
 *                  "C18 SCROLL WHEEL PASS" or FAIL and exits.
 *   scroll-finger  same, but a finger axis (value 5.0, no discrete)
 *                  followed by a zero-value axis event + an
 *                  explicit axis_stop: the client must receive
 *                  PTR AXIS STOP (the virtual-pointer path takes
 *                  the stop from the request; the zero-value
 *                  convention is the libinput backend's rule).
 *                  Prints "C18 SCROLL FINGER PASS" or FAIL and
 *                  exits.
 *   stay           map the toplevel and stay alive (the check's
 *                  idle / DPMS / damage cases drive it over the
 *                  bridge while this client holds a window open).
 *                  Prints "C18 READY" once mapped.
 *   wake           one-shot input: move the virtual pointer onto
 *                  the centre of the output (no surface needed —
 *                  the motion alone is activity) and exit 0.
 *                  Prints "C18 WAKE SENT".
 *   keymap         map the toplevel, click it (keyboard focus),
 *                  wait for the wl_keyboard keymap event, read the
 *                  keymap text and print "C18 KEYMAP
 *                  adiaeresis=yes/no": the `de` layout defines
 *                  adiaeresis (ä) and the default `us` layout does
 *                  not (the compositor names every keymap section
 *                  "(unnamed)", so the symbols line cannot name
 *                  the layout). The check runs this before and
 *                  after the xkb-layout op and compares the two.
 *                  Prints "C18 KEYMAP ..." and exits 0.
 *
 * Exit 0 when the case passes, 1 otherwise. The scroll cases print
 * their verdict; the stay case runs until killed.
 *
 * The client reads the output size from wl_output, so it does not
 * hard-code the output size — only its own window (400x300, centred
 * on the output) and the pointer target (the window centre).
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

#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static const char *g_case = NULL;
static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_output *g_output = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct zwlr_virtual_pointer_manager_v1 *g_vp_manager = NULL;

static struct wl_surface *g_surface = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct wl_keyboard *g_keyboard = NULL;

static int g_output_width = 0;
static int g_output_height = 0;
static bool g_output_done = false;
static bool g_configured = false;

/* --- outcome flags, set by the protocol listeners ----------------------- */
static bool g_got_discrete_120 = false;
static bool g_got_value120_120 = false;
static bool g_got_source_wheel = false;
static bool g_got_axis_stop = false;
static bool g_got_pointer_enter = false;
static bool g_got_keymap = false;

static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void verdict_pass(const char *what) {
    printf("C18 %s PASS\n", what);
    fflush(stdout);
}

static void verdict_fail(const char *what, const char *detail) {
    printf("C18 %s FAIL: %s\n", what, detail);
    fflush(stdout);
}

/* --- dispatch helper (see remote-client.c) ------------------------------ */
static int dispatch_wait(int wait_ms) {
    if (wl_display_dispatch_pending(g_display) < 0) {
        return -2;
    }
    while (wl_display_prepare_read(g_display) != 0) {
        if (wl_display_dispatch_pending(g_display) < 0) {
            return -2;
        }
    }
    while (wl_display_flush(g_display) == -1 && errno == EAGAIN) {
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
        wl_display_cancel_read(g_display);
        return 0;
    }
    if (wl_display_read_events(g_display) < 0) {
        return -2;
    }
    if (wl_display_dispatch_pending(g_display) < 0) {
        return -2;
    }
    return 0;
}

/* Wait up to timeout_s seconds for `cond` to become true. Returns 0 on
 * success, -1 on timeout, -2 on disconnect. */
static int pump_until(bool *cond, int timeout_s) {
    int64_t deadline = now_ms() + (int64_t)timeout_s * 1000;
    while (!*cond) {
        if (now_ms() >= deadline) {
            return -1;
        }
        int r = dispatch_wait(100);
        if (r == -2) {
            return -2;
        }
    }
    return 0;
}

static int pump(int timeout_s) {
    int64_t deadline = now_ms() + (int64_t)timeout_s * 1000;
    while (now_ms() < deadline) {
        int r = dispatch_wait(100);
        if (r == -2) {
            return -2;
        }
    }
    return 0;
}

/* --- wl_output ---------------------------------------------------------- */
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
    /* Take every mode event: the compositor does not flag the first
     * mode CURRENT on bind (see remote-client.c). */
    (void)flags;
    g_output_width = width;
    g_output_height = height;
    (void)refresh;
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

/* --- wl_pointer --------------------------------------------------------- */
static void pointer_enter(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t sx, wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    (void)sx;
    (void)sy;
    g_got_pointer_enter = true;
    printf("C18 PTR ENTER\n");
    fflush(stdout);
}

static void pointer_leave(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
}

static void pointer_motion(void *data, struct wl_pointer *pointer, uint32_t time, wl_fixed_t sx,
                           wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)sx;
    (void)sy;
}

static void pointer_button(void *data, struct wl_pointer *pointer, uint32_t serial, uint32_t time,
                           uint32_t button, uint32_t state) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)time;
    (void)button;
    (void)state;
}

static void pointer_axis(void *data, struct wl_pointer *pointer, uint32_t time, uint32_t axis,
                         wl_fixed_t value) {
    (void)data;
    (void)pointer;
    (void)time;
    printf("C18 PTR AXIS axis=%u value=%f\n", axis, wl_fixed_to_double(value));
    fflush(stdout);
}

static void pointer_frame(void *data, struct wl_pointer *pointer) {
    (void)data;
    (void)pointer;
}

static void pointer_axis_source(void *data, struct wl_pointer *pointer, uint32_t axis_source) {
    (void)data;
    (void)pointer;
    printf("C18 PTR AXIS SOURCE source=%u\n", axis_source);
    fflush(stdout);
    if (axis_source == WL_POINTER_AXIS_SOURCE_WHEEL) {
        g_got_source_wheel = true;
    }
}

static void pointer_axis_stop(void *data, struct wl_pointer *pointer, uint32_t time,
                              uint32_t axis) {
    (void)data;
    (void)pointer;
    (void)time;
    printf("C18 PTR AXIS STOP axis=%u\n", axis);
    fflush(stdout);
    g_got_axis_stop = true;
}

static void pointer_axis_discrete(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t discrete) {
    (void)data;
    (void)pointer;
    printf("C18 PTR AXIS DISCRETE axis=%u discrete=%d\n", axis, discrete);
    fflush(stdout);
    /* Pointers below v8 get the discrete step instead of value120
     * (Smithay accumulates v120 into detents: 120 -> 1). */
    if (axis == WL_POINTER_AXIS_VERTICAL_SCROLL && discrete != 0) {
        g_got_discrete_120 = true;
    }
}

static void pointer_axis_value120(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t value120) {
    (void)data;
    (void)pointer;
    printf("C18 PTR AXIS VALUE120 axis=%u value120=%d\n", axis, value120);
    fflush(stdout);
    if (axis == WL_POINTER_AXIS_VERTICAL_SCROLL && value120 == 120) {
        g_got_value120_120 = true;
    }
}

static void pointer_axis_relative_direction(void *data, struct wl_pointer *pointer, uint32_t axis,
                                            uint32_t direction) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)direction;
}

static const struct wl_pointer_listener pointer_listener = {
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

/* --- wl_keyboard -------------------------------------------------------- */
static void keyboard_keymap(void *data, struct wl_keyboard *keyboard, uint32_t format, int32_t fd,
                            uint32_t size) {
    (void)data;
    (void)keyboard;
    if (format != WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1) {
        close(fd);
        return;
    }
    char *map = malloc(size + 1);
    if (!map) {
        close(fd);
        return;
    }
    /* The keymap fd arrives with the offset at the end (the
     * compositor wrote the keymap into the memfd and sent it as-is):
     * seek to the start before reading, or the read returns 0. */
    if (lseek(fd, 0, SEEK_SET) < 0) {
        close(fd);
        free(map);
        return;
    }
    /* Read in a loop: a single read may return a prefix, and a
     * truncated keymap has no symbols line. */
    size_t got = 0;
    while (got < size) {
        ssize_t n = read(fd, map + got, size - got);
        if (n <= 0) {
            break;
        }
        got += (size_t)n;
    }
    close(fd);
    map[got] = '\0';
    /* Check the layout content BEFORE the symbols-line print below
     * truncates the buffer at the symbols header (adiaeresis is
     * defined after it, inside the symbols section). */
    bool has_adiaeresis = strstr(map, "adiaeresis") != NULL;
    /* The symbols line names the layout: xkb_symbols "pc+de+inet(evdev)". */
    char *symbols = strstr(map, "xkb_symbols");
    if (symbols) {
        char *eol = strchr(symbols, '\n');
        if (eol) {
            *eol = '\0';
        }
        printf("C18 KEYMAP %s\n", symbols);
    } else {
        printf("C18 KEYMAP (no symbols line)\n");
    }
    /* The compositor's keymap names every section "(unnamed)", so
     * the symbols line cannot name the layout. The layout shows in
     * the content instead: the `de` layout defines adiaeresis
     * (ä), which the default `us` layout does not. */
    printf("C18 KEYMAP adiaeresis=%s\n", has_adiaeresis ? "yes" : "no");
    fflush(stdout);
    free(map);
    g_got_keymap = true;
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    (void)keys;
    printf("C18 KEYBOARD ENTER\n");
    fflush(stdout);
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
}

static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial, uint32_t time,
                         uint32_t key, uint32_t state) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)time;
    (void)key;
    (void)state;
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

static const struct wl_keyboard_listener keyboard_listener = {
    .keymap = keyboard_keymap,
    .enter = keyboard_enter,
    .leave = keyboard_leave,
    .key = keyboard_key,
    .modifiers = keyboard_modifiers,
    .repeat_info = keyboard_repeat_info,
};

/* --- wl_seat ------------------------------------------------------------ */
static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t caps) {
    (void)data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !g_pointer) {
        g_pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(g_pointer, &pointer_listener, NULL);
    }
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !g_keyboard) {
        g_keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(g_keyboard, &keyboard_listener, NULL);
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

/* --- registry ----------------------------------------------------------- */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 1);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        /* Bind the seat at the highest version the client library
         * knows (9): the pointer version follows the seat version,
         * and the compositor only sends axis_source (>= 5),
         * axis_value120 (>= 8) and axis_relative_direction (>= 9)
         * to pointers at those versions. Binding at 1 (as the
         * remote client does) yields a v1 pointer that receives
         * only the plain axis value — no source, no v120, no stop.
         * The compositor advertises seat v9. */
        uint32_t seat_version = version < 9 ? version : 9;
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface, seat_version);
        wl_seat_add_listener(g_seat, &seat_listener, NULL);
    } else if (strcmp(interface, wl_output_interface.name) == 0) {
        /* Version 2: the compositor sends wl_output.done only at
         * version >= 2 (Smithay output/handlers.rs). */
        g_output = wl_registry_bind(registry, name, &wl_output_interface, 2);
        wl_output_add_listener(g_output, &output_listener, NULL);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
    } else if (strcmp(interface, zwlr_virtual_pointer_manager_v1_interface.name) == 0) {
        g_vp_manager = wl_registry_bind(registry, name, &zwlr_virtual_pointer_manager_v1_interface,
                                        version < 2 ? version : 2);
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

/* --- xdg_surface / toplevel ---------------------------------------------- */
static void xdg_surface_configure(void *data, struct xdg_surface *xdg_surface, uint32_t serial) {
    (void)data;
    xdg_surface_ack_configure(xdg_surface, serial);
    g_configured = true;
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void xdg_toplevel_configure(void *data, struct xdg_toplevel *toplevel, int32_t width,
                                   int32_t height, struct wl_array *states) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
    (void)states;
}

static void xdg_toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
}

static const struct xdg_toplevel_listener xdg_toplevel_listener = {
    .configure = xdg_toplevel_configure,
    .close = xdg_toplevel_close,
};

/* --- window -------------------------------------------------------------- */
#define WIN_W 400
#define WIN_H 300

static int create_shm_buffer(void) {
    int size = WIN_W * WIN_H * 4;
    char path[] = "/tmp/sevyn-c18-shm-XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0) {
        return -1;
    }
    unlink(path);
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int map_window(void) {
    g_surface = wl_compositor_create_surface(g_compositor);
    if (!g_surface) {
        return -1;
    }
    struct xdg_surface *xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    struct xdg_toplevel *toplevel = xdg_surface_get_toplevel(xdg_surface);
    xdg_surface_add_listener(xdg_surface, &xdg_surface_listener, NULL);
    xdg_toplevel_add_listener(toplevel, &xdg_toplevel_listener, NULL);
    xdg_toplevel_set_title(toplevel, "c18");
    int fd = create_shm_buffer();
    if (fd < 0) {
        return -1;
    }
    void *pixels = mmap(NULL, WIN_W * WIN_H * 4, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) {
        close(fd);
        return -1;
    }
    /* Solid dark grey, so the window is visible in the scene. */
    uint32_t *px = pixels;
    for (int i = 0; i < WIN_W * WIN_H; i++) {
        px[i] = 0xFF303030;
    }
    munmap(pixels, WIN_W * WIN_H * 4);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, WIN_W * WIN_H * 4);
    struct wl_buffer *buffer =
        wl_shm_pool_create_buffer(pool, 0, WIN_W, WIN_H, WIN_W * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_surface_attach(g_surface, buffer, 0, 0);
    wl_surface_commit(g_surface);
    wl_display_flush(g_display);
    if (pump_until(&g_configured, 10) != 0) {
        return -1;
    }
    printf("C18 READY\n");
    fflush(stdout);
    return 0;
}

/* --- virtual pointer ------------------------------------------------------ */
#define ABS_EXTENT 10000

static struct zwlr_virtual_pointer_v1 *make_pointer(void) {
    if (!g_vp_manager || !g_seat) {
        return NULL;
    }
    return zwlr_virtual_pointer_manager_v1_create_virtual_pointer(g_vp_manager, g_seat);
}

static void move_to_output_centre(struct zwlr_virtual_pointer_v1 *pointer) {
    zwlr_virtual_pointer_v1_motion_absolute(pointer, (uint32_t)now_ms(),
                                            (uint32_t)(g_output_width / 2 * ABS_EXTENT /
                                                       g_output_width),
                                            (uint32_t)(g_output_height / 2 * ABS_EXTENT /
                                                       g_output_height),
                                            ABS_EXTENT, ABS_EXTENT);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
}

/* Wait up to timeout_ms for the pointer to enter this client's
 * window. Returns 0 when it entered, -1 on timeout, -2 on
 * disconnect. */
static int wait_for_enter_ms(int timeout_ms) {
    int64_t deadline = now_ms() + timeout_ms;
    while (!g_got_pointer_enter) {
        if (now_ms() >= deadline) {
            return -1;
        }
        int r = dispatch_wait(10);
        if (r == -2) {
            return -2;
        }
    }
    return 0;
}

/* Move the pointer onto this client's window. The compositor
 * cascades new windows (the first at (1,41)), so the client cannot
 * assume its window is centred: sweep a grid over the output until
 * the pointer enters this client's window. The window is 400x300,
 * so a 100 px grid always lands inside it. */
static int find_window(struct zwlr_virtual_pointer_v1 *pointer) {
    for (int y = 50; y < g_output_height; y += 100) {
        for (int x = 50; x < g_output_width; x += 100) {
            zwlr_virtual_pointer_v1_motion_absolute(pointer, (uint32_t)now_ms(),
                                                    (uint32_t)(x * ABS_EXTENT / g_output_width),
                                                    (uint32_t)(y * ABS_EXTENT / g_output_height),
                                                    ABS_EXTENT, ABS_EXTENT);
            zwlr_virtual_pointer_v1_frame(pointer);
            wl_display_flush(g_display);
            int r = wait_for_enter_ms(100);
            if (r == 0) {
                return 0;
            }
            if (r == -2) {
                return -2;
            }
        }
    }
    return -1;
}

/* --- cases ---------------------------------------------------------------- */
static int case_scroll_wheel(void) {
    if (map_window() != 0) {
        verdict_fail("SCROLL WHEEL", "window never configured");
        return 1;
    }
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("SCROLL WHEEL", "no virtual pointer manager");
        return 1;
    }
    if (find_window(pointer) != 0) {
        verdict_fail("SCROLL WHEEL", "pointer never entered the window");
        return 1;
    }
    /* The virtual-pointer protocol carries the source as its own
     * request — the compositor only forwards a source the client
     * declares. */
    zwlr_virtual_pointer_v1_axis_source(pointer, WL_POINTER_AXIS_SOURCE_WHEEL);
    zwlr_virtual_pointer_v1_axis(pointer, (uint32_t)now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL,
                                 wl_fixed_from_double(10.0));
    zwlr_virtual_pointer_v1_axis_discrete(pointer, (uint32_t)now_ms(),
                                          WL_POINTER_AXIS_VERTICAL_SCROLL,
                                          wl_fixed_from_double(10.0), 120);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump(2) == -2) {
        verdict_fail("SCROLL WHEEL", "disconnected after the scroll frame");
        return 1;
    }
    /* The v120 step arrives as value120=120 on a v8+ pointer and
     * as a discrete detent on a v5-v7 pointer — either proves the
     * discrete step reached the client. */
    if (!g_got_value120_120 && !g_got_discrete_120) {
        verdict_fail("SCROLL WHEEL", "no v120 step received (neither value120 120 nor discrete)");
        return 1;
    }
    if (!g_got_source_wheel) {
        verdict_fail("SCROLL WHEEL", "no axis_source wheel received");
        return 1;
    }
    verdict_pass("SCROLL WHEEL");
    return 0;
}

static int case_scroll_finger(void) {
    if (map_window() != 0) {
        verdict_fail("SCROLL FINGER", "window never configured");
        return 1;
    }
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("SCROLL FINGER", "no virtual pointer manager");
        return 1;
    }
    if (find_window(pointer) != 0) {
        verdict_fail("SCROLL FINGER", "pointer never entered the window");
        return 1;
    }
    /* A finger scroll: a non-zero value, no discrete step. The
     * source is declared by its own request, and the end of the
     * scroll by an explicit axis_stop (the zero-value convention
     * is the libinput backend's rule — the virtual-pointer path
     * takes the stop from the request). */
    zwlr_virtual_pointer_v1_axis_source(pointer, WL_POINTER_AXIS_SOURCE_FINGER);
    zwlr_virtual_pointer_v1_axis(pointer, (uint32_t)now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL,
                                 wl_fixed_from_double(5.0));
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("SCROLL FINGER", "disconnected after the scroll frame");
        return 1;
    }
    /* The finger lifts: a zero-value axis event plus the explicit
     * stop request. */
    zwlr_virtual_pointer_v1_axis(pointer, (uint32_t)now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL,
                                 wl_fixed_from_double(0.0));
    zwlr_virtual_pointer_v1_axis_stop(pointer, (uint32_t)now_ms(),
                                      WL_POINTER_AXIS_VERTICAL_SCROLL);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump(2) == -2) {
        verdict_fail("SCROLL FINGER", "disconnected after the zero-value frame");
        return 1;
    }
    if (!g_got_axis_stop) {
        verdict_fail("SCROLL FINGER", "no axis_stop received for the zero-value event");
        return 1;
    }
    verdict_pass("SCROLL FINGER");
    return 0;
}

static int case_stay(void) {
    if (map_window() != 0) {
        fprintf(stderr, "C18 STAY: window never configured\n");
        return 1;
    }
    /* Stay alive until killed: the check drives the idle / DPMS /
     * damage cases over the bridge while this window is open. */
    while (1) {
        if (dispatch_wait(1000) == -2) {
            return 1;
        }
    }
}

static int case_wake(void) {
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        fprintf(stderr, "C18 WAKE: no virtual pointer manager\n");
        return 1;
    }
    move_to_output_centre(pointer);
    if (pump(1) == -2) {
        return 1;
    }
    printf("C18 WAKE SENT\n");
    fflush(stdout);
    return 0;
}

static int case_keymap(void) {
    if (map_window() != 0) {
        verdict_fail("KEYMAP", "window never configured");
        return 1;
    }
    struct zwlr_virtual_pointer_v1 *pointer = make_pointer();
    if (!pointer) {
        verdict_fail("KEYMAP", "no virtual pointer manager");
        return 1;
    }
    if (find_window(pointer) != 0) {
        verdict_fail("KEYMAP", "pointer never entered the window");
        return 1;
    }
    /* Click to focus (keyboard focus follows the pointer press). */
    zwlr_virtual_pointer_v1_button(pointer, (uint32_t)now_ms(), 272,
                                   WL_POINTER_BUTTON_STATE_PRESSED);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump(1) == -2) {
        verdict_fail("KEYMAP", "disconnected after the press");
        return 1;
    }
    zwlr_virtual_pointer_v1_button(pointer, (uint32_t)now_ms(), 272,
                                   WL_POINTER_BUTTON_STATE_RELEASED);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(g_display);
    if (pump_until(&g_got_keymap, 10) != 0) {
        verdict_fail("KEYMAP", "no keymap event received");
        return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: c18-client <scroll-wheel|scroll-finger|stay|wake|keymap>\n");
        return 1;
    }
    g_case = argv[1];
    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "C18: cannot connect to the display\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (!g_compositor || !g_shm || !g_seat || !g_wm_base) {
        fprintf(stderr, "C18: missing globals (compositor/shm/seat/wm_base)\n");
        return 1;
    }
    if (pump_until(&g_output_done, 10) != 0 || g_output_width == 0) {
        fprintf(stderr, "C18: no output mode received\n");
        return 1;
    }
    if (strcmp(g_case, "scroll-wheel") == 0) {
        return case_scroll_wheel();
    }
    if (strcmp(g_case, "scroll-finger") == 0) {
        return case_scroll_finger();
    }
    if (strcmp(g_case, "stay") == 0) {
        return case_stay();
    }
    if (strcmp(g_case, "wake") == 0) {
        return case_wake();
    }
    if (strcmp(g_case, "keymap") == 0) {
        return case_keymap();
    }
    fprintf(stderr, "C18: unknown case %s\n", g_case);
    return 1;
}
