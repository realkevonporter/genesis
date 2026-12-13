#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# drag-drop-check.sh — the drag-and-drop check (Phase C11).
#
# Boots the nested compositor under a headless parent compositor and
# proves the drag-and-drop policy with real Wayland clients
# (drag-drop-client.c) against the nested backend's single output
# (1280x800, SEVYN-1). The source is a red holder at content (1,41)
# (frame (0,0)); the target is a green holder moved to content
# (700,100) (frame (699,59,402,342)); the dock is a bottom-anchored
# layer surface 1280x64 (y 736..800, namespace sevyn-test-dock).
# Every holder is explicitly window-moved after mapping (the cascade
# drifts when a holder is restarted), so the coordinates below are
# exact, not cascade-dependent.
#
#   1. drag-between-apps  drag (200,200) -> (900,300): DRAG STARTED
#                         (mime=text/plain,application/x-sevyn-test-
#                         drag icon=yes), DRAG TARGET surface=<green
#                         id>, mid-drag the violet highlight at the
#                         target frame's top edge (900,60) + the
#                         magenta icon at the pointer+(20,20)
#                         (920,320); on release the target logs DND
#                         DROP + DND RECEIVED bytes=10 text=hello-
#                         drag, the source logs DND DROP PERFORMED +
#                         DND FINISHED, the compositor logs DRAG
#                         DROPPED target=<green id> validated=true,
#                         and a post-drop capture is clean (no
#                         highlight, no icon).
#   2. drag-to-dock       drag (200,200) -> (640,768): DRAG TARGET
#                         surface=layer=sevyn-test-dock, mid-drag the
#                         violet highlight at the dock's top edge
#                         (640,737) + the magenta icon (660,788); on
#                         release the dock logs DND DROP + DND
#                         RECEIVED, the source logs DND DROP
#                         PERFORMED + DND FINISHED, DRAG DROPPED
#                         target=layer=sevyn-test-dock validated=true.
#   3. drag-no-accept     the green target restarts with --no-accept:
#                         DND ENTER arrives, no DND ACCEPT, no DND
#                         DROP; the source logs DND SOURCE CANCELLED;
#                         DRAG DROPPED target=<green id>
#                         validated=false. (The green holder restarts
#                         as a normal target afterwards.)
#   4. drag-no-icon       the red source restarts with --no-icon:
#                         DRAG STARTED icon=no, mid-drag the violet
#                         highlight is present (900,60) but the icon
#                         is not ((920,320) is green content); the
#                         drop still validates (DND RECEIVED + DND
#                         FINISHED, validated=true). (The red holder
#                         restarts with an icon afterwards.)
#   5. drag-empty-space   drag (200,200) -> (900,300) -> (1200,700):
#                         the target becomes green, then clears to
#                         (none) when the pointer leaves it (DRAG
#                         TARGET surface=(none)); mid-drag the magenta
#                         icon is at (1220,720) with no violet
#                         highlight anywhere near; on release DRAG
#                         DROPPED target=(none) validated=false and
#                         no client logs a DROP.
#   6. drag-same-window   drag (200,200) -> (300,250) inside red:
#                         DRAG TARGET surface=<red id>, mid-drag the
#                         violet highlight at red's frame top edge
#                         (200,1) + the magenta icon (320,270); on
#                         release red logs DND ENTER + DND DROP + DND
#                         RECEIVED + DND DROP PERFORMED + DND
#                         FINISHED (same-client drop), DRAG DROPPED
#                         target=<red id> validated=true.
#
# Coordinates: the drag is split so a case can observe the highlight
# and the icon between the move and the release (drag_start presses,
# drag_step moves in steps, drag_end releases). The script's
# mousemove_to converts compositor points to X points: the nested
# compositor window is a Wayland surface inside Weston's single X
# window, so xdotool coordinates are X coordinates — Weston's title
# bar over the compositor content shifts Y by +30 (measured
# 2026-12-04, see capture-check.sh; no X shift).
#
#   7. drag-server        press held on red's frame, bridge drag-start
#                         (text/plain "hello-server", copy): SERVER
#                         DRAG STARTED, drag to green, highlight +
#                         SERVER DRAG ACCEPTED, release: green DND
#                         RECEIVED bytes=12 text=hello-server,
#                         SERVER DRAG DROPPED + FINISHED, drag-state
#                         back to inactive. A drag-start with no
#                         press held refuses ("no press held").
#
# What this check does NOT prove: drag-and-drop on a real display
# (the GF65 + real-pointer proof is owed after merge — drag feel, the
# icon tracking at 60 fps, a drop onto the real dock / desktop /
# Files) or the Shell side beyond the bridge op itself.
#
# The parent stack is the same as always-on-top-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/drag-drop-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_DRAG_DROP_CLIENT_SRC path to drag-drop-client.c
#                          (default: compositor/tests/drag-drop-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   DRAG_DROP_TIMEOUT     seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_DRAG_DROP_CLIENT_SRC:-compositor/tests/drag-drop-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${DRAG_DROP_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-drag-drop-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "drag-drop-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "drag-drop-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "drag-drop-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "drag-drop-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "drag-drop-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-drag-drop-clien[t]" 2>/dev/null || true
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
# occurrence. The plain wait_for matches stale lines: a DRAG DROPPED
# from an earlier case would match at once and the script would race
# ahead of the drag it actually needs. The caller snapshots `before`
# with count_matches BEFORE the op that triggers the event.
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

