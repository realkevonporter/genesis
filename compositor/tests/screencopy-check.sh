#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# screencopy-check.sh — the screencopy protocols check (Phase C1).
#
# Boots the nested compositor under a headless parent compositor and
# proves `wlr-screencopy` + `ext-image-copy-capture` with a real
# Wayland client (screencopy-client.c) against the M1 window's known
# scene (test-client.c: subsurface A red at (100,100), B blue at
# (600,100), the empty desktop's clear colour (13,13,20) at
# (1000,700)):
#
#   S1. wlr capture_output, whole output: the buffer is the output
#       size and the three pixels are right.
#   S2. wlr capture_output_region for subsurface A (1,41,400,300):
#       the buffer is 400x300 and every sampled pixel is red.
#   S3. wlr copy with a wrong-size buffer: the compositor raises the
#       InvalidBuffer protocol error (the client is disconnected).
#   S4. ext output source + session + frame + capture: the same
#       three pixels as S1.
#   S5. ext attach a wrong-size buffer, then capture: the frame
#       fails with buffer_constraints (reason 1), not a protocol
#       error.
#   S6. ext pointer cursor session: the capture session's buffer_size
#       is the cursor image size and the frame becomes ready with a
#       non-transparent pixel.
#   S7. sensitive refusal (a `sevyn-lock` layer mapped, the lock
#       screen's shape): a wlr copy fails and an ext capture fails
#       with unknown, and neither writes a pixel (the buffers stay
#       zeroed).
#
# What this check does NOT prove: the DRM path's pixels (no DRM
# device in CI — the DRM capture is wired through the same resolve
# path and the same shared implementation, and its pixels are proven
# downstream by the QMP screendump oracle in the SevynOS m13 check),
# and dmabuf capture (not advertised in C1 — shm only).
#
# The parent stack is the same as capture-check.sh: Xvfb -> headless
# Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/screencopy-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   SEVYN_SCREENSHOT_CLIENT_SRC path to screencopy-client.c
#                          (default: compositor/tests/screencopy-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   SCREENSHOT_TIMEOUT    seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
SCREENSHOT_CLIENT_SRC="${SEVYN_SCREENSHOT_CLIENT_SRC:-compositor/tests/screencopy-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${SCREENSHOT_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-screencopy-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/client.log"
SCREENSHOT_CLIENT_LOG="$WORK/screencopy-client.log"
# The test client hard-codes its log path (see test-client.c).
CLIENT_HARDCODED_LOG="/tmp/sevyn-m1-client.log"
# The --layer client hard-codes its own log path (see test-client.c).
LAYER_HARDCODED_LOG="/tmp/sevyn-layer-client.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "screencopy-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "screencopy-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "screencopy-check: FAIL: $*" >&2
    echo "screencopy-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "screencopy-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "screencopy-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "screencopy-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "screencopy-check: --- layer client log ---" >&2
    cat "$LAYER_HARDCODED_LOG" >&2 || true
    echo "screencopy-check: --- screencopy client log ---" >&2
    cat "$SCREENSHOT_CLIENT_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid "$WORK"/client.pid "$WORK"/layer-client.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    pkill -f "sevyn-test-clien[t]" 2>/dev/null || true
    pkill -f "sevyn-screencopy-clien[t]" 2>/dev/null || true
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

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"

# run_case <name>: run the screencopy client for one case and ledger it.
run_case() {
    local name="$1"
    rm -f "$SCREENSHOT_CLIENT_LOG"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-screencopy-client" "$name" \
        >"$SCREENSHOT_CLIENT_LOG" 2>&1
    local status=$?
    if [ "$status" -eq 0 ] && grep -q "SCREENCOPY $name PASS" "$SCREENSHOT_CLIENT_LOG"; then
        ledger_pass "$name"
    else
        ledger_fail "$name" "$(cat "$SCREENSHOT_CLIENT_LOG" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# --- Build the clients ------------------------------------------------------
# Protocol XMLs: xdg-shell + presentation-time from the installed
# wayland-protocols package (else the vendored crate copy), the
# wlr-screencopy XML from the wayland-protocols-wlr crate, and the
# ext-image-copy-capture / ext-image-capture-source XMLs from the
# installed package (else the vendored wayland-protocols crate).
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
PRESENTATION_XML="/usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml"
WLR_SCREENSHOT_XML=""
EXT_CAPTURE_XML="/usr/share/wayland-protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml"
EXT_SOURCE_XML="/usr/share/wayland-protocols/staging/ext-image-capture-source/ext-image-capture-source-v1.xml"
EXT_TOPLEVEL_LIST_XML="/usr/share/wayland-protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
    PRESENTATION_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/presentation-time/presentation-time.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_CAPTURE_XML" ]; then
    EXT_CAPTURE_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_SOURCE_XML" ]; then
    EXT_SOURCE_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-image-capture-source/ext-image-capture-source-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_TOPLEVEL_LIST_XML" ]; then
    EXT_TOPLEVEL_LIST_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml 2>/dev/null | head -1)"
