// SPDX-License-Identifier: GPL-3.0-or-later
// tablet-client.c — the C13 tablet test client.
//
// Binds zwp_tablet_manager_v2 (v1), takes a tablet seat from the
// compositor's wl_seat, and logs what the compositor announces:
//
//   TABLET MANAGER version=N   the global is advertised (v1)
//   TABLET SEAT                get_tablet_seat succeeded
//   TABLET ADDED name=...      a tablet was announced on the seat
//   TOOL ADDED type=N          a tool was announced on the seat
//   PAD ADDED                  a pad was announced (never in v1:
//                              Smithay 0.7 has no pad objects)
//
// The client then stays alive dispatching events (so the compositor
// keeps its seat); the check script kills it. It never creates a
// surface and never sends input — there is no tablet device in the
// nested backend, so no tablet events can arrive; the check proves
// the advertisement + binding + seat half, and the routing half is
// proven by the unit tests in tablet.rs (see DESIGN.md).
//
// Usage: sevyn-tablet-client
// Logs go to stdout (line-buffered, use stdbuf or a file).

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>

#include "tablet-unstable-v2-client-protocol.h"

static struct wl_display *display = NULL;
static struct wl_registry *registry = NULL;
static struct wl_seat *seat = NULL;
static struct zwp_tablet_manager_v2 *tablet_manager = NULL;
static struct zwp_tablet_seat_v2 *tablet_seat = NULL;

static void tablet_handle_name(void *data, struct zwp_tablet_v2 *tablet,
                               const char *name) {
    (void)data;
    (void)tablet;
    printf("TABLET ADDED name=%s\n", name);
    fflush(stdout);
}

static void tablet_handle_id(void *data, struct zwp_tablet_v2 *tablet,
                             uint32_t vid, uint32_t pid) {
    (void)data;
    (void)tablet;
    (void)vid;
    (void)pid;
}

static void tablet_handle_path(void *data, struct zwp_tablet_v2 *tablet,
                               const char *path) {
    (void)data;
    (void)tablet;
    (void)path;
}

static void tablet_handle_done(void *data, struct zwp_tablet_v2 *tablet) {
    (void)data;
    (void)tablet;
}

static void tablet_handle_removed(void *data, struct zwp_tablet_v2 *tablet) {
    (void)data;
    (void)tablet;
    printf("TABLET REMOVED\n");
    fflush(stdout);
}

static const struct zwp_tablet_v2_listener tablet_listener = {
    .name = tablet_handle_name,
    .id = tablet_handle_id,
    .path = tablet_handle_path,
    .done = tablet_handle_done,
    .removed = tablet_handle_removed,
};

static void tool_handle_type(void *data, struct zwp_tablet_tool_v2 *tool,
                             uint32_t type) {
    (void)data;
    (void)tool;
    printf("TOOL ADDED type=%u\n", type);
    fflush(stdout);
}

static void tool_handle_hardware_serial(void *data,
                                        struct zwp_tablet_tool_v2 *tool,
                                        uint32_t hardware_serial_hi,
                                        uint32_t hardware_serial_lo) {
    (void)data;
    (void)tool;
    (void)hardware_serial_hi;
    (void)hardware_serial_lo;
}

static void tool_handle_hardware_id_wacom(void *data,
                                          struct zwp_tablet_tool_v2 *tool,
                                          uint32_t hardware_id_hi,
                                          uint32_t hardware_id_lo) {
    (void)data;
    (void)tool;
    (void)hardware_id_hi;
    (void)hardware_id_lo;
}

static void tool_handle_capability(void *data,
                                   struct zwp_tablet_tool_v2 *tool,
                                   uint32_t capability) {
    (void)data;
    (void)tool;
    (void)capability;
}

static void tool_handle_done(void *data, struct zwp_tablet_tool_v2 *tool) {
    (void)data;
    (void)tool;
}

static void tool_handle_removed(void *data, struct zwp_tablet_tool_v2 *tool) {
    (void)data;
    (void)tool;
    printf("TOOL REMOVED\n");
    fflush(stdout);
}

static void tool_handle_proximity_in(void *data,
                                     struct zwp_tablet_tool_v2 *tool,
                                     uint32_t serial,
                                     struct zwp_tablet_v2 *tablet,
                                     struct wl_surface *surface) {
    (void)data;
    (void)tool;
    (void)serial;
    (void)tablet;
    (void)surface;
}

static void tool_handle_proximity_out(void *data,
                                      struct zwp_tablet_tool_v2 *tool) {
    (void)data;
    (void)tool;
}

static void tool_handle_down(void *data, struct zwp_tablet_tool_v2 *tool,
                             uint32_t serial) {
    (void)data;
    (void)tool;
    (void)serial;
}

static void tool_handle_up(void *data, struct zwp_tablet_tool_v2 *tool) {
    (void)data;
    (void)tool;
}

static void tool_handle_motion(void *data, struct zwp_tablet_tool_v2 *tool,
                               wl_fixed_t x, wl_fixed_t y) {
    (void)data;
    (void)tool;
    (void)x;
    (void)y;
}

static void tool_handle_pressure(void *data, struct zwp_tablet_tool_v2 *tool,
                                 uint32_t pressure) {
    (void)data;
    (void)tool;
    (void)pressure;
}

static void tool_handle_distance(void *data, struct zwp_tablet_tool_v2 *tool,
                                 uint32_t distance) {
    (void)data;
    (void)tool;
    (void)distance;
}

