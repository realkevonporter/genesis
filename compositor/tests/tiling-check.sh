#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# tiling-check.sh — tiling / snap (Phase C7).
#
# Boots the nested compositor under a headless parent compositor and
# proves the snap zones, the drag preview, un-snap on drag-away, the
# bridge snap ops, and the tiling layout with a real Wayland client
# (window-ops-client.c, holder mode) against the nested backend's
# single output (1280x800, SEVYN-1). In nested mode the work area is
# the whole output (no top bar layer surface), so a half is 640x800
# (content 638x758 at surface (1,41)) and a quarter is 640x400
# (content 638x358 at surface (1,41)).
#
#   1. drag-left-snap   drag the holder's title bar to the left edge:
#                    the preview marker appears ("SNAP PREVIEW
#                    zone=left"), release snaps it to the left half
#                    (configure 638x758, status x=1 y=41 w=638 h=758
#                    snap="left").
#   2. drag-corner-snap drag the snapped window's title bar to the
#                    top-left corner: preview zone=top-left, release
#                    snaps it to the quarter (configure 638x358,
#                    status 1,41 638x358 snap="top-left").
#   3. drag-away-restore drag the quarter window's title bar to the
#                    middle: the grab start un-snaps it ("WINDOW
#                    UNSNAP" in the log), release in the interior
#                    leaves it floating at the dragged location
#                    (status 321,421 640x480, no snap) — the restore
#                    point is the pre-drag geometry, not the position
#                    at release.
#   4. window-snap ops  bridge `window-snap` right / bottom / top
#                    (maximize) / top-right, `window-unsnap`
#                    restoring the pre-snap geometry, and the errors:
#                    unknown session ("unknown window"), missing or
#                    unknown direction ("malformed request"), snap of
#                    a maximized window ("window maximized").
#   5. window-tile     three holders tile to two-over-one (A left
#                    quarter, B right quarter, C full-width bottom);
#                    a minimized window is skipped (tile again with C
#                    minimized: A left half, B right half).
#   6. tiling-mode     persistent per-workspace tiling: enabling
#                    re-tiles all three (eased — ANIMATION START
#                    kind=tile), minimizing/restoring re-tiles
#                    automatically, window-float takes a window
#                    out and back, an explicit move/resize/snap
#                    floats its window (kind=move/resize/snap
#                    markers) while the rest close the gap, a new
#                    window auto-tiles and its close re-tiles, and
#                    disabling restores pre-tile geometry.
#
# Coordinates: the holder is the first window, its client at (1,41);
# later windows cascade by 48. xdotool coordinates are X coordinates;
# the mapping to compositor points is X plus a Y offset that Weston
# (the parent compositor) imposes: it draws a server-side title bar
# on the nested window, so the nested surface starts that far down
# inside Weston's window. The offset is 32 px in the runs where the
# title bar is drawn — but it is a startup race: one run measured 0
# (no title bar yet when the pointer first moved) and the next runs
# measured 32, all at ~2 s after start. The offset is stable within
# a run once set (measured 32 at t+1 s, t+5 s and t+10 s), so this
# check CALIBRATES it at runtime (see `calibrate_pointer`, which
# reads the POINTER FOCUS marker after moving to a known X point)
# and re-calibrates before every drag case, instead of trusting the
# older checks' hardcoded +30 (measured 2026-12-04; the true value
# here is 32, and their large client-area targets tolerate the 2 px
# error — a 41 px title bar does not). All drag coordinates below
# are compositor points; `mousemove_to` adds the calibrated offset.
#
# What this check does NOT prove: drag-to-edge feel and preview
# smoothness at 60 fps on a real display, touch drags, or the
# shared-edge behaviour with a real second display (the extend
# union-boundary rule is unit-tested in tiling.rs; the live
# two-output drag is GF65-only). The preview itself is proven here
# through the state markers, not through its pixels.
#
# The parent stack is the same as window-ops-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/tiling-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_WINDOW_OPS_CLIENT_SRC path to window-ops-client.c
#                          (default: compositor/tests/window-ops-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   TILING_TIMEOUT        seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_WINDOW_OPS_CLIENT_SRC:-compositor/tests/window-ops-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${TILING_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-tiling-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "tiling-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "tiling-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "tiling-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "tiling-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "tiling-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-window-ops-clien[t]" 2>/dev/null || true
    sleep 1
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill -9 "$(cat "$pid_file")" 2>/dev/null || true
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