fi
WLR_SCREENSHOT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-screencopy-unstable-v1.xml 2>/dev/null | head -1)"
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$PRESENTATION_XML" ] && [ -f "$PRESENTATION_XML" ] || fail "presentation-time.xml not found"
[ -n "$WLR_SCREENSHOT_XML" ] && [ -f "$WLR_SCREENSHOT_XML" ] || fail "wlr-screencopy-unstable-v1.xml not found"
[ -n "$EXT_CAPTURE_XML" ] && [ -f "$EXT_CAPTURE_XML" ] || fail "ext-image-copy-capture-v1.xml not found"
[ -n "$EXT_SOURCE_XML" ] && [ -f "$EXT_SOURCE_XML" ] || fail "ext-image-capture-source-v1.xml not found"
[ -n "$EXT_TOPLEVEL_LIST_XML" ] && [ -f "$EXT_TOPLEVEL_LIST_XML" ] || fail "ext-foreign-toplevel-list-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$PRESENTATION_XML" "$WORK/presentation-time-client-protocol.h" \
    || fail "wayland-scanner presentation client-header failed"
wayland-scanner private-code "$PRESENTATION_XML" "$WORK/presentation-time-protocol.c" \
    || fail "wayland-scanner presentation private-code failed"
wayland-scanner client-header "$WLR_SCREENSHOT_XML" "$WORK/wlr-screencopy-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner wlr-screencopy client-header failed"
wayland-scanner private-code "$WLR_SCREENSHOT_XML" "$WORK/wlr-screencopy-unstable-v1-protocol.c" \
    || fail "wayland-scanner wlr-screencopy private-code failed"
wayland-scanner client-header "$EXT_CAPTURE_XML" "$WORK/ext-image-copy-capture-v1-client-protocol.h" \
    || fail "wayland-scanner ext-image-copy-capture client-header failed"
wayland-scanner private-code "$EXT_CAPTURE_XML" "$WORK/ext-image-copy-capture-v1-protocol.c" \
    || fail "wayland-scanner ext-image-copy-capture private-code failed"
wayland-scanner client-header "$EXT_SOURCE_XML" "$WORK/ext-image-capture-source-v1-client-protocol.h" \
    || fail "wayland-scanner ext-image-capture-source client-header failed"
wayland-scanner private-code "$EXT_SOURCE_XML" "$WORK/ext-image-capture-source-v1-protocol.c" \
    || fail "wayland-scanner ext-image-capture-source private-code failed"
# The image-capture-source protocol references the foreign-toplevel
# list's handle (the toplevel source manager), so its generated code
# needs that protocol's interface symbol at link time.
wayland-scanner client-header "$EXT_TOPLEVEL_LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-client-protocol.h" \
    || fail "wayland-scanner ext-foreign-toplevel-list client-header failed"
wayland-scanner private-code "$EXT_TOPLEVEL_LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    || fail "wayland-scanner ext-foreign-toplevel-list private-code failed"
gcc -o "$WORK/sevyn-test-client" "$CLIENT_SRC" "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "test client build failed"
gcc -o "$WORK/sevyn-screencopy-client" "$SCREENSHOT_CLIENT_SRC" \
    "$WORK/wlr-screencopy-unstable-v1-protocol.c" \
    "$WORK/ext-image-copy-capture-v1-protocol.c" \
    "$WORK/ext-image-capture-source-v1-protocol.c" \
    "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "screencopy client build failed"

# The layer client (a second binary: the layer mode is compiled in
# only with -DHAVE_WLR_LAYER_SHELL). The wlr-layer-shell protocol
# ships in the wayland-protocols-wlr crate.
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

# --- The client -------------------------------------------------------------
# The M1 window (800x300 at the cascade origin (1,41)): subsurface A
# (left half) is solid 0xFF402020, B (right half) solid 0xFF202040.
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$CLIENT_LOG" 2>&1 &
echo $! >"$WORK/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface committed"
sleep 0.5

# --- S1–S6: the screencopy cases against the live scene ---------------------
run_case "wlr-output"
run_case "wlr-region"
run_case "wlr-bad-buffer"
run_case "ext-output"
run_case "ext-bad-buffer"
run_case "cursor-session"

# --- S7: sensitive refusal (a `sevyn-lock` layer mapped) -------------------
rm -f "$LAYER_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LAYER_NAMESPACE=sevyn-lock \
    "$WORK/sevyn-test-client-layer" --layer >"$WORK/layer-client.log" 2>&1 &
echo $! >"$WORK/layer-client.pid"
wait_for "$LAYER_HARDCODED_LOG" "LAYER CONFIGURE width=1280 height=800" "layer client configured fullscreen"
wait_for "$COMPOSITOR_LOG" "SEVYN LAYER SURFACE namespace=sevyn-lock layer=Background mapped=true" "sensitive layer mapped"
run_case "sensitive-wlr"
run_case "sensitive-ext"
# The layer client must be gone before the clean shutdown, or its
# refusal would mask nothing — but its presence is harmless here;
# kill it so the compositor's shutdown is clean.
kill "$(cat "$WORK/layer-client.pid")" 2>/dev/null || true
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/layer-client.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/layer-client.pid")" 2>/dev/null && fail "layer client did not exit"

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
grep -q "SEVYN SHUTDOWN clean" "$COMPOSITOR_LOG" || fail "missing SHUTDOWN clean marker"
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    fail "test client processes remain after compositor shutdown"
fi
if pgrep -f "sevyn-screencopy-clien[t]" >/dev/null 2>&1; then
    fail "screencopy client processes remain after compositor shutdown"
fi

echo "screencopy-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "screencopy-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "screencopy-check: PASS — screencopy proven (wlr output + region + bad-buffer protocol error, ext output + bad-buffer constraints, cursor session, sensitive refusal for wlr + ext)"
