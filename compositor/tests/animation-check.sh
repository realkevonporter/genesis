#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# animation-check.sh — the animations / transitions check (Phase C9).
#
# Boots the nested compositor under a headless parent compositor and
# proves the window open/close/minimize/maximize/fullscreen
# transitions with a real Wayland client (window-ops-client.c,
# `holder-close` mode: a solid-red 640x480 window) against the
# nested backend's single output (1280x800, SEVYN-1). The bridge
# `animation-config` op sets a long base duration (2000 ms, linear
# curve) so mid-animation captures are deterministic: every
# mid-animation probe sleeps 1.0 s after the op, landing at
# progress ~0.4-0.5 of the 1500-2500 ms transition.
#
#   1. config             empty config echoes the defaults (enabled,
#                         duration_ms 200, curve "default"); setting
#                         duration_ms 2000 + curve linear echoes
#                         back; an unknown curve and a duration of
#                         2001 are "malformed request" and leave the
#                         config untouched; the enabled toggle echoes.
#   2. open               the holder's first commit starts an Open
#                         animation: window-status animating=true,
#                         the center pixel (321,281) is a BLEND
#                         mid-animation (neither full red nor
#                         background), "ANIMATION START/COMPLETE
#                         kind=open" fire, full red after.
#   3. minimize           probe (320,600) below the window toward
#                         the dock: background before, RED
#                         mid-animation (the shrinking window covers
#                         it on its way to the dock point), background
#                         after + status minimized=true.
#   4. unminimize         window-restore: red at (320,600)
#                         mid-animation, the full window back after +
#                         status minimized=false.
#   5. maximize           probe (1100,750) is background
#                         mid-animation (outside the growing window)
#                         and red after; the holder logs intermediate
#                         CONFIGURE sizes between 640x480 and
#                         1278x758; status maximized=true after; the
#                         maximize reply itself reports the target
#                         geometry at once (committed-geometry rule
#                         — the tiling check caught the stale
#                         from-location in the reply).
#   6. unmaximize         window-restore: (1100,750) background
#                         mid-animation and after (back to 640x480),
#                         center red after, maximized=false.
#   7. fullscreen         like maximize; after completion (640,20)
#                         is red — the title bar is gone, content
#                         fills the top; status fullscreen=true.
#   8. unfullscreen       window-fullscreen false: back to 640x480,
#                         center red after, fullscreen=false.
#   9. disabled           with enabled=false a maximize lands
#                         instantly: exactly one 1278 configure, no
#                         new "ANIMATION START"; animations are then
#                         re-enabled for the close case.
#  10. close              bridge `close` starts a Close animation:
#                         at 0.5 s no CLOSE-RECEIVED in the holder
#                         log and the maximized center (640,420) is
#                         still red-ish (r>=60 — the capture can lag
#                         the wall-clock animation under software
#                         rendering, so the probe only shows the
#                         window still present); after "ANIMATION
#                         COMPLETE kind=close" the holder logs
#                         CLOSE-RECEIVED, exits, "SESSION STOPPED
#                         reason=closed" fires, and (640,420) is
#                         background.
#
# Geometry: the window's content is 640x480 at surface location
# (1,41) (frame 642x522 at (0,0)); maximized content 1278x758 at
# (1,41); fullscreen content 1280x800 at (0,0); the background
# clear color is (13,13,20); the window center is (321,281); the
# maximized center is (640,420); the dock fallback target is
# (321,800) (no dock layer surface in the nested check).
#
# What this check does NOT prove: animations on a real display at
# 60 fps with no dropped frames (the GF65 proof is owed after
# merge — presentation-time feedback there), the Shell side
# (nothing in SevynOS sets `animation-config` yet), or minimize
# animating to a real dock icon (no dock surface here — the
# fallback target is what the probe asserts).
#
# The parent stack is the same as window-ops-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/animation-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_ANIMATION_CLIENT_SRC path to window-ops-client.c
#                          (default: compositor/tests/window-ops-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   ANIMATION_TIMEOUT     seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_ANIMATION_CLIENT_SRC:-compositor/tests/window-ops-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${ANIMATION_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-animation-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "animation-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "animation-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "animation-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "animation-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "animation-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-animation-clien[t]" 2>/dev/null || true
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

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v python3 >/dev/null || fail "python3 not found"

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