# count_matches <file> <pattern>: how many times the pattern occurs
# (0 when the file is missing or has no match — grep -c prints 0 and
# exits 1 then, so the exit code is swallowed, not the count).
count_matches() {
    local n
    n="$(grep -c -- "$2" "$1" 2>/dev/null || true)"
    echo "${n:-0}"
}

# wait_for_new <file> <pattern> <before> [description]: poll until the
# pattern occurs more often than it did at the count `before` — a NEW
# occurrence. The plain wait_for matches stale lines: a restore
# configure of 640x480 would match the previous restore's line at once
# and the script would race ahead of the configure it actually needs.
# The caller snapshots `before` with count_matches BEFORE the op that
# triggers the event: snapshotting after the op is already too late,
# because the client can log the configure before the script's bridge
# call even returns.
wait_for_new() {
    local file="$1" pattern="$2" before="$3" what="${4:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$file" ] && [ "$(count_matches "$file" "$pattern")" -gt "$before" ]; then
            return 0
        fi
        sleep 0.2
    done
    fail "timed out waiting for a new $what (pattern: $pattern)"
}

# begin_case / end_case <name>: a case fails when any check_eq inside it
# mismatched; otherwise it passes.
begin_case() { CASE_FAIL=0; }
end_case() { [ "$CASE_FAIL" -eq 0 ] && ledger_pass "$1"; }

# check_eq <actual> <expected> <case> <what>: ledger a mismatch.
check_eq() {
    if [ "$1" != "$2" ]; then
        CASE_FAIL=1
        ledger_fail "$3" "$4: expected [$2], got [$1]"
        return 1
    fi
    return 0
}

# check_contains <file> <pattern> <case> <what>: ledger when absent.
check_contains() {
    if ! grep -q -- "$2" "$1"; then
        CASE_FAIL=1
        ledger_fail "$3" "$4: pattern [$2] not found in $1"
        return 1
    fi
    return 0
}

# The calibrated Y offset (X y = compositor y + POINTER_Y_OFFSET).
# Set by `calibrate_pointer`; 0 until calibrated.
POINTER_Y_OFFSET=0

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + POINTER_Y_OFFSET ))"
}

# calibrate_pointer: measure the X-to-compositor Y offset from the
# compositor's own POINTER FOCUS marker, and set POINTER_Y_OFFSET.
# Moves to a frame corner first (focus -> none, so the next move to
# the client logs a FRESH focus line), then to (320,200) — inside the
# holder's client for any offset in 0..32 — and reads the focus y.
# Re-run before each drag case: the offset is stable within a run
# once set, but it is a startup race (0 or 32), so it is measured,
# never assumed.
calibrate_pointer() {
    local line y
    # Frame point first: X (10,40) lands on the title bar for any
    # offset in 0..40 (compositor y 0..40), forcing focus to none so
    # the client move below logs a FRESH focus line. (The first
    # version used X (10,10): with a 32 px offset that is ABOVE the
    # nested surface — over Weston's own title bar — so no compositor
    # motion arrived at all, and the calibration read a stale line
    # from the previous drag.)
    xdotool mousemove 10 40
    sleep 0.3
    xdotool mousemove 320 200
    sleep 0.5
    # The fresh line must be the (320,200) move itself (x=320,
    # surface=1). Anything else is a stale line from an earlier
    # drag — fail loudly instead of calibrating from it.
    line="$(grep "POINTER FOCUS" "$COMPOSITOR_LOG1" | tail -1)"
    case "$line" in
        *"surface=1 x=320 y="*) ;;
        *) fail "pointer calibration failed (no fresh focus line for (320,200): [$line])" ;;
    esac
    y="${line##* y=}"
    y="${y%% *}"
    if [ -z "$y" ] || ! [ "$y" -ge 0 ] 2>/dev/null; then
        fail "pointer calibration failed (unparsable POINTER FOCUS line: [$line])"
    fi
    POINTER_Y_OFFSET=$(( 200 - y ))
    echo "tiling-check: pointer Y offset calibrated to $POINTER_Y_OFFSET (X 200 -> compositor $y)"
}

# --- Drag helpers -----------------------------------------------------------
# The drag is split so a case can observe the preview marker between
# the move and the release: drag_start presses on the title bar,
# drag_step moves in steps, drag_end releases.
drag_start() {
    mousemove_to "$1" "$2"
    sleep 0.3
    xdotool mousedown 1
    sleep 0.3
}

