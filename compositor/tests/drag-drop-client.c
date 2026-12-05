/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * drag-drop-client.c — the drag-and-drop (C11) test client.
 *
 * A Wayland client in two modes, driven by the drag-drop-check.sh
 * harness against the nested backend's single output (1280x800,
 * SEVYN-1):
 *
 *   holder <red|green|blue> [--no-accept] [--no-icon]
 *       An xdg toplevel 400x300, filled solid in its color. On a
 *       left press it starts a drag (the press serial — Smithay
 *       only honors `start_drag` while the press's implicit grab is
 *       live): a fresh data source offering `text/plain` and
 *       `application/x-sevyn-test-drag`, plus a 64x64 magenta icon
 *       surface unless `--no-icon`. As a target it accepts the offer
 *       and sets COPY unless `--no-accept`, receives `text/plain`
 *       on drop and finishes the offer. Logs every data-device and
 *       data-source event with a DND prefix.
 *
 *   dock
 *       A bottom-anchored layer surface 1280x64 (namespace
 *       `sevyn-test-dock`, dark slate) — a drop target only. It
 *       never takes keyboard focus and never starts a drag. Same
 *       data-device logging as the holder, always accepting.
 *
 * The source payload is `hello-drag` for `text/plain` and
 * `sevyn-test` for the test MIME type. The harness greps the logs
 * for DND ENTER / MOTION / LEAVE / DROP / RECEIVED and DND SOURCE
 * CANCELLED / DND DROP PERFORMED / DND FINISHED, and the compositor
 * log for DRAG STARTED / DRAG TARGET / DRAG DROPPED.
 *
 * Usage: drag-drop-client holder <color> [--no-accept] [--no-icon]
 *        drag-drop-client dock
 *
 * Exit 0 on the reported outcome, 1 on a setup failure. Runs until
 * killed.
 */

#define _GNU_SOURCE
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
#include <unistd.h>
#include <wayland-client.h>

#include "xdg-shell-client-protocol.h"
#ifdef HAVE_WLR_LAYER_SHELL
#include "wlr-layer-shell-unstable-v1-client-protocol.h"
#endif

#define DND_TEXT_MIME "text/plain"
#define DND_TEST_MIME "application/x-sevyn-test-drag"
#define DND_TEXT_PAYLOAD "hello-drag"
#define DND_TEST_PAYLOAD "sevyn-test"

static struct wl_display *g_display = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct wl_seat *g_seat = NULL;
static struct wl_pointer *g_pointer = NULL;
static struct wl_data_device_manager *g_data_manager = NULL;
static struct wl_data_device *g_data_device = NULL;

static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;
#ifdef HAVE_WLR_LAYER_SHELL
static struct zwlr_layer_shell_v1 *g_layer_shell = NULL;
static struct zwlr_layer_surface_v1 *g_layer_surface = NULL;
#endif

/* The holder's current content size (the last configured size, or
 * the initial one). */
static int32_t g_w = 400, g_h = 300;
static bool g_configured = false;
static uint32_t g_color = 0xffff0000;
/* --no-accept: the target never accepts, so the drag is refused. */
static bool g_no_accept = false;
/* --no-icon: the drag starts with no icon surface. */
static bool g_no_icon = false;
/* True in dock mode. */
static bool g_is_dock = false;

/* The live drag source + icon (holder only): created fresh on every
 * press, destroyed when the drag ends (cancelled / finished) — the
 * icon surface keeps its DND_ICON_ROLE after a drag, so reusing it
 * would fail `give_role` on the next `start_drag`. */
static struct wl_data_source *g_source = NULL;
static struct wl_surface *g_icon = NULL;
/* The live offer (target side): set on data_offer, cleared on
 * leave / after finish. */
static struct wl_data_offer *g_offer = NULL;
static bool g_offer_accepted = false;
/* The first motion after an enter, logged once per enter. */
static bool g_motion_logged = false;

static void log_line(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    printf("DND ");
    vprintf(fmt, args);
    printf("\n");
    fflush(stdout);
    va_end(args);
}

