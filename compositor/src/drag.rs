// SPDX-License-Identifier: GPL-3.0-or-later
//! Drag-and-drop policy (Phase C11 — see `DESIGN.md` in the C11 work
//! dir, and SCOPE.md's C11 row).
//!
//! Smithay's `wl_data_device` mechanics already route the protocol:
//! on `start_drag` the `DnDGrab` sends `enter` / `motion` / `leave` /
//! `drop` to the surface under the pointer, negotiates the offer
//! (`accept` + `set_actions` → `validated`), and calls
//! `ClientDndGrabHandler::started` / `dropped`. What was missing —
//! the empty trait stubs that lived in `clipboard.rs` — is
//! everything the compositor itself must do:
//!
//! * Track the drag: the source's MIME types, the icon surface, the
//!   current drop target, the drag position.
//! * Render the drag icon at the pointer (Smithay never draws it).
//! * Highlight the drop target, so the user sees where the drop
//!   will land even before the app reacts.
//! * Enforce the eligibility policy: only a real client surface —
//!   a toplevel window (including an adopted Chromium surface) or a
//!   layer surface (the dock, the desktop, Files) — may receive a
//!   drop. The lock surface, frame zones, the menu, and empty space
//!   are refused (see `drag_target_for_hit`).
//! * Markers: `DRAG STARTED` / `DRAG TARGET` / `DRAG DROPPED`.
//!
//! Two things are deliberately NOT here. Server-initiated drags
//! (`start_dnd` — the compositor dragging an item OUT, e.g. the
//! Shell dragging from the dock) stay on the empty defaults: they
//! need a bridge op to start a server drag plus the `send` data
//! path, and no Shell caller exists yet. And there is no bridge op
//! for a drag in flight: the Shell learns about a drag the same way
//! every client does, from the data-device events on its own
//! surfaces.

use std::collections::HashMap;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
                Element, Kind,
            },
            gles::GlesRenderer,
        },
    },
    desktop::layer_map_for_output,
    reexports::wayland_server::{
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
        Resource,
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::selection::data_device::{
        with_source_metadata, ClientDndGrabHandler, ServerDndGrabHandler,
    },
};

use crate::{
    display::raster_scale,
    frame::rounded_rect_cov,
    input::{Hit, HitTarget},
    marker,
    server::GenesisState,
};

/// The drop highlight's color: the default accent violet, the same
/// as the snap preview (`tiling.rs`) — both are "drop here"
/// affordances, so they share the color.
pub const DROP_HIGHLIGHT_COLOR: [u8; 3] = [0x5B, 0x5B, 0xD6];
/// The highlight border's width, in logical pixels.
pub const DROP_HIGHLIGHT_BORDER: i32 = 3;
/// The highlight fill's alpha (0..255): faint, so the target's
/// content stays readable under it. The border is fully opaque, so
/// the check can assert the exact color.
pub const DROP_HIGHLIGHT_FILL_ALPHA: u8 = 20;
/// The highlight's corner radius, in logical pixels (the SevynOS
/// window radius, like the snap preview).
pub const DROP_HIGHLIGHT_RADIUS: f32 = 10.0;

/// The live drag, if any.
#[derive(Debug)]
pub struct Drag {
    /// The drag icon surface, if the client provided one. Drawn with
    /// its top-left at the drag position (see `insert_drag_elements`).
    pub icon: Option<WlSurface>,
    /// The current drop target, if the pointer is over an eligible
    /// one (see `drag_target_for_hit`).
    pub target: Option<DragTarget>,
    /// The drag position in global compositor space: the pointer
    /// location for a pointer drag, the touch location for a touch
    /// drag. Updated on every motion while a drag is active, so the
    /// icon tracks the input.
    pub position: Point<f64, Logical>,
}

/// One eligible drop target: the leaf surface that will receive the
/// drop, and its rect in global compositor space (the frame rect for
/// a window, the layer geometry for a layer, the adopted rect for a
/// Chromium surface) — what the highlight outlines.
#[derive(Debug, Clone)]
pub struct DragTarget {
    pub surface: WlSurface,
    pub rect: Rectangle<i32, Logical>,
    /// The registry id of the target window, if it has one (for the
    /// `DRAG TARGET` marker).
    pub id: Option<u64>,
    /// The layer namespace, if the target is a layer surface (for
    /// the marker).
    pub layer: Option<String>,
}