# check_absent <file> <pattern> <case> <what>: ledger when present.
check_absent() {
    if grep -q -- "$2" "$1" 2>/dev/null; then
        CASE_FAIL=1
        ledger_fail "$3" "$4: pattern [$2] found in $1, expected absent"
        return 1
    fi
    return 0
}

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + 30 ))"
}

# --- Drag helpers -----------------------------------------------------------
# The drag is split so a case can observe the highlight and the icon
# between the move and the release: drag_start presses, drag_step
# moves in steps, drag_end releases.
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
# "false" for booleans, "" when missing).
cat >"$WORK/jget.py" <<'PYEOF'
import json
import sys

d = json.loads(sys.argv[1])
for k in sys.argv[2:]:
    if isinstance(d, dict):
        d = d.get(k, "")
    else:
        d = ""
if isinstance(d, bool):
    print("true" if d else "false")
elif d is None:
    print("")
else:
    print(d)
PYEOF

jget() {
    python3 "$WORK/jget.py" "$1" "${@:2}"
}

# --- Bridge helper ----------------------------------------------------------
# bridge.py <socket> <raw-line>: send one request line, print the reply
# line (waits up to 10 s; the capture reply is deferred one loop
# iteration). Exits 1 with "EOF (no reply)" when the peer closes
# without answering. The compositor also pushes async events on the
# bridge (e.g. a `focus-changed` event when a window gains focus):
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

# --- PNG pixel helper -------------------------------------------------------
# pixel.py <png> <x> <y>: print "r g b" for one pixel. Stdlib only
# (zlib + struct): parses IHDR, concatenates IDAT, decompresses, and
# undoes all five PNG filter types. Asserts the shape the compositor's
# png-crate encoder writes (8-bit RGBA, non-interlaced).
cat >"$WORK/pixel.py" <<'PYEOF'
import struct
import sys
import zlib


