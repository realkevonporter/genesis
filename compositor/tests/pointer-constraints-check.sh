#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# pointer-constraints-check.sh — the pointer-constraints check (Phase C4).
#
# Boots the nested compositor under a headless parent compositor and
# proves `zwp-pointer-constraints-v1` (locked + confined pointer),
# `zwp-relative-pointer-v1` (relative motion), and
# `zwp-keyboard-shortcuts-inhibit-v1` (keyboard grabs) with a real
# Wayland client (pointer-constraints-client.c) against the nested
# backend's single output (1280x800, SEVYN-1):
#
#   1. advertise          the three managers are advertised; a mapped
#                         xdg toplevel configures.
#   2. lock               lock the pointer (hint 320,240), move
#                         700,400: the client gets the `locked` event,
#                         relative deltas totalling (700,400), and NO
#                         absolute motion while locked; the compositor
#                         hides its cursor ("POINTER LOCK cursor
#                         hidden"). Escape destroys the lock: the
#                         compositor warps the pointer to the hint
#                         ("POINTER UNLOCK warp x=321 y=281"), and the
#                         next small move reports a relative delta of
#                         (10,0) — proving the warp.
#   3. relative           bind a relative pointer (no lock), move
#                         300,100: relative deltas totalling (300,100)
#                         arrive alongside the absolute motion at the
#                         enter position + (300,100).
#   4. confine            confine to the surface-local region
#                         (100,100,200,100), move far outside it: the
#                         pointer clamps to the region's corner
#                         (300,200) surface-local, every motion stays
#                         inside the region, and the relative deltas
#                         still report the full attempted (800,500).
#   5. inhibit            two toplevels (A first, B second): focus A
#                         (a click at (25,200), inside A only), inhibit
#                         its shortcuts — the inhibitor reports
#                         `active`; focus B (a click at (670,300),
#                         inside B but right of A's frame — the A-click
#                         raised A above B) — it reports `inactive`.
#   6. already-constrained lock a surface, then lock it again on the
#                         same surface + pointer: the compositor posts
#                         the AlreadyConstrained protocol error and
#                         disconnects the client (the expected
#                         outcome). Runs last — it kills its
#                         connection.
#
# The interactive cases (2–6) are driven by this script, which moves
# the pointer with xdotool while the client runs: the client prints a
# stage marker (READY, LOCKED, MOVED, RELATIVE-READY, CONFINED,
# ACTIVE) when it is waiting for the next pointer move, and the
# script polls the client log for it before moving. A drive that
# times out fails its case (the client is killed) and the check
# continues with the next case, so one stuck case does not hide the
# rest.
#
# Coordinates: the client window is 640x480, the first window's
# client is at (1,41), later windows cascade by 48 (window B's
# client at (49,89)). The script's mousemove_to converts compositor
# points to X points: the nested compositor window is a Wayland
# surface inside Weston's single X window, so xdotool coordinates
# are X coordinates — Weston's title bar over the compositor content
# shifts Y by +30 (measured 2026-12-04, see capture-check.sh; no X
# shift).
#
# What this check does NOT prove: the libinput relative-delta path
# (real accelerated / unaccelerated deltas) — the nested backend has
# no relative source, so the winit path synthesizes the deltas from
# absolute motion; the libinput path runs only on DRM hardware. The
# on-device proof — a fullscreen game locks the pointer, relative
# motion drives it, Esc unlocks and the cursor returns to the hint
# — needs the GF65 + a real pointer, owed after merge.
#
# The parent stack is the same as fractional-scale-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/pointer-constraints-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_POINTER_CONSTRAINTS_CLIENT_SRC path to pointer-constraints-client.c
#                          (default: compositor/tests/pointer-constraints-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   POINTER_CONSTRAINTS_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_POINTER_CONSTRAINTS_CLIENT_SRC:-compositor/tests/pointer-constraints-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${POINTER_CONSTRAINTS_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-pointer-constraints-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/pointer-constraints-client.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "pointer-constraints-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "pointer-constraints-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "pointer-constraints-check: FAIL: $*" >&2
    echo "pointer-constraints-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "pointer-constraints-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "pointer-constraints-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "pointer-constraints-check: --- client log ---" >&2
    cat "$CLIENT_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    pkill -f "sevyn-pointer-constraints-clien[t]" 2>/dev/null || true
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

# wait_client <pattern> [description]: poll the client log until the
# pattern appears. Returns 1 (does not abort) on timeout — the
# caller fails its case and the check continues.
wait_client() {
    local pattern="$1" what="${2:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$CLIENT_LOG" ] && grep -q -- "$pattern" "$CLIENT_LOG"; then
            return 0
        fi
        sleep 0.2
    done
    echo "pointer-constraints-check: timed out waiting for client $what" >&2
    return 1
}