/// The drag state: the live drag (at most one — one seat), plus the
/// rasterized highlight buffers, keyed by (w, h, raster) like the
/// snap preview's cache (see `insert_drag_elements`).
#[derive(Debug, Default)]
pub struct DragState {
    pub active: Option<Drag>,
    highlight_buffers: HashMap<(i32, i32, i32), MemoryRenderBuffer>,
}

/// Whether two targets are the same drop (surface + rect): the
/// `DRAG TARGET` marker fires only on a change.
fn target_changed(a: &Option<DragTarget>, b: &Option<DragTarget>) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(x), Some(y)) => x.surface.id() != y.surface.id() || x.rect != y.rect,
        _ => true,
    }
}

impl DragTarget {
    /// The marker label for a target: the registry id, the layer
    /// namespace, or `(none)` for no target.
    fn label(target: &Option<DragTarget>) -> String {
        match target {
            Some(target) => target
                .id
                .map(|id| id.to_string())
                .or_else(|| {
                    target
                        .layer
                        .as_ref()
                        .map(|namespace| format!("layer={namespace}"))
                })
                .unwrap_or_else(|| "surface".to_string()),
            None => "(none)".to_string(),
        }
    }
}

impl GenesisState {
    /// Start tracking a client-initiated drag (from
    /// `ClientDndGrabHandler::started`): record the offered MIME
    /// types and the icon, clear the target, position the drag at
    /// the current pointer location. The origin surface is not
    /// available in Smithay's callback signature, so the marker
    /// names the MIME types, not the app.
    pub(crate) fn drag_start(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>) {
        let mime_types = source
            .as_ref()
            .and_then(|source| with_source_metadata(source, |meta| meta.mime_types.clone()).ok())
            .unwrap_or_default();
        let has_icon = icon.is_some();
        self.drag.active = Some(Drag {
            icon,
            target: None,
            position: self.pointer_location,
        });
        marker!(
            "DRAG STARTED mime={} icon={}",
            if mime_types.is_empty() {
                "(none)".to_string()
            } else {
                mime_types.join(",")
            },
            if has_icon { "yes" } else { "no" }
        );
        self.needs_redraw = true;
    }

    /// Finish the active drag (from `ClientDndGrabHandler::dropped`):
    /// marker the outcome and clear the state. `dropped` fires on
    /// EVERY grab teardown (Smithay's `PointerGrab::unset` calls
    /// `drop`), so a cancelled drag, a killed source client, or a
    /// lock mid-drag can never leave a stuck icon or highlight.
    /// The label is the tracked target (what the highlight showed
    /// on the last motion) — the callback's surface is the same
    /// surface the grab reported, and the tracked target is the one
    /// with the id / layer name attached.
    pub(crate) fn drag_finish(&mut self, _target: Option<WlSurface>, validated: bool) {
        let Some(drag) = self.drag.active.take() else {
            return;
        };
        let label = DragTarget::label(&drag.target);
        marker!("DRAG DROPPED target={label} validated={validated}");
        self.needs_redraw = true;
    }

    /// Recompute the drop target from the current hit (called from
    /// the pointer / touch motion routers while a drag is active):
    /// the highlight follows the pointer, and a change markers
    /// `DRAG TARGET`. The drag position is set by the caller (the
    /// routers own the location).
    pub(crate) fn drag_update_target(&mut self, hit: &Option<Hit>) {
        if self.drag.active.is_none() {
            return;
        }
        let new_target = self.drag_target_for_hit(hit);
        let label = {
            let drag = self.drag.active.as_mut().expect("drag active");
            if target_changed(&drag.target, &new_target) {
                drag.target = new_target;
                Some(DragTarget::label(&drag.target))
            } else {
                None
            }
        };
        if let Some(label) = label {
            marker!("DRAG TARGET surface={label}");
            self.needs_redraw = true;
        }
    }