drag_step() {
    local from_x="$1" from_y="$2" to_x="$3" to_y="$4"
    local steps=5 i x y
    for i in $(seq 1 $steps); do
        x=$(( from_x + (to_x - from_x) * i / steps ))
        y=$(( from_y + (to_y - from_y) * i / steps ))
        mousemove_to "$x" "$y"
        sleep 0.1
    done
    mousemove_to "$to_x" "$to_y"
    sleep 0.3
}

drag_end() {
    xdotool mouseup 1
    sleep 0.5
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v xdotool >/dev/null || fail "xdotool not found (the drag cases drive the pointer with it)"

# --- JSON helper ------------------------------------------------------------
# jget.py <json> <key> [key...]: walk the keys, print the value ("true" /
# "false" for booleans, "" when missing). Numeric keys index into lists
# (for the `windows` array in a `window-tile` reply); a list reached
# with no further key prints its length.
cat >"$WORK/jget.py" <<'PYEOF'
import json
import sys

d = json.loads(sys.argv[1])
for k in sys.argv[2:]:
    if isinstance(d, dict):
        d = d.get(k, "")
    elif isinstance(d, list):
        try:
            d = d[int(k)]
        except (ValueError, IndexError):
            d = ""
    else:
        d = ""
if isinstance(d, bool):
    print("true" if d else "false")
elif d is None:
    print("")
elif isinstance(d, list):
    print(len(d))
else:
    print(d)
PYEOF

jget() {
    python3 "$WORK/jget.py" "$1" "${@:2}"
}

# --- Bridge helper ----------------------------------------------------------
# bridge.py <socket> <raw-line>: send one request line, print the reply
# line (waits up to 10 s). Exits 1 with "EOF (no reply)" when the peer
# closes without answering. The compositor also pushes async events on
# the bridge (e.g. a `focus-changed` event when a window gains focus):
# those lines carry no "ok" field, so they are skipped — the reply is
# the first line that parses as JSON with an "ok" key.
cat >"$WORK/bridge.py" <<'PYEOF'
import json
import socket
import sys

path, payload = sys.argv[1], sys.argv[2]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(10)
sock.connect(path)
sock.sendall(payload.encode() + b"\n")
buf = b""
while True:
    while b"\n" not in buf:
        try:
            chunk = sock.recv(4096)
        except ConnectionResetError:
            # The peer closed with our request still unread: the socket
            # resets instead of a clean EOF. Same meaning — no reply.
            chunk = b""
        if not chunk:
            print("EOF (no reply)", file=sys.stderr)
            sys.exit(1)
        buf += chunk
    line, buf = buf.split(b"\n", 1)
    try:
        message = json.loads(line.decode())
    except ValueError:
        continue
    if isinstance(message, dict) and "ok" in message:
        print(line.decode().strip())
        sys.exit(0)
    # An async event (no "ok"): skip it and keep reading.
PYEOF

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
XDG_ACTIVATION_XML="/usr/share/wayland-protocols/staging/xdg-activation/xdg-activation-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$XDG_ACTIVATION_XML" ]; then
    XDG_ACTIVATION_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/xdg-activation/xdg-activation-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$XDG_ACTIVATION_XML" ] && [ -f "$XDG_ACTIVATION_XML" ] || fail "xdg-activation-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$XDG_ACTIVATION_XML" "$WORK/xdg-activation-v1-client-protocol.h" \
    || fail "wayland-scanner xdg-activation client-header failed"
wayland-scanner private-code "$XDG_ACTIVATION_XML" "$WORK/xdg-activation-v1-protocol.c" \
    || fail "wayland-scanner xdg-activation private-code failed"
gcc -o "$WORK/sevyn-window-ops-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/xdg-activation-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "window-ops client build failed"

