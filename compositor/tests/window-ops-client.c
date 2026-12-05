/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * window-ops-client.c — the programmatic window ops + force-kill (C5)
 * test client.
 *
 * A Wayland client that maps xdg toplevels against the nested backend's
 * single output (1280x800, SEVYN-1) and lets the check script drive them
 * through the bridge. The window fills its buffer solid red (0xff0000)
 * so a screencopy can tell at a glance whether it is on screen.
 *
 * Usage: window-ops-client <mode> [args]
 *
 *   holder-close      like `holder`, but a close request is honoured:
 *                     the client logs WINDOW-OPS CLOSE-RECEIVED and
 *                     exits 0 — the animation check's close case
 *                     (the compositor must defer the close until the
 *                     Close animation completes, so the client must
 *                     still be alive mid-animation and gone after).
 *   token serial      map window A, wait for a pointer click (to
 *                     capture a button serial), create an activation
 *                     token with set_serial + set_app_id
 *                     ("sevyn.window-ops"), print WINDOW-OPS TOKEN
 *                     <token>, stay alive.
 *   token noserial    map window A, create a token at once (no serial,
 *                     no app_id), print WINDOW-OPS TOKEN <token>, stay
 *                     alive.
 *   token mismatch    map window A, wait for a click, create a token
 *                     with set_serial + set_app_id ("sevyn.other"),
 *                     print WINDOW-OPS TOKEN <token>, stay alive.
 *   activate <token>  map window B (app_id sevyn.window-ops, title
 *                     "Window Ops B"), wait for the go-file named by
 *                     $WINDOW_OPS_GO (the script creates it once A has
 *                     focus), then activate B with the token. Prints
 *                     WINDOW-OPS ACTIVATED when B gains keyboard focus
 *                     within 5 s, else WINDOW-OPS NOT-ACTIVATED, then
 *                     exits 0.
 *
 * Exit 0 on the reported outcome, 1 on a setup failure. The holder and
 * token modes run until killed.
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

#include "xdg-activation-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static const char *g_mode = NULL;
static struct wl_display *g_display = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct xdg_activation_v1 *g_activation = NULL;

static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;

/* Current content size (the last configured size, or the initial one). */
static int32_t g_w = 640, g_h = 480;
/* Last configure's state bits, for the ACTIVATED verdict. */
static bool g_activated = false;
static bool g_configured = false;
/* Last pointer-button serial, for the serial-backed token modes. */
static uint32_t g_button_serial = 0;
static bool g_got_button = false;
/* The activation token string, once the done event arrives. */
static char g_token[512] = "";
static bool g_got_token = false;
/* `holder-close` mode: honour a close request by exiting (the
 * `holder` mode ignores it — see `toplevel_close`). */
static bool g_exit_on_close = false;