/* A deferred receive (target side): the drop handler only REQUESTS
 * the receive — the read + finish happen in the main loop
 * (`drain_receive`), because the source's `send` is delivered as a
 * Wayland event to the source client, and a same-client drag (the
 * source IS the target) would deadlock if the drop handler blocked
 * on the pipe while the `send` waited undispatch in the same
 * client's queue. The pipe's read end, the offer to finish, and the
 * bytes read so far. */
static int g_recv_fd = -1;
static struct wl_data_offer *g_recv_offer = NULL;
static char g_recv_buf[256];
static size_t g_recv_total = 0;

/* Drain a pending deferred receive (called from the main loop after
 * each pump): read whatever the source has written; at EOF log the
 * payload and finish the offer (the source gets dnd_finished). */
static void drain_receive(void) {
    if (g_recv_fd < 0) {
        return;
    }
    struct pollfd pfd = { .fd = g_recv_fd, .events = POLLIN };
    if (poll(&pfd, 1, 0) <= 0) {
        return;
    }
    if (!(pfd.revents & (POLLIN | POLLHUP))) {
        return;
    }
    char tmp[256];
    ssize_t n = read(g_recv_fd, tmp, sizeof(tmp));
    if (n > 0) {
        size_t take = (size_t)n;
        if (g_recv_total + take > sizeof(g_recv_buf) - 1) {
            take = sizeof(g_recv_buf) - 1 - g_recv_total;
        }
        memcpy(g_recv_buf + g_recv_total, tmp, take);
        g_recv_total += take;
        return;
    }
    /* EOF (n == 0) or a read error: the transfer is done. */
    close(g_recv_fd);
    g_recv_fd = -1;
    g_recv_buf[g_recv_total] = '\0';
    log_line("RECEIVED bytes=%zu text=%s", g_recv_total, g_recv_buf);
    g_recv_total = 0;
    if (g_recv_offer != NULL) {
        wl_data_offer_finish(g_recv_offer);
        wl_data_offer_destroy(g_recv_offer);
        g_recv_offer = NULL;
    }
}

