// SPDX-License-Identifier: GPL-3.0-or-later
// color-client.c — the C17 HDR / color-management test client.
//
// A solid toplevel (640x480) that drives the wp-color-management-v1
// (parametric) + wp-color-representation-v1 protocols against the
// nested compositor and logs what the compositor advertises and
// returns, so the check can prove the wiring without an HDR display:
//
//   COLOR READY pid=<pid>               (after the first configure)
//   COLOR MANAGER TF <name>             (each supported transfer function)
//   COLOR MANAGER PRIMARIES <name>      (each supported primaries)
//   COLOR MANAGER FEATURE <name>        (each supported feature)
//   COLOR MANAGER INTENT <name>         (each supported render intent)
//   COLOR MANAGER DONE                  (the manager's done event)
//   COLOR REPRESENTATION DONE           (the representation manager's done)
//   COLOR DESCRIPTION READY             (the PQ/BT.2020 description is ready)
//   COLOR DESCRIPTION SET               (set_image_description sent)
//   COLOR PREFERRED TF <name>           (the feedback's preferred description)
//   COLOR PREFERRED PRIMARIES <name>
//   COLOR REPRESENTATION SET            (alpha mode + coefficients sent)
//   COLOR ICC READY                     (an ICC matrix/TRC description is ready)
//
// The buffer is solid white (XRGB 0xffffffff): on an SDR output the
// tone-map path converts the PQ surface down, so the compositor
// keeps presenting — the check proves that with a capture after
// the client maps. The HDR signalling itself (PQ on the wire) is
// a GF65 proof, owed after merge.
//
// Usage:
//   sevyn-color-client
// Logs go to stdout (line-buffered).

#define _GNU_SOURCE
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

#include "wp-color-management-v1-client-protocol.h"
#include "wp-color-representation-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

static struct wl_display *g_display = NULL;
static struct wl_registry *g_registry = NULL;
static struct wl_compositor *g_compositor = NULL;
static struct wl_shm *g_shm = NULL;
static struct xdg_wm_base *g_wm_base = NULL;
static struct wl_surface *g_surface = NULL;
static struct xdg_surface *g_xdg_surface = NULL;
static struct xdg_toplevel *g_toplevel = NULL;
static struct wp_color_manager_v1 *g_color_manager = NULL;
static struct wp_color_representation_manager_v1 *g_repr_manager = NULL;
static struct wp_color_management_surface_v1 *g_color_surface = NULL;
static struct wp_color_management_surface_feedback_v1 *g_feedback = NULL;
static struct wp_image_description_v1 *g_description = NULL;
static struct wp_image_description_v1 *g_preferred = NULL;
static struct wp_image_description_info_v1 *g_description_info = NULL;
static struct wp_image_description_info_v1 *g_preferred_info = NULL;
static bool g_description_ready = false;
static bool g_preferred_ready = false;
static bool g_configured = false;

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
    char template[] = "/tmp/sevyn-color-shm-XXXXXX";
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
    /* Solid white (XRGB 0xffffffff): the brightest SDR white — a PQ
     * surface carrying it exercises the tone-map path on an SDR
     * output (the compositor must keep presenting, not crash). */
    uint32_t *pixels = data;
    for (int32_t i = 0; i < w * h; i++)
        pixels[i] = 0xffffffff;
    munmap(data, size);
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, size);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(
        pool, 0, w, h, w * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    return buffer;
}

/* --- image description info -------------------------------------------- */
/* The info object carries the description's parameters back to the
 * client; log the transfer function and primaries so the check can
 * prove the compositor parsed the creator params (PQ + BT.2020). */
static void info_tf_named(void *data, struct wp_image_description_info_v1 *info,
                          uint32_t tf) {
    (void)data;
    (void)info;
    const char *name = "?";
    switch (tf) {
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_SRGB: name = "srgb"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_ST2084_PQ: name = "st2084_pq"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_HLG: name = "hlg"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_EXT_LINEAR: name = "ext_linear"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_BT1886: name = "bt1886"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_GAMMA22: name = "gamma22"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_GAMMA28: name = "gamma28"; break;
    default: break;
    }
    if (info == g_preferred_info)
        log_line("COLOR PREFERRED TF %s", name);
    else
        log_line("COLOR DESCRIPTION TF %s", name);
}

