# Genesis compositor (Rust, Smithay)

The SevynOS compositor. See `../COMPOSITOR_PLAN.md` for the full plan.

## Language (locked)

Rust end to end, on Smithay 0.7.0 (pinned) — "Rust all the way" (Kevon
2026-11-19). No C core, no wlroots, no meson. The only C in the repo is
the test client, which is a client, not the compositor. See the plan's
"Language: Rust" section for the Smithay-vs-wlroots evaluation and the
live-source coverage check (foreign-toplevel management is the one gap,
with a workaround: Genesis implements the manager global from the
maintained `wayland-protocols-wlr` generated types).

## Stage 2 — minimal nested compositor (shipped)

Stage 2 runs nested inside a parent Wayland compositor (Weston during
development) via Smithay's **winit backend** — the same route Smithay's
own reference compositor (`anvil`) and its `minimal` example use: Genesis
is a Wayland client of the parent, opens one window, and renders into it
with the GLES renderer. No DRM/KMS or libinput is involved yet; the
parent owns the hardware. Standalone is Stage 3.

What Stage 2 serves (and nothing else): core Wayland, `wl_shm`,
`wl_output` (+ `xdg-output`), `wl_seat` (pointer + keyboard), and
`xdg-shell` — one output, one seat. No dmabuf, no XWayland, no
fractional scaling: those arrive with their stages (see the plan's
per-stage map). Stage 3 adds the protocols listed under "Stage 3 —
protocols" below; the data-device clipboard arrived with Stage 4
(`compositor/src/clipboard.rs`, proven by adoption-check A9).

### Layout

```text
compositor/
├── Cargo.toml      # genesis-compositor, binary sevyn-compositor
├── Cargo.lock      # committed; builds are --locked
├── src/
│   ├── main.rs             # CLI: --socket, --size, --standalone, --scale, --rotate, --no-gles
│   ├── server.rs           # GenesisState + protocol handlers
│   ├── backend.rs          # winit backend, main loop, bridge socket
│   ├── drm.rs              # standalone backend: DRM/KMS + libseat + libinput (Stage 3)
│   ├── render.rs           # shared scene rendering (space + popups + cursor)
│   ├── frame.rs            # server-side frame element (title bar + icon + title)
│   ├── text.rs             # frame title text (bundled DejaVuSans-Bold, fontdue)
│   ├── icon.rs             # frame app icon (PNG file, monogram fallback)
│   ├── cursor.rs           # the built-in default cursor arrow (Stage 3)
│   ├── idle.rs             # idle policy + DPMS (Stage 3)
│   ├── output.rs           # the one output
│   ├── input.rs            # pointer/keyboard/touch routing + focus policy
│   ├── xdg_shell.rs        # toplevel lifecycle + popups
│   ├── surface_registry.rs # toplevel records (surface -> session)
│   ├── runtime_bridge.rs   # versioned surface <-> session association
│   └── logging.rs          # SEVYN milestone markers (stdout) + /tmp/genesis.log
├── assets/
│   └── fonts/
│       ├── DejaVuSans-Bold.ttf  # bundled title font (Bitstream Vera license)
│       └── LICENSE-DejaVu       # its license — keep with the font
├── tests/
│   ├── test-client.c       # the M1 test client (one xdg_toplevel, two subsurfaces)
│   └── nested-check.sh     # the Stage 2 nested check (CI + local)
├── RECOVERY.md     # the recovery contract (what the compositor guarantees on failure)
├── ACCEPTANCE.md   # the performance-budget record (memory + startup, measured)
└── protocols/      # SevynOS-owned protocol XML (Stage 4 adoption)
```

Stage 2 enables only the Smithay features the nested backend needs
(`backend_winit`, `wayland_frontend`, `desktop`, `renderer_gl`).
Stage 3 adds `backend_drm`, `backend_gbm`, `backend_libinput`,
`backend_udev`, `backend_session`, `backend_session_libseat`, and
`renderer_pixman` (see `Cargo.toml` for why each exists — notably
`backend_session` alone is only the session _trait_; the libseat
implementation is the separate `backend_session_libseat` feature, and
`backend::drm::compositor` is gated on `backend_gbm`). The standalone
backend also depends on `calloop` directly with its `signals` feature
(Smithay re-exports calloop 0.14 but does not enable `signals`); it is
the same locked 0.14.5 crate Smithay uses.

### Server-side frames

