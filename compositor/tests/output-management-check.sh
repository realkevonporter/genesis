#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# output-management-check.sh — the output-management check (Phase C2).
#
# Boots the nested compositor under a headless parent compositor and
# proves `wlr-output-management` with a real Wayland client
# (output-management-client.c) against the nested backend's single
# output (1280x800, SEVYN-1):
#
#   1. advertise      the manager advertises exactly one head
#                     (SEVYN-1, enabled, one mode 1280x800@60000
#                     preferred, current_mode set, scale 1.0,
#                     transform normal, position (0,0)).
#   2. scale-apply    set_scale(2.0) + apply: succeeded, a new done
#                     advertises scale 2.0, the wl_output scale is 2.
#   3. transform-apply set_transform(90) + apply: succeeded, a new
#                     done advertises transform 90, the wl_output
#                     transform is 90.
#   4. custom-mode    set_custom_mode(640, 400, 0) + apply:
#                     succeeded, a new done advertises current_mode
#                     640x400, the wl_output mode is 640x400.
#   5. test-only      set_scale(1.0) + test: succeeded, and the
#                     head scale stays 2.0 (the test changed
#                     nothing).
#   6. stale-serial   create_configuration with serial 0 + apply:
#                     the configuration is cancelled.
#   7. bad-scale      set_scale(0) + apply: the compositor raises
#                     the InvalidScale protocol error (the client
#                     is disconnected).
#   8. omitted-head   apply with no head configured: the compositor
#                     raises the UnconfiguredHead protocol error
#                     (the client is disconnected).
#
# The cases run in order against one compositor instance, so later
# cases build on the state earlier ones applied.
#
# What this check does NOT prove: the DRM modeset (no DRM device in
# CI — the nested backend proves the protocol dispatch + apply path;
# the DRM modeset path is exercised only on hardware, GF65 + a real
# display), per-output fullscreen targeting on a second output (the
# nested backend has one output; the multi-output arrangement is
# covered by the unit tests in output_management.rs), and fractional
# scale (Genesis rounds to the nearest integer scale, per the
# protocol's explicit allowance).
#
# The parent stack is the same as screencopy-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/output-management-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_OUTPUT_MANAGEMENT_CLIENT_SRC path to output-management-client.c
#                          (default: compositor/tests/output-management-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   OUTPUT_MANAGEMENT_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_OUTPUT_MANAGEMENT_CLIENT_SRC:-compositor/tests/output-management-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${OUTPUT_MANAGEMENT_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-output-management-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/output-management-client.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "output-management-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "output-management-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "output-management-check: FAIL: $*" >&2
    echo "output-management-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "output-management-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "output-management-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "output-management-check: --- client log ---" >&2
    cat "$CLIENT_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    pkill -f "sevyn-output-management-clien[t]" 2>/dev/null || true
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

# run_case <name>: run the output-management client for one case and ledger it.
run_case() {
    local name="$1"
    rm -f "$CLIENT_LOG"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-output-management-client" "$name" \
        >"$CLIENT_LOG" 2>&1
    local status=$?
    if [ "$status" -eq 0 ] && grep -q "OUTPUT-MANAGEMENT $name PASS" "$CLIENT_LOG"; then
        ledger_pass "$name"
    else
        ledger_fail "$name" "$(cat "$CLIENT_LOG" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# --- Build the client -------------------------------------------------------
# The wlr-output-management XML ships in the wayland-protocols-wlr crate.
OUTPUT_MANAGEMENT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-output-management-unstable-v1.xml 2>/dev/null | head -1)"
[ -n "$OUTPUT_MANAGEMENT_XML" ] && [ -f "$OUTPUT_MANAGEMENT_XML" ] || fail "wlr-output-management-unstable-v1.xml not found"
wayland-scanner client-header "$OUTPUT_MANAGEMENT_XML" "$WORK/wlr-output-management-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner wlr-output-management client-header failed"
wayland-scanner private-code "$OUTPUT_MANAGEMENT_XML" "$WORK/wlr-output-management-unstable-v1-protocol.c" \
    || fail "wayland-scanner wlr-output-management private-code failed"
gcc -o "$WORK/sevyn-output-management-client" "$CLIENT_SRC" \
    "$WORK/wlr-output-management-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "output-management client build failed"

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
run_case "scale-apply"
run_case "transform-apply"
run_case "custom-mode"
run_case "test-only"
run_case "stale-serial"
run_case "bad-scale"
run_case "omitted-head"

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
if pgrep -f "sevyn-output-management-clien[t]" >/dev/null 2>&1; then
    fail "output-management client processes remain after compositor shutdown"
fi

echo "output-management-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "output-management-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "output-management-check: PASS — output management proven (advertise + scale/transform/custom-mode apply, test-only, stale-serial cancel, bad-scale + omitted-head protocol errors)"
