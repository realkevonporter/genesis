#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# nested-check.sh — the Stage 2 nested-compositor check.
#
# Boots the nested compositor under a headless parent compositor and proves
# the Stage 2 milestones with a real Wayland client:
#
#   1. the compositor launches inside an existing Wayland session and
#      creates one nested output window (SEVYN READY);
#   2. a client connects and creates an XDG surface (M1CLIENT READY);
#   3. the compositor associates the surface with a Runtime session
#      (SESSION ASSOCIATED) and records its metadata (SURFACE METADATA);
#   4. the surface presents a buffer and a frame is presented
#      (SURFACE COMMITTED, FIRST FRAME PRESENTED);
#   5. pointer input reaches the surface actually under the pointer
#      (client PTR ENTER A/B) and a click + key reach the focused surface
#      (client PTR BUTTON / KEY, compositor POINTER BUTTON / KEY);
#   6. the Shell-side close works: a bridge `close` for the session makes
#      the client exit and the session is recorded stopped
#      (SESSION STOPPED reason=closed);
#   7. the compositor exits cleanly on SIGTERM (SHUTDOWN clean) with no
#      application processes left behind;
#   8. (window-raise fix) a fullscreen Background layer surface receives
#      pointer/keyboard input on layer-only regions (LAYER PTR ENTER /
#      BUTTON / KEY, compositor POINTER FOCUS / FOCUS KEYBOARD
#      surface=layer=...), takes keyboard focus on click without raising
#      anything, and never covers the toplevel above it (moving back
#      re-enters the toplevel).
#   9. (frame geometry, G1) the compositor frame hit-test + grabs: a
#      title-bar drag moves the window, left/top/corner drags resize
#      it (all via compositor configures), a title-bar double-click
#      is detected without a second move grab, a button-zone press
#      starts no grab, and no frame press reaches the client. (G5:
#      the startup CURSOR THEME marker, and one CURSOR SHAPE marker
#      per zone entry — the resize shape, from the theme when
#      Adwaita is installed, else from the fallback.)
#  10. (frame buttons, G3) the three frame buttons work via the
#      manager path — ▢ maximizes (and arms maximized underneath
#      fullscreen), minimize unmaps, close asks the client to close
#      — and a title-bar double-click toggles fullscreen; no button
#      or double-click press reaches the client. Restore/exit after
#      an action goes through the manager client: a maximized or
#      fullscreen window's frame sits above the output, so its
#      buttons cannot be clicked to restore it (see the manager
#      client build note above).
#
# What this check proves: function, not fps. The GF65 is the fps proof
# (COMPOSITOR_PLAN.md, "60 fps bar, GF65 is the proof"); QEMU and this
# headless check cannot prove it.
#
# The parent compositor is headless Weston (development infrastructure
# only — see the plan's "The decision"). Weston itself needs a display
# server, so it runs on its X11 backend under a virtual X server (Xvfb);
# input is injected into that X server with xdotool and flows
# X -> Weston -> winit -> Genesis -> client, which is exactly the path
# the milestones require.
#
# Usage:
#   compositor/tests/nested-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   NESTED_TIMEOUT        seconds per wait step (default: 30)
#
# Exit 0 when every milestone is proven, non-zero otherwise. All
# processes are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${NESTED_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-nested-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/client.log"
# The test client hard-codes its log path (see test-client.c).
CLIENT_HARDCODED_LOG="/tmp/sevyn-m1-client.log"
# The --layer client hard-codes its own log path (see test-client.c).
LAYER_HARDCODED_LOG="/tmp/sevyn-layer-client.log"

fail() {
    echo "nested-check: FAIL: $*" >&2
    echo "nested-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "nested-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "nested-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "nested-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "nested-check: --- layer client log ---" >&2
    cat "$LAYER_HARDCODED_LOG" >&2 || true
    echo "nested-check: --- frame client 2 log ---" >&2
    cat "$WORK/m1-client2.log" >&2 || true
    echo "nested-check: --- frame client 3 log ---" >&2
    cat "$WORK/m1-client3.log" >&2 || true
    echo "nested-check: --- manager client logs ---" >&2
    cat "$WORK"/manager-*.log >&2 || true
    exit 1
}

cleanup() {
    # Kill by pid file where we have one; pkill patterns are kept exact
    # so the cleanup never matches this script's own command line.
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid "$WORK"/client.pid "$WORK"/layer-client.pid "$WORK"/client2.pid "$WORK"/client3.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    # The client is started by path; match that exact path only.
    # (NB: pgrep/pkill -x cannot match it — "sevyn-test-client" is 17
    # chars, longer than the kernel's 15-char comm — so match the full
    # command line, with the bracket trick so pkill cannot match the
    # shell running this cleanup.)
    pkill -f "sevyn-test-clien[t]" 2>/dev/null || true
    sleep 1
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then
            kill -9 "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

# wait_for <file> <pattern> [description]: poll until the pattern appears.
wait_for() {
    local file="$1" pattern="$2" what="${3:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$file" ] && grep -q -- "$pattern" "$file"; then
            return 0
        fi
        sleep 0.2
    done
    fail "timed out waiting for $what (pattern: $pattern)"
}

assert_marker() {
    grep -q -- "$1" "$COMPOSITOR_LOG" || fail "missing compositor marker: $1"
}