# wait_compositor <pattern> [description]: same, for the compositor log.
wait_compositor() {
    local pattern="$1" what="${2:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$COMPOSITOR_LOG" ] && grep -q -- "$pattern" "$COMPOSITOR_LOG"; then
            return 0
        fi
        sleep 0.2
    done
    echo "pointer-constraints-check: timed out waiting for compositor $what" >&2
    return 1
}

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
# Weston's title bar shifts Y by +30 (see the header); X is unshifted.
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + 30 ))"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v xdotool >/dev/null || fail "xdotool not found (the interactive cases drive the pointer + keys with it)"

# run_case <name>: run the pointer-constraints client for one
# non-interactive case and ledger it.
run_case() {
    local name="$1"
    rm -f "$CLIENT_LOG"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-pointer-constraints-client" "$name" \
        >"$CLIENT_LOG" 2>&1
    local status=$?
    if [ "$status" -eq 0 ] && grep -q "POINTER-CONSTRAINTS $name PASS" "$CLIENT_LOG"; then
        ledger_pass "$name"
    else
        ledger_fail "$name" "$(cat "$CLIENT_LOG" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# run_interactive <name> <drive-fn>: run the client in the
# background, drive the pointer + keys with <drive-fn> (which waits
# for the client's stage markers), then wait for the client to exit
# and ledger its verdict. A drive that times out fails the case;
# the client is killed and the check continues.
run_interactive() {
    local name="$1" drive="$2"
    rm -f "$CLIENT_LOG"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-pointer-constraints-client" "$name" \
        >"$CLIENT_LOG" 2>&1 &
    local client_pid=$!
    if ! "$drive"; then
        kill "$client_pid" 2>/dev/null || true
        ledger_fail "$name" "drive timed out (see the log tail)"
        return
    fi
    local deadline=$((SECONDS + TIMEOUT))
    while kill -0 "$client_pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
        sleep 0.2
    done
    if kill -0 "$client_pid" 2>/dev/null; then
        kill "$client_pid" 2>/dev/null || true
        ledger_fail "$name" "client did not exit after the drive"
        return
    fi
    wait "$client_pid"
    local status=$?
    if [ "$status" -eq 0 ] && grep -q "POINTER-CONSTRAINTS $name PASS" "$CLIENT_LOG"; then
        ledger_pass "$name"
    else
        ledger_fail "$name" "$(cat "$CLIENT_LOG" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# --- Drives (one per interactive case) --------------------------------------
# Each drive waits for the client's stage markers before the next
# pointer move, so a move never races the state it is meant to test.

drive_lock() {
    wait_client "READY" "READY" || return 1
    mousemove_to 200 200
    sleep 0.3
    xdotool click 1
    sleep 0.3
    wait_client "LOCKED" "LOCKED" || return 1
    wait_compositor "POINTER CONSTRAINT created surface=" "constraint-created marker" || return 1
    wait_compositor "POINTER CURSOR HINT x=321 y=281" "cursor-hint marker" || return 1
    wait_compositor "POINTER LOCK cursor hidden" "lock-hide marker" || return 1
    mousemove_to 900 600
    sleep 0.5
    wait_client "MOVED" "MOVED" || return 1
    xdotool key Escape
    sleep 0.3
    # The unlock warp must land before the next move, or the relative
    # delta of that move is measured from the wrong place.
    wait_compositor "POINTER UNLOCK warp x=321 y=281" "unlock warp marker" || return 1
    mousemove_to 331 281
    sleep 0.5
    return 0
}

drive_relative() {
    wait_client "READY" "READY" || return 1
    mousemove_to 200 200
    sleep 0.3
    xdotool click 1
    sleep 0.3
    wait_client "RELATIVE-READY" "RELATIVE-READY" || return 1
    mousemove_to 500 300
    sleep 0.5
    return 0
}

drive_confine() {
    wait_client "READY" "READY" || return 1
    mousemove_to 200 200
    sleep 0.3
    xdotool click 1
    sleep 0.3
    wait_client "CONFINED" "CONFINED" || return 1
    mousemove_to 1000 700
    sleep 0.5
    return 0
}

drive_inhibit() {
    wait_client "READY" "READY" || return 1
    # Compositor (25,200) is inside A only (B's frame starts at
    # x=48, so x=25 is left of it; B's title bar spans y 48..88,
    # so the old (200,60) landed on B instead of A).
    mousemove_to 25 200
    sleep 0.3
    xdotool click 1
    sleep 0.3
    wait_client "ACTIVE" "ACTIVE" || return 1
    # Compositor (670,300) is inside B's client but right of A's
    # frame (which ends at x=642): the A-click raised A above B, so
    # a point inside both windows would hit A again.
    mousemove_to 670 300
    sleep 0.3
    xdotool click 1
    sleep 0.5
    return 0
}

drive_already_constrained() {
    wait_client "READY" "READY" || return 1
    mousemove_to 200 200
    sleep 0.3
    xdotool click 1
    sleep 0.3
    return 0
}

# --- Build the client -------------------------------------------------------
# Protocol XMLs: xdg-shell + the three C4 protocols from the installed
# wayland-protocols package (else the vendored crate copy).
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
POINTER_CONSTRAINTS_XML="/usr/share/wayland-protocols/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml"
RELATIVE_POINTER_XML="/usr/share/wayland-protocols/unstable/relative-pointer/relative-pointer-unstable-v1.xml"
KEYBOARD_SHORTCUTS_INHIBIT_XML="/usr/share/wayland-protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$POINTER_CONSTRAINTS_XML" ]; then
    POINTER_CONSTRAINTS_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$RELATIVE_POINTER_XML" ]; then
    RELATIVE_POINTER_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/relative-pointer/relative-pointer-unstable-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$KEYBOARD_SHORTCUTS_INHIBIT_XML" ]; then
    KEYBOARD_SHORTCUTS_INHIBIT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$POINTER_CONSTRAINTS_XML" ] && [ -f "$POINTER_CONSTRAINTS_XML" ] || fail "pointer-constraints-unstable-v1.xml not found"
[ -n "$RELATIVE_POINTER_XML" ] && [ -f "$RELATIVE_POINTER_XML" ] || fail "relative-pointer-unstable-v1.xml not found"
[ -n "$KEYBOARD_SHORTCUTS_INHIBIT_XML" ] && [ -f "$KEYBOARD_SHORTCUTS_INHIBIT_XML" ] || fail "keyboard-shortcuts-inhibit-unstable-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$POINTER_CONSTRAINTS_XML" "$WORK/pointer-constraints-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner pointer-constraints client-header failed"
wayland-scanner private-code "$POINTER_CONSTRAINTS_XML" "$WORK/pointer-constraints-unstable-v1-protocol.c" \
    || fail "wayland-scanner pointer-constraints private-code failed"
wayland-scanner client-header "$RELATIVE_POINTER_XML" "$WORK/relative-pointer-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner relative-pointer client-header failed"
wayland-scanner private-code "$RELATIVE_POINTER_XML" "$WORK/relative-pointer-unstable-v1-protocol.c" \
    || fail "wayland-scanner relative-pointer private-code failed"
wayland-scanner client-header "$KEYBOARD_SHORTCUTS_INHIBIT_XML" "$WORK/keyboard-shortcuts-inhibit-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner keyboard-shortcuts-inhibit client-header failed"
wayland-scanner private-code "$KEYBOARD_SHORTCUTS_INHIBIT_XML" "$WORK/keyboard-shortcuts-inhibit-unstable-v1-protocol.c" \
    || fail "wayland-scanner keyboard-shortcuts-inhibit private-code failed"
gcc -o "$WORK/sevyn-pointer-constraints-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/pointer-constraints-unstable-v1-protocol.c" \
    "$WORK/relative-pointer-unstable-v1-protocol.c" \
    "$WORK/keyboard-shortcuts-inhibit-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) -lm \
    || fail "pointer-constraints client build failed"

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

# --- The cases, in order ---------------------------------------------------
# already-constrained runs last: it kills its own connection.
run_case "advertise"
run_interactive "lock" drive_lock
run_interactive "relative" drive_relative
run_interactive "confine" drive_confine
run_interactive "inhibit" drive_inhibit
run_interactive "already-constrained" drive_already_constrained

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
if pgrep -f "sevyn-pointer-constraints-clien[t]" >/dev/null 2>&1; then
    fail "pointer-constraints client processes remain after compositor shutdown"
fi

echo "pointer-constraints-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "pointer-constraints-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "pointer-constraints-check: PASS — pointer constraints proven (advertise, lock with (700,400) relative deltas + no absolute motion + unlock warp to the hint, relative (300,100) alongside absolute motion, confine clamped to the region corner with full (800,500) relative deltas, inhibit active/inactive on focus change, second lock raises AlreadyConstrained)"
