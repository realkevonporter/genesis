// SPDX-License-Identifier: GPL-3.0-or-later
//! Screencopy protocols — Phase C1.
//!
//! `wlr-screencopy` (output + region, v3) and its successor
//! `ext-image-copy-capture` (sessions from output sources, v1) plus
//! the `ext-output-image-capture-source` manager. Smithay 0.7.0 ships
//! no screencopy module at all (see `capture.rs`), so Genesis
//! implements both protocols from the maintained generated types:
//! `wayland-protocols-wlr` for `wlr-screencopy`, `wayland-protocols`
//! (staging) for the `ext` pair.
//!
//! ## Frame source
//!
//! The frame source is the `capture.rs` offscreen-readback path
//! (`capture_offscreen`: `Offscreen` + `ExportMem`, `Abgr8888` →
//! top-down RGBA). A screencopy frame is a second, independent render
//! of the target output's scene — it never touches the presented
//! frame, the DRM damage tracker, or the page-flip queue — and the
//! RGBA is written into the client's shm buffer with an R↔B swizzle
//! into the advertised `Argb8888` layout.
//!
//! ## Buffers: shm + linear dmabuf
//!
//! Genesis advertises the `wl_shm` buffer event (`wlr`) /
//! `shm_format` constraint (`ext`), both `Argb8888`, plus
//! `linux_dmabuf` (wlr v3) / `dmabuf_format` + `dmabuf_device`
//! (ext) for `ARGB8888`/`XRGB8888` with a linear (or implicit)
//! modifier — the CPU-mappable set the readback write path can
//! fill via `Dmabuf::map_plane`. Tiled-modifier dmabufs are
//! refused (`InvalidBuffer` / `failed(buffer_constraints)`), as
//! are other formats/sizes. Buffers are validated at `copy` /
//! `attach_buffer` time and re-checked at resolve time.
//!
//! ## Permission: the bridge capture's refusal
//!
//! There is no separate permission model: the same
//! `sensitive_surface_visible` rule as the bridge `capture` op
//! (`capture.rs`, S3) applies, checked at `copy` / `capture` time
//! (the frame fails immediately) and re-checked at resolve time (a
//! sensitive surface that appeared in between still refuses, and
//! nothing is written). The lock screen refuses by itself.
//!
//! ## Deferred resolution
//!
//! Like the bridge capture, a `copy` / `capture` only records a
//! pending frame and sets `needs_redraw`; the backends resolve it
//! after the next presented frame (`resolve_screencopy_for_output`,
//! called from `backend.rs` / `drm.rs`), so the pixels are always
//! from a fresh render. Pending frames hold `Weak` resource refs — a
//! strong ref would prevent the client's `destroy` from firing — and
//! dead ones are pruned at resolve time. A client's `destroy` on a
//! frame or session removes its pending entry. A backend that cannot
//! render (paused, no output, no renderer) fails every pending frame
//! (`fail_pending_screencopy`), mirroring `fail_pending_capture`.
//!
//! ## Cursor
//!
//! `overlay_cursor` (`wlr`) / `paint_cursors` (`ext`) controls
//! whether the cursor element (`Kind::Cursor`) is in the captured
//! scene. The backends render the overlay-on group with the full
//! element list and the overlay-off group with the cursor filtered
//! out — at most two offscreen renders per output per round. In the
//! nested backend the scene has no cursor element (the parent
//! compositor draws it), so `overlay_cursor` is a no-op there.
//!
//! The `ext` cursor session (`create_pointer_cursor_session`) is
//! implemented: its capture session renders the cursor element alone
//! (transparent clear, cropped to the cursor rect) and the session
//! receives `enter` / `leave` / `position` / `hotspot` from the
//! per-loop sync (`sync_cursor_sessions`, called from
//! `reconcile_surfaces` beside `sync_foreign_toplevels`).
//!
//! ## Regions
//!
//! A `wlr` region is in output-logical coordinates and is scaled by
//! the output's fractional scale into the captured frame's physical
//! pixels, then clamped to the output. A region capture on a
//! non-`Normal` output transform fails (`failed`): the logical→
//! physical mapping is not defined there in C1. Full-output
//! captures work on any transform.
//!
//! ## Not in C1 (follow-ups)
//!
//! * `ext-foreign-toplevel-image-capture-source-v1` (per-toplevel
//!   sources): needs a different element path — a toplevel's scene
//!   is not an output's scene.
//! * Output removal mid-session: `output_removed` (called from
//!   `GenesisState::remove_output`) sends `stopped` to the affected
//!   `ext` sessions and fails their frames, so a removed output never
//!   leaves a session hanging.

use std::time::{SystemTime, UNIX_EPOCH};

use smithay::{
    backend::renderer::{
        element::{
            memory::MemoryRenderBufferRenderElement, surface::WaylandSurfaceRenderElement, Kind,
            RenderElement,
        },
        utils::draw_render_elements,
        ExportMem, Frame, Offscreen, Renderer,
    },
    output::Output,
    reexports::wayland_server::{
        backend::GlobalId,
        protocol::{wl_buffer::WlBuffer, wl_output, wl_shm},
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::{
        compositor::{with_states, BufferAssignment, SurfaceAttributes},
        shm::{with_buffer_contents, with_buffer_contents_mut, BufferAccessError, BufferData},
    },
};
use wayland_protocols::ext::{
    image_capture_source::v1::server::{
        ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
        ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
    },
    image_copy_capture::v1::server::{
        ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};
use wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};

use crate::{
    capture::{capture_offscreen, sensitive_surface_visible, CapturedFrame},
    cursor::{resolve_themed_cursor, CURSOR_SIZE},
    marker,
    server::GenesisState,
};

/// The advertised `zwlr_screencopy_manager_v1` version: 3, the latest
/// in the XML (v3 adds `capture_output_region`).
pub const WLR_MANAGER_VERSION: u32 = 3;
/// The advertised `ext_image_copy_capture_manager_v1` version: 1.
pub const EXT_MANAGER_VERSION: u32 = 1;
/// The advertised `ext_output_image_capture_source_manager_v1`
/// version: 1.
pub const EXT_OUTPUT_SOURCE_MANAGER_VERSION: u32 = 1;

/// The only shm format Genesis advertises for screencopy buffers.
pub const SCREENSHOT_FORMAT: wl_shm::Format = wl_shm::Format::Argb8888;

/// Current wall-clock time as `(tv_sec_hi, tv_sec_lo, tv_nsec)` for
/// the `ready` / `presentation_time` events. The protocols allow an
/// arbitrary offset at start, so wall clock is fine.
fn now_timespec() -> (u32, u32, u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    ((secs >> 32) as u32, secs as u32, now.subsec_nanos())
}

/// Validate a client's shm buffer against the frame it must hold:
/// shm, the advertised format, exactly this size, a stride that fits
/// a row, and a pool large enough for every row. Pure — testable
/// without a display.
fn validate_buffer_data(
    data: &BufferData,
    pool_len: usize,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if data.format != SCREENSHOT_FORMAT {
        return Err(format!(
            "buffer format {data:?} is not Argb8888",
            data = data.format
        ));
    }
    if data.width != width as i32 || data.height != height as i32 {
        return Err(format!(
            "buffer size {}x{} does not match frame {}x{}",
            data.width, data.height, width, height
        ));
    }
    if data.stride < width as i32 * 4 {
        return Err(format!(
            "buffer stride {} is too small for width {width}",
            data.stride
        ));
    }
    // offset + stride*(height-1) + width*4 must fit in the pool.
    let needed = data.offset.max(0) as usize
        + data.stride.max(0) as usize * (height as usize).saturating_sub(1)
        + width as usize * 4;
    if pool_len < needed {
        return Err(format!(
            "shm pool too small: {pool_len} bytes for a {width}x{height} frame"
        ));
    }
    Ok(())
}

/// Peek at a client's shm buffer and validate it (see
/// [`validate_buffer_data`]). `Err` means the buffer is not shm, the
/// pool is bad (the client is already dead — `with_buffer_contents`
/// posts the fatal `wl_shm` error), or the dimensions do not match.
fn validate_shm_buffer(buffer: &WlBuffer, width: u32, height: u32) -> Result<BufferData, String> {
    match with_buffer_contents(buffer, |_ptr, pool_len, data| {
        validate_buffer_data(&data, pool_len, width, height).map(|()| data)
    }) {
        Ok(Ok(data)) => Ok(data),
        Ok(Err(err)) => Err(err),
        Err(BufferAccessError::NotManaged) => Err("buffer is not a wl_shm buffer".to_string()),
        Err(BufferAccessError::BadMap) => {
            Err("shm pool is bad (client already disconnected)".to_string())
        }
        Err(err) => Err(format!("cannot access shm buffer: {err:?}")),
    }
}

/// A validated capture buffer: shm, or a linear dmabuf (stride of
/// its single plane).
#[derive(Clone, Copy)]
enum CaptureBuffer {
    Shm,
    Dmabuf,
}

/// Validate a linux-dmabuf buffer: ARGB/XRGB8888, exact size,
/// single plane, linear/implicit modifier (CPU-mappable), stride
/// fits a row.
fn validate_dmabuf_buffer(
    buffer: &WlBuffer,
    width: u32,
    height: u32,
) -> Result<CaptureBuffer, String> {
    use smithay::backend::allocator::{dmabuf::Dmabuf, Buffer as _, Fourcc, Modifier};
    let dmabuf: &Dmabuf = smithay::wayland::dmabuf::get_dmabuf(buffer)
        .map_err(|_| "buffer is neither wl_shm nor linux-dmabuf".to_string())?;
    if !matches!(dmabuf.format().code, Fourcc::Argb8888 | Fourcc::Xrgb8888) {
        return Err(format!(
            "dmabuf format {:?} is not ARGB/XRGB8888",
            dmabuf.format().code
        ));
    }
    if dmabuf.format().modifier != Modifier::Linear && dmabuf.format().modifier != Modifier::Invalid
    {
        return Err("dmabuf modifier is not linear".to_string());
    }
    if dmabuf.width() != width || dmabuf.height() != height {
        return Err(format!(
            "dmabuf size {}x{} does not match frame {width}x{height}",
            dmabuf.width(),
            dmabuf.height()
        ));
    }
    let strides: Vec<u32> = dmabuf.strides().collect();
    if strides.len() != 1 || strides[0] < width * 4 {
        return Err("dmabuf must have one plane with stride >= width*4".to_string());
    }
    Ok(CaptureBuffer::Dmabuf)
}

/// Validate either buffer kind.
fn validate_capture_buffer(
    buffer: &WlBuffer,
    width: u32,
    height: u32,
) -> Result<CaptureBuffer, String> {
    match validate_shm_buffer(buffer, width, height) {
        Ok(_) => Ok(CaptureBuffer::Shm),
        Err(shm_err) => validate_dmabuf_buffer(buffer, width, height)
            .map_err(|dmabuf_err| format!("{shm_err}; {dmabuf_err}")),
    }
}

/// Write a captured frame into a linear dmabuf via CPU mapping
/// (same swizzle as shm; stride from validation, re-read here).
fn write_frame_to_dmabuf(
    buffer: &WlBuffer,
    captured: &CapturedFrame,
    region: Option<Rectangle<i32, Buffer>>,
) -> Result<(), String> {
    use smithay::backend::allocator::{
        dmabuf::{DmabufMappingMode, DmabufSyncFlags},
        Buffer as _,
    };
    let dmabuf = smithay::wayland::dmabuf::get_dmabuf(buffer)
        .map_err(|_| "buffer is not linux-dmabuf".to_string())?
        .clone();
    let stride = dmabuf.strides().next().ok_or("dmabuf has no plane")? as i32;
    let data = BufferData {
        offset: 0,
        width: dmabuf.width() as i32,
        height: dmabuf.height() as i32,
        stride,
        format: SCREENSHOT_FORMAT,
    };
    dmabuf
        .sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::WRITE)
        .map_err(|err| format!("dmabuf sync start failed: {err:?}"))?;
    let result = (|| {
        let mapping = dmabuf
            .map_plane(0, DmabufMappingMode::WRITE)
            .map_err(|err| format!("dmabuf map failed: {err:?}"))?;
        // SAFETY: mapping is valid for its length while alive.
        let buf =
            unsafe { std::slice::from_raw_parts_mut(mapping.ptr() as *mut u8, mapping.length()) };
        write_frame_to_shm(buf, &data, captured, region)
    })();
    let _ = dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::WRITE);
    result
}