# assert_cursor_shape <shape>: the compositor must have yielded a
# CURSOR SHAPE marker for <shape> (G5) — from the theme when Adwaita
# is installed on the runner, from the built-in fallback when it is
# not. Both are a pass; the marker (shape + source) is what is
# pinned, not the theme's presence.
assert_cursor_shape() {
    local shape="$1"
    grep -q "SEVYN CURSOR SHAPE shape=$shape source=theme" "$COMPOSITOR_LOG" \
        || grep -q "SEVYN CURSOR SHAPE shape=$shape source=fallback" "$COMPOSITOR_LOG" \
        || fail "zone entry did not yield CURSOR SHAPE shape=$shape (theme or fallback)"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v xdotool >/dev/null || fail "xdotool not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"

# --- Build the test client -----------------------------------------------
# xdg-shell.xml comes from the installed wayland-protocols package; fall
# back to the copy vendored in the wayland-protocols crate source (the
# sandbox/CI may not have the -dev package installed). The client also
# needs presentation-time.xml (Stage 3: it logs the `presented` event);
# same lookup for both.
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
PRESENTATION_XML="/usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
    PRESENTATION_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/presentation-time/presentation-time.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$PRESENTATION_XML" ] && [ -f "$PRESENTATION_XML" ] || fail "presentation-time.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner private-code failed"
wayland-scanner client-header "$PRESENTATION_XML" "$WORK/presentation-time-client-protocol.h" \
    || fail "wayland-scanner presentation client-header failed"
wayland-scanner private-code "$PRESENTATION_XML" "$WORK/presentation-time-protocol.c" \
    || fail "wayland-scanner presentation private-code failed"
gcc -o "$WORK/sevyn-test-client" "$CLIENT_SRC" "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "test client build failed"

# --- Build the layer client (window-raise fix) ------------------------------
# wlr-layer-shell-unstable-v1.xml ships in the wayland-protocols-wlr
# crate (the system wayland-protocols package does not carry wlr
# protocols); fall back to /usr/share if a future install does.
# A second binary keeps the plain build untouched: the layer mode is
# compiled in only with -DHAVE_WLR_LAYER_SHELL.
LAYER_SHELL_XML="/usr/share/wayland-protocols/unstable/wlr-layer-shell-unstable-v1.xml"
if [ ! -f "$LAYER_SHELL_XML" ]; then
    LAYER_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$LAYER_SHELL_XML" ] && [ -f "$LAYER_SHELL_XML" ] || fail "wlr-layer-shell-unstable-v1.xml not found"
wayland-scanner client-header "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner layer-shell client-header failed"
wayland-scanner private-code "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    || fail "wayland-scanner layer-shell private-code failed"
gcc -DHAVE_WLR_LAYER_SHELL -o "$WORK/sevyn-test-client-layer" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "layer test client build failed"

# --- Build the manager client (G3: frame-button restore/exit) -----------
# wlr-foreign-toplevel-management-unstable-v1.xml + ext-foreign-
# toplevel-list-v1.xml ship in the wayland-protocols-wlr /
# wayland-protocols crates (the system wayland-protocols package
# does not carry them). A third binary keeps the plain build
# untouched: the --manager mode is compiled in only with
# -DHAVE_WLR_FOREIGN_TOPLEVEL. The G3 frame tests use it to restore
# windows whose buttons are unreachable after the action: a
# maximized/fullscreen window's frame sits above the output (its
# title bar at y<0), so ▢-restore and double-click-exit cannot be
# clicked — the manager's unset_maximized / unset_fullscreen /
# unset_minimized are the restore path there (the same manager
# functions the buttons call).
MANAGER_XML="/usr/share/wayland-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml"
LIST_XML="/usr/share/wayland-protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml"
if [ ! -f "$MANAGER_XML" ]; then
    MANAGER_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$LIST_XML" ]; then
    LIST_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$MANAGER_XML" ] && [ -f "$MANAGER_XML" ] || fail "wlr-foreign-toplevel-management-unstable-v1.xml not found"
[ -n "$LIST_XML" ] && [ -f "$LIST_XML" ] || fail "ext-foreign-toplevel-list-v1.xml not found"
wayland-scanner client-header "$MANAGER_XML" "$WORK/wlr-foreign-toplevel-management-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner manager client-header failed"
wayland-scanner private-code "$MANAGER_XML" "$WORK/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    || fail "wayland-scanner manager private-code failed"
wayland-scanner client-header "$LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-client-protocol.h" \
    || fail "wayland-scanner list client-header failed"
wayland-scanner private-code "$LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    || fail "wayland-scanner list private-code failed"
gcc -DHAVE_WLR_FOREIGN_TOPLEVEL -o "$WORK/sevyn-test-client-manager" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    "$WORK/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "manager test client build failed"

# --- Parent stack: Xvfb -> Weston (headless, x11 backend) -----------------
export DISPLAY=":$DISPLAY_NUMBER"
export XDG_RUNTIME_DIR="$RUNTIME_DIR"
Xvfb ":$DISPLAY_NUMBER" -screen 0 1280x800x24 >"$XVFB_LOG" 2>&1 &
echo $! >"$WORK/xvfb.pid"
sleep 2
kill -0 "$(cat "$WORK/xvfb.pid")" 2>/dev/null || fail "Xvfb failed to start (see $XVFB_LOG)"

weston --backend=x11-backend.so --socket=wayland-1 --width=1280 --height=800 \
    >"$WESTON_LOG" 2>&1 &
echo $! >"$WORK/weston.pid"
# The socket is a file, so check for it directly.
deadline=$((SECONDS + TIMEOUT))
while [ ! -S "$RUNTIME_DIR/wayland-1" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
[ -S "$RUNTIME_DIR/wayland-1" ] || fail "weston socket never appeared (see $WESTON_LOG)"

# --- The nested compositor -------------------------------------------------
WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 \
    >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
echo $! >"$WORK/compositor.pid"
COMPOSITOR_PID="$(cat "$WORK/compositor.pid")"
wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=sevyn-nested-test" "compositor READY"
wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"

# --- Frame title text + app icon (D1(a)) ----------------------------------
# The compositor logs its bundled title font once at startup; the
# marker must name source=bundled — a missing font is a loud failure,
# never a silent blank title.
assert_marker "SEVYN FRAME TEXT font=DejaVuSans-Bold source=bundled"

# --- Cursor theme (G5) -------------------------------------------------------
# The compositor logs its cursor theme once at startup; the source is
# theme when Adwaita is installed on the runner, fallback when it is
# not — both are a pass, the marker is what is pinned.
assert_marker "SEVYN CURSOR THEME name="
grep -q "SEVYN CURSOR THEME .* source=theme" "$COMPOSITOR_LOG" \
    || grep -q "SEVYN CURSOR THEME .* source=fallback" "$COMPOSITOR_LOG" \
    || fail "CURSOR THEME marker names neither source=theme nor source=fallback"

# --- The client -------------------------------------------------------------
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$CLIENT_LOG" 2>&1 &
echo $! >"$WORK/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"

assert_marker "SEVYN CLIENT CONNECTED pid="
assert_marker "SEVYN SURFACE CREATED id=1 session=runtime:"
assert_marker "SEVYN SESSION ASSOCIATED session=runtime:"
# The metadata + committed markers lag the client's READY by a
# compositor dispatch + reconcile cycle — wait for them like the
# presentation feedback below, instead of grepping immediately
# (on a loaded runner the immediate grep loses the race).
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE METADATA id=1 app_id=sevyn.m1.test title=sevyn-m1-test" "surface 1 metadata"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface 1 commit"
assert_marker "SEVYN FOCUS KEYBOARD surface=1"
# Presentation-time feedback reaches the client (Stage 3): the client
# asked for feedback on its first commit and got a `presented` event.
# Wait for it like every other assertion in this script: on a loaded
# runner the feedback can arrive just past the immediate grep after
# READY (Weston/swap pacing + llvmpipe), which is a harness race,
# not a compositor failure — the feedback must still arrive.
wait_for "$CLIENT_HARDCODED_LOG" "PRESENTATION presented" "presentation-time feedback"

# --- Frame title + icon (D1(a)) -------------------------------------------
# Window 1's frame was rastered into the presented frame above: its
# title is "sevyn-m1-test" and there is no icon file in the nested
# environment, so the icon falls back to the monogram — the marker
# pins both the title flow and the explicit fallback.
assert_marker "SEVYN FRAME TITLE id=1 title=sevyn-m1-test icon=monogram"

# --- The layer client (window-raise fix) ------------------------------------
# A fullscreen Background layer surface behind the toplevel: the
# compositor must map it (LAYER SURFACE marker) without moving keyboard
# focus off the toplevel.
rm -f "$LAYER_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client-layer" --layer >"$WORK/layer-client.log" 2>&1 &
echo $! >"$WORK/layer-client.pid"
wait_for "$LAYER_HARDCODED_LOG" "LAYER CONFIGURE width=1280 height=800" "layer client configured fullscreen"
assert_marker "SEVYN LAYER SURFACE namespace=sevyn-test-layer layer=Background mapped=true"
assert_marker "SEVYN FOCUS KEYBOARD surface=1"

# --- Input: pointer sweep, click, key --------------------------------------
# Sweep the pointer across the output; the client must report entering one
# of its two subsurfaces (A left, B right) with surface-local coordinates.
# The nested window's position inside Weston is Weston's choice, so the
# sweep covers the whole output instead of assuming a position.
sweep_hit=""
deadline=$((SECONDS + TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ] && [ -z "$sweep_hit" ]; do
    for x in 100 300 500 700 900 1100; do
        for y in 100 300 500 700; do
            xdotool mousemove "$x" "$y"
            sleep 0.1
            if grep -q "PTR ENTER" "$CLIENT_HARDCODED_LOG"; then
                sweep_hit="$x,$y"
                break 2
            fi
        done
    done
done
[ -n "$sweep_hit" ] || fail "pointer sweep never entered a client surface"
echo "nested-check: pointer entered a surface at output $sweep_hit"
assert_marker "SEVYN POINTER FOCUS surface=1"

# Click where the pointer entered, then press a key: both must reach the
# focused surface (the toplevel — Genesis focuses toplevels, not leaf
# subsurfaces; Weston focuses the leaf, see README).
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
grep -q "PTR BUTTON .* button=272 state=pressed" "$CLIENT_HARDCODED_LOG" \
    || fail "client never saw the pointer button press"
grep -q "KEY .* key=30 state=pressed" "$CLIENT_HARDCODED_LOG" \
    || fail "client never saw the key press (key=30 is 'a' as sent by Weston)"
grep -q "KEY FOCUS window" "$CLIENT_HARDCODED_LOG" \
    || fail "client never got keyboard focus on its toplevel"
assert_marker "SEVYN POINTER BUTTON button=272 state=pressed surface=1"
assert_marker "SEVYN KEY .* focus=1"

# --- Layer-shell input routing (window-raise fix) ---------------------------
# Move the pointer to a region covered only by the layer surface (outside
# the M1 window): the layer client must report the enter, the M1 client
# must report a leave, and the compositor must report layer pointer focus.
# The first sweep already moved over layer-only regions, so count layer
# enters from here, not from zero.
layer_enters_before="$(grep -c "LAYER PTR ENTER" "$LAYER_HARDCODED_LOG" || true)"
layer_hit=""
deadline=$((SECONDS + TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ] && [ -z "$layer_hit" ]; do
    for x in 100 300 500 700 900 1100; do
        for y in 100 300 500 700; do
            xdotool mousemove "$x" "$y"
            sleep 0.1
            if [ "$(grep -c "LAYER PTR ENTER" "$LAYER_HARDCODED_LOG" || true)" -gt "$layer_enters_before" ]; then
                layer_hit="$x,$y"
                break 2
            fi
        done
    done
done
[ -n "$layer_hit" ] || fail "pointer sweep never entered the layer surface"
echo "nested-check: pointer entered the layer surface at output $layer_hit"
grep -q "PTR LEAVE" "$CLIENT_HARDCODED_LOG" \
    || fail "M1 client never saw a pointer leave when moving to the layer"
assert_marker "SEVYN POINTER FOCUS surface=layer=sevyn-test-layer"

# Click on the layer-only region, then press a key: both must reach the
# layer surface, and keyboard focus must move to it (a layer never
# raises — there is nothing above it to raise, and the M1 window must
# stay on top: moving back over it re-enters it below).
xdotool mousemove "${layer_hit%,*}" "${layer_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
grep -q "LAYER PTR BUTTON button=272 state=pressed" "$LAYER_HARDCODED_LOG" \
    || fail "layer client never saw the pointer button press"
grep -q "LAYER KEY FOCUS" "$LAYER_HARDCODED_LOG" \
    || fail "layer client never got keyboard focus"
grep -q "LAYER KEY key=30 state=pressed" "$LAYER_HARDCODED_LOG" \
    || fail "layer client never saw the key press (key=30 is 'a' as sent by Weston)"
assert_marker "SEVYN POINTER BUTTON button=272 state=pressed surface=layer=sevyn-test-layer"
assert_marker "SEVYN FOCUS KEYBOARD surface=layer=sevyn-test-layer"

# Move back over the M1 window: it must re-enter (the layer never
# covered it) and the layer must report the leave.
m1_enters_before="$(grep -c "PTR ENTER" "$CLIENT_HARDCODED_LOG" || true)"
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.5
[ "$(grep -c "PTR ENTER" "$CLIENT_HARDCODED_LOG" || true)" -gt "$m1_enters_before" ] \
    || fail "M1 client never re-entered after moving back from the layer"
grep -q "LAYER PTR LEAVE" "$LAYER_HARDCODED_LOG" \
    || fail "layer client never saw a pointer leave when moving back to the window"
assert_marker "SEVYN POINTER FOCUS surface=1"

# --- Frame geometry + hit-test + grabs (G1) ----------------------------------
# Weston decorates the nested window (~32px title bar) OR maximizes it
# under its top panel — the X->Genesis offset is 0 or 32 depending on
# the run, and the top strip of the X display (y < ~45) never reaches
# the nested compositor in the maximized case (measured: X y=40
# produces no event, X y=50 does; the decorated case eats only y<32).
# The frame tests therefore run against the THIRD cascaded window
# (id=3, client origin (96,96)): its whole frame sits at Genesis
# y >= 55, reachable in both Weston modes, and every drag endpoint
# stays at X y >= 62 (offset 0) / >= 94 (offset 32). The first
# window's title bar (Genesis y 0..41) is unreachable in the
# maximized mode, so it is never used here. The top-edge and top-left
# drags SHRINK (down/right) rather than grow: a grow would drive the
# pointer up into the eaten strip in the maximized mode. The shrink
# exercises the same ResizeGrab anchor code, and the origin
# assertion still catches the old geometry-loc anchor bug (it would
# land the window at (30,20) instead of (176,196)).
# Every frame target is computed from window 3's client origin in
# Genesis coords, re-derived before each test from a fresh POINTER
# FOCUS (Genesis coords of the X point) + client PTR ENTER
# (surface-local coords; subsurface B sits at +400x) after a neutral
# move. Frame rect = client rect expanded by (1, 41, 1, 1): title bar
# 40 + 1px top border, 1px sides/bottom. The M1 client ignores
# compositor resizes (it logs the configure size but keeps 800x300),
# so resizes are asserted on the configure the compositor sent, and
# the origin is re-derived after each drag.

# Two more M1 clients cascade to (48,48) and (96,96); window 3 is the
# frame-test target. Each gets its own log via SEVYN_CLIENT_LOG.
M1_LOG2="$WORK/m1-client2.log"
M1_LOG3="$WORK/m1-client3.log"
SEVYN_CLIENT_LOG="$M1_LOG2" WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$WORK/m1-client2.stdout.log" 2>&1 &
echo $! >"$WORK/client2.pid"
wait_for "$M1_LOG2" "M1CLIENT READY" "client 2 READY"
assert_marker "SEVYN SURFACE CREATED id=2 session=runtime:"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=2 size=800x300" "surface 2 commit"
# Window 3 runs under its own app_id so the manager client (which
# matches the FIRST toplevel with an app_id) can address it alone —
# windows 1 and 2 share sevyn.m1.test. Its frame color is unchanged
# (both ids fall back to the neutral frame color). G4: it also reads
# SEVYN_TEST_CLIENT_REMAP_TRIGGER — the harness arms the flag file
# to make this client destroy + recreate its toplevel in-process
# (the host remap simulation) and asserts the manager state survives.
SEVYN_CLIENT_APP_ID="sevyn.m1.frame" SEVYN_CLIENT_LOG="$M1_LOG3" SEVYN_TEST_CLIENT_REMAP_TRIGGER="$WORK/remap-trigger" WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$WORK/m1-client3.stdout.log" 2>&1 &
echo $! >"$WORK/client3.pid"
wait_for "$M1_LOG3" "M1CLIENT READY" "client 3 READY"
assert_marker "SEVYN SURFACE CREATED id=3 session=runtime:"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=3 size=800x300" "surface 3 commit"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE METADATA id=3 app_id=sevyn.m1.frame title=sevyn-m1-test" "surface 3 metadata"

frame_origin() {
    # frame_origin <log> <id> <x> <y>: <x>,<y> are X coords over the
    # target window's client surface (surface id <id>, log <log>).
    # Sets FRAME_OX/FRAME_OY (client origin, Genesis coords) and
    # OFF_X/OFF_Y (X minus Genesis pointer offset). The sweep point
    # must land in the target window's content in both Weston modes:
    # X (400,250) is Genesis (400,250) or (400,218), both inside
    # window 3's client through every test below, and window 3 is
    # topmost so it wins the hit.
    local log="$1" id="$2" cx="$3" cy="$4"
    local enters_before focus_before enters_now focus_now focus enter name lx ly gx gy
    enters_before="$(grep -c "PTR ENTER" "$log" || true)"
    focus_before="$(grep -c "SEVYN POINTER FOCUS surface=$id " "$COMPOSITOR_LOG" || true)"
    xdotool mousemove 1260 780
    sleep 0.3
    xdotool mousemove "$cx" "$cy"
    sleep 0.5
    enters_now="$(grep -c "PTR ENTER" "$log" || true)"
    focus_now="$(grep -c "SEVYN POINTER FOCUS surface=$id " "$COMPOSITOR_LOG" || true)"
    [ "$enters_now" -gt "$enters_before" ] \
        || fail "frame_origin: no fresh PTR ENTER at $cx,$cy in $log (window $id may not be where expected)"
    [ "$focus_now" -gt "$focus_before" ] \
        || fail "frame_origin: no fresh POINTER FOCUS surface=$id at $cx,$cy"
    focus="$(grep "SEVYN POINTER FOCUS surface=$id " "$COMPOSITOR_LOG" | tail -1)"
    enter="$(grep "PTR ENTER" "$log" | tail -1)"
    gx="$(echo "$focus" | grep -o "x=[-0-9]*" | cut -d= -f2)"
    gy="$(echo "$focus" | grep -o "y=[-0-9]*" | cut -d= -f2)"
    # PTR ENTER lines carry a "[ms] " prefix: "[1234] PTR ENTER A 100 200".
    name="$(echo "$enter" | awk '{print $4}')"
    lx="$(echo "$enter" | awk '{print $5}')"
    ly="$(echo "$enter" | awk '{print $6}')"
    [ "$name" = "B" ] && lx=$((lx + 400))
    FRAME_OX=$((gx - lx)); FRAME_OY=$((gy - ly))
    OFF_X=$((cx - gx)); OFF_Y=$((cy - gy))
    echo "nested-check: frame origin=($FRAME_OX,$FRAME_OY) offset=($OFF_X,$OFF_Y)"
}

# frame_drag <x1> <y1> <x2> <y2>: hold button 1 and move from (x1,y1)
# to (x2,y2) in X coords in 5 steps, then release.
frame_drag() {
    local x1="$1" y1="$2" x2="$3" y2="$4" i x y
    xdotool mousemove "$x1" "$y1"
    sleep 0.3
    xdotool mousedown 1
    sleep 0.2
    for i in 1 2 3 4 5; do
        x=$((x1 + (x2 - x1) * i / 5))
        y=$((y1 + (y2 - y1) * i / 5))
        xdotool mousemove "$x" "$y"
        sleep 0.15
    done
    xdotool mouseup 1
    sleep 0.5
}

# last_configure <log>: the last nonzero "M1CLIENT toplevel configure" size.
last_configure() {
    grep "M1CLIENT toplevel configure" "$1" | grep -v "size=0x0" | tail -1 \
        | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2
}

client_buttons() { grep -c "PTR BUTTON" "$1" || true; }

# manager_action <app_id> <action>: run the --manager client once
# against the nested compositor (it lists, acts, waits 1.5s, exits)
# and fail unless it finished. The log lands at
# $WORK/manager-<action>.log. The manager matches the FIRST toplevel
# with the app_id, so G3's target (window 3) runs under its own
# app_id (sevyn.m1.frame, set at spawn below).
manager_action() {
    local app_id="$1" action="$2"
    local log="$WORK/manager-$action.log"
    WAYLAND_DISPLAY=sevyn-nested-test SEVYN_MANAGER_LOG="$log" \
        SEVYN_MANAGER_TARGET_APP_ID="$app_id" SEVYN_MANAGER_ACTION="$action" \
        "$WORK/sevyn-test-client-manager" --manager >"$log.stdout" 2>&1
    grep -q "MANAGER DONE" "$log" \
        || fail "manager $action on $app_id never finished (see $log)"
}

# manager_list <app_id>: run the --manager client with no action
# (list only) and fail unless it finished. The log lands at
# $WORK/manager-list.log — the MANAGER TOPLEVEL lines there carry
# the state the manager client sees for each toplevel.
manager_list() {
    local app_id="$1"
    local log="$WORK/manager-list.log"
    WAYLAND_DISPLAY=sevyn-nested-test SEVYN_MANAGER_LOG="$log" \
        SEVYN_MANAGER_TARGET_APP_ID="$app_id" \
        "$WORK/sevyn-test-client-manager" --manager >"$log.stdout" 2>&1
    grep -q "MANAGER DONE" "$log" \
        || fail "manager list on $app_id never finished (see $log)"
}

# remap_window3: arm client 3's remap trigger and wait for the
# remap to land. CUR_ID is the surface id before the remap;
# NEW_ID is set to the new surface id afterwards. Asserts the
# session survived: the new SURFACE CREATED carries the same
# session as the old surface's, and the old manager entry closed.
# The new surface's content-size commit is asserted by the caller:
# a mapped restore commits it right away, but a minimized restore
# stays unmapped and `commit()` only runs `on_commit()` for mapped
# windows, so its geometry refreshes only once it is mapped again
# (the size self-heals on unminimize). The waits are
# count-based, not pattern-based: the markers already exist from
# any earlier remap, so a plain wait_for would pass instantly.
remap_window3() {
    local old_session new_session restores_before remaps_before
    old_session="$(grep -o "SURFACE CREATED id=$CUR_ID session=[^ ]*" "$COMPOSITOR_LOG" | head -1 | cut -d= -f3)"
    [ -n "$old_session" ] \
        || fail "could not read the session of surface $CUR_ID from the compositor log"
    restores_before="$(grep -c "MANAGER RESTORE id=" "$COMPOSITOR_LOG" || true)"
    remaps_before="$(grep -c "M1CLIENT REMAPPED" "$M1_LOG3" || true)"
    touch "$WORK/remap-trigger"
    deadline=$((SECONDS + TIMEOUT))
    while [ "$(grep -c "M1CLIENT REMAPPED" "$M1_LOG3" || true)" -le "$remaps_before" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    [ "$(grep -c "M1CLIENT REMAPPED" "$M1_LOG3" || true)" -gt "$remaps_before" ] \
        || fail "timed out waiting for client 3 remap"
    deadline=$((SECONDS + TIMEOUT))
    while [ "$(grep -c "MANAGER RESTORE id=" "$COMPOSITOR_LOG" || true)" -le "$restores_before" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    [ "$(grep -c "MANAGER RESTORE id=" "$COMPOSITOR_LOG" || true)" -gt "$restores_before" ] \
        || fail "timed out waiting for manager restore after remap"
    NEW_ID="$(grep "MANAGER RESTORE id=" "$COMPOSITOR_LOG" | tail -1 | grep -o "id=[0-9]*" | cut -d= -f2)"
    [ -n "$NEW_ID" ] && [ "$NEW_ID" != "$CUR_ID" ] \
        || fail "remap produced no new surface id (restore line: $(grep "MANAGER RESTORE id=" "$COMPOSITOR_LOG" | tail -1))"
    grep -q "MANAGER TOPLEVEL CLOSED id=$CUR_ID" "$COMPOSITOR_LOG" \
        || fail "old manager entry id=$CUR_ID never closed after remap"
    new_session="$(grep -o "SURFACE CREATED id=$NEW_ID session=[^ ]*" "$COMPOSITOR_LOG" | head -1 | cut -d= -f3)"
    [ "$new_session" = "$old_session" ] \
        || fail "remapped surface id=$NEW_ID has session $new_session, want $old_session (session did not survive remap)"
    echo "nested-check: remap — surface $CUR_ID -> $NEW_ID, session $old_session survived"
    CUR_ID="$NEW_ID"
}

# Derive the origin once: the third window must be at the cascade
# origin (96,96) — its frame sits at (95, 55).
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 96 ] && [ "$FRAME_OY" = 96 ] \
    || fail "third window client origin is ($FRAME_OX,$FRAME_OY), want (96,96) (frame at (95,55))"

# 1. Title-bar drag moves the window; the press never reaches the client.
TITLE_X=$((FRAME_OX + 400)); TITLE_Y=$((FRAME_OY - 21))
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
GRABS_BEFORE="$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)"
frame_drag $((TITLE_X + OFF_X)) $((TITLE_Y + OFF_Y)) $((TITLE_X + 100 + OFF_X)) $((TITLE_Y + 50 + OFF_Y))
grep -q "MOVE GRAB START" "$COMPOSITOR_LOG" || fail "title-bar press started no move grab"
[ "$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)" = "$((GRABS_BEFORE + 1))" ] \
    || fail "title-bar drag started more than one move grab"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "title-bar press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 196 ] && [ "$FRAME_OY" = 146 ] \
    || fail "window origin after title-bar drag is ($FRAME_OX,$FRAME_OY), want (196,146)"
echo "nested-check: frame move — title-bar drag moved the window (196,146), press never reached the client"

# 2. Left-edge drag resizes (width grows, origin moves left); the
# hover selects the EwResize shape. The left edge is one the host
# never had (right/bottom/bottom-right only).
LEFT_X=$((FRAME_OX + 3)); LEFT_Y=$((FRAME_OY + 150))
xdotool mousemove $((LEFT_X + OFF_X)) $((LEFT_Y + OFF_Y))
sleep 0.3
grep -q "FRAME CURSOR shape=EwResize" "$COMPOSITOR_LOG" \
    || fail "left edge hover did not select EwResize"
# G5: entering the zone also yields the CURSOR SHAPE marker — the
# focus loss fires cursor_image(Named(Default)) with the zone's
# shape already selected, so the effective shape is the resize
# arrow, from the theme when Adwaita is installed, else fallback.
assert_cursor_shape "EwResize"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
frame_drag $((LEFT_X + OFF_X)) $((LEFT_Y + OFF_Y)) $((LEFT_X - 50 + OFF_X)) $((LEFT_Y + OFF_Y))
grep -q "RESIZE GRAB START .* edges=Left" "$COMPOSITOR_LOG" \
    || fail "left-edge press started no Left resize grab"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "850x300" ] \
    || fail "left-edge drag configured $CONFIGURED, want 850x300"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "left-edge press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 146 ] && [ "$FRAME_OY" = 146 ] \
    || fail "window origin after left-edge resize is ($FRAME_OX,$FRAME_OY), want (146,146)"
echo "nested-check: frame resize — left edge grew the window to 850x300, origin (146,146)"

# 3. Top-edge drag SHRINKS the window (height 300 -> 270, origin
# moves down): the drag starts at frame-local y=7 (the bottom of the
# 8px top-edge zone) and moves down 30. This still catches the old
# ResizeGrab origin bug — anchoring on the window-local geometry
# loc would land the window at y=30 instead of y=176.
# The configure reads 800x270, not 850x270: the M1 client ignores
# resizes, so this grab anchors its size on the last COMMITTED
# 800x300 (standard Smithay semantics — the window size follows the
# client's commits, not the pending configure). A real client acks
# and commits the 850x300, and the next grab would start from 850.
# The height and the origin are the assertions that matter here.
TOP_X=$((FRAME_OX + 400)); TOP_Y=$((FRAME_OY - 34))
xdotool mousemove $((TOP_X + OFF_X)) $((TOP_Y + OFF_Y))
sleep 0.3
grep -q "FRAME CURSOR shape=NsResize" "$COMPOSITOR_LOG" \
    || fail "top edge hover did not select NsResize"
assert_cursor_shape "NsResize"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
frame_drag $((TOP_X + OFF_X)) $((TOP_Y + OFF_Y)) $((TOP_X + OFF_X)) $((TOP_Y + 30 + OFF_Y))
grep -q "RESIZE GRAB START .* edges=Top" "$COMPOSITOR_LOG" \
    || fail "top-edge press started no Top resize grab"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x270" ] \
    || fail "top-edge drag configured $CONFIGURED, want 800x270"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "top-edge press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 146 ] && [ "$FRAME_OY" = 176 ] \
    || fail "window origin after top-edge resize is ($FRAME_OX,$FRAME_OY), want (146,176)"
echo "nested-check: frame resize — top edge shrank the window to 800x270, origin (146,176)"

# 4. Top-left corner drag shrinks both axes (770x280 from the
# committed 800x300, origin (176,196)); the hover selects
# NwseResize. Same committed-size anchoring as test 3 (see above).
CORNER_X=$((FRAME_OX + 3)); CORNER_Y=$((FRAME_OY - 34))
xdotool mousemove $((CORNER_X + OFF_X)) $((CORNER_Y + OFF_Y))
sleep 0.3
grep -q "FRAME CURSOR shape=NwseResize" "$COMPOSITOR_LOG" \
    || fail "top-left corner hover did not select NwseResize"
assert_cursor_shape "NwseResize"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
frame_drag $((CORNER_X + OFF_X)) $((CORNER_Y + OFF_Y)) $((CORNER_X + 30 + OFF_X)) $((CORNER_Y + 20 + OFF_Y))
grep -q "RESIZE GRAB START .* edges=TopLeft" "$COMPOSITOR_LOG" \
    || fail "top-left press started no TopLeft resize grab"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "770x280" ] \
    || fail "top-left drag configured $CONFIGURED, want 770x280"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "top-left press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after top-left resize is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: frame resize — top-left corner shrank the window to 770x280, origin (176,196)"

# 5. (G3) The ▢ button maximizes via the manager path; the press
# never reaches the client and starts no grab. The button centre is
# frame-local (747,21): the maximize rect is (733,7,28,28) in an
# 802-wide frame (see frame.rs `button_rects`).
# (G4) The maximized configure carries the CONTENT size: the work
# area minus the frame insets (1280x800 - (2,42) = 1278x758 — the
# nested check has no exclusive zone, so the work area IS the
# output). The frame lands at the work-area origin (0,0), so the
# client origin is (1,41). Restore goes through the manager client:
# after maximizing, the frame sits above the output (title bar y<0),
# so the ▢ button cannot be clicked to restore — the manager's
# unset_maximized is the restore path there (the same manager
# function ▢ calls) — and the restore configure carries the saved
# content size (800x300), not a sizeless configure.
MAX_X=$((FRAME_OX + 747)); MAX_Y=$((FRAME_OY - 21))
GRABS_BEFORE="$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)"
RGRABS_BEFORE="$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
xdotool mousemove $((MAX_X + OFF_X)) $((MAX_Y + OFF_Y))
sleep 0.3
xdotool click 1
sleep 0.5
grep -q "MANAGER MAXIMIZE id=3 maximized=true" "$COMPOSITOR_LOG" \
    || fail "▢ press did not maximize (no MANAGER MAXIMIZE maximized=true)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1278x758" ] \
    || fail "▢ maximize configured $CONFIGURED, want 1278x758 (work area minus frame insets)"
[ "$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)" = "$GRABS_BEFORE" ] \
    || fail "▢ press started a move grab"
[ "$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)" = "$RGRABS_BEFORE" ] \
    || fail "▢ press started a resize grab"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "▢ press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 1 ] && [ "$FRAME_OY" = 41 ] \
    || fail "window origin after ▢ maximize is ($FRAME_OX,$FRAME_OY), want (1,41) (frame at (0,0))"
echo "nested-check: frame button — ▢ maximized the window, frame (0,0) at 1278x758 content, press never reached the client"
manager_action "sevyn.m1.frame" "unmaximize"
grep -q "MANAGER MAXIMIZE id=3 maximized=false" "$COMPOSITOR_LOG" \
    || fail "manager unmaximize did not restore (no MANAGER MAXIMIZE maximized=false)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x300" ] \
    || fail "manager unmaximize configured $CONFIGURED, want 800x300 (saved content size)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after manager unmaximize is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: frame button — manager unmaximize restored the window (176,196) at 800x300"

