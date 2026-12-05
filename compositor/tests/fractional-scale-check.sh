#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# fractional-scale-check.sh — the fractional-scale check (Phase C3).
#
# Boots the nested compositor under a headless parent compositor and
# proves `wp-fractional-scale-v1` with a real Wayland client
# (fractional-scale-client.c) against the nested backend's single
# output (1280x800, SEVYN-1):
#
#   1. advertise      the manager is advertised; a mapped xdg
#                     toplevel's fractional-scale object gets
#                     preferred_scale 120 (scale 1.0), and the
#                     wl_output scale event is 1.
#   2. scale-1-5      set_scale(1.5) via wlr-output-management +
#                     apply: succeeded, then preferred_scale 180,
#                     the wl_output scale event is 2 (the ceiling),
#                     and the xdg-output logical size is 853x533.
#   3. scale-1-25     set_scale(1.25) + apply: succeeded, then
#                     preferred_scale 150, wl_output scale 2, and
#                     the xdg-output logical size is 1024x640.
#   4. scale-back-1   set_scale(1.0) + apply: succeeded, then
#                     preferred_scale 120, wl_output scale 1, and
#                     the xdg-output logical size is 1280x800.
#   5. second-surface set_scale(1.5) + apply, then a second mapped
#                     toplevel gets preferred_scale 180 at once:
#                     the compositor resolves a fresh surface's
#                     output when the object is created, it does
#                     not wait for a scale change.
#
# The cases run in order against one compositor instance, so later
# cases build on the state earlier ones applied.
#
# What this check does NOT prove: the actual scaled rendering on a
# real display (no DRM device in CI — the nested backend proves the
# protocol dispatch, the preferred-scale reporting, and the
# output-state plumbing; the DRM modeset path and the on-screen
# sharpness of a 1.5x framebuffer are exercised only on hardware,
# GF65 + a real display).
#
# The parent stack is the same as output-management-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/fractional-scale-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_FRACTIONAL_SCALE_CLIENT_SRC path to fractional-scale-client.c
#                          (default: compositor/tests/fractional-scale-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   FRACTIONAL_SCALE_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_FRACTIONAL_SCALE_CLIENT_SRC:-compositor/tests/fractional-scale-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${FRACTIONAL_SCALE_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-fractional-scale-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/fractional-scale-client.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "fractional-scale-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "fractional-scale-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "fractional-scale-check: FAIL: $*" >&2
    echo "fractional-scale-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "fractional-scale-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "fractional-scale-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "fractional-scale-check: --- client log ---" >&2
    cat "$CLIENT_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    pkill -f "sevyn-fractional-scale-clien[t]" 2>/dev/null || true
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

# run_case <name>: run the fractional-scale client for one case and ledger it.
run_case() {
    local name="$1"
    rm -f "$CLIENT_LOG"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-fractional-scale-client" "$name" \
        >"$CLIENT_LOG" 2>&1
    local status=$?
    if [ "$status" -eq 0 ] && grep -q "FRACTIONAL-SCALE $name PASS" "$CLIENT_LOG"; then
        ledger_pass "$name"
    else
        ledger_fail "$name" "$(cat "$CLIENT_LOG" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# --- Build the client -------------------------------------------------------
# Protocol XMLs: xdg-shell + xdg-output + fractional-scale from the
# installed wayland-protocols package (else the vendored crate copy),
# and wlr-output-management from the wayland-protocols-wlr crate.
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
XDG_OUTPUT_XML="/usr/share/wayland-protocols/unstable/xdg-output/xdg-output-unstable-v1.xml"
FRACTIONAL_SCALE_XML="/usr/share/wayland-protocols/staging/fractional-scale/fractional-scale-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$XDG_OUTPUT_XML" ]; then
    XDG_OUTPUT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/xdg-output/xdg-output-unstable-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$FRACTIONAL_SCALE_XML" ]; then
    FRACTIONAL_SCALE_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/fractional-scale/fractional-scale-v1.xml 2>/dev/null | head -1)"
fi
OUTPUT_MANAGEMENT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-output-management-unstable-v1.xml 2>/dev/null | head -1)"
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$XDG_OUTPUT_XML" ] && [ -f "$XDG_OUTPUT_XML" ] || fail "xdg-output-unstable-v1.xml not found"
[ -n "$FRACTIONAL_SCALE_XML" ] && [ -f "$FRACTIONAL_SCALE_XML" ] || fail "fractional-scale-v1.xml not found"
[ -n "$OUTPUT_MANAGEMENT_XML" ] && [ -f "$OUTPUT_MANAGEMENT_XML" ] || fail "wlr-output-management-unstable-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$XDG_OUTPUT_XML" "$WORK/xdg-output-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner xdg-output client-header failed"
wayland-scanner private-code "$XDG_OUTPUT_XML" "$WORK/xdg-output-unstable-v1-protocol.c" \
    || fail "wayland-scanner xdg-output private-code failed"
wayland-scanner client-header "$FRACTIONAL_SCALE_XML" "$WORK/fractional-scale-v1-client-protocol.h" \
    || fail "wayland-scanner fractional-scale client-header failed"
wayland-scanner private-code "$FRACTIONAL_SCALE_XML" "$WORK/fractional-scale-v1-protocol.c" \
    || fail "wayland-scanner fractional-scale private-code failed"
wayland-scanner client-header "$OUTPUT_MANAGEMENT_XML" "$WORK/wlr-output-management-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner wlr-output-management client-header failed"
wayland-scanner private-code "$OUTPUT_MANAGEMENT_XML" "$WORK/wlr-output-management-unstable-v1-protocol.c" \
    || fail "wayland-scanner wlr-output-management private-code failed"
gcc -o "$WORK/sevyn-fractional-scale-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/xdg-output-unstable-v1-protocol.c" \
    "$WORK/fractional-scale-v1-protocol.c" \
    "$WORK/wlr-output-management-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "fractional-scale client build failed"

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

# --- The cases, in order (each builds on the previous one's state) ---------
run_case "advertise"
run_case "scale-1-5"
run_case "scale-1-25"
run_case "scale-back-1"
run_case "second-surface"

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
if pgrep -f "sevyn-fractional-scale-clien[t]" >/dev/null 2>&1; then
    fail "fractional-scale client processes remain after compositor shutdown"
fi

echo "fractional-scale-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "fractional-scale-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "fractional-scale-check: PASS — fractional scaling proven (advertise at 120, 1.5 -> 180 with wl_output 2 and logical 853x533, 1.25 -> 150 with logical 1024x640, back to 1.0 at 120, second surface gets 180 at once)"