def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos = 8
    idat = b""
    w = h = None
    while pos < len(data):
        (ln,) = struct.unpack(">I", data[pos:pos + 4])
        typ = data[pos + 4:pos + 8]
        chunk = data[pos + 8:pos + 8 + ln]
        if typ == b"IHDR":
            w, h, bitdepth, ctype, _comp, _filt, inter = struct.unpack(
                ">IIBBBBB", chunk
            )
            assert bitdepth == 8 and ctype == 6 and inter == 0, (
                f"unsupported PNG bitdepth={bitdepth} ctype={ctype} inter={inter}"
            )
        elif typ == b"IDAT":
            idat += chunk
        elif typ == b"IEND":
            break
        pos += 12 + ln
    raw = zlib.decompress(idat)
    stride = w * 4
    out = bytearray(w * h * 4)
    prev = bytearray(stride)
    p = 0
    for y in range(h):
        f = raw[p]
        p += 1
        line = bytearray(raw[p:p + stride])
        p += stride
        if f == 1:
            for i in range(4, stride):
                line[i] = (line[i] + line[i - 4]) & 0xFF
        elif f == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 0xFF
        elif f == 3:
            for i in range(stride):
                a = line[i - 4] if i >= 4 else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif f == 4:
            for i in range(stride):
                a = line[i - 4] if i >= 4 else 0
                b = prev[i]
                c = prev[i - 4] if i >= 4 else 0
                pa = abs(b - c)
                pb = abs(a - c)
                pc = abs(a + b - 2 * c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 0xFF
        out[y * stride:(y + 1) * stride] = line
        prev = line
    return w, h, out


w, h, px = read_png(sys.argv[1])
x, y = int(sys.argv[2]), int(sys.argv[3])
i = (y * w + x) * 4
print(px[i], px[i + 1], px[i + 2])
PYEOF

# pixel_is <png> <x> <y> <kind> <case> <what>: the pixel is that kind.
# red/green/blue: the named channel >= 200, the others <= 50.
# violet: the drop highlight (#5B5BD6) — r 70-115, g 70-115,
# b 190-235. magenta: the drag icon — r >= 200, g <= 50, b >= 200.
# not-violet: the pixel is outside the violet range (no highlight).
pixel_is() {
    local rgb r g b
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    case "$4" in
        red)   [ "$r" -ge 200 ] && [ "$g" -le 50 ] && [ "$b" -le 50 ] ;;
        green) [ "$g" -ge 200 ] && [ "$r" -le 50 ] && [ "$b" -le 50 ] ;;
        blue)  [ "$b" -ge 200 ] && [ "$r" -le 50 ] && [ "$g" -le 50 ] ;;
        violet) [ "$r" -ge 70 ] && [ "$r" -le 115 ] && [ "$g" -ge 70 ] && [ "$g" -le 115 ] && [ "$b" -ge 190 ] && [ "$b" -le 235 ] ;;
        magenta) [ "$r" -ge 200 ] && [ "$g" -le 50 ] && [ "$b" -ge 200 ] ;;
        not-violet) ! { [ "$r" -ge 70 ] && [ "$r" -le 115 ] && [ "$g" -ge 70 ] && [ "$g" -le 115 ] && [ "$b" -ge 190 ] && [ "$b" -le 235 ]; } ;;
    esac || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: expected $4, got ($r,$g,$b)"
        return 1
    }
    return 0
}

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
LAYER_SHELL_XML="/usr/share/wayland-protocols/unstable/wlr-layer-shell-unstable-v1.xml"
if [ ! -f "$LAYER_SHELL_XML" ]; then
    LAYER_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$LAYER_SHELL_XML" ] && [ -f "$LAYER_SHELL_XML" ] || fail "wlr-layer-shell-unstable-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner layer-shell client-header failed"
wayland-scanner private-code "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    || fail "wayland-scanner layer-shell private-code failed"
# One binary serves both modes (the dock mode is compiled in with
# -DHAVE_WLR_LAYER_SHELL; the holder mode does not need it).
gcc -DHAVE_WLR_LAYER_SHELL -o "$WORK/sevyn-drag-drop-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "drag-drop client build failed"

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

# capture1 <path>: screencopy boot 1's scene to a PNG.
capture1() {
    local reply
    reply="$(bridge1 "{\"v\": 1, \"op\": \"capture\", \"path\": \"$1\"}")" || fail "capture bridge failed"
    [ "$(jget "$reply" ok)" = "true" ] || fail "capture failed: $reply"
    sleep 0.5
    [ -f "$1" ] || fail "capture PNG missing: $1"
}