static void info_primaries_named(void *data, struct wp_image_description_info_v1 *info,
                                 uint32_t primaries) {
    (void)data;
    (void)info;
    const char *name = "?";
    switch (primaries) {
    case WP_COLOR_MANAGER_V1_PRIMARIES_SRGB: name = "srgb"; break;
    case WP_COLOR_MANAGER_V1_PRIMARIES_BT2020: name = "bt2020"; break;
    case WP_COLOR_MANAGER_V1_PRIMARIES_DCI_P3: name = "dci_p3"; break;
    case WP_COLOR_MANAGER_V1_PRIMARIES_DISPLAY_P3: name = "display_p3"; break;
    default: break;
    }
    if (info == g_preferred_info)
        log_line("COLOR PREFERRED PRIMARIES %s", name);
    else
        log_line("COLOR DESCRIPTION PRIMARIES %s", name);
}

static void info_primaries(void *data, struct wp_image_description_info_v1 *info,
                           int32_t r_x, int32_t r_y, int32_t g_x, int32_t g_y,
                           int32_t b_x, int32_t b_y, int32_t w_x, int32_t w_y) {
    (void)data; (void)info; (void)r_x; (void)r_y; (void)g_x; (void)g_y;
    (void)b_x; (void)b_y; (void)w_x; (void)w_y;
}

static void info_luminances(void *data, struct wp_image_description_info_v1 *info,
                            uint32_t min_lum, uint32_t max_lum, uint32_t ref_lum) {
    (void)data; (void)info; (void)min_lum; (void)max_lum; (void)ref_lum;
}

static void info_target_primaries(void *data, struct wp_image_description_info_v1 *info,
                                  int32_t r_x, int32_t r_y, int32_t g_x, int32_t g_y,
                                  int32_t b_x, int32_t b_y, int32_t w_x, int32_t w_y) {
    (void)data; (void)info; (void)r_x; (void)r_y; (void)g_x; (void)g_y;
    (void)b_x; (void)b_y; (void)w_x; (void)w_y;
}

static void info_target_luminance(void *data, struct wp_image_description_info_v1 *info,
                                  uint32_t min_lum, uint32_t max_lum) {
    (void)data; (void)info; (void)min_lum; (void)max_lum;
}

static void info_target_max_cll(void *data, struct wp_image_description_info_v1 *info,
                                uint32_t max_cll) {
    (void)data; (void)info; (void)max_cll;
}

static void info_target_max_fall(void *data, struct wp_image_description_info_v1 *info,
                                 uint32_t max_fall) {
    (void)data; (void)info; (void)max_fall;
}

static void info_done(void *data, struct wp_image_description_info_v1 *info) {
    (void)data;
    (void)info;
}

static const struct wp_image_description_info_v1_listener g_info_listener = {
    .tf_named = info_tf_named,
    .primaries_named = info_primaries_named,
    .primaries = info_primaries,
    .luminances = info_luminances,
    .target_primaries = info_target_primaries,
    .target_luminance = info_target_luminance,
    .target_max_cll = info_target_max_cll,
    .target_max_fall = info_target_max_fall,
    .done = info_done,
};

/* --- image description --------------------------------------------------- */
/* A description is ready; ask for its parameters back via
 * get_information so the info handlers can log the TF/primaries. */
static void description_is_ready(struct wp_image_description_v1 *desc) {
    struct wp_image_description_info_v1 *info =
        wp_image_description_v1_get_information(desc);
    if (info) {
        wp_image_description_info_v1_add_listener(info, &g_info_listener, NULL);
        if (desc == g_description)
            g_description_info = info;
        else if (desc == g_preferred)
            g_preferred_info = info;
    }
    if (desc == g_description) {
        g_description_ready = true;
        log_line("COLOR DESCRIPTION READY");
    } else if (desc == g_preferred) {
        g_preferred_ready = true;
        log_line("COLOR PREFERRED READY");
    }
}