/* --- dispatch helpers ---------------------------------------------------- */
/* One pump: dispatch pending events, then wait up to `timeout_ms` for
 * more and dispatch those. Returns 0 normally, -1 on display error.
 * (Same shape as always-on-top-client.c: a blocking dispatch would
 * wait forever when no events arrive.) */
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
static struct wl_buffer *create_buffer(int32_t w, int32_t h, uint32_t color) {
    int size = w * h * 4;
    int fd = memfd_create("sevyn-drag-drop-shm", MFD_CLOEXEC);
    if (fd < 0) {
        return NULL;
    }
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
        pixels[i] = color;
    }
    munmap(pixels, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer =
        wl_shm_pool_create_buffer(pool, 0, w, h, w * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    return buffer;
}

static void commit_buffer(struct wl_surface *surface, int32_t w, int32_t h,
                          uint32_t color) {
    struct wl_buffer *buffer = create_buffer(w, h, color);
    if (buffer == NULL) {
        log_line("FAIL: shm buffer creation failed");
        exit(1);
    }
    wl_surface_attach(surface, buffer, 0, 0);
    wl_surface_commit(surface);
    wl_display_flush(g_display);
}

/* --- drag source (the drag's origin side) -------------------------------- */
/* Destroy the live source + icon (the drag is over): called from the
 * source's terminal events, and before creating a fresh pair on the
 * next press. */
static void destroy_drag_objects(void) {
    if (g_source != NULL) {
        wl_data_source_destroy(g_source);
        g_source = NULL;
    }
    if (g_icon != NULL) {
        wl_surface_destroy(g_icon);
        g_icon = NULL;
    }
}

static void data_source_target(void *data, struct wl_data_source *source,
                               const char *mime_type) {
    (void)data;
    (void)source;
    log_line("SOURCE TARGET mime=%s", mime_type);
}

static void data_source_send(void *data, struct wl_data_source *source,
                             const char *mime_type, int32_t fd) {
    (void)data;
    (void)source;
    const char *payload = NULL;
    if (strcmp(mime_type, DND_TEXT_MIME) == 0) {
        payload = DND_TEXT_PAYLOAD;
    } else if (strcmp(mime_type, DND_TEST_MIME) == 0) {
        payload = DND_TEST_PAYLOAD;
    }
    if (payload != NULL) {
        (void)!write(fd, payload, strlen(payload));
        log_line("SOURCE SEND mime=%s", mime_type);
    }
    close(fd);
}

static void data_source_cancelled(void *data, struct wl_data_source *source) {
    (void)data;
    (void)source;
    log_line("SOURCE CANCELLED");
    destroy_drag_objects();
}

static void data_source_dnd_drop_performed(void *data, struct wl_data_source *source) {
    (void)data;
    (void)source;
    log_line("DROP PERFORMED");
}

static void data_source_dnd_finished(void *data, struct wl_data_source *source) {
    (void)data;
    (void)source;
    log_line("FINISHED");
    destroy_drag_objects();
}

static void data_source_action(void *data, struct wl_data_source *source,
                               uint32_t dnd_action) {
    (void)data;
    (void)source;
    log_line("SOURCE ACTION action=%u", dnd_action);
}

static const struct wl_data_source_listener g_data_source_listener = {
    .target = data_source_target,
    .send = data_source_send,
    .cancelled = data_source_cancelled,
    .dnd_drop_performed = data_source_dnd_drop_performed,
    .dnd_finished = data_source_dnd_finished,
    .action = data_source_action,
};

/* --- data offer (the target side) ---------------------------------------- */
static void data_offer_offer(void *data, struct wl_data_offer *offer,
                             const char *mime_type) {
    (void)data;
    (void)offer;
    log_line("OFFER mime=%s", mime_type);
}

static void data_offer_source_actions(void *data, struct wl_data_offer *offer,
                                      uint32_t actions) {
    (void)data;
    (void)offer;
    log_line("SOURCE ACTIONS actions=%u", actions);
}

static void data_offer_action(void *data, struct wl_data_offer *offer,
                              uint32_t dnd_action) {
    (void)data;
    (void)offer;
    log_line("OFFER ACTION action=%u", dnd_action);
}

static const struct wl_data_offer_listener g_data_offer_listener = {
    .offer = data_offer_offer,
    .source_actions = data_offer_source_actions,
    .action = data_offer_action,
};

/* --- data device (both sides) -------------------------------------------- */
static void data_device_data_offer(void *data, struct wl_data_device *device,
                                   struct wl_data_offer *offer) {
    (void)data;
    (void)device;
    g_offer = offer;
    wl_data_offer_add_listener(offer, &g_data_offer_listener, NULL);
}

static void data_device_enter(void *data, struct wl_data_device *device, uint32_t serial,
                              struct wl_surface *surface, wl_fixed_t x, wl_fixed_t y,
                              struct wl_data_offer *offer) {
    (void)data;
    (void)device;
    (void)surface;
    (void)offer;
    g_motion_logged = false;
    g_offer_accepted = false;
    log_line("ENTER serial=%u x=%d y=%d", serial, wl_fixed_to_int(x),
             wl_fixed_to_int(y));
    if (g_no_accept || offer == NULL) {
        return;
    }
    /* Accept + set the action: the compositor only validates the
     * drop when the target does BOTH (Smithay: validated =
     * accepted && !chosen_action.is_empty()). */
    wl_data_offer_accept(offer, serial, DND_TEXT_MIME);
    wl_data_offer_set_actions(offer, WL_DATA_DEVICE_MANAGER_DND_ACTION_COPY,
                              WL_DATA_DEVICE_MANAGER_DND_ACTION_COPY);
    g_offer_accepted = true;
    log_line("ACCEPT mime=%s action=copy", DND_TEXT_MIME);
}

static void data_device_leave(void *data, struct wl_data_device *device) {
    (void)data;
    (void)device;
    log_line("LEAVE");
    if (g_offer != NULL) {
        wl_data_offer_destroy(g_offer);
        g_offer = NULL;
    }
    g_offer_accepted = false;
}

static void data_device_motion(void *data, struct wl_data_device *device, uint32_t time,
                               wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)device;
    (void)time;
    if (!g_motion_logged) {
        g_motion_logged = true;
        log_line("MOTION x=%d y=%d", wl_fixed_to_int(x), wl_fixed_to_int(y));
    }
}