# 6. (G3) The minimize button unmaps the window via the manager
# path; the press never reaches the client and starts no grab. The
# button centre is frame-local (719,21): the minimize rect is
# (705,7,28,28). While minimized the pointer over the old window
# hits window 2 (client at (48,48)) instead — the positive proof
# the window is unmapped. Restore goes through the manager client
# (a minimized window has no buttons to click).
MIN_X=$((FRAME_OX + 718)); MIN_Y=$((FRAME_OY - 21))
GRABS_BEFORE="$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)"
RGRABS_BEFORE="$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
xdotool mousemove $((MIN_X + OFF_X)) $((MIN_Y + OFF_Y))
sleep 0.3
xdotool click 1
sleep 0.5
grep -q "MANAGER MINIMIZE id=3 minimized=true" "$COMPOSITOR_LOG" \
    || fail "minimize press did not minimize (no MANAGER MINIMIZE minimized=true)"
[ "$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)" = "$GRABS_BEFORE" ] \
    || fail "minimize press started a move grab"
[ "$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)" = "$RGRABS_BEFORE" ] \
    || fail "minimize press started a resize grab"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "minimize press reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG2" 2 400 250
[ "$FRAME_OX" = 48 ] && [ "$FRAME_OY" = 48 ] \
    || fail "pointer over the minimized window did not hit window 2 at (48,48), got ($FRAME_OX,$FRAME_OY)"