    /// Whether the hit is an eligible drop target: the focus filter
    /// for the motion routers. While a drag is active, the focus
    /// handed to `pointer.motion` / `touch.motion` is `None` when
    /// this is false — so the `DnDGrab` never sends `enter` to a
    /// refused surface (it sends `leave` to the previous target
    /// instead). The POINTER FOCUS marker still reports the real
    /// hit; only the grab's focus is filtered.
    pub(crate) fn drag_focus_eligible(&self, hit: &Option<Hit>) -> bool {
        self.drag_target_for_hit(hit).is_some()
    }

    /// Whether the DRM cursor must be hidden this frame: while a
    /// drag WITH an icon is active, the icon replaces the cursor
    /// (as in Weston). A drag with no icon keeps the normal cursor —
    /// the only pointer feedback left. The nested backend never
    /// draws a cursor (the parent compositor does), so this gate
    /// only matters on DRM (see `render.rs`).
    pub(crate) fn drag_hides_cursor(&self) -> bool {
        self.drag
            .active
            .as_ref()
            .is_some_and(|drag| drag.icon.is_some())
    }

    /// The drop target for a hit, if the hit is an eligible surface:
    /// a toplevel window (its frame rect), an adopted Chromium
    /// surface (its adopted rect — the Chromium window is not in the
    /// `Space`, so it has no frame rect), or a layer surface (its
    /// arranged geometry). `None` for the lock surface (drops are
    /// never delivered while locked), frame hits (compositor chrome,
    /// no surface to `enter`), menu hits, and empty space.
    fn drag_target_for_hit(&self, hit: &Option<Hit>) -> Option<DragTarget> {
        let Some(Hit::Surface(target, surface, _origin)) = hit else {
            return None;
        };
        match target {
            HitTarget::Window(window) => {
                let id = self
                    .registry
                    .records()
                    .iter()
                    .find(|record| record.window == *window)
                    .map(|record| record.id);
                // Adopted Chromium: the hit window IS the Chromium
                // window; its rect is the adopted content rect.
                if let Some(adoption) = self.adoption_for_chromium_window(window) {
                    let rect = self.adopted_global_rect(&adoption)?;
                    return Some(DragTarget {
                        surface: surface.clone(),
                        rect,
                        id,
                        layer: None,
                    });
                }
                let rect = self.frame_rect(window)?;
                Some(DragTarget {
                    surface: surface.clone(),
                    rect,
                    id,
                    layer: None,
                })
            }
            HitTarget::Layer(layer) => {
                let geometry = layer_map_for_output(&self.output).layer_geometry(layer)?;
                Some(DragTarget {
                    surface: surface.clone(),
                    rect: geometry,
                    id: None,
                    layer: Some(layer.namespace().to_string()),
                })
            }
            HitTarget::Lock(_) => None,
        }
    }
}

/// Blend `color` over the pixel at (x, y) at coverage `a` (0..1),
/// leaving the alpha channel untouched. Pixels are [B, G, R, A];
/// `color` is [R, G, B]. Mirrors `tiling::blend_pixel`.
fn blend_pixel(pixels: &mut [u8], buf_w: i32, buf_h: i32, x: i32, y: i32, color: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= buf_w || y >= buf_h || a <= 0.0 {
        return;
    }
    let off = ((y * buf_w + x) * 4) as usize;
    pixels[off] = crate::text::blend_channel(color[2], a, pixels[off]);
    pixels[off + 1] = crate::text::blend_channel(color[1], a, pixels[off + 1]);
    pixels[off + 2] = crate::text::blend_channel(color[0], a, pixels[off + 2]);
}

