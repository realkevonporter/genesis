// SPDX-License-Identifier: GPL-3.0-or-later
//! The lock-screen backdrop blur (lock-screen program, P1-B).
//!
//! Decision D-L5 (Kevon, 2026-11-30): the lock screen ships the REAL
//! compositor blur — no fake blur anywhere, not even temporary. This
//! module is that blur: the scene behind a lock surface renders
//! blurred, the Apple lock-screen effect.
//!
//! ## How it works
//!
//! While locked, the presented scene is the lock surfaces only —
//! toplevels and layers are not rendered (see `session_lock.rs` and
//! `render::lock_surface_elements`). A backdrop blur therefore cannot
//! sample the live framebuffer: there is no live desktop in the
//! frame. Instead, on the first locked frame that has a live lock
//! surface, the compositor snapshots the *unlocked* scene — the
//! space's elements plus adopted content, collected by
//! [`crate::render::backdrop_scene_elements`] — renders it once into an
//! offscreen target ([`crate::capture::capture_offscreen`], the same path
//! the bridge capture op uses), box-blurs the pixels on the CPU
//! ([`box_blur_rgba`], three separable passes, the same technique
//! as the frame drop-shadow's `blur_pass` in `frame.rs`), and keeps
//! the blurred pixels as a [`MemoryRenderBuffer`] drawn fullscreen
//! behind the lock surface. The snapshot is taken once per lock
//! engagement and cached on the [`crate::session_lock::SessionLock`] state; unlocking
//! clears it, so a stale desktop can never survive into the next
//! lock, and a second lock re-snapshots from the then-current scene.
//!
//! ## What the lock UI must do
//!
//! Nothing, at the protocol level: the blur is automatic behind
//! every live lock surface — no client flag, no new protocol, no
//! `ext-session-lock-v1` change. What the lock *client* controls is
//! whether the blur is *visible*: the lock surface is drawn over
//! the backdrop, so the blur only shows through the parts of the
//! lock surface the client leaves transparent or translucent. An
//! opaque lock surface (like the test client's solid green) hides
//! it entirely — the blur is still rendered underneath, it just
//! cannot be seen. The SevynOS lock UI (P4) leaves its background
//! transparent / translucent where the blurred desktop should show
//! through, and draws its own dim on top if it wants one; the
//! compositor supplies the blur only, never the dim.
//!
//! ## Fail-soft, and what stays clear
//!
//! * No live lock surface (the lock client died without unlocking):
//!   no backdrop — the fail-closed frame stays the clear colour
//!   only, exactly as before this piece. A blurred desktop with no
//!   lock UI over it would leak the desktop's layout to anyone
//!   looking at the screen, so the backdrop is gated on a live
//!   lock surface, not merely on `locked`.
//! * Snapshot, blur, or element build fails: the lock surface
//!   renders alone over the clear colour, as before. The lock
//!   never depends on the blur.
//! * Fractional output scale: [`MemoryRenderBuffer`]'s scale is an
//!   `i32`, so a fractional scale cannot name the buffer's
//!   scale — the backdrop is skipped with a `diag!` (the lock
//!   still works; only the blur is missing). Integer scales
//!   (1, 2 — every deployment: the nested backend and the GF65)
//!   blur normally.
//!
//! ## No leak
//!
//! The sharp snapshot pixels never leave this module: they are
//! blurred in place and only the blurred buffer is retained. The
//! bridge capture op and screencopy both refuse while locked
//! (`capture::sensitive_surface_visible`), so the backdrop can
//! never be read back through them — the blurred desktop is only
//! ever drawn under the lock surface.
//!
//! ## Proof
//!
//! Rust tests below assert the blur itself on synthetic pixels (a
//! sharp edge comes out blurred, flat fields come out unchanged —
//! the "blurred, not sharp" property at the pixel level, on the
//! exact function the collector calls), and
//! `compositor/tests/blur-check.sh` proves the element runs in the
//! locked scene (`BLUR SNAPSHOT` + `BLUR BACKDROP` markers, a
//! fresh snapshot per lock engagement, and the sharp scene
//! restored byte-identical on unlock).

use std::collections::HashMap;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
                utils::CropRenderElement,
                Element, Kind, RenderElement, Wrap,
            },
            ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
        },
    },
    output::Output,
    utils::{Physical, Point, Rectangle, Size, Transform},
};

use crate::{
    capture::capture_offscreen, diag, marker, render::RelocateLayer, server::GenesisState,
};

/// Blur radius in logical pixels. Three box-blur passes at this
/// radius approximate a Gaussian with sigma ≈ the radius — 16 px
/// is the strong Apple lock-screen blur, not a softening.
pub const BLUR_RADIUS_LOGICAL: f32 = 16.0;