static void data_device_drop(void *data, struct wl_data_device *device) {
    (void)data;
    (void)device;
    log_line("DROP");
    if (g_offer == NULL || !g_offer_accepted) {
        return;
    }
    /* Request the payload, then return: the read + finish are
     * deferred to the main loop (`drain_receive`) — a same-client
     * drag deadlocks if this handler blocks on the pipe while the
     * source's `send` waits undispatch in the same client's queue
     * (see the `g_recv_fd` comment). The leave that follows the
     * drop must not destroy the offer while the receive is pending,
     * so the offer moves to `g_recv_offer` and `g_offer` clears. */
    int fds[2];
    if (pipe(fds) != 0) {
        log_line("FAIL: pipe failed: %s", strerror(errno));
        return;
    }
    wl_data_offer_receive(g_offer, DND_TEXT_MIME, fds[1]);
    close(fds[1]);
    wl_display_flush(g_display);
    g_recv_fd = fds[0];
    g_recv_offer = g_offer;
    g_recv_total = 0;
    g_offer = NULL;
    g_offer_accepted = false;
    log_line("RECEIVE REQUESTED mime=%s", DND_TEXT_MIME);
}

static void data_device_selection(void *data, struct wl_data_device *device,
                                  struct wl_data_offer *offer) {
    (void)data;
    (void)device;
    (void)offer;
}

static const struct wl_data_device_listener g_data_device_listener = {
    .data_offer = data_device_data_offer,
    .enter = data_device_enter,
    .leave = data_device_leave,
    .motion = data_device_motion,
    .drop = data_device_drop,
    .selection = data_device_selection,
};

/* --- pointer (holder only): the press starts the drag -------------------- */
static void pointer_enter(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
    (void)x;
    (void)y;
}

static void pointer_leave(void *data, struct wl_pointer *pointer, uint32_t serial,
                          struct wl_surface *surface) {
    (void)data;
    (void)pointer;
    (void)serial;
    (void)surface;
}

static void pointer_motion(void *data, struct wl_pointer *pointer, uint32_t time,
                           wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)pointer;
    (void)time;
    (void)x;
    (void)y;
}

static void pointer_button(void *data, struct wl_pointer *pointer, uint32_t serial,
                           uint32_t time, uint32_t button, uint32_t state) {
    (void)data;
    (void)pointer;
    (void)time;
    /* BTN_LEFT (272), pressed: start the drag with the press serial
     * — Smithay only honors `start_drag` while the press's implicit
     * grab is live, and the grab ends on release, so the drag must
     * start here, not later. */
    if (button != 272 || state != WL_POINTER_BUTTON_STATE_PRESSED) {
        return;
    }
    if (g_data_device == NULL || g_data_manager == NULL) {
        return;
    }
    destroy_drag_objects();
    g_source = wl_data_device_manager_create_data_source(g_data_manager);
    if (g_source == NULL) {
        log_line("FAIL: create_data_source returned NULL");
        return;
    }
    wl_data_source_add_listener(g_source, &g_data_source_listener, NULL);
    wl_data_source_offer(g_source, DND_TEXT_MIME);
    wl_data_source_offer(g_source, DND_TEST_MIME);
    wl_data_source_set_actions(g_source, WL_DATA_DEVICE_MANAGER_DND_ACTION_COPY);
    struct wl_surface *icon = NULL;
    if (!g_no_icon) {
        icon = wl_compositor_create_surface(g_compositor);
        if (icon == NULL) {
            log_line("FAIL: icon surface creation failed");
            return;
        }
        /* 64x64 magenta, attached + committed before start_drag so
         * the compositor can render it from the first frame. */
        commit_buffer(icon, 64, 64, 0xffff00ff);
        g_icon = icon;
    }
    wl_data_device_start_drag(g_data_device, g_source, g_surface, icon, serial);
    wl_display_flush(g_display);
    log_line("STARTED mime=%s,%s icon=%s", DND_TEXT_MIME, DND_TEST_MIME,
             icon != NULL ? "yes" : "no");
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
    /* End of a pointer event batch. Same NULL-handler abort as
     * keyboard repeat_info (see test-client.c): the client binds
     * wl_seat version 5, so the compositor sends pointer.frame
     * after every batch, and libwayland aborts on a NULL entry. */
}

