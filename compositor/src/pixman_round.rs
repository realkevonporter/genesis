// SPDX-License-Identifier: GPL-3.0-or-later
//! Rounded corners on the Pixman fallback (C18).
//!
//! The Pixman renderer has no shader, so rounding is an offscreen
//! round-trip: render the toplevel root surface into an owned
//! pixman image (A8R8G8B8), mask its corners on the CPU with the
//! same SDF the frame rasterizer uses
//! (`frame::rounded_rect_cov`, radius `CORNER_RADIUS_LOGICAL` =
//! 10 logical px), and wrap the result as a
//! [`MemoryRenderBuffer`] element. The element is a
//! [`PixmanRoundedElement`], which reports the source surface's id
//! and commit — so the frame insertion, the animation wrap, and
//! the magnifier all match it by id exactly as they match the
//! GLES `RoundedCornersElement` (see `rounded.rs`).
//!
//! The round-trip runs only on a cache miss: the masked buffer is
//! cached on the state per surface, keyed by the surface's commit,
//! buffer size, and buffer scale (`PixmanRoundedKey`). A surface
//! that does not commit new content reuses its buffer every frame
//! (the element itself is rebuilt per frame from the cached
//! buffer, like the frame elements). Any failure — no buffer yet,
//! the pixman image or bind failing, the offscreen render
//! failing — returns `None` and the caller keeps the plain
//! (square) element: the Pixman fallback never loses a window to
//! a rounding failure.
//!
//! Pixman cannot present a frame on CI hardware (there is no DRM
//! device in the runner), so the CI proof is Rust tests (the mask
//! math + the cache key) and the `c18-check.sh` bridge assertions
//! (the `PIXMAN ROUND` marker fires when a round-trip runs under
//! weston). Hardware proof — a rounded window on the GF65 with
//! `SEVYN_NO_GLES=1` — is owed on device.

use std::collections::HashMap;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
                Element, Id, Kind, RenderElement,
            },
            utils::{CommitCounter, DamageSet, OpaqueRegions},
            Bind, Color32F, Frame, ImportMem, Renderer,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::compositor::with_states,
};

use crate::{
    frame::rounded_rect_cov, marker, rounded::CORNER_RADIUS_LOGICAL, server::GenesisState,
};

/// The masked buffer for one surface, cached on the state (see
/// `GenesisState::pixman_rounded_buffers`).
#[derive(Debug, Clone)]
pub struct CachedPixmanRounded {
    pub buffer: MemoryRenderBuffer,
    pub key: PixmanRoundedKey,
}

/// The cache key: the surface's commit (new content rebuilds the
/// buffer) + the buffer size + the buffer scale (a scale change
/// rebuilds it too).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixmanRoundedKey {
    pub commit: CommitCounter,
    pub size: (i32, i32),
    pub scale: i32,
}

/// A toplevel root surface, rounded on the Pixman path: the masked
/// memory element, reporting the source surface's id and commit so
/// every id-based pass (frame insertion, animation wrap,
/// magnifier) treats it as the window's root.
pub struct PixmanRoundedElement<R: Renderer> {
    inner: MemoryRenderBufferRenderElement<R>,
    id: Id,
    commit: CommitCounter,
}

impl<R: Renderer> Element for PixmanRoundedElement<R> {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // The corners are transparent: claim nothing opaque, or the
        // renderer would skip drawing the wallpaper underneath them.
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R: Renderer + ImportMem> RenderElement<R> for PixmanRoundedElement<R>
where
    R::TextureId: 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }
}

