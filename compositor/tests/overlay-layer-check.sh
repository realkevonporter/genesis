#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# overlay-layer-check.sh — the overlay-layer (P9a) check.
#
# Boots the nested compositor under a headless parent compositor and
# proves the layer-shell Overlay contract the SevynOS AI overlay will
# rely on, with real Wayland clients (overlay-layer-client.c) against
# the nested backend's single output (1280x800, SEVYN-1). One red
# toplevel (1280x700, client area (1,41): the 40px title bar + 1px
# border sit above it) and one green Overlay layer surface (360x768,
# TOP|RIGHT anchored, 32px top margin, exclusive zone 0, keyboard
# EXCLUSIVE, input region = top half only):
#
#   1. baseline           toplevel mapped alone: the overlap probe
#                         (960,400) is red; the margin strip (960,16)
#                         is the frame color (31,41,55), not content.
#   2. layer-mapped       the layer maps: the probe is GREEN (the
#                         Overlay layer renders above the toplevel),
#                         the toplevel gets NO new configure (exclusive
#                         zone 0 reserves nothing), the margin strip
#                         is STILL the frame color (the layer does not
#                         cover y<32), the `LAYER SURFACE
#                         namespace=sevyn-ai-overlay layer=Overlay
#                         mapped=true` marker fires, and the
#                         toplevel-only point (500,400) stays red.
#   3. click-layer-focuses click the layer (1200,400, inside its
#                         input region): the layer logs POINTER-BUTTON
#                         + KEYBOARD-ENTER, the toplevel gets no new
#                         `activated=1` configure (the layer wins the
#                         hit-test over the toplevel beneath it), and
#                         `xdotool key a` reaches the layer
#                         (KEY key=30 state=pressed) — the TextInput
#                         path. The probe stays green.
#   4. click-through      click (1200,600) — inside the layer's rect
#                         but OUTSIDE its input region (which ends at
#                         y=416): the toplevel takes focus (a new
#                         `activated=1` configure), the layer logs no
#                         new POINTER-BUTTON, and the probe STAYS
#                         green (the layer is still on top visually —
#                         the toplevel raised below it).
#   5. layer-destroyed    kill the layer client: the `LAYER SURFACE
#                         DESTROYED namespace=sevyn-ai-overlay`
#                         marker fires and the probe is RED again.
#
# Coordinates: the toplevel's client area is (1,41)..(1281,741); the
# layer rect is x 920..1280, y 32..800, its input region y 32..416.
# The script's mousemove_to converts compositor points to X points:
# the nested compositor window is a Wayland surface inside Weston's
# single X window, so xdotool coordinates are X coordinates —
# Weston's title bar over the compositor content shifts Y by +30
# (measured 2026-12-04, see capture-check.sh; no X shift).
#
# What this check does NOT prove: the Overlay layer on a real display
# (the GF65 + real-pointer proof is owed after merge), or the SevynOS
# side (the shell's overlay process is a separate PR).
#
# The parent stack is the same as window-ops-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/overlay-layer-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_OVERLAY_LAYER_CLIENT_SRC path to overlay-layer-client.c
#                          (default: compositor/tests/overlay-layer-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   OVERLAY_LAYER_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_OVERLAY_LAYER_CLIENT_SRC:-compositor/tests/overlay-layer-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${OVERLAY_LAYER_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-overlay-layer-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "overlay-layer-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "overlay-layer-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "overlay-layer-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "overlay-layer-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "overlay-layer-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-overlay-layer-clien[t]" 2>/dev/null || true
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
# occurrence. The plain wait_for matches stale lines: a focus
# configure of "activated=1" would match the window's initial
# map-time configure at once and the script would race ahead of the
# click it actually needs. The caller snapshots `before` with
# count_matches BEFORE the op that triggers the event.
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

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + 30 ))"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v xdotool >/dev/null || fail "xdotool not found (the focus cases drive the pointer with it)"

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

# pixel_is <png> <x> <y> <channel> <case> <what>: the pixel is
# (mostly) that channel — the named channel >= 200, the others <= 50.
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
    esac || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: expected $4, got ($r,$g,$b)"
        return 1
    }
    return 0
}