static void log_line(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    printf("WINDOW-OPS ");
    vprintf(fmt, args);
    printf("\n");
    fflush(stdout);
    va_end(args);
}

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. Returns 0 normally, -1 on display error.
 * A blocking `wl_display_dispatch` would wait forever when no events
 * arrive — the go-file wait and the activation verdict wait on
 * conditions that produce no Wayland traffic at all (a refused
 * activation sends no configure), so every wait here pumps with a
 * timeout instead. */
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
    char template[] = "/tmp/sevyn-window-ops-shm-XXXXXX";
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
    /* Solid red: the screencopy pixel check looks for this. */
    for (int i = 0; i < w * h; i++) {
        pixels[i] = 0xffff0000;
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
    bool maximized = false, fullscreen = false, activated = false;
    uint32_t *state;
    wl_array_for_each(state, states) {
        if (*state == XDG_TOPLEVEL_STATE_MAXIMIZED) {
            maximized = true;
        } else if (*state == XDG_TOPLEVEL_STATE_FULLSCREEN) {
            fullscreen = true;
        } else if (*state == XDG_TOPLEVEL_STATE_ACTIVATED) {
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
    log_line("CONFIGURE w=%d h=%d maximized=%d fullscreen=%d activated=%d", g_w,
             g_h, maximized ? 1 : 0, fullscreen ? 1 : 0, activated ? 1 : 0);
    commit_buffer();
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
    /* Ignored on purpose in `holder` mode: the force-kill case needs
     * a client that does not go away when asked to close. In
     * `holder-close` mode the close is honoured — the client exits,
     * which is what the animation check's close case asserts. */
    log_line("CLOSE-RECEIVED");
    if (g_exit_on_close) {
        exit(0);
    }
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

/* --- seat / pointer (button serials for the token modes) ------------------ */
static void pointer_button(void *data, struct wl_pointer *pointer, uint32_t serial,
                           uint32_t time, uint32_t button, uint32_t state) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)button;
    if (state == WL_POINTER_BUTTON_STATE_PRESSED) {
        g_button_serial = serial;
        g_got_button = true;
    }
}

static void pointer_enter(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t sx,
                          wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    (void)sx;
    (void)sy;
}

static void pointer_leave(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
}

static void pointer_motion(void *data, struct wl_pointer *pointer, uint32_t time,
                           wl_fixed_t sx, wl_fixed_t sy) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)sx;
    (void)sy;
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

static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t capabilities) {
    (void)data;
    if ((capabilities & WL_SEAT_CAPABILITY_POINTER) && g_pointer == NULL) {
        g_pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(g_pointer, &g_pointer_listener, NULL);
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

/* --- xdg activation ------------------------------------------------------- */
static void token_done(void *data, struct xdg_activation_token_v1 *token,
                       const char *token_str) {
    (void)data;
    (void)token;
    snprintf(g_token, sizeof(g_token), "%s", token_str);
    g_got_token = true;
}

static const struct xdg_activation_token_v1_listener g_token_listener = {
    .done = token_done,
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
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface,
                                  version < 7 ? version : 7);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, xdg_activation_v1_interface.name) == 0) {
        g_activation = wl_registry_bind(registry, name, &xdg_activation_v1_interface,
                                        1);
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

/* --- window setup ---------------------------------------------------------- */
static int map_window(const char *app_id, const char *title) {
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        return -1;
    }
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, app_id);
    xdg_toplevel_set_title(g_toplevel, title);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        return -1;
    }
    return 0;
}

static int create_token(const char *app_id, bool with_serial) {
    if (g_activation == NULL) {
        log_line("FAIL: xdg-activation-v1 not advertised");
        return -1;
    }
    struct xdg_activation_token_v1 *token =
        xdg_activation_v1_get_activation_token(g_activation);
    xdg_activation_token_v1_add_listener(token, &g_token_listener, NULL);
    if (with_serial) {
        xdg_activation_token_v1_set_serial(token, g_button_serial, g_seat);
    }
    if (app_id != NULL) {
        xdg_activation_token_v1_set_app_id(token, app_id);
    }
    xdg_activation_token_v1_commit(token);
    if (wait_flag(&g_got_token, 10) != 0) {
        log_line("FAIL: no token done event");
        return -1;
    }
    log_line("TOKEN %s", g_token);
    return 0;
}