/// Map a `wlr` region (output-logical coordinates) into the captured
/// frame's buffer coordinates (physical pixels): scale by the
/// output's fractional scale, clamp to the frame. `None` when the
/// region does not intersect the output at all. Pure — testable.
fn scale_region(
    region: Rectangle<i32, Logical>,
    scale: f64,
    frame_w: u32,
    frame_h: u32,
) -> Option<Rectangle<i32, Buffer>> {
    let x = (region.loc.x as f64 * scale).round() as i32;
    let y = (region.loc.y as f64 * scale).round() as i32;
    let w = (region.size.w as f64 * scale).round() as i32;
    let h = (region.size.h as f64 * scale).round() as i32;
    let rect = Rectangle::<i32, Buffer>::new(Point::from((x, y)), Size::from((w, h)));
    let frame = Rectangle::<i32, Buffer>::new(
        Point::from((0, 0)),
        Size::from((frame_w as i32, frame_h as i32)),
    );
    let clipped = rect.intersection(frame)?;
    if clipped.size.w <= 0 || clipped.size.h <= 0 {
        None
    } else {
        Some(clipped)
    }
}

/// Write a captured frame (top-down RGBA) into a client's shm buffer,
/// swizzling R↔B into the advertised `Argb8888` layout (B, G, R,
/// 0xFF per pixel — `wl_shm` `Argb8888` is little-endian B,G,R,A in
/// memory). `region` crops the frame first (`wlr` region capture);
/// `None` writes the whole frame. `buf` is the whole pool; `data` is
/// this buffer's offset/stride (already validated by
/// [`validate_buffer_data`]). Pure — testable with a `Vec`.
fn write_frame_to_shm(
    buf: &mut [u8],
    data: &BufferData,
    frame: &CapturedFrame,
    region: Option<Rectangle<i32, Buffer>>,
) -> Result<(), String> {
    let region = region.unwrap_or_else(|| {
        Rectangle::new(
            Point::from((0, 0)),
            Size::from((frame.width as i32, frame.height as i32)),
        )
    });
    if region.loc.x < 0
        || region.loc.y < 0
        || region.loc.x + region.size.w > frame.width as i32
        || region.loc.y + region.size.h > frame.height as i32
    {
        return Err("region lies outside the captured frame".to_string());
    }
    let dst_w = region.size.w as usize;
    let dst_h = region.size.h as usize;
    let dst_stride = data.stride.max(0) as usize;
    let dst_offset = data.offset.max(0) as usize;
    let needed = dst_offset + dst_stride * dst_h.saturating_sub(1) + dst_w * 4;
    if buf.len() < needed {
        return Err("shm pool too small for the frame".to_string());
    }
    let src_w = frame.width as usize;
    for row in 0..dst_h {
        let src_y = region.loc.y as usize + row;
        let src_x = region.loc.x as usize;
        let src_start = (src_y * src_w + src_x) * 4;
        let dst_start = dst_offset + row * dst_stride;
        for col in 0..dst_w {
            let s = src_start + col * 4;
            let d = dst_start + col * 4;
            buf[d] = frame.rgba[s + 2]; // B
            buf[d + 1] = frame.rgba[s + 1]; // G
            buf[d + 2] = frame.rgba[s]; // R
            buf[d + 3] = 0xFF; // A (opaque)
        }
    }
    Ok(())
}

/// Smithay's `Transform` as the `wl_output::Transform` the `ext`
/// `transform` event carries.
fn wl_output_transform(transform: Transform) -> wl_output::Transform {
    match transform {
        Transform::Normal => wl_output::Transform::Normal,
        Transform::_90 => wl_output::Transform::_90,
        Transform::_180 => wl_output::Transform::_180,
        Transform::_270 => wl_output::Transform::_270,
        Transform::Flipped => wl_output::Transform::Flipped,
        Transform::Flipped90 => wl_output::Transform::Flipped90,
        Transform::Flipped180 => wl_output::Transform::Flipped180,
        Transform::Flipped270 => wl_output::Transform::Flipped270,
    }
}

/// The output's physical size through its transform — the size the
/// compositor presents, and the size a capture buffer must be.
fn output_frame_size(output: &Output) -> Option<(u32, u32)> {
    let mode = output.current_mode()?;
    let size = output.current_transform().transform_size(mode.size);
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    Some((size.w as u32, size.h as u32))
}