# wstatus1 <address-json-fragment>: window-status reply on boot 1.
wstatus1() {
    bridge1 "{\"v\": 1, \"op\": \"window-status\", $1}"
}

# move_holder <session> <x> <y> <case>: window-move the holder to the
# content location, verified by window-status. Returns the surface id
# on stdout (the registry id, for the DRAG TARGET marker match).
move_holder() {
    local session="$1" x="$2" y="$3" case="$4"
    local reply
    reply="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$session\", \"x\": $x, \"y\": $y}")" || fail "window-move bridge failed"
    [ "$(jget "$reply" ok)" = "true" ] || fail "window-move failed: $reply"
    sleep 0.5
    reply="$(wstatus1 "\"session\": \"$session\"")"
    check_eq "$(jget "$reply" window x)" "$x" "$case" "holder content x after move"
    check_eq "$(jget "$reply" window y)" "$y" "$case" "holder content y after move"
    jget "$reply" window surface_id
}

# start_holder <color> <log-name> [flags...]: map one holder window;
# sets HOLDER_PID / HOLDER_SESSION / HOLDER_LOG for the caller.
start_holder() {
    local color="$1" log_name="$2"
    shift 2
    local holder_log="$WORK/boot1/$log_name.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-drag-drop-client" holder "$color" "$@" \
        >"$holder_log" 2>&1 &
    HOLDER_PID=$!
    echo "$HOLDER_PID" >"$WORK/boot1/$log_name.pid"
    wait_for "$holder_log" "DND READY pid=$HOLDER_PID" "$log_name READY"
    HOLDER_SESSION="runtime:$HOLDER_PID"
    HOLDER_LOG="$holder_log"
    sleep 1
}

# kill_holder <pid>: terminate a holder and wait for it to exit.
kill_holder() {
    local pid="$1"
    kill "$pid" 2>/dev/null || true
    local deadline=$((SECONDS + 10))
    while kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    kill -0 "$pid" 2>/dev/null && fail "holder $pid did not exit"
    sleep 0.5
}