# pixel_rgb <png> <x> <y>: print "r g b" into R G B globals.
pixel_rgb() {
    local rgb
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || return 1
    R="${rgb%% *}"; rgb="${rgb#* }"; G="${rgb%% *}"; B="${rgb##* }"
    return 0
}

# pixel_is <png> <x> <y> <channel> <case> <what>: the pixel is
# (mostly) that channel — the named channel >= 200, the others <= 50.
pixel_is() {
    local R G B
    pixel_rgb "$1" "$2" "$3" || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: pixel read failed"
        return 1
    }
    case "$4" in
        red)   [ "$R" -ge 200 ] && [ "$G" -le 50 ] && [ "$B" -le 50 ] ;;
        green) [ "$G" -ge 200 ] && [ "$R" -le 50 ] && [ "$B" -le 50 ] ;;
        blue)  [ "$B" -ge 200 ] && [ "$R" -le 50 ] && [ "$G" -le 50 ] ;;
    esac || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: expected $4, got ($R,$G,$B)"
        return 1
    }
    return 0
}

# pixel_background <png> <x> <y> <case> <what>: the pixel is the
# background clear color (13,13,20), with a small tolerance for
# capture rounding.
pixel_background() {
    local R G B
    pixel_rgb "$1" "$2" "$3" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    [ "$R" -le 30 ] && [ "$G" -le 30 ] && [ "$B" -le 45 ] || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected background, got ($R,$G,$B)"
        return 1
    }
    return 0
}

# pixel_blend <png> <x> <y> <case> <what>: the pixel is a mid-animation
# blend of the red window over the background — red strictly between
# the background (13) and full red (255), green/blue still low. At
# the 1.0 s probe (progress ~0.4-0.5 of a 2000 ms linear open) the
# red channel is ~134-160; the (60,210) band holds from progress
# ~0.2 to ~0.8, so capture jitter either way still lands inside.
pixel_blend() {
    local R G B
    pixel_rgb "$1" "$2" "$3" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    [ "$R" -gt 60 ] && [ "$R" -lt 210 ] && [ "$G" -le 40 ] && [ "$B" -le 40 ] || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected a blend, got ($R,$G,$B)"
        return 1
    }
    return 0
}

# pixel_red_min <png> <x> <y> <min> <case> <what>: the red channel is
# at least <min> (the close case's mid-animation window is still
# visibly present: the capture under software rendering can lag the
# wall-clock animation by several hundred ms — each full-scene
# llvmpipe render takes ~200-300 ms, so the capture op sits in the
# socket buffer — so the probe only needs to show the window still
# there, well above the background 13, not a specific alpha; the
# precise alpha progression is covered by the open case's blend
# band instead).
pixel_red_min() {
    local R G B
    pixel_rgb "$1" "$2" "$3" || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: pixel read failed"
        return 1
    }
    [ "$R" -ge "$4" ] || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: expected red >= $4, got ($R,$G,$B)"
        return 1
    }
    return 0
}

# has_intermediate_configure <log>: at least one CONFIGURE with a
# width strictly between the windowed 640 and the maximized 1278 —
# the geometry animation ticked through intermediate sizes instead
# of jumping straight to the target.
has_intermediate_configure() {
    local w
    while read -r w; do
        if [ "$w" -gt 640 ] && [ "$w" -lt 1278 ]; then
            return 0
        fi
    done < <(grep -o "CONFIGURE w=[0-9]*" "$1" | sed 's/CONFIGURE w=//')
    return 1
}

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
gcc -o "$WORK/sevyn-animation-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/xdg-activation-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "animation client build failed"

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

# anim_config1 <json-fragment>: animation-config reply on boot 1.
# The fragment starts with a comma (`, "duration_ms": 2000`) or is
# empty for a bare echo request.
anim_config1() {
    bridge1 "{\"v\": 1, \"op\": \"animation-config\"$1}"
}