/// The client-set cursor surface's buffer size, if it is shm (the
/// usual case). `None` when there is no buffer, it is not shm, or
/// the surface state cannot be read.
fn surface_buffer_size(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Option<(u32, u32)> {
    let buffer = with_states(surface, |states| {
        match states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .buffer
        {
            Some(BufferAssignment::NewBuffer(ref buffer)) => Some(buffer.clone()),
            _ => None,
        }
    })?;
    with_buffer_contents(&buffer, |_ptr, _len, data| {
        (data.width as u32, data.height as u32)
    })
    .ok()
}

/// The cursor image's size, for a cursor session's `buffer_size`
/// constraint: the client-set surface's buffer when one is set, the
/// themed shape's size otherwise, the built-in 16×16 arrow as the
/// last resort. A non-shm client cursor falls back to 16×16 — the
/// frame capture still renders the real cursor element and fails
/// with `buffer_constraints` if the size differs, so the client
/// re-allocates.
fn cursor_image_size(state: &GenesisState) -> (u32, u32) {
    if let Some((surface, _hotspot)) = &state.cursor_surface {
        if let Some(size) = surface_buffer_size(surface) {
            return size;
        }
    }
    if let Some(themed) = resolve_themed_cursor(
        &state.cursor_theme,
        state.frame_cursor_shape,
        state.cursor_named,
    ) {
        return (themed.size.0.max(1) as u32, themed.size.1.max(1) as u32);
    }
    (CURSOR_SIZE as u32, CURSOR_SIZE as u32)
}

/// The cursor's hotspot, for the cursor session's `hotspot` event:
/// the client-set surface's hotspot, the themed shape's hotspot,
/// or (0, 0) for the built-in arrow.
fn cursor_hotspot(state: &GenesisState) -> Point<i32, Logical> {
    if let Some((_surface, hotspot)) = &state.cursor_surface {
        return *hotspot;
    }
    if let Some(themed) = resolve_themed_cursor(
        &state.cursor_theme,
        state.frame_cursor_shape,
        state.cursor_named,
    ) {
        return Point::from((themed.hotspot.0, themed.hotspot.1));
    }
    Point::from((0, 0))
}

/// One `wlr` frame, from `capture_output` until it is resolved or
/// destroyed.
struct WlrFrame {
    id: u64,
    frame: Weak<ZwlrScreencopyFrameV1>,
    output: Output,
    region: Option<Rectangle<i32, Logical>>,
    overlay_cursor: bool,
    /// `copy` (or `copy_with_damage`) was sent: the buffer is
    /// attached and the frame is pending resolution.
    used: bool,
    buffer: Option<WlBuffer>,
    buffer_data: Option<CaptureBuffer>,
}

/// One `ext` session (output source), from `create_session` until it
/// is destroyed or its output goes away.
struct ExtSession {
    id: u64,
    session: Weak<ExtImageCopyCaptureSessionV1>,
    output: Output,
    paint_cursors: bool,
    /// The live frame's id, if one exists (`DuplicateFrame` while set).
    frame_id: Option<u64>,
    /// True when this session captures the cursor image (from a
    /// cursor session's `get_capture_session`), not an output.
    cursor: bool,
}

/// One `ext` frame, from `create_frame` until it is resolved or
/// destroyed.
struct ExtFrame {
    id: u64,
    session_id: u64,
    frame: Weak<ExtImageCopyCaptureFrameV1>,
    overlay_cursor: bool,
    buffer: Option<WlBuffer>,
    buffer_data: Option<CaptureBuffer>,
    /// Client-reported damage (recorded; the capture always covers
    /// the whole output — the protocol lets the compositor ignore it).
    damage: Vec<Rectangle<i32, Buffer>>,
    /// `capture` was sent: the frame is pending resolution.
    captured: bool,
}

/// One `ext` cursor session, from `create_pointer_cursor_session`
/// until it is destroyed. Its capture session (from
/// `get_capture_session`) captures the cursor image alone.
struct CursorSession {
    id: u64,
    session: Weak<ExtImageCopyCaptureCursorSessionV1>,
    output: Output,
    capture_session_id: Option<u64>,
    /// Whether `enter` was sent (so `leave` is sent on exit).
    entered: bool,
    /// Last `position` sent, so a stationary pointer sends nothing.
    last_position: Option<Point<i32, Logical>>,
    /// Last `hotspot` sent.
    last_hotspot: Option<Point<i32, Logical>>,
    /// Last cursor image size sent as a constraint, so a size change
    /// re-sends `buffer_size` + `done` to the capture session.
    last_cursor_size: Option<(u32, u32)>,
}

/// The screencopy state, held on `GenesisState` as
/// `screencopy_state` (see `server.rs`). Created once in
/// `GenesisState::new_inner`; the three globals stay advertised
/// while the compositor runs.
pub struct ScreencopyState {
    /// Retained so the globals stay advertised (dropping a
    /// `GlobalId` unadvertises its global).
    #[allow(dead_code)]
    wlr_manager_global: GlobalId,
    #[allow(dead_code)]
    ext_manager_global: GlobalId,
    #[allow(dead_code)]
    ext_output_source_global: GlobalId,
    next_id: u64,
    wlr_frames: Vec<WlrFrame>,
    ext_sessions: Vec<ExtSession>,
    ext_frames: Vec<ExtFrame>,
    cursor_sessions: Vec<CursorSession>,
    /// DRM device (dev_t) for ext `dmabuf_device`, set by the
    /// standalone backend's dmabuf-feedback rebuild.
    pub dmabuf_device: Option<u64>,
}

impl ScreencopyState {
    /// Advertise the three globals on the display.
    pub fn new(dh: &DisplayHandle) -> Self {
        let wlr_manager_global =
            dh.create_global::<GenesisState, ZwlrScreencopyManagerV1, _>(WLR_MANAGER_VERSION, ());
        let ext_manager_global = dh.create_global::<GenesisState, ExtImageCopyCaptureManagerV1, _>(
            EXT_MANAGER_VERSION,
            (),
        );
        let ext_output_source_global = dh
            .create_global::<GenesisState, ExtOutputImageCaptureSourceManagerV1, _>(
                EXT_OUTPUT_SOURCE_MANAGER_VERSION,
                (),
            );
        Self {
            wlr_manager_global,
            ext_manager_global,
            ext_output_source_global,
            next_id: 1,
            wlr_frames: Vec::new(),
            ext_sessions: Vec::new(),
            ext_frames: Vec::new(),
            cursor_sessions: Vec::new(),
            dmabuf_device: None,
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Send an `ext` session's constraints: the buffer size (the
    /// output's physical size, or the cursor image's size for a
    /// cursor session), the one shm format, and `done`. No
    /// `dmabuf_format` / `dmabuf_device` is sent (shm only, C1).
    fn send_ext_constraints(
        session: &ExtImageCopyCaptureSessionV1,
        width: u32,
        height: u32,
        dmabuf_device: Option<u64>,
    ) {
        session.buffer_size(width, height);
        session.shm_format(SCREENSHOT_FORMAT);
        if let Some(device) = dmabuf_device {
            session.dmabuf_device(device.to_ne_bytes().to_vec());
        }
        // ARGB8888 + XRGB8888, linear/implicit modifiers only.
        for fourcc in [0x34325241u32, 0x34325258] {
            let mut modifiers = Vec::new();
            modifiers.extend_from_slice(&0u64.to_ne_bytes());
            modifiers.extend_from_slice(&u64::MAX.to_ne_bytes());
            session.dmabuf_format(fourcc, modifiers);
        }
        session.done();
    }

    /// Whether any frame is pending resolution (a render round must
    /// serve it).
    pub fn has_pending_frames(&self) -> bool {
        self.wlr_frames.iter().any(|frame| frame.used)
            || self.ext_frames.iter().any(|frame| frame.captured)
    }

    /// The distinct outputs with pending frames, so a backend
    /// resolves each once (a frame targets exactly one output).
    pub fn pending_outputs(&self) -> Vec<Output> {
        let mut outputs: Vec<Output> = Vec::new();
        for frame in self.wlr_frames.iter().filter(|frame| frame.used) {
            if !outputs.contains(&frame.output) {
                outputs.push(frame.output.clone());
            }
        }
        for frame in self.ext_frames.iter().filter(|frame| frame.captured) {
            let Some(session) = self
                .ext_sessions
                .iter()
                .find(|session| session.id == frame.session_id)
            else {
                continue;
            };
            if !outputs.contains(&session.output) {
                outputs.push(session.output.clone());
            }
        }
        outputs
    }

    /// Drain the pending frames for one output (wlr + ext), so the
    /// backend resolves exactly those. Frames whose resource is
    /// already dead are dropped silently here (the client destroyed
    /// them before the render round).
    fn take_pending_for(&mut self, output: &Output) -> (Vec<WlrFrame>, Vec<ExtFrame>) {
        let mut wlr = Vec::new();
        let mut i = 0;
        while i < self.wlr_frames.len() {
            if self.wlr_frames[i].used && self.wlr_frames[i].output == *output {
                wlr.push(self.wlr_frames.remove(i));
            } else {
                i += 1;
            }
        }
        let mut ext = Vec::new();
        let mut j = 0;
        while j < self.ext_frames.len() {
            let frame = &self.ext_frames[j];
            if !frame.captured {
                j += 1;
                continue;
            }
            let Some(session) = self
                .ext_sessions
                .iter()
                .find(|session| session.id == frame.session_id)
            else {
                // The session is gone; drop the orphaned frame.
                self.ext_frames.remove(j);
                continue;
            };
            if session.output == *output {
                let frame = self.ext_frames.remove(j);
                // The frame is resolved this round, so its session
                // may create a new one afterwards.
                if let Some(session) = self
                    .ext_sessions
                    .iter_mut()
                    .find(|session| session.id == frame.session_id)
                {
                    if session.frame_id == Some(frame.id) {
                        session.frame_id = None;
                    }
                }
                ext.push(frame);
            } else {
                j += 1;
            }
        }
        (wlr, ext)
    }

    /// Send `failed` to one `wlr` frame (best-effort: a dead resource
    /// is a no-op).
    fn fail_wlr_frame(frame: &WlrFrame) {
        if let Ok(resource) = frame.frame.upgrade() {
            resource.failed();
        }
    }

    /// Send `failed` to one `ext` frame with a reason.
    fn fail_ext_frame(frame: &ExtFrame, reason: ext_image_copy_capture_frame_v1::FailureReason) {
        if let Ok(resource) = frame.frame.upgrade() {
            resource.failed(reason);
        }
    }

    /// Fail every pending frame without rendering (the backend
    /// cannot render: paused, no output, no renderer). Mirrors
    /// `fail_pending_capture`. A no-op when nothing is pending.
    fn fail_all_pending(&mut self) {
        if !self.has_pending_frames() {
            return;
        }
        marker!("SCREENCOPY FAILED reason=backend cannot render");
        for frame in self.wlr_frames.drain(..) {
            if frame.used {
                Self::fail_wlr_frame(&frame);
            }
        }
        for frame in self.ext_frames.drain(..) {
            if frame.captured {
                Self::fail_ext_frame(
                    &frame,
                    ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
            }
        }
        for session in self.ext_sessions.iter_mut() {
            session.frame_id = None;
        }
    }

    /// An output went away (`GenesisState::remove_output`): send
    /// `stopped` to the affected `ext` sessions and fail their
    /// frames (`Stopped`), fail the affected `wlr` frames, and drop
    /// the affected cursor sessions. A session on a live output is
    /// untouched.
    pub fn output_removed(&mut self, output: &Output) {
        for session in self.ext_sessions.iter() {
            if session.output != *output {
                continue;
            }
            if let Ok(resource) = session.session.upgrade() {
                resource.stopped();
            }
        }
        let mut i = 0;
        while i < self.ext_frames.len() {
            let session_id = self.ext_frames[i].session_id;
            let Some(session) = self
                .ext_sessions
                .iter()
                .find(|session| session.id == session_id)
            else {
                i += 1;
                continue;
            };
            if session.output == *output {
                let frame = self.ext_frames.remove(i);
                if frame.captured {
                    Self::fail_ext_frame(
                        &frame,
                        ext_image_copy_capture_frame_v1::FailureReason::Stopped,
                    );
                }
            } else {
                i += 1;
            }
        }
        for session in self.ext_sessions.iter_mut() {
            if session.output == *output {
                session.frame_id = None;
            }
        }
        self.wlr_frames.retain(|frame| {
            if frame.output == *output {
                if frame.used {
                    Self::fail_wlr_frame(frame);
                }
                false
            } else {
                true
            }
        });
        self.cursor_sessions
            .retain(|session| session.output != *output);
    }

    /// The per-loop cursor-session sync: for each cursor session,
    /// compare the pointer location to the source output's geometry
    /// and send `enter` / `leave` / `position` / `hotspot` as the
    /// state changes. Called from `reconcile_surfaces` beside
    /// `sync_foreign_toplevels`. A cursor session whose capture
    /// session's constraints no longer match the cursor image size
    /// gets fresh `buffer_size` + `done` events. Takes the whole
    /// state (not `&mut self` + `&GenesisState`) so the call site
    /// does not borrow the state twice.
    pub fn sync_cursor_sessions(state: &mut GenesisState) {
        let pointer = state.pointer_location;
        let hotspot = cursor_hotspot(state);
        let cursor_size = cursor_image_size(state);
        let sc = &mut state.screencopy_state;
        for session in sc.cursor_sessions.iter_mut() {
            let Ok(resource) = session.session.upgrade() else {
                continue;
            };
            // The output's logical geometry: its location plus its
            // physical size divided by its scale.
            let Some((phys_w, phys_h)) = output_frame_size(&session.output) else {
                continue;
            };
            let scale = session.output.current_scale().fractional_scale().max(1.0);
            let geo = Rectangle::<i32, Logical>::new(
                session.output.current_location(),
                Size::from((
                    (phys_w as f64 / scale).round() as i32,
                    (phys_h as f64 / scale).round() as i32,
                )),
            );
            let inside = geo.contains(Point::from((pointer.x as i32, pointer.y as i32)));
            if inside && !session.entered {
                resource.enter();
                session.entered = true;
            } else if !inside && session.entered {
                resource.leave();
                session.entered = false;
                session.last_position = None;
            }
            if inside {
                let position = Point::<i32, Logical>::from((
                    pointer.x as i32 - geo.loc.x,
                    pointer.y as i32 - geo.loc.y,
                ));
                if session.last_position != Some(position) {
                    resource.position(position.x, position.y);
                    session.last_position = Some(position);
                }
                if session.last_hotspot != Some(hotspot) {
                    resource.hotspot(hotspot.x, hotspot.y);
                    session.last_hotspot = Some(hotspot);
                }
            }
            // A cursor-size change re-sends the capture session's
            // constraints, so the client re-allocates its buffer.
            if session.last_cursor_size != Some(cursor_size) {
                session.last_cursor_size = Some(cursor_size);
                if let Some(capture_id) = session.capture_session_id {
                    if let Some(capture) = sc
                        .ext_sessions
                        .iter()
                        .find(|entry| entry.id == capture_id)
                        .and_then(|entry| entry.session.upgrade().ok())
                    {
                        Self::send_ext_constraints(
                            &capture,
                            cursor_size.0,
                            cursor_size.1,
                            sc.dmabuf_device,
                        );
                    }
                }
            }
        }
    }
}

impl ScreencopyState {
    /// Remove a `wlr` frame by id.
    fn remove_wlr_frame(&mut self, id: u64) -> Option<WlrFrame> {
        self.wlr_frames
            .iter()
            .position(|frame| frame.id == id)
            .map(|pos| self.wlr_frames.remove(pos))
    }

    /// Remove an `ext` frame by id, clearing its session's frame
    /// slot, and return it (so the caller can send `failed` on its
    /// resource).
    fn remove_ext_frame(&mut self, id: u64) -> Option<ExtFrame> {
        let frame = self
            .ext_frames
            .iter()
            .position(|frame| frame.id == id)
            .map(|pos| self.ext_frames.remove(pos))?;
        if let Some(session) = self
            .ext_sessions
            .iter_mut()
            .find(|session| session.id == frame.session_id)
        {
            if session.frame_id == Some(id) {
                session.frame_id = None;
            }
        }
        Some(frame)
    }

    /// Create a `wlr` frame for an output (or a region of one):
    /// record it, then advertise the buffer it must be copied into
    /// (`buffer` + `buffer_done`). An unknown output, a mode-less
    /// output, an empty region, or a region that does not intersect
    /// the output fails the frame immediately (`failed`, no record).
    fn capture_output(
        state: &mut GenesisState,
        data_init: &mut DataInit<'_, GenesisState>,
        frame: New<ZwlrScreencopyFrameV1>,
        overlay_cursor: i32,
        output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
        region: Option<Rectangle<i32, Logical>>,
    ) {
        let id = state.screencopy_state.next_id();
        let resource = data_init.init(frame, id);
        let Some(target) = Output::from_resource(&output) else {
            marker!("SCREENCOPY FAILED reason=unknown output");
            resource.failed();
            return;
        };
        let Some((width, height)) = output_frame_size(&target) else {
            marker!("SCREENCOPY FAILED reason=output has no mode");
            resource.failed();
            return;
        };
        let (frame_w, frame_h) = match region {
            Some(region) => {
                if region.size.w <= 0 || region.size.h <= 0 {
                    marker!("SCREENCOPY FAILED reason=empty region");
                    resource.failed();
                    return;
                }
                let scale = target.current_scale().fractional_scale();
                match scale_region(region, scale, width, height) {
                    Some(physical) => (physical.size.w as u32, physical.size.h as u32),
                    None => {
                        marker!("SCREENCOPY FAILED reason=region outside output");
                        resource.failed();
                        return;
                    }
                }
            }
            None => (width, height),
        };
        state.screencopy_state.wlr_frames.push(WlrFrame {
            id,
            frame: resource.downgrade(),
            output: target,
            region,
            overlay_cursor: overlay_cursor != 0,
            used: false,
            buffer: None,
            buffer_data: None,
        });
        resource.buffer(SCREENSHOT_FORMAT, frame_w, frame_h, frame_w * 4);
        resource.linux_dmabuf(0x34325241, frame_w, frame_h);
        resource.linux_dmabuf(0x34325258, frame_w, frame_h);
        resource.buffer_done();
        marker!("SCREENCOPY WLR FRAME id={id} size={frame_w}x{frame_h} region={region:?}");
    }

    /// Serve a `wlr` frame's `copy` / `copy_with_damage`: validate
    /// the buffer (see [`validate_shm_buffer`]) and record the
    /// pending frame, or raise the protocol error. `copy_with_damage`
    /// is identical — the capture always covers the whole region, so
    /// the damage is ignored. A sensitive surface refuses the frame
    /// immediately (`failed`, nothing recorded).
    fn copy_frame(
        state: &mut GenesisState,
        resource: &ZwlrScreencopyFrameV1,
        id: u64,
        buffer: WlBuffer,
    ) {
        if let Some(detail) = sensitive_surface_visible(state) {
            marker!("SCREENCOPY REFUSED reason=sensitive-surface detail={detail}");
            if let Some(frame) = state.screencopy_state.remove_wlr_frame(id) {
                Self::fail_wlr_frame(&frame);
            }
            return;
        }
        // The frame's size, from its output + region (immutable
        // borrow only — the mutation below is a separate step).
        let size = {
            let sc = &state.screencopy_state;
            let Some(frame) = sc.wlr_frames.iter().find(|frame| frame.id == id) else {
                return;
            };
            let Some((width, height)) = output_frame_size(&frame.output) else {
                return;
            };
            if let Some(region) = frame.region {
                let scale = frame.output.current_scale().fractional_scale();
                match scale_region(region, scale, width, height) {
                    Some(physical) => (physical.size.w as u32, physical.size.h as u32),
                    None => return,
                }
            } else {
                (width, height)
            }
        };
        let validated = validate_capture_buffer(&buffer, size.0, size.1);
        let sc = &mut state.screencopy_state;
        let Some(frame) = sc.wlr_frames.iter_mut().find(|frame| frame.id == id) else {
            return;
        };
        if frame.used {
            resource.post_error(
                zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                "frame already used",
            );
            return;
        }
        match validated {
            Ok(data) => {
                frame.used = true;
                frame.buffer = Some(buffer);
                frame.buffer_data = Some(data);
            }
            Err(err) => {
                resource.post_error(zwlr_screencopy_frame_v1::Error::InvalidBuffer, &err);
                return;
            }
        }
        state.needs_redraw = true;
        marker!("SCREENCOPY WLR COPY id={id}");
    }

    /// Create an `ext` session for an output source: record it and
    /// send its constraints (`buffer_size` + `shm_format` + `done`).
    /// Only the `PaintCursors` option bit (bit 0) is defined — any
    /// other bit is a protocol error (`InvalidOption`, fatal).
    fn create_ext_session(
        state: &mut GenesisState,
        client: &Client,
        data_init: &mut DataInit<'_, GenesisState>,
        session: New<ExtImageCopyCaptureSessionV1>,
        source: &ExtImageCaptureSourceV1,
        options: smithay::reexports::wayland_server::WEnum<
            ext_image_copy_capture_manager_v1::Options,
        >,
    ) {
        let option_bits = match options {
            smithay::reexports::wayland_server::WEnum::Value(flags) => flags.bits(),
            smithay::reexports::wayland_server::WEnum::Unknown(bits) => bits,
        };
        if option_bits & !ext_image_copy_capture_manager_v1::Options::PaintCursors.bits() != 0 {
            let id = state.screencopy_state.next_id();
            let resource = data_init.init(session, id);
            resource.post_error(
                ext_image_copy_capture_manager_v1::Error::InvalidOption,
                "unknown option bit",
            );
            return;
        }
        let Some(output) = source.data::<Output>().cloned() else {
            let id = state.screencopy_state.next_id();
            let resource = data_init.init(session, id);
            resource.stopped();
            return;
        };
        let id = state.screencopy_state.next_id();
        let resource = data_init.init(session, id);
        let Some((width, height)) = output_frame_size(&output) else {
            resource.stopped();
            return;
        };
        state.screencopy_state.ext_sessions.push(ExtSession {
            id,
            session: resource.downgrade(),
            output,
            paint_cursors: option_bits
                & ext_image_copy_capture_manager_v1::Options::PaintCursors.bits()
                != 0,
            frame_id: None,
            cursor: false,
        });
        // Phase C16: a recorded `ext` session is a remote capture
        // (a stopped session below is not recorded and is not one).
        state.remote_note_capture(
            client,
            resource.id().protocol_id(),
            "ext_image_copy_capture_session_v1",
        );
        state.remote_set_kill_target(client, crate::remote::KillTarget::Capture(resource.clone()));
        Self::send_ext_constraints(
            &resource,
            width,
            height,
            state.screencopy_state.dmabuf_device,
        );
        marker!("SCREENCOPY EXT SESSION id={id} size={width}x{height}");
    }

    /// Create an `ext` cursor session for an output source: record
    /// it (the pointer resource is accepted as-is — Genesis has one
    /// seat / pointer, so any `wl_pointer` is the pointer). No
    /// constraints are sent here; its capture session gets them from
    /// `get_capture_session`.
    fn create_cursor_session(
        state: &mut GenesisState,
        data_init: &mut DataInit<'_, GenesisState>,
        session: New<ExtImageCopyCaptureCursorSessionV1>,
        source: &ExtImageCaptureSourceV1,
    ) {
        let id = state.screencopy_state.next_id();
        let resource = data_init.init(session, id);
        let Some(output) = source.data::<Output>().cloned() else {
            // No output to track; the session exists but never enters.
            return;
        };
        let cursor_size = cursor_image_size(state);
        state.screencopy_state.cursor_sessions.push(CursorSession {
            id,
            session: resource.downgrade(),
            output,
            capture_session_id: None,
            entered: false,
            last_position: None,
            last_hotspot: None,
            last_cursor_size: Some(cursor_size),
        });
        marker!("SCREENCOPY CURSOR SESSION id={id}");
    }

    /// Serve an `ext` frame's `attach_buffer`: validate the buffer
    /// against the session's constraints. An invalid buffer is
    /// recorded but marked invalid — `capture` then fails with
    /// `buffer_constraints` (a runtime failure, not a protocol
    /// error). A buffer attached after `capture` is a protocol error.
    fn attach_buffer(
        state: &mut GenesisState,
        resource: &ExtImageCopyCaptureFrameV1,
        id: u64,
        buffer: WlBuffer,
    ) {
        let (captured, cursor, output) = {
            let sc = &state.screencopy_state;
            let Some(frame) = sc.ext_frames.iter().find(|frame| frame.id == id) else {
                return;
            };
            let session = sc
                .ext_sessions
                .iter()
                .find(|session| session.id == frame.session_id);
            (
                frame.captured,
                session.map(|session| session.cursor).unwrap_or(false),
                session.map(|session| session.output.clone()),
            )
        };
        if captured {
            resource.post_error(
                ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                "frame already captured",
            );
            return;
        }
        let Some(output) = output else {
            return;
        };
        let size = if cursor {
            cursor_image_size(state)
        } else {
            match output_frame_size(&output) {
                Some(size) => size,
                None => {
                    resource.failed(ext_image_copy_capture_frame_v1::FailureReason::Unknown);
                    return;
                }
            }
        };
        let validated = validate_capture_buffer(&buffer, size.0, size.1);
        let sc = &mut state.screencopy_state;
        let Some(frame) = sc.ext_frames.iter_mut().find(|frame| frame.id == id) else {
            return;
        };
        match validated {
            Ok(data) => {
                frame.buffer = Some(buffer);
                frame.buffer_data = Some(data);
            }
            Err(err) => {
                frame.buffer = Some(buffer);
                frame.buffer_data = None;
                marker!("SCREENCOPY EXT ATTACH invalid id={id} reason={err}");
            }
        }
    }

    /// Serve an `ext` frame's `damage_buffer`: record the rect. The
    /// capture always covers the whole output, so the damage is only
    /// recorded, never used to reduce copying (the protocol lets the
    /// compositor ignore it). An empty or negative rect, or damage
    /// after `capture`, is a protocol error.
    fn damage_buffer(
        state: &mut GenesisState,
        resource: &ExtImageCopyCaptureFrameV1,
        id: u64,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) {
        let sc = &mut state.screencopy_state;
        let Some(frame) = sc.ext_frames.iter_mut().find(|frame| frame.id == id) else {
            return;
        };
        if frame.captured {
            resource.post_error(
                ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                "frame already captured",
            );
            return;
        }
        if x < 0 || y < 0 || width <= 0 || height <= 0 {
            resource.post_error(
                ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                "damage rectangle is empty or negative",
            );
            return;
        }
        frame.damage.push(Rectangle::new(
            Point::from((x, y)),
            Size::from((width, height)),
        ));
    }

    /// Serve an `ext` frame's `capture`: mark it pending and trigger
    /// a render round. A frame without a buffer is a protocol error
    /// (`NoBuffer`); a frame whose buffer did not match the
    /// constraints fails with `buffer_constraints`; a sensitive
    /// surface refuses the frame immediately (`failed(unknown)`).
    /// A second `capture` is a protocol error (`AlreadyCaptured`).
    fn capture_frame(state: &mut GenesisState, resource: &ExtImageCopyCaptureFrameV1, id: u64) {
        if let Some(detail) = sensitive_surface_visible(state) {
            marker!("SCREENCOPY REFUSED reason=sensitive-surface detail={detail}");
            if let Some(frame) = state.screencopy_state.remove_ext_frame(id) {
                Self::fail_ext_frame(
                    &frame,
                    ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
            }
            return;
        }
        let (captured, has_buffer, buffer_valid) = {
            let sc = &state.screencopy_state;
            match sc.ext_frames.iter().find(|frame| frame.id == id) {
                Some(frame) => (
                    frame.captured,
                    frame.buffer.is_some(),
                    frame.buffer_data.is_some(),
                ),
                None => return,
            }
        };
        if captured {
            resource.post_error(
                ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                "frame already captured",
            );
            return;
        }
        if !has_buffer {
            resource.post_error(
                ext_image_copy_capture_frame_v1::Error::NoBuffer,
                "capture without attach_buffer",
            );
            return;
        }
        if !buffer_valid {
            if let Some(frame) = state.screencopy_state.remove_ext_frame(id) {
                Self::fail_ext_frame(
                    &frame,
                    ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                );
            }
            return;
        }
        {
            let sc = &mut state.screencopy_state;
            if let Some(frame) = sc.ext_frames.iter_mut().find(|frame| frame.id == id) {
                frame.captured = true;
            }
        }
        state.needs_redraw = true;
        marker!("SCREENCOPY EXT CAPTURE id={id}");
    }
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, (), GenesisState> for ScreencopyState {
    fn bind(
        _state: &mut GenesisState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        data_init.init(resource, ());
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, (), GenesisState> for ScreencopyState {
    fn bind(
        _state: &mut GenesisState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        data_init.init(resource, ());
    }
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, (), GenesisState> for ScreencopyState {
    fn bind(
        _state: &mut GenesisState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, (), GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        _resource: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                Self::capture_output(state, data_init, frame, overlay_cursor, output, None);
            }
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let region = Rectangle::new(Point::from((x, y)), Size::from((width, height)));
                Self::capture_output(
                    state,
                    data_init,
                    frame,
                    overlay_cursor,
                    output,
                    Some(region),
                );
            }
            zwlr_screencopy_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ZwlrScreencopyManagerV1,
        _data: &(),
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, u64, GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        data: &u64,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let id = *data;
        match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => {
                Self::copy_frame(state, resource, id, buffer);
            }
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => {
                Self::copy_frame(state, resource, id, buffer);
            }
            zwlr_screencopy_frame_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ZwlrScreencopyFrameV1,
        data: &u64,
    ) {
        state.screencopy_state.remove_wlr_frame(*data);
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, (), GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        client: &Client,
        _resource: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            ext_image_copy_capture_manager_v1::Request::CreateSession {
                session,
                source,
                options,
            } => {
                Self::create_ext_session(state, client, data_init, session, &source, options);
            }
            ext_image_copy_capture_manager_v1::Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _pointer,
            } => {
                Self::create_cursor_session(state, data_init, session, &source);
            }
            ext_image_copy_capture_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtImageCopyCaptureManagerV1,
        _data: &(),
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64, GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &u64,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let id = *data;
        match request {
            ext_image_copy_capture_session_v1::Request::CreateFrame { frame } => {
                let already_has_frame = state
                    .screencopy_state
                    .ext_sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.frame_id.is_some())
                    .unwrap_or(false);
                if already_has_frame {
                    resource.post_error(
                        ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                        "session already has a frame",
                    );
                    return;
                }
                let frame_id = state.screencopy_state.next_id();
                let frame_resource = data_init.init(frame, frame_id);
                let overlay_cursor = state
                    .screencopy_state
                    .ext_sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.paint_cursors)
                    .unwrap_or(false);
                state.screencopy_state.ext_frames.push(ExtFrame {
                    id: frame_id,
                    session_id: id,
                    frame: frame_resource.downgrade(),
                    overlay_cursor,
                    buffer: None,
                    buffer_data: None,
                    damage: Vec::new(),
                    captured: false,
                });
                if let Some(session) = state
                    .screencopy_state
                    .ext_sessions
                    .iter_mut()
                    .find(|session| session.id == id)
                {
                    session.frame_id = Some(frame_id);
                }
                marker!("SCREENCOPY EXT FRAME id={frame_id} session={id}");
            }
            ext_image_copy_capture_session_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtImageCopyCaptureSessionV1,
        data: &u64,
    ) {
        let id = *data;
        let frame_id = state
            .screencopy_state
            .ext_sessions
            .iter()
            .find(|session| session.id == id)
            .and_then(|session| session.frame_id);
        // Phase C16: only a recorded session was a remote capture
        // — a stopped session (never recorded) releases nothing,
        // so a client holding other sessions is not miscounted.
        let was_recorded = state
            .screencopy_state
            .ext_sessions
            .iter()
            .any(|session| session.id == id);
        state
            .screencopy_state
            .ext_sessions
            .retain(|session| session.id != id);
        if let Some(frame_id) = frame_id {
            state
                .screencopy_state
                .ext_frames
                .retain(|frame| frame.id != frame_id);
        }
        if was_recorded {
            state.remote_release_capture(client);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64, GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &u64,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let id = *data;
        match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => {
                Self::attach_buffer(state, resource, id, buffer);
            }
            ext_image_copy_capture_frame_v1::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                Self::damage_buffer(state, resource, id, x, y, width, height);
            }
            ext_image_copy_capture_frame_v1::Request::Capture => {
                Self::capture_frame(state, resource, id);
            }
            ext_image_copy_capture_frame_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtImageCopyCaptureFrameV1,
        data: &u64,
    ) {
        state.screencopy_state.remove_ext_frame(*data);
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u64, GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        client: &Client,
        resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        data: &u64,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let id = *data;
        match request {
            ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } => {
                let already_has_session = state
                    .screencopy_state
                    .cursor_sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.capture_session_id.is_some())
                    .unwrap_or(false);
                if already_has_session {
                    resource.post_error(
                        ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                        "cursor session already has a capture session",
                    );
                    return;
                }
                let Some(output) = state
                    .screencopy_state
                    .cursor_sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.output.clone())
                else {
                    return;
                };
                let capture_id = state.screencopy_state.next_id();
                let capture = data_init.init(session, capture_id);
                let (width, height) = cursor_image_size(state);
                state.screencopy_state.ext_sessions.push(ExtSession {
                    id: capture_id,
                    session: capture.downgrade(),
                    output,
                    paint_cursors: false,
                    frame_id: None,
                    cursor: true,
                });
                // Phase C16: a cursor capture session is a remote
                // capture too (it captures the cursor image alone).
                state.remote_note_capture(
                    client,
                    capture.id().protocol_id(),
                    "ext_image_copy_capture_session_v1",
                );
                state.remote_set_kill_target(
                    client,
                    crate::remote::KillTarget::Capture(capture.clone()),
                );
                Self::send_ext_constraints(
                    &capture,
                    width,
                    height,
                    state.screencopy_state.dmabuf_device,
                );
                if let Some(cursor_session) = state
                    .screencopy_state
                    .cursor_sessions
                    .iter_mut()
                    .find(|session| session.id == id)
                {
                    cursor_session.capture_session_id = Some(capture_id);
                    cursor_session.last_cursor_size = Some((width, height));
                }
                marker!("SCREENCOPY CURSOR CAPTURE SESSION id={capture_id} cursor_session={id}");
            }
            ext_image_copy_capture_cursor_session_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtImageCopyCaptureCursorSessionV1,
        data: &u64,
    ) {
        let id = *data;
        let capture_id = state
            .screencopy_state
            .cursor_sessions
            .iter()
            .find(|session| session.id == id)
            .and_then(|session| session.capture_session_id);
        state
            .screencopy_state
            .cursor_sessions
            .retain(|session| session.id != id);
        if let Some(capture_id) = capture_id {
            // Phase C16: the capture session is removed here too
            // (see the session `destroyed` above) — release the
            // remote capture only if it was still recorded, so a
            // capture destroyed first is not released twice.
            let capture_was_recorded = state
                .screencopy_state
                .ext_sessions
                .iter()
                .any(|session| session.id == capture_id);
            let frame_id = state
                .screencopy_state
                .ext_sessions
                .iter()
                .find(|session| session.id == capture_id)
                .and_then(|session| session.frame_id);
            state
                .screencopy_state
                .ext_sessions
                .retain(|session| session.id != capture_id);
            if let Some(frame_id) = frame_id {
                state
                    .screencopy_state
                    .ext_frames
                    .retain(|frame| frame.id != frame_id);
            }
            if capture_was_recorded {
                state.remote_release_capture(client);
            }
        }
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, (), GenesisState> for ScreencopyState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            ext_output_image_capture_source_manager_v1::Request::CreateSource {
                source,
                output,
            } => {
                // The source's data is the target output, so a later
                // `create_session` knows what to capture.
                let target = Output::from_resource(&output).unwrap_or_else(|| {
                    // Defensive fallback (every `wl_output` is
                    // Genesis's): the primary output.
                    crate::diag!("SCREENCOPY unknown wl_output for capture source");
                    state.output.clone()
                });
                data_init.init(source, target);
            }
            ext_output_image_capture_source_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        _data: &(),
    ) {
    }
}

impl Dispatch<ExtImageCaptureSourceV1, Output, GenesisState> for ScreencopyState {
    fn request(
        _state: &mut GenesisState,
        _client: &Client,
        _resource: &ExtImageCaptureSourceV1,
        request: ext_image_capture_source_v1::Request,
        _data: &Output,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        if let ext_image_capture_source_v1::Request::Destroy = request {}
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ExtImageCaptureSourceV1,
        _data: &Output,
    ) {
    }
}

fn write_capture_buffer(
    buffer: &WlBuffer,
    kind: Option<CaptureBuffer>,
    captured: &CapturedFrame,
    region: Option<Rectangle<i32, Buffer>>,
) -> Result<(), String> {
    match kind {
        Some(CaptureBuffer::Dmabuf) => write_frame_to_dmabuf(buffer, captured, region),
        _ => with_buffer_contents_mut(buffer, |ptr, len, data| {
            // SAFETY: valid for `len` bytes during the closure.
            let buf = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
            write_frame_to_shm(buf, &data, captured, region)
        })
        .map_err(|err| format!("shm access {err:?}"))?,
    }
}

/// Resolve one `wlr` frame from a captured frame: crop the region
/// (if any), write the pixels into the client's shm buffer, and send
/// `ready` (with the current time). On any failure, send `failed`.
/// A dead resource (the client destroyed the frame) is a silent
/// no-op. The `ready` carries no `flags` event: the capture is
/// top-down, never y-inverted.
fn resolve_wlr_frame(frame: &WlrFrame, captured: &CapturedFrame, output: &Output) {
    let Ok(resource) = frame.frame.upgrade() else {
        return;
    };
    let Some(buffer) = frame.buffer.as_ref() else {
        return;
    };
    // A region on a non-`Normal` transform fails the frame: the
    // logical→physical mapping is not defined there in C1.
    let region = match frame.region {
        Some(region) => {
            if output.current_transform() != Transform::Normal {
                marker!("SCREENCOPY FAILED reason=region on rotated output");
                resource.failed();
                return;
            }
            let scale = output.current_scale().fractional_scale();
            match scale_region(region, scale, captured.width, captured.height) {
                Some(physical) => Some(physical),
                None => {
                    marker!("SCREENCOPY FAILED reason=region outside output");
                    resource.failed();
                    return;
                }
            }
        }
        None => None,
    };
    let written = write_capture_buffer(buffer, frame.buffer_data, captured, region);
    match written {
        Ok(()) => {
            let (hi, lo, nsec) = now_timespec();
            resource.ready(hi, lo, nsec);
            marker!(
                "SCREENCOPY WLR READY id={} size={}x{}",
                frame.id,
                captured.width,
                captured.height
            );
        }
        Err(err) => {
            marker!("SCREENCOPY FAILED reason={err}");
            resource.failed();
        }
    }
}

/// Resolve one `ext` frame from a captured frame: write the pixels
/// into the client's shm buffer (cropped to `region` for a cursor
/// frame, whole-frame otherwise), then send `transform` + `damage`
/// (the whole frame) + `presentation_time` + `ready`. On any
/// failure, send `failed(unknown)`.
fn resolve_ext_frame(
    frame: &ExtFrame,
    captured: &CapturedFrame,
    output: &Output,
    region: Option<Rectangle<i32, Buffer>>,
) {
    let Ok(resource) = frame.frame.upgrade() else {
        return;
    };
    let Some(buffer) = frame.buffer.as_ref() else {
        return;
    };
    let written = write_capture_buffer(buffer, frame.buffer_data, captured, region);
    match written {
        Ok(()) => {
            let (width, height) = match region {
                Some(rect) => (rect.size.w as u32, rect.size.h as u32),
                None => (captured.width, captured.height),
            };
            resource.transform(wl_output_transform(output.current_transform()));
            resource.damage(0, 0, width as i32, height as i32);
            let (hi, lo, nsec) = now_timespec();
            resource.presentation_time(hi, lo, nsec);
            resource.ready();
            marker!("SCREENCOPY EXT READY id={} size={width}x{height}", frame.id);
        }
        Err(err) => {
            marker!("SCREENCOPY FAILED reason={err}");
            resource.failed(ext_image_copy_capture_frame_v1::FailureReason::Unknown);
        }
    }
}

/// Render one element list into an offscreen target and read the
/// pixels back, clearing with transparent black. This is
/// `capture_offscreen` with a transparent clear: a cursor capture
/// must return the cursor sprite with alpha, not the cursor
/// composited over the desktop colour. The duplication is deliberate
/// — `capture.rs`'s opaque clear is the bridge capture's contract
/// and must not change.
fn capture_offscreen_transparent<R, T, E>(
    renderer: &mut R,
    elements: &[E],
    size: Size<i32, Physical>,
) -> Result<CapturedFrame, String>
where
    R: Renderer + Offscreen<T> + ExportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: 'static,
    E: RenderElement<R>,
{
    if size.w <= 0 || size.h <= 0 {
        return Err("capture failed: output has no size".to_string());
    }
    let buffer_size = Size::<i32, Buffer>::from((size.w, size.h));
    let mut buffer = renderer
        .create_buffer(smithay::backend::allocator::Fourcc::Abgr8888, buffer_size)
        .map_err(|err| format!("capture failed: cannot create offscreen buffer: {err:?}"))?;
    let mut target = renderer
        .bind(&mut buffer)
        .map_err(|err| format!("capture failed: cannot bind offscreen buffer: {err:?}"))?;
    {
        let mut frame = renderer
            .render(&mut target, size, Transform::Normal)
            .map_err(|err| format!("capture failed: cannot start offscreen frame: {err:?}"))?;
        let damage = Rectangle::from_size(size);
        frame
            .clear(
                smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.0),
                &[damage],
            )
            .map_err(|err| format!("capture failed: clear failed: {err:?}"))?;
        draw_render_elements(&mut frame, 1.0, elements, &[damage])
            .map_err(|err| format!("capture failed: draw failed: {err:?}"))?;
        let _ = frame
            .finish()
            .map_err(|err| format!("capture failed: finish failed: {err:?}"))?;
    }
    let region = Rectangle::<i32, Buffer>::from_size(buffer_size);
    let mapping = renderer
        .copy_framebuffer(
            &target,
            region,
            smithay::backend::allocator::Fourcc::Abgr8888,
        )
        .map_err(|err| format!("capture failed: readback failed: {err:?}"))?;
    let bytes = renderer
        .map_texture(&mapping)
        .map_err(|err| format!("capture failed: cannot map readback: {err:?}"))?;
    let width = size.w as usize;
    let height = size.h as usize;
    let stride = bytes.len() / height.max(1);
    if stride < width * 4 || bytes.len() < stride * height {
        return Err("capture failed: short readback".to_string());
    }
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let start = y * stride;
        rgba.extend_from_slice(&bytes[start..start + width * 4]);
    }
    Ok(CapturedFrame {
        width: size.w as u32,
        height: size.h as u32,
        rgba,
    })
}

/// Build the cursor element for one output, positioned at the
/// pointer minus the hotspot — the same construction as the DRM
/// scene's cursor (`collect_drm_scene`), but as a one-element list
/// for a cursor capture. `None` when the pointer is not over this
/// output (nothing to capture) or the cursor is hidden.
fn cursor_element_for_output<R, E>(
    state: &GenesisState,
    renderer: &mut R,
    output: &Output,
) -> Option<E>
where
    R: Renderer + smithay::backend::renderer::ImportAll + smithay::backend::renderer::ImportMem,
    R::TextureId: Clone + Send + 'static,
    E: From<WaylandSurfaceRenderElement<R>> + From<MemoryRenderBufferRenderElement<R>>,
{
    let output_geo = state.space.output_geometry(output)?;
    let pointer = state.pointer_location;
    let pointer_here = pointer.x >= output_geo.loc.x as f64
        && pointer.x <= (output_geo.loc.x + output_geo.size.w) as f64
        && pointer.y >= output_geo.loc.y as f64
        && pointer.y <= (output_geo.loc.y + output_geo.size.h) as f64;
    if !pointer_here {
        return None;
    }
    let local_pointer = Point::from((
        pointer.x - output_geo.loc.x as f64,
        pointer.y - output_geo.loc.y as f64,
    ));
    let scale = output.current_scale().fractional_scale();
    let client_cursor = crate::render::cursor_element(state, renderer, scale, local_pointer);
    let client_cursor_rendered = client_cursor.is_some();
    if let Some(cursor) = client_cursor {
        return Some(E::from(cursor));
    }
    crate::render::default_cursor_element(
        state,
        renderer,
        scale,
        crate::cursor::effective_cursor_scale(output, scale),
        client_cursor_rendered,
        local_pointer,
    )
    .map(E::from)
}

/// Resolve pending cursor frames for one output: render the cursor
/// element alone (transparent clear) into a full-output offscreen
/// buffer, crop to the cursor rect, and resolve each frame with the
/// cropped sprite. A pointer that is not over this output, or a
/// hidden cursor, fails every frame (`failed(unknown)`).
fn resolve_cursor_frames<R, T, E>(
    state: &mut GenesisState,
    renderer: &mut R,
    output: &Output,
    size: Size<i32, Physical>,
    frames: Vec<ExtFrame>,
) where
    R: Renderer
        + Offscreen<T>
        + ExportMem
        + smithay::backend::renderer::ImportAll
        + smithay::backend::renderer::ImportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: Clone + Send + 'static,
    E: RenderElement<R>
        + From<WaylandSurfaceRenderElement<R>>
        + From<MemoryRenderBufferRenderElement<R>>,
{
    if frames.is_empty() {
        return;
    }
    if let Some(detail) = sensitive_surface_visible(state) {
        marker!("SCREENCOPY REFUSED reason=sensitive-surface detail={detail}");
        for frame in &frames {
            ScreencopyState::fail_ext_frame(
                frame,
                ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
        }
        return;
    }
    let Some(element) = cursor_element_for_output::<R, E>(state, renderer, output) else {
        marker!("SCREENCOPY FAILED reason=no cursor over output");
        for frame in &frames {
            ScreencopyState::fail_ext_frame(
                frame,
                ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
        }
        return;
    };
    // The cursor's rect in the captured frame's physical pixels
    // (the `Buffer` kind — the offscreen render's pixel grid).
    let cursor_rect = element.geometry(smithay::utils::Scale::from(
        output.current_scale().fractional_scale(),
    ));
    let cursor_rect = Rectangle::<i32, Buffer>::new(
        Point::from((cursor_rect.loc.x, cursor_rect.loc.y)),
        Size::from((cursor_rect.size.w, cursor_rect.size.h)),
    );
    let elements = vec![element];
    match capture_offscreen_transparent::<R, T, E>(renderer, &elements, size) {
        Ok(captured) => {
            let frame_rect =
                Rectangle::<i32, Buffer>::new(Point::from((0, 0)), Size::from((size.w, size.h)));
            match cursor_rect.intersection(frame_rect) {
                Some(region) if region.size.w > 0 && region.size.h > 0 => {
                    for frame in &frames {
                        resolve_ext_frame(frame, &captured, output, Some(region));
                    }
                }
                _ => {
                    marker!("SCREENCOPY FAILED reason=cursor outside output");
                    for frame in &frames {
                        ScreencopyState::fail_ext_frame(
                            frame,
                            ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                        );
                    }
                }
            }
        }
        Err(err) => {
            marker!("SCREENCOPY FAILED reason={err}");
            for frame in &frames {
                ScreencopyState::fail_ext_frame(
                    frame,
                    ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
            }
        }
    }
}

/// Resolve one group of pending frames (one overlay value) from a
/// single offscreen render of `elements`. A render failure fails
/// every frame in the group.
fn resolve_group<R, T, E>(
    renderer: &mut R,
    output: &Output,
    elements: &[E],
    size: Size<i32, Physical>,
    wlr: Vec<WlrFrame>,
    ext: Vec<ExtFrame>,
) where
    R: Renderer + Offscreen<T> + ExportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: 'static,
    E: RenderElement<R>,
{
    if wlr.is_empty() && ext.is_empty() {
        return;
    }
    match capture_offscreen::<R, T, E>(renderer, elements, size) {
        Ok(captured) => {
            for frame in &wlr {
                resolve_wlr_frame(frame, &captured, output);
            }
            for frame in &ext {
                resolve_ext_frame(frame, &captured, output, None);
            }
        }
        Err(err) => {
            marker!("SCREENCOPY FAILED reason={err}");
            for frame in &wlr {
                ScreencopyState::fail_wlr_frame(frame);
            }
            for frame in &ext {
                ScreencopyState::fail_ext_frame(
                    frame,
                    ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
            }
        }
    }
}

/// Resolve all pending screencopy frames for one output. Called by
/// the backends after the presented frame (see `run_screencopy` in
/// `backend.rs` / `drm.rs`). `elements` is the output's scene
/// (re-collected for the capture pass — the presented frame's list
/// is already consumed), `size` the output's physical size (through
/// its transform). The sensitive rule is re-checked here, so a
/// sensitive surface that appeared after the request still refuses
/// and nothing is written.
///
/// The frames are partitioned by overlay: the overlay-on group
/// renders the full scene (cursor included), the overlay-off group
/// renders with the cursor filtered out — at most two offscreen
/// renders per output per round. Cursor frames (from cursor
/// sessions) render the cursor element alone, not the scene.
pub fn resolve_screencopy_for_output<R, T, E>(
    state: &mut GenesisState,
    renderer: &mut R,
    output: &Output,
    mut elements: Vec<E>,
    size: Size<i32, Physical>,
) where
    R: Renderer
        + Offscreen<T>
        + ExportMem
        + smithay::backend::renderer::ImportAll
        + smithay::backend::renderer::ImportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: Clone + Send + 'static,
    E: RenderElement<R>
        + From<WaylandSurfaceRenderElement<R>>
        + From<MemoryRenderBufferRenderElement<R>>,
{
    let (wlr, ext) = state.screencopy_state.take_pending_for(output);
    // Cursor frames render the cursor element alone, not the scene.
    let (ext_cursor, ext_output): (Vec<ExtFrame>, Vec<ExtFrame>) =
        ext.into_iter().partition(|frame| {
            state
                .screencopy_state
                .ext_sessions
                .iter()
                .find(|session| session.id == frame.session_id)
                .map(|session| session.cursor)
                .unwrap_or(false)
        });
    if wlr.is_empty() && ext_output.is_empty() {
        if !ext_cursor.is_empty() {
            resolve_cursor_frames::<R, T, E>(state, renderer, output, size, ext_cursor);
        }
        return;
    }
    if let Some(detail) = sensitive_surface_visible(state) {
        marker!("SCREENCOPY REFUSED reason=sensitive-surface detail={detail}");
        for frame in &wlr {
            ScreencopyState::fail_wlr_frame(frame);
        }
        for frame in &ext_output {
            ScreencopyState::fail_ext_frame(
                frame,
                ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
        }
        for frame in &ext_cursor {
            ScreencopyState::fail_ext_frame(
                frame,
                ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
        }
        return;
    }
    let (wlr_on, wlr_off): (Vec<WlrFrame>, Vec<WlrFrame>) =
        wlr.into_iter().partition(|frame| frame.overlay_cursor);
    let (ext_on, ext_off): (Vec<ExtFrame>, Vec<ExtFrame>) = ext_output
        .into_iter()
        .partition(|frame| frame.overlay_cursor);
    // Overlay-on first (the full scene, cursor included), then
    // overlay-off with the cursor filtered out of the same list.
    if !wlr_on.is_empty() || !ext_on.is_empty() {
        resolve_group(renderer, output, &elements, size, wlr_on, ext_on);
    }
    if !wlr_off.is_empty() || !ext_off.is_empty() {
        elements.retain(|element| element.kind() != Kind::Cursor);
        resolve_group(renderer, output, &elements, size, wlr_off, ext_off);
    }
    if !ext_cursor.is_empty() {
        resolve_cursor_frames::<R, T, E>(state, renderer, output, size, ext_cursor);
    }
}

/// Fail every pending screencopy frame without rendering (the
/// backend cannot render: paused, no output, no renderer). Mirrors
/// `fail_pending_capture`; a no-op when nothing is pending.
pub fn fail_pending_screencopy(state: &mut GenesisState) {
    state.screencopy_state.fail_all_pending();
}

/// Fail the pending screencopy frames for one output without
/// rendering (its scene could not be collected, or it has no mode).
/// Other outputs' frames are untouched.
pub fn fail_screencopy_for_output(state: &mut GenesisState, output: &Output) {
    let (wlr, ext) = state.screencopy_state.take_pending_for(output);
    for frame in &wlr {
        ScreencopyState::fail_wlr_frame(frame);
    }
    for frame in &ext {
        ScreencopyState::fail_ext_frame(
            frame,
            ext_image_copy_capture_frame_v1::FailureReason::Unknown,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::wayland::shm::BufferData;

    fn test_buffer_data(
        width: i32,
        height: i32,
        stride: i32,
        format: wl_shm::Format,
    ) -> BufferData {
        BufferData {
            offset: 0,
            width,
            height,
            stride,
            format,
        }
    }

    fn test_frame(width: u32, height: u32) -> CapturedFrame {
        // A 2×2 frame with distinct colours per pixel (RGBA):
        // (0,0) red, (1,0) green, (0,1) blue, (1,1) white — so a
        // swizzle or crop error is visible in the output bytes.
        let mut rgba = Vec::new();
        if width == 2 && height == 2 {
            rgba.extend_from_slice(&[255, 0, 0, 255]); // red
            rgba.extend_from_slice(&[0, 255, 0, 255]); // green
            rgba.extend_from_slice(&[0, 0, 255, 255]); // blue
            rgba.extend_from_slice(&[255, 255, 255, 255]); // white
        } else {
            for _ in 0..width * height {
                rgba.extend_from_slice(&[10, 20, 30, 255]);
            }
        }
        CapturedFrame {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn buffer_validation_accepts_a_matching_shm_buffer() {
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 16, 2, 2).is_ok());
        // A wider stride is fine (row padding).
        let data = test_buffer_data(2, 2, 12, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 24, 2, 2).is_ok());
        // A pool with extra room is fine.
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 64, 2, 2).is_ok());
    }

    #[test]
    fn buffer_validation_rejects_wrong_format_size_and_stride() {
        // Wrong format.
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Xrgb8888);
        assert!(validate_buffer_data(&data, 16, 2, 2).is_err());
        // Wrong size.
        let data = test_buffer_data(3, 2, 12, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 24, 2, 2).is_err());
        let data = test_buffer_data(2, 3, 8, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 24, 2, 2).is_err());
        // Stride too small for a row.
        let data = test_buffer_data(2, 2, 4, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 16, 2, 2).is_err());
        // Pool too small for the rows.
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        assert!(validate_buffer_data(&data, 15, 2, 2).is_err());
        // A non-zero offset counts against the pool.
        let mut data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        data.offset = 8;
        assert!(validate_buffer_data(&data, 16, 2, 2).is_err());
        assert!(validate_buffer_data(&data, 24, 2, 2).is_ok());
    }

    #[test]
    fn shm_write_swizzles_rgba_to_bgra_and_sets_opaque_alpha() {
        let frame = test_frame(2, 2);
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        let mut buf = vec![0u8; 16];
        write_frame_to_shm(&mut buf, &data, &frame, None).unwrap();
        // (0,0) red RGBA (255,0,0) → BGRA (0,0,255,255).
        assert_eq!(&buf[0..4], &[0, 0, 255, 255]);
        // (1,0) green (0,255,0) → (0,255,0,255).
        assert_eq!(&buf[4..8], &[0, 255, 0, 255]);
        // (0,1) blue (0,0,255) → (255,0,0,255).
        assert_eq!(&buf[8..12], &[255, 0, 0, 255]);
        // (1,1) white → (255,255,255,255).
        assert_eq!(&buf[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn shm_write_respects_stride_and_offset() {
        let frame = test_frame(2, 2);
        let mut data = test_buffer_data(2, 2, 12, wl_shm::Format::Argb8888);
        data.offset = 4;
        // Pool: 4 (offset) + 12 (row 0) + 12 (row 1) = 28 bytes.
        let mut buf = vec![0xAAu8; 28];
        write_frame_to_shm(&mut buf, &data, &frame, None).unwrap();
        // Row 0 starts at offset 4; the 4 padding bytes after it are untouched.
        assert_eq!(&buf[4..8], &[0, 0, 255, 255]);
        assert_eq!(&buf[8..12], &[0, 255, 0, 255]);
        assert_eq!(&buf[12..16], &[0xAA, 0xAA, 0xAA, 0xAA]);
        // Row 1 starts at 4 + 12 = 16.
        assert_eq!(&buf[16..20], &[255, 0, 0, 255]);
        assert_eq!(&buf[20..24], &[255, 255, 255, 255]);
        // The leading offset and trailing padding are untouched.
        assert_eq!(&buf[0..4], &[0xAA, 0xAA, 0xAA, 0xAA]);
        assert_eq!(&buf[24..28], &[0xAA, 0xAA, 0xAA, 0xAA]);
    }

    #[test]
    fn shm_write_crops_a_region() {
        let frame = test_frame(2, 2);
        let data = test_buffer_data(1, 1, 4, wl_shm::Format::Argb8888);
        let mut buf = vec![0u8; 4];
        // The bottom-right pixel (white) only.
        let region = Rectangle::<i32, Buffer>::new(Point::from((1, 1)), Size::from((1, 1)));
        write_frame_to_shm(&mut buf, &data, &frame, Some(region)).unwrap();
        assert_eq!(&buf[0..4], &[255, 255, 255, 255]);
        // The top-right pixel (green) only.
        let region = Rectangle::<i32, Buffer>::new(Point::from((1, 0)), Size::from((1, 1)));
        write_frame_to_shm(&mut buf, &data, &frame, Some(region)).unwrap();
        assert_eq!(&buf[0..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn shm_write_rejects_a_region_outside_the_frame() {
        let frame = test_frame(2, 2);
        let data = test_buffer_data(2, 2, 8, wl_shm::Format::Argb8888);
        let mut buf = vec![0u8; 16];
        let region = Rectangle::<i32, Buffer>::new(Point::from((1, 0)), Size::from((2, 1)));
        assert!(write_frame_to_shm(&mut buf, &data, &frame, Some(region)).is_err());
        let region = Rectangle::<i32, Buffer>::new(Point::from((0, 0)), Size::from((3, 2)));
        assert!(write_frame_to_shm(&mut buf, &data, &frame, Some(region)).is_err());
        // A pool too small for the region fails too.
        let mut small = vec![0u8; 4];
        assert!(write_frame_to_shm(&mut small, &data, &frame, None).is_err());
    }

    #[test]
    fn region_scaling_maps_logical_to_physical_and_clamps() {
        // Scale 1: identity.
        let region = Rectangle::<i32, Logical>::new(Point::from((10, 20)), Size::from((30, 40)));
        let physical = scale_region(region, 1.0, 100, 100).unwrap();
        assert_eq!(physical.loc, Point::from((10, 20)));
        assert_eq!(physical.size, Size::from((30, 40)));
        // Scale 2: doubled.
        let physical = scale_region(region, 2.0, 200, 200).unwrap();
        assert_eq!(physical.loc, Point::from((20, 40)));
        assert_eq!(physical.size, Size::from((60, 80)));
        // A region partly outside the frame is clamped.
        let region = Rectangle::<i32, Logical>::new(Point::from((90, 90)), Size::from((30, 30)));
        let physical = scale_region(region, 1.0, 100, 100).unwrap();
        assert_eq!(physical.loc, Point::from((90, 90)));
        assert_eq!(physical.size, Size::from((10, 10)));
        // A region wholly outside the frame is None.
        let region = Rectangle::<i32, Logical>::new(Point::from((200, 200)), Size::from((10, 10)));
        assert!(scale_region(region, 1.0, 100, 100).is_none());
        // A fractional scale rounds.
        let region = Rectangle::<i32, Logical>::new(Point::from((3, 3)), Size::from((5, 5)));
        let physical = scale_region(region, 1.5, 100, 100).unwrap();
        assert_eq!(physical.loc, Point::from((5, 5)));
        assert_eq!(physical.size, Size::from((8, 8)));
    }

    #[test]
    fn timespec_is_monotonic_and_well_formed() {
        let (hi1, lo1, nsec1) = now_timespec();
        let (hi2, lo2, nsec2) = now_timespec();
        assert!(nsec1 < 1_000_000_000 && nsec2 < 1_000_000_000);
        let secs1 = ((hi1 as u64) << 32) | lo1 as u64;
        let secs2 = ((hi2 as u64) << 32) | lo2 as u64;
        assert!(secs2 >= secs1);
        assert!(secs1 > 0);
    }

    #[test]
    fn output_transform_maps_to_wl_output_transform() {
        assert_eq!(
            wl_output_transform(Transform::Normal),
            wl_output::Transform::Normal
        );
        assert_eq!(
            wl_output_transform(Transform::_90),
            wl_output::Transform::_90
        );
        assert_eq!(
            wl_output_transform(Transform::Flipped180),
            wl_output::Transform::Flipped180
        );
    }
}