# start_dock: map the dock layer surface; sets DOCK_PID / DOCK_LOG.
start_dock() {
    local dock_log="$WORK/boot1/dock.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-drag-drop-client" dock \
        >"$dock_log" 2>&1 &
    DOCK_PID=$!
    echo "$DOCK_PID" >"$WORK/boot1/dock.pid"
    wait_for "$dock_log" "DOCK READY pid=$DOCK_PID" "dock READY"
    DOCK_LOG="$dock_log"
    sleep 1
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The holders + dock -----------------------------------------------------
# Red first (source), green second (target), dock last. Each holder is
# explicitly moved: red to content (1,41) (frame (0,0)), green to
# content (700,100) (frame (699,59,402,342)).
start_holder red holder-a
A_PID="$HOLDER_PID"; A_SESSION="$HOLDER_SESSION"; A_LOG="$HOLDER_LOG"
A_ID="$(move_holder "$A_SESSION" 1 41 "setup")"
start_holder green holder-b
B_PID="$HOLDER_PID"; B_SESSION="$HOLDER_SESSION"; B_LOG="$HOLDER_LOG"
B_ID="$(move_holder "$B_SESSION" 700 100 "setup")"
start_dock

# --- 1. drag-between-apps ---------------------------------------------------
begin_case
BEFORE_STARTED="$(count_matches "$COMPOSITOR_LOG1" "DRAG STARTED mime=text/plain,application/x-sevyn-test-drag icon=yes")"
BEFORE_TARGET="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID")"
BEFORE_ENTER="$(count_matches "$B_LOG" "DND ENTER")"
BEFORE_DROP="$(count_matches "$B_LOG" "DND DROP")"
BEFORE_RECEIVED="$(count_matches "$B_LOG" "DND RECEIVED bytes=10 text=hello-drag")"
BEFORE_PERFORMED="$(count_matches "$A_LOG" "DND DROP PERFORMED")"
BEFORE_FINISHED="$(count_matches "$A_LOG" "DND FINISHED")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=true")"
drag_start 200 200
wait_for_new "$COMPOSITOR_LOG1" "DRAG STARTED mime=text/plain,application/x-sevyn-test-drag icon=yes" "$BEFORE_STARTED" "DRAG STARTED"
drag_step 200 200 900 300
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID" "$BEFORE_TARGET" "DRAG TARGET green"
wait_for_new "$B_LOG" "DND ENTER" "$BEFORE_ENTER" "target ENTER"
capture1 "$WORK/boot1/drag-apps-mid.png"
pixel_is "$WORK/boot1/drag-apps-mid.png" 900 60 violet "drag-between-apps" "violet highlight at the target frame top edge"
pixel_is "$WORK/boot1/drag-apps-mid.png" 920 320 magenta "drag-between-apps" "magenta icon at the pointer+(20,20)"
drag_end
wait_for_new "$B_LOG" "DND DROP" "$BEFORE_DROP" "target DROP"
wait_for_new "$B_LOG" "DND RECEIVED bytes=10 text=hello-drag" "$BEFORE_RECEIVED" "target RECEIVED"
wait_for_new "$A_LOG" "DND DROP PERFORMED" "$BEFORE_PERFORMED" "source DROP PERFORMED"
wait_for_new "$A_LOG" "DND FINISHED" "$BEFORE_FINISHED" "source FINISHED"
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=true" "$BEFORE_DROPPED" "DRAG DROPPED validated"
capture1 "$WORK/boot1/drag-apps-after.png"
pixel_is "$WORK/boot1/drag-apps-after.png" 900 60 not-violet "drag-between-apps" "no highlight after the drop"
pixel_is "$WORK/boot1/drag-apps-after.png" 920 320 green "drag-between-apps" "green content, no icon, after the drop"
end_case "drag-between-apps"

# --- 2. drag-to-dock --------------------------------------------------------
begin_case
BEFORE_TARGET="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=layer=sevyn-test-dock")"
BEFORE_ENTER="$(count_matches "$DOCK_LOG" "DND ENTER")"
BEFORE_DROP="$(count_matches "$DOCK_LOG" "DND DROP")"
BEFORE_RECEIVED="$(count_matches "$DOCK_LOG" "DND RECEIVED bytes=10 text=hello-drag")"
BEFORE_PERFORMED="$(count_matches "$A_LOG" "DND DROP PERFORMED")"
BEFORE_FINISHED="$(count_matches "$A_LOG" "DND FINISHED")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=layer=sevyn-test-dock validated=true")"
drag_start 200 200
drag_step 200 200 640 768
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=layer=sevyn-test-dock" "$BEFORE_TARGET" "DRAG TARGET dock"
wait_for_new "$DOCK_LOG" "DND ENTER" "$BEFORE_ENTER" "dock ENTER"
capture1 "$WORK/boot1/drag-dock-mid.png"
pixel_is "$WORK/boot1/drag-dock-mid.png" 640 737 violet "drag-to-dock" "violet highlight at the dock top edge"
pixel_is "$WORK/boot1/drag-dock-mid.png" 660 788 magenta "drag-to-dock" "magenta icon at the pointer+(20,20)"
drag_end
wait_for_new "$DOCK_LOG" "DND DROP" "$BEFORE_DROP" "dock DROP"
wait_for_new "$DOCK_LOG" "DND RECEIVED bytes=10 text=hello-drag" "$BEFORE_RECEIVED" "dock RECEIVED"
wait_for_new "$A_LOG" "DND DROP PERFORMED" "$BEFORE_PERFORMED" "source DROP PERFORMED"
wait_for_new "$A_LOG" "DND FINISHED" "$BEFORE_FINISHED" "source FINISHED"
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=layer=sevyn-test-dock validated=true" "$BEFORE_DROPPED" "DRAG DROPPED validated"
end_case "drag-to-dock"