static void tool_handle_tilt(void *data, struct zwp_tablet_tool_v2 *tool,
                             wl_fixed_t tilt_x, wl_fixed_t tilt_y) {
    (void)data;
    (void)tool;
    (void)tilt_x;
    (void)tilt_y;
}

static void tool_handle_rotation(void *data, struct zwp_tablet_tool_v2 *tool,
                                 wl_fixed_t degrees) {
    (void)data;
    (void)tool;
    (void)degrees;
}

static void tool_handle_slider(void *data, struct zwp_tablet_tool_v2 *tool,
                               int32_t position) {
    (void)data;
    (void)tool;
    (void)position;
}

static void tool_handle_wheel(void *data, struct zwp_tablet_tool_v2 *tool,
                              wl_fixed_t degrees, int32_t clicks) {
    (void)data;
    (void)tool;
    (void)degrees;
    (void)clicks;
}

static void tool_handle_button(void *data, struct zwp_tablet_tool_v2 *tool,
                               uint32_t serial, uint32_t button,
                               uint32_t state) {
    (void)data;
    (void)tool;
    (void)serial;
    (void)button;
    (void)state;
}

static void tool_handle_frame(void *data, struct zwp_tablet_tool_v2 *tool,
                              uint32_t time) {
    (void)data;
    (void)tool;
    (void)time;
}

static const struct zwp_tablet_tool_v2_listener tool_listener = {
    .type = tool_handle_type,
    .hardware_serial = tool_handle_hardware_serial,
    .hardware_id_wacom = tool_handle_hardware_id_wacom,
    .capability = tool_handle_capability,
    .done = tool_handle_done,
    .removed = tool_handle_removed,
    .proximity_in = tool_handle_proximity_in,
    .proximity_out = tool_handle_proximity_out,
    .down = tool_handle_down,
    .up = tool_handle_up,
    .motion = tool_handle_motion,
    .pressure = tool_handle_pressure,
    .distance = tool_handle_distance,
    .tilt = tool_handle_tilt,
    .rotation = tool_handle_rotation,
    .slider = tool_handle_slider,
    .wheel = tool_handle_wheel,
    .button = tool_handle_button,
    .frame = tool_handle_frame,
};

static void seat_handle_tablet_added(void *data,
                                     struct zwp_tablet_seat_v2 *seat_v2,
                                     struct zwp_tablet_v2 *tablet) {
    (void)data;
    (void)seat_v2;
    zwp_tablet_v2_add_listener(tablet, &tablet_listener, NULL);
}

static void seat_handle_tool_added(void *data,
                                   struct zwp_tablet_seat_v2 *seat_v2,
                                   struct zwp_tablet_tool_v2 *tool) {
    (void)data;
    (void)seat_v2;
    zwp_tablet_tool_v2_add_listener(tool, &tool_listener, NULL);
}

static void seat_handle_pad_added(void *data,
                                  struct zwp_tablet_seat_v2 *seat_v2,
                                  struct zwp_tablet_pad_v2 *pad) {
    (void)data;
    (void)seat_v2;
    (void)pad;
    printf("PAD ADDED\n");
    fflush(stdout);
}

static const struct zwp_tablet_seat_v2_listener seat_listener = {
    .tablet_added = seat_handle_tablet_added,
    .tool_added = seat_handle_tool_added,
    .pad_added = seat_handle_pad_added,
};

static void registry_handle_global(void *data, struct wl_registry *reg,
                                   uint32_t name, const char *interface,
                                   uint32_t version) {
    (void)data;
    if (strcmp(interface, wl_seat_interface.name) == 0) {
        seat = wl_registry_bind(reg, name, &wl_seat_interface, 1);
    } else if (strcmp(interface, zwp_tablet_manager_v2_interface.name) == 0) {
        uint32_t bind_version = version < 1 ? version : 1;
        tablet_manager = wl_registry_bind(
            reg, name, &zwp_tablet_manager_v2_interface, bind_version);
        printf("TABLET MANAGER version=%u\n", bind_version);
        fflush(stdout);
    }
}

static void registry_handle_global_remove(void *data,
                                          struct wl_registry *reg,
                                          uint32_t name) {
    (void)data;
    (void)reg;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_handle_global,
    .global_remove = registry_handle_global_remove,
};

int main(void) {
    display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "tablet-client: wl_display_connect failed\n");
        return 1;
    }
    registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    if (wl_display_roundtrip(display) < 0) {
        fprintf(stderr, "tablet-client: first roundtrip failed\n");
        return 1;
    }
    if (!tablet_manager) {
        fprintf(stderr, "tablet-client: no zwp_tablet_manager_v2 global\n");
        return 1;
    }
    if (!seat) {
        fprintf(stderr, "tablet-client: no wl_seat global\n");
        return 1;
    }
    tablet_seat = zwp_tablet_manager_v2_get_tablet_seat(tablet_manager, seat);
    zwp_tablet_seat_v2_add_listener(tablet_seat, &seat_listener, NULL);
    printf("TABLET SEAT\n");
    fflush(stdout);
    if (wl_display_roundtrip(display) < 0) {
        fprintf(stderr, "tablet-client: second roundtrip failed\n");
        return 1;
    }
    printf("TABLET READY\n");
    fflush(stdout);
    // Stay alive dispatching: the compositor keeps this client's seat
    // while it is connected, and the check script kills us.
    for (;;) {
        if (wl_display_dispatch(display) < 0)
            break;
    }
    return 0;
}