echo "nested-check: frame button — minimize unmapped the window (window 2 now hit at (48,48)), press never reached the client"
manager_action "sevyn.m1.frame" "unminimize"
grep -q "MANAGER MINIMIZE id=3 minimized=false" "$COMPOSITOR_LOG" \
    || fail "manager unminimize did not restore (no MANAGER MINIMIZE minimized=false)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after manager unminimize is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: frame button — manager unminimize restored the window (176,196)"

# 7. (G3) Title-bar double-click toggles fullscreen (the #219 swap,
# now compositor-side): the first press starts the move grab, the
# second — within 500ms — toggles fullscreen instead of starting a
# second grab, and neither press reaches the client. The window
# lands at (0,0) with the output-size configure (1280x800).
# Exit goes through the manager client: in fullscreen the frame
# sits above the output (title bar y<0), so there is no title bar
# to double-click — the double-click OFF direction is the same
# toggle code (it reads the Fullscreen bit) and is proven
# end-to-end by the SevynOS genesis-check §1i matrix, where the
# host title bar stays on screen in fullscreen.
# (G4) Fullscreen configures the full output size (1280x800) with
# NO frame — fullscreen is a mode, not a maximize — and the
# unfullscreen configure restores the saved content size (800x300).
TITLE_X=$((FRAME_OX + 400)); TITLE_Y=$((FRAME_OY - 21))
GRABS_BEFORE="$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
xdotool mousemove $((TITLE_X + OFF_X)) $((TITLE_Y + OFF_Y))
sleep 0.3
xdotool click 1
sleep 0.15
xdotool click 1
sleep 0.5
grep -q "FRAME DOUBLE CLICK id=3" "$COMPOSITOR_LOG" \
    || fail "title-bar double-click was not detected"