# --- 3. drag-no-accept ------------------------------------------------------
# The green target restarts with --no-accept, moved back to (700,100).
kill_holder "$B_PID"
start_holder green holder-b-noaccept --no-accept
B_PID="$HOLDER_PID"; B_SESSION="$HOLDER_SESSION"; B_LOG="$HOLDER_LOG"
B_ID="$(move_holder "$B_SESSION" 700 100 "drag-no-accept")"
begin_case
BEFORE_ENTER="$(count_matches "$B_LOG" "DND ENTER")"
BEFORE_CANCELLED="$(count_matches "$A_LOG" "DND SOURCE CANCELLED")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=false")"
drag_start 200 200
drag_step 200 200 900 300
wait_for_new "$B_LOG" "DND ENTER" "$BEFORE_ENTER" "target ENTER (no-accept)"
drag_end
wait_for_new "$A_LOG" "DND SOURCE CANCELLED" "$BEFORE_CANCELLED" "source CANCELLED"
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=false" "$BEFORE_DROPPED" "DRAG DROPPED not validated"
check_absent "$B_LOG" "DND DROP" "drag-no-accept" "no DROP without accept"
check_absent "$B_LOG" "DND ACCEPT" "drag-no-accept" "no ACCEPT with --no-accept"
check_absent "$B_LOG" "DND RECEIVED" "drag-no-accept" "no RECEIVED without accept"
end_case "drag-no-accept"
# The green target restarts as a normal target for the later cases.
kill_holder "$B_PID"
start_holder green holder-b
B_PID="$HOLDER_PID"; B_SESSION="$HOLDER_SESSION"; B_LOG="$HOLDER_LOG"
B_ID="$(move_holder "$B_SESSION" 700 100 "drag-no-accept")"

# --- 4. drag-no-icon --------------------------------------------------------
# The red source restarts with --no-icon, moved back to (1,41).
kill_holder "$A_PID"
start_holder red holder-a-noicon --no-icon
A_PID="$HOLDER_PID"; A_SESSION="$HOLDER_SESSION"; A_LOG="$HOLDER_LOG"
A_ID="$(move_holder "$A_SESSION" 1 41 "drag-no-icon")"
begin_case
BEFORE_STARTED="$(count_matches "$COMPOSITOR_LOG1" "DRAG STARTED mime=text/plain,application/x-sevyn-test-drag icon=no")"
BEFORE_TARGET="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID")"
BEFORE_RECEIVED="$(count_matches "$B_LOG" "DND RECEIVED bytes=10 text=hello-drag")"
BEFORE_FINISHED="$(count_matches "$A_LOG" "DND FINISHED")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=true")"
drag_start 200 200
wait_for_new "$COMPOSITOR_LOG1" "DRAG STARTED mime=text/plain,application/x-sevyn-test-drag icon=no" "$BEFORE_STARTED" "DRAG STARTED icon=no"
drag_step 200 200 900 300
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID" "$BEFORE_TARGET" "DRAG TARGET green"
capture1 "$WORK/boot1/drag-noicon-mid.png"
pixel_is "$WORK/boot1/drag-noicon-mid.png" 900 60 violet "drag-no-icon" "violet highlight without an icon"
pixel_is "$WORK/boot1/drag-noicon-mid.png" 920 320 green "drag-no-icon" "green content, no icon, at the pointer+(20,20)"
drag_end
wait_for_new "$B_LOG" "DND RECEIVED bytes=10 text=hello-drag" "$BEFORE_RECEIVED" "target RECEIVED"
wait_for_new "$A_LOG" "DND FINISHED" "$BEFORE_FINISHED" "source FINISHED"
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=$B_ID validated=true" "$BEFORE_DROPPED" "DRAG DROPPED validated"
end_case "drag-no-icon"
# The red source restarts with an icon for the later cases.
kill_holder "$A_PID"
start_holder red holder-a
A_PID="$HOLDER_PID"; A_SESSION="$HOLDER_SESSION"; A_LOG="$HOLDER_LOG"
A_ID="$(move_holder "$A_SESSION" 1 41 "drag-no-icon")"

