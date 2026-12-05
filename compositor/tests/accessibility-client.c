// SPDX-License-Identifier: GPL-3.0-or-later
// accessibility-client.c — the C14 accessibility test client.
//
// A solid toplevel (640x480) that logs every keyboard event with
// the keysym the compositor's keymap resolves under the current
// modifiers — so the check can prove sticky keys (a Shift tap
// turns the next `a` into `A`), slow keys (a quick tap logs
// nothing, a held press logs once), and bounce keys (two quick
// taps log one press):
//
//   ACCESSIBILITY READY pid=<pid>        (after the first configure)
//   KEY sym=<name> mods=<ctrl,alt,shift,logo|-> state=pressed|released
//
// The keysym comes from libxkbcommon applied to the keymap the
// compositor sends: the client keeps an xkb_state, updates it on
// every modifiers event, and resolves each key through
// xkb_state_key_get_syms — so a modifier the compositor holds as
// depressed (a sticky latch) changes the resolved keysym exactly
// as it would for a real client. The evdev code is logged too
// (`evdev=<n>`) for the cases where the keysym is not the proof
// (a swallowed modifier press logs nothing at all).
//
// Usage:
//   sevyn-accessibility-client
// Logs go to stdout (line-buffered).

#include <errno.h>
#include <fcntl.h>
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
#include <xkbcommon/xkbcommon.h>

#include "xdg-shell-client-protocol.h"

static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_keyboard *g_keyboard = NULL;
static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;
static struct xkb_context *g_xkb_context = NULL;
static struct xkb_keymap *g_xkb_keymap = NULL;
static struct xkb_state *g_xkb_state = NULL;

static void log_line(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    fflush(stdout);
}

/* --- shm buffer ---------------------------------------------------------- */
static struct wl_buffer *create_buffer(int32_t w, int32_t h) {
    char template[] = "/tmp/sevyn-accessibility-shm-XXXXXX";
    int fd = mkstemp(template);
    if (fd < 0)
        return NULL;
    unlink(template);
    int32_t size = w * h * 4;
    if (ftruncate(fd, size) < 0) {
        close(fd);
        return NULL;
    }
    void *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) {
        close(fd);
        return NULL;
    }
    /* Solid green (XRGB 0xff00ff00): distinct from the frame and
     * the desktop, so a capture can tell the client content from
     * the compositor chrome. */
    uint32_t *pixels = data;
    for (int32_t i = 0; i < w * h; i++)
        pixels[i] = 0xff00ff00;
    munmap(data, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(
        pool, 0, w, h, w * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    return buffer;
}

/* --- keyboard ------------------------------------------------------------ */
static void keyboard_keymap(void *data, struct wl_keyboard *keyboard, uint32_t format,
                            int32_t fd, uint32_t size) {
    (void)data;
    (void)keyboard;
    if (format != WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1) {
        close(fd);
        return;
    }
    char *map = mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        close(fd);
        return;
    }
    struct xkb_keymap *keymap = xkb_keymap_new_from_string(
        g_xkb_context, map, XKB_KEYMAP_FORMAT_TEXT_V1, XKB_KEYMAP_COMPILE_NO_FLAGS);
    munmap(map, size);
    close(fd);
    if (!keymap)
        return;
    xkb_keymap_unref(g_xkb_keymap);
    g_xkb_keymap = keymap;
    xkb_state_unref(g_xkb_state);
    g_xkb_state = xkb_state_new(keymap);
    log_line("KEYMAP");
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    (void)keys;
    log_line("KEY FOCUS");
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)surface;
    log_line("KEY LEAVE");
}

/* Resolve the key through the xkb state (which carries the
 * compositor's depressed/latched modifiers) and log the keysym
 * name plus the active modifiers. A key the compositor swallows
 * (a sticky modifier tap, a slow press released early, a bounced
 * repeat) never reaches this handler, so it logs nothing. */
static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)time;
    const char *state_name =
        state == WL_KEYBOARD_KEY_STATE_PRESSED ? "pressed" : "released";
    char sym_name[64] = "?";
    char mods[64] = "-";
    if (g_xkb_state) {
        /* The evdev code is the kernel code + 8 (the Wayland
         * keycode space starts at 8). */
        xkb_keycode_t code = (xkb_keycode_t)(key + 8);
        const xkb_keysym_t *syms = NULL;
        int n = xkb_state_key_get_syms(g_xkb_state, code, &syms);
        if (n > 0) {
            char buf[64];
            if (xkb_keysym_get_name(syms[0], buf, sizeof(buf)) > 0)
                snprintf(sym_name, sizeof(sym_name), "%s", buf);
        }
        mods[0] = '\0';
        const char *names[] = {"Control", "Mod1", "Shift", "Mod4"};
        const char *labels[] = {"ctrl", "alt", "shift", "logo"};
        size_t off = 0;
        for (size_t i = 0; i < 4; i++) {
            if (xkb_state_mod_name_is_active(
                    g_xkb_state, names[i], XKB_STATE_MODS_EFFECTIVE) > 0) {
                off += (size_t)snprintf(mods + off, sizeof(mods) - off, "%s%s",
                                        off == 0 ? "" : ",", labels[i]);
            }
        }
        if (off == 0)
            snprintf(mods, sizeof(mods), "-");
    }
    log_line("KEY sym=%s mods=%s state=%s evdev=%u", sym_name, mods, state_name, key);
}

static void keyboard_modifiers(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                               uint32_t mods_depressed, uint32_t mods_latched,
                               uint32_t mods_locked, uint32_t group) {
    (void)data;
    (void)keyboard;
    (void)serial;
    if (g_xkb_state) {
        xkb_state_update_mask(g_xkb_state, mods_depressed, mods_latched,
                              mods_locked, 0, 0, group);
    }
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

/* --- xdg-shell ----------------------------------------------------------- */
static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}

static const struct xdg_wm_base_listener g_wm_base_listener = {
    .ping = wm_base_ping,
};

static void xdg_surface_configure(void *data, struct xdg_surface *xdg_surface,
                                  uint32_t serial) {
    (void)data;
    xdg_surface_ack_configure(xdg_surface, serial);
    struct wl_buffer *buffer = create_buffer(640, 480);
    if (buffer) {
        wl_surface_attach(g_surface, buffer, 0, 0);
        wl_surface_commit(g_surface);
    }
    log_line("ACCESSIBILITY READY pid=%d", getpid());
}

static const struct xdg_surface_listener g_xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height,
                               struct wl_array *states) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
    (void)states;
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
}

static const struct xdg_toplevel_listener g_toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
};

/* --- registry ------------------------------------------------------------ */
static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    (void)data;
    (void)version;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 1);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface, 1);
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

int main(void) {
    g_xkb_context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    if (!g_xkb_context) {
        fprintf(stderr, "accessibility-client: xkb_context_new failed\n");
        return 1;
    }
    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "accessibility-client: wl_display_connect failed\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    if (wl_display_roundtrip(g_display) < 0) {
        fprintf(stderr, "accessibility-client: first roundtrip failed\n");
        return 1;
    }
    if (!g_compositor || !g_shm || !g_wm_base || !g_seat) {
        fprintf(stderr, "accessibility-client: missing globals\n");
        return 1;
    }
    g_surface = wl_compositor_create_surface(g_compositor);
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.accessibility-test");
    xdg_toplevel_set_title(g_toplevel, "Accessibility Test");
    wl_surface_commit(g_surface);
    for (;;) {
        if (wl_display_dispatch(g_display) < 0)
            break;
    }
    return 0;
}