# --- Parent stack -----------------------------------------------------------
# start_stack <boot-dir> <display-number> [compositor args...]: Xvfb ->
# Weston -> nested compositor. Sets the globals for that boot:
# RUNTIME_DIR, COMPOSITOR_LOG, COMPOSITOR_ERR, COMPOSITOR_PID.
start_stack() {
    local boot_dir="$1" display_number="$2"
    shift 2
    RUNTIME_DIR="$boot_dir/run"
    COMPOSITOR_LOG="$boot_dir/compositor.log"
    COMPOSITOR_ERR="$boot_dir/compositor.err"
    export DISPLAY=":$display_number"
    export XDG_RUNTIME_DIR="$RUNTIME_DIR"
    Xvfb ":$display_number" -screen 0 1280x800x24 >"$boot_dir/xvfb.log" 2>&1 &
    echo $! >"$boot_dir/xvfb.pid"
    sleep 2
    kill -0 "$(cat "$boot_dir/xvfb.pid")" 2>/dev/null || fail "Xvfb failed to start (see $boot_dir/xvfb.log)"
    weston --backend=x11-backend.so --socket=wayland-1 --width=1280 --height=800 \
        >"$boot_dir/weston.log" 2>&1 &
    echo $! >"$boot_dir/weston.pid"
    local deadline=$((SECONDS + TIMEOUT))
    while [ ! -S "$RUNTIME_DIR/wayland-1" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    [ -S "$RUNTIME_DIR/wayland-1" ] || fail "weston socket never appeared (see $boot_dir/weston.log)"
    WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 "$@" \
        >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
    echo $! >"$boot_dir/compositor.pid"
    COMPOSITOR_PID="$(cat "$boot_dir/compositor.pid")"
    wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=sevyn-nested-test" "compositor READY"
    wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"
}

# stop_stack <boot-dir>: clean SIGTERM shutdown; the compositor must exit
# 0 with a clean-shutdown marker.
stop_stack() {
    local boot_dir="$1"
    local pid
    pid="$(cat "$boot_dir/compositor.pid")"
    kill -TERM "$pid"
    local deadline=$((SECONDS + TIMEOUT))
    while kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    kill -0 "$pid" 2>/dev/null && fail "compositor did not exit on SIGTERM"
    wait "$pid"
    local status=$?
    [ "$status" -eq 0 ] || fail "compositor exited with status $status, not 0"
    grep -q "SEVYN SHUTDOWN clean" "$boot_dir/compositor.log" || fail "missing SHUTDOWN clean marker"
}

# bridge1 <raw-line>: one bridge roundtrip on boot 1's socket.
bridge1() {
    python3 "$WORK/bridge.py" "$WORK/boot1/run/sevyn-compositor.sock" "$1"
}

# wstatus1 <address-json-fragment>: window-status reply on boot 1.
wstatus1() {
    bridge1 "{\"v\": 1, \"op\": \"window-status\", $1}"
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The holder -------------------------------------------------------------
HOLDER_LOG="$WORK/boot1/holder.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" holder \
    >"$HOLDER_LOG" 2>&1 &
HOLDER_PID=$!
echo "$HOLDER_PID" >"$WORK/boot1/holder.pid"
wait_for "$HOLDER_LOG" "WINDOW-OPS READY pid=$HOLDER_PID" "holder READY"
HOLDER_SESSION="runtime:$HOLDER_PID"
sleep 1
calibrate_pointer

# --- 1. drag-to-left-edge snaps to the left half ---------------------------
begin_case
calibrate_pointer
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=758")"
drag_start 320 20
drag_step 320 20 4 400
check_contains "$COMPOSITOR_LOG1" "SNAP PREVIEW zone=left" "drag-left-snap" "preview marker while in the left zone"
drag_end
check_contains "$COMPOSITOR_LOG1" "WINDOW SNAP" "drag-left-snap" "snap marker on release"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=758" "$BEFORE" "left-half configure"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" ok)" "true" "drag-left-snap" "window-status ok"
check_eq "$(jget "$REPLY" window x)" "1" "drag-left-snap" "x (frame at 0 + 1px border)"
check_eq "$(jget "$REPLY" window y)" "41" "drag-left-snap" "y (frame at 0 + 41px top inset)"
check_eq "$(jget "$REPLY" window w)" "638" "drag-left-snap" "width (half of 1280 - 2)"
check_eq "$(jget "$REPLY" window h)" "758" "drag-left-snap" "height (800 - 42)"
check_eq "$(jget "$REPLY" window snap)" "left" "drag-left-snap" "snap zone"
end_case "drag-left-snap"

# --- 2. drag-to-corner snaps to the quarter --------------------------------
begin_case
calibrate_pointer
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=358")"
drag_start 320 20
drag_step 320 20 4 4
check_contains "$COMPOSITOR_LOG1" "SNAP PREVIEW zone=top-left" "drag-corner-snap" "preview marker while in the top-left corner"
drag_end
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=358" "$BEFORE" "quarter configure"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" ok)" "true" "drag-corner-snap" "window-status ok"
check_eq "$(jget "$REPLY" window x)" "1" "drag-corner-snap" "x"
check_eq "$(jget "$REPLY" window y)" "41" "drag-corner-snap" "y"
check_eq "$(jget "$REPLY" window w)" "638" "drag-corner-snap" "width (quarter)"
check_eq "$(jget "$REPLY" window h)" "358" "drag-corner-snap" "height (quarter)"
check_eq "$(jget "$REPLY" window snap)" "top-left" "drag-corner-snap" "snap zone"
end_case "drag-corner-snap"