# --- 5. drag-empty-space ----------------------------------------------------
# Two legs: over green first (the target becomes green), then out to
# empty space (the target clears to (none) — the marker fires only
# on a change, so a direct drag to empty space would log no target
# line at all).
begin_case
BEFORE_TARGET_GREEN="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID")"
BEFORE_TARGET_NONE="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=(none)")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=(none) validated=false")"
BEFORE_DROP_B="$(count_matches "$B_LOG" "DND DROP")"
BEFORE_DROP_A="$(count_matches "$A_LOG" "DND DROP")"
drag_start 200 200
drag_step 200 200 900 300
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=$B_ID" "$BEFORE_TARGET_GREEN" "DRAG TARGET green"
drag_step 900 300 1200 700
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=(none)" "$BEFORE_TARGET_NONE" "DRAG TARGET (none)"
capture1 "$WORK/boot1/drag-empty-mid.png"
pixel_is "$WORK/boot1/drag-empty-mid.png" 1220 720 magenta "drag-empty-space" "magenta icon at the pointer+(20,20)"
pixel_is "$WORK/boot1/drag-empty-mid.png" 1150 650 not-violet "drag-empty-space" "no highlight over empty space"
drag_end
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=(none) validated=false" "$BEFORE_DROPPED" "DRAG DROPPED not validated"
# No client logged a NEW drop for this drag (the counts are unchanged
# since before it — the logs accumulate across cases, so absence is a
# count comparison, not a grep).
check_eq "$(count_matches "$B_LOG" "DND DROP")" "$BEFORE_DROP_B" "drag-empty-space" "no new DROP on green after leaving it"
check_eq "$(count_matches "$A_LOG" "DND DROP")" "$BEFORE_DROP_A" "drag-empty-space" "no new DROP on red either"
end_case "drag-empty-space"

# --- 6. drag-same-window ----------------------------------------------------
begin_case
BEFORE_TARGET="$(count_matches "$COMPOSITOR_LOG1" "DRAG TARGET surface=$A_ID")"
BEFORE_ENTER="$(count_matches "$A_LOG" "DND ENTER")"
BEFORE_DROP="$(count_matches "$A_LOG" "DND DROP")"
BEFORE_RECEIVED="$(count_matches "$A_LOG" "DND RECEIVED bytes=10 text=hello-drag")"
BEFORE_PERFORMED="$(count_matches "$A_LOG" "DND DROP PERFORMED")"
BEFORE_FINISHED="$(count_matches "$A_LOG" "DND FINISHED")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "DRAG DROPPED target=$A_ID validated=true")"
drag_start 200 200
drag_step 200 200 300 250
wait_for_new "$COMPOSITOR_LOG1" "DRAG TARGET surface=$A_ID" "$BEFORE_TARGET" "DRAG TARGET red"
wait_for_new "$A_LOG" "DND ENTER" "$BEFORE_ENTER" "same-client ENTER"
capture1 "$WORK/boot1/drag-same-mid.png"
pixel_is "$WORK/boot1/drag-same-mid.png" 200 1 violet "drag-same-window" "violet highlight at red's frame top edge"
pixel_is "$WORK/boot1/drag-same-mid.png" 320 270 magenta "drag-same-window" "magenta icon at the pointer+(20,20)"
drag_end
wait_for_new "$A_LOG" "DND DROP" "$BEFORE_DROP" "same-client DROP"
wait_for_new "$A_LOG" "DND RECEIVED bytes=10 text=hello-drag" "$BEFORE_RECEIVED" "same-client RECEIVED"
wait_for_new "$A_LOG" "DND DROP PERFORMED" "$BEFORE_PERFORMED" "same-client DROP PERFORMED"
wait_for_new "$A_LOG" "DND FINISHED" "$BEFORE_FINISHED" "same-client FINISHED"
wait_for_new "$COMPOSITOR_LOG1" "DRAG DROPPED target=$A_ID validated=true" "$BEFORE_DROPPED" "DRAG DROPPED validated"
end_case "drag-same-window"