static void description_ready(void *data, struct wp_image_description_v1 *desc,
                              uint32_t identity) {
    (void)data;
    (void)identity;
    description_is_ready(desc);
}

static void description_ready2(void *data, struct wp_image_description_v1 *desc,
                               uint32_t identity_hi, uint32_t identity_lo) {
    (void)data;
    (void)identity_hi;
    (void)identity_lo;
    description_is_ready(desc);
}

static void description_failed(void *data, struct wp_image_description_v1 *desc,
                               uint32_t cause, const char *msg) {
    (void)data;
    (void)cause;
    log_line("COLOR DESCRIPTION FAILED %s", msg ? msg : "?");
    (void)desc;
}

static const struct wp_image_description_v1_listener g_description_listener = {
    .ready = description_ready,
    .failed = description_failed,
    .ready2 = description_ready2,
};

/* --- color management surface feedback ----------------------------------- */
static void feedback_preferred_changed(void *data,
                                       struct wp_color_management_surface_feedback_v1 *feedback,
                                       uint32_t identity) {
    (void)data;
    (void)feedback;
    log_line("COLOR PREFERRED CHANGED identity=%u", identity);
}

static const struct wp_color_management_surface_feedback_v1_listener g_feedback_listener = {
    .preferred_changed = feedback_preferred_changed,
};

/* --- color manager ------------------------------------------------------- */
static void manager_supported_intent(void *data, struct wp_color_manager_v1 *manager,
                                     uint32_t intent) {
    (void)data;
    (void)manager;
    const char *name = "?";
    switch (intent) {
    case WP_COLOR_MANAGER_V1_RENDER_INTENT_PERCEPTUAL: name = "perceptual"; break;
    case WP_COLOR_MANAGER_V1_RENDER_INTENT_RELATIVE: name = "relative"; break;
    case WP_COLOR_MANAGER_V1_RENDER_INTENT_SATURATION: name = "saturation"; break;
    case WP_COLOR_MANAGER_V1_RENDER_INTENT_ABSOLUTE: name = "absolute"; break;
    default: break;
    }
    log_line("COLOR MANAGER INTENT %s", name);
}

static void manager_supported_feature(void *data, struct wp_color_manager_v1 *manager,
                                      uint32_t feature) {
    (void)data;
    (void)manager;
    const char *name = "?";
    switch (feature) {
    case WP_COLOR_MANAGER_V1_FEATURE_ICC_V2_V4: name = "icc_v2_v4"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_PARAMETRIC: name = "parametric"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_SET_PRIMARIES: name = "set_primaries"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_SET_TF_POWER: name = "set_tf_power"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_SET_LUMINANCES: name = "set_luminances"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_WINDOWS_SCRGB: name = "windows_scrgb"; break;
    case WP_COLOR_MANAGER_V1_FEATURE_WINDOWS_BT2100: name = "windows_bt2100"; break;
    default: break;
    }
    log_line("COLOR MANAGER FEATURE %s", name);
}

static void manager_supported_tf_named(void *data, struct wp_color_manager_v1 *manager,
                                       uint32_t tf) {
    (void)data;
    (void)manager;
    const char *name = "?";
    switch (tf) {
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_SRGB: name = "srgb"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_ST2084_PQ: name = "st2084_pq"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_HLG: name = "hlg"; break;
    case WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_EXT_LINEAR: name = "ext_linear"; break;
    default: break;
    }
    log_line("COLOR MANAGER TF %s", name);
}