grep -q "MANAGER FULLSCREEN id=3 fullscreen=true" "$COMPOSITOR_LOG" \
    || fail "double-click did not toggle fullscreen (no MANAGER FULLSCREEN fullscreen=true)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1280x800" ] \
    || fail "double-click fullscreen configured $CONFIGURED, want 1280x800"
[ "$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)" = "$((GRABS_BEFORE + 1))" ] \
    || fail "double-click started a second move grab (want exactly one, from the first press)"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "double-click presses reached the client (PTR BUTTON count changed)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 0 ] && [ "$FRAME_OY" = 0 ] \
    || fail "window origin after double-click fullscreen is ($FRAME_OX,$FRAME_OY), want (0,0)"
echo "nested-check: frame double-click — toggled fullscreen (0,0) at 1280x800, no second move grab, presses never reached the client"
manager_action "sevyn.m1.frame" "unfullscreen"
grep -q "MANAGER FULLSCREEN id=3 fullscreen=false" "$COMPOSITOR_LOG" \
    || fail "manager unfullscreen did not restore (no MANAGER FULLSCREEN fullscreen=false)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x300" ] \
    || fail "manager unfullscreen configured $CONFIGURED, want 800x300 (saved content size)"
frame_origin "$M1_LOG3" 3 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after manager unfullscreen is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: frame double-click — manager unfullscreen restored the window (176,196) at 800x300"