# start_holder: map one holder-close window; sets HOLDER_PID /
# HOLDER_SESSION / HOLDER_LOG for the caller.
start_holder() {
    local holder_log="$WORK/boot1/holder.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-animation-client" holder-close \
        >"$holder_log" 2>&1 &
    HOLDER_PID=$!
    echo "$HOLDER_PID" >"$WORK/boot1/holder.pid"
    wait_for "$holder_log" "WINDOW-OPS READY pid=$HOLDER_PID" "holder READY"
    HOLDER_SESSION="runtime:$HOLDER_PID"
    HOLDER_LOG="$holder_log"
    sleep 1
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- 1. config --------------------------------------------------------------
begin_case
REPLY="$(anim_config1 "")"
check_eq "$(jget "$REPLY" ok)" "true" "config" "empty config ok"
check_eq "$(jget "$REPLY" animation enabled)" "true" "config" "default enabled"
check_eq "$(jget "$REPLY" animation duration_ms)" "200" "config" "default duration_ms"
check_eq "$(jget "$REPLY" animation curve)" "default" "config" "default curve"
REPLY="$(anim_config1 ", \"duration_ms\": 2000, \"curve\": \"linear\"")"
check_eq "$(jget "$REPLY" ok)" "true" "config" "long linear config ok"
check_eq "$(jget "$REPLY" animation duration_ms)" "2000" "config" "long duration echo"
check_eq "$(jget "$REPLY" animation curve)" "linear" "config" "linear curve echo"
REPLY="$(anim_config1 ", \"curve\": \"wobble\"")"
check_eq "$(jget "$REPLY" ok)" "false" "config" "unknown curve not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "config" "unknown curve error"
REPLY="$(anim_config1 ", \"duration_ms\": 2001")"
check_eq "$(jget "$REPLY" ok)" "false" "config" "duration 2001 not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "config" "duration 2001 error"
REPLY="$(anim_config1 "")"
check_eq "$(jget "$REPLY" animation duration_ms)" "2000" "config" "malformed attempts left the duration alone"
check_eq "$(jget "$REPLY" animation curve)" "linear" "config" "malformed attempts left the curve alone"
REPLY="$(anim_config1 ", \"enabled\": false")"
check_eq "$(jget "$REPLY" animation enabled)" "false" "config" "disable echo"
REPLY="$(anim_config1 ", \"enabled\": true")"
check_eq "$(jget "$REPLY" animation enabled)" "true" "config" "re-enable echo"
end_case "config"

# --- 2. open ----------------------------------------------------------------
# The holder maps after the long linear config is in effect, so its
# Open animation runs 2000 ms on a linear curve.
OPEN_BEFORE="$(count_matches "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=open")"
start_holder
begin_case
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window animating)" "true" "open" "animating mid-open"
check_contains "$COMPOSITOR_LOG1" "ANIMATION START kind=open" "open" "open START marker"
capture1 "$WORK/boot1/open-mid.png"
pixel_blend "$WORK/boot1/open-mid.png" 321 281 "open" "center is a blend mid-open"
wait_for_new "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=open" "$OPEN_BEFORE" "open COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window animating)" "false" "open" "not animating after open"
sleep 0.5
capture1 "$WORK/boot1/open-done.png"
pixel_is "$WORK/boot1/open-done.png" 321 281 red "open" "full red after open"
end_case "open"

# --- 3. minimize ------------------------------------------------------------
begin_case
capture1 "$WORK/boot1/min-before.png"
pixel_background "$WORK/boot1/min-before.png" 320 600 "minimize" "dock probe is background before minimize"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-minimize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "minimize" "minimize ok"
sleep 1
capture1 "$WORK/boot1/min-mid.png"
pixel_is "$WORK/boot1/min-mid.png" 320 600 red "minimize" "shrinking window covers the dock probe mid-minimize"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=minimize" "minimize COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window minimized)" "true" "minimize" "status minimized after"
sleep 0.5
capture1 "$WORK/boot1/min-done.png"
pixel_background "$WORK/boot1/min-done.png" 320 600 "minimize" "dock probe is background after minimize"
pixel_background "$WORK/boot1/min-done.png" 321 281 "minimize" "center is background after minimize (unmapped)"
end_case "minimize"