static void manager_supported_primaries_named(void *data, struct wp_color_manager_v1 *manager,
                                              uint32_t primaries) {
    (void)data;
    (void)manager;
    const char *name = "?";
    switch (primaries) {
    case WP_COLOR_MANAGER_V1_PRIMARIES_SRGB: name = "srgb"; break;
    case WP_COLOR_MANAGER_V1_PRIMARIES_BT2020: name = "bt2020"; break;
    case WP_COLOR_MANAGER_V1_PRIMARIES_DCI_P3: name = "dci_p3"; break;
    default: break;
    }
    log_line("COLOR MANAGER PRIMARIES %s", name);
}

static void manager_done(void *data, struct wp_color_manager_v1 *manager) {
    (void)data;
    (void)manager;
    log_line("COLOR MANAGER DONE");
}

static const struct wp_color_manager_v1_listener g_manager_listener = {
    .supported_intent = manager_supported_intent,
    .supported_feature = manager_supported_feature,
    .supported_tf_named = manager_supported_tf_named,
    .supported_primaries_named = manager_supported_primaries_named,
    .done = manager_done,
};

/* --- color representation manager ---------------------------------------- */
static void repr_coefficients(void *data,
                              struct wp_color_representation_manager_v1 *manager,
                              uint32_t code_point) {
    (void)data;
    (void)manager;
    log_line("COLOR REPRESENTATION COEFFICIENTS %u", code_point);
}

static void repr_chroma_location(void *data,
                                 struct wp_color_representation_manager_v1 *manager,
                                 uint32_t code_point) {
    (void)data;
    (void)manager;
    log_line("COLOR REPRESENTATION CHROMA %u", code_point);
}

static const struct wp_color_representation_manager_v1_listener g_repr_listener = {
    .coefficients = repr_coefficients,
    .chroma_location = repr_chroma_location,
};

/* --- xdg-shell ----------------------------------------------------------- */
static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}

static const struct xdg_wm_base_listener g_wm_base_listener = {
    .ping = wm_base_ping,
};

/* --- ICC description ----------------------------------------------------- */
/* A minimal sRGB matrix/TRC ICC v4 profile, built in memory: header
 * + rXYZ/gXYZ/bXYZ/wtpt/rTRC tags (gamma 2.2). Proves the
 * create_icc_creator path end to end. */
static void put_u32(unsigned char *buf, size_t at, uint32_t v) {
    buf[at] = (v >> 24) & 0xff;
    buf[at + 1] = (v >> 16) & 0xff;
    buf[at + 2] = (v >> 8) & 0xff;
    buf[at + 3] = v & 0xff;
}

static void put_xyz(unsigned char *buf, size_t at, double x, double y, double z) {
    memcpy(buf + at, "XYZ ", 4);
    put_u32(buf, at + 8, (uint32_t)(x * 65536.0));
    put_u32(buf, at + 12, (uint32_t)(y * 65536.0));
    put_u32(buf, at + 16, (uint32_t)(z * 65536.0));
}

static int build_icc_profile(unsigned char *buf, size_t cap) {
    /* 5 tags: 4 XYZ (20 bytes each) + curv gamma (14 -> padded 16). */
    const size_t total = 128 + 4 + 5 * 12 + 4 * 20 + 16;
    if (cap < total)
        return -1;
    memset(buf, 0, total);
    put_u32(buf, 0, (uint32_t)total);
    buf[8] = 4; /* version 4.x */
    memcpy(buf + 12, "mntr", 4);
    memcpy(buf + 16, "RGB ", 4);
    memcpy(buf + 20, "XYZ ", 4);
    memcpy(buf + 36, "acsp", 4);
    put_u32(buf, 128, 5);
    static const char *sigs[5] = {"rXYZ", "gXYZ", "bXYZ", "wtpt", "rTRC"};
    size_t offset = 128 + 4 + 5 * 12;
    for (int i = 0; i < 5; i++) {
        size_t entry = 132 + (size_t)i * 12;
        memcpy(buf + entry, sigs[i], 4);
        put_u32(buf, entry + 4, (uint32_t)offset);
        put_u32(buf, entry + 8, i < 4 ? 20 : 14);
        offset += i < 4 ? 20 : 16;
    }
    size_t at = 128 + 4 + 5 * 12;
    put_xyz(buf, at, 0.4124, 0.2126, 0.0193);
    put_xyz(buf, at + 20, 0.3576, 0.7152, 0.1192);
    put_xyz(buf, at + 40, 0.1805, 0.0722, 0.9505);
    put_xyz(buf, at + 60, 0.9505, 1.0, 1.0890);
    memcpy(buf + at + 80, "curv", 4);
    put_u32(buf, at + 88, 1);
    buf[at + 92] = 0x02; /* gamma 2.2 as u8Fixed8: 0x0233 */
    buf[at + 93] = 0x33;
    return (int)total;
}