/// The blurred lock-screen backdrop for one output, cached on the
/// [`crate::session_lock::SessionLock`] state for the lock engagement (see
/// [`crate::session_lock::SessionLock::blurred_backdrops`]).
#[derive(Debug, Clone)]
pub struct BlurredBackdrop {
    /// The blurred pixels, as a memory buffer (Abgr8888 — the
    /// readback format, so the bytes pass through unchanged).
    pub buffer: MemoryRenderBuffer,
    /// The buffer's physical size (the output's size at its scale).
    pub size: Size<i32, Physical>,
    /// The buffer's scale: the output's (integer) scale. The
    /// element is built with the output's logical size, so the
    /// buffer maps onto the output exactly.
    pub scale: i32,
}

/// Blur RGBA bytes in place (top-down, row-major, `width * height * 4`
/// bytes long) with three separable box-blur passes, using the same
/// technique as the frame drop-shadow's `blur_pass` (`frame.rs`).
/// Each pass is one horizontal + one vertical sliding-window sweep
/// (prefix sums, clamped windows at the edges so the blur neither
/// invents nor destroys light there), and three passes approximate
/// a Gaussian. A no-op for radius 0, empty input, or a length that
/// does not match the dimensions (the caller keeps the sharp pixels
/// — the blur never corrupts a buffer it cannot read).
///
/// The pixels are the compositor's premultiplied readback: every
/// channel — colour and alpha — is blurred with the same kernel,
/// so the result stays premultiplied and the backdrop composites
/// exactly like any other element.
pub fn box_blur_rgba(pixels: &mut [u8], width: usize, height: usize, radius: usize) {
    if radius == 0 || width == 0 || height == 0 || pixels.len() != width * height * 4 {
        return;
    }
    let mut tmp = vec![0u8; pixels.len()];
    let mut scratch = Vec::new();
    for _ in 0..3 {
        box_blur_pass_rgba(pixels, &mut tmp, width, height, radius, true, &mut scratch);
        box_blur_pass_rgba(&tmp, pixels, width, height, radius, false, &mut scratch);
    }
}

/// One separable box-blur pass over RGBA bytes, horizontal or
/// vertical. Channel-by-channel sliding windows with prefix sums
/// (the `frame::blur_pass` shape, generalized from one channel to
/// four): each output pixel is the mean of the `2 * radius + 1`
/// input pixels around it, clamped to the image at the edges.
fn box_blur_pass_rgba(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    radius: usize,
    horizontal: bool,
    scratch: &mut Vec<u32>,
) {
    if horizontal {
        for y in 0..h {
            for c in 0..4 {
                scratch.clear();
                scratch.push(0);
                for x in 0..w {
                    scratch.push(scratch[x] + src[(y * w + x) * 4 + c] as u32);
                }
                for x in 0..w {
                    let x0 = x.saturating_sub(radius);
                    let x1 = (x + radius + 1).min(w);
                    dst[(y * w + x) * 4 + c] =
                        ((scratch[x1] - scratch[x0]) / (x1 - x0) as u32) as u8;
                }
            }
        }
    } else {
        for x in 0..w {
            for c in 0..4 {
                scratch.clear();
                scratch.push(0);
                for y in 0..h {
                    scratch.push(scratch[y] + src[(y * w + x) * 4 + c] as u32);
                }
                for y in 0..h {
                    let y0 = y.saturating_sub(radius);
                    let y1 = (y + radius + 1).min(h);
                    dst[(y * w + x) * 4 + c] =
                        ((scratch[y1] - scratch[y0]) / (y1 - y0) as u32) as u8;
                }
            }
        }
    }
}

