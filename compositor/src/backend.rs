// SPDX-License-Identifier: GPL-3.0-or-later
//! Nested backend — the winit backend, the main loop, and the bridge socket.
//!
//! ## Backend pick: Smithay's winit backend
//!
//! Smithay's own reference compositor (`anvil`) and its `minimal` example
//! run nested the same way: the compositor is a Wayland client of the
//! parent compositor, opening one window through `winit` and rendering
//! into it with the GLES renderer. The winit backend is Smithay's
//! documented nested route (`backend::winit`: "running a compositor as a
//! Wayland or X11 client using winit") — no new backend code is written
//! here, and no DRM/KMS or libinput is involved in Stage 2. That is the
//! point of nesting: Stage 2 proves the server side (protocols, surfaces,
//! input routing, association) while the parent compositor owns the
//! hardware. Standalone (DRM/KMS + libinput) is Stage 3.
//!
//! ## The loop
//!
//! Each iteration: pump winit events (input, resize, close) → accept new
//! Wayland clients → dispatch + flush clients → drain client events →
//! reconcile the surface registry → serve bridge requests → render when
//! something changed → submit. The loop sleeps briefly when idle; Stage 2
//! makes no frame-rate claim (the GF65 is the fps proof, Stage 5).
//!
//! ## Bridge socket
//!
//! The Runtime↔compositor channel (see `runtime_bridge.rs`): a Unix
//! socket at `$XDG_RUNTIME_DIR/sevyn-compositor.sock`, mode 0600,
//! newline-delimited JSON, protocol version 1. Stage 2 ops: `ping` and
//! `close`. The peer must have the same uid as the compositor
//! (`SO_PEERCRED`); with `--runtime-pid` (Stage 4) only that pid is
//! admitted. Stage 4 adds the adoption ops `adopt` / `move` / `resize`
//! / `release` on the same socket.
//!
//! ## Shutdown
//!
//! SIGTERM / SIGINT or the winit window's close request: ask every surface
//! to close, flush the clients, emit `SHUTDOWN clean`, and exit 0. The
//! compositor never spawns application processes, so there is nothing of
//! its own to orphan — and the nested check asserts no test client
//! survives the compositor's exit.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use smithay::{
    backend::{
        renderer::{
            damage::OutputDamageTracker,
            element::Element,
            gles::{GlesRenderer, GlesTexture},
            utils::draw_render_elements,
            Color32F, Frame, Renderer,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::Mode,
    reexports::{
        wayland_server::{Display, ListeningSocket},
        winit::{
            dpi::LogicalSize, platform::pump_events::PumpStatus, window::Window as WinitWindow,
        },
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    color::pipeline::{
        color_element_for, ensure_color_programs, reevaluate_hdr_signalling, transform_for_surface,
    },
    diag, input,
    logind::LogindClient,
    marker,
    power::{execute_suspend, suspend_target, PowerAction},
    render::{
        adopted_elements, discard_hidden_presentation_feedback, lock_surface_elements,
        popup_elements, re_render_animated_windows, send_frames, send_presentation_feedback,
        splice_adopted, wrap_animated_elements, NestedRenderElements,
    },
    rounded::{
        ensure_rounded_program, roundable_windows, rounded_color_element_for, rounded_element_for,
        toplevel_surface_map,
    },
    runtime_bridge::BridgeServer,
    server::{ClientEvent, ClientState, GenesisState},
};

/// Set by the SIGTERM/SIGINT handler (async-signal-safe: a single atomic
/// store). The main loop polls it each iteration.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// The nested scene's element lists: the space / adopted elements
/// and the popups above them (see `collect_nested_elements`). The
/// popups are already converted to the scene enum (C9: an animating
/// window's popups are wrapped with its transform in the collect —
/// see `wrap_animated_elements` — so the callers draw them as-is).
type NestedSceneElements = (Vec<NestedRenderElements>, Vec<NestedRenderElements>);

/// Collect the nested scene's element list (the space's elements
/// with each adoption's clipped Chromium elements spliced in, plus
/// the popups above their parents), in draw order. Shared by the
/// presented frame and the capture pass so both render the same
/// scene: the popups are returned separately because the presented
/// frame draws them in a second `draw_render_elements` call (on top),
/// while the capture pass prepends them to the same list (first in
/// the list is topmost — see `run_capture`).
fn collect_nested_elements(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    magnify: bool,
) -> Result<NestedSceneElements, Box<dyn std::error::Error>> {
    // While locked, the scene is the lock surfaces only (see
    // `render::lock_surface_elements`): no toplevels, no layers, no
    // adoptions, no popups — plus the blurred backdrop below the
    // lock surfaces (P1-B, see `blur.rs`): the pre-lock scene,
    // rendered offscreen once per engagement and blurred. The
    // capture pass collects through this same function, so it
    // renders the same locked scene — but a capture while locked
    // is refused at the bridge before any render (see
    // `runtime_bridge.rs`), so the backdrop is never read back.
    if state.is_locked() {
        let output = state.output.clone();
        let scale = state.output_scale_for(&output);
        let mut elements: Vec<NestedRenderElements> =
            lock_surface_elements(state, renderer, &output, scale)
                .into_iter()
                .map(NestedRenderElements::Surface)
                .collect();
        // Last in the list is bottommost (the damage tracker draws
        // the list reversed): the backdrop sits below the lock
        // surfaces. `ensure_blurred_backdrop` is a no-op while no
        // lock surface is live (fail-closed: clear colour only)
        // and fails soft to the lock surfaces alone.
        if let Some(backdrop) =
            crate::blur::ensure_blurred_backdrop::<GlesRenderer, GlesTexture, NestedRenderElements>(
                state, renderer, &output, scale,
            )
        {
            elements.push(NestedRenderElements::Memory(backdrop));
        }
        return Ok((elements, Vec::new()));
    }
    // C3: the nested scene renders at the output's fractional
    // scale (the runtime record's scale), like the standalone
    // backend — frames, menus, popups, adoptions, and the rounded
    // corners all take it, so a fractional scale does not leave
    // them at scale 1 while the windows scale.
    let scale = state.output_scale_for(&state.output);
    let space_elements = state
        .space
        .render_elements_for_output(renderer, &state.output, 1.0)?;
    let elements: Vec<NestedRenderElements> = space_elements
        .into_iter()
        .map(|element| match element {
            smithay::desktop::space::SpaceRenderElements::Surface(element) => {
                NestedRenderElements::Surface(element)
            }
            smithay::desktop::space::SpaceRenderElements::Element(element) => {
                NestedRenderElements::Wrapped(element)
            }
            smithay::desktop::space::SpaceRenderElements::_GenericCatcher(_) => {
                unreachable!()
            }
        })
        .collect();
    // C9 Pass A: re-render transform-animating windows at their
    // animated alpha, before the rounding swap (so the rounded root
    // inherits the alpha — see `render::re_render_animated_windows`).
    // Cloned: the collect takes `&mut state` and the output — the
    // clone keeps the two borrows disjoint.
    let output = state.output.clone();
    // C12: the space places layer surfaces at their surface-tree
    // origin, ignoring the arrange position — relocate them to
    // their arranged geometry (see
    // `render::relocate_layer_elements`).
    let mut elements = crate::render::relocate_layer_elements(elements, &output, scale);
    elements = re_render_animated_windows(state, renderer, elements, &output, scale);
    // The nested backend has one output at (0, 0): the scene's
    // global coordinates ARE the output's local coordinates, so the
    // per-output translation in the shared collectors is the
    // identity (origin (0, 0), geometry the whole output).
    let output_geo = Rectangle::new(Point::from((0, 0)), state.output_size);
    let adopted: Vec<(smithay::desktop::Window, Vec<NestedRenderElements>)> =
        adopted_elements(state, renderer, scale, output_geo)
            .into_iter()
            .map(|(window, cropped)| {
                (
                    window,
                    cropped
                        .into_iter()
                        .map(NestedRenderElements::Cropped)
                        .collect(),
                )
            })
            .collect();
    elements = splice_adopted(elements, adopted);
    // Polish surface (b): round the corners of normal-state toplevel
    // windows. The swap runs after the adoption splice so the adopted
    // elements (Cropped) are already placed; only Wrapped roots are
    // ever replaced, in place, so stacking order is preserved. When
    // there is no program yet (or a surface has no buffer) the plain
    // element stays and the next frame retries.
    if let Some(program) = &state.rounded_program {
        let roundable = roundable_windows(state);
        if !roundable.is_empty() {
            let scale = Scale::from(scale);
            elements = elements
                .into_iter()
                .map(|element| {
                    let NestedRenderElements::Wrapped(wrapped) = &element else {
                        return element;
                    };
                    let Some(surface) = roundable.get(wrapped.id()) else {
                        return element;
                    };
                    let Some(rounded) = rounded_element_for(
                        renderer,
                        program,
                        surface,
                        wrapped.location(scale),
                        wrapped.alpha(),
                        wrapped.kind(),
                    ) else {
                        return element;
                    };
                    NestedRenderElements::Rounded(rounded)
                })
                .collect();
        }
    }
    // C17: swap color-converting surfaces in, after the rounding
    // swap (a roundable+HDR window's Rounded element is rebuilt
    // through the combined rounded+color program). Same shape as the
    // DRM path (`drm.rs::collect_drm_elements_gles`): only toplevel
    // roots convert; adopted (Cropped) elements are a follow-up.
    if let Some(color_program) = &state.color_program {
        if let Some(output_state) = state.color_states.get(&state.output.name()).cloned() {
            let surfaces = toplevel_surface_map(state);
            let scale = Scale::from(scale);
            let rounded_color_program = state.rounded_color_program.clone();
            elements = elements
                .into_iter()
                .map(|element| match &element {
                    NestedRenderElements::Wrapped(wrapped) => {
                        let Some(surface) = surfaces.get(wrapped.id()) else {
                            return element;
                        };
                        let Some(color) = color_element_for(
                            renderer,
                            color_program,
                            surface,
                            &output_state,
                            wrapped.location(scale),
                            wrapped.alpha(),
                            wrapped.kind(),
                        ) else {
                            return element;
                        };
                        NestedRenderElements::ColorSurface(color)
                    }
                    NestedRenderElements::Surface(surface_element) => {
                        let Some(surface) = surfaces.get(surface_element.id()) else {
                            return element;
                        };
                        let Some(color) = color_element_for(
                            renderer,
                            color_program,
                            surface,
                            &output_state,
                            surface_element.location(scale),
                            surface_element.alpha(),
                            surface_element.kind(),
                        ) else {
                            return element;
                        };
                        NestedRenderElements::ColorSurface(color)
                    }
                    NestedRenderElements::Rounded(rounded) => {
                        let Some(surface) = surfaces.get(rounded.id()) else {
                            return element;
                        };
                        let Some(combined) = rounded_color_program.as_ref() else {
                            return element;
                        };
                        let Some(transform) = transform_for_surface(surface, &output_state) else {
                            return element;
                        };
                        let Some(color) = rounded_color_element_for(
                            renderer,
                            combined,
                            surface,
                            rounded.location(scale),
                            rounded.alpha(),
                            rounded.kind(),
                            transform,
                        ) else {
                            return element;
                        };
                        NestedRenderElements::Rounded(color)
                    }
                    _ => element,
                })
                .collect();
        }
    }
    // G2: insert each framed window's frame element immediately
    // after its root element (below the client surface, above lower
    // windows). Runs after the rounding swap so a Rounded root is
    // matched by the same surface id.
    elements =
        crate::frame::insert_frame_elements(state, renderer, elements, scale, Point::from((0, 0)));
    // M2: the open menu, at the front of the list (topmost), above
    // the frames. Popups are drawn in a separate call after the
    // elements, so they stay above the menu.
    // Generic backdrop-blur regions (bridge `backdrop-blur`):
    // below Top/Overlay layers, above the rest of the scene;
    // menus/popups/cursor are inserted/drawn above it.
    let blur: Vec<NestedRenderElements> =
        crate::blur::region_blur_elements::<GlesRenderer, GlesTexture, NestedRenderElements>(
            state, renderer, &output, scale,
        )
        .into_iter()
        .map(NestedRenderElements::Memory)
        .collect();
    elements = crate::render::insert_backdrop_blur_elements(elements, blur, &output, 0);
    elements = crate::menu::insert_menu_elements(state, renderer, elements, scale, output_geo);
    // C6: the open switcher, at the front of the list (topmost),
    // above the menu. The switcher and the overview are mutually
    // exclusive (opening one closes the other).
    elements =
        crate::switcher::insert_switcher_elements(state, renderer, elements, scale, output_geo);
    // C6: the open overview, at the very front (topmost). The
    // popups collected below are suppressed while it is open (see
    // `render::popup_elements`) — the overview replaces the windows,
    // it does not float above their popups.
    elements =
        crate::overview::insert_overview_elements(state, renderer, elements, scale, output_geo);
    // C7: the snap preview, at the very front (topmost) — it shows
    // where the dragged window will land.
    elements =
        crate::tiling::insert_snap_preview_elements(state, renderer, elements, scale, output_geo);
    // C11: the drag icon + drop highlight, at the very front
    // (topmost) — the icon above the highlight, both above the
    // target window. A no-op when no drag is active.
    elements = crate::drag::insert_drag_elements(state, renderer, elements, scale, output_geo);
    // C9 Pass B: wrap transform-animating windows in
    // Relocate<Rescale<...>> around their animated centers — last,
    // after every insertion, so the menu / switcher / overview /
    // snap preview stay untransformed.
    elements = wrap_animated_elements(state, elements, &output, scale);
    // C14: the magnifier present pass — last, after the animation
    // wrap, so it is the outermost transform. Only the presented
    // frame magnifies (`magnify` is false for capture and
    // screencopy, which keep the unmagnified scene).
    if magnify {
        elements = crate::render::apply_magnifier_with_recollect(
            state,
            elements,
            &output,
            scale,
            |state| collect_nested_elements(state, renderer, false).map(|(elements, _)| elements),
        );
    }
    // The popups are converted to the scene enum here (C9: an
    // animating window's popups are wrapped with its transform by
    // the same pass, so the callers draw them as-is). The output
    // clone above keeps the `&mut state` / `&output` borrows
    // disjoint.
    let mut popups: Vec<NestedRenderElements> = popup_elements(state, renderer, scale, &output)
        .into_iter()
        .map(NestedRenderElements::Surface)
        .collect();
    // Phase C12: the IME popup, with the xdg popups (same list,
    // same suppression rules — see `input_method.rs`).
    popups.extend(
        crate::input_method::ime_popup_elements(state, renderer, scale, &output)
            .into_iter()
            .map(NestedRenderElements::Surface),
    );
    let popups = wrap_animated_elements(state, popups, &output, scale);
    Ok((elements, popups))
}

/// Serve one pending capture on the nested backend: re-check the S3
/// rule against the scene as it stands now, render the scene into an
/// offscreen target, and resolve the request (PNG written, or refusal)
/// into `state.capture_reply` for the next bridge poll. The capture
/// renders into its own offscreen target, never into the window, and
/// never touches the presented frame.
fn run_capture(
    state: &mut GenesisState,
    backend: &mut WinitGraphicsBackend<GlesRenderer>,
    request: crate::capture::CaptureRequest,
) {
    // S3 re-check at capture time: a sensitive surface that appeared
    // after the request (but before this render) still refuses, and
    // nothing is written.
    if let Some(detail) = crate::capture::sensitive_surface_visible(state) {
        marker!("CAPTURE REFUSED reason=sensitive-surface detail={detail}");
        state.capture_reply = Some(crate::runtime_bridge::capture_err_json(
            "refused: sensitive surface",
        ));
        return;
    }
    let size = backend.window_size();
    let outcome = (|| -> Result<crate::capture::CapturedFrame, String> {
        // A second bind for the capture pass: the presented frame's
        // framebuffer is already dropped, and re-binding the EGL
        // surface just makes the context current again. The window
        // target stays alive (but untouched) while the capture
        // renders into its offscreen target.
        let (renderer, _window_target) = backend
            .bind()
            .map_err(|err| format!("capture failed: cannot bind window: {err:?}"))?;
        // Polish surface (b): the rounded-corner program is compiled
        // lazily on the first frame (see `render_frame`).
        ensure_rounded_program(state, renderer);
        // C17: the color programs, same lazy rule.
        ensure_color_programs(state, renderer);
        let (mut elements, popups) = collect_nested_elements(state, renderer, false)
            .map_err(|err| format!("capture failed: cannot collect scene: {err}"))?;
        // Popups first: `draw_render_elements` draws the list in
        // reverse, so the first element is topmost — the same order
        // the presented frame draws (elements, then popups).
        let mut combined: Vec<NestedRenderElements> = popups;
        combined.append(&mut elements);
        crate::capture::capture_offscreen::<GlesRenderer, GlesTexture, NestedRenderElements>(
            renderer, &combined, size,
        )
    })();
    crate::capture::resolve_capture(state, request, outcome);
}

/// Serve pending screencopy frames on the nested backend: render
/// the scene into an offscreen target and resolve each frame
/// (pixels written, `ready` sent). The nested backend has one
/// output (the window); the cursor is not in its scene (the parent
/// compositor draws it), so `overlay_cursor` is a no-op here — the
/// captured frame never contains the cursor. A no-op when nothing
/// is pending (no bind, no render).
fn run_screencopy(state: &mut GenesisState, backend: &mut WinitGraphicsBackend<GlesRenderer>) {
    if !state.screencopy_state.has_pending_frames() {
        return;
    }
    let size = backend.window_size();
    let output = state.output.clone();
    let result = (|| -> Result<(), String> {
        let (renderer, _window_target) = backend
            .bind()
            .map_err(|err| format!("screencopy failed: cannot bind window: {err:?}"))?;
        ensure_rounded_program(state, renderer);
        // C17: the color programs, same lazy rule.
        ensure_color_programs(state, renderer);
        let (mut elements, popups) = collect_nested_elements(state, renderer, false)
            .map_err(|err| format!("screencopy failed: cannot collect scene: {err}"))?;
        let mut combined: Vec<NestedRenderElements> = popups;
        combined.append(&mut elements);
        crate::screencopy::resolve_screencopy_for_output::<
            GlesRenderer,
            GlesTexture,
            NestedRenderElements,
        >(state, renderer, &output, combined, size);
        Ok(())
    })();
    if let Err(err) = result {
        // The scene could not be collected or bound: fail every
        // pending frame, mirroring the bridge capture's failure.
        crate::screencopy::fail_pending_screencopy(state);
        marker!("SCREENCOPY FAILED reason={err}");
    }
}

/// Present one frame: render the scene into the winit window, send frame
/// callbacks, and submit.
///
/// Stage 4: the scene is the space's elements with each adoption's
/// clipped Chromium elements spliced in immediately above its Browser
/// window's elements (see `render::splice_adopted`), drawn in one pass
/// — so a Browser move and its adopted element's move are the same
/// frame, structurally.
///
/// A pending capture is served after the presented frame, even when
/// the frame itself failed: the offscreen render is independent of
/// the window render, so a capture request always gets its reply.
fn render(
    state: &mut GenesisState,
    backend: &mut WinitGraphicsBackend<GlesRenderer>,
) -> Result<(), Box<dyn std::error::Error>> {
    let size = backend.window_size();
    let frame_result = render_frame(state, backend, size);
    if let Some(request) = state.capture_request.take() {
        run_capture(state, backend, request);
    }
    // Phase C1: serve pending screencopy frames after the presented
    // frame, even when the frame itself failed (the offscreen render
    // is independent of the window render).
    run_screencopy(state, backend);
    // A frame was just presented: if a lock was requested and its
    // confirmation is still pending, the cleared frame it waited for
    // is now on screen, so the lock may be confirmed (see
    // `session_lock.rs`). A failed frame confirms nothing.
    if frame_result.is_ok() {
        state.confirm_pending_lock();
    }
    frame_result
}

/// Render one nested frame, damage-tracked (C18): the output
/// damage tracker (kept on the state across frames) computes the
/// damaged rects from the buffer age and the scene, the frame
/// renders only those rects, and only those rects are submitted.
/// An unchanged scene reports no damage — the frame is skipped
/// entirely (no submit, no frame callbacks, `DAMAGE SKIP`), so a
/// still desktop costs the parent compositor nothing — except that
/// a surface that committed while locked is still discarded (see
/// `render::discard_hidden_presentation_feedback`): its pixels
/// never reached the screen, so its feedback must not hang. A
/// tracker error (the output has no mode yet) falls back to
/// full-window damage, never to a skipped frame.
fn render_frame(
    state: &mut GenesisState,
    backend: &mut WinitGraphicsBackend<GlesRenderer>,
    size: Size<i32, Physical>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Interactive resize (Option B): the frame boundary for the
    // nested backend — the submit below blocks on the parent
    // compositor's vsync ("The parent compositor does the vsync for
    // us"), so one render is one output frame, and flushing the
    // pending resize configure here sends at most one per frame with
    // the latest size (see `grabs.rs`). A no-op when nothing is
    // pending; the damage-skip below still consumes `needs_redraw`.
    state.flush_pending_resize_configure();
    // The buffer age is read before the bind: the EGL surface
    // persists across binds, so the age is meaningful from the
    // second frame on; the first frame reads None and takes 0
    // (full damage — the tracker has no history yet).
    let age = backend.buffer_age().unwrap_or(0);
    let damage: Option<Vec<Rectangle<i32, Physical>>>;
    {
        // The framebuffer borrows the backend (its `Drop` runs the GL
        // teardown), so the whole render must finish — and the borrow
        // must end — before `submit` borrows the backend again.
        let (renderer, mut framebuffer) = backend.bind()?;
        // Polish surface (b): compile the rounded-corner program on
        // the first frame (lazy — the renderer is created by the bind).
        ensure_rounded_program(state, renderer);
        // C17: the color programs, same lazy rule.
        ensure_color_programs(state, renderer);
        // C17: re-evaluate HDR signalling for the round (same rule as
        // the DRM path — see `drm.rs::render_drm`).
        reevaluate_hdr_signalling(state);
        let (elements, popups) = collect_nested_elements(state, renderer, true)?;

        // Front-to-back for the damage tracker: the popups first
        // (they draw on top in the second `draw_render_elements`
        // call), then the space elements. One combined list also
        // draws identically in a single call (the draw reverses
        // the list, so the popups land on top).
        let mut combined: Vec<NestedRenderElements> = popups;
        combined.extend(elements);

        // Lock engage / lock-surface commit / unlock owe a
        // full-damage frame: drop the tracker so this frame
        // cannot be damage-skipped (see `session_lock.rs`).
        if state.take_lock_full_damage() {
            state.nested_damage_tracker = None;
            if state.is_locked() {
                marker!("LOCK FRAME backend=nested full_damage=true");
            }
        }
        // The tracker is created lazily from the output on the
        // first frame and kept across frames on the state.
        let output = state.output.clone();
        let tracker = state
            .nested_damage_tracker
            .get_or_insert_with(|| OutputDamageTracker::from_output(&output));
        damage = match tracker.damage_output(age, &combined) {
            Ok((Some(rects), _states)) => Some(rects.clone()),
            Ok((None, _states)) => None,
            Err(_) => Some(vec![Rectangle::from_size(size)]),
        };
        let Some(damage) = damage.as_deref() else {
            // Nothing changed: skip the frame entirely. The
            // framebuffer drops without a submit; the backbuffer
            // already matches the scene. The marker fires once —
            // the parent compositor requests redraws at a high
            // rate, so a marker per skip would flood the log.
            static DAMAGE_SKIP_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !DAMAGE_SKIP_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                marker!("DAMAGE SKIP");
            }
            // A surface that committed while locked is hidden
            // behind the lock surface, so the scene is unchanged
            // — but its presentation feedback is still pending,
            // and it must be resolved as discarded, or the client
            // waits forever and the session-lock check's L2 render
            // proof (the discard count) never moves. Nothing is
            // presented on a skipped frame.
            discard_hidden_presentation_feedback(state);
            if state.lock_confirmation_pending() {
                // The confirmation frame was damage-skipped: keep
                // the redraw armed so the lock can still confirm
                // instead of stalling black (2026-12-13).
                marker!("LOCK CONFIRM WAIT backend=nested presented=false");
                state.needs_redraw = true;
            } else {
                state.needs_redraw = false;
            }
            return Ok(());
        };
        let rects: usize = damage.len();
        let area: i32 = damage.iter().map(|rect| rect.size.w * rect.size.h).sum();
        let window: i32 = size.w * size.h;
        marker!("DAMAGE rects={rects} area={area} window={window}");

        let mut frame = renderer.render(&mut framebuffer, size, Transform::Flipped180)?;
        frame.clear(Color32F::new(0.05, 0.05, 0.08, 1.0), damage)?;
        draw_render_elements(&mut frame, 1.0, &combined, damage)?;
        let _ = frame.finish()?;
    }

    let time = state.start_time.elapsed().as_millis() as u32;
    send_frames(state, time);

    // The parent compositor does the vsync for us.
    backend.submit(damage.as_deref())?;

    // Presentation-time feedback for surfaces that asked for it (only
    // for a frame that was actually submitted).
    send_presentation_feedback(state);

    if state.frames_presented == 0 {
        marker!("FIRST FRAME PRESENTED size={}x{}", size.w, size.h);
    }
    state.frames_presented += 1;
    state.needs_redraw = false;
    Ok(())
}

/// Apply a pending per-output runtime change on the nested
/// backend (C2): the single output's scale/transform from its
/// runtime record, the logical size, and a space refresh. There
/// is no modeset — the winit window is the mode, and only the
/// current size is a valid mode (see `modes_for_output`), so a
/// mode request can only name it. The arrangement is meaningless
/// with one output. The runtime record is the source of truth;
/// the wl output state is brought to it, and the dirty flag is
/// cleared. The caller (the loop) runs this once per round when
/// the flag is set, mirroring the standalone backend's
/// `apply_display_mode_change`.
fn apply_output_runtime_nested(state: &mut GenesisState) {
    let output = state.output.clone();
    let name = output.name();
    if let Some(runtime) = state.output_runtime.get(&name).copied() {
        let current_scale = output.current_scale().fractional_scale();
        // The runtime record is the mode in effect: a client
        // `set_custom_mode` (or a `set_mode` to a reported mode)
        // changes it, and the wl output follows — the same way a
        // real panel's mode event follows a modeset. The winit
        // window stays its physical size; the compositor renders
        // the logical output and the window scales it, like a
        // panel showing a lower mode.
        let target_mode = smithay::output::Mode {
            size: Size::<i32, Physical>::from((
                i32::from(runtime.mode.0),
                i32::from(runtime.mode.1),
            )),
            refresh: i32::try_from(runtime.refresh).unwrap_or(0),
        };
        let mode_changed = output
            .current_mode()
            .map(|mode| mode.size != target_mode.size || mode.refresh != target_mode.refresh)
            .unwrap_or(true);
        if mode_changed
            || runtime.scale != current_scale
            || runtime.transform != output.current_transform()
        {
            output.change_current_state(
                Some(target_mode),
                Some(runtime.transform),
                // `output::Scale` (the wl-output scale enum), not
                // `utils::Scale` (the render-element scale). C3:
                // the scale is fractional (see
                // `display::scale_for_output`).
                Some(crate::display::scale_for_output(runtime.scale)),
                Some(Point::from((0, 0))),
            );
            state.output_scale = runtime.scale;
            state.output_transform = runtime.transform;
        }
        // The logical size follows the runtime mode (the mode in
        // effect) through the runtime scale/transform.
        let physical =
            Size::<i32, Physical>::from((i32::from(runtime.mode.0), i32::from(runtime.mode.1)));
        state.output_size =
            crate::display::logical_size(physical, runtime.scale, runtime.transform);
        state.space.refresh();
        state.needs_redraw = true;
    }
    state.display_mode_dirty = false;
}

/// Run the nested compositor until shutdown. Returns `Ok(())` on a clean
/// exit (signal or window close); errors are fatal startup/runtime
/// failures and are reported by `main`.
pub fn run(
    socket_name: &str,
    output_size: Size<i32, Logical>,
    runtime_pid: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map_err(|_| "XDG_RUNTIME_DIR is not set; the Wayland socket has nowhere to live")?;

    let mut display: Display<GenesisState> = Display::new()?;
    let mut dh = display.handle();

    let mut state = GenesisState::new(dh.clone(), output_size);

    let listener = ListeningSocket::bind(socket_name)?;
    let mut clients = Vec::new();

    let (mut backend, mut winit) = winit::init_from_attributes::<GlesRenderer>(
        WinitWindow::default_attributes()
            .with_inner_size(LogicalSize::new(output_size.w as f64, output_size.h as f64))
            .with_title("SevynOS — Genesis (nested)")
            .with_visible(true),
    )?;

    let mut bridge = BridgeServer::bind(&runtime_dir, runtime_pid)?;
    // logind (PrepareForSleep / session Lock-Unlock / delay
    // inhibitor — see `logind.rs`). Absent bus = no logind, which
    // is the normal nested/CI case.
    let mut logind = LogindClient::connect(&mut state);

    // Children (the Shell, test clients) connect through this socket.
    std::env::set_var("WAYLAND_DISPLAY", socket_name);

    marker!(
        "READY socket={socket_name} bridge={} output={}x{} backend=winit runtime_pid={}",
        bridge.path.display(),
        output_size.w,
        output_size.h,
        runtime_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "(any same-uid)".to_string())
    );

    let mut close_requested = false;

    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) || close_requested {
            break;
        }

        let status = winit.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, .. } => {
                // The parent compositor resized our window: the output
                // follows it. The logical size is the window size
                // through the runtime scale/transform (C2 — scale 1
                // in Stage 2, until a protocol client changes it).
                let physical = Size::from((size.w, size.h));
                let name = state.output.name();
                let (scale, transform) = state
                    .output_runtime
                    .get(&name)
                    .map(|runtime| (runtime.scale, runtime.transform))
                    .unwrap_or((1.0, Transform::Normal));
                state.output_size = crate::display::logical_size(physical, scale, transform);
                state.output_physical_size = physical;
                // Phase C2: the mode IS the window size — the
                // runtime record tracks it, so the protocol head
                // advertises the new mode.
                if let Some(record) = state.output_runtime.get_mut(&name) {
                    record.mode = (
                        u16::try_from(size.w).unwrap_or(0),
                        u16::try_from(size.h).unwrap_or(0),
                    );
                    record.refresh = 60_000;
                }
                state.output.change_current_state(
                    Some(Mode {
                        size: Size::<i32, Physical>::from((size.w, size.h)),
                        refresh: 60000,
                    }),
                    None,
                    None,
                    None,
                );
                state.space.refresh();
                state.needs_redraw = true;
                // Phase C2: the head's mode changed — broadcast the
                // new mode list + current mode to bound managers.
                let dh = state.dh.clone();
                crate::output_management::OutputManagementState::broadcast(&mut state, &dh);
            }
            WinitEvent::Input(event) => input::dispatch_input_event(&mut state, event),
            WinitEvent::CloseRequested => {
                close_requested = true;
            }
            WinitEvent::Redraw => {
                state.needs_redraw = true;
            }
            _ => {}
        });

        match status {
            PumpStatus::Continue => {}
            PumpStatus::Exit(_) => break,
        }

        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) || close_requested {
            break;
        }

        if let Some(stream) = listener.accept()? {
            let data = Arc::new(ClientState {
                events: state.client_events.clone(),
                ..Default::default()
            });
            match dh.insert_client(stream, data) {
                Ok(client) => {
                    // The pid is only known once the client exists: read
                    // it from the connection credentials and stash it in
                    // the client data, so `disconnected` can report it.
                    let pid = client
                        .get_credentials(&dh)
                        .ok()
                        .map(|credentials| credentials.pid as u32);
                    if let Some(pid) = pid {
                        if let Some(client_state) = client.get_data::<ClientState>() {
                            if let Ok(mut slot) = client_state.pid.lock() {
                                *slot = Some(pid);
                            }
                        }
                    }
                    if let Ok(mut events) = state.client_events.lock() {
                        events.push(ClientEvent::Connected { pid });
                    }
                    clients.push(client);
                }
                Err(err) => diag!("failed to accept a Wayland client: {err}"),
            }
        }

        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;

        state.drain_client_events();
        state.reconcile_surfaces();
        state.prune_lock_surfaces();
        if let Some(logind) = logind.as_mut() {
            logind.poll(&mut state);
        }
        bridge.poll(&mut state);
        // C9: advance the animation clock before the redraw check —
        // progress is a pure function of wall-clock time, and while
        // any animation is active `needs_redraw` stays set (see
        // `advance_animations`).
        state.advance_animations();

        // Idle: pump the notifier's timers and log DPMS transitions.
        // Nested mode owns no panel, so a transition is a no-op that
        // is logged once (the parent compositor owns DPMS); the state
        // still tracks idle/wake so the markers stay truthful.
        state.pump_idle_timers();
        // Menus (M3): open any submenu whose 300 ms hover delay has
        // elapsed. The nested loop ticks every 2 ms, so the poll is
        // the timer — no wakeup source is needed here (the DRM
        // backend arms a one-shot timer instead — see `drm.rs`).
        state.poll_menu_hover();
        // C14: forward any slow-keys press whose hold delay has
        // elapsed (same 2 ms tick as the menu poll — no wakeup
        // source is needed here; the DRM backend arms a one-shot
        // timer instead).
        state.poll_slow_keys();
        // Phase C15: the suspend / lid poll. Nested has no panel
        // and no kernel to suspend, so a suspend is a dry run: the
        // phase machine still runs (lock grace, phase, events,
        // DPMS), the executor writes nothing, and the resume path
        // proves the state machine without touching the host.
        // The nested loop ticks every 2 ms, so the poll is the
        // timer — no wakeup source is needed here.
        match state.poll_power() {
            PowerAction::None => {}
            PowerAction::DpmsApply => {
                diag!("lid: internal panel DPMS apply (nested mode: DPMS is a no-op)")
            }
            PowerAction::SuspendNow { reason } => {
                state.begin_suspend(&reason);
                match execute_suspend(&suspend_target(state.standalone)) {
                    Ok(()) => {
                        state.needs_redraw = true;
                        state.finish_resume();
                    }
                    Err(err) => state.abort_suspend(&err),
                }
            }
        }
        // Resume re-modeset: nested has no modeset (the winit
        // window is the panel), so the armed flag just clears.
        if state.power.resume_modeset_pending {
            state.power.resume_modeset_pending = false;
            diag!("resume: re-modeset skipped (nested mode)");
        }
        // C18: per-output DPMS transitions — input wakes only the
        // output it happened on, idle powers only the outputs that
        // have actually been idle off.
        for (name, on) in state.poll_idle_outputs() {
            diag!(
                "idle: display {name} would power {} (nested mode: DPMS is a no-op)",
                if on { "on" } else { "off" }
            );
        }

        // Phase C2: a pending output-management / bridge display
        // change applies here — the nested backend has no modeset
        // (the winit window IS the panel), so the apply is the wl
        // output state + the logical size + a space refresh (see
        // `apply_output_runtime_nested`, below). The mode follows
        // the runtime record, so a client `set_custom_mode` shows
        // up as a wl mode event; the window itself does not resize.
        if state.display_mode_dirty {
            apply_output_runtime_nested(&mut state);
        }

        if state.needs_redraw {
            if let Err(err) = render(&mut state, &mut backend) {
                diag!("render failed: {err}");
            }
        }

        // Idle sleep: the loop is event-driven (winit pump + client
        // dispatch), not a frame pump. 2 ms keeps input latency low
        // without busy-spinning.
        std::thread::sleep(Duration::from_millis(2));
    }

    // Clean shutdown: ask every application to close, flush the requests,
    // then exit. The nested check asserts no client survives us.
    state.close_all_surfaces();
    let _ = display.dispatch_clients(&mut state);
    let _ = display.flush_clients();
    let _ = std::fs::remove_file(&bridge.path);
    marker!("SHUTDOWN clean");
    Ok(())
}