static void icc_ready(void *data, struct wp_image_description_v1 *desc, uint32_t identity) {
    (void)data;
    (void)desc;
    (void)identity;
    log_line("COLOR ICC READY");
}

static void icc_ready2(void *data, struct wp_image_description_v1 *desc, uint32_t hi,
                       uint32_t lo) {
    (void)data;
    (void)desc;
    (void)hi;
    (void)lo;
    log_line("COLOR ICC READY");
}

static void icc_failed(void *data, struct wp_image_description_v1 *desc, uint32_t cause,
                       const char *msg) {
    (void)data;
    (void)desc;
    (void)cause;
    log_line("COLOR ICC FAILED %s", msg ? msg : "?");
}

static const struct wp_image_description_v1_listener g_icc_listener = {
    .ready = icc_ready,
    .failed = icc_failed,
    .ready2 = icc_ready2,
};

static void setup_icc(void) {
    unsigned char profile[512];
    int len = build_icc_profile(profile, sizeof(profile));
    if (len < 0)
        return;
    int fd = memfd_create("sevyn-icc", 0);
    if (fd < 0)
        return;
    if (write(fd, profile, (size_t)len) != len) {
        close(fd);
        return;
    }
    struct wp_image_description_creator_icc_v1 *creator =
        wp_color_manager_v1_create_icc_creator(g_color_manager);
    wp_image_description_creator_icc_v1_set_icc_file(creator, fd, 0, (uint32_t)len);
    struct wp_image_description_v1 *desc =
        wp_image_description_creator_icc_v1_create(creator);
    wp_image_description_v1_add_listener(desc, &g_icc_listener, NULL);
    close(fd);
}

/* Drive the color setup once the surface is configured (the surface
 * exists by then, and the compositor has a toplevel to attach the
 * description to). Runs once. */
static void setup_color(void) {
    if (!g_color_manager || !g_repr_manager)
        return;
    /* The color-management surface for our toplevel. */
    g_color_surface = wp_color_manager_v1_get_surface(g_color_manager, g_surface);
    g_feedback = wp_color_manager_v1_get_surface_feedback(g_color_manager, g_surface);
    wp_color_management_surface_feedback_v1_add_listener(
        g_feedback, &g_feedback_listener, NULL);
    /* A PQ / BT.2020 description via creator params. */
    struct wp_image_description_creator_params_v1 *params =
        wp_color_manager_v1_create_parametric_creator(g_color_manager);
    wp_image_description_creator_params_v1_set_tf_named(
        params, WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_ST2084_PQ);
    wp_image_description_creator_params_v1_set_primaries_named(
        params, WP_COLOR_MANAGER_V1_PRIMARIES_BT2020);
    g_description = wp_image_description_creator_params_v1_create(params);
    wp_image_description_v1_add_listener(g_description, &g_description_listener, NULL);
    /* The representation: premultiplied electrical alpha, BT.709
     * coefficients, type-2 chroma — the compositor records them. */
    struct wp_color_representation_v1 *repr =
        wp_color_representation_manager_v1_create(g_repr_manager, g_surface);
    wp_color_representation_v1_set_alpha_mode(
        repr, WP_COLOR_REPRESENTATION_V1_ALPHA_MODE_PREMULTIPLIED_ELECTRICAL);
    wp_color_representation_v1_set_coefficients(repr, 1);
    wp_color_representation_v1_set_chroma_location(repr, 2);
    log_line("COLOR REPRESENTATION SET");
    setup_icc();
}