# 8. (G4) Maximized state survives a host remap: the client
# destroys its toplevel and recreates it in-process (same pid, so
# the same session), and the compositor restores maximized onto the
# new surface — the configure carries the maximized content size
# again and the frame lands at the work-area origin. The manager
# list proves the manager client sees the restored state too.
# Unmaximize then restores the saved content size + location,
# proving the retained saved size/location also survived.
CUR_ID=3
manager_action "sevyn.m1.frame" "maximize"
grep -q "MANAGER MAXIMIZE id=$CUR_ID maximized=true" "$COMPOSITOR_LOG" \
    || fail "manager maximize did not maximize (no MANAGER MAXIMIZE id=$CUR_ID maximized=true)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1278x758" ] \
    || fail "manager maximize configured $CONFIGURED, want 1278x758"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 1 ] && [ "$FRAME_OY" = 41 ] \
    || fail "window origin after manager maximize is ($FRAME_OX,$FRAME_OY), want (1,41)"
remap_window3
grep -q "MANAGER RESTORE id=$CUR_ID maximized=true fullscreen=false minimized=false" "$COMPOSITOR_LOG" \
    || fail "remap did not restore maximized (no MANAGER RESTORE id=$CUR_ID maximized=true fullscreen=false minimized=false)"
wait_for "$COMPOSITOR_LOG" "SURFACE COMMITTED id=$CUR_ID size=800x300" "remapped maximized surface commit"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1278x758" ] \
    || fail "remapped maximized window configured $CONFIGURED, want 1278x758"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 1 ] && [ "$FRAME_OY" = 41 ] \
    || fail "window origin after maximized remap is ($FRAME_OX,$FRAME_OY), want (1,41)"