/// The blurred backdrop element for this output's locked scene, or
/// `None` when there is no backdrop to draw (fail-soft — the caller
/// renders the lock surfaces alone).
///
/// Called by the collectors' locked branches (nested in
/// `backend.rs`, DRM GLES + Pixman in `drm.rs`) after the lock
/// surfaces are collected: the element goes at the end of the
/// scene list (bottommost in front-to-back order), so the lock
/// surface draws over it. The snapshot runs once per lock
/// engagement per output and is cached on the [`crate::session_lock::SessionLock`]
/// state; later frames rebuild only the element from the cached
/// buffer (the GL texture upload is cached by the renderer, like
/// the frame shadows).
///
/// The caller names the renderer `R`, its offscreen target `T`
/// (`GlesTexture` for [`GlesRenderer`], `pixman::Image` for
/// [`PixmanRenderer`]) and the scene element type `E` — the same
/// three the collector already works in.
pub fn ensure_blurred_backdrop<R, T, E>(
    state: &mut GenesisState,
    renderer: &mut R,
    output: &Output,
    scale: f64,
) -> Option<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportAll + ImportMem + Offscreen<T> + ExportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: Clone + Send + 'static,
    E: Element
        + RelocateLayer
        + From<WaylandSurfaceRenderElement<R>>
        + From<Wrap<WaylandSurfaceRenderElement<R>>>
        + From<CropRenderElement<WaylandSurfaceRenderElement<R>>>
        + RenderElement<R>,
{
    // No live lock surface → no backdrop (see the module docs):
    // the fail-closed frame stays the clear colour only.
    if state.lock_surfaces().is_empty() {
        return None;
    }
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    // The memory buffer's scale is an i32: a fractional output
    // scale cannot name it, so the backdrop is skipped (fail-soft).
    let scale_int = scale.round() as i32;
    if (scale - scale_int as f64).abs() > f64::EPSILON || scale_int < 1 {
        diag!("blur backdrop skipped: fractional output scale {scale}");
        return None;
    }
    let size = Size::<i32, Physical>::from((
        (output_geo.size.w as f64 * scale).round() as i32,
        (output_geo.size.h as f64 * scale).round() as i32,
    ));
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    let key = output.name();
    // The cached buffer, cloned out so the borrow ends before the
    // snapshot below takes `&mut state` (a `MemoryRenderBuffer` is
    // an Arc clone — cheap).
    let cached_buffer = state
        .session_lock
        .blurred_backdrops
        .get(&key)
        .filter(|cached| cached.size == size && cached.scale == scale_int)
        .map(|cached| cached.buffer.clone());
    let buffer = match cached_buffer {
        Some(buffer) => buffer,
        None => {
            let elements = match crate::render::backdrop_scene_elements::<R, E>(
                state, renderer, output, scale,
            ) {
                Ok(elements) => elements,
                Err(err) => {
                    diag!("blur snapshot failed: cannot collect scene: {err}");
                    return None;
                }
            };
            let mut frame = match capture_offscreen::<R, T, E>(renderer, &elements, size) {
                Ok(frame) => frame,
                Err(err) => {
                    diag!("blur snapshot failed: {err}");
                    return None;
                }
            };
            // The sharp pixels are blurred in place and dropped:
            // only the blurred buffer is retained (see the module
            // docs — no leak).
            let radius = ((BLUR_RADIUS_LOGICAL as f64 * scale).round() as usize).max(1);
            box_blur_rgba(
                &mut frame.rgba,
                frame.width as usize,
                frame.height as usize,
                radius,
            );
            let buffer = MemoryRenderBuffer::from_slice(
                &frame.rgba,
                Fourcc::Abgr8888,
                Size::from((size.w, size.h)),
                scale_int,
                Transform::Normal,
                None,
            );
            state.session_lock.blurred_backdrops.insert(
                key.clone(),
                BlurredBackdrop {
                    buffer: buffer.clone(),
                    size,
                    scale: scale_int,
                },
            );
            marker!(
                "BLUR SNAPSHOT output={key} size={}x{} elements={} radius={}",
                size.w,
                size.h,
                elements.len(),
                radius
            );
            marker!(
                "BLUR BACKDROP output={key} size={}x{} radius={}",
                size.w,
                size.h,
                radius
            );
            buffer
        }
    };
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        Point::<f64, Physical>::from((0.0, 0.0)),
        &buffer,
        None,
        None,
        Some(output_geo.size),
        Kind::Unspecified,
    )
    .ok()
}