static void pointer_axis_source(void *data, struct wl_pointer *pointer, uint32_t axis_source) {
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

static void pointer_axis_discrete(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t discrete) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)discrete;
}

static void pointer_axis_value120(void *data, struct wl_pointer *pointer, uint32_t axis,
                                  int32_t value120) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)value120;
}

static void pointer_axis_relative_direction(void *data, struct wl_pointer *pointer,
                                            uint32_t axis, uint32_t direction) {
    (void)data;
    (void)pointer;
    (void)axis;
    (void)direction;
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

/* --- seat ---------------------------------------------------------------- */
static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t caps) {
    (void)data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && g_pointer == NULL) {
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

/* --- xdg toplevel (holder) ----------------------------------------------- */
static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height,
                               struct wl_array *states) {
    (void)data;
    (void)toplevel;
    (void)states;
    if (width > 0) {
        g_w = width;
    }
    if (height > 0) {
        g_h = height;
    }
    g_configured = true;
    log_line("CONFIGURE w=%d h=%d", g_w, g_h);
    commit_buffer(g_surface, g_w, g_h, g_color);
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

#ifdef HAVE_WLR_LAYER_SHELL
/* --- layer surface (dock) ------------------------------------------------ */
static void layer_configure(void *data, struct zwlr_layer_surface_v1 *layer_surface,
                            uint32_t serial, uint32_t width, uint32_t height) {
    (void)data;
    zwlr_layer_surface_v1_ack_configure(layer_surface, serial);
    log_line("DOCK CONFIGURE width=%u height=%u", width, height);
    if (width == 0 || height == 0) {
        return;
    }
    if (g_configured && g_w == (int32_t)width && g_h == (int32_t)height) {
        return;
    }
    g_w = (int32_t)width;
    g_h = (int32_t)height;
    g_configured = true;
    commit_buffer(g_surface, g_w, g_h, 0xff2a2f3a);
}

static void layer_closed(void *data, struct zwlr_layer_surface_v1 *layer_surface) {
    (void)data;
    (void)layer_surface;
    log_line("DOCK CLOSED");
}

static const struct zwlr_layer_surface_v1_listener g_layer_surface_listener = {
    .configure = layer_configure,
    .closed = layer_closed,
};
#endif /* HAVE_WLR_LAYER_SHELL */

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
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        g_seat = wl_registry_bind(registry, name, &wl_seat_interface,
                                  version < 5 ? version : 5);
        wl_seat_add_listener(g_seat, &g_seat_listener, NULL);
    } else if (strcmp(interface, wl_data_device_manager_interface.name) == 0) {
        g_data_manager = wl_registry_bind(
            registry, name, &wl_data_device_manager_interface,
            version < 3 ? version : 3);
#ifdef HAVE_WLR_LAYER_SHELL
    } else if (strcmp(interface, zwlr_layer_shell_v1_interface.name) == 0) {
        g_layer_shell = wl_registry_bind(registry, name,
                                         &zwlr_layer_shell_v1_interface,
                                         version < 1 ? version : 1);
#endif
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

static int run_holder(const char *color) {
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "DND FAIL: surface creation failed\n");
        return 1;
    }
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.drag-drop");
    char title[64];
    snprintf(title, sizeof(title), "Drag Drop %s", color);
    xdg_toplevel_set_title(g_toplevel, title);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "DND FAIL: no initial configure\n");
        return 1;
    }
    log_line("READY pid=%d color=%s", (int)getpid(), color);
    /* The pump loop (not a blocking dispatch): a deferred receive
     * needs the loop to keep turning while the source's `send` is
     * in flight — the drain runs after every pump, and the pump
     * timeout shortens while a receive is pending. */
    for (;;) {
        if (pump(g_recv_fd >= 0 ? 100 : 1000) < 0) {
            return 0;
        }
        drain_receive();
    }
}