manager_list "sevyn.m1.frame"
grep -q "MANAGER TOPLEVEL app_id=sevyn.m1.frame title=sevyn-m1-test state=maximized,activated" "$WORK/manager-list.log" \
    || fail "manager list after maximized remap shows no maximized state (see $WORK/manager-list.log)"
manager_action "sevyn.m1.frame" "unmaximize"
grep -q "MANAGER MAXIMIZE id=$CUR_ID maximized=false" "$COMPOSITOR_LOG" \
    || fail "manager unmaximize after remap did not restore (no MANAGER MAXIMIZE id=$CUR_ID maximized=false)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x300" ] \
    || fail "unmaximize after remap configured $CONFIGURED, want 800x300 (saved content size)"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after unmaximize post-remap is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: G4 remap — maximized state survived remap (surface $CUR_ID), unmaximize restored (176,196) at 800x300"

# 9. (G4) Fullscreen state survives a host remap: same shape as
# test 8, but the restored configure is the full output size
# (1280x800 — fullscreen has no frame) at (0,0), and unfullscreen
# restores the saved content size + location.
manager_action "sevyn.m1.frame" "fullscreen"
grep -q "MANAGER FULLSCREEN id=$CUR_ID fullscreen=true" "$COMPOSITOR_LOG" \
    || fail "manager fullscreen did not fullscreen (no MANAGER FULLSCREEN id=$CUR_ID fullscreen=true)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1280x800" ] \
    || fail "manager fullscreen configured $CONFIGURED, want 1280x800"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 0 ] && [ "$FRAME_OY" = 0 ] \
    || fail "window origin after manager fullscreen is ($FRAME_OX,$FRAME_OY), want (0,0)"
remap_window3
grep -q "MANAGER RESTORE id=$CUR_ID maximized=false fullscreen=true minimized=false" "$COMPOSITOR_LOG" \
    || fail "remap did not restore fullscreen (no MANAGER RESTORE id=$CUR_ID maximized=false fullscreen=true minimized=false)"
wait_for "$COMPOSITOR_LOG" "SURFACE COMMITTED id=$CUR_ID size=800x300" "remapped fullscreen surface commit"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "1280x800" ] \
    || fail "remapped fullscreen window configured $CONFIGURED, want 1280x800"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 0 ] && [ "$FRAME_OY" = 0 ] \
    || fail "window origin after fullscreen remap is ($FRAME_OX,$FRAME_OY), want (0,0)"
manager_list "sevyn.m1.frame"
grep -q "MANAGER TOPLEVEL app_id=sevyn.m1.frame title=sevyn-m1-test state=activated,fullscreen" "$WORK/manager-list.log" \
    || fail "manager list after fullscreen remap shows no fullscreen state (see $WORK/manager-list.log)"
manager_action "sevyn.m1.frame" "unfullscreen"
grep -q "MANAGER FULLSCREEN id=$CUR_ID fullscreen=false" "$COMPOSITOR_LOG" \
    || fail "manager unfullscreen after remap did not restore (no MANAGER FULLSCREEN id=$CUR_ID fullscreen=false)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x300" ] \
    || fail "unfullscreen after remap configured $CONFIGURED, want 800x300 (saved content size)"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after unfullscreen post-remap is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: G4 remap — fullscreen state survived remap (surface $CUR_ID), unfullscreen restored (176,196) at 800x300"

# 10. (G4) Minimized state survives a host remap: the remapped
# surface is announced minimized and stays unmapped — the pointer
# over its old location hits window 2 — and unminimize restores it
# at its saved location.
manager_action "sevyn.m1.frame" "minimize"
grep -q "MANAGER MINIMIZE id=$CUR_ID minimized=true" "$COMPOSITOR_LOG" \
    || fail "manager minimize did not minimize (no MANAGER MINIMIZE id=$CUR_ID minimized=true)"
frame_origin "$M1_LOG2" 2 400 250
[ "$FRAME_OX" = 48 ] && [ "$FRAME_OY" = 48 ] \
    || fail "pointer over the minimized window did not hit window 2 at (48,48), got ($FRAME_OX,$FRAME_OY)"
remap_window3
grep -q "MANAGER RESTORE id=$CUR_ID maximized=false fullscreen=false minimized=true" "$COMPOSITOR_LOG" \
    || fail "remap did not restore minimized (no MANAGER RESTORE id=$CUR_ID maximized=false fullscreen=false minimized=true)"
manager_list "sevyn.m1.frame"
grep -q "MANAGER TOPLEVEL app_id=sevyn.m1.frame title=sevyn-m1-test state=minimized" "$WORK/manager-list.log" \
    || fail "manager list after minimized remap shows no minimized state (see $WORK/manager-list.log)"
frame_origin "$M1_LOG2" 2 400 250
[ "$FRAME_OX" = 48 ] && [ "$FRAME_OY" = 48 ] \
    || fail "remapped minimized window is mapped (pointer hit window 3, not window 2 at (48,48))"
manager_action "sevyn.m1.frame" "unminimize"
grep -q "MANAGER MINIMIZE id=$CUR_ID minimized=false" "$COMPOSITOR_LOG" \
    || fail "manager unminimize after remap did not restore (no MANAGER MINIMIZE id=$CUR_ID minimized=false)"
# The minimized restore stayed unmapped, so its geometry only
# refreshed once mapped again: the unminimize configure makes the
# client commit, and only then does the new surface's content size
# land in the log.
wait_for "$COMPOSITOR_LOG" "SURFACE COMMITTED id=$CUR_ID size=800x300" "remapped minimized surface commit after unminimize"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after unminimize post-remap is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: G4 remap — minimized state survived remap (surface $CUR_ID), unminimize restored (176,196)"