# --- 4. unminimize ----------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "unminimize" "restore ok"
sleep 1
capture1 "$WORK/boot1/unmin-mid.png"
pixel_is "$WORK/boot1/unmin-mid.png" 320 600 red "unminimize" "growing window covers the dock probe mid-unminimize"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=unminimize" "unminimize COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window minimized)" "false" "unminimize" "status not minimized after"
sleep 0.5
capture1 "$WORK/boot1/unmin-done.png"
pixel_is "$WORK/boot1/unmin-done.png" 321 281 red "unminimize" "full window back after unminimize"
end_case "unminimize"

# --- 5. maximize ------------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-maximize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "maximize" "maximize ok"
# The reply reports the committed (target) geometry at once, even
# though the pixels are still animating toward it — the tiling
# check caught this: the status used to report the stale
# from-location while the size already reported the target, so a
# restore read mid-animation came back with the wrong y.
check_eq "$(jget "$REPLY" window x)" "1" "maximize" "reply x is the target at once"
check_eq "$(jget "$REPLY" window y)" "41" "maximize" "reply y is the target at once"
check_eq "$(jget "$REPLY" window w)" "1278" "maximize" "reply width is the target at once"
check_eq "$(jget "$REPLY" window h)" "758" "maximize" "reply height is the target at once"
sleep 1
capture1 "$WORK/boot1/max-mid.png"
pixel_background "$WORK/boot1/max-mid.png" 1100 750 "maximize" "far corner is background mid-maximize"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=maximize" "maximize COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window maximized)" "true" "maximize" "status maximized after"
check_eq "$(jget "$REPLY" window w)" "1278" "maximize" "maximized width"
check_eq "$(jget "$REPLY" window h)" "758" "maximize" "maximized height"
if has_intermediate_configure "$HOLDER_LOG"; then
    :
else
    CASE_FAIL=1
    ledger_fail "maximize" "no intermediate CONFIGURE size between 640 and 1278 (animation never ticked)"
fi
sleep 0.5
capture1 "$WORK/boot1/max-done.png"
pixel_is "$WORK/boot1/max-done.png" 1100 750 red "maximize" "far corner red after maximize"
end_case "maximize"

# --- 6. unmaximize ----------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "unmaximize" "restore ok"
# Same committed-geometry rule as the maximize case: the reply
# reports the windowed target at once.
check_eq "$(jget "$REPLY" window x)" "1" "unmaximize" "reply x is the target at once"
check_eq "$(jget "$REPLY" window y)" "41" "unmaximize" "reply y is the target at once"
check_eq "$(jget "$REPLY" window w)" "640" "unmaximize" "reply width is the target at once"
check_eq "$(jget "$REPLY" window h)" "480" "unmaximize" "reply height is the target at once"
sleep 1
capture1 "$WORK/boot1/unmax-mid.png"
pixel_background "$WORK/boot1/unmax-mid.png" 1100 750 "unmaximize" "far corner is background mid-unmaximize"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=unmaximize" "unmaximize COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window maximized)" "false" "unmaximize" "status not maximized after"
check_eq "$(jget "$REPLY" window w)" "640" "unmaximize" "restored width"
check_eq "$(jget "$REPLY" window h)" "480" "unmaximize" "restored height"
sleep 0.5
capture1 "$WORK/boot1/unmax-done.png"
pixel_is "$WORK/boot1/unmax-done.png" 321 281 red "unmaximize" "center red after unmaximize"
pixel_background "$WORK/boot1/unmax-done.png" 1100 750 "unmaximize" "far corner background after unmaximize"
end_case "unmaximize"

# --- 7. fullscreen ----------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-fullscreen\", \"session\": \"$HOLDER_SESSION\", \"fullscreen\": true}")"
check_eq "$(jget "$REPLY" ok)" "true" "fullscreen" "fullscreen ok"
sleep 1
capture1 "$WORK/boot1/fs-mid.png"
pixel_background "$WORK/boot1/fs-mid.png" 1100 750 "fullscreen" "far corner is background mid-fullscreen"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=fullscreen" "fullscreen COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window fullscreen)" "true" "fullscreen" "status fullscreen after"
sleep 0.5
capture1 "$WORK/boot1/fs-done.png"
pixel_is "$WORK/boot1/fs-done.png" 640 20 red "fullscreen" "top edge is content after fullscreen (title bar gone)"
pixel_is "$WORK/boot1/fs-done.png" 1100 750 red "fullscreen" "far corner red after fullscreen"
end_case "fullscreen"

