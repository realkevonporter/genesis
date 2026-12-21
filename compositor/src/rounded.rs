// SPDX-License-Identifier: GPL-3.0-or-later
//! Rounded toplevel windows (layout manifest §3, polish surface (b)).
//!
//! Genesis rounds the corners of normal-state and maximized
//! toplevel windows with a 10px radius (all four corners — the
//! confirmed mockup rounds all four; the manifest text says "10 top
//! corners" and the wording gap is noted in the PR body, not
//! silently reinterpreted). Fullscreen windows fill the output and
//! stay square. Smithay has no built-in
//! rounded corners, so this is a custom texture shader: the stock
//! `texture.frag` plus a signed-distance rounded-rect edge fade, driven
//! by two uniforms (`u_size`, the texture size in buffer pixels, and
//! `u_radius`, the radius in buffer pixels).
//!
//! Why a compositor shader, not client-side alpha: the rounding must
//! apply to EVERY toplevel uniformly, regardless of what the app draws
//! — a client-side rounded root view would need the RN renderer to
//! support borderRadius clipping (unverified) and every app to opt in.
//!
//! The element is GLES-only by construction. The Pixman fallback
//! rounds through the offscreen round-trip instead (see
//! `pixman_round.rs`, `PixmanRoundedElement`): its scene keeps the
//! plain `Wrapped` element only when the round-trip fails. The
//! `render_elements!` enums are generic over the renderer, and a
//! GLES-only variant cannot live in a generic enum (the macro
//! generates a fully generic `RenderElement<R>` impl). So the
//! nested backend and the DRM GLES path use concrete
//! `<=GlesRenderer` enums, and the DRM Pixman path keeps the generic
//! enum. The swap replaces a toplevel's root `Wrapped` element in
//! place, so stacking order is preserved exactly.
//!
//! The root element is built fresh (not extracted): Smithay's `Wrap<C>`
//! has a private field, so the space's element list cannot be
//! unwrapped. `rounded_element_for` rebuilds the root element from the
//! surface with `WaylandSurfaceRenderElement::from_surface`, taking the
//! location/alpha/kind from the space element being replaced — the
//! placement is exactly the space's, and the buffer import is cached,
//! so the second creation per frame is cheap.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
                Element, Id, Kind, RenderElement,
            },
            gles::{
                GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName,
                UniformType,
            },
            utils::{CommitCounter, DamageSet, OpaqueRegions},
            Texture,
        },
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::compositor::with_states,
};

use crate::{color::pipeline::ColorTransform, diag, marker, server::GenesisState};

/// Corner radius in logical pixels (manifest §3: 10).
pub const CORNER_RADIUS_LOGICAL: f32 = 10.0;

/// The rounded-corner fragment shader: the stock Smithay `texture.frag`
/// plus a rounded-rect edge fade. The `//_DEFINES_` marker line MUST
/// stay: Smithay substitutes `#define EXTERNAL` / `NO_ALPHA` /
/// `DEBUG_FLAGS` there when it compiles each program variant, and the
/// `EXTERNAL` branch (DMA-BUF textures) needs `samplerExternalOES`.
/// The fixed vertex shader supplies `v_coords` (texture coords across
/// the drawn src rect), so `v_coords * u_size` is the fragment's
/// position in buffer pixels. The edge fades over one buffer pixel
/// (anti-aliased) instead of a hard discard.
///
/// Two hardware-hardening details (2012 MacBook Pro, HD 4000/crocus:
/// the Installer alternated blank-blue / content between buffers):
/// the SDF runs at `highp` where the fragment stage offers it —
/// `mediump` on that generation quantises buffer-pixel coordinates
/// coarsely enough to corrupt the distance field — and the corner
/// fade multiplies the WHOLE premultiplied colour, not alpha alone.
/// Fading alpha alone leaves premultiplied RGB at full strength, so
/// under the renderer's `ONE, ONE_MINUS_SRC_ALPHA` blending the
/// faded region still adds its RGB; the `NO_ALPHA` variant (Xrgb
/// buffers, which alternate with Argb in a client's swapchain) hit
/// exactly that. Formats the shader cannot prove it samples
/// correctly never reach it at all — see
/// [`rounded_shader_supports_format`].
pub const ROUNDED_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform vec2 u_size;
uniform float u_radius;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