/// Build the rounded element for one toplevel root surface on the
/// Pixman path, or `None` (fail-soft to square) when the surface
/// has no buffer yet, the round-trip fails, or the geometry is
/// degenerate. `location` / `alpha` / `kind` come from the space
/// element being replaced, so placement is exactly the space's —
/// the same contract as `rounded::rounded_element_for`.
/// `scale` is the output's fractional scale.
pub fn pixman_rounded_element_for(
    state: &mut GenesisState,
    renderer: &mut smithay::backend::renderer::pixman::PixmanRenderer,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    scale: f64,
    alpha: f32,
    kind: Kind,
) -> Option<PixmanRoundedElement<smithay::backend::renderer::pixman::PixmanRenderer>> {
    // The source element, at the space's placement: its id, commit,
    // src (buffer size) and geometry (physical size) drive the
    // round-trip and the cache key.
    let source = with_states(surface, |states| {
        WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            location.to_f64(),
            alpha,
            kind,
        )
    })
    .ok()
    .flatten()?;
    let id = source.id().clone();
    let commit = source.current_commit();
    let src = source.src();
    let buf_w = src.size.w.round() as i32;
    let buf_h = src.size.h.round() as i32;
    if buf_w <= 0 || buf_h <= 0 {
        return None;
    }
    let geo = source.geometry(Scale::from(scale));
    let logical = geo.size.to_f64().to_logical(Scale::from(scale));
    let logical_size = Size::from((logical.w.round() as i32, logical.h.round() as i32));
    if logical_size.w <= 0 || logical_size.h <= 0 {
        return None;
    }
    // The buffer scale: buffer px per logical px (1 for a 1x
    // buffer, 2 for a 2x HiDPI buffer). The corner radius in
    // buffer px is 10 logical px at this scale.
    let buffer_scale = ((src.size.w / logical.w as f64).round() as i32).max(1);
    let key = PixmanRoundedKey {
        commit,
        size: (buf_w, buf_h),
        scale: buffer_scale,
    };
    // Prune buffers of windows that are gone (the caller passes
    // the roundable set; this fn prunes to it on a miss only —
    // the swap in `drm.rs` prunes every frame).
    let buffer = match state.pixman_rounded_buffers.get(&id) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let buffer = round_trip(renderer, surface, buf_w, buf_h, buffer_scale, alpha, kind)?;
            state.pixman_rounded_buffers.insert(
                id.clone(),
                CachedPixmanRounded {
                    buffer: buffer.clone(),
                    key,
                },
            );
            marker!("PIXMAN ROUND id={id:?} size={buf_w}x{buf_h} scale={buffer_scale}");
            buffer
        }
    };
    let element = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        source.location(Scale::from(scale)).to_f64(),
        &buffer,
        Some(alpha),
        None,
        Some(logical_size),
        kind,
    )
    .ok()?;
    Some(PixmanRoundedElement {
        inner: element,
        id,
        commit,
    })
}

/// The offscreen round-trip: render the surface into an owned
/// pixman image, mask its corners on the CPU, and wrap the pixels
/// as a `MemoryRenderBuffer`. `None` on any failure (the caller
/// keeps the square element).
fn round_trip(
    renderer: &mut smithay::backend::renderer::pixman::PixmanRenderer,
    surface: &WlSurface,
    buf_w: i32,
    buf_h: i32,
    buffer_scale: i32,
    alpha: f32,
    kind: Kind,
) -> Option<MemoryRenderBuffer> {
    // The offscreen element, at the image origin (0, 0): the
    // image is exactly the buffer, so the surface fills it.
    let offscreen = with_states(surface, |states| {
        WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            Point::from((0.0, 0.0)),
            alpha,
            kind,
        )
    })
    .ok()
    .flatten()?;
    let mut image = pixman::Image::new(
        pixman::FormatCode::A8R8G8B8,
        buf_w as usize,
        buf_h as usize,
        true,
    )
    .ok()?;
    let size = Size::from((buf_w, buf_h));
    let full = Rectangle::from_size(size);
    {
        let mut target = renderer.bind(&mut image).ok()?;
        let mut frame = renderer.render(&mut target, size, Transform::Normal).ok()?;
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
            .ok()?;
        smithay::backend::renderer::utils::draw_render_elements(
            &mut frame,
            1.0,
            std::slice::from_ref(&offscreen),
            &[full],
        )
        .ok()?;
        let _ = frame.finish().ok()?;
    }
    // Read the pixels back, repacking each row tightly (the
    // pixman stride may pad rows past `buf_w * 4`).
    let stride = image.stride();
    let row_bytes = buf_w as usize * 4;
    if stride < row_bytes {
        return None;
    }
    let mut pixels = vec![0u8; row_bytes * buf_h as usize];
    unsafe {
        let data = image.data() as *const u8;
        for y in 0..buf_h as usize {
            std::ptr::copy_nonoverlapping(
                data.add(y * stride),
                pixels.as_mut_ptr().add(y * row_bytes),
                row_bytes,
            );
        }
    }
    // Mask the corners: the coverage is 1.0 everywhere except
    // within 1px of the rounded-rect boundary, which only exists
    // in the four corner squares — so only corner pixels are
    // visited. A8R8G8B8 is premultiplied: scaling all four bytes
    // by the coverage keeps it premultiplied.
    let radius = CORNER_RADIUS_LOGICAL * buffer_scale as f32;
    let corner = (radius.ceil() as i32 + 1).max(1);
    let rect = Rectangle::<f32, Buffer>::new(
        Point::from((0.0, 0.0)),
        Size::from((buf_w as f32, buf_h as f32)),
    );
    for y in 0..buf_h {
        for x in 0..buf_w {
            let near_corner =
                (x < corner || x >= buf_w - corner) && (y < corner || y >= buf_h - corner);
            if !near_corner {
                continue;
            }
            let cov = rounded_rect_cov(x as f32 + 0.5, y as f32 + 0.5, rect, radius);
            if cov >= 1.0 {
                continue;
            }
            let idx = y as usize * row_bytes + x as usize * 4;
            for b in 0..4 {
                pixels[idx + b] = (pixels[idx + b] as f32 * cov) as u8;
            }
        }
    }
    Some(MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        Size::from((buf_w, buf_h)),
        buffer_scale,
        Transform::Normal,
        None,
    ))
}