/// The blurred backdrops' cache, keyed by output name — the shape
/// of [`crate::session_lock::SessionLock::blurred_backdrops`].
/// (Kept as a named alias so the field's type reads as the blur's,
/// not a bare map.)
pub type BlurredBackdropCache = HashMap<String, BlurredBackdrop>;

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic RGBA scene: left half one colour, right half
    /// another, alpha opaque — the sharp edge the blur must soften.
    fn two_tone(w: usize, h: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if x < w / 2 {
                    pixels[idx] = 64;
                    pixels[idx + 1] = 32;
                    pixels[idx + 2] = 32;
                } else {
                    pixels[idx] = 32;
                    pixels[idx + 1] = 32;
                    pixels[idx + 2] = 64;
                }
                pixels[idx + 3] = 255;
            }
        }
        pixels
    }

    #[test]
    fn flat_field_unchanged() {
        // Blur neither invents nor destroys a flat field (the
        // frame shadow's `box_blur_preserves_flat_fields` property,
        // for RGBA): every channel, every pixel.
        let mut pixels = vec![0u8; 8 * 6 * 4];
        for px in pixels.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
            px[3] = 255;
        }
        let before = pixels.clone();
        box_blur_rgba(&mut pixels, 8, 6, 3);
        assert_eq!(pixels, before);
    }

    #[test]
    fn radius_zero_is_identity() {
        let mut pixels = two_tone(8, 6);
        let before = pixels.clone();
        box_blur_rgba(&mut pixels, 8, 6, 0);
        assert_eq!(pixels, before);
    }

    #[test]
    fn sharp_edge_comes_out_blurred_not_sharp() {
        // The lock-screen property at the pixel level: a sharp
        // step between two colours blurs into a gradient — the
        // pixel just left of the edge moves toward the right
        // colour, the pixel just right of it moves toward the
        // left, and pixels far from the edge stay exactly sharp.
        // (Two-tone 32x6, edge between x=15 and x=16, radius 2.
        // The scene is wide on purpose: three passes at radius 2
        // reach 6 px from the edge, so on a narrow scene no pixel
        // is ever "far" from it.)
        let mut pixels = two_tone(32, 6);
        box_blur_rgba(&mut pixels, 32, 6, 2);
        let at = |x: usize, c: usize| pixels[(2 * 32 + x) * 4 + c];
        // Far from the edge: untouched.
        assert_eq!(at(0, 0), 64);
        assert_eq!(at(31, 0), 32);
        assert_eq!(at(0, 2), 32);
        assert_eq!(at(31, 2), 64);
        // At the edge: the red channel gradients across it —
        // left of the edge it has fallen from 64, right of it it
        // has risen from 32. (Three passes spread the step wider
        // than one pass; the bounds are loose on purpose — the
        // property is "gradient, not step", not exact values.)
        assert!(at(15, 0) < 64, "left of edge still sharp: {}", at(15, 0));
        assert!(at(15, 0) > 32, "left of edge overshot: {}", at(15, 0));
        assert!(at(16, 0) > 32, "right of edge still sharp: {}", at(16, 0));
        assert!(at(16, 0) < 64, "right of edge overshot: {}", at(16, 0));
        // Monotone across the edge: the blur never inverts.
        assert!(at(14, 0) >= at(15, 0));
        assert!(at(15, 0) >= at(16, 0));
        assert!(at(16, 0) >= at(17, 0));
        // Alpha untouched by an opaque blur.
        for x in 0..32 {
            assert_eq!(at(x, 3), 255);
        }
    }

    #[test]
    fn alpha_channel_blurs_too() {
        // A transparency edge blurs like a colour edge: the
        // alpha gradient is what lets a translucent lock surface
        // feather into the backdrop instead of cutting it.
        // (32 wide, so the far pixels sit outside the blur's
        // 6 px reach — see the sharp-edge test.)
        let mut pixels = vec![0u8; 32 * 4 * 4];
        for y in 0..4 {
            for x in 0..32 {
                let idx = (y * 32 + x) * 4;
                pixels[idx] = 255;
                pixels[idx + 1] = 255;
                pixels[idx + 2] = 255;
                pixels[idx + 3] = if x < 16 { 0 } else { 255 };
            }
        }
        box_blur_rgba(&mut pixels, 32, 4, 2);
        let alpha = |x: usize| pixels[(1 * 32 + x) * 4 + 3];
        assert_eq!(alpha(0), 0);
        assert_eq!(alpha(31), 255);
        assert!(alpha(15) > 0 && alpha(15) < 255, "alpha(15)={}", alpha(15));
        assert!(alpha(16) > 0 && alpha(16) < 255, "alpha(16)={}", alpha(16));
        assert!(alpha(15) <= alpha(16));
    }

    #[test]
    fn blur_is_deterministic() {
        let mut a = two_tone(16, 10);
        let mut b = a.clone();
        box_blur_rgba(&mut a, 16, 10, 3);
        box_blur_rgba(&mut b, 16, 10, 3);
        assert_eq!(a, b);
    }

    #[test]
    fn mismatched_length_is_a_noop_not_a_panic() {
        let mut pixels = vec![9u8; 10];
        box_blur_rgba(&mut pixels, 8, 6, 2);
        assert_eq!(pixels, vec![9u8; 10]);
        let mut empty: Vec<u8> = Vec::new();
        box_blur_rgba(&mut empty, 0, 0, 2);
        assert!(empty.is_empty());
    }

    #[test]
    fn blur_radius_is_a_real_blur() {
        // The constant itself: a lock-screen blur is strong, not
        // a softening — the radius is double digits.
        assert!(BLUR_RADIUS_LOGICAL >= 10.0);
    }
}