/// Rasterize the drop highlight into `[B, G, R, A]` buffer pixels
/// (the `frame.rs` convention), at `raster`, for a rect of `size`:
/// a rounded-rect border (`DROP_HIGHLIGHT_BORDER` px, fully opaque
/// violet, so the check can assert the exact color) plus a faint
/// fill (`DROP_HIGHLIGHT_FILL_ALPHA`), so the target reads as
/// selected without hiding its content. The buffer is transparent
/// outside the rect.
fn rasterize_drop_highlight(size: Size<i32, Logical>, raster: i32) -> Vec<u8> {
    let buf_w = size.w * raster;
    let buf_h = size.h * raster;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4) as usize];
    let rect_f = Rectangle::<f32, Buffer>::new(
        Point::from((0.0, 0.0)),
        Size::from((buf_w as f32, buf_h as f32)),
    );
    let radius = DROP_HIGHLIGHT_RADIUS * raster as f32;
    let border = (DROP_HIGHLIGHT_BORDER * raster) as f32;
    for row in 0..buf_h {
        for col in 0..buf_w {
            let cov = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, rect_f, radius);
            if cov <= 0.0 {
                continue;
            }
            // The border band: inside the rounded rect but within
            // `border` of its edge (measured against the unrounded
            // rect — the corners round with the rect, so the band
            // follows the curve).
            let on_border = (col as f32) < border
                || (row as f32) < border
                || (col as f32) >= buf_w as f32 - border
                || (row as f32) >= buf_h as f32 - border;
            let off = ((row * buf_w + col) * 4) as usize;
            if on_border {
                // Fully opaque violet: the pixel IS the accent color.
                blend_pixel(
                    &mut pixels,
                    buf_w,
                    buf_h,
                    col,
                    row,
                    DROP_HIGHLIGHT_COLOR,
                    cov,
                );
                pixels[off + 3] = ((cov * 255.0) as u8).max(pixels[off + 3]);
            } else {
                let a = cov * DROP_HIGHLIGHT_FILL_ALPHA as f32 / 255.0;
                blend_pixel(&mut pixels, buf_w, buf_h, col, row, DROP_HIGHLIGHT_COLOR, a);
                pixels[off + 3] = pixels[off + 3].max((a * 255.0) as u8);
            }
        }
    }
    pixels
}

/// The drag icon + drop highlight elements, inserted at the front of
/// the scene's element list (topmost — the icon above the highlight,
/// both above the target window). A no-op when no drag is active,
/// when the drag has neither an icon nor a target, or while locked.
/// Follows the `insert_snap_preview_elements` shape (generic over
/// the scene enum). The icon is the client's icon surface with its
/// top-left at the drag position (macOS-style: it trails the pointer
/// to the bottom-right, the cursor stays visible at its corner);
/// the highlight rect is in global space, so it is translated into
/// this output's local space and skipped when it does not overlap
/// this output.
pub fn insert_drag_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element
        + From<WaylandSurfaceRenderElement<GlesRenderer>>
        + From<MemoryRenderBufferRenderElement<GlesRenderer>>,
{
    let Some(drag) = &state.drag.active else {
        return elements;
    };
    if state.is_locked() {
        return elements;
    }
    let has_icon = drag.icon.is_some();
    let target = drag.target.clone();
    if !has_icon && target.is_none() {
        return elements;
    }
    let raster = raster_scale(scale);
    let mut out: Vec<E> = Vec::with_capacity(elements.len() + 2);

    // The icon, topmost: the icon surface's tree at the drag
    // position (global, translated into this output's local space).
    // The pointer point decides the output, with a margin so the
    // icon renders (clipped) on the neighbour display when the
    // pointer sits near a shared edge — the same as the cursor.
    if let Some(icon) = &drag.icon {
        let local = Point::<f64, Logical>::from((
            drag.position.x - output_geo.loc.x as f64,
            drag.position.y - output_geo.loc.y as f64,
        ));
        let local_area = Rectangle::new(Point::from((0, 0)), output_geo.size);
        const ICON_MARGIN: f64 = 256.0;
        if local.x >= -ICON_MARGIN
            && local.x <= local_area.size.w as f64 + ICON_MARGIN
            && local.y >= -ICON_MARGIN
            && local.y <= local_area.size.h as f64 + ICON_MARGIN
        {
            let location =
                Point::<i32, Physical>::from(((local.x * scale) as i32, (local.y * scale) as i32));
            let icon_elements =
                render_elements_from_surface_tree::<
                    GlesRenderer,
                    WaylandSurfaceRenderElement<GlesRenderer>,
                >(renderer, icon, location, scale, 1.0, Kind::Unspecified);
            out.extend(icon_elements.into_iter().map(E::from));
        }
    }

    // The highlight, below the icon: the target rect's rasterized
    // border + fill, translated into this output's local space.
    if let Some(target) = target {
        let rect = target.rect;
        if rect.size.w > 0 && rect.size.h > 0 {
            let key = (rect.size.w, rect.size.h, raster);
            let buffer = match state.drag.highlight_buffers.get(&key) {
                Some(buffer) => buffer.clone(),
                None => {
                    let pixels = rasterize_drop_highlight(rect.size, raster);
                    let buffer = MemoryRenderBuffer::from_slice(
                        &pixels,
                        Fourcc::Argb8888,
                        Size::from((rect.size.w * raster, rect.size.h * raster)),
                        raster,
                        Transform::Normal,
                        None,
                    );
                    state.drag.highlight_buffers.insert(key, buffer.clone());
                    buffer
                }
            };
            // Prune the cache to the live target's key (at most one buffer).
            state.drag.highlight_buffers.retain(|k, _| *k == key);
            // P3: the target rect is in global space — translate into
            // this output's local space. A rect on the other display
            // does not belong in this output's scene at all.
            let local = Rectangle::new(rect.loc - output_geo.loc, rect.size);
            let local_area = Rectangle::new(Point::from((0, 0)), output_geo.size);
            if local.overlaps(local_area) {
                let location = Point::<f64, Physical>::from((
                    local.loc.x as f64 * scale,
                    local.loc.y as f64 * scale,
                ));
                if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    location,
                    &buffer,
                    None,
                    None,
                    Some(local.size),
                    Kind::Unspecified,
                ) {
                    out.push(E::from(element));
                }
            }
        }
    }

    out.extend(elements);
    out
}