# --- 3. drag-away restores the pre-snap geometry ---------------------------
begin_case
calibrate_pointer
# The drag starts on the snapped window: the grab start un-snaps it
# back to 640x480 at (1,41), and the drag proceeds from there. The
# pointer starts at (320,20) and ends at (640,400): delta (320,380),
# so the window lands at (321,421) — the pre-drag geometry, not the
# position at release.
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=640 h=480")"
BEFORE_UNSANP_COUNT="$(count_matches "$COMPOSITOR_LOG1" "WINDOW UNSNAP")"
drag_start 320 20
wait_for_new "$COMPOSITOR_LOG1" "WINDOW UNSNAP" "$BEFORE_UNSANP_COUNT" "un-snap on grab start"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=640 h=480" "$BEFORE" "restored configure"
drag_step 320 20 640 400
drag_end
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" ok)" "true" "drag-away-restore" "window-status ok"
check_eq "$(jget "$REPLY" window x)" "321" "drag-away-restore" "x (1 + 320)"
check_eq "$(jget "$REPLY" window y)" "421" "drag-away-restore" "y (41 + 380)"
check_eq "$(jget "$REPLY" window w)" "640" "drag-away-restore" "width restored"
check_eq "$(jget "$REPLY" window h)" "480" "drag-away-restore" "height restored"
check_eq "$(jget "$REPLY" window snap)" "" "drag-away-restore" "no snap zone after drag-away"
end_case "drag-away-restore"

# --- 4. bridge snap ops -----------------------------------------------------
begin_case
# right half
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=758")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"right\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "snap right ok"
check_eq "$(jget "$REPLY" window x)" "641" "window-snap" "right x (640 + 1)"
check_eq "$(jget "$REPLY" window y)" "41" "window-snap" "right y"
check_eq "$(jget "$REPLY" window w)" "638" "window-snap" "right width"
check_eq "$(jget "$REPLY" window h)" "758" "window-snap" "right height"
check_eq "$(jget "$REPLY" window snap)" "right" "window-snap" "right snap zone"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=758" "$BEFORE" "right-half configure"
# bottom half
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=1278 h=358")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"bottom\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "snap bottom ok"
check_eq "$(jget "$REPLY" window x)" "1" "window-snap" "bottom x"
check_eq "$(jget "$REPLY" window y)" "441" "window-snap" "bottom y (400 + 41)"
check_eq "$(jget "$REPLY" window w)" "1278" "window-snap" "bottom width"
check_eq "$(jget "$REPLY" window h)" "358" "window-snap" "bottom height"
check_eq "$(jget "$REPLY" window snap)" "bottom" "window-snap" "bottom snap zone"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=1278 h=358" "$BEFORE" "bottom-half configure"
# top maximizes (the documented exception — both reference OSes
# maximize on a top-edge drag), and records no snap
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=1278 h=758")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"top\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "snap top ok"
check_eq "$(jget "$REPLY" window maximized)" "true" "window-snap" "top maximizes"
check_eq "$(jget "$REPLY" window snap)" "" "window-snap" "top records no snap"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=1278 h=758" "$BEFORE" "maximized configure"
# restore returns to the bottom-half geometry it was maximized from
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "restore ok"
check_eq "$(jget "$REPLY" window maximized)" "false" "window-snap" "unmaximized flag"
check_eq "$(jget "$REPLY" window x)" "1" "window-snap" "restored x"
check_eq "$(jget "$REPLY" window y)" "441" "window-snap" "restored y"
check_eq "$(jget "$REPLY" window w)" "1278" "window-snap" "restored width"
check_eq "$(jget "$REPLY" window h)" "358" "window-snap" "restored height"
# top-right quarter, then un-snap restores the pre-snap geometry
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=358")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"top-right\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "snap top-right ok"
check_eq "$(jget "$REPLY" window x)" "641" "window-snap" "top-right x"
check_eq "$(jget "$REPLY" window y)" "41" "window-snap" "top-right y"
check_eq "$(jget "$REPLY" window w)" "638" "window-snap" "top-right width"
check_eq "$(jget "$REPLY" window h)" "358" "window-snap" "top-right height"
check_eq "$(jget "$REPLY" window snap)" "top-right" "window-snap" "top-right snap zone"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=358" "$BEFORE" "quarter configure"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-unsnap\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "unsnap ok"
check_eq "$(jget "$REPLY" window x)" "1" "window-snap" "unsnapped x"
check_eq "$(jget "$REPLY" window y)" "441" "window-snap" "unsnapped y"
check_eq "$(jget "$REPLY" window w)" "1278" "window-snap" "unsnapped width"
check_eq "$(jget "$REPLY" window h)" "358" "window-snap" "unsnapped height"
check_eq "$(jget "$REPLY" window snap)" "" "window-snap" "no snap zone after unsnap"
# un-snap of a floating window is an ok no-op
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-unsnap\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "unsnap of a floating window is ok"
# errors
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"runtime:999999\", \"direction\": \"left\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "window-snap" "unknown session refused"
check_eq "$(jget "$REPLY" error)" "unknown window" "window-snap" "unknown window error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "window-snap" "missing direction refused"
check_eq "$(jget "$REPLY" error)" "malformed request" "window-snap" "missing direction error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"diagonal\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "window-snap" "unknown direction refused"
check_eq "$(jget "$REPLY" error)" "malformed request" "window-snap" "unknown direction error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-maximize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "maximize for the refusal case ok"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_SESSION\", \"direction\": \"left\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "window-snap" "snap of a maximized window refused"
check_eq "$(jget "$REPLY" error)" "window maximized" "window-snap" "maximized refusal error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-snap" "restore after the refusal case ok"
end_case "window-snap"

