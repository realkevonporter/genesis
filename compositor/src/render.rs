// SPDX-License-Identifier: GPL-3.0-or-later
//! Rendering helpers shared by the nested and standalone backends.
//!
//! Both backends render the same scene — the compositor-owned `Space`
//! plus popups above their parent toplevel — and both must send
//! `wl_surface.frame` callbacks after presenting, or clients stall
//! waiting for the next frame. Only the present step differs (winit
//! window submit vs. DRM page-flip), so that stays in each backend.

use std::{collections::HashSet, time::Instant};

use smithay::{
    backend::renderer::{
        element::{
            memory::MemoryRenderBufferRenderElement,
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            utils::{CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement},
            AsRenderElements, Element, Id, Kind, Wrap,
        },
        gles::GlesRenderer,
        utils::CommitCounter,
        Color32F, ImportAll, ImportDmaWl, ImportMem, ImportMemWl, Renderer,
    },
    desktop::{layer_map_for_output, PopupManager, Window},
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
    wayland::{
        compositor::{with_surface_tree_downward, SurfaceAttributes, TraversalAction},
        presentation::{PresentationFeedbackCachedState, Refresh},
        seat::WaylandFocus,
        shell::wlr_layer::Layer as WlrLayer,
    },
};

use crate::{
    accessibility::{MagnifierMode, MAGNIFIER_BORDER_RGB, MAGNIFIER_BORDER_THICKNESS},
    animation::AnimatedTransform,
    color::pipeline::ColorElement,
    cursor::{cursor_logical_size, cursor_scaled_hotspot, resolve_themed_cursor, CURSOR_SIZE},
    frame::{FrameElement, ShadowElement},
    menu::MenuElement,
    pixman_round::PixmanRoundedElement,
    rounded::RoundedCornersElement,
    server::GenesisState,
};

// The render-element type for the standalone (DRM) backend: the
// scene's surface elements plus the built-in default cursor, which is
// a memory-backed element — it cannot be a
// `SpaceRenderElements::Surface`, so the DRM path wraps the scene's
// leaf elements in this enum (Smithay's `render_elements!` pattern,
// as in `anvil`). The nested backend does not use this type: the
// parent compositor draws the cursor there.
//
// The variants are the leaf types, not `SpaceRenderElements` itself:
// the space returns `Surface` elements for layer surfaces and
// `Element(Wrap<...>)` elements for windows, and both convert here.
// (`ImportAll` is only implemented for renderers that also implement
// `ImportMemWl` + `ImportDmaWl`, so those bounds are spelled out
// here and in `drm.rs::render_with`.)
//
// This generic enum is the PIXMAN path's scene type (see
// `drm.rs::collect_drm_elements`): the frame and shadow are
// generic over the renderer since C18, so they live here too —
// the Pixman fallback renders frames and shadows now. The
// rounded-corner variant is still GLES-only (the Pixman path
// rounds through the offscreen round-trip in `pixman_round.rs`,
// which produces plain `Memory` elements, not a variant).
smithay::backend::renderer::element::render_elements! {
    pub DrmRenderElements<R> where R: ImportAll + ImportMem + ImportMemWl + ImportDmaWl;
    Surface=WaylandSurfaceRenderElement<R>,
    Wrapped=Wrap<WaylandSurfaceRenderElement<R>>,
    Memory=MemoryRenderBufferRenderElement<R>,
    /// A surface element clipped to its adoption rect (Stage 4).
    Cropped=CropRenderElement<WaylandSurfaceRenderElement<R>>,
    /// A toplevel window's frame (G2, C18 on Pixman): title bar,
    /// 1px ring, rounded outer corners, button glyphs. Only framed
    /// windows; see `frame::insert_frame_elements`.
    Frame=FrameElement<R>,
    /// A toplevel window's drop shadow (macOS look, C18 on Pixman):
    /// the blurred rounded-rect halo under the frame. Only
    /// normal-state framed windows; see `frame::insert_frame_elements`.
    Shadow=ShadowElement<R>,
    /// A toplevel window's root surface, rounded on the Pixman
    /// path (C18): the offscreen round-trip in `pixman_round.rs`
    /// — the masked memory element, reporting the source surface's
    /// id so the frame insertion matches it. Only roundable
    /// windows; see `drm.rs::collect_drm_elements`.
    PixmanRounded=PixmanRoundedElement<R>,
    /// A surface element wrapped for an in-flight animation (C9):
    /// rescaled about the animated center, then relocated — see
    /// `wrap_animated_elements`.
    AnimSurface=RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<R>>>,
    /// A wrapped surface element, animation-wrapped (C9).
    AnimWrapped=RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<R>>>>,
    /// A clipped adopted element, animation-wrapped (C9).
    AnimCropped=RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<R>>>>,
    /// A frame element, animation-wrapped (C9, C18 on Pixman).
    AnimFrame=RelocateRenderElement<RescaleRenderElement<FrameElement<R>>>,
    /// A shadow element, animation-wrapped (C9, C18 on Pixman).
    AnimShadow=RelocateRenderElement<RescaleRenderElement<ShadowElement<R>>>,
    /// A Pixman-rounded root element, animation-wrapped (C9, C18).
    AnimPixmanRounded=RelocateRenderElement<RescaleRenderElement<PixmanRoundedElement<R>>>,
    /// A layer surface, relocated to its arranged geometry (C12):
    /// Smithay 0.7.0's `Space::render_elements_for_output` places
    /// layer surfaces at their surface-tree origin, ignoring the
    /// LayerMap's arrange position — see `relocate_layer_elements`.
    Layer=RelocateRenderElement<WaylandSurfaceRenderElement<R>>,
    /// A magnifier-wrapped element, cropped to the magnifier region
    /// (C14): the region is the lens / split / docked rect, or the
    /// full output for full-screen zoom — see `apply_magnifier`.
    /// The identity `Rescale` (scale 1.0) keeps this type distinct
    /// from `Thumbnail` (`Crop<Relocate<Rescale<WaylandSurface>>>`):
    /// the macro generates one `From` impl per variant type, so two
    /// variants with the same inner type do not compile.
    MagCropSurface=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<R>>>>>,
    /// A wrapped surface element, magnifier-wrapped and cropped (C14).
    MagCropWrapped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<R>>>>>,
    /// A clipped adopted element, magnifier-wrapped and cropped (C14).
    MagCropCropped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<R>>>>>,
    /// A layer surface, magnifier-wrapped and cropped (C14).
    MagCropLayer=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<WaylandSurfaceRenderElement<R>>>>>,
    /// A frame element, magnifier-wrapped and cropped (C14, C18 on Pixman).
    MagCropFrame=CropRenderElement<RelocateRenderElement<RescaleRenderElement<FrameElement<R>>>>,
    /// A shadow element, magnifier-wrapped and cropped (C14, C18 on Pixman).
    MagCropShadow=CropRenderElement<RelocateRenderElement<RescaleRenderElement<ShadowElement<R>>>>,
    /// A Pixman-rounded root element, magnifier-wrapped and cropped (C14, C18).
    MagCropPixmanRounded=CropRenderElement<RelocateRenderElement<RescaleRenderElement<PixmanRoundedElement<R>>>>,
    /// A magnifier region border / divider (C14): a solid violet bar.
    MagBorder=SolidColorRenderElement,
}

// The render-element type for the DRM backend's GLES path: the same
// scene as `DrmRenderElements`, plus the rounded-corner variant (see
// `rounded.rs`). Concrete (`<=GlesRenderer`) because the rounded
// element is GLES-only — the generic enum above cannot hold it (the
// macro generates a fully generic `RenderElement<R>` impl, and the
// Pixman path has no GLES program to draw with).
smithay::backend::renderer::element::render_elements! {
    pub DrmGlesRenderElements<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Wrapped=Wrap<WaylandSurfaceRenderElement<GlesRenderer>>,
    Memory=MemoryRenderBufferRenderElement<GlesRenderer>,
    /// A surface element clipped to its adoption rect (Stage 4).
    Cropped=CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    /// A toplevel window's root surface, drawn with the rounded-corner
    /// shader (polish surface (b)). Only normal-state windows; see
    /// `drm.rs::collect_drm_elements_gles`.
    Rounded=RoundedCornersElement,
    /// A toplevel window's root surface, drawn with the color-conversion
    /// shader (C17): a surface whose image description differs from the
    /// output's target (PQ/BT.2020 on HDR, sRGB on HDR, ...) passes
    /// through `decide_transform` — see `color::pipeline::ColorElement`
    /// and `drm.rs::collect_drm_elements_gles`.
    ColorSurface=ColorElement,
    /// A color-converted surface element clipped to its adoption rect.
    ColorCropped=CropRenderElement<ColorElement>,
    /// A toplevel window's frame (G2): title bar, 1px ring, rounded
    /// outer corners, button glyphs. Only framed windows; see
    /// `frame::insert_frame_elements`.
    Frame=FrameElement<GlesRenderer>,
    /// A toplevel window's drop shadow (macOS look): the blurred
    /// rounded-rect halo under the frame. Only normal-state framed
    /// windows; see `frame::insert_frame_elements`.
    Shadow=ShadowElement<GlesRenderer>,
    /// The open menu (M2): the rasterized menu surface, above every
    /// scene element. At most one; see `menu::insert_menu_elements`.
    Menu=MenuElement,
    /// The open switcher (C6): the rasterized pill chrome, above the
    /// scene. At most one; see `switcher::insert_switcher_elements`.
    Switcher=crate::switcher::SwitcherElement,
    /// The open overview (C6): the rasterized dim + labels chrome,
    /// above the scene. At most one; see
    /// `overview::insert_overview_elements`.
    Overview=crate::overview::OverviewElement,
    /// The snap preview (C7): the translucent target rect shown
    /// while a window is dragged into a snap zone. At most one; see
    /// `tiling::insert_snap_preview_elements`.
    SnapPreview=crate::tiling::SnapPreviewElement,
    /// A live window thumbnail (C6): a window's surface tree,
    /// constrained into its switcher cell or overview cell. See
    /// `overview::ThumbnailElement`.
    Thumbnail=crate::overview::ThumbnailElement,
    /// A surface element wrapped for an in-flight animation (C9):
    /// rescaled about the animated center, then relocated — see
    /// `wrap_animated_elements`.
    AnimSurface=RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>,
    /// A wrapped surface element, animation-wrapped (C9).
    AnimWrapped=RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<GlesRenderer>>>>,
    /// A clipped adopted element, animation-wrapped (C9).
    AnimCropped=RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>,
    /// A rounded root element, animation-wrapped (C9).
    AnimRounded=RelocateRenderElement<RescaleRenderElement<RoundedCornersElement>>,
    /// A color-converted surface element, animation-wrapped (C9+C17).
    AnimColorSurface=RelocateRenderElement<RescaleRenderElement<ColorElement>>,
    /// A clipped color-converted element, animation-wrapped (C9+C17).
    AnimColorCropped=RelocateRenderElement<RescaleRenderElement<CropRenderElement<ColorElement>>>,
    /// A frame element, animation-wrapped (C9).
    AnimFrame=RelocateRenderElement<RescaleRenderElement<FrameElement<GlesRenderer>>>,
    /// A shadow element, animation-wrapped (C9).
    AnimShadow=RelocateRenderElement<RescaleRenderElement<ShadowElement<GlesRenderer>>>,
    /// A layer surface, relocated to its arranged geometry (C12):
    /// Smithay 0.7.0's `Space::render_elements_for_output` places
    /// layer surfaces at their surface-tree origin, ignoring the
    /// LayerMap's arrange position — see `relocate_layer_elements`.
    Layer=RelocateRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    /// A magnifier-wrapped element, cropped to the magnifier region
    /// (C14): the region is the lens / split / docked rect, or the
    /// full output for full-screen zoom — see `apply_magnifier`.
    /// The identity `Rescale` (scale 1.0) keeps this type distinct
    /// from `Thumbnail` (`Crop<Relocate<Rescale<WaylandSurface>>>`):
    /// the macro generates one `From` impl per variant type, so two
    /// variants with the same inner type do not compile.
    MagCropSurface=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A wrapped surface element, magnifier-wrapped and cropped (C14).
    MagCropWrapped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A clipped adopted element, magnifier-wrapped and cropped (C14).
    MagCropCropped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A rounded root element, magnifier-wrapped and cropped (C14).
    MagCropRounded=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RoundedCornersElement>>>,
    /// A color-converted root element, magnifier-wrapped and cropped (C14+C17).
    MagCropColorSurface=CropRenderElement<RelocateRenderElement<RescaleRenderElement<ColorElement>>>,
    /// A clipped color-converted element, magnifier-wrapped and cropped (C14+C17).
    MagCropColorCropped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<CropRenderElement<ColorElement>>>>,
    /// A frame element, magnifier-wrapped and cropped (C14).
    MagCropFrame=CropRenderElement<RelocateRenderElement<RescaleRenderElement<FrameElement<GlesRenderer>>>>,
    /// A shadow element, magnifier-wrapped and cropped (C14).
    MagCropShadow=CropRenderElement<RelocateRenderElement<RescaleRenderElement<ShadowElement<GlesRenderer>>>>,
    /// A layer surface, magnifier-wrapped and cropped (C14).
    MagCropLayer=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A magnifier region border / divider (C14): a solid violet bar.
    MagBorder=SolidColorRenderElement,
}