# --- 8. unfullscreen --------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-fullscreen\", \"session\": \"$HOLDER_SESSION\", \"fullscreen\": false}")"
check_eq "$(jget "$REPLY" ok)" "true" "unfullscreen" "unfullscreen ok"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=unfullscreen" "unfullscreen COMPLETE"
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window fullscreen)" "false" "unfullscreen" "status not fullscreen after"
check_eq "$(jget "$REPLY" window w)" "640" "unfullscreen" "restored width"
check_eq "$(jget "$REPLY" window h)" "480" "unfullscreen" "restored height"
sleep 0.5
capture1 "$WORK/boot1/unfs-done.png"
pixel_is "$WORK/boot1/unfs-done.png" 321 281 red "unfullscreen" "center red after unfullscreen"
end_case "unfullscreen"

# --- 9. disabled ------------------------------------------------------------
begin_case
REPLY="$(anim_config1 ", \"enabled\": false")"
check_eq "$(jget "$REPLY" animation enabled)" "false" "disabled" "disable echo"
START_BEFORE="$(count_matches "$COMPOSITOR_LOG1" "ANIMATION START")"
CONF_BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=1278")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-maximize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "disabled" "maximize ok while disabled"
sleep 1
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window maximized)" "true" "disabled" "maximized immediately while disabled"
check_eq "$(jget "$REPLY" window animating)" "false" "disabled" "not animating while disabled"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "ANIMATION START")" "$START_BEFORE" "disabled" "no ANIMATION START while disabled"
check_eq "$(count_matches "$HOLDER_LOG" "CONFIGURE w=1278")" "$((CONF_BEFORE + 1))" "disabled" "exactly one instant 1278 configure while disabled"
REPLY="$(anim_config1 ", \"enabled\": true")"
check_eq "$(jget "$REPLY" animation enabled)" "true" "disabled" "re-enable echo for the close case"
end_case "disabled"

# --- 10. close --------------------------------------------------------------
# The window is maximized (case 9), so the Close animation scales
# about the maximized center (640,420).
begin_case
CLOSE_BEFORE="$(count_matches "$HOLDER_LOG" "CLOSE-RECEIVED")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"close\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "close" "close ok"
sleep 0.5
check_eq "$(count_matches "$HOLDER_LOG" "CLOSE-RECEIVED")" "$CLOSE_BEFORE" "close" "no CLOSE-RECEIVED mid-animation (close deferred)"
capture1 "$WORK/boot1/close-mid.png"
pixel_red_min "$WORK/boot1/close-mid.png" 640 420 60 "close" "maximized center still red-ish mid-close"
wait_for "$COMPOSITOR_LOG1" "ANIMATION COMPLETE kind=close" "close COMPLETE"
wait_for "$HOLDER_LOG" "CLOSE-RECEIVED" "holder CLOSE-RECEIVED after completion"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$HOLDER_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
kill -0 "$HOLDER_PID" 2>/dev/null && fail "holder did not exit after the close completed"
wait_for "$COMPOSITOR_LOG1" "SESSION STOPPED.*reason=closed" "SESSION STOPPED closed"
sleep 0.5
capture1 "$WORK/boot1/close-done.png"
pixel_background "$WORK/boot1/close-done.png" 640 420 "close" "maximized center is background after close"
end_case "close"

stop_stack "$WORK/boot1"

if pgrep -f "sevyn-animation-clien[t]" >/dev/null 2>&1; then
    fail "animation client processes remain after compositor shutdown"
fi

echo "animation-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "animation-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "animation-check: PASS — animations proven (config echo + malformed, open blend, minimize/unminimize to the dock probe, maximize/unmaximize with intermediate configures, fullscreen/unfullscreen, instant-when-disabled, deferred close)"
