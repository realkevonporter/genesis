#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# window-ops-check.sh — the programmatic window ops + force-kill check
# (Phase C5).
#
# Boots the nested compositor under a headless parent compositor and
# proves the bridge window ops with a real Wayland client
# (window-ops-client.c) against the nested backend's single output
# (1280x800, SEVYN-1):
#
# Boot 1 (no --runtime-pid; the one-shot bridge helper drives the ops):
#   1. advertise     the holder maps (640x480, frame at (0,0), surface
#                    at (1,41)): window-status reports the surface id,
#                    session, 640x480 at (1,41), windowed, not urgent.
#   2. minimize      window-minimize: status minimized=true and a
#                    screencopy shows the window's pixels gone (the
#                    centre pixel stops being red); window-restore
#                    brings it back (minimized=false, red again).
#   3. maximize      window-maximize: status maximized=true and the
#                    client gets a configure near the work-area size;
#                    window-restore returns it to 640x480 windowed.
#   4. fullscreen    window-fullscreen on: status fullscreen=true and
#                    the client configures to exactly 1280x800;
#                    window-fullscreen off returns it to 640x480.
#   5. move          window-move to (200,150) lands there; a move to
#                    (-5000,-5000) clamps to (-540,0) — 100 px visible,
#                    frame top on the union top — like a drag.
#   6. resize        window-resize to 800x600 configures + commits to
#                    800x600; a resize to 10x10 clamps to the 320x200
#                    floor.
#   7. errors        unknown session / unknown surface id give
#                    "unknown window"; a move without x/y and a resize
#                    with w=0 give "malformed request".
#   8. activate-valid   a serial-backed token (click on A) activates
#                    B: B gains keyboard focus, "ACTIVATION surface="
#                    in the log.
#   9. activate-urgent  a token with no serial does NOT steal focus:
#                    B stays unfocused, "WINDOW URGENT" in the log,
#                    window-status reports urgent=true for B.
#   10. activate-stale  a token used 11 s after creation is refused:
#                    B stays unfocused, "ACTIVATION REFUSED activation
#                    token expired" in the log.
#   11. activate-mismatch a token carrying app_id "sevyn.other" is
#                    refused for B (app_id "sevyn.window-ops"): B stays
#                    unfocused, "ACTIVATION REFUSED activation token
#                    app_id mismatch" in the log.
#
# Boot 2 (compositor --runtime-pid <supervisor-driver pid>; the driver
# is a persistent Python process holding the only bridge connection —
# it skips the compositor's async bridge events, e.g. `focus-changed`,
# and relays only the reply, so the replies never shift by one):
#   12. force-kill-gating  a one-shot bridge connection from another
#                    pid is rejected (no reply; "bridge: rejected a
#                    connection" in the log), and a force-kill for an
#                    unknown session gives "unknown session".
#   13. force-kill    the holder ignores `close` (still alive, its log
#                    shows CLOSE-RECEIVED); `force-kill` tears it down
#                    (reply ok with the client pid, "CLIENT
#                    FORCE-KILLED" + "SESSION STOPPED ...
#                    reason=force-killed" in the log, window-status
#                    gives "unknown window"); the supervisor SIGKILLs
#                    the pid from the reply and the process is gone.
#
# Coordinates: the holder is the first window, its client at (1,41);
# later windows cascade by 48. The script's mousemove_to converts
# compositor points to X points: the nested compositor window is a
# Wayland surface inside Weston's single X window, so xdotool
# coordinates are X coordinates — Weston's title bar over the
# compositor content shifts Y by +30 (measured 2026-12-04, see
# capture-check.sh; no X shift).
#
# What this check does NOT prove: actually killing a hung client on a
# real display (needs a real hung client + DRM hardware — the GF65 +
# real-client proof is owed after merge), and the libinput pointer
# paths behind activation serials (the harness synthesizes serials via
# xdotool clicks, as C4 does).
#
# The parent stack is the same as fractional-scale-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/window-ops-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_WINDOW_OPS_CLIENT_SRC path to window-ops-client.c
#                          (default: compositor/tests/window-ops-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb, boot 1 (default: 98)
#   DISPLAY_NUMBER_2      X display number for Xvfb, boot 2 (default: 99)
#   WINDOW_OPS_TIMEOUT    seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_WINDOW_OPS_CLIENT_SRC:-compositor/tests/window-ops-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
DISPLAY_NUMBER_2="${DISPLAY_NUMBER_2:-99}"
TIMEOUT="${WINDOW_OPS_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-window-ops-check.XXXXXX)"
mkdir -p "$WORK/boot1/run" "$WORK/boot2/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"
COMPOSITOR_LOG2="$WORK/boot2/compositor.log"
COMPOSITOR_ERR2="$WORK/boot2/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "window-ops-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "window-ops-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "window-ops-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1" "$COMPOSITOR_LOG2"; do
        echo "window-ops-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1" "$COMPOSITOR_ERR2"; do
        echo "window-ops-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid "$WORK"/boot2/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-window-ops-clien[t]" 2>/dev/null || true
    sleep 1
    for pid_file in "$WORK"/boot1/*.pid "$WORK"/boot2/*.pid; do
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
command -v xdotool >/dev/null || fail "xdotool not found (the activation cases drive the pointer with it)"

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
# without answering — the force-kill-gating case expects exactly that.
# The compositor also pushes async events on the bridge (e.g. a
# `focus-changed` event when a window gains focus): those lines carry
# no "ok" field, so they are skipped — the reply is the first line
# that parses as JSON with an "ok" key.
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

# pixel_is_red <png> <x> <y> <case> <what>: the pixel is the holder's red.
pixel_is_red() {
    local rgb r g b
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    if [ "$r" -lt 200 ] || [ "$g" -gt 50 ] || [ "$b" -gt 50 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected red, got ($r,$g,$b)"
        return 1
    fi
    return 0
}

# pixel_not_red <png> <x> <y> <case> <what>: the pixel is not the red.
pixel_not_red() {
    local rgb r
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"
    if [ "$r" -ge 200 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected the window gone, pixel still red ($rgb)"
        return 1
    fi
    return 0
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

# --- 1. advertise -----------------------------------------------------------
begin_case
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" ok)" "true" "advertise" "window-status ok"
check_eq "$(jget "$REPLY" window w)" "640" "advertise" "width"
check_eq "$(jget "$REPLY" window h)" "480" "advertise" "height"
check_eq "$(jget "$REPLY" window x)" "1" "advertise" "x (surface loc: frame at 0 + 1px border)"
check_eq "$(jget "$REPLY" window y)" "41" "advertise" "y (surface loc: frame at 0 + 41px top inset)"
check_eq "$(jget "$REPLY" window minimized)" "false" "advertise" "minimized"
check_eq "$(jget "$REPLY" window maximized)" "false" "advertise" "maximized"
check_eq "$(jget "$REPLY" window fullscreen)" "false" "advertise" "fullscreen"
check_eq "$(jget "$REPLY" window app_id)" "sevyn.window-ops" "advertise" "app_id"
end_case "advertise"

# --- 2. minimize / restore (with a screencopy pixel proof) ------------------
begin_case
capture1 "$WORK/boot1/before-minimize.png"
pixel_is_red "$WORK/boot1/before-minimize.png" 320 280 "minimize" "window visible before minimize"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-minimize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "minimize" "minimize ok"
check_eq "$(jget "$REPLY" window minimized)" "true" "minimize" "minimized flag"
sleep 1
capture1 "$WORK/boot1/minimized.png"
pixel_not_red "$WORK/boot1/minimized.png" 320 280 "minimize" "window pixels gone while minimized"
check_contains "$COMPOSITOR_LOG1" "MANAGER MINIMIZE" "minimize" "minimize marker"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "minimize" "restore ok"
check_eq "$(jget "$REPLY" window minimized)" "false" "minimize" "unminimized flag"
sleep 1
capture1 "$WORK/boot1/restored.png"
pixel_is_red "$WORK/boot1/restored.png" 320 280 "minimize" "window visible again after restore"
end_case "minimize"

# --- 3. maximize / restore --------------------------------------------------
begin_case
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=1278 h=758")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-maximize\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "maximize" "maximize ok"
check_eq "$(jget "$REPLY" window maximized)" "true" "maximize" "maximized flag"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=1278 h=758" "$BEFORE" "maximized configure"
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=640 h=480")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-restore\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "maximize" "restore ok"
check_eq "$(jget "$REPLY" window maximized)" "false" "maximize" "unmaximized flag"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=640 h=480" "$BEFORE" "restored configure"
end_case "maximize"

# --- 4. fullscreen / restore ------------------------------------------------
begin_case
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=1280 h=800")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-fullscreen\", \"session\": \"$HOLDER_SESSION\", \"fullscreen\": true}")"
check_eq "$(jget "$REPLY" ok)" "true" "fullscreen" "fullscreen ok"
check_eq "$(jget "$REPLY" window fullscreen)" "true" "fullscreen" "fullscreen flag"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=1280 h=800" "$BEFORE" "fullscreen configure"
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=640 h=480")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-fullscreen\", \"session\": \"$HOLDER_SESSION\", \"fullscreen\": false}")"
check_eq "$(jget "$REPLY" ok)" "true" "fullscreen" "unfullscreen ok"
check_eq "$(jget "$REPLY" window fullscreen)" "false" "fullscreen" "unfullscreen flag"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=640 h=480" "$BEFORE" "restored configure"
end_case "fullscreen"

# --- 5. move (lands + clamps like a drag) ------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$HOLDER_SESSION\", \"x\": 200, \"y\": 150}")"
check_eq "$(jget "$REPLY" ok)" "true" "move" "move ok"
check_eq "$(jget "$REPLY" window x)" "200" "move" "moved x"
check_eq "$(jget "$REPLY" window y)" "150" "move" "moved y"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$HOLDER_SESSION\", \"x\": -5000, \"y\": -5000}")"
check_eq "$(jget "$REPLY" ok)" "true" "move" "clamped move ok"
check_eq "$(jget "$REPLY" window x)" "-540" "move" "clamped x keeps 100px visible"
check_eq "$(jget "$REPLY" window y)" "0" "move" "clamped y keeps the frame top on screen"
end_case "move"

# --- 6. resize (configures + commits + clamps to the floor) ------------------
begin_case
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=800 h=600")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-resize\", \"session\": \"$HOLDER_SESSION\", \"w\": 800, \"h\": 600}")"
check_eq "$(jget "$REPLY" ok)" "true" "resize" "resize ok"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=800 h=600" "$BEFORE" "resized configure"
sleep 0.5
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window w)" "800" "resize" "committed width"
check_eq "$(jget "$REPLY" window h)" "600" "resize" "committed height"
BEFORE="$(count_matches "$HOLDER_LOG" "CONFIGURE w=320 h=200")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-resize\", \"session\": \"$HOLDER_SESSION\", \"w\": 10, \"h\": 10}")"
check_eq "$(jget "$REPLY" ok)" "true" "resize" "floored resize ok"
wait_for_new "$HOLDER_LOG" "CONFIGURE w=320 h=200" "$BEFORE" "floored configure"
sleep 0.5
REPLY="$(wstatus1 "\"session\": \"$HOLDER_SESSION\"")"
check_eq "$(jget "$REPLY" window w)" "320" "resize" "floored width"
check_eq "$(jget "$REPLY" window h)" "200" "resize" "floored height"
end_case "resize"

# --- 7. errors ----------------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"runtime:999999\", \"x\": 10, \"y\": 10}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "unknown session not ok"
check_eq "$(jget "$REPLY" error)" "unknown window" "errors" "unknown session error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-status\", \"surface_id\": 999999}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "unknown surface id not ok"
check_eq "$(jget "$REPLY" error)" "unknown window" "errors" "unknown surface id error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$HOLDER_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "move without x/y not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "errors" "move without x/y error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"window-resize\", \"session\": \"$HOLDER_SESSION\", \"w\": 0, \"h\": 600}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "resize with w=0 not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "errors" "resize with w=0 error"
end_case "errors"

# The holder is done — the activation cases need a clean scene (one window
# A, one window B, known cascade positions).
kill "$HOLDER_PID" 2>/dev/null || true
sleep 1

# --- 8-11. activation ---------------------------------------------------------
# run_activation <kind> <expect> [stale-seconds]: kind is serial /
# noserial / mismatch; expect is ACTIVATED / NOT-ACTIVATED. The token
# client maps A; the activator maps B, waits for the go-file (created
# after A has focus), then activates B with the token.
run_activation() {
    local kind="$1" expect="$2" stale="${3:-0}" case_name="$4"
    local token_log="$WORK/boot1/token-$kind.log"
    local activator_log="$WORK/boot1/activator-$kind.log"
    rm -f "$WORK/activate-go" "$token_log" "$activator_log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" token "$kind" \
        >"$token_log" 2>&1 &
    local token_pid=$!
    if [ "$kind" != "noserial" ]; then
        wait_for "$token_log" "TOKEN-READY" "token client waiting for a click"
        mousemove_to 100 100
        xdotool click 1
    fi
    wait_for "$token_log" "WINDOW-OPS TOKEN " "token issued"
    local token
    token="$(grep -o 'WINDOW-OPS TOKEN [^ ]*' "$token_log" | cut -d' ' -f3)"
    [ -n "$token" ] || fail "no token captured for $case_name"
    if [ "$stale" -gt 0 ]; then
        sleep "$stale"
    fi
    WINDOW_OPS_GO="$WORK/activate-go" WAYLAND_DISPLAY=sevyn-nested-test \
        "$WORK/sevyn-window-ops-client" activate "$token" \
        >"$activator_log" 2>&1 &
    local activator_pid=$!
    wait_for "$activator_log" "WINDOW-OPS READY pid=$activator_pid" "activator READY"
    # Focus A: (20,100) is inside A's content and left of B's frame.
    mousemove_to 20 100
    xdotool click 1
    sleep 0.5
    touch "$WORK/activate-go"
    local deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        grep -q "WINDOW-OPS ACTIVATED" "$activator_log" && break
        grep -q "WINDOW-OPS NOT-ACTIVATED" "$activator_log" && break
        sleep 0.2
    done
    begin_case
    if [ "$expect" = "ACTIVATED" ]; then
        check_contains "$activator_log" "WINDOW-OPS ACTIVATED" "$case_name" "B gained focus"
        check_contains "$COMPOSITOR_LOG1" "ACTIVATION surface=" "$case_name" "activation marker"
    else
        check_contains "$activator_log" "WINDOW-OPS NOT-ACTIVATED" "$case_name" "B stayed unfocused"
    fi
    case "$kind" in
        noserial)
            check_contains "$COMPOSITOR_LOG1" "WINDOW URGENT" "$case_name" "urgent marker"
            local reply
            reply="$(wstatus1 "\"session\": \"runtime:$activator_pid\"")"
            check_eq "$(jget "$reply" window urgent)" "true" "$case_name" "urgent flag on B"
            ;;
        mismatch)
            check_contains "$COMPOSITOR_LOG1" "ACTIVATION REFUSED activation token app_id mismatch" "$case_name" "mismatch refusal marker"
            ;;
    esac
    if [ "$stale" -gt 0 ]; then
        check_contains "$COMPOSITOR_LOG1" "ACTIVATION REFUSED activation token expired" "$case_name" "expiry refusal marker"
    fi
    end_case "$case_name"
    kill "$token_pid" "$activator_pid" 2>/dev/null || true
    # Let the compositor reconcile the deaths away, so the next case's
    # window A maps at (0,0) again instead of cascading.
    sleep 1
}

run_activation "serial" "ACTIVATED" 0 "activate-valid"
run_activation "noserial" "NOT-ACTIVATED" 0 "activate-urgent"
run_activation "serial" "NOT-ACTIVATED" 11 "activate-stale"
run_activation "mismatch" "NOT-ACTIVATED" 0 "activate-mismatch"

stop_stack "$WORK/boot1"

# ============================ BOOT 2 =======================================
# The supervisor driver: a persistent Python process holding the only
# bridge connection. It prints DRIVER-PID <pid> first (the compositor
# is launched with --runtime-pid <that pid>), then relays one JSON line
# per line on stdin to the bridge and prints one REPLY <json> per line
# on stdout. `python3 -u` so the relay is unbuffered both ways.
cat >"$WORK/supervisor-driver.py" <<'PYEOF'
import json
import os
import socket
import sys
import time

path = sys.argv[1]
print(f"DRIVER-PID {os.getpid()}", flush=True)
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(10)
deadline = time.time() + 30
while True:
    try:
        sock.connect(path)
        break
    except OSError:
        if time.time() > deadline:
            sys.exit(1)
        time.sleep(0.2)
f = sock.makefile("rw", buffering=1)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    if line == "QUIT":
        break
    f.write(line + "\n")
    # The compositor pushes async events on the bridge (e.g. a
    # `focus-changed` event when a window gains focus): those lines
    # carry no "ok" field, so they are skipped — the reply is the
    # first line that parses as JSON with an "ok" key. Reading the
    # event as the reply would shift every later reply by one.
    while True:
        reply = f.readline()
        if not reply:
            print("EOF (no reply)", flush=True)
            break
        try:
            message = json.loads(reply)
        except ValueError:
            continue
        if isinstance(message, dict) and "ok" in message:
            print(f"REPLY {reply.strip()}", flush=True)
            break
        print(f"bridge-event: {reply.strip()}", file=sys.stderr, flush=True)
PYEOF

coproc SUPERVISOR { python3 -u "$WORK/supervisor-driver.py" "$WORK/boot2/run/sevyn-compositor.sock"; }
IFS= read -r -t "$TIMEOUT" DRIVER_LINE <&"${SUPERVISOR[0]}" \
    || fail "supervisor driver did not print its pid"
DRIVER_PID="${DRIVER_LINE#DRIVER-PID }"
[ "$DRIVER_PID" -gt 0 ] 2>/dev/null || fail "bad driver pid line: $DRIVER_LINE"

start_stack "$WORK/boot2" "$DISPLAY_NUMBER_2" --runtime-pid "$DRIVER_PID"

# driver <raw-line>: one bridge roundtrip through the supervisor.
driver() {
    printf '%s\n' "$1" >&"${SUPERVISOR[1]}"
    local reply
    IFS= read -r -t "$TIMEOUT" reply <&"${SUPERVISOR[0]}" || fail "driver reply timeout for $1"
    echo "${reply#REPLY }"
}

# --- 12. force-kill gating ----------------------------------------------------
begin_case
# A one-shot connection from another pid: the compositor accepts and
# drops it — no reply, and a rejection in the log.
BRIDGE_OUT="$(python3 "$WORK/bridge.py" "$WORK/boot2/run/sevyn-compositor.sock" '{"v": 1, "op": "ping"}' 2>&1)" || true
check_eq "$BRIDGE_OUT" "EOF (no reply)" "force-kill-gating" "non-supervisor connection refused"
check_contains "$COMPOSITOR_ERR2" "bridge: rejected a connection from pid=" "force-kill-gating" "rejection logged"
REPLY="$(driver "{\"v\": 1, \"op\": \"force-kill\", \"session\": \"runtime:999999\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "force-kill-gating" "unknown session not ok"
check_eq "$(jget "$REPLY" error)" "unknown session" "force-kill-gating" "unknown session error"
end_case "force-kill-gating"

# --- 13. force-kill ------------------------------------------------------------
HOLDER2_LOG="$WORK/boot2/holder.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-ops-client" holder \
    >"$HOLDER2_LOG" 2>&1 &
HOLDER2_PID=$!
echo "$HOLDER2_PID" >"$WORK/boot2/holder.pid"
wait_for "$HOLDER2_LOG" "WINDOW-OPS READY pid=$HOLDER2_PID" "holder READY (boot 2)"
HOLDER2_SESSION="runtime:$HOLDER2_PID"
sleep 1

begin_case
# The supervisor connection serves ordinary ops too.
REPLY="$(driver "{\"v\": 1, \"op\": \"window-status\", \"session\": \"$HOLDER2_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "force-kill" "status through the supervisor"
# Close is ignored: the client stays alive.
REPLY="$(driver "{\"v\": 1, \"op\": \"close\", \"session\": \"$HOLDER2_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "force-kill" "close ok"
sleep 2
check_contains "$HOLDER2_LOG" "WINDOW-OPS CLOSE-RECEIVED" "force-kill" "close arrived"
kill -0 "$HOLDER2_PID" 2>/dev/null || {
    CASE_FAIL=1
    ledger_fail "force-kill" "client died on close — nothing left to force-kill"
}
# Force-kill: the compositor tears the session down and reports the pid.
REPLY="$(driver "{\"v\": 1, \"op\": \"force-kill\", \"session\": \"$HOLDER2_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "force-kill" "force-kill ok"
check_eq "$(jget "$REPLY" pid)" "$HOLDER2_PID" "force-kill" "reply carries the client pid"
check_contains "$COMPOSITOR_LOG2" "CLIENT FORCE-KILLED session=$HOLDER2_SESSION pid=$HOLDER2_PID" "force-kill" "force-killed marker"
check_contains "$COMPOSITOR_LOG2" "SESSION STOPPED session=$HOLDER2_SESSION surface=[0-9]* reason=force-killed" "force-kill" "session stopped marker"
REPLY="$(driver "{\"v\": 1, \"op\": \"window-status\", \"session\": \"$HOLDER2_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "force-kill" "status after kill not ok"
check_eq "$(jget "$REPLY" error)" "unknown window" "force-kill" "record gone after kill"
# The supervisor SIGKILLs the pid from the reply — the process is gone.
kill -KILL "$HOLDER2_PID" 2>/dev/null || true
sleep 0.5
kill -0 "$HOLDER2_PID" 2>/dev/null && {
    CASE_FAIL=1
    ledger_fail "force-kill" "client still alive after the supervisor SIGKILL"
}
end_case "force-kill"

printf 'QUIT\n' >&"${SUPERVISOR[1]}" || true
stop_stack "$WORK/boot2"

if pgrep -f "sevyn-window-ops-clien[t]" >/dev/null 2>&1; then
    fail "window-ops client processes remain after compositor shutdown"
fi

echo "window-ops-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "window-ops-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "window-ops-check: PASS — window ops proven (move/resize/minimize/maximize/fullscreen/restore + errors, activation valid/urgent/stale/mismatch, force-kill with supervisor gating)"