# --- 5. window-tile ---------------------------------------------------------
HOLDER_B_LOG="$WORK/boot1/holder-b.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" holder \
    >"$HOLDER_B_LOG" 2>&1 &
HOLDER_B_PID=$!
echo "$HOLDER_B_PID" >"$WORK/boot1/holder-b.pid"
wait_for "$HOLDER_B_LOG" "WINDOW-OPS READY pid=$HOLDER_B_PID" "holder B READY"
HOLDER_B_SESSION="runtime:$HOLDER_B_PID"
HOLDER_C_LOG="$WORK/boot1/holder-c.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" holder \
    >"$HOLDER_C_LOG" 2>&1 &
HOLDER_C_PID=$!
echo "$HOLDER_C_PID" >"$WORK/boot1/holder-c.pid"
wait_for "$HOLDER_C_LOG" "WINDOW-OPS READY pid=$HOLDER_C_PID" "holder C READY"
HOLDER_C_SESSION="runtime:$HOLDER_C_PID"
sleep 1

begin_case
# Three windows tile two-over-one, in workspace order (A, B, C).
BEFORE_A="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=358")"
BEFORE_B="$(count_matches "$HOLDER_B_LOG" "CONFIGURE w=638 h=358")"
BEFORE_C="$(count_matches "$HOLDER_C_LOG" "CONFIGURE w=1278 h=358")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-tile\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-tile" "tile ok"
check_eq "$(jget "$REPLY" windows)" "3" "window-tile" "three tiled windows"
check_eq "$(jget "$REPLY" windows 0 session)" "$HOLDER_SESSION" "window-tile" "first tiled window is A"
check_eq "$(jget "$REPLY" windows 0 x)" "1" "window-tile" "A x"
check_eq "$(jget "$REPLY" windows 0 y)" "41" "window-tile" "A y"
check_eq "$(jget "$REPLY" windows 0 w)" "638" "window-tile" "A width"
check_eq "$(jget "$REPLY" windows 0 h)" "358" "window-tile" "A height"
check_eq "$(jget "$REPLY" windows 1 session)" "$HOLDER_B_SESSION" "window-tile" "second tiled window is B"
check_eq "$(jget "$REPLY" windows 1 x)" "641" "window-tile" "B x"
check_eq "$(jget "$REPLY" windows 1 y)" "41" "window-tile" "B y"
check_eq "$(jget "$REPLY" windows 1 w)" "638" "window-tile" "B width"
check_eq "$(jget "$REPLY" windows 1 h)" "358" "window-tile" "B height"
check_eq "$(jget "$REPLY" windows 2 session)" "$HOLDER_C_SESSION" "window-tile" "third tiled window is C"
check_eq "$(jget "$REPLY" windows 2 x)" "1" "window-tile" "C x"
check_eq "$(jget "$REPLY" windows 2 y)" "441" "window-tile" "C y"
check_eq "$(jget "$REPLY" windows 2 w)" "1278" "window-tile" "C width"
check_eq "$(jget "$REPLY" windows 2 h)" "358" "window-tile" "C height"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=358" "$BEFORE_A" "A tiled configure"
wait_for_new "$HOLDER_B_LOG" "CONFIGURE w=638 h=358" "$BEFORE_B" "B tiled configure"
wait_for_new "$HOLDER_C_LOG" "CONFIGURE w=1278 h=358" "$BEFORE_C" "C tiled configure"
# A minimized window is skipped: tile again with C minimized and the
# two visible windows split the work area in halves.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-minimize\", \"session\": \"$HOLDER_C_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-tile" "minimize C ok"
BEFORE_A="$(count_matches "$HOLDER_LOG" "CONFIGURE w=638 h=758")"
BEFORE_B="$(count_matches "$HOLDER_B_LOG" "CONFIGURE w=638 h=758")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-tile\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-tile" "tile with C minimized ok"
check_eq "$(jget "$REPLY" windows)" "2" "window-tile" "two tiled windows"
check_eq "$(jget "$REPLY" windows 0 session)" "$HOLDER_SESSION" "window-tile" "first tiled window is A"
check_eq "$(jget "$REPLY" windows 0 x)" "1" "window-tile" "A x (left half)"
check_eq "$(jget "$REPLY" windows 0 y)" "41" "window-tile" "A y (left half)"
check_eq "$(jget "$REPLY" windows 0 w)" "638" "window-tile" "A width (left half)"
check_eq "$(jget "$REPLY" windows 0 h)" "758" "window-tile" "A height (left half)"
check_eq "$(jget "$REPLY" windows 1 session)" "$HOLDER_B_SESSION" "window-tile" "second tiled window is B"
check_eq "$(jget "$REPLY" windows 1 x)" "641" "window-tile" "B x (right half)"
check_eq "$(jget "$REPLY" windows 1 y)" "41" "window-tile" "B y (right half)"
check_eq "$(jget "$REPLY" windows 1 w)" "638" "window-tile" "B width (right half)"
check_eq "$(jget "$REPLY" windows 1 h)" "758" "window-tile" "B height (right half)"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=638 h=758" "$BEFORE_A" "A half configure"
wait_for_new "$HOLDER_B_LOG" "CONFIGURE w=638 h=758" "$BEFORE_B" "B half configure"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_C_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "window-tile" "restore C ok"
check_eq "$(jget "$REPLY" window minimized)" "false" "window-tile" "C unminimized flag"
end_case "window-tile"