/// The drag-and-drop grab handlers: the real policy (see the module
/// docs). The `DataDeviceHandler` in `clipboard.rs` requires them;
/// the clipboard keeps the selection side, this module owns the
/// drag side.
impl ClientDndGrabHandler for GenesisState {
    fn started(
        &mut self,
        source: Option<WlDataSource>,
        icon: Option<WlSurface>,
        _seat: smithay::input::Seat<Self>,
    ) {
        self.drag_start(source, icon);
    }

    fn dropped(
        &mut self,
        target: Option<WlSurface>,
        validated: bool,
        _seat: smithay::input::Seat<Self>,
    ) {
        self.drag_finish(target, validated);
    }
}

/// Server-initiated drags (`start_dnd`) are not this piece: the
/// compositor never starts a drag itself yet (dragging OUT of the
/// dock/Files needs a bridge op + the `send` data path). The empty
/// defaults stay, documented — not a silent gap.
impl ServerDndGrabHandler for GenesisState {}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    #[test]
    fn highlight_raster_has_opaque_border_and_faint_fill() {
        let size = Size::from((100, 60));
        let pixels = rasterize_drop_highlight(size, 1);
        assert_eq!(pixels.len(), 100 * 60 * 4);
        // Top-edge border pixel: fully opaque violet.
        let off = (0 * 100 + 50) * 4;
        assert_eq!(pixels[off], 0xD6); // B
        assert_eq!(pixels[off + 1], 0x5B); // G
        assert_eq!(pixels[off + 2], 0x5B); // R
        assert_eq!(pixels[off + 3], 255); // A
                                          // Center pixel: the faint fill only (alpha 20 over
                                          // transparent black).
        let off = (30 * 100 + 50) * 4;
        assert_eq!(pixels[off + 3], DROP_HIGHLIGHT_FILL_ALPHA);
        // Outside the rounded corner: transparent.
        let off = (0 * 100 + 0) * 4;
        assert_eq!(pixels[off + 3], 0);
    }

    #[test]
    fn target_label_and_change_detection() {
        assert_eq!(DragTarget::label(&None), "(none)");
        assert!(!target_changed(&None, &None));
    }
}