# 11. (G4) Unmaximizing a minimized window retargets its restore
# location: maximize, minimize, unmaximize while minimized, then
# unminimize — the window must land at its pre-maximize location
# (176,196), not the expanded position it was minimized from.
manager_action "sevyn.m1.frame" "maximize"
grep -q "MANAGER MAXIMIZE id=$CUR_ID maximized=true" "$COMPOSITOR_LOG" \
    || fail "manager maximize did not maximize (no MANAGER MAXIMIZE id=$CUR_ID maximized=true)"
manager_action "sevyn.m1.frame" "minimize"
grep -q "MANAGER MINIMIZE id=$CUR_ID minimized=true" "$COMPOSITOR_LOG" \
    || fail "manager minimize did not minimize (no MANAGER MINIMIZE id=$CUR_ID minimized=true)"
manager_action "sevyn.m1.frame" "unmaximize"
grep -q "MANAGER MAXIMIZE id=$CUR_ID maximized=false" "$COMPOSITOR_LOG" \
    || fail "manager unmaximize while minimized did not unmaximize (no MANAGER MAXIMIZE id=$CUR_ID maximized=false)"
manager_action "sevyn.m1.frame" "unminimize"
grep -q "MANAGER MINIMIZE id=$CUR_ID minimized=false" "$COMPOSITOR_LOG" \
    || fail "manager unminimize did not restore (no MANAGER MINIMIZE id=$CUR_ID minimized=false)"
CONFIGURED="$(last_configure "$M1_LOG3")"
[ "$CONFIGURED" = "800x300" ] \
    || fail "unminimize after unmaximize-while-minimized configured $CONFIGURED, want 800x300"
frame_origin "$M1_LOG3" "$CUR_ID" 400 250
[ "$FRAME_OX" = 176 ] && [ "$FRAME_OY" = 196 ] \
    || fail "window origin after unmaximize-while-minimized is ($FRAME_OX,$FRAME_OY), want (176,196)"
echo "nested-check: G4 — unmaximize while minimized retargeted the restore to (176,196) at 800x300"

# 12. (G3) The close button asks the client to close via the manager
# path (xdg_toplevel_close); the press never reaches the client as
# input and starts no grab. The button centre is frame-local
# (775,21): the close rect is (761,7,28,28). This is last: the
# window is gone afterwards.
CLOSE_X=$((FRAME_OX + 774)); CLOSE_Y=$((FRAME_OY - 21))
GRABS_BEFORE="$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)"
RGRABS_BEFORE="$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)"
BUTTONS_BEFORE="$(client_buttons "$M1_LOG3")"
xdotool mousemove $((CLOSE_X + OFF_X)) $((CLOSE_Y + OFF_Y))
sleep 0.3
xdotool click 1
sleep 0.5
grep -q "MANAGER CLOSE id=$CUR_ID ok=true" "$COMPOSITOR_LOG" \
    || fail "close press did not close (no MANAGER CLOSE id=$CUR_ID ok=true)"
[ "$(grep -c "MOVE GRAB START" "$COMPOSITOR_LOG" || true)" = "$GRABS_BEFORE" ] \
    || fail "close press started a move grab"
[ "$(grep -c "RESIZE GRAB START" "$COMPOSITOR_LOG" || true)" = "$RGRABS_BEFORE" ] \
    || fail "close press started a resize grab"
[ "$(client_buttons "$M1_LOG3")" = "$BUTTONS_BEFORE" ] \
    || fail "close press reached the client (PTR BUTTON count changed)"
wait_for "$M1_LOG3" "M1CLIENT toplevel close requested" "client 3 close request"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/client3.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/client3.pid")" 2>/dev/null && fail "client 3 did not exit after close-button press"
echo "nested-check: PASS — frame hit-test + grabs proven (move, left/top/corner resize, double-click fullscreen, button swallow, cursor shapes) and frame buttons proven (▢ maximize, minimize, double-click fullscreen, close — no button press reached the client) and G4 manager sizes + remap proven (maximized 1278x758 content with frame at (0,0), fullscreen 1280x800 frameless, restores at 800x300, maximized/fullscreen/minimized survive remap)"

# The frame target windows are done; remove them so the bridge-close
# and shutdown sections see only the first window, as before.
kill "$(cat "$WORK/client2.pid")" "$(cat "$WORK/client3.pid")" 2>/dev/null || true
sleep 1


# --- Close from the Shell side, via the bridge ------------------------------
SESSION="$(grep -o "SESSION ASSOCIATED session=[^ ]*" "$COMPOSITOR_LOG" | head -1 | cut -d= -f2)"
[ -n "$SESSION" ] || fail "could not read the session id from the compositor log"
BRIDGE_RESPONSE="$(python3 - "$RUNTIME_DIR/sevyn-compositor.sock" "$SESSION" <<'PYEOF'
import json, socket, sys
path, session = sys.argv[1], sys.argv[2]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(5)
sock.connect(path)
sock.sendall(json.dumps({"v": 1, "op": "close", "session": session}).encode() + b"\n")
print(sock.recv(4096).decode().strip())
PYEOF
)"
echo "$BRIDGE_RESPONSE" | grep -q '"ok":true' \
    || fail "bridge close failed: $BRIDGE_RESPONSE"

deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/client.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/client.pid")" 2>/dev/null && fail "client did not exit after bridge close"
wait_for "$COMPOSITOR_LOG" "SEVYN SESSION STOPPED session=$SESSION surface=1 reason=closed" \
    "SESSION STOPPED (closed)"
wait_for "$COMPOSITOR_LOG" "SEVYN CLIENT DISCONNECTED pid=" "client disconnect"

# --- Clean shutdown, no orphans ---------------------------------------------
kill -TERM "$COMPOSITOR_PID"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$COMPOSITOR_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$COMPOSITOR_PID" 2>/dev/null && fail "compositor did not exit on SIGTERM"
wait "$COMPOSITOR_PID"
COMPOSITOR_STATUS=$?
[ "$COMPOSITOR_STATUS" -eq 0 ] || fail "compositor exited with status $COMPOSITOR_STATUS, not 0"
assert_marker "SEVYN SHUTDOWN clean"
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    fail "test client processes remain after compositor shutdown"
fi
if pgrep -f "sevyn-compositor --socket sevyn-nested-test" >/dev/null 2>&1; then
    fail "compositor processes remain after shutdown"
fi

echo "nested-check: PASS — all Stage 2 milestones proven"
echo "nested-check: output created, surface accepted + associated, input routed, close + clean shutdown, no orphans"
echo "nested-check: PASS — layer-shell input routing proven (layer enter/click/key/focus, toplevel re-enter)"

# --- Stage 4 adoption (adoption-check.sh, nested backend) -------------------
# The Stage 4 harness boots its own parent stack (Xvfb :99 + Weston +
# nested compositor) and proves the adoption milestones. It fails on a
# Stage 3 tree by design (no adopt op yet) — see adoption-check.sh.
compositor/tests/adoption-check.sh || fail "adoption check (nested) failed"
echo "nested-check: PASS — Stage 4 adoption milestones proven (nested)"