# --- 6. persistent tiling mode + snap/move/resize animations ----------------
# State here: A left half, B right half, C restored at the bottom
# cell (1,441 1278x358). Enabling tiling captures those as the
# pre-tile geometry and re-tiles three two-over-one.
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"tiling-state\"}")"
check_eq "$(jget "$REPLY" tiling)" "false" "tiling-mode" "starts floating"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"tiling-mode\", \"enabled\": true}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "enable ok"
check_eq "$(jget "$REPLY" tiling)" "true" "tiling-mode" "enabled"
check_eq "$(jget "$REPLY" windows)" "3" "tiling-mode" "three windows reported"
check_eq "$(jget "$REPLY" windows 0 tiled)" "true" "tiling-mode" "A tiled"
check_eq "$(jget "$REPLY" windows 0 tiling)" "true" "tiling-mode" "A workspace tiling"
check_eq "$(jget "$REPLY" windows 0 h)" "358" "tiling-mode" "A back to quarter height"
check_eq "$(jget "$REPLY" windows 2 w)" "1278" "tiling-mode" "C full-width bottom"
check_contains "$COMPOSITOR_LOG1" "TILING MODE workspace=0 enabled=true" "tiling-mode" "mode marker"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=tile" "tiling-mode" "tile eases"
sleep 1
# Minimizing re-tiles automatically — no window-tile call.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-minimize\", \"session\": \"$HOLDER_C_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "minimize C ok"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window h)" "758" "tiling-mode" "A expands to half on minimize"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_C_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "restore C ok"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window h)" "358" "tiling-mode" "A back to quarter on restore"
# window-float takes A out (B/C halves), and back in.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-float\", \"session\": \"$HOLDER_SESSION\", \"floating\": true}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "float A ok"
check_eq "$(jget "$REPLY" window tiled)" "false" "tiling-mode" "A no longer tiled"
check_eq "$(jget "$REPLY" window floating)" "true" "tiling-mode" "A floating exception"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_B_SESSION\"")"
check_eq "$(jget "$REPLY" window x)" "1" "tiling-mode" "B takes left half"
check_eq "$(jget "$REPLY" window h)" "758" "tiling-mode" "B half height"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-float\", \"session\": \"$HOLDER_SESSION\", \"floating\": false}")"
check_eq "$(jget "$REPLY" window tiled)" "true" "tiling-mode" "A re-joins"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_B_SESSION\"")"
check_eq "$(jget "$REPLY" window x)" "641" "tiling-mode" "B back to right quarter"
# An explicit move floats B (eased); A/C close the gap in halves.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$HOLDER_B_SESSION\", \"x\": 200, \"y\": 150}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "move B ok"
check_eq "$(jget "$REPLY" window x)" "200" "tiling-mode" "B moved x"
check_eq "$(jget "$REPLY" window floating)" "true" "tiling-mode" "move floats B"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=move" "tiling-mode" "move eases"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window h)" "758" "tiling-mode" "A half after B floats"
# Resize and snap ease too; unsnap returns to the moved geometry.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-resize\", \"session\": \"$HOLDER_B_SESSION\", \"w\": 800, \"h\": 600}")"
check_eq "$(jget "$REPLY" window w)" "800" "tiling-mode" "B resized"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=resize" "tiling-mode" "resize eases"
sleep 1
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-snap\", \"session\": \"$HOLDER_B_SESSION\", \"direction\": \"left\"}")"
check_eq "$(jget "$REPLY" window snap)" "left" "tiling-mode" "B snapped left"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=snap" "tiling-mode" "snap eases"
sleep 1
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-unsnap\", \"session\": \"$HOLDER_B_SESSION\"}")"
check_eq "$(jget "$REPLY" window x)" "200" "tiling-mode" "unsnap restores moved x"
check_eq "$(jget "$REPLY" window w)" "800" "tiling-mode" "unsnap restores resized w"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=unsnap" "tiling-mode" "unsnap eases"
sleep 1
# A new window auto-tiles (A/C/B-floating + D managed = A, C, D in
# workspace order: A left quarter, C right quarter, D bottom), and
# its close re-tiles back to halves.
HOLDER_D_LOG="$WORK/boot1/holder-d.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" holder-close \
    >"$HOLDER_D_LOG" 2>&1 &