/// Wrap one scene element for an in-flight animation (C9): rescale
/// it about `origin` by `scale`, then relocate it by `offset` (see
/// `wrap_animated_elements`). Implemented per scene enum because the
/// wrappable leaf types differ — the Pixman scene never holds a
/// rounded, frame, or shadow element. Non-wrappable elements (menu,
/// switcher, overview, snap preview, cursor, memory cursor) are
/// returned unchanged.
pub trait WrapAnimated: Element {
    fn wrap_animated(
        self,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
        offset: Point<i32, Physical>,
    ) -> Self;
    /// Whether this element is a frame or shadow: those ride with
    /// their window's run even though they carry fresh buffer ids
    /// (see `wrap_animated_elements`).
    fn is_frame_or_shadow(&self) -> bool {
        false
    }
}

/// Rescale `element` about `origin` by `scale`, then relocate it by
/// `offset` — the per-element half of Pass B (see
/// `wrap_animated_elements`).
fn wrap_leaf<E: Element>(
    element: E,
    origin: Point<i32, Physical>,
    scale: Scale<f64>,
    offset: Point<i32, Physical>,
) -> RelocateRenderElement<RescaleRenderElement<E>> {
    RelocateRenderElement::from_element(
        RescaleRenderElement::from_element(element, origin, scale),
        offset,
        Relocate::Relative,
    )
}

/// Relocate a layer-surface element to its arranged geometry (C12).
/// Implemented per scene enum because the wrappable leaf types
/// differ — the same shape as `WrapAnimated`. Only the plain
/// `Surface` variant is ever a layer surface (the space returns
/// `Surface` elements for layers); every other variant passes
/// through unchanged.
pub trait RelocateLayer: Element {
    fn relocate_layer(self, offset: Point<i32, Physical>) -> Self;
}

impl RelocateLayer for NestedRenderElements {
    fn relocate_layer(self, offset: Point<i32, Physical>) -> Self {
        match self {
            Self::Surface(el) => Self::Layer(RelocateRenderElement::from_element(
                el,
                offset,
                Relocate::Relative,
            )),
            other => other,
        }
    }
}

impl RelocateLayer for DrmGlesRenderElements {
    fn relocate_layer(self, offset: Point<i32, Physical>) -> Self {
        match self {
            Self::Surface(el) => Self::Layer(RelocateRenderElement::from_element(
                el,
                offset,
                Relocate::Relative,
            )),
            other => other,
        }
    }
}

impl<R: ImportAll + ImportMem + ImportMemWl + ImportDmaWl> RelocateLayer for DrmRenderElements<R>
where
    R::TextureId: Clone + 'static,
{
    fn relocate_layer(self, offset: Point<i32, Physical>) -> Self {
        match self {
            Self::Surface(el) => Self::Layer(RelocateRenderElement::from_element(
                el,
                offset,
                Relocate::Relative,
            )),
            other => other,
        }
    }
}

impl WrapAnimated for DrmGlesRenderElements {
    fn wrap_animated(
        self,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
        offset: Point<i32, Physical>,
    ) -> Self {
        match self {
            Self::Surface(el) => Self::AnimSurface(wrap_leaf(el, origin, scale, offset)),
            Self::Wrapped(el) => Self::AnimWrapped(wrap_leaf(el, origin, scale, offset)),
            Self::Cropped(el) => Self::AnimCropped(wrap_leaf(el, origin, scale, offset)),
            Self::Rounded(el) => Self::AnimRounded(wrap_leaf(el, origin, scale, offset)),
            Self::ColorSurface(el) => Self::AnimColorSurface(wrap_leaf(el, origin, scale, offset)),
            Self::ColorCropped(el) => Self::AnimColorCropped(wrap_leaf(el, origin, scale, offset)),
            Self::Frame(el) => Self::AnimFrame(wrap_leaf(el, origin, scale, offset)),
            Self::Shadow(el) => Self::AnimShadow(wrap_leaf(el, origin, scale, offset)),
            other => other,
        }
    }

    fn is_frame_or_shadow(&self) -> bool {
        matches!(self, Self::Frame(_) | Self::Shadow(_))
    }
}

impl WrapAnimated for NestedRenderElements {
    fn wrap_animated(
        self,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
        offset: Point<i32, Physical>,
    ) -> Self {
        match self {
            Self::Surface(el) => Self::AnimSurface(wrap_leaf(el, origin, scale, offset)),
            Self::Wrapped(el) => Self::AnimWrapped(wrap_leaf(el, origin, scale, offset)),
            Self::Cropped(el) => Self::AnimCropped(wrap_leaf(el, origin, scale, offset)),
            Self::Rounded(el) => Self::AnimRounded(wrap_leaf(el, origin, scale, offset)),
            Self::ColorSurface(el) => Self::AnimColorSurface(wrap_leaf(el, origin, scale, offset)),
            Self::ColorCropped(el) => Self::AnimColorCropped(wrap_leaf(el, origin, scale, offset)),
            Self::Frame(el) => Self::AnimFrame(wrap_leaf(el, origin, scale, offset)),
            Self::Shadow(el) => Self::AnimShadow(wrap_leaf(el, origin, scale, offset)),
            other => other,
        }
    }

    fn is_frame_or_shadow(&self) -> bool {
        matches!(self, Self::Frame(_) | Self::Shadow(_))
    }
}

impl<R: ImportAll + ImportMem + ImportMemWl + ImportDmaWl> WrapAnimated for DrmRenderElements<R>
where
    R::TextureId: Clone + 'static,
{
    fn wrap_animated(
        self,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
        offset: Point<i32, Physical>,
    ) -> Self {
        match self {
            Self::Surface(el) => Self::AnimSurface(wrap_leaf(el, origin, scale, offset)),
            Self::Wrapped(el) => Self::AnimWrapped(wrap_leaf(el, origin, scale, offset)),
            Self::Cropped(el) => Self::AnimCropped(wrap_leaf(el, origin, scale, offset)),
            Self::Frame(el) => Self::AnimFrame(wrap_leaf(el, origin, scale, offset)),
            Self::Shadow(el) => Self::AnimShadow(wrap_leaf(el, origin, scale, offset)),
            Self::PixmanRounded(el) => {
                Self::AnimPixmanRounded(wrap_leaf(el, origin, scale, offset))
            }
            other => other,
        }
    }

    fn is_frame_or_shadow(&self) -> bool {
        matches!(self, Self::Frame(_) | Self::Shadow(_))
    }
}

/// Pass B (C9): wrap every element belonging to a transform-animating
/// window in `Relocate<Rescale<...>>` around its animated center, so
/// the whole window — surface tree, adopted content, frame, shadow,
/// and separately-collected popups — scales and slides as one. Runs
/// last, after the menu / switcher / overview / snap insertions, so
/// those stay untransformed.
///
/// A window's elements form one contiguous run in the scene list
/// (the space's per-window run, the adopted splice directly before
/// it, the frame and shadow directly after its root), so the pass
/// walks the list once, tracking the current run's transform: an
/// element whose id belongs to an animating window is wrapped and
/// starts/continues its run; a frame or shadow directly after a
/// wrapped element rides with that run (they carry fresh buffer
/// ids, not the window's surface id); anything else passes through
/// unwrapped and ends the run. Locked / overview: the transform
/// map is empty (see `animated_transforms_for_output`) and the
/// list passes through untouched.
pub fn wrap_animated_elements<E: WrapAnimated>(
    state: &GenesisState,
    elements: Vec<E>,
    output: &smithay::output::Output,
    scale: f64,
) -> Vec<E> {
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let by_id = state.animated_transforms_for_output(output_geo, scale);
    if by_id.is_empty() {
        return elements;
    }
    let mut out = Vec::with_capacity(elements.len());
    let mut current: Option<AnimatedTransform> = None;
    for element in elements {
        if let Some(transform) = by_id.get(element.id()) {
            let transform = *transform;
            current = Some(transform);
            out.push(element.wrap_animated(transform.0, transform.1, transform.2));
        } else if element.is_frame_or_shadow() {
            match current {
                Some(transform) => {
                    out.push(element.wrap_animated(transform.0, transform.1, transform.2));
                }
                None => out.push(element),
            }
        } else {
            current = None;
            out.push(element);
        }
    }
    out
}

/// Wrap an element in the magnifier transform (C14), mirroring
/// `WrapAnimated`: rescale about `origin` by the zoom, relocate by
/// `offset`, and crop to `region` — the lens / split / docked rect,
/// or the full output for full-screen zoom. `None` when the
/// transformed element does not intersect the region at all (it
/// contributes nothing to the magnified view). Implemented per scene
/// enum because the wrappable leaf types differ.
///
/// There is deliberately no transform-only variant: a
/// `Relocate<Rescale<Leaf>>` magnifier variant would have the same
/// type as the animation variant for that leaf, and the
/// `render_elements!` macro generates one `From` impl per variant
/// type, so two variants with the same inner type do not compile.
/// The crop is what distinguishes the magnifier wrappers.
pub trait WrapMagnified: Element {
    fn wrap_magnified_crop(
        self,
        origin: Point<i32, Physical>,
        zoom: Scale<f64>,
        offset: Point<i32, Physical>,
        region: Rectangle<i32, Physical>,
        output_scale: Scale<f64>,
    ) -> Option<Self>
    where
        Self: Sized;
    /// Whether this element renders at normal scale above the
    /// magnified scene: compositor chrome (menu, switcher,
    /// overview, snap preview, thumbnails) and in-flight
    /// animations, which are transient and never magnified in v1.
    /// The default (false) means the element is magnified.
    fn is_magnifier_passthrough(&self) -> bool {
        false
    }
}