#ifdef HAVE_WLR_LAYER_SHELL
static int run_dock(void) {
    if (g_layer_shell == NULL) {
        fprintf(stderr, "DND FAIL: no layer shell global\n");
        return 1;
    }
    g_surface = wl_compositor_create_surface(g_compositor);
    if (g_surface == NULL) {
        fprintf(stderr, "DND FAIL: surface creation failed\n");
        return 1;
    }
    g_layer_surface = zwlr_layer_shell_v1_get_layer_surface(
        g_layer_shell, g_surface, NULL, ZWLR_LAYER_SHELL_V1_LAYER_TOP,
        "sevyn-test-dock");
    zwlr_layer_surface_v1_add_listener(g_layer_surface, &g_layer_surface_listener,
                                       NULL);
    zwlr_layer_surface_v1_set_size(g_layer_surface, 1280, 64);
    zwlr_layer_surface_v1_set_anchor(g_layer_surface,
                                     ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM |
                                         ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT |
                                         ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT);
    zwlr_layer_surface_v1_set_exclusive_zone(g_layer_surface, -1);
    wl_surface_commit(g_surface);
    if (wait_flag(&g_configured, 10) != 0) {
        fprintf(stderr, "DND FAIL: no layer configure\n");
        return 1;
    }
    log_line("DOCK READY pid=%d", (int)getpid());
    /* The pump loop (see run_holder): a deferred receive needs the
     * loop to keep turning while the source's `send` is in flight. */
    for (;;) {
        if (pump(g_recv_fd >= 0 ? 100 : 1000) < 0) {
            return 0;
        }
        drain_receive();
    }
}
#endif /* HAVE_WLR_LAYER_SHELL */

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: drag-drop-client holder <red|green|blue> "
                        "[--no-accept] [--no-icon]\n"
                        "       drag-drop-client dock\n");
        return 1;
    }
    bool dock = strcmp(argv[1], "dock") == 0;
    const char *color = NULL;
    if (!dock) {
        if (strcmp(argv[1], "holder") != 0 || argc < 3) {
            fprintf(stderr, "usage: drag-drop-client holder <red|green|blue> "
                            "[--no-accept] [--no-icon]\n");
            return 1;
        }
        color = argv[2];
        if (strcmp(color, "red") == 0) {
            g_color = 0xffff0000;
        } else if (strcmp(color, "green") == 0) {
            g_color = 0xff00ff00;
        } else if (strcmp(color, "blue") == 0) {
            g_color = 0xff0000ff;
        } else {
            fprintf(stderr, "DND FAIL: unknown color %s\n", color);
            return 1;
        }
        for (int i = 3; i < argc; i++) {
            if (strcmp(argv[i], "--no-accept") == 0) {
                g_no_accept = true;
            } else if (strcmp(argv[i], "--no-icon") == 0) {
                g_no_icon = true;
            } else {
                fprintf(stderr, "DND FAIL: unknown flag %s\n", argv[i]);
                return 1;
            }
        }
    }
    g_is_dock = dock;

    g_display = wl_display_connect(NULL);
    if (g_display == NULL) {
        fprintf(stderr, "DND FAIL: cannot connect to Wayland\n");
        return 1;
    }
    struct wl_registry *registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(registry, &g_registry_listener, NULL);
    wl_display_roundtrip(g_display);
    if (g_compositor == NULL || g_shm == NULL || g_seat == NULL ||
        g_data_manager == NULL || (!dock && g_wm_base == NULL)) {
        fprintf(stderr, "DND FAIL: missing globals\n");
        return 1;
    }
    /* The seat capabilities arrive on the roundtrip above; the
     * pointer bind happens in the seat listener. Flush so the
     * get_data_device below runs after the seat is known. */
    wl_display_flush(g_display);
    g_data_device = wl_data_device_manager_get_data_device(g_data_manager, g_seat);
    if (g_data_device == NULL) {
        fprintf(stderr, "DND FAIL: get_data_device returned NULL\n");
        return 1;
    }
    wl_data_device_add_listener(g_data_device, &g_data_device_listener, NULL);

    if (dock) {
#ifdef HAVE_WLR_LAYER_SHELL
        return run_dock();
#else
        fprintf(stderr, "DND FAIL: dock needs HAVE_WLR_LAYER_SHELL\n");
        return 1;
#endif
    }
    return run_holder(color);
}