HOLDER_D_PID=$!
echo "$HOLDER_D_PID" >"$WORK/boot1/holder-d.pid"
wait_for "$HOLDER_D_LOG" "WINDOW-OPS READY pid=$HOLDER_D_PID" "holder D READY"
HOLDER_D_SESSION="runtime:$HOLDER_D_PID"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_D_SESSION\"")"
check_eq "$(jget "$REPLY" window tiled)" "true" "tiling-mode" "new window auto-tiles"
check_eq "$(jget "$REPLY" window y)" "441" "tiling-mode" "D bottom cell"
check_eq "$(jget "$REPLY" window w)" "1278" "tiling-mode" "D full-width bottom"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"close\", \"session\": \"$HOLDER_D_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "tiling-mode" "close D ok"
sleep 2
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window h)" "758" "tiling-mode" "A half again after D closes"
# Disabling restores managed pre-tile geometry (A left half, C
# bottom cell); B keeps the floating geometry the user gave it.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"tiling-mode\", \"enabled\": false}")"
check_eq "$(jget "$REPLY" tiling)" "false" "tiling-mode" "disabled"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_C_SESSION\"")"
check_eq "$(jget "$REPLY" window y)" "441" "tiling-mode" "C pre-tile y restored"
check_eq "$(jget "$REPLY" window w)" "1278" "tiling-mode" "C pre-tile width restored"
check_eq "$(jget "$REPLY" window tiling)" "false" "tiling-mode" "workspace floating again"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_B_SESSION\"")"
check_eq "$(jget "$REPLY" window x)" "200" "tiling-mode" "B keeps floating geometry"
# Errors: negative index, missing floating field.
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"tiling-mode\", \"index\": -1}")"
check_eq "$(jget "$REPLY" error)" "malformed request" "tiling-mode" "negative index refused"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-float\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" error)" "malformed request" "tiling-mode" "missing floating refused"
end_case "tiling-mode"

# --- Shutdown ---------------------------------------------------------------
stop_stack "$WORK/boot1"

echo "tiling-check: $PASS_COUNT passed, $FAIL_COUNT failed"
[ "$FAIL_COUNT" -eq 0 ]