static void xdg_surface_configure(void *data, struct xdg_surface *xdg_surface,
                                  uint32_t serial) {
    (void)data;
    xdg_surface_ack_configure(xdg_surface, serial);
    struct wl_buffer *buffer = create_buffer(640, 480);
    if (buffer) {
        wl_surface_attach(g_surface, buffer, 0, 0);
        wl_surface_commit(g_surface);
    }
    if (!g_configured) {
        g_configured = true;
        log_line("COLOR READY pid=%d", getpid());
        setup_color();
    }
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
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        g_compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 1);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        g_wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(g_wm_base, &g_wm_base_listener, NULL);
    } else if (strcmp(interface, wp_color_manager_v1_interface.name) == 0) {
        uint32_t v = version < 3 ? version : 3;
        g_color_manager = wl_registry_bind(registry, name, &wp_color_manager_v1_interface, v);
        wp_color_manager_v1_add_listener(g_color_manager, &g_manager_listener, NULL);
    } else if (strcmp(interface, wp_color_representation_manager_v1_interface.name) == 0) {
        g_repr_manager = wl_registry_bind(
            registry, name, &wp_color_representation_manager_v1_interface, 1);
        wp_color_representation_manager_v1_add_listener(
            g_repr_manager, &g_repr_listener, NULL);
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
    g_display = wl_display_connect(NULL);
    if (!g_display) {
        fprintf(stderr, "color-client: wl_display_connect failed\n");
        return 1;
    }
    g_registry = wl_display_get_registry(g_display);
    wl_registry_add_listener(g_registry, &g_registry_listener, NULL);
    if (wl_display_roundtrip(g_display) < 0) {
        fprintf(stderr, "color-client: first roundtrip failed\n");
        return 1;
    }
    if (!g_compositor || !g_shm || !g_wm_base) {
        fprintf(stderr, "color-client: missing globals\n");
        return 1;
    }
    if (!g_color_manager) {
        fprintf(stderr, "color-client: wp_color_manager_v1 not advertised\n");
        return 1;
    }
    if (!g_repr_manager) {
        fprintf(stderr, "color-client: wp_color_representation_manager_v1 not advertised\n");
        return 1;
    }
    g_surface = wl_compositor_create_surface(g_compositor);
    g_xdg_surface = xdg_wm_base_get_xdg_surface(g_wm_base, g_surface);
    xdg_surface_add_listener(g_xdg_surface, &g_xdg_surface_listener, NULL);
    g_toplevel = xdg_surface_get_toplevel(g_xdg_surface);
    xdg_toplevel_add_listener(g_toplevel, &g_toplevel_listener, NULL);
    xdg_toplevel_set_app_id(g_toplevel, "sevyn.color-test");
    xdg_toplevel_set_title(g_toplevel, "Color Test");
    wl_surface_commit(g_surface);
    /* Drive the protocol until the description is ready and set, then
     * ask the feedback for the preferred description and keep the
     * event loop running so the compositor can present frames. */
    int rounds = 0;
    while (rounds < 50 && !g_description_ready) {
        if (wl_display_dispatch(g_display) < 0)
            break;
        rounds++;
    }
    if (g_description_ready && g_color_surface) {
        wp_color_management_surface_v1_set_image_description(
            g_color_surface, g_description,
            WP_COLOR_MANAGER_V1_RENDER_INTENT_PERCEPTUAL);
        wl_surface_commit(g_surface);
        log_line("COLOR DESCRIPTION SET");
    }
    if (g_feedback) {
        g_preferred = wp_color_management_surface_feedback_v1_get_preferred(g_feedback);
        wp_image_description_v1_add_listener(g_preferred, &g_description_listener, NULL);
    }
    for (;;) {
        if (wl_display_dispatch(g_display) < 0)
            break;
    }
    return 0;
}