Genesis draws the window frame (`src/frame.rs`, cached
`MemoryRenderBuffer` per window, re-rastered only on change): a
40 px title bar, 1 px border, 10 px corner radius, per-app frame
colour, controls at the right end. The title bar carries the
toplevel's title in 16 px bold (`src/text.rs`, fontdue on the
bundled DejaVuSans-Bold — `compositor/assets/fonts/`, Bitstream
Vera license in `LICENSE-DejaVu`; no system font is assumed, so the
title renders in the nested CI environment too), `#FAFAFA` active
and `#D1D5DB` inactive, truncated with "…" before the 100 px
control zone; and a 20 px app icon at (13, 11) (`src/icon.rs`),
loaded from `/usr/share/sevyn/shell/icons/title/<app-id>.png` —
the `sevyn.` prefix stripped, the same app identity as the frame
colour — decoded with the `png` crate and cached per app id. A
missing, undecodable, or odd-format icon falls back to a monogram
(the title's first letter, bold, centred in the 20 px slot); a
missing font at startup is a loud `FRAME TEXT font=missing` marker,
never a silent blank title. `SEVYN_ICON_DIR` overrides the icon
root for tests (the `title/` subdir is still appended). Markers:
`SEVYN FRAME TEXT font=DejaVuSans-Bold source=bundled` once at
startup, and `SEVYN FRAME TITLE id=<n> title=<title> icon=file|monogram`
on each title/icon change. Proven by `nested-check.sh` (both
markers) and `capture-check.sh` C1 (icon pixels at the title-bar
position and title-text pixels in the title strip, not just markers).

### Run it

```sh
# Inside a Wayland session (e.g. Weston):
sevyn-compositor [--socket <name>] [--size <WIDTHxHEIGHT>]
```

Defaults: socket `sevyn-compositor` in `$XDG_RUNTIME_DIR`, output
`1280x800`. Clients connect with `WAYLAND_DISPLAY=<name>`. Milestone
markers go to stdout (`SEVYN ...` lines, flushed immediately);
diagnostics go to stderr. SIGTERM / SIGINT shuts down cleanly (exit 0):
every surface is asked to close first, then the compositor exits.

### Focus policy (Stage 2 default)

Until the Shell defines its own window/focus policy, the compositor
uses this default — documented here, not invented silently:

- A new toplevel takes keyboard focus and is marked `Activated`.
- Pointer motion moves pointer focus only, to the leaf surface under
  the pointer (subsurfaces included). It never steals keyboard focus.
- Pointer press on a window raises it and moves keyboard focus to it
  (click-to-focus). Keyboard focus is the **toplevel**, not the leaf
  subsurface — this differs from Weston's leaf focus, and is the
  Smithay/anvil convention: a subsurface is part of its toplevel's
  tree, not independently focusable. Keys still reach the right
  application either way.
- A new toplevel gets an `Activated` configure with **no size
  suggestion** (size `0x0`): the client chooses its size, the
  compositor places it (cascade, down-right from (0, 0), clamped to
  the output). Clients never position themselves — that is the property
  Stage 4 adoption relies on.

### Runtime bridge (v1)

The surface ↔ Runtime-session association, and the Shell-side close
channel, live on a Unix socket at
`$XDG_RUNTIME_DIR/sevyn-compositor.sock` (mode 0600, same-uid peers
only via `SO_PEERCRED`). Messages are newline-delimited JSON, protocol
version 1. Stage 2 ops: `ping`, and `close` (the Shell asking the
compositor to close an application):

```json
{ "v": 1, "op": "close", "session": "runtime:<pid>" }
```

Until the Runtime exists and passes real session ids, a session is
identified by its client pid (`runtime:<pid>`); that derivation is
provisional and documented in `src/runtime_bridge.rs`, not a Runtime
API. Stage 4 extends the same socket with `adopt` / `move` / `resize` /
`release`, and adds pid-binding to the known Runtime pid. The
association itself is also written to stdout as `SESSION ASSOCIATED` /
`SESSION STOPPED` markers — the record the (future) Runtime consumes
to record the stopped state (ADR-0006 milestones 6 and 10).

Screen capture extends the same socket with the `capture` op (see
`src/capture.rs`): `{"v": 1, "op": "capture"}` renders the scene once
into an offscreen target (Smithay's `Offscreen` + `ExportMem`
readback — Smithay 0.7.0 has no screencopy module) and writes
`/data/screen/latest.png`, overwritten on every capture — exactly one
frame, no history. The reply is deferred one loop iteration and
carries the frame size and path:
`{"ok": true, "op": "capture", "width": 1280, "height": 800, "path": "..."}`.
An optional absolute `"path"` overrides the output (for tests — the
CI user cannot write `/data`). When a sensitive surface is visible
(lock screen / password prompt, matched on layer namespaces and
toplevel app ids + titles — see `capture.rs` for the exact rule) the
op refuses outright (`"refused: sensitive surface"`) and writes
nothing. The socket's existing 0600 same-uid gating is the
permission story: no new auth, no public Wayland protocol surface.
The relay agent reads the PNG file directly and streams it over the
relay channel; no frame travels through the daemon.

### The nested check

```sh
compositor/tests/nested-check.sh
```

Boots Xvfb → headless Weston (x11 backend) → `sevyn-compositor` →
the test client, then proves: output created, surface accepted +
associated, a frame presented, pointer routed to the surface under the
pointer, click + key reaching the focused surface, bridge close
exiting the client with the session recorded stopped, and clean
shutdown with no orphaned processes. The check proves function, not
fps — the GF65 is the fps proof (see the plan's 60 fps bar). The same
script runs in CI.

### The capture check

```sh
compositor/tests/capture-check.sh
```

Boots the same nested stack and proves the bridge `capture` op:
a valid PNG carrying the compositor's actual pixels (the test
client's known solid colours at known positions), a second capture
overwriting the same single file (identical bytes for an unchanged
scene, different bytes once the scene changes — no history),
refusal with `"refused: sensitive surface"` for a sensitive layer
stand-in (`sevyn-lock`) and a sensitive toplevel stand-in
(`sevyn.lock` / "Lock Screen") with the last good frame untouched,
and malformed requests leaving the compositor alive. The PNG is
decoded with a stdlib-only Python decoder and asserted on IHDR
dimensions and pixel values, not file existence. The DRM path's
pixels are not proven here (no DRM device in CI) — they are proven
downstream by the QMP screendump oracle in the SevynOS m13 check —
and the default output path `/data/screen/latest.png` is proven
on-device at the GF65 gate. The same script runs in CI.

### The real-Chromium adoption check

```sh
compositor/tests/real-chromium-adoption-check.sh
```

Boots the same nested stack and proves the Stage 5 Genesis bar with
the REAL client (not the test-client stand-in): a real Chromium
snapshot (revision 1738523, the snapshot `sevyn browser` launches)
is adopted via the bridge `adopt` op into a Browser rect, and a
`capture` proves the same buffer relocated — the page's red pixel
count matches the pre-adopt capture within 2% — with no red,
inactive-titlebar, or infobar pixel anywhere outside the rect (that
full-image scan is the "no second window" and clipping proof in
one), and the union of the three parts starts at the rect origin:
the Chromium window's GEOMETRY lands at the rect origin. The page
is a sub-rectangle of the window — titlebar + infobar + shadow
margins sit around it — so the check never claims the page "fills"
the rect. A bridge `resize` then proves real Chromium honours the
compositor configure (it commits a new size and the colour follows
the new rect without moving), and killing Chromium proves the
`chromium_died` event fires and the content area empties back to the
Browser's own content colour without killing the app. Building the
check exposed one real gap, fixed in the same PR: the adopted
element was placed by its buffer origin, so real Chromium (whose
geometry is inset by its shadow margins) rendered 16 px right and
10 px down from the rect origin — see
`GenesisState::adopted_buffer_origin` in `src/adoption.rs`; the
test-client stand-in has geometry.loc (0,0) and could never catch
it. The PNG is decoded with the same stdlib-only decoder as the
capture check. The dmabuf path is not re-proven here (the Stage 4
spike proves it; under this nested backend Chromium may render
through SHM/llvmpipe — the pixels are the proof, not the buffer
type), and drag/focus with the real client stay GF65-gate proofs.
The same script runs in CI.

### Not yet (named, not claimed)

- **No Shell, no Runtime.** The Shell (RN host) and the Runtime do not
  exist as clients yet; the test client stands in for an application,
  and the bridge markers are the association record the Runtime will
  consume. Process launch by the compositor is a Stage 3/Runtime item.
- **Adoption + foreign-toplevel manager/list are both implemented**
  (Stage 4, see below), as is the data-device clipboard
  (`compositor/src/clipboard.rs`, proven by adoption-check A9). The
  remaining gaps are pointer-constraints and latency measurement
  (input track, not landed) and real Shell/Chromium embedding
  (Stage 5 work).
- **No dmabuf proof, no frame-rate claim.** SHM is the buffer path in
  the nested check; the dmabuf global exists in standalone mode and
  imports into the active renderer, but the zero-copy path and 60 fps
  are proven on the GF65 (Stages 4–5).
- **Rendered-frame orientation is pixel-verified headless (nested).**
  The capture check decodes the captured PNG and asserts known
  client colours at known positions, which pins the offscreen
  render's orientation. The presented frame's flip
  (`Transform::Flipped180`, per Smithay's `minimal` example) is
  still a visual proof item for the GF65.

## Stage 3 — standalone backend (DRM/KMS)

`--standalone` runs Genesis without a parent compositor: DRM/KMS
output at the panel's native mode, libinput devices through the
libseat session, GLES rendering with a Pixman fallback. The nested
backend is untouched and remains the default.

### Run it

```sh
sevyn-compositor --standalone [--socket <name>] [--scale N] [--rotate 0|90|180|270] [--no-gles]
```

- `--scale N` — integer output scale, default 1. No fractional scaling.
- `--rotate DEG` — static output rotation, 0/90/180/270, default 0.
  Set at startup; there is no runtime rotation change.
- `--no-gles` — skip the GLES renderer and use Pixman. `SEVYN_NO_GLES=1`
  does the same. The fallback must be provable by booting with GLES
  forced off.
- `--size` is ignored in standalone mode (the output's native mode is
  used); a warning is printed.

Requirements: a DRM device (`/dev/dri/card*` on the seat), a libseat
session (a VT session under logind/seatd), and `$XDG_RUNTIME_DIR`
for the Wayland socket. Without a DRM device the compositor fails
cleanly with a named error and exit 1 — never a panic:

```text
sevyn-compositor: fatal: no DRM device found for seat seat0 (no /dev/dri/card* on this seat)
```

Single output only: the first connected connector with a mode, at its
native (preferred, else largest) mode, on the first encoder's CRTC
else the first CRTC. No hotplug mode switching, no multi-output. If
the claimed device is removed, the compositor logs
`SEVYN DRM OUTPUT LOST` and exits 1; the supervisor/recovery owns
restart.

### Rendering

GLES primary (`backend::renderer::gles` + `wayland::dmabuf` + GBM
allocator); Pixman fallback (`backend::renderer::pixman`) when GLES
init fails or is forced off. Damage tracking is `DrmCompositor`'s
internal `OutputDamageTracker` (`backend::renderer::damage`); vsync
is the DRM page-flip — a queued frame is presented on the next flip,
and the `VBlank` event drives `frame_submitted()`. The scene is the
same as nested (space + popups + cursor, appended last so the DRM
compositor can consider it for the hardware cursor plane — the
client-set surface when there is one, the built-in default arrow
otherwise; `src/render.rs` holds the shared scene code, and the
standalone element type is `DrmRenderElements` because the arrow is
a memory-backed element, not a surface element). The renderer lives in
`GenesisState` (not the backend struct) so the dmabuf handler can
import client dmabufs into it; a dmabuf import with no active renderer
fails so the client falls back to SHM.

### Input

libinput pointer/keyboard/touch through the **same** hit-test/focus
rules as Stage 2's `input.rs` (extended for touch; the focus logic is
not forked). Relative pointer motion arrives as deltas, accumulated
onto the pointer location and clamped to the output; absolute pointer
motion and touch positions arrive in physical panel pixels and are
mapped through `physical_to_logical` (output transform, then integer
scale). Keyboard goes through libxkbcommon as in Stage 2. Touch down
raises + click-to-focuses like a pointer press; touch motion is
delivered through the grab (focus is only set on down). Touch was
verified in Stage 3 to route through the same hit-test/focus rules as
pointer (same `hit_test`, same raise + focus on down, same
empty-space rule) — no fix was needed; see `src/input.rs`.

### Protocols (Stage 3)

All via Smithay 0.7.0, verified against the vendored source
(`smithay-0.7.0/src/wayland/...`, `src/desktop/wayland/layer.rs`).
Every global below is advertised in both modes (nested + standalone)
and was proven by the smoke run (a Wayland client binding each one
and exercising the round-trips — see `compositor/ACCEPTANCE.md` for
what was run and saw; the smoke client itself is scratch in `/tmp`,
not shipped):

| Global                                 | Smithay source                                                                                                           | What Genesis does with it                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `zwlr_layer_shell_v1` v4               | `wayland::shell::wlr_layer::WlrLayerShellState` (`WlrLayerShellHandler`)                                                 | Layer surfaces are mapped into the output's `LayerMap`; the scene's `render_elements_for_output` already renders mapped layers (background/bottom below windows, top/overlay above). A new layer surface gets an initial configure; commits re-arrange the map. **The Shell migrating its chrome onto layer surfaces is a follow-up** — the Shell works today with chrome drawn inside its own surface. Known limitation: pointer/keyboard input is not yet routed to layer surfaces (`input.rs` hit-tests the `Space` only), so a click on a layer surface falls through to the toplevel beneath it; that routing lands with the Shell migration.                                                 |
| `zwlr_foreign_toplevel_manager_v1` v2  | Genesis-implemented (`src/foreign_toplevel.rs`, from `wayland-protocols-wlr` 0.3.12 `foreign_toplevel::v1` server types) | The manager global Smithay 0.7.0 does not ship (see Stage 4 below). On bind, a `toplevel` event per open toplevel (then title / app_id / output_enter / state / done); the same events as toplevels open, close, or change. Requests act on the named toplevel: `activate` (raise + focus), `close` (existing close path), `set_minimized` / `set_maximized` / `set_fullscreen` (+ unsets), `set_rectangle` (minimize hint only). Direct activation of an adopted surface is IGNORED.                                                                                                                                                                                                              |
| `ext-foreign-toplevel-list-v1` v1      | `wayland::foreign_toplevel_list::ForeignToplevelListState` (Smithay ships it)                                            | Wired alongside the manager (Stage 4 below): one list handle per toplevel, title / app_id updated as they change, `closed` when the toplevel goes away. List-only — no requests.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `wp_presentation` v2                   | `wayland::presentation::PresentationState`                                                                               | Feedback is requested per surface and marked `presented` after a frame is actually queued/submitted, with the `CLOCK_MONOTONIC` timestamp, the output's fixed refresh, and the frame sequence number (`render::send_presentation_feedback`). A skipped (empty-damage) frame sends no feedback — content is "presented" only when it reaches the screen.                                                                                                                                                                                                                                                                                                                                            |
| `wp_viewporter` v1                     | `wayland::viewporter::ViewporterState`                                                                                   | Advertised; no Genesis-side policy (viewporting is applied by the renderer when it imports the surface).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `wp_content_type_manager_v1` v1        | `wayland::content_type::ContentTypeState`                                                                                | Advertised; the content-type hint is recorded by Smithay and available to the renderer. No Genesis-side policy yet.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `wp_single_pixel_buffer_manager_v1` v1 | `wayland::single_pixel_buffer::SinglePixelBufferState`                                                                   | Advertised; 1x1 solid-color buffers work as ordinary surface buffers.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `xdg_activation_v1` v1                 | `wayland::xdg_activation::XdgActivationState` (`XdgActivationHandler`)                                                   | `request_activation` raises the surface's window and gives it keyboard focus, exactly like a pointer press (click-to-focus). Tokens are accepted as-is — there is no Shell focus policy yet to refuse one.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `zwp_idle_inhibit_manager_v1` v1       | `wayland::idle_inhibit::IdleInhibitManagerState` (`IdleInhibitHandler`)                                                  | Inhibitors hold the display on (see "Idle / DPMS" below); `IDLE INHIBIT` / `IDLE UNINHIBIT` markers carry the held count.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `ext_idle_notifier_v1` v2              | `wayland::idle_notify::IdleNotifierState` (`IdleNotifierHandler`)                                                        | Clients get `idled` / `resumed` on their own timeouts; every input event feeds `notify_activity`. The notifier's timers run on a dedicated calloop loop owned by the state (see `idle.rs` — neither backend's loop can supply a `LoopHandle<'static, GenesisState>`).                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `wp_cursor_shape_manager_v1` v2        | `wayland::cursor_shape::CursorShapeManagerState`                                                                         | A client-requested shape clears the client-set cursor surface and is recorded; the theme's shape for it is drawn (see "Cursor" below). The tablet half of the protocol needs `TabletSeatHandler`, which is implemented as an empty no-op — Genesis advertises **no** tablet global and has no tablet hardware story.                                                                                                                                                                                                                                                                                                                                                                               |
| `ext_session_lock_manager_v1` v1       | `wayland::session_lock::SessionLockManagerState` (`SessionLockHandler`, lock-screen P1)                                  | A lock client asks to lock; the compositor confirms with `locked` only after a cleared frame was presented (`confirm_pending_lock`, `SEVYN LOCK` / `LOCK CONFIRMED` markers). While locked only lock surfaces render and receive input (toplevel activation refused, `MANAGER ACTIVATE IGNORED ... locked`), capture refuses with S3 (`session lock active`), and killing the lock client leaves the session locked — a re-lock is refused with `finished` (fail-closed, `LOCK IGNORED already-locked`). The bridge `lock-status` op reports the state. Proven by `compositor/tests/session-lock-check.sh` (L1–L5). The lock-screen UI itself is a Shell feature; Genesis never sees the passcode. |

**Not added (Stage 4 / follow-ups, per the plan — left out
deliberately, not forgotten):** pointer-constraints +
relative-pointer (Stage 4), screencopy, input-method + text-input,
virtual keyboard, tablet, fractional scaling,
XWayland. See `COMPOSITOR_PLAN.md`, "Fully equipped".

### Cursor

Two cases, one rule — the cursor element is always the topmost
element, marked `Kind::Cursor`, so the DRM compositor considers it
for the hardware cursor plane when it fits the device's cursor size
and composites it by GL otherwise:

- **Client-set cursor surface** (`wl_pointer.set_cursor`): rendered
  at the pointer location minus the hotspot, as before.
- **No client cursor:** the themed shape for the effective cursor
  shape is drawn (`src/cursor.rs`, `src/render.rs`
  `default_cursor_element`): the frame zone's resize shape wins
  over a client-requested named shape (`cursor-shape`), and the
  themed arrow is the fallback for either. Each shape renders at
  its native size and hotspot — 24x24 with a per-shape hotspot in
  the Adwaita theme (the arrow's tip is (3, 1); the I-beam, the
  crosshair and the resize arrows are centred) — positioned at the
  pointer location minus the hotspot, so a centre-hotspot shape
  points where it should instead of floating ~11 px off. A hidden
  cursor (`CursorImageStatus::Hidden`) draws nothing at all, not
  even the arrow.

The theme is `Adwaita`, loaded once at startup from
`/usr/share/icons` (staged into the Genesis image by SevynOS PR
#226; `XCURSOR_THEME`, `XCURSOR_PATH` and `XCURSOR_SIZE`
override the name, the search path and the nominal 24 px frame
size). The loader is a minimal XCursor parser in `src/cursor.rs`
(no new dependency); animated files (`wait`, `progress`) render
their first frame only. Theme inheritance (`index.theme`
`Inherits=`) is not followed — Adwaita ships every shape G5
needs. When the theme (or a single shape file) is missing, the
built-in 16x16 white arrow from `src/cursor.rs` is the fallback:
a 16x16 bitmap, white fill with a 1 px black outline, hotspot
(0, 0) — the tip — built once at startup into a
`MemoryRenderBuffer` and re-used every frame.

The shape is selected every frame from the state, not from the
last `cursor_image` call: `cursor_image` does not fire on motion
between frame zones, so a selection made there would leave the
previous zone's arrow on screen until the pointer re-entered a
surface. Observability: one `CURSOR THEME name=… shapes=N
source=theme|fallback` marker at startup, and one `CURSOR SHAPE
shape=… source=theme|fallback` marker per named-cursor transition
(which also fires on pointer-focus loss, so moving onto a resize
zone yields the zone's shape there).

In nested mode the parent compositor draws the cursor and Genesis
draws none of this — so no nested check can prove the pixels; the
GF65 is the pixel proof, as with fps.

### Idle / DPMS

After 5 minutes (`IDLE_DPMS_TIMEOUT` in `src/idle.rs`, the
`swayidle`-style default) with no input and nothing inhibiting idle,
the display powers off; any input wakes it. The two halves:

- **Client notifications** (`ext-idle-notify-v1`) run on the
  client's own timeout — a player asking for a 10 s notification
  does **not** power the panel off at 10 s. DPMS is the compositor's
  own fixed-timeout policy, not the clients'.
- **Idle-inhibit** (`zwp_idle_inhibit_manager_v1`) holds the display
  on. An inhibitor created while the display is off wakes it. The
  inhibitor list is pruned of dead surfaces on every poll, so a
  client that disconnects without destroying its inhibitor cannot
  hold the display on forever (Smithay only calls `uninhibit` on an
  explicit `Destroy`).

Wiring: every input event (pointer motion/button/axis, keys, touch
down/motion/up) calls `GenesisState::note_input_activity` from the
routing functions in `input.rs` — one choke point for both backends.
Each backend iteration calls `pump_idle_timers()` (the notifier's
timers) and `poll_idle()` (at most one transition per call). In
standalone mode the transition is applied through
`DrmOutput::set_dpms(on)` (the enum value is resolved by name from
the connector's DPMS property, not assumed numerically); a failed
DPMS set is logged and retried on the next transition, never fatal.
In nested mode there is no panel, so a transition is a no-op logged
once as a diagnostic. Markers: `SEVYN DPMS ON` / `SEVYN DPMS OFF`
(standalone), `IDLE INHIBIT count=<n>` / `IDLE UNINHIBIT count=<n>`.

A Settings UI for the timeout is a follow-up; the timeout is a
constant until then.

### Markers and shutdown

Standalone emits `SEVYN READY ... backend=drm output=<WxH@refresh>
scale=<n> renderer=<gles|pixman> socket_up_ms=<n>` and
`SEVYN FIRST FRAME PRESENTED ... first_frame_ms=<n>` (budgets: socket
up ≤ 2 s, first frame ≤ 3 s from exec — recorded in the log at
acceptance). All Stage 2 markers keep working in nested mode.

SIGTERM/SIGINT shuts down cleanly (exit 0): every surface is asked to
close first, then the compositor exits; dropping the DRM device closes
its fd, which releases DRM master. A panic unwinds through the same
drops (default `panic="unwind"`), and even SIGKILL releases master via
the kernel closing the fd. What is _not_ guaranteed is console/VT
state after a crash mid-modeset — the kernel VT switch handing the
console back to the recovery environment is the plan's guarantee, not
a compositor one.

### Logging and exit codes

Markers go to stdout (`SEVYN ...`, flushed immediately) and
diagnostics to stderr — and both are also appended to
`/tmp/genesis.log` (see `src/logging.rs`). The file is **truncated on
start** (rotation choice: one run's log; the supervisor owns history
— copy the file off before restarting if it needs a previous run).
If the file cannot be opened, the compositor keeps running on
stdout/stderr only and says so once on stderr. A panic emits
`SEVYN CRASH panic=... at <file:line:col> (unwinding; DRM master
released by fd close on drop)` on stdout and into the log file, plus
the panic message on stderr. See `compositor/RECOVERY.md` for the
full recovery contract.

Exit codes: **0** clean shutdown (signal or window close),
**1** fatal startup/runtime failure (no DRM device, no seat, DRM
output lost, bridge bind failure — always with a named error on
stderr), **2** usage error (bad CLI argument), **101** panic (Rust
default; the `SEVYN CRASH` marker precedes it).

### The standalone check

```sh
# On the KVM box (45.77.162.169), from the repo root:
cargo build --release --locked          # in compositor/
compositor/tests/standalone-check.sh
```

`compositor/tests/standalone-check.sh` is the Stage 3 acceptance
proof. It boots TWO Ubuntu cloud-image guests under QEMU/KVM and
drives each over SSH. Guest 1 has virtio-gpu and proves milestones
1–8 (no parent compositor, one DRM output at its native mode,
keyboard + pointer input injected over the QMP monitor socket —
absolute pointer via the virtio-tablet, keys via the PS/2 keyboard —
Shell + app stand-ins via the test client with distinct app_ids, both
surfaces committed with presentation-time feedback, focus + bridge
close, clean exit 0 with DRM master released, proven by a second
launch reaching READY). Guest 2 has no virtual GPU at all; it loads
the vkms kernel driver instead, and proves the crash test (the
`SEVYN_TEST_PANIC=1` deliberate panic — see below) and ATTEMPTS the
Pixman fallback (`--no-gles`, `renderer=pixman`). The Pixman run is
NOT PROVEN on this box, honestly: the virtio-gpu plane advertises no
explicit modifiers (modifier Invalid only), and Smithay's Pixman
renderer refuses to bind anything but LINEAR while its DrmCompositor
refuses to allocate a modifier the plane does not advertise. vkms
advertises LINEAR for all its formats, but Mesa GBM reports every
buffer it creates on these virtual drivers as modifier Invalid
(proven directly with a gbm probe on the KVM box: v1/v2/plain+LINEAR
all report Invalid), so the fallback cannot present a frame on any DRM
device available here. The check records that as NOT PROVEN — with the
evidence — and exits 1 after proving everything else, rather than
faking a pass. Real-GPU proof is owed (GF65: Intel GBM reports
LINEAR). The check also proves documentation matching the exercised
CLI/markers/exit codes (milestone 9) and records the
performance-budget numbers (steady-state RSS, socket-up, first-frame)
in `compositor/ACCEPTANCE.md`. The guest-side steps live in
`compositor/tests/standalone-guest.sh`.

**CI decision (Stage 3, worker 3): CI is unchanged for standalone.**
GitHub runners have no KVM and no DRM device, so the standalone check
cannot run there; the nested check still proves function in CI and
`cargo build` already compiles the standalone code. Standalone
verification is KVM-box proof — the script fails fast with a clear
message when run somewhere without `/dev/kvm`. The test client change
(presentation-time feedback) is covered by the existing CI job, which
now also generates the presentation-time protocol.

**Crash test (test-only):** `SEVYN_TEST_PANIC=1` makes the compositor
panic just after `READY` + first frame (`src/drm.rs`). It exists only
so the standalone check can prove milestone 10 against a real crash
record (`SEVYN CRASH` marker, `/tmp/genesis.log` entry, exit 101, DRM
master released by the unwind). It is off unless set to exactly `1`,
never set by init or the image, and only `standalone-check.sh` sets
it. See `compositor/RECOVERY.md`.

### Startup and shutdown (what init must supervise)

- **Start:** `sevyn-compositor [--standalone] [--socket <name>]`.
  The `READY` marker means the Wayland socket is up and (standalone)
  the output is claimed; clients may connect from that point. Init
  must set `$XDG_RUNTIME_DIR` (the socket lives there) and, for
  standalone, provide a VT session (logind/seatd) — without one the
  compositor fails cleanly with exit 1, it does not hang.
- **Stop:** send SIGTERM (or SIGINT). The compositor asks every
  surface to close, flushes, emits `SEVYN SHUTDOWN clean`, and exits 0.
  Init must wait for the exit before assuming the DRM fd (and DRM
  master) is released; on timeout it may SIGKILL — the kernel closes
  the fd and releases master anyway.
- **Supervision:** if the compositor exits non-zero or stops
  responding, init restarts it (see `RECOVERY.md` for the
  socket-wait timeout and the recovery console). The compositor
  never restarts itself and never falls back to another compositor.

### Not yet (standalone, named not claimed)

- **Standalone proof exists (QEMU/KVM, 2026-11-20)** — see "The
  standalone check" above: all ten Stage 3 milestones proven on real
  DRM in a QEMU/KVM guest (virtio-gpu, GLES on llvmpipe), with RSS
  125.8 MB, socket-up 102 ms, first-frame 184 ms (see
  `ACCEPTANCE.md`). One item is NOT PROVEN on this box, not failed:
  the Pixman fallback cannot present a frame on any DRM device
  available here (Mesa GBM reports every buffer Invalid) — real-GPU
  proof is owed (GF65). No frame has been presented on GF65 hardware
  yet; that is still owed, not claimed.
- **VT-switch re-activation unproven:** session pause calls
  `device.pause()` and skips rendering; activate calls
  `device.activate(false)` and redraws — but no VT switch has been
  exercised against this code.
- **First-frame damage behavior is trusted to `OutputDamageTracker`:**
  the first frame is rendered explicitly before the loop starts (empty
  desktop), so startup timing is measured against a real present.
- **Layer-surface input routing** is a follow-up with the Shell
  migration (see "Protocols" above); **cursor-shape** renders the
  theme's shape for the requested name (Adwaita), falling back to
  the built-in arrow when the theme is absent; **the DPMS timeout** has no
  Settings UI yet (fixed 5 minutes).

## Stage 4 — foreign-toplevel manager + list (manager track)

Stage 4's listing/control side: `ext-foreign-toplevel-list-v1`
(Smithay ships it) wired alongside a Genesis-implemented
`zwlr_foreign_toplevel_manager_v1` global (v2). Smithay 0.7.0 has no
manager module — the gap the plan names honestly — so the global is
implemented in `src/foreign_toplevel.rs` on top of `wayland-server`,
from the maintained generated types in `wayland-protocols-wlr`
0.3.12 (`foreign_toplevel::v1`, server module; added as a direct
dependency in `Cargo.toml`). The adoption itself — placing a surface
inside a Browser window — is the adoption track's work and lives in
its own section, not here.

### What the global offers

- **Listing.** A client that binds the manager gets a `toplevel`
  event for every open toplevel, each followed by `title`, `app_id`,
  `output_enter` (the one output), `state`, and `done` — and the
  same events as toplevels open, close, or change title / app_id /
  state. The list protocol offers the same toplevels list-only (one
  handle per toplevel; title / app_id updates; `closed` on close).
  The sync runs at the end of every `reconcile_surfaces`, so an
  announcement lags a toplevel's creation by at most one main-loop
  iteration.
- **Control.** Handle requests act on the named toplevel:
  `activate` raises the window and gives it keyboard focus;
  `close` forwards to the existing close path (`send_close`);
  `set_maximized` / `unset_maximized` and `set_fullscreen` /
  `unset_fullscreen` set the corresponding xdg-toplevel state and
  send a configure (with the output size while set, and the window
  moved to (0, 0); the previous location is restored when both are
  unset); `set_minimized` / `unset_minimized` unmaps the window
  from the scene while minimized (and re-maps it on unminimize)
  with a configure sent; `set_rectangle` stores a minimize hint.
  `stop` ends the manager's stream (`finished` is sent back).
  Every request is logged with a `MANAGER ...` marker (see below).
  Minimized is contradictory with visible: activating, maximizing,
  or fullscreening a minimized window restores it first, and
  unmaximizing / unfullscreening a minimized window leaves it
  unmapped.
- **Adopted surfaces.** The manager reports every toplevel,
  adopted or not, with its app_id / title / state. Direct
  activation of an adopted surface via the manager is IGNORED
  (`MANAGER ACTIVATE IGNORED ... adopted`) — adopted surfaces are
  activated only through their Browser window's focus.

### What it deliberately does NOT do

- **No adoption flag in the protocol** — there is none. The Shell
  hides adopted surfaces from the window list because the Runtime
  tells it the toplevel is adopted, not because the manager says
  so.
- **No placement.** No manager request can move, resize, reparent,
  or embed a surface — the protocol has no such request, and
  `set_rectangle` is a minimize hint only, never placement.
  Adoption is compositor-internal scene placement, owned by the
  adoption track.
- **No minimized xdg state.** xdg-shell defines no minimized state,
  so minimization is manager-side bookkeeping, reported in the
  manager `state` array; the configure sent on minimize carries no
  state change.
- **No `invalid_rectangle` protocol error.** A `set_rectangle`
  with a negative width or height is ignored and logged
  (`MANAGER SET_RECTANGLE INVALID ...`); the protocol error is not
  posted.
- **Version 2, not 3.** The upstream XML declares version 3, but
  v3 only adds the `parent` event, which Genesis never sends, so
  the global advertises v2 per the plan.

### Adoption seam (resolved at Stage 4 integration)

`GenesisState::is_adopted(surface_id)` is the query the manager
uses for the ignored-activation rule — and it is the adoption
track's real registry (`src/adoption.rs`), reading the live
adoption records, not a manager-owned set. `manager_activate`
and the xdg-activation handler (`server.rs`) both call the same
real `is_adopted`. `GenesisState::adopted_browser_window` is
also defined in `adoption.rs` with the real mapping (surface →
its Browser window); the manager never calls it — ignoring a
direct activation needs only `is_adopted`. The seam as the
manager track originally shipped it (a manager-owned set filled
by `note_adopted` / `note_released`, stub `adopted_browser_window`
returning `None`) was removed at integration: it duplicated
Track 1's registry and the merged tree did not compile until
the duplicate was deleted.

### Markers

`MANAGER BOUND toplevels=N`, `MANAGER TOPLEVEL id=N app_id=..
title=..`, `MANAGER TOPLEVEL UPDATE ...`, `MANAGER TOPLEVEL
CLOSED id=N`, `MANAGER STATE id=N state=..`,
`MANAGER ACTIVATE id=N` / `MANAGER ACTIVATE IGNORED id=N adopted`
/ `MANAGER ACTIVATE UNKNOWN id=N`, `MANAGER CLOSE id=N ok=..`,
`MANAGER MINIMIZE|MAXIMIZE|FULLSCREEN id=N ...=..`,
`MANAGER SET_RECTANGLE id=N x=.. y=.. width=.. height=..`,
`MANAGER STOPPED`, `MANAGER UNBOUND`.

### Exercising it

```sh
# Build the test client with the wlr + ext-list protocol sources (the
# default build does not generate them; without
# -DHAVE_WLR_FOREIGN_TOPLEVEL --manager prints an error and exits 1):
WLR_XML=~/.cargo/registry/src/*/wayland-protocols-wlr-0.3.12/wlr-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml
LIST_XML=~/.cargo/registry/src/*/wayland-protocols-0.32.13/protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml
wayland-scanner client-header "$WLR_XML" wlr-foreign-toplevel-management-unstable-v1-client-protocol.h
wayland-scanner private-code "$WLR_XML" wlr-foreign-toplevel-management-unstable-v1-protocol.c
wayland-scanner client-header "$LIST_XML" ext-foreign-toplevel-list-v1-client-protocol.h
wayland-scanner private-code "$LIST_XML" ext-foreign-toplevel-list-v1-protocol.c
gcc -DHAVE_WLR_FOREIGN_TOPLEVEL -o sevyn-test-client-manager tests/test-client.c \
    xdg-shell-protocol.c presentation-time-protocol.c \
    wlr-foreign-toplevel-management-unstable-v1-protocol.c \
    ext-foreign-toplevel-list-v1-protocol.c \
    -I. $(pkg-config --cflags --libs wayland-client)

# List the open toplevels (manager + list protocols):
WAYLAND_DISPLAY=<socket> ./sevyn-test-client-manager --manager
# Act on one (env: SEVYN_MANAGER_TARGET_APP_ID, SEVYN_MANAGER_ACTION
# = activate|close|minimize|unminimize|maximize|unmaximize|
#   fullscreen|unfullscreen):
SEVYN_MANAGER_TARGET_APP_ID=sevyn.app SEVYN_MANAGER_ACTION=minimize \
    WAYLAND_DISPLAY=<socket> ./sevyn-test-client-manager --manager
# Markers land in /tmp/sevyn-manager-client.log
# (SEVYN_MANAGER_LOG overrides) and on the console.
```

### Not yet (manager track, named not claimed)

- **Integrated adopted-activation proof.** The ignored-activation
  rule is proven end-to-end on the integrated tree by harness A11
  (`tests/adoption-check.sh`): a really adopted surface's direct
  manager activation is IGNORED (`MANAGER ACTIVATE IGNORED ...
adopted`) while its Browser window still activates through the
  manager. The manager track's stubbed-adoption unit test
  (`adopted_set_tracks_note_and_release`) was deleted at
  integration — the seam it tested no longer exists.
- **The list protocol's proof rides with the manager client.**
  `--manager` binds `ext-foreign-toplevel-list-v1` too and logs
  `LIST TOPLEVEL ...` / `LIST CLOSED ...` for the same toplevels,
  so the list global is proven live by a real client, not only by
  the compositor's sync. There is no standalone list-only client.

## Stage 4 — adoption (Track 1: adoption core)

Adoption embeds a Chromium window inside a Browser window: the
Runtime asks the compositor over the bridge socket to place a
Chromium surface at a rect inside a Browser window, clipped to that
rect, and the compositor routes pointer and keyboard input to the
right surface. Identification is by **pid**, not app_id (see
"Identification" below). The adopted Chromium window is unmapped
from the `Space` while adopted and rendered explicitly by both
backends (nested and standalone) at
(Browser window output position + rect origin), clipped to the rect
by Smithay's `CropRenderElement` — Chromium pixels never paint
outside the content area. The placement is computed at render time
from the Browser window's live position, so a move is structural
(same frame, no second window), which is the fix for the M13 drag
drift.

### Runtime bridge: Stage 4 ops

Same socket, same rules as v1 (Unix socket
`$XDG_RUNTIME_DIR/sevyn-compositor.sock`, mode 0600, newline JSON,
`{"v": 1, ...}`). The four ops:

```json
{ "v": 1, "op": "adopt", "session": "<browser-session-id>", "chromium_pid": 1234, "rect": { "x": 0, "y": 152, "w": 800, "h": 348 } }
{ "v": 1, "op": "move", "session": "...", "rect": { "x": 0, "y": 100, "w": 800, "h": 150 } }
{ "v": 1, "op": "resize", "session": "...", "rect": { "x": 0, "y": 152, "w": 800, "h": 148 } }
{ "v": 1, "op": "release", "session": "..." }
```

- `adopt`: record the adoption. `move`: reposition the adopted
  element by the rect change in the same frame — no configure is
  sent to Chromium. `resize`: same as `move`, plus an
  `xdg_toplevel.configure` with the new content size
  (rect.w x rect.h). `release`: drop the record; the Chromium window
  returns to standalone placement (cascade) as its own window.
- Responses keep the v1 shape:
  `{"v":1,"ok":true,"op":"...","session":"..."}` /
  `{"v":1,"ok":false,"op":"...","error":"..."}`. Error strings:
  `"unknown session"`, `"dead chromium pid"`,
  `"rect outside browser window"`, `"malformed request"`,
  `"already adopted"`, `"runtime disconnected"`.
- Async event, pushed on all connected bridge clients when the
  adopted Chromium process dies:
  `{"v":1,"event":"chromium_died","session":"..."}`.

### Auth: `--runtime-pid`

`sevyn-compositor --runtime-pid <pid>` binds the bridge to the
Runtime's pid (init passes it at launch). When set, the bridge
admits **only** that pid (`SO_PEERCRED` pid check; a wrong pid gets
EOF and a `bridge: rejected a connection from pid=...` diagnostic).
When unset, the Stage 2/3 same-uid auth applies. The `READY` marker
reports `runtime_pid=<pid|(any same-uid)>`.

The standalone backend registers one calloop source per live
bridge connection (`sync_bridge_sources` in `drm.rs`, dups from
`BridgeServer::connection_watch_fds`), so a request on an existing
connection wakes the loop in the round it arrives. The listener fd
alone only fires on _new_ connections — without the per-connection
sources a request sat until some other source (a pointer move, a
client message) happened to fire the loop, and every bridge request
timed out at the Runtime. The nested backend does not need this: it
pumps every 2 ms, so `bridge.poll` runs continuously there.

### Identification

By pid (`wl_client_get_credentials` on the toplevel's `wl_surface`),
never by app_id. app_id (`chromium`) is a sanity check only: a
mismatch is logged as a diagnostic and never blocks adoption, and a
client claiming app_id `chromium` with the wrong pid is never
adopted, because the pid match fails first. Chromium pid liveness is
also checked with `kill(pid, 0)` at adopt time. Adopting the Browser
window into itself (chromium_pid == the Browser's pid) is rejected
as `"malformed request"`.

### Focus policy (adoption)

- Pointer hit-test runs adoption-first: a position inside the
  content rect hits the adopted Chromium surface; elsewhere in the
  window it hits the Browser chrome surfaces (normal `Space`
  hit-test).
- Click content → the Chromium surface gets keyboard focus; the
  Browser toplevel stays `Activated`. Click chrome → the Browser
  app. A press raises the Browser window, never the adopted
  toplevel alone. Keyboard focus is click-to-focus only — hover
  never moves it (the Stage 2 rule stands; the plan's "pointer over
  the content rect" line is implemented as click-to-focus, see
  "Plan ambiguities" below).
- The adopted toplevel is never activated except through the Browser
  window's focus. Activation requests for adopted surfaces that did
  not come via the Browser window are ignored, including
  xdg-activation (`ACTIVATION IGNORED adopted surface=<id>` in the
  log); the manager track routes its activate through
  `is_adopted`.

### Lifecycle

- **Chromium dies** → the adoption is removed, the Runtime is
  notified with the `chromium_died` event, the Browser window stays
  open (`ADOPTION CHROMIUM DIED session=... chromium=... pid=...`).
- **Browser closes** → the adoption is dropped
  (`ADOPTION DROPPED session=... reason=browser-closed`) and the
  adopted Chromium is asked to close with it — a close is not a
  release (release is the only path that leaves the Chromium as a
  standalone window).
- **Runtime dies** → the compositor keeps presenting the last scene
  and refuses new adoptions until the Runtime reconnects
  (`RUNTIME DISCONNECTED degraded: refusing new adoptions until the
Runtime reconnects`, `RUNTIME RECONNECTED` on reconnect). The
  degraded state only fires after a connection has existed; a
  connection that never connected is not a disconnect.
- **No separate `register` op exists in v1.** "The Runtime
  reconnects and re-registers" is implemented as: the bridge
  (re)connection itself is the re-registration.

### Markers

`ADOPTION ADOPTED session=... browser=... chromium=... pid=...
rect=x,y,w,h`, `ADOPTION MOVED ...`, `ADOPTION RESIZED ...
size=WxH rect=...`, `ADOPTION RELEASED session=...
chromium=...`, `ADOPTION CHROMIUM DIED ...`,
`ADOPTION DROPPED ... reason=browser-closed`,
`RUNTIME DISCONNECTED ...`, `RUNTIME RECONNECTED ...`,
`ACTIVATION IGNORED adopted surface=...`.

### Plan ambiguities (Stage 4, recorded — not silently resolved)

1. **No `register` op.** See "Lifecycle" above: (re)connection is
   the re-registration.
2. **Hover vs keyboard focus.** Click-to-focus only; hover never
   moves keyboard focus.
3. **No window-move API exists** in Stage 2/3, so "Browser window
   moves → same delta, same frame" can only be exercised via the
   bridge `move` op (a rect change), not via an actual `Space`
   relocation. The derived-location design makes both the same
   render-time code path.

### Proof (Track 1)

- Nested (sandbox, `compositor/tests/nested-check.sh` PASS plus a
  throwaway harness, 59/59 checks): all hostile adopt cases, valid
  adopt, already-adopted, move (hit-test follows the new rect, no
  configure sent), resize (configure 800x148 received), clipping by
  pixels, focus routing both ways, Chromium-death event + Browser
  survival, `--runtime-pid` rejection + degraded/reconnect,
  release (standalone repaint, keys, re-adopt), Browser close
  drops the adoption, clean shutdown, no orphans. Proof logs in
  `~/workspace/stage4-adoption-proof/`.
- Standalone (KVM box, QEMU virtio-gpu): same sequence driven
  through the bridge with QMP pointer/keys and screendump pixels —
  see `ACCEPTANCE.md`.
- **Not proven:** real Shell/Chromium embedding is sevynos-side
  Stage 5 work; GF65 hardware proof is owed.

## Build

```sh
cargo build --locked
cargo clippy --locked -- -D warnings
cargo fmt --check
```

Needs: Rust stable (pinned by `../rust-toolchain.toml`), gcc,
pkg-config, libwayland-dev, libxkbcommon-dev, wayland-protocols.
Standalone also needs libudev-dev, libinput-dev, libgbm-dev,
libdrm-dev, and libseat-dev (the `backend_session_libseat` feature
links libseat). The build produces `target/debug/sevyn-compositor`
(`target/release/` with `--release`). The test client builds with gcc

- wayland-scanner (see the `compositor` CI job).