void main() {
    float radius = min(u_radius, min(u_size.x, u_size.y) * 0.5);
    vec2 p = v_coords * u_size;
    vec2 q = abs(p - u_size * 0.5) - (u_size * 0.5 - radius);
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;

    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    color *= 1.0 - smoothstep(-0.5, 0.5, d);

    gl_FragColor = color;
}
"#;

/// Corner radius in buffer pixels for a buffer scale (1.0 at scale 1,
/// 2.0 at scale 2 — the radius is 10 logical pixels either way).
pub fn corner_radius_buffer_px(buffer_scale: f32) -> f32 {
    CORNER_RADIUS_LOGICAL * buffer_scale
}

/// Whether a toplevel in this state gets rounded corners: the
/// normal state and the maximized state — macOS keeps a zoomed
/// window's corners rounded (the desktop shows through the corner
/// gaps), and a maximized SevynOS window was reading as square
/// because the square client surface covered the frame's rounded
/// corners (the 2026-11-29 Calculator diagnosis). Fullscreen
/// windows fill the output and are not rounded.
pub fn is_roundable(_maximized: bool, fullscreen: bool) -> bool {
    !fullscreen
}

/// Whether the rounded shader may sample a texture of this format.
///
/// Only the 8-bit alpha formats whose Smithay program variant is the
/// plain alpha variant are rounded. Everything else — the opaque
/// X-formats (the `NO_ALPHA` variant), 10-bit / float formats, and
/// `None` (a texture whose format Smithay does not report) — falls
/// back to the plain square
/// draw. A square window is a cosmetic loss; a rounded variant that
/// samples transparent on one alternating buffer format is a blank
/// window over the frame's backing plate (the MacBook Installer
/// alternating blank blue / content), so the fallback is the safe
/// side. Pure — the unit tests pin the set.
pub fn rounded_shader_supports_format(format: Option<Fourcc>) -> bool {
    matches!(
        format,
        Some(Fourcc::Argb8888)
            | Some(Fourcc::Abgr8888)
            | Some(Fourcc::Rgba8888)
            | Some(Fourcc::Bgra8888)
    )
}

/// One-shot guard for the format-fallback diagnostic: the element is
/// rebuilt every frame, so an unguarded log would spam at frame rate.
static ROUNDED_FORMAT_FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);

fn log_rounded_format_fallback(format: Option<Fourcc>) {
    if !ROUNDED_FORMAT_FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
        diag!(
            "ROUNDED FALLBACK format={format:?} not rounded-shader safe; windows with this buffer format render square"
        );
    }
}

/// Compile the rounded-corner program on this renderer, or `None`
/// on failure (the caller renders square and remembers the failure
/// so it never retries every frame). A compiled program is a GL
/// object in its renderer's context: it must be compiled once per
/// renderer and is not valid on any other renderer — P2 (mirror)
/// compiles one per DRM device, because a secondary device has its
/// own renderer (see `drm.rs`).
pub fn compile_rounded_program(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    match renderer.compile_custom_texture_shader(
        ROUNDED_FRAG,
        &[
            UniformName::new("u_size", UniformType::_2f),
            UniformName::new("u_radius", UniformType::_1f),
        ],
    ) {
        Ok(program) => Some(program),
        Err(err) => {
            diag!("rounded-corner program failed to compile ({err:?}); windows stay square");
            None
        }
    }
}

/// Compile the rounded-corner program once (lazily, on the first frame
/// — the renderer does not exist at `GenesisState::new`) and store it
/// on the state. On failure log once and remember it: the compositor
/// keeps rendering square and never retries every frame.
pub fn ensure_rounded_program(state: &mut GenesisState, renderer: &mut GlesRenderer) {
    if state.rounded_program.is_some() || state.rounded_program_failed {
        return;
    }
    match compile_rounded_program(renderer) {
        Some(program) => {
            state.rounded_program = Some(program);
            marker!("ROUNDED PROGRAM compiled");
        }
        None => {
            state.rounded_program_failed = true;
        }
    }
}

/// id → root surface for every toplevel window (C17): the color swap's
/// lookup — the same shape as `roundable_windows`, but all windows, not
/// just roundable ones. Layer surfaces and subsurfaces are not in it, so
/// they keep their plain draw.
pub fn toplevel_surface_map(state: &GenesisState) -> HashMap<Id, WlSurface> {
    state
        .registry
        .records()
        .iter()
        .map(|record| {
            (
                Id::from_wayland_resource(record.wl_surface()),
                record.wl_surface().clone(),
            )
        })
        .collect()
}