# --- 7. drag-server ---------------------------------------------------------
# Server-initiated: press held on red's frame (the test dock client
# starts its own client drag on press, so it cannot stand in for
# the Shell here), the bridge starts the drag, green receives
# Genesis's payload.
begin_case
REPLY="$(bridge1 '{"v":1,"op":"drag-start","drag":{"items":[{"mime":"text/plain","data":"hello-server"}],"actions":["copy"]}}')"
check_eq "$(jget "$REPLY" ok)" "false" "drag-server" "drag-start with no press held refuses"
check_eq "$(jget "$REPLY" error)" "no press held" "drag-server" "refusal names the missing press"
BEFORE_STARTED="$(count_matches "$COMPOSITOR_LOG1" "SERVER DRAG STARTED mime=text/plain actions=copy")"
BEFORE_ACCEPTED="$(count_matches "$COMPOSITOR_LOG1" "SERVER DRAG ACCEPTED mime=text/plain")"
BEFORE_RECEIVED="$(count_matches "$B_LOG" "DND RECEIVED bytes=12 text=hello-server")"
BEFORE_DROPPED="$(count_matches "$COMPOSITOR_LOG1" "SERVER DRAG DROPPED target=$B_ID mime=text/plain action=copy")"
BEFORE_FINISHED="$(count_matches "$COMPOSITOR_LOG1" "SERVER DRAG FINISHED")"
drag_start 200 20
REPLY="$(bridge1 '{"v":1,"op":"drag-start","drag":{"items":[{"mime":"text/plain","data":"hello-server"}],"actions":["copy"]}}')"
check_eq "$(jget "$REPLY" ok)" "true" "drag-server" "drag-start with press held: $REPLY"
check_eq "$(jget "$REPLY" drag server)" "true" "drag-server" "reply reports the server drag"
wait_for_new "$COMPOSITOR_LOG1" "SERVER DRAG STARTED mime=text/plain actions=copy" "$BEFORE_STARTED" "SERVER DRAG STARTED"
drag_step 200 20 900 300
wait_for_new "$COMPOSITOR_LOG1" "SERVER DRAG ACCEPTED mime=text/plain" "$BEFORE_ACCEPTED" "SERVER DRAG ACCEPTED"
capture1 "$WORK/boot1/drag-server-mid.png"
pixel_is "$WORK/boot1/drag-server-mid.png" 900 60 violet "drag-server" "violet highlight on the server drag target"
drag_end
wait_for_new "$B_LOG" "DND RECEIVED bytes=12 text=hello-server" "$BEFORE_RECEIVED" "target RECEIVED server payload"
wait_for_new "$COMPOSITOR_LOG1" "SERVER DRAG DROPPED target=$B_ID mime=text/plain action=copy" "$BEFORE_DROPPED" "SERVER DRAG DROPPED"
wait_for_new "$COMPOSITOR_LOG1" "SERVER DRAG FINISHED" "$BEFORE_FINISHED" "SERVER DRAG FINISHED"
REPLY="$(bridge1 '{"v":1,"op":"drag-state"}')"
check_eq "$(jget "$REPLY" drag active)" "false" "drag-server" "drag-state inactive after finish"
check_eq "$(jget "$REPLY" drag server)" "false" "drag-server" "server payload cleared after finish"
end_case "drag-server"

stop_stack "$WORK/boot1"

if pgrep -f "sevyn-drag-drop-clien[t]" >/dev/null 2>&1; then
    fail "drag-drop client processes remain after compositor shutdown"
fi

echo "drag-drop-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "drag-drop-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "drag-drop-check: PASS — drag-and-drop proven (between apps, to the dock, refused without accept, no-icon, empty space, same window, server-initiated)"