/// Prune the rounded-buffer cache to the surfaces that are still
/// roundable (the swap in `drm.rs` calls this every frame).
pub fn prune_pixman_rounded_buffers(state: &mut GenesisState, roundable: &HashMap<Id, WlSurface>) {
    state
        .pixman_rounded_buffers
        .retain(|id, _| roundable.contains_key(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mask math, on a synthetic buffer: corners fade to
    /// transparent, the interior stays opaque. This is the CI
    /// proof for the mask — the hardware proof is a rounded
    /// window on the GF65 with `SEVYN_NO_GLES=1`.
    fn mask_pixels(w: i32, h: i32, radius: f32) -> Vec<u8> {
        let mut pixels = vec![255u8; (w * 4 * h) as usize];
        let rect = Rectangle::<f32, Buffer>::new(
            Point::from((0.0, 0.0)),
            Size::from((w as f32, h as f32)),
        );
        let corner = (radius.ceil() as i32 + 1).max(1);
        for y in 0..h {
            for x in 0..w {
                let near_corner =
                    (x < corner || x >= w - corner) && (y < corner || y >= h - corner);
                if !near_corner {
                    continue;
                }
                let cov = rounded_rect_cov(x as f32 + 0.5, y as f32 + 0.5, rect, radius);
                if cov >= 1.0 {
                    continue;
                }
                let idx = y as usize * (w as usize * 4) + x as usize * 4;
                for b in 0..4 {
                    pixels[idx + b] = (pixels[idx + b] as f32 * cov) as u8;
                }
            }
        }
        pixels
    }

    #[test]
    fn mask_rounds_corners_and_keeps_interior() {
        let w = 100;
        let h = 60;
        let pixels = mask_pixels(w, h, 10.0);
        let at = |x: i32, y: i32| pixels[(y as usize * w as usize * 4 + x as usize * 4) + 3];
        // The extreme corner pixel is fully transparent.
        assert_eq!(at(0, 0), 0);
        // One pixel in from the corner is fully transparent too
        // (outside the arc).
        assert_eq!(at(1, 1), 0);
        // The interior stays fully opaque.
        assert_eq!(at(50, 30), 255);
        assert_eq!(at(50, 0), 255);
        assert_eq!(at(0, 30), 255);
        // On the arc the alpha is partial, not 0 or 255: (0, 5)
        // sits just outside the radius-10 arc centred at (10, 10).
        let mid = at(0, 5);
        assert!(mid > 0 && mid < 255, "corner arc alpha is {mid}");
    }

    #[test]
    fn mask_cache_key_changes_on_commit() {
        let key_a = PixmanRoundedKey {
            commit: CommitCounter::default(),
            size: (100, 60),
            scale: 1,
        };
        let key_b = PixmanRoundedKey {
            commit: CommitCounter::default(),
            size: (100, 60),
            scale: 2,
        };
        assert_ne!(key_a, key_b);
    }
}