int main(int argc, char **argv) {
    /* va_list for log_line. */
    if (argc < 2) {
        fprintf(stderr, "usage: window-ops-client <mode> [args]\n");
        return 1;
    }
    g_mode = argv[1];

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "WINDOW-OPS FAIL: cannot connect to Wayland\n");
        return 1;
    }
    struct wl_registry *registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_wm_base == NULL) {
        fprintf(stderr, "WINDOW-OPS FAIL: missing globals\n");
        return 1;
    }

    if (strcmp(g_mode, "holder") == 0 || strcmp(g_mode, "holder-close") == 0) {
        if (strcmp(g_mode, "holder-close") == 0) {
            g_exit_on_close = true;
        }
        if (map_window("sevyn.window-ops", "Window Ops") != 0) {
            fprintf(stderr, "WINDOW-OPS FAIL: holder map failed\n");
            return 1;
        }
        log_line("READY pid=%d", (int)getpid());
        for (;;) {
            if (wl_display_dispatch(g_display) < 0) {
                return 0;
            }
        }
    }

    if (strcmp(g_mode, "token") == 0) {
        if (argc < 3) {
            fprintf(stderr, "usage: window-ops-client token <serial|noserial|mismatch>\n");
            return 1;
        }
        const char *kind = argv[2];
        if (map_window("sevyn.window-ops", "Window Ops") != 0) {
            fprintf(stderr, "WINDOW-OPS FAIL: token map failed\n");
            return 1;
        }
        if (strcmp(kind, "serial") == 0) {
            log_line("TOKEN-READY waiting for click");
            if (wait_flag(&g_got_button, 30) != 0) {
                log_line("FAIL: no click for the token serial");
                return 1;
            }
            if (create_token("sevyn.window-ops", true) != 0) {
                return 1;
            }
        } else if (strcmp(kind, "noserial") == 0) {
            if (create_token(NULL, false) != 0) {
                return 1;
            }
        } else if (strcmp(kind, "mismatch") == 0) {
            log_line("TOKEN-READY waiting for click");
            if (wait_flag(&g_got_button, 30) != 0) {
                log_line("FAIL: no click for the token serial");
                return 1;
            }
            if (create_token("sevyn.other", true) != 0) {
                return 1;
            }
        } else {
            fprintf(stderr, "WINDOW-OPS FAIL: unknown token kind %s\n", kind);
            return 1;
        }
        /* Stay alive: the token must outlive the activation attempt
         * (Smithay validates it against its live token set). */
        for (;;) {
            if (wl_display_dispatch(g_display) < 0) {
                return 0;
            }
        }
    }

    if (strcmp(g_mode, "activate") == 0) {
        if (argc < 3) {
            fprintf(stderr, "usage: window-ops-client activate <token>\n");
            return 1;
        }
        const char *token_str = argv[2];
        const char *go_file = getenv("WINDOW_OPS_GO");
        if (go_file == NULL) {
            fprintf(stderr, "WINDOW-OPS FAIL: WINDOW_OPS_GO not set\n");
            return 1;
        }
        if (map_window("sevyn.window-ops", "Window Ops B") != 0) {
            fprintf(stderr, "WINDOW-OPS FAIL: activate map failed\n");
            return 1;
        }
        log_line("READY pid=%d", (int)getpid());
        /* Wait for the script to focus A, then activate. Pumped, not
         * blocking: nothing arrives on the wire while we wait. */
        for (int i = 0; i < 300 && access(go_file, F_OK) != 0; i++) {
            if (pump(100) < 0) {
                return 1;
            }
        }
        if (access(go_file, F_OK) != 0) {
            log_line("FAIL: go-file never appeared");
            return 1;
        }
        g_activated = false;
        xdg_activation_v1_activate(g_activation, token_str, g_surface);
        wl_display_flush(g_display);
        /* Up to 5 s for the focus to arrive. A refusal / urgent mark
         * sends no configure, so this must pump with a timeout too. */
        for (int i = 0; i < 50 && !g_activated; i++) {
            if (pump(100) < 0) {
                break;
            }
        }
        if (g_activated) {
            log_line("ACTIVATED");
        } else {
            log_line("NOT-ACTIVATED");
        }
        /* Stay alive: the script reads this window's bridge status
         * (urgency) after the verdict, and kills us when done. */
        for (;;) {
            if (wl_display_dispatch(g_display) < 0) {
                return 0;
            }
        }
    }

    fprintf(stderr, "WINDOW-OPS FAIL: unknown mode %s\n", g_mode);
    return 1;
}