impl WrapMagnified for DrmGlesRenderElements {
    fn wrap_magnified_crop(
        self,
        origin: Point<i32, Physical>,
        zoom: Scale<f64>,
        offset: Point<i32, Physical>,
        region: Rectangle<i32, Physical>,
        output_scale: Scale<f64>,
    ) -> Option<Self> {
        Some(match self {
            Self::Surface(el) => {
                // The identity Rescale (scale 1.0) keeps this type
                // distinct from `Thumbnail` — see the `MagCropSurface`
                // comment on the enum.
                let identity =
                    RescaleRenderElement::from_element(el, Point::from((0, 0)), Scale::from(1.0));
                Self::MagCropSurface(CropRenderElement::from_element(
                    wrap_leaf(identity, origin, zoom, offset),
                    output_scale,
                    region,
                )?)
            }
            Self::Wrapped(el) => Self::MagCropWrapped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Cropped(el) => Self::MagCropCropped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Rounded(el) => Self::MagCropRounded(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::ColorSurface(el) => Self::MagCropColorSurface(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::ColorCropped(el) => Self::MagCropColorCropped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Frame(el) => Self::MagCropFrame(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Shadow(el) => Self::MagCropShadow(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Layer(el) => Self::MagCropLayer(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            other => other,
        })
    }

    fn is_magnifier_passthrough(&self) -> bool {
        matches!(
            self,
            Self::Menu(_)
                | Self::Switcher(_)
                | Self::Overview(_)
                | Self::SnapPreview(_)
                | Self::Thumbnail(_)
                | Self::AnimSurface(_)
                | Self::AnimWrapped(_)
                | Self::AnimCropped(_)
                | Self::AnimRounded(_)
                | Self::AnimColorSurface(_)
                | Self::AnimColorCropped(_)
                | Self::AnimFrame(_)
                | Self::AnimShadow(_)
                | Self::Memory(_)
                | Self::MagCropSurface(_)
                | Self::MagCropWrapped(_)
                | Self::MagCropCropped(_)
                | Self::MagCropRounded(_)
                | Self::MagCropColorSurface(_)
                | Self::MagCropColorCropped(_)
                | Self::MagCropFrame(_)
                | Self::MagCropShadow(_)
                | Self::MagCropLayer(_)
                | Self::MagBorder(_)
        )
    }
}

impl WrapMagnified for NestedRenderElements {
    fn wrap_magnified_crop(
        self,
        origin: Point<i32, Physical>,
        zoom: Scale<f64>,
        offset: Point<i32, Physical>,
        region: Rectangle<i32, Physical>,
        output_scale: Scale<f64>,
    ) -> Option<Self> {
        Some(match self {
            Self::Surface(el) => {
                let identity =
                    RescaleRenderElement::from_element(el, Point::from((0, 0)), Scale::from(1.0));
                Self::MagCropSurface(CropRenderElement::from_element(
                    wrap_leaf(identity, origin, zoom, offset),
                    output_scale,
                    region,
                )?)
            }
            Self::Wrapped(el) => Self::MagCropWrapped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Cropped(el) => Self::MagCropCropped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Rounded(el) => Self::MagCropRounded(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::ColorSurface(el) => Self::MagCropColorSurface(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::ColorCropped(el) => Self::MagCropColorCropped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Frame(el) => Self::MagCropFrame(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Shadow(el) => Self::MagCropShadow(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Layer(el) => Self::MagCropLayer(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            other => other,
        })
    }

    fn is_magnifier_passthrough(&self) -> bool {
        matches!(
            self,
            Self::Menu(_)
                | Self::Switcher(_)
                | Self::Overview(_)
                | Self::SnapPreview(_)
                | Self::Thumbnail(_)
                | Self::AnimSurface(_)
                | Self::AnimWrapped(_)
                | Self::AnimCropped(_)
                | Self::AnimRounded(_)
                | Self::AnimColorSurface(_)
                | Self::AnimColorCropped(_)
                | Self::AnimFrame(_)
                | Self::AnimShadow(_)
                | Self::Memory(_)
                | Self::MagCropSurface(_)
                | Self::MagCropWrapped(_)
                | Self::MagCropCropped(_)
                | Self::MagCropRounded(_)
                | Self::MagCropColorSurface(_)
                | Self::MagCropColorCropped(_)
                | Self::MagCropFrame(_)
                | Self::MagCropShadow(_)
                | Self::MagCropLayer(_)
                | Self::MagBorder(_)
        )
    }
}

impl<R: ImportAll + ImportMem + ImportMemWl + ImportDmaWl> WrapMagnified for DrmRenderElements<R>
where
    R::TextureId: Clone + 'static,
{
    fn wrap_magnified_crop(
        self,
        origin: Point<i32, Physical>,
        zoom: Scale<f64>,
        offset: Point<i32, Physical>,
        region: Rectangle<i32, Physical>,
        output_scale: Scale<f64>,
    ) -> Option<Self> {
        Some(match self {
            Self::Surface(el) => {
                let identity =
                    RescaleRenderElement::from_element(el, Point::from((0, 0)), Scale::from(1.0));
                Self::MagCropSurface(CropRenderElement::from_element(
                    wrap_leaf(identity, origin, zoom, offset),
                    output_scale,
                    region,
                )?)
            }
            Self::Wrapped(el) => Self::MagCropWrapped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Cropped(el) => Self::MagCropCropped(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Frame(el) => Self::MagCropFrame(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Shadow(el) => Self::MagCropShadow(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::PixmanRounded(el) => Self::MagCropPixmanRounded(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            Self::Layer(el) => Self::MagCropLayer(CropRenderElement::from_element(
                wrap_leaf(el, origin, zoom, offset),
                output_scale,
                region,
            )?),
            other => other,
        })
    }

    fn is_magnifier_passthrough(&self) -> bool {
        matches!(
            self,
            Self::AnimSurface(_)
                | Self::AnimWrapped(_)
                | Self::AnimCropped(_)
                | Self::AnimFrame(_)
                | Self::AnimShadow(_)
                | Self::AnimPixmanRounded(_)
                | Self::Memory(_)
                | Self::MagCropSurface(_)
                | Self::MagCropWrapped(_)
                | Self::MagCropCropped(_)
                | Self::MagCropFrame(_)
                | Self::MagCropShadow(_)
                | Self::MagCropPixmanRounded(_)
                | Self::MagCropLayer(_)
                | Self::MagBorder(_)
        )
    }
}

/// The magnifier region's border (C14): a 2px violet outline around
/// the lens, a divider on the split / docked boundary. The border
/// sits above the magnified scene and below the chrome.
fn magnifier_border_rects(
    mode: MagnifierMode,
    region: Rectangle<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    let t = MAGNIFIER_BORDER_THICKNESS;
    match mode {
        MagnifierMode::Lens => vec![
            Rectangle::new(region.loc, Size::from((region.size.w, t))),
            Rectangle::new(
                Point::from((region.loc.x, region.loc.y + region.size.h - t)),
                Size::from((region.size.w, t)),
            ),
            Rectangle::new(region.loc, Size::from((t, region.size.h))),
            Rectangle::new(
                Point::from((region.loc.x + region.size.w - t, region.loc.y)),
                Size::from((t, region.size.h)),
            ),
        ],
        // The divider is centred on the region's boundary: the
        // bottom edge of the top half (split) / the top edge of
        // the strip (docked).
        MagnifierMode::Split => vec![Rectangle::new(
            Point::from((region.loc.x, region.loc.y + region.size.h - t / 2)),
            Size::from((region.size.w, t)),
        )],
        MagnifierMode::Docked => vec![Rectangle::new(
            Point::from((region.loc.x, region.loc.y - t / 2)),
            Size::from((region.size.w, t)),
        )],
        MagnifierMode::Fullscreen => Vec::new(),
    }
}

/// The magnifier present pass (C14): rebuild the scene list so the
/// magnified view is what presents. Runs last, after the animation
/// wrap, in both backends — the collectors call it (see
/// `apply_magnifier_with_recollect`); captures and screencopy never
/// call it, so they keep the unmagnified scene.
///
/// The merged list is front-to-back: chrome + animations at normal
/// scale, then the border, then the magnified scene, then (regional
/// modes only) the normal scene underneath. The magnifier is a
/// no-op when disabled, locked, or the overview is open — the list
/// passes through untouched.
///
/// `normal` is a second, independent collection of the same scene
/// (regional modes only): the magnified copies and the normal
/// copies are different values of the same elements, and the
/// element types are not `Clone`, so the pass cannot duplicate the
/// list itself. Full-screen needs no normal copy (the magnified
/// scene, cropped to the full output, replaces the whole output).
/// A regional mode with no `normal` (the recollect failed)
/// presents unmagnified rather than a broken scene.
pub fn apply_magnifier<E: WrapMagnified + From<SolidColorRenderElement>>(
    state: &GenesisState,
    elements: Vec<E>,
    normal: Option<Vec<E>>,
    output: &smithay::output::Output,
    scale: f64,
) -> Vec<E> {
    if !state.accessibility.magnifier_enabled || state.is_locked() || state.overview.is_some() {
        return elements;
    }
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let output_scale = Scale::from(scale);
    // Pointer: global logical → output-local logical → physical.
    let pointer_local = state.pointer_location - output_geo.loc.to_f64();
    let pointer_phys = Point::<i32, Physical>::from((
        (pointer_local.x * scale).round() as i32,
        (pointer_local.y * scale).round() as i32,
    ));
    let output_phys = Size::<i32, Physical>::from((
        (output_geo.size.w as f64 * scale).round() as i32,
        (output_geo.size.h as f64 * scale).round() as i32,
    ));
    let t = state
        .accessibility
        .magnifier_transform(pointer_phys, output_phys);
    let mode = state.accessibility.magnifier_mode;
    // Regional modes need the normal copy; full-screen crops to
    // the whole output instead.
    let region = match (t.region, normal) {
        (Some(region), Some(normal)) => {
            return apply_magnifier_regional(state, elements, normal, output_scale, t, region, mode)
        }
        (Some(_), None) => return elements,
        (None, _) => Rectangle::new(Point::from((0, 0)), output_phys),
    };
    let mut out: Vec<E> = Vec::with_capacity(elements.len());
    for element in elements {
        if element.is_magnifier_passthrough() {
            out.push(element);
        } else if let Some(wrapped) =
            element.wrap_magnified_crop(t.origin, t.scale, t.offset, region, output_scale)
        {
            out.push(wrapped);
        }
    }
    out
}

/// The regional half of `apply_magnifier` (lens / split / docked):
/// the merged list is chrome, then the border, then the magnified
/// scene (cropped to the region), then the normal scene underneath.
fn apply_magnifier_regional<E: WrapMagnified + From<SolidColorRenderElement>>(
    state: &GenesisState,
    elements: Vec<E>,
    normal: Vec<E>,
    output_scale: Scale<f64>,
    t: crate::accessibility::MagnifierTransform,
    region: Rectangle<i32, Physical>,
    mode: MagnifierMode,
) -> Vec<E> {
    let _ = state;
    let mut out: Vec<E> = Vec::with_capacity(elements.len() + normal.len() + 4);
    // The magnifiable half, wrapped; the passthrough half goes to
    // the front of the merged list at normal scale.
    let mut magnified: Vec<E> = Vec::with_capacity(elements.len());
    for element in elements {
        if element.is_magnifier_passthrough() {
            out.push(element);
        } else if let Some(wrapped) =
            element.wrap_magnified_crop(t.origin, t.scale, t.offset, region, output_scale)
        {
            magnified.push(wrapped);
        }
    }
    // The border, above the magnified scene, below the chrome.
    let (r, g, b) = MAGNIFIER_BORDER_RGB;
    let color = Color32F::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0);
    for rect in magnifier_border_rects(mode, region) {
        out.push(E::from(SolidColorRenderElement::new(
            Id::new(),
            rect,
            CommitCounter::default(),
            color,
            Kind::Unspecified,
        )));
    }
    out.append(&mut magnified);
    // The normal scene underneath: chrome is already at the front,
    // so it is filtered out here, and an element entirely inside
    // the region contributes only its magnified copy — its normal
    // copy would only show unzoomed pixels through transparent
    // magnified content.
    for element in normal {
        if element.is_magnifier_passthrough() {
            continue;
        }
        let geo = element.geometry(output_scale);
        if geo.intersection(region) == Some(geo) {
            continue;
        }
        out.push(element);
    }
    out
}

/// Apply the magnifier at the end of a collector (C14): when the
/// magnifier is active, regional modes re-collect the scene for
/// the normal copy (full-screen needs none — see
/// `apply_magnifier`); when it is inactive, locked, or the
/// overview is open, the list passes through untouched and the
/// recollect never runs. A failed recollect presents unmagnified.
pub fn apply_magnifier_with_recollect<E: WrapMagnified + From<SolidColorRenderElement>>(
    state: &mut GenesisState,
    elements: Vec<E>,
    output: &smithay::output::Output,
    scale: f64,
    recollect: impl FnOnce(&mut GenesisState) -> Result<Vec<E>, Box<dyn std::error::Error>>,
) -> Vec<E> {
    if !state.accessibility.magnifier_enabled || state.is_locked() || state.overview.is_some() {
        return elements;
    }
    let normal = if state.accessibility.magnifier_mode.is_regional() {
        recollect(state).ok()
    } else {
        None
    };
    apply_magnifier(state, elements, normal, output, scale)
}

/// Relocate every layer-surface element in `elements` to its
/// arranged geometry (C12).
///
/// Smithay 0.7.0's `Space::render_elements_for_output` places layer
/// surfaces at their surface-tree origin (`surface.bbox().loc` plus
/// the output location), ignoring the LayerMap's arrange position —
/// so a bottom-anchored OSK (arranged at (320, 600)) rendered at
/// (0, 0), and a bottom-anchored dock at (0, 0) too (its pixels were
/// never asserted, so the dock check never caught it). Input
/// hit-testing and the drag highlight use `layer_geometry` directly
/// and were never affected.
///
/// The fix is applied here, right after the space collection and
/// before the rest of the pipeline (rounding, frames, animations),
/// so every later pass sees the corrected positions. The delta is
/// the arranged location minus the surface-tree origin, in physical
/// pixels at the output's scale; elements that are not layer
/// surfaces pass through untouched, and a layer already at its
/// arranged position (delta zero) is left alone.
pub fn relocate_layer_elements<E: RelocateLayer>(
    elements: Vec<E>,
    output: &smithay::output::Output,
    scale: f64,
) -> Vec<E> {
    let layer_map = layer_map_for_output(output);
    let mut deltas = std::collections::HashMap::new();
    for layer in layer_map.layers() {
        let Some(geometry) = layer_map.layer_geometry(layer) else {
            continue;
        };
        let delta = geometry.loc - layer.bbox().loc;
        if delta == Point::from((0, 0)) {
            continue;
        }
        deltas.insert(
            Id::from_wayland_resource(layer.wl_surface()),
            delta.to_physical_precise_round(scale),
        );
    }
    if deltas.is_empty() {
        return elements;
    }
    elements
        .into_iter()
        .map(|element| match deltas.get(element.id()) {
            Some(delta) => element.relocate_layer(*delta),
            None => element,
        })
        .collect()
}

/// Pass A (C9): for each window with a transform animation in
/// flight, replace its space elements with a fresh render of its
/// surface tree at the animated alpha. The fresh elements are
/// `Wrap`ped, like the space's own, so the rounding swap that
/// follows still matches the root (by id) and the rounded element
/// inherits the animated alpha (`wrapped.alpha()`).
///
/// The replacement is by element id (`animated_element_ids`): the
/// window's run is removed and the fresh list spliced at the run's
/// start, so stacking order is preserved. The fresh render's
/// location is the window's render location in the output's local
/// space, in physical pixels — the same conversion the space uses
/// (render location minus the output origin, scaled). A window
/// that contributed no elements to this output's scene (off-output,
/// or no buffer yet) is skipped: the fresh render would place
/// elements the space filtered out. Locked / overview: the pass is
/// a no-op (the lock scene and the overview replace the windows).
/// Geometry animations do not re-render here — they render at full
/// alpha and move by configure (`frame_for` is transform-only).
pub fn re_render_animated_windows<E, R>(
    state: &GenesisState,
    renderer: &mut R,
    elements: Vec<E>,
    output: &smithay::output::Output,
    scale: f64,
) -> Vec<E>
where
    E: Element + From<Wrap<WaylandSurfaceRenderElement<R>>>,
    R: Renderer + ImportAll,
    R::TextureId: Clone + 'static,
{
    if state.is_locked() || state.overview.is_some() {
        return elements;
    }
    let now = Instant::now();
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let mut out = elements;
    for record in state.registry.records() {
        let Some(frame) = state.animations.frame_for(record.id, now) else {
            continue;
        };
        let window = &record.window;
        let Some(location) = state.space.element_location(window) else {
            continue;
        };
        let render_loc = location - window.geometry().loc - output_geo.loc;
        let physical_loc = render_loc.to_physical_precise_round(Scale::from(scale));
        let fresh: Vec<Wrap<WaylandSurfaceRenderElement<R>>> =
            window.render_elements(renderer, physical_loc, Scale::from(scale), frame.alpha);
        if fresh.is_empty() {
            continue;
        }
        let ids: HashSet<Id> = state.animated_element_ids(record.id);
        let taken = std::mem::take(&mut out);
        let mut kept = Vec::with_capacity(taken.len());
        let mut first: Option<usize> = None;
        for element in taken {
            if ids.contains(element.id()) {
                if first.is_none() {
                    first = Some(kept.len());
                }
            } else {
                kept.push(element);
            }
        }
        let Some(at) = first else {
            // The window contributed no elements to this output's
            // scene — nothing to replace (see above); restore the
            // list untouched.
            out = kept;
            continue;
        };
        let fresh: Vec<E> = fresh.into_iter().map(E::from).collect();
        kept.splice(at..at, fresh);
        out = kept;
    }
    out
}

// The render-element type for the nested (winit) backend: the scene's
// surface elements plus the clipped adopted elements. The `Memory`
// variant is capture-only (C1): the presented nested scene never
// draws a memory-backed cursor (the parent compositor draws it), but
// the screencopy cursor capture renders the default cursor element
// alone, and that element is memory-backed — without this variant
// the capture path cannot name it. (A plain comment, not a doc
// comment: rustdoc does not generate documentation for macro
// invocations.)
//
// Concrete (`<=GlesRenderer`): the nested backend is GLES-only, and
// the rounded variant needs a concrete renderer type (see above).
smithay::backend::renderer::element::render_elements! {
    pub NestedRenderElements<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Wrapped=Wrap<WaylandSurfaceRenderElement<GlesRenderer>>,
    /// The default cursor element, memory-backed — screencopy cursor
    /// capture only (C1); the presented nested scene never uses it.
    Memory=MemoryRenderBufferRenderElement<GlesRenderer>,
    /// A surface element clipped to its adoption rect (Stage 4).
    Cropped=CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    /// A toplevel window's root surface, drawn with the rounded-corner
    /// shader (polish surface (b)). Only normal-state windows; see
    /// `backend.rs::collect_nested_elements`.
    Rounded=RoundedCornersElement,
    /// A toplevel window's root surface, drawn with the color-conversion
    /// shader (C17): a surface whose image description differs from the
    /// output's target (PQ/BT.2020 on HDR, sRGB on HDR, ...) passes
    /// through `decide_transform` — see `color::pipeline::ColorElement`
    /// and `drm.rs::collect_drm_elements_gles`.
    ColorSurface=ColorElement,
    /// A color-converted surface element clipped to its adoption rect.
    ColorCropped=CropRenderElement<ColorElement>,
    /// A toplevel window's frame (G2): title bar, 1px ring, rounded
    /// outer corners, button glyphs. Only framed windows; see
    /// `frame::insert_frame_elements`.
    Frame=FrameElement<GlesRenderer>,
    /// A toplevel window's drop shadow (macOS look): the blurred
    /// rounded-rect halo under the frame. Only normal-state framed
    /// windows; see `frame::insert_frame_elements`.
    Shadow=ShadowElement<GlesRenderer>,
    /// The open menu (M2): the rasterized menu surface, above every
    /// scene element. At most one; see `menu::insert_menu_elements`.
    Menu=MenuElement,
    /// The open switcher (C6): the rasterized pill chrome, above the
    /// scene. At most one; see `switcher::insert_switcher_elements`.
    Switcher=crate::switcher::SwitcherElement,
    /// The open overview (C6): the rasterized dim + labels chrome,
    /// above the scene. At most one; see
    /// `overview::insert_overview_elements`.
    Overview=crate::overview::OverviewElement,
    /// The snap preview (C7): the translucent target rect shown
    /// while a window is dragged into a snap zone. At most one; see
    /// `tiling::insert_snap_preview_elements`.
    SnapPreview=crate::tiling::SnapPreviewElement,
    /// A live window thumbnail (C6): a window's surface tree,
    /// constrained into its switcher cell or overview cell. See
    /// `overview::ThumbnailElement`.
    Thumbnail=crate::overview::ThumbnailElement,
    /// A surface element wrapped for an in-flight animation (C9):
    /// rescaled about the animated center, then relocated — see
    /// `wrap_animated_elements`.
    AnimSurface=RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>,
    /// A wrapped surface element, animation-wrapped (C9).
    AnimWrapped=RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<GlesRenderer>>>>,
    /// A clipped adopted element, animation-wrapped (C9).
    AnimCropped=RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>,
    /// A rounded root element, animation-wrapped (C9).
    AnimRounded=RelocateRenderElement<RescaleRenderElement<RoundedCornersElement>>,
    /// A color-converted surface element, animation-wrapped (C9+C17).
    AnimColorSurface=RelocateRenderElement<RescaleRenderElement<ColorElement>>,
    /// A clipped color-converted element, animation-wrapped (C9+C17).
    AnimColorCropped=RelocateRenderElement<RescaleRenderElement<CropRenderElement<ColorElement>>>,
    /// A frame element, animation-wrapped (C9).
    AnimFrame=RelocateRenderElement<RescaleRenderElement<FrameElement<GlesRenderer>>>,
    /// A shadow element, animation-wrapped (C9).
    AnimShadow=RelocateRenderElement<RescaleRenderElement<ShadowElement<GlesRenderer>>>,
    /// A layer surface, relocated to its arranged geometry (C12):
    /// Smithay 0.7.0's `Space::render_elements_for_output` places
    /// layer surfaces at their surface-tree origin, ignoring the
    /// LayerMap's arrange position — see `relocate_layer_elements`.
    Layer=RelocateRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    /// A magnifier-wrapped element, cropped to the magnifier region
    /// (C14): the region is the lens / split / docked rect, or the
    /// full output for full-screen zoom — see `apply_magnifier`.
    /// The identity `Rescale` (scale 1.0) keeps this type distinct
    /// from `Thumbnail` (`Crop<Relocate<Rescale<WaylandSurface>>>`):
    /// the macro generates one `From` impl per variant type, so two
    /// variants with the same inner type do not compile.
    MagCropSurface=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A wrapped surface element, magnifier-wrapped and cropped (C14).
    MagCropWrapped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<Wrap<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A clipped adopted element, magnifier-wrapped and cropped (C14).
    MagCropCropped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<CropRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A rounded root element, magnifier-wrapped and cropped (C14).
    MagCropRounded=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RoundedCornersElement>>>,
    /// A color-converted root element, magnifier-wrapped and cropped (C14+C17).
    MagCropColorSurface=CropRenderElement<RelocateRenderElement<RescaleRenderElement<ColorElement>>>,
    /// A clipped color-converted element, magnifier-wrapped and cropped (C14+C17).
    MagCropColorCropped=CropRenderElement<RelocateRenderElement<RescaleRenderElement<CropRenderElement<ColorElement>>>>,
    /// A frame element, magnifier-wrapped and cropped (C14).
    MagCropFrame=CropRenderElement<RelocateRenderElement<RescaleRenderElement<FrameElement<GlesRenderer>>>>,
    /// A shadow element, magnifier-wrapped and cropped (C14).
    MagCropShadow=CropRenderElement<RelocateRenderElement<RescaleRenderElement<ShadowElement<GlesRenderer>>>>,
    /// A layer surface, magnifier-wrapped and cropped (C14).
    MagCropLayer=CropRenderElement<RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>>>,
    /// A magnifier region border / divider (C14): a solid violet bar.
    MagBorder=SolidColorRenderElement,
}

/// The clipped render elements for every live adoption, one entry per
/// Browser window: the Browser window (for stacking — see
/// [`splice_adopted`]) and the adopted Chromium surface's elements,
/// placed so the Chromium window's GEOMETRY lands at the Browser
/// window's output position plus the rect origin (see
/// [`GenesisState::adopted_buffer_origin`]: the surface tree is
/// positioned by its buffer origin, so the geometry offset is
/// subtracted first) and cropped to the rect (global compositor
/// coordinates, scaled to physical pixels by `scale`).
///
/// `output_geo` is the target output's geometry in global logical
/// space (P3 — extend): only adoptions whose global rect overlaps
/// the output are collected, and their location + clip are
/// translated by `-output_geo.loc` into the output's local space
/// (the DRM compositor renders each output's framebuffer in local
/// coordinates). A Browser window straddling the shared edge
/// contributes its adopted content to both outputs' scenes, each
/// clipped to its own half.
///
/// An adoption whose Browser window is not mapped, or whose Chromium
/// surface has not committed a buffer yet, contributes an empty
/// element list — it renders nothing this frame, and renders the
/// moment the surface commits.
pub fn adopted_elements<R: Renderer + ImportAll>(
    state: &GenesisState,
    renderer: &mut R,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<(
    Window,
    Vec<CropRenderElement<WaylandSurfaceRenderElement<R>>>,
)>
where
    R::TextureId: Clone + 'static,
{
    let mut out = Vec::new();
    for adoption in state.adoptions.clone() {
        let Some(browser) = state
            .registry
            .get(adoption.browser_surface_id)
            .map(|record| record.window.clone())
        else {
            continue;
        };
        let Some(chromium) = state
            .registry
            .get(adoption.chromium_surface_id)
            .map(|record| record.toplevel.wl_surface().clone())
        else {
            continue;
        };
        // The surface tree is positioned by its BUFFER origin; the
        // adoption rect names the GEOMETRY origin — subtract the
        // geometry offset so the window itself (not its shadow
        // margins) lands at the rect origin. See
        // `GenesisState::adopted_buffer_origin`.
        let Some(location) = state.adopted_buffer_origin(&adoption) else {
            out.push((browser, Vec::new()));
            continue;
        };
        let Some(clip) = state.adopted_global_rect(&adoption) else {
            out.push((browser, Vec::new()));
            continue;
        };
        // P3: this output only shows the adoption when the adopted
        // rect overlaps it — otherwise the spliced elements would
        // land at the front of a scene whose Browser window is not
        // there at all (see `splice_adopted`'s `unwrap_or(0)`).
        if !clip.overlaps(output_geo) {
            continue;
        }
        // Logical → physical: the element location and the crop rect
        // are both scaled by the output scale, so they agree in the
        // physical space `CropRenderElement::from_element` expects.
        // Both are translated into the output's local space first
        // (P3 — the output's origin in the space is subtracted).
        let local_location = location - output_geo.loc;
        let local_clip = Rectangle::new(clip.loc - output_geo.loc, clip.size);
        let physical_location = Point::<i32, Physical>::from((
            (local_location.x as f64 * scale) as i32,
            (local_location.y as f64 * scale) as i32,
        ));
        let physical_clip = Rectangle::<i32, Physical>::new(
            Point::from((
                (local_clip.loc.x as f64 * scale) as i32,
                (local_clip.loc.y as f64 * scale) as i32,
            )),
            Size::from((
                (local_clip.size.w as f64 * scale) as i32,
                (local_clip.size.h as f64 * scale) as i32,
            )),
        );
        let elements = render_elements_from_surface_tree(
            renderer,
            &chromium,
            physical_location,
            scale,
            // C9: the adopted content fades with its Browser window
            // (the Browser's own tree is re-rendered at the same
            // alpha by Pass A — the two halves of one window).
            state.animated_alpha_for(adoption.browser_surface_id),
            Kind::Unspecified,
        );
        let cropped: Vec<CropRenderElement<WaylandSurfaceRenderElement<R>>> = elements
            .into_iter()
            .filter_map(|element| {
                CropRenderElement::from_element(element, Scale::from(scale), physical_clip)
            })
            .collect();
        out.push((browser, cropped));
    }
    out
}

/// Splice each adoption's clipped elements into the scene's element
/// list immediately above its Browser window's own elements, so the
/// adopted content renders above the Browser chrome it sits inside
/// and below any window stacked above the Browser window.
///
/// The list `render_elements_for_output` returns is front-to-back
/// (`draw_render_elements` reverses it before drawing, so the first
/// element in the list is drawn last — on top). "Above the Browser
/// window" therefore means *before* the Browser window's first
/// element in the list, after the elements of any window stacked
/// above it. The Browser window's elements are identified by the
/// Wayland-resource ids of its surface tree (a surface element's
/// [`Element::id`] is `Id::from_wayland_resource` of its
/// `wl_surface`). An adoption whose Browser window currently
/// contributes no elements (no buffer committed yet) goes at the
/// front instead — topmost until the Browser window commits and the
/// next render splices it into place.
pub fn splice_adopted<E: Element>(mut elements: Vec<E>, adopted: Vec<(Window, Vec<E>)>) -> Vec<E> {
    for (browser, adopted_elements) in adopted {
        if adopted_elements.is_empty() {
            continue;
        }
        let browser_ids = browser_surface_ids(&browser);
        let insert_at = elements
            .iter()
            .position(|element| browser_ids.contains(element.id()))
            .unwrap_or(0);
        elements.splice(insert_at..insert_at, adopted_elements);
    }
    elements
}

/// The Wayland-resource ids of every surface in a window's tree
/// (toplevel + subsurfaces), for [`splice_adopted`].
fn browser_surface_ids(window: &Window) -> Vec<Id> {
    use smithay::wayland::compositor::get_children;
    let Some(surface) = window.wl_surface().map(|surface| surface.into_owned()) else {
        return Vec::new();
    };
    let mut ids = vec![Id::from_wayland_resource(&surface)];
    let mut stack = vec![surface];
    while let Some(parent) = stack.pop() {
        for child in get_children(&parent) {
            ids.push(Id::from_wayland_resource(&child));
            stack.push(child);
        }
    }
    ids
}

/// Element ids belonging to Top/Overlay layer surfaces on `output`
/// (roots + subsurfaces). Generic backdrop blur must sit BELOW
/// these (front-to-back: after them) and must not snapshot them:
/// they are the chrome the blur sits behind (dock/top-bar once
/// they are their own layer surfaces), so including them smears
/// their icons/text into the blurred backdrop — the GF65 dock
/// rainbow (2026-12-13).
pub fn top_overlay_layer_ids(output: &smithay::output::Output) -> HashSet<Id> {
    use smithay::wayland::compositor::get_children;
    let layer_map = layer_map_for_output(output);
    let mut ids = HashSet::new();
    for layer in layer_map.layers() {
        if !matches!(layer.layer(), WlrLayer::Top | WlrLayer::Overlay) {
            continue;
        }
        let mut stack = vec![layer.wl_surface().clone()];
        while let Some(surface) = stack.pop() {
            ids.insert(Id::from_wayland_resource(&surface));
            stack.extend(get_children(&surface));
        }
    }
    ids
}

/// Insert generic backdrop-blur elements below the cursor, popups
/// and Top/Overlay layers, above the rest of the scene.
/// `protected_prefix` is how many leading elements are already
/// known-protected (DRM: cursor + popups from `assemble_drm_scene`;
/// nested: 0, popups are drawn separately above). Front-to-back
/// order: a larger index is lower. The old code inserted at 0 —
/// topmost, over dock icons and the cursor.
pub fn insert_backdrop_blur_elements<E: Element>(
    mut elements: Vec<E>,
    blur: Vec<E>,
    output: &smithay::output::Output,
    protected_prefix: usize,
) -> Vec<E> {
    if blur.is_empty() {
        return elements;
    }
    let protected = top_overlay_layer_ids(output);
    let mut at = protected_prefix.min(elements.len());
    while at < elements.len()
        && (elements[at].kind() == Kind::Cursor || protected.contains(elements[at].id()))
    {
        at += 1;
    }
    elements.splice(at..at, blur);
    elements
}

/// Send `wl_surface.frame` callbacks for a surface tree (copied from
/// Smithay's `minimal` example: the compositor must send frame callbacks
/// after presenting, or clients stall waiting for the next frame).
pub fn send_frames_surface_tree(surface: &WlSurface, time: u32) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_surface, states, &()| {
            for callback in states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .frame_callbacks
                .drain(..)
            {
                callback.done(time);
            }
        },
        |_, _, &()| true,
    );
}

/// The render element for the lock surface on `output`, at the
/// output origin. Used by both backends when locked: the locked
/// scene is this element over the blurred backdrop below it
/// (P1-B — see `blur::ensure_blurred_backdrop`; the backdrop is
/// appended by the collectors, not here), and nothing else (no
/// toplevels, no layers, no adoptions, no popups). When the lock
/// client died without unlocking there is no live lock surface
/// and no backdrop either, and the scene is empty — the backends
/// clear to the background colour and present that.
///
/// Per-output (the lock-quadrant fix): the surface created for
/// `output` renders there at the plain output `scale`. When the
/// client created no surface for this output — the current
/// SevynOS host creates one, for the primary — that surface is
/// scaled to fill this output (`session_lock::lock_fill_scale`:
/// per-axis, so a 1920x1080 surface covers a 3840x2160 TV
/// fullscreen instead of sitting in its top-left quadrant over
/// the clear colour). Exactly one surface renders per output:
/// stacking every lock surface on every output (the old shape)
/// would draw a second output's surface over the first.
pub fn lock_surface_elements<R: Renderer + ImportAll>(
    state: &GenesisState,
    renderer: &mut R,
    output: &smithay::output::Output,
    scale: f64,
) -> Vec<WaylandSurfaceRenderElement<R>>
where
    R::TextureId: Clone + 'static,
{
    let Some((surface, configured)) = state.lock_surface_for_output(output) else {
        return Vec::new();
    };
    let target = state.output_logical_size(output);
    let (scale_x, scale_y) = crate::session_lock::lock_fill_scale(configured, target, scale);
    render_elements_from_surface_tree(
        renderer,
        &surface,
        Point::<i32, Physical>::from((0, 0)),
        Scale::from((scale_x, scale_y)),
        1.0,
        Kind::Unspecified,
    )
}

/// The unlocked scene behind the lock surface, as an element list —
/// the snapshot the blur renders (P1-B, see `blur.rs`): the space's
/// elements (toplevels + layers) with layer surfaces relocated to
/// their arranged geometry and each adoption's clipped Chromium
/// elements spliced above its Browser window — the same base scene
/// the unlocked collectors build, without rounding, frames, popups,
/// menus, or animations. The blur hides that chrome anyway, and the
/// snapshot must not depend on programs compiled lazily on the
/// presented path (the rounded / color programs) or on passes that
/// are no-ops while locked (animations, popups, magnifier).
///
/// Generic over the scene element type `E` so the nested backend
/// and both DRM paths share it: the caller passes the scene enum
/// it already works in. Only ever called while locked, and only
/// from `blur::ensure_blurred_backdrop` — the presented locked
/// scene never contains these elements sharp (they are rendered
/// offscreen and blurred first).
pub fn backdrop_scene_elements<R, E>(
    state: &GenesisState,
    renderer: &mut R,
    output: &smithay::output::Output,
    scale: f64,
) -> Result<Vec<E>, Box<dyn std::error::Error>>
where
    R: Renderer + ImportAll,
    R::TextureId: Clone + 'static,
    E: Element
        + RelocateLayer
        + From<WaylandSurfaceRenderElement<R>>
        + From<Wrap<WaylandSurfaceRenderElement<R>>>
        + From<CropRenderElement<WaylandSurfaceRenderElement<R>>>,
{
    backdrop_scene_elements_inner(state, renderer, output, scale, false)
}

/// Like [`backdrop_scene_elements`] but without Top/Overlay layer
/// surfaces — the generic region-blur snapshot: the chrome the
/// blur sits behind must not be baked into its own backdrop.
pub fn backdrop_scene_elements_excluding_top_overlay<R, E>(
    state: &GenesisState,
    renderer: &mut R,
    output: &smithay::output::Output,
    scale: f64,
) -> Result<Vec<E>, Box<dyn std::error::Error>>
where
    R: Renderer + ImportAll,
    R::TextureId: Clone + 'static,
    E: Element
        + RelocateLayer
        + From<WaylandSurfaceRenderElement<R>>
        + From<Wrap<WaylandSurfaceRenderElement<R>>>
        + From<CropRenderElement<WaylandSurfaceRenderElement<R>>>,
{
    backdrop_scene_elements_inner(state, renderer, output, scale, true)
}

fn backdrop_scene_elements_inner<R, E>(
    state: &GenesisState,
    renderer: &mut R,
    output: &smithay::output::Output,
    scale: f64,
    exclude_top_overlay: bool,
) -> Result<Vec<E>, Box<dyn std::error::Error>>
where
    R: Renderer + ImportAll,
    R::TextureId: Clone + 'static,
    E: Element
        + RelocateLayer
        + From<WaylandSurfaceRenderElement<R>>
        + From<Wrap<WaylandSurfaceRenderElement<R>>>
        + From<CropRenderElement<WaylandSurfaceRenderElement<R>>>,
{
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let space_elements = state
        .space
        .render_elements_for_output(renderer, output, 1.0)?;
    let mut elements: Vec<E> = space_elements
        .into_iter()
        .map(|element| match element {
            smithay::desktop::space::SpaceRenderElements::Surface(element) => E::from(element),
            smithay::desktop::space::SpaceRenderElements::Element(element) => E::from(element),
            smithay::desktop::space::SpaceRenderElements::_GenericCatcher(_) => unreachable!(),
        })
        .collect();
    elements = relocate_layer_elements(elements, output, scale);
    if exclude_top_overlay {
        let protected = top_overlay_layer_ids(output);
        elements.retain(|element| !protected.contains(element.id()));
    }
    let adopted: Vec<(Window, Vec<E>)> = adopted_elements(state, renderer, scale, output_geo)
        .into_iter()
        .map(|(window, cropped)| (window, cropped.into_iter().map(E::from).collect()))
        .collect();
    elements = splice_adopted(elements, adopted);
    Ok(elements)
}

/// Send frame callbacks for every live toplevel and every live layer
/// surface, at the given time. Layer surfaces are clients too: the
/// shell is a layer-shell Background surface, and without a callback
/// after each present it stalls waiting for the next frame — with swap
/// interval 1 the client's second swap blocks forever. Popups are
/// part of their parent's tree walk.
///
/// While locked, only lock surfaces get frame callbacks: a toplevel
/// that never hears `frame` done cannot produce its next frame, which
/// is the other half of "only lock surfaces render" (the presented
/// half is `send_presentation_feedback` below).
pub fn send_frames(state: &GenesisState, time: u32) {
    if state.is_locked() {
        for surface in state.lock_surfaces() {
            send_frames_surface_tree(&surface, time);
        }
        return;
    }
    for surface in state.xdg_shell_state.toplevel_surfaces() {
        send_frames_surface_tree(surface.wl_surface(), time);
    }
    let layer_map = layer_map_for_output(&state.output);
    for layer in layer_map.layers() {
        send_frames_surface_tree(layer.wl_surface(), time);
    }
}

/// Whether a window mapped in the space is released (frame
/// callback + presentation feedback) by `output`'s VBlank:
/// Smithay's own overlap answer (`outputs_for_element`), so mirror
/// (every output at the origin) reports every output and extend
/// reports only the outputs the window actually overlaps.
///
/// An EMPTY reported set falls back to the primary output. That is
/// the regression this guards: `outputs_for_element` reads the
/// per-element output map that only `Space::refresh()` populates,
/// and the DRM backend never refreshed — so every mapped window
/// reported no outputs, no VBlank ever released it, and apps drew
/// one frame then stalled forever (shell layer surfaces, released
/// unconditionally, stayed alive). The DRM loop now refreshes
/// every round, but the fallback keeps a mapped window releasable
/// even if the map is ever stale again — and covers a window
/// genuinely off every output in extend, which must not stall
/// either. It mirrors the primary fallback in
/// `fractional_scale::output_for_surface`. A window reported on
/// some OTHER output is never stolen by the primary: extend
/// windows keep their own output's pacing. Pure decision over the
/// reported set — unit-tested below against a real unrefreshed
/// `Space`.
fn window_released_on(
    reported: &[smithay::output::Output],
    output: &smithay::output::Output,
    is_primary: bool,
) -> bool {
    if reported.is_empty() {
        if is_primary {
            log_unreported_window_fallback_once();
        }
        return is_primary;
    }
    reported.iter().any(|candidate| candidate == output)
}

/// Bounded logging for the unreported-window fallback above: one
/// line per process, never one per frame. If this fires in the
/// field, the space's output map was stale at VBlank time — the
/// fallback saved the client, but the refresh path wants a look.
fn log_unreported_window_fallback_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        crate::diag!(
            "FRAME CALLBACK FALLBACK: mapped window reported no outputs; \
             releasing on the primary output (space output map stale?)"
        );
    }
}

/// Send `wl_surface.frame` callbacks for the surfaces presented on
/// ONE output (the DRM backend's VBlank path). The old round-based
/// rule — every surface, when ANY output queued a frame — fired
/// callbacks for frames that had not scanned out, and at the fastest
/// output's rate: on the 2012 MacBook (LVDS + gmux/nouveau HDMI) a
/// client could be told to draw again before either flip landed,
/// feeding the render-over-outstanding-flip cycle that overwrote
/// queued frames. Now each output's VBlank releases exactly the
/// surfaces visible on it; draining the callback list makes the
/// first presenting output win for a mirrored surface, so no surface
/// is released twice for one frame. A toplevel not mapped in the
/// space (minimised / unmapped) — and a mapped window the space
/// reports on no output (see `window_released_on`) — is released by
/// the primary output only, so it can never stall waiting for an
/// output it is not on.
/// While locked, only the lock surface rendered on this output is
/// released.
pub fn send_frames_for_output(state: &GenesisState, output: &smithay::output::Output, time: u32) {
    if state.is_locked() {
        if let Some((surface, _)) = state.lock_surface_for_output(output) {
            send_frames_surface_tree(&surface, time);
        }
        return;
    }
    let is_primary = state.outputs.first() == Some(output);
    let mut mapped: HashSet<smithay::reexports::wayland_server::backend::ObjectId> = HashSet::new();
    for window in state.space.elements() {
        let Some(surface) = window.wl_surface() else {
            continue;
        };
        mapped.insert(surface.id());
        if window_released_on(&state.space.outputs_for_element(window), output, is_primary) {
            send_frames_surface_tree(&surface, time);
        }
    }
    if is_primary {
        for toplevel in state.xdg_shell_state.toplevel_surfaces() {
            if !mapped.contains(&toplevel.wl_surface().id()) {
                send_frames_surface_tree(toplevel.wl_surface(), time);
            }
        }
    }
    let layer_map = layer_map_for_output(output);
    for layer in layer_map.layers() {
        send_frames_surface_tree(layer.wl_surface(), time);
    }
}

/// Collect the render elements for the popups of every mapped window
/// and every mapped layer surface, positioned above their parent
/// toplevel / layer. Popups render above their parent; the scene
/// itself holds only toplevels (layers come from the LayerMap).
///
/// `output` is the target output (P3 — extend): only popups whose
/// parent window overlaps that output are collected, positioned in
/// the output's local space (the parent's global location minus the
/// output's origin), and layer popups come from that output's own
/// layer map (secondary outputs have no layer surfaces, so no shell
/// popups render there).
pub fn popup_elements<R: Renderer + ImportAll>(
    state: &GenesisState,
    renderer: &mut R,
    scale: f64,
    output: &smithay::output::Output,
) -> Vec<WaylandSurfaceRenderElement<R>>
where
    R::TextureId: Clone + 'static,
{
    // While locked, no popup renders — not even a toplevel's: the
    // locked scene is the lock surfaces only (see
    // `lock_surface_elements`).
    if state.is_locked() {
        return Vec::new();
    }
    // Phase C6: while the overview is open, no popup renders — the
    // overview replaces the windows, it does not float above their
    // popups (a popup over a thumbnail would read as a window the
    // overview does not show).
    if state.overview.is_some() {
        return Vec::new();
    }
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let origin = output_geo.loc;
    let mut elements = Vec::new();
    for window in state.space.elements() {
        let Some(window_location) = state.space.element_location(window) else {
            continue;
        };
        // P3: a popup belongs to this output only when its parent
        // window overlaps it — a window entirely on the other
        // display contributes no popups here.
        let window_geo = Rectangle::new(window_location, window.geometry().size);
        if !window_geo.overlaps(output_geo) {
            continue;
        }
        let Some(wl_surface) = window.wl_surface() else {
            continue;
        };
        // C9: a popup follows its parent window's animation (same
        // alpha — the popup is part of the window).
        let alpha = state
            .registry
            .by_object_id(&wl_surface.id())
            .map(|record| state.animated_alpha_for(record.id))
            .unwrap_or(1.0);
        collect_popups(
            renderer,
            &wl_surface,
            window_location - origin,
            scale,
            alpha,
            &mut elements,
        );
    }
    // Popups of adopted Chromium windows: the adopted window is not
    // in the Space (see `adoption.rs`), so its popups are collected
    // here at the adopted location instead. The parent location is
    // the BUFFER origin (popup positions are relative to the parent
    // surface), so the same geometry-offset subtraction applies as
    // for the window itself — see `adopted_buffer_origin`.
    for adoption in state.adoptions.clone() {
        let Some(chromium) = state
            .registry
            .get(adoption.chromium_surface_id)
            .and_then(|record| record.window.wl_surface())
        else {
            continue;
        };
        let Some(location) = state.adopted_buffer_origin(&adoption) else {
            continue;
        };
        let Some(clip) = state.adopted_global_rect(&adoption) else {
            continue;
        };
        // P3: the adopted window's popups belong to this output
        // only when the adopted rect overlaps it.
        if !clip.overlaps(output_geo) {
            continue;
        }
        // C9: the adopted popups fade with the Browser window, like
        // the adopted content itself (see `adopted_elements`).
        collect_popups(
            renderer,
            &chromium,
            location - origin,
            scale,
            state.animated_alpha_for(adoption.browser_surface_id),
            &mut elements,
        );
    }
    // Popups whose parent is a layer surface (dock menus, panel
    // popups): the layer's arranged geometry is its location. The
    // map is the target output's own — secondary outputs have no
    // layer surfaces, so this contributes nothing there.
    {
        let layer_map = layer_map_for_output(output);
        for layer in layer_map.layers() {
            let Some(geometry) = layer_map.layer_geometry(layer) else {
                continue;
            };
            collect_popups(
                renderer,
                layer.wl_surface(),
                geometry.loc - origin,
                scale,
                // Layer popups never animate (the shell is not a
                // toplevel window).
                1.0,
                &mut elements,
            );
        }
    }
    elements
}

/// The popup elements for one parent surface at `location` (global
/// compositor space). `alpha` is the parent window's animated alpha
/// (C9) — 1.0 for layer popups, which never animate.
fn collect_popups<R: Renderer + ImportAll>(
    renderer: &mut R,
    parent: &WlSurface,
    location: Point<i32, Logical>,
    scale: f64,
    alpha: f32,
    elements: &mut Vec<WaylandSurfaceRenderElement<R>>,
) where
    R::TextureId: Clone + 'static,
{
    for (popup, popup_location) in PopupManager::popups_for_surface(parent) {
        let location = location + popup_location;
        elements.extend(render_elements_from_surface_tree(
            renderer,
            popup.wl_surface(),
            Point::<i32, Physical>::from((location.x, location.y)),
            scale,
            alpha,
            smithay::backend::renderer::element::Kind::Unspecified,
        ));
    }
}

/// The cursor element for the client-set cursor surface, if any,
/// positioned at the pointer location minus the hotspot. Returns
/// `None` when no client set a cursor surface (named cursors carry no
/// buffer; hidden means hidden). The caller puts it first in the DRM
/// scene list (topmost in front-to-back order — see
/// `assemble_drm_scene` in `drm.rs`); the hardware cursor plane is
/// disabled (A1), so the DRM compositor composites it into the
/// primary plane via GL instead of considering it for that plane.
///
/// `pointer` is the pointer location in the target output's local
/// space (P3 — the global location minus the output's origin); the
/// caller only calls this for the output the pointer is on.
pub fn cursor_element<R: Renderer + ImportAll>(
    state: &GenesisState,
    renderer: &mut R,
    scale: f64,
    pointer: Point<f64, Logical>,
) -> Option<WaylandSurfaceRenderElement<R>>
where
    R::TextureId: Clone + 'static,
{
    // Phase C4: a locked pointer hides the compositor cursor (the
    // client renders its own cursor at the hint position, or none
    // at all — see `pointer_constraints.rs`, `sync_pointer_
    // constraints`). `cursor_hidden` also covers the client's own
    // `set_cursor(NULL)` hide, which already cleared
    // `cursor_surface`, so this gate is a no-op for it.
    if state.cursor_hidden {
        return None;
    }
    // Phase C11: while a drag WITH an icon is active, the icon
    // replaces the cursor (as in Weston) — the icon is drawn at
    // the drag position by `drag::insert_drag_elements`, and the
    // cursor would double it. A drag with no icon keeps the
    // cursor: the only pointer feedback left.
    if state.drag_hides_cursor() {
        return None;
    }
    let (surface, hotspot) = state.cursor_surface.clone()?;
    // The location is physical pixels: the logical pointer minus
    // the hotspot, scaled by the output scale — the same rule the
    // default cursor follows (C2). Unscaled, a client cursor sat
    // at half its correct position on a scale-2 output (and at
    // the wrong spot on any output whose scale differed from the
    // one the client assumed when crossing displays).
    let location = Point::<i32, Physical>::from((
        ((pointer.x - hotspot.x as f64) * scale).round() as i32,
        ((pointer.y - hotspot.y as f64) * scale).round() as i32,
    ));
    let mut elements = render_elements_from_surface_tree(
        renderer,
        &surface,
        location,
        scale,
        1.0,
        smithay::backend::renderer::element::Kind::Cursor,
    );
    elements.pop()
}

/// The default cursor element (G5: the themed shape for the
/// effective cursor shape, or the built-in 16x16 arrow when the
/// theme did not load it), positioned at the pointer location minus
/// the shape's hotspot, at the shape's native size. Returns `None`
/// when the cursor is hidden, or when the caller already rendered a
/// client-set cursor element this frame (`client_cursor_rendered`)
/// — in both cases the caller draws nothing else. The fallback
/// (Bug 1): when `cursor_element` returned `None` for a client-set
/// surface — no committed buffer, or an import failure — the caller
/// passes `client_cursor_rendered=false` and this draws the themed
/// shape / arrow instead of leaving the scene cursor-less. A set
/// surface that yields no element must not suppress the cursor:
/// what decides is whether a client cursor *rendered*, not whether
/// a surface merely exists.
///
/// The shape is selected every frame from the state
/// (`frame_cursor_shape` > `cursor_named` > themed arrow — see
/// `cursor.rs`, `resolve_themed_cursor`), not from the last
/// `cursor_image` call: `cursor_image` does not fire on motion
/// between frame zones, so a selection made there would leave the
/// previous zone's arrow on screen. Only the standalone backend
/// calls this; the nested backend leaves the cursor to the parent
/// compositor.
/// Created with [`Kind::Cursor`]. The hardware cursor plane is
/// disabled (A1), so the DRM compositor always composites it into
/// the primary plane via GL.
///
/// `pointer` is the pointer location in the target output's local
/// space (P3 — the global location minus the output's origin); the
/// caller only calls this for the output the pointer is on.
///
/// The `scale` is the output scale: the location is computed in
/// physical pixels from the logical pointer location (C2 — the
/// unscaled location placed the cursor at half its correct position
/// at scale 2).
///
/// `effective_cursor_scale` is the per-output DPI/resolution
/// cursor factor (`cursor::effective_cursor_scale`): the size
/// handed to Smithay is the nominal size scaled by
/// `effective / scale`, so after Smithay's own
/// `physical_size(scale)` the cursor lands at
/// `nominal * effective` physical pixels on THIS output — a 4K
/// TV in extend gets a double-size cursor (same relative size as
/// the 1080p primary), a HiDPI panel at scale 1 gets a
/// physically consistent one, and a scale-2 output is unchanged.
/// The hotspot scales by the same ratio so the tip stays on the
/// pointer.
pub fn default_cursor_element<R: Renderer + ImportAll + ImportMem>(
    state: &GenesisState,
    renderer: &mut R,
    scale: f64,
    effective_cursor_scale: f64,
    client_cursor_rendered: bool,
    pointer: Point<f64, Logical>,
) -> Option<MemoryRenderBufferRenderElement<R>>
where
    R::TextureId: Clone + Send + 'static,
{
    if !default_cursor_needed(state.cursor_hidden, client_cursor_rendered) {
        return None;
    }
    // Phase C11: while a drag WITH an icon is active, the icon
    // replaces the cursor (see `cursor_element` above).
    if state.drag_hides_cursor() {
        return None;
    }
    // The themed buffer for the effective shape (or the themed
    // arrow when the shape did not load); the built-in arrow is the
    // last resort, with its (0, 0) hotspot and 16x16 size. The
    // location is the pointer location minus the hotspot, in physical
    // pixels — the pointer is logical, so it is scaled by the output
    // scale (C2); the render path applies the output transform. A
    // centre-hotspot shape (I-beam, resize arrows) would float
    // ~11 px off its target if it were drawn at the pointer
    // location with a (0, 0) hotspot, as the old call did.
    let (buffer, hotspot, size) = match resolve_themed_cursor(
        &state.cursor_theme,
        state.frame_cursor_shape,
        state.cursor_named,
    ) {
        Some(themed) => (&themed.buffer, themed.hotspot, themed.size),
        None => (&state.default_cursor, (0, 0), (CURSOR_SIZE, CURSOR_SIZE)),
    };
    let hotspot = cursor_scaled_hotspot(hotspot, effective_cursor_scale, scale);
    let location = Point::<f64, Physical>::from((
        (pointer.x - hotspot.0) * scale,
        (pointer.y - hotspot.1) * scale,
    ));
    let size = cursor_logical_size(size, effective_cursor_scale, scale);
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        buffer,
        None,
        None,
        Some(Size::<i32, Logical>::from(size)),
        Kind::Cursor,
    )
    .ok()
}

/// Whether the built-in default arrow belongs in the scene's element
/// list: it is drawn whenever the cursor is not explicitly hidden and
/// no client cursor element was rendered this frame. That covers
/// both the no-client-cursor case and the Bug 1 fallback — a
/// client-set cursor surface that yielded no element (no committed
/// buffer, or an import failure) — while keeping the explicit-Hidden
/// case cursor-less (e.g. a fullscreen video that hid the pointer).
/// The old guard keyed on `cursor_surface.is_some()`, so a surface
/// that failed to materialise blanked the pointer entirely; the
/// renderable-or-not distinction, not the surface's mere existence,
/// is what decides.
fn default_cursor_needed(cursor_hidden: bool, client_cursor_rendered: bool) -> bool {
    !cursor_hidden && !client_cursor_rendered
}

/// The output's refresh period, for presentation-time feedback.
fn output_refresh(state: &GenesisState) -> Refresh {
    output_refresh_for(&state.output)
}

fn output_refresh_for(output: &smithay::output::Output) -> Refresh {
    match output.current_mode().map(|mode| mode.refresh) {
        Some(refresh_mhz) if refresh_mhz > 0 => Refresh::Fixed(std::time::Duration::from_nanos(
            1_000_000_000_000 / refresh_mhz as u64,
        )),
        _ => Refresh::Unknown,
    }
}

/// The current `CLOCK_MONOTONIC` time. Presentation feedback is
/// reported in the clock domain the `wp_presentation` global was
/// created with (`CLOCK_MONOTONIC`, see `server.rs`), so the
/// timestamp comes from `clock_gettime`, not from `Instant`
/// (which has no epoch in that domain).
pub(crate) fn monotonic_now() -> std::time::Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::new(time.tv_sec.max(0) as u64, time.tv_nsec.max(0) as u32)
}

/// How one presented frame is timestamped for
/// `wp_presentation_feedback`: the `CLOCK_MONOTONIC` instant it
/// reached the screen, the sequence that identifies it, and which
/// of the protocol's reliability flags honestly apply. The DRM
/// path fills this from the kernel page-flip event (hardware
/// timestamp + flip sequence — the frame-pacing ground truth a
/// game's dynamic-resolution controller consumes); the nested
/// path can only stamp submission time, so it claims no flags.
type FeedbackKind =
    smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentTiming {
    pub time: std::time::Duration,
    pub seq: u64,
    /// Presentation was synchronized to vertical retrace (a DRM
    /// page-flip; never claimed for a nested submit).
    pub vsync: bool,
    /// `time` came from the display hardware/kernel flip event,
    /// not from userspace reading a clock after the fact.
    pub hw_clock: bool,
    /// The feedback itself was generated by hardware completion
    /// (the flip event), not by a userspace estimate.
    pub hw_completion: bool,
}

impl PresentTiming {
    /// A kernel page-flip: monotonic hardware timestamp + flip
    /// sequence from the DRM event. All three flags apply.
    pub fn kernel(time: std::time::Duration, sequence: u32) -> Self {
        Self {
            time,
            seq: u64::from(sequence),
            vsync: true,
            hw_clock: true,
            hw_completion: true,
        }
    }

    /// A flip the kernel timestamped outside `CLOCK_MONOTONIC`
    /// (or not at all): the sequence is still the kernel's and
    /// the flip was still vsync'd, but the timestamp is a
    /// userspace monotonic reading, so no hardware-clock claim.
    pub fn kernel_sequence_only(time: std::time::Duration, sequence: u32) -> Self {
        Self {
            time,
            seq: u64::from(sequence),
            vsync: true,
            hw_clock: false,
            hw_completion: true,
        }
    }

    /// A nested submit: userspace time, compositor sequence, and
    /// no reliability claims — the parent compositor owns the
    /// real scanout timing.
    pub fn submitted(time: std::time::Duration, seq: u64) -> Self {
        Self {
            time,
            seq,
            vsync: false,
            hw_clock: false,
            hw_completion: false,
        }
    }

    fn kind(&self) -> FeedbackKind {
        let mut kind = FeedbackKind::empty();
        if self.vsync {
            kind |= FeedbackKind::Vsync;
        }
        if self.hw_clock {
            kind |= FeedbackKind::HwClock;
        }
        if self.hw_completion {
            kind |= FeedbackKind::HwCompletion;
        }
        kind
    }
}

/// Send presentation-time feedback for one surface's tree:
/// `presented` when its content reached the screen in this frame,
/// `discarded` otherwise. A callback for a different clock domain is
/// always discarded (the compositor reports `CLOCK_MONOTONIC` — see
/// `send_presentation_feedback`).
fn send_presentation_for_surface(
    surface: &WlSurface,
    presented: bool,
    output: &smithay::output::Output,
    timing: PresentTiming,
    refresh: Refresh,
) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_surface, states, &()| {
            let mut guard = states.cached_state.get::<PresentationFeedbackCachedState>();
            let callbacks = std::mem::take(&mut guard.current().callbacks);
            for callback in callbacks {
                if presented && callback.clk_id() == libc::CLOCK_MONOTONIC as u32 {
                    callback.presented(output, timing.time, refresh, timing.seq, timing.kind());
                } else {
                    callback.discarded();
                }
            }
        },
        |_, _, &()| true,
    );
}

/// Send presentation-time feedback for every surface that asked for
/// it. Call after a frame is actually presented (queued for
/// page-flip / submitted to the parent), never when a frame was
/// skipped as empty — a surface's feedback is "presented" only when
/// its content reached the screen. Covers toplevels and layer
/// surfaces; popups are part of their parent's tree walk.
///
/// While locked, only the lock surfaces are "presented": every
/// toplevel and layer that asked is told `discarded` instead — its
/// pixels never reached the screen. That discard is the
/// session-lock check's render proof (the toplevel's feedback is
/// discarded while the lock surface's is presented — see
/// `session-lock-check.sh`, L2).
pub fn send_presentation_feedback(state: &GenesisState) {
    let timing = PresentTiming::submitted(monotonic_now(), state.frames_presented);
    let refresh = output_refresh(state);
    let output = &state.output;

    let surfaces = feedback_surfaces(state);

    if state.is_locked() {
        for surface in state.lock_surfaces() {
            send_presentation_for_surface(&surface, true, output, timing, refresh);
        }
        for surface in surfaces {
            send_presentation_for_surface(&surface, false, output, timing, refresh);
        }
        return;
    }

    for surface in surfaces {
        send_presentation_for_surface(&surface, true, output, timing, refresh);
    }
}

/// Presentation-time feedback for ONE output's presented frame (the
/// DRM VBlank path, beside `send_frames_for_output`): surfaces
/// visible on this output are `presented` on it, at its refresh;
/// while locked the lock surface rendered here is presented and the
/// hidden toplevels/layers are discarded (draining makes the first
/// presenting output resolve them). Unmapped toplevels — and mapped
/// windows reported on no output (see `window_released_on`) —
/// resolve on the primary output, mirroring the frame-callback
/// rule, so no feedback callback can wait forever on an output it
/// is not on.
pub fn send_presentation_feedback_for_output(
    state: &GenesisState,
    output: &smithay::output::Output,
    timing: PresentTiming,
) {
    let refresh = output_refresh_for(output);
    if state.is_locked() {
        if let Some((surface, _)) = state.lock_surface_for_output(output) {
            send_presentation_for_surface(&surface, true, output, timing, refresh);
        }
        for surface in feedback_surfaces(state) {
            send_presentation_for_surface(&surface, false, output, timing, refresh);
        }
        return;
    }
    let is_primary = state.outputs.first() == Some(output);
    let mut mapped: HashSet<smithay::reexports::wayland_server::backend::ObjectId> = HashSet::new();
    for window in state.space.elements() {
        let Some(surface) = window.wl_surface() else {
            continue;
        };
        mapped.insert(surface.id());
        if window_released_on(&state.space.outputs_for_element(window), output, is_primary) {
            send_presentation_for_surface(&surface, true, output, timing, refresh);
        }
    }
    if is_primary {
        for toplevel in state.xdg_shell_state.toplevel_surfaces() {
            if !mapped.contains(&toplevel.wl_surface().id()) {
                send_presentation_for_surface(toplevel.wl_surface(), true, output, timing, refresh);
            }
        }
    }
    let layer_map = layer_map_for_output(output);
    for layer in layer_map.layers() {
        send_presentation_for_surface(layer.wl_surface(), true, output, timing, refresh);
    }
}

/// Discard presentation-time feedback for surfaces that cannot be
/// presented, without presenting anything. Used when the nested
/// backend skips a frame as empty (C18 damage tracking): a toplevel
/// that committed while the session is locked is hidden behind the
/// lock surface, so the rendered scene is unchanged and the tracker
/// reports no damage — but the client's feedback callback is still
/// pending, and it must be resolved as discarded, or the client
/// waits forever and the session-lock check's L2 render proof (the
/// discard count) never moves. Only the non-lock surfaces are
/// discarded; the lock surface's content is on screen, so its
/// feedback is left for the next submitted frame (it is resolved as
/// presented there). A no-op while unlocked: there every surface's
/// content is on screen, so nothing is discarded on a skipped
/// frame.
pub fn discard_hidden_presentation_feedback(state: &GenesisState) {
    if !state.is_locked() {
        return;
    }
    let timing = PresentTiming::submitted(monotonic_now(), state.frames_presented);
    let refresh = output_refresh(state);
    let output = &state.output;
    for surface in feedback_surfaces(state) {
        send_presentation_for_surface(&surface, false, output, timing, refresh);
    }
}

/// The toplevel + layer surfaces whose presentation feedback a
/// frame resolves: popups are part of their parent's tree walk.
/// Shared by `send_presentation_feedback` and
/// `discard_hidden_presentation_feedback` so the two agree on
/// which surfaces exist.
fn feedback_surfaces(state: &GenesisState) -> Vec<WlSurface> {
    let mut surfaces: Vec<WlSurface> = state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .map(|toplevel| toplevel.wl_surface().clone())
        .collect();
    {
        let layer_map = layer_map_for_output(&state.output);
        surfaces.extend(layer_map.layers().map(|layer| layer.wl_surface().clone()));
    }
    surfaces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_present_timing_claims_hardware_flags() {
        use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind as FeedbackKind;
        let timing = PresentTiming::kernel(std::time::Duration::from_nanos(123), 77);
        assert_eq!(timing.seq, 77);
        assert_eq!(
            timing.kind(),
            FeedbackKind::Vsync | FeedbackKind::HwClock | FeedbackKind::HwCompletion
        );
        // Realtime-domain flip: sequence + vsync, no hw-clock claim.
        let timing = PresentTiming::kernel_sequence_only(std::time::Duration::from_nanos(123), 78);
        assert_eq!(
            timing.kind(),
            FeedbackKind::Vsync | FeedbackKind::HwCompletion
        );
        // Nested submit claims nothing.
        let timing = PresentTiming::submitted(std::time::Duration::from_nanos(123), 3);
        assert_eq!(timing.kind(), FeedbackKind::empty());
    }

    #[test]
    fn fallback_draws_default_when_client_cursor_surface_yields_no_element() {
        // Bug 1: the focused client (Chromium over the adopted page)
        // set a cursor surface, but `cursor_element` rendered nothing
        // from it (no committed buffer / import failure). The default
        // arrow must still be in the element list, or the pointer
        // vanishes over the page.
        assert!(default_cursor_needed(false, false));
    }

    #[test]
    fn rendered_client_cursor_suppresses_default() {
        assert!(!default_cursor_needed(false, true));
    }

    #[test]
    fn explicit_hidden_never_draws_default() {
        // A client that hid the cursor (e.g. fullscreen video) stays
        // hidden even when no client cursor rendered.
        assert!(!default_cursor_needed(true, false));
        assert!(!default_cursor_needed(true, true));
    }

    // --- Frame-callback release regression (the 13632cb freeze) ---
    //
    // A real `Space` with a mapped element, deliberately NOT
    // refreshed: exactly the standalone DRM state that froze every
    // app window after its first frame. `Window` needs a live
    // Wayland client, so the element is a minimal `SpaceElement`
    // stand-in — the space mechanics under test (the per-element
    // output map `outputs_for_element` reads, and `refresh()`
    // populating it) are Smithay's own, not the stand-in's. The
    // decision under test is shared by the frame-callback and
    // presentation-feedback release paths.

    #[derive(Clone, PartialEq)]
    struct FrameCallbackTestElement {
        bbox: Rectangle<i32, Logical>,
    }

    impl smithay::utils::IsAlive for FrameCallbackTestElement {
        fn alive(&self) -> bool {
            true
        }
    }

    impl smithay::desktop::space::SpaceElement for FrameCallbackTestElement {
        fn bbox(&self) -> Rectangle<i32, Logical> {
            self.bbox
        }
        fn is_in_input_region(&self, _point: &Point<f64, Logical>) -> bool {
            true
        }
        fn set_activate(&self, _activated: bool) {}
        fn output_enter(
            &self,
            _output: &smithay::output::Output,
            _overlap: Rectangle<i32, Logical>,
        ) {
        }
        fn output_leave(&self, _output: &smithay::output::Output) {}
    }

    fn frame_callback_test_output(name: &str) -> smithay::output::Output {
        let output = smithay::output::Output::new(
            name.to_string(),
            smithay::output::PhysicalProperties {
                size: Size::from((320, 200)),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "SevynOS".to_string(),
                model: "frame-callback test".to_string(),
            },
        );
        output.change_current_state(
            Some(smithay::output::Mode {
                size: Size::from((1280, 800)),
                refresh: 60_000,
            }),
            None,
            None,
            None,
        );
        output
    }

    #[test]
    fn frame_callback_unrefreshed_space_releases_mapped_window_on_primary() {
        let primary = frame_callback_test_output("primary");
        let secondary = frame_callback_test_output("secondary");
        let mut space = smithay::desktop::Space::default();
        space.map_output(&primary, (0, 0));
        space.map_output(&secondary, (1280, 0));
        let window = FrameCallbackTestElement {
            bbox: Rectangle::new(Point::from((100, 100)), Size::from((400, 300))),
        };
        space.map_element(window.clone(), (100, 100), false);

        // The regression condition: mapped and overlapping the
        // primary, but no refresh() has run, so the space reports
        // it on NO output. The old rule released it nowhere and
        // the client stalled after one frame.
        let reported = space.outputs_for_element(&window);
        assert!(
            reported.is_empty(),
            "unrefreshed space must report no outputs (the regression condition)"
        );
        assert!(
            window_released_on(&reported, &primary, true),
            "unreported mapped window must release on the primary"
        );
        assert!(
            !window_released_on(&reported, &secondary, false),
            "unreported mapped window must not release on a secondary"
        );

        // The other half of the fix: refresh() populates the map,
        // and the window then releases on its real output only.
        space.refresh();
        let reported = space.outputs_for_element(&window);
        assert_eq!(reported, vec![primary.clone()]);
        assert!(window_released_on(&reported, &primary, true));
        assert!(!window_released_on(&reported, &secondary, false));
    }

    #[test]
    fn frame_callback_window_reported_on_secondary_is_not_stolen_by_primary() {
        // Extend: a window the space reports on the secondary must
        // keep the secondary's pacing — the empty-set fallback must
        // not pull it onto the primary.
        let primary = frame_callback_test_output("primary");
        let secondary = frame_callback_test_output("secondary");
        let reported = vec![secondary.clone()];
        assert!(!window_released_on(&reported, &primary, true));
        assert!(window_released_on(&reported, &secondary, false));
    }

    #[test]
    fn frame_callback_mirror_window_releases_once_across_outputs() {
        // Mirror: both outputs at the origin, so after refresh the
        // window is reported on both and BOTH VBlanks pass the
        // decision. No double release: both release paths drain
        // the callback list (`frame_callbacks.drain(..)` /
        // `mem::take` of the feedback callbacks), so the first
        // presenting output wins and the second finds nothing.
        // Model that drain here: one pending callback, released
        // exactly once across both outputs.
        let primary = frame_callback_test_output("primary");
        let secondary = frame_callback_test_output("secondary");
        let mut space = smithay::desktop::Space::default();
        space.map_output(&primary, (0, 0));
        space.map_output(&secondary, (0, 0));
        let window = FrameCallbackTestElement {
            bbox: Rectangle::new(Point::from((100, 100)), Size::from((400, 300))),
        };
        space.map_element(window.clone(), (100, 100), false);
        space.refresh();
        let reported = space.outputs_for_element(&window);
        assert_eq!(reported.len(), 2, "mirror reports every output");

        let mut pending = 1;
        let mut released = 0;
        for (output, is_primary) in [(&primary, true), (&secondary, false)] {
            if window_released_on(&reported, output, is_primary) {
                released += pending;
                pending = 0;
            }
        }
        assert_eq!(released, 1, "one frame, one release, however many outputs");
    }
}