/// The toplevel root surfaces that get rounded this frame: id → surface,
/// for every registry record whose pending state is not fullscreen
/// (normal and maximized both round — see `is_roundable`). The pending state is what the compositor
/// itself tracks.
pub fn roundable_windows(state: &GenesisState) -> HashMap<Id, WlSurface> {
    state
        .registry
        .records()
        .iter()
        .filter(|record| {
            record.toplevel.with_pending_state(|pending| {
                is_roundable(
                    pending.states.contains(ToplevelState::Maximized),
                    pending.states.contains(ToplevelState::Fullscreen),
                )
                // C9: a window animating into/out of fullscreen is
                // roundable for the transition — the pending
                // Fullscreen bit is set at the animation's start,
                // so `is_roundable` alone would drop its corners
                // for the whole transition (the frame keeps the
                // same exception — see `frame_specs`).
                || state.animations.is_animating(record.id)
            })
        })
        .map(|record| {
            (
                Id::from_wayland_resource(record.wl_surface()),
                record.wl_surface().clone(),
            )
        })
        .collect()
}

/// Build the rounded element for one toplevel root surface, or `None`
/// when the surface has no buffer yet, is a solid color, or the import
/// fails — the caller then keeps the plain element and retries next
/// frame. `location` / `alpha` / `kind` come from the space element
/// being replaced, so placement is exactly the space's.
pub fn rounded_element_for(
    renderer: &mut GlesRenderer,
    program: &GlesTexProgram,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    alpha: f32,
    kind: Kind,
) -> Option<RoundedCornersElement> {
    let inner = with_states(surface, |states| {
        WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            location.to_f64(),
            alpha,
            kind,
        )
    });
    match inner {
        Ok(Some(element)) => RoundedCornersElement::from_root_element(element, program.clone()),
        _ => None,
    }
}

/// Build the rounded element for one toplevel root surface WITH a
/// color transform (C17): the combined rounded+color program draws the
/// window's corners and its color conversion in one pass. `None` when
/// the surface has no buffer yet, is a solid color, or the import
/// fails — the caller then keeps the plain element and retries next
/// frame.
pub fn rounded_color_element_for(
    renderer: &mut GlesRenderer,
    program: &GlesTexProgram,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    alpha: f32,
    kind: Kind,
    transform: ColorTransform,
) -> Option<RoundedCornersElement> {
    let inner = with_states(surface, |states| {
        WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            location.to_f64(),
            alpha,
            kind,
        )
    });
    match inner {
        Ok(Some(element)) => {
            RoundedCornersElement::from_root_element_with_color(element, program.clone(), transform)
        }
        _ => None,
    }
}

/// A toplevel window's root surface, drawn with the rounded-corner
/// shader. GLES-only (the Pixman path rounds through
/// `pixman_round.rs` instead).
pub struct RoundedCornersElement {
    inner: WaylandSurfaceRenderElement<GlesRenderer>,
    program: GlesTexProgram,
    /// Texture size in buffer pixels (the `u_size` uniform).
    size: Size<i32, Buffer>,
    /// Corner radius in buffer pixels (the `u_radius` uniform).
    radius: f32,
    /// The color transform for a roundable window whose description
    /// differs from the output's target (C17): `None` for the plain
    /// rounded draw. When `Some`, `program` is the COMBINED
    /// rounded+color program (see `color::pipeline::rounded_color_frag`)
    /// and the transform's uniforms ride along with `u_size`/`u_radius`.
    color: Option<ColorTransform>,
}

impl RoundedCornersElement {
    /// Wrap a freshly built root element. Returns `None` when the
    /// element has no texture (solid color: nothing to round — the
    /// plain draw is already correct).
    pub fn from_root_element(
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        program: GlesTexProgram,
    ) -> Option<Self> {
        let WaylandSurfaceTexture::Texture(texture) = inner.texture() else {
            return None;
        };
        if !rounded_shader_supports_format(texture.format()) {
            log_rounded_format_fallback(texture.format());
            return None;
        }
        let tex_size = texture.size();
        let logical = inner.buffer_size();
        // The buffer scale is the texture size over the logical buffer
        // size (1 at scale 1, 2 at scale 2). Buffer rotation would swap
        // the axes; SevynOS never rotates buffers, and the width ratio
        // is the right scale for the radius either way.
        let scale = tex_size.w as f32 / logical.w.max(1) as f32;
        Some(Self {
            size: tex_size,
            radius: corner_radius_buffer_px(scale),
            program,
            color: None,
            inner,
        })
    }