# pixel_rgb <png> <x> <y> <r> <g> <b> <tol> <case> <what>: the pixel is
# within <tol> of the given RGB on every channel — for flat fills
# whose color is exact (the frame's neutral color 31,41,55).
pixel_rgb() {
    local rgb r g b
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$8" "$9: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    local dr=$(( r - $4 )); dr=${dr#-}
    local dg=$(( g - $5 )); dg=${dg#-}
    local db=$(( b - $6 )); db=${db#-}
    if [ "$dr" -gt "$7" ] || [ "$dg" -gt "$7" ] || [ "$db" -gt "$7" ]; then
        CASE_FAIL=1
        ledger_fail "$8" "$9: expected ($4,$5,$6)±$7, got ($r,$g,$b)"
        return 1
    fi
    return 0
}

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
# wlr-layer-shell lives in the unstable set (same lookup as
# input-method-check.sh).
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
    || fail "wayland-scanner wlr-layer-shell client-header failed"
wayland-scanner private-code "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    || fail "wayland-scanner wlr-layer-shell private-code failed"
gcc -o "$WORK/sevyn-overlay-layer-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "overlay-layer client build failed"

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

# start_toplevel <color> <log-name>: map the red holder window; sets
# TOP_PID / TOP_SESSION / TOP_LOG for the caller.
start_toplevel() {
    local color="$1" log_name="$2"
    local top_log="$WORK/boot1/$log_name.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-overlay-layer-client" toplevel "$color" \
        >"$top_log" 2>&1 &
    TOP_PID=$!
    echo "$TOP_PID" >"$WORK/boot1/$log_name.pid"
    wait_for "$top_log" "OVERLAY-LAYER READY pid=$TOP_PID" "$log_name READY"
    TOP_SESSION="runtime:$TOP_PID"
    TOP_LOG="$top_log"
    sleep 1
}

# start_layer <color> <log-name>: map the green Overlay layer surface;
# sets LAYER_PID / LAYER_LOG for the caller.
start_layer() {
    local color="$1" log_name="$2"
    local layer_log="$WORK/boot1/$log_name.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-overlay-layer-client" layer "$color" \
        >"$layer_log" 2>&1 &
    LAYER_PID=$!
    echo "$LAYER_PID" >"$WORK/boot1/$log_name.pid"
    wait_for "$layer_log" "OVERLAY-LAYER READY pid=$LAYER_PID" "$log_name READY"
    LAYER_LOG="$layer_log"
    sleep 1
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The toplevel -----------------------------------------------------------
# Red first (client area (1,41), 1280x700).
start_toplevel red holder-top
TOP_CONFIGURES="$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700")"

# --- 1. baseline ------------------------------------------------------------
begin_case
REPLY="$(wstatus1 "\"session\": \"$TOP_SESSION\"")"
check_eq "$(jget "$REPLY" window activated)" "true" "baseline" "toplevel focused on map"
capture1 "$WORK/boot1/baseline.png"
pixel_is "$WORK/boot1/baseline.png" 960 400 red "baseline" "overlap probe red with no layer"
pixel_rgb "$WORK/boot1/baseline.png" 960 16 31 41 55 8 "baseline" "margin strip is the frame color, not content"
end_case "baseline"

# --- 2. layer-mapped --------------------------------------------------------
begin_case
BEFORE_CONFIGURES="$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700")"
start_layer green layer-overlay
check_contains "$COMPOSITOR_LOG1" "LAYER SURFACE namespace=sevyn-ai-overlay layer=Overlay mapped=true" "layer-mapped" "layer map marker"
check_eq "$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700")" "$BEFORE_CONFIGURES" "layer-mapped" "toplevel not resized (exclusive zone 0)"
sleep 1
capture1 "$WORK/boot1/layer-mapped.png"
pixel_is "$WORK/boot1/layer-mapped.png" 960 400 green "layer-mapped" "Overlay layer above the toplevel at the overlap"
pixel_rgb "$WORK/boot1/layer-mapped.png" 960 16 31 41 55 8 "layer-mapped" "margin strip still the frame color (layer starts at y=32)"
pixel_is "$WORK/boot1/layer-mapped.png" 500 400 red "layer-mapped" "toplevel-only point still red"
end_case "layer-mapped"

# --- 3. click-layer-focuses -------------------------------------------------
begin_case
BEFORE_ACTIVATED="$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700 activated=1")"
BEFORE_BUTTONS="$(count_matches "$LAYER_LOG" "POINTER-BUTTON button=272 state=pressed")"
mousemove_to 1200 400
xdotool click 1
wait_for_new "$LAYER_LOG" "POINTER-BUTTON button=272 state=pressed" "$BEFORE_BUTTONS" "layer pointer button"
wait_for "$LAYER_LOG" "KEYBOARD-ENTER" "layer keyboard enter"
check_eq "$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700 activated=1")" "$BEFORE_ACTIVATED" "click-layer-focuses" "toplevel gains no focus (layer wins the hit-test)"
xdotool key a
wait_for "$LAYER_LOG" "KEY key=30 state=pressed" "layer key a"
sleep 1
capture1 "$WORK/boot1/click-layer.png"
pixel_is "$WORK/boot1/click-layer.png" 960 400 green "click-layer-focuses" "layer still on top after the click"
end_case "click-layer-focuses"

# --- 4. click-through -------------------------------------------------------
begin_case
BEFORE_ACTIVATED="$(count_matches "$TOP_LOG" "CONFIGURE w=1280 h=700 activated=1")"
BEFORE_BUTTONS="$(count_matches "$LAYER_LOG" "POINTER-BUTTON button=272 state=pressed")"
mousemove_to 1200 600
xdotool click 1
wait_for_new "$TOP_LOG" "CONFIGURE w=1280 h=700 activated=1" "$BEFORE_ACTIVATED" "toplevel focus configure"
check_eq "$(count_matches "$LAYER_LOG" "POINTER-BUTTON button=272 state=pressed")" "$BEFORE_BUTTONS" "click-through" "layer gets no button outside its input region"
sleep 1
capture1 "$WORK/boot1/click-through.png"
pixel_is "$WORK/boot1/click-through.png" 960 400 green "click-through" "layer still on top after the toplevel raised below it"
end_case "click-through"

# --- 5. layer-destroyed -----------------------------------------------------
begin_case
kill "$LAYER_PID"
wait_for "$COMPOSITOR_LOG1" "LAYER SURFACE DESTROYED namespace=sevyn-ai-overlay" "layer destroy marker"
sleep 1
capture1 "$WORK/boot1/layer-destroyed.png"
pixel_is "$WORK/boot1/layer-destroyed.png" 960 400 red "layer-destroyed" "toplevel visible again at the overlap"
end_case "layer-destroyed"

stop_stack "$WORK/boot1"

if pgrep -f "sevyn-overlay-layer-clien[t]" >/dev/null 2>&1; then
    fail "overlay-layer client processes remain after compositor shutdown"
fi

echo "overlay-layer-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "overlay-layer-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "overlay-layer-check: PASS — Overlay layer proven (renders above toplevels, margin + exclusive-zone-0 hold, click + key reach the layer, click-through outside its input region, destroy restores)"