    /// Wrap a freshly built root element with a color transform, drawn
    /// through the COMBINED rounded+color program. `None` when the
    /// element has no texture (solid color — the plain draw is already
    /// correct).
    pub fn from_root_element_with_color(
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        program: GlesTexProgram,
        transform: ColorTransform,
    ) -> Option<Self> {
        let mut element = Self::from_root_element(inner, program)?;
        element.color = Some(transform);
        Some(element)
    }
}

impl Element for RoundedCornersElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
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

impl RenderElement<GlesRenderer> for RoundedCornersElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        // Guard: the shader's `v_coords` span the drawn src rect, so
        // it only masks correctly for a full-buffer draw. A cropped
        // src (or a solid color) falls back to the plain draw.
        if src != self.inner.src() {
            return self.inner.draw(frame, src, dst, damage, opaque_regions);
        }
        let WaylandSurfaceTexture::Texture(texture) = self.inner.texture() else {
            return self.inner.draw(frame, src, dst, damage, opaque_regions);
        };
        let mut uniforms = vec![
            Uniform::new("u_size", [self.size.w as f32, self.size.h as f32]),
            Uniform::new("u_radius", self.radius),
        ];
        if let Some(transform) = &self.color {
            uniforms.extend(transform.uniforms());
        }
        frame.render_texture_from_to(
            texture,
            src,
            dst,
            damage,
            opaque_regions,
            self.inner.transform(),
            self.inner.alpha(),
            Some(&self.program),
            &uniforms,
        )
    }

    // Deliberately NOT delegated: a DRM-plane fast path would bypass
    // the shader, so the rounded element always goes through the GPU
    // composition path (the default `None`).
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radius_scales_with_buffer_scale() {
        assert_eq!(corner_radius_buffer_px(1.0), 10.0);
        assert_eq!(corner_radius_buffer_px(2.0), 20.0);
        assert_eq!(corner_radius_buffer_px(0.5), 5.0);
    }

    #[test]
    fn only_fullscreen_stays_square() {
        assert!(is_roundable(false, false));
        // macOS keeps a zoomed window's corners rounded.
        assert!(is_roundable(true, false));
        assert!(!is_roundable(false, true));
        assert!(!is_roundable(true, true));
    }

    #[test]
    fn rounded_shader_only_samples_proven_alpha_formats() {
        for format in [
            Fourcc::Argb8888,
            Fourcc::Abgr8888,
            Fourcc::Rgba8888,
            Fourcc::Bgra8888,
        ] {
            assert!(rounded_shader_supports_format(Some(format)), "{format:?}");
        }
        // The alternating-buffer suspects: opaque X-formats (the
        // NO_ALPHA variant), unknown/external textures, and wider
        // formats all render square instead of risking a blank root.
        for format in [
            Some(Fourcc::Xrgb8888),
            Some(Fourcc::Xbgr8888),
            Some(Fourcc::Rgbx8888),
            Some(Fourcc::Bgrx8888),
            Some(Fourcc::Argb2101010),
            None,
        ] {
            assert!(!rounded_shader_supports_format(format), "{format:?}");
        }
    }

    #[test]
    fn shader_fades_premultiplied_colour_at_high_precision() {
        // Fading alpha alone leaves premultiplied RGB at full
        // strength under ONE / ONE_MINUS_SRC_ALPHA blending.
        assert!(ROUNDED_FRAG.contains("color *= 1.0 - smoothstep(-0.5, 0.5, d);"));
        assert!(!ROUNDED_FRAG.contains("color.a *="));
        // The SDF is in buffer pixels; mediump quantises it on the
        // HD 4000 generation.
        assert!(ROUNDED_FRAG.contains("precision highp float;"));
    }

    #[test]
    fn shader_declares_its_uniforms_and_defines_marker() {
        // The `//_DEFINES_` marker is how Smithay injects EXTERNAL /
        // NO_ALPHA / DEBUG_FLAGS; deleting it silently breaks DMA-BUF
        // textures. The uniforms must match the `UniformName`s passed
        // to `compile_custom_texture_shader` and the `Uniform`s passed
        // at draw time.
        assert!(ROUNDED_FRAG.contains("//_DEFINES_"));
        assert!(ROUNDED_FRAG.contains("uniform vec2 u_size;"));
        assert!(ROUNDED_FRAG.contains("uniform float u_radius;"));
        assert!(ROUNDED_FRAG.contains("uniform float alpha;"));
        assert!(ROUNDED_FRAG.contains("varying vec2 v_coords;"));
    }
}
