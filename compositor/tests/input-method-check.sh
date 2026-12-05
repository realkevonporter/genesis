#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# input-method-check.sh — the input-method / virtual-keyboard / OSK
# check (Phase C12).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C12 wiring with real Wayland clients
# (input-method-client.c) against the nested backend's single output
# (1280x800, SEVYN-1). The field is a blue xdg toplevel moved to
# content (100,100) (frame (99,59)); the IME is a
# zwp_input_method_v2 client with a 200x60 magenta popup; the virtual
# keyboard is a zwp_virtual_keyboard_v1 client sending key 30
# (KEY_A); the OSK is a bottom-anchored Overlay layer surface 640x200
# (namespace sevyn-test-osk, exclusive zone 0, keyboard
# interactivity none).
#
#   1. text-input-focus   click the field (300,200): the field logs
#                         TI ENTER, the IME logs IME ACTIVATE +
#                         IME SURROUNDING text=hello cursor=5
#                         anchor=5 + IME CONTENT hint=0 purpose=0 +
#                         IME DONE count=1, and the compositor logs
#                         the FOCUS KEYBOARD marker for the field.
#                         osk-state reports summoned=false and no
#                         OSK SHOWN marker exists yet (the keyboard
#                         is NOT summoned by focus alone — manual
#                         summon only, decision 4).
#   2. ime-commit         the IME's commit_string("hello-ime") +
#                         preedit("pre") reach the field: TI COMMIT
#                         text=hello-ime + TI PREEDIT text=pre +
#                         TI DONE.
#   3. ime-popup          the compositor logs IME POPUP new for the
#                         popup surface, the IME receives POPUP RECT
#                         x=10 y=10 w=5 h=20 (the cursor rectangle),
#                         and a capture shows the magenta popup at
#                         (115,115) — parent origin (100,100) +
#                         cursor rect (10,10).
#   4. osk-summon         osk-show replies ok + summoned=true,
#                         osk-state reports summoned=true, a second
#                         osk-show is an ok no-op, osk-hide replies
#                         ok + summoned=false, osk-state reports
#                         summoned=false; the compositor logs OSK
#                         SHOWN + OSK HIDDEN.
#   5. virtual-keyboard   the VK client sends key 30 pressed +
#                         released: the field logs TI KEY key=30
#                         state=pressed + state=released.
#   6. osk-overlay        the field is maximized, then the OSK layer
#                         surface maps: a capture shows the field
#                         still blue at (100,700) and (100,790) —
#                         the app is NOT shrunk (the keyboard
#                         overlays on top, decision 6) — and the
#                         OSK slate at (640,700). A click on the
#                         OSK logs OSK PRESS and adds no new FOCUS
#                         KEYBOARD marker: the field keeps keyboard
#                         focus (keyboard interactivity none).
#                         Killing the OSK restores the field's blue
#                         at (640,700).
#
# What this check does NOT prove: the Shell side (no OSK UI, no
# summon button, no IME client in the Shell — a SevynOS follow-up),
# auto-summon on non-desktop form factors (undecided, not built),
# or input on a real display (the GF65 + real-keyboard proof is
# owed after merge — summon, type, dismiss, the popup position on
# a real display).
#
# The parent stack is the same as drag-drop-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/input-method-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_INPUT_METHOD_CLIENT_SRC path to input-method-client.c
#                          (default: compositor/tests/input-method-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   INPUT_METHOD_TIMEOUT  seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_INPUT_METHOD_CLIENT_SRC:-compositor/tests/input-method-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${INPUT_METHOD_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-input-method-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "input-method-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "input-method-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "input-method-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "input-method-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "input-method-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-input-method-clien[t]" 2>/dev/null || true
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
# occurrence. The plain wait_for matches stale lines: a TI COMMIT from
# an earlier case would match at once and the script would race
# ahead of the event it actually needs. The caller snapshots `before`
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

# click <x> <y>: move the pointer to a compositor point and click.
click() {
    mousemove_to "$1" "$2"
    sleep 0.3
    xdotool click 1
    sleep 0.5
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v xdotool >/dev/null || fail "xdotool not found (the cases drive the pointer with it)"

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
# blue: the field (0,85,255) — b >= 200, r <= 50, g <= 50 is too
# loose for it (its green is 85), so the field has its own kind.
# fieldblue: r <= 20, g 70-100, b >= 240. magenta: the IME popup —
# r >= 200, g <= 50, b >= 200. osk-slate: the OSK surface
# (42,47,58) — r 30-55, g 35-60, b 45-70.
pixel_is() {
    local rgb r g b
    rgb="$(python3 "$WORK/pixel.py" "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$5" "$6: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    case "$4" in
        magenta) [ "$r" -ge 200 ] && [ "$g" -le 50 ] && [ "$b" -ge 200 ] ;;
        fieldblue) [ "$r" -le 20 ] && [ "$g" -ge 70 ] && [ "$g" -le 100 ] && [ "$b" -ge 240 ] ;;
        osk-slate) [ "$r" -ge 30 ] && [ "$r" -le 55 ] && [ "$g" -ge 35 ] && [ "$g" -le 60 ] && [ "$b" -ge 45 ] && [ "$b" -le 70 ] ;;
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
TEXT_INPUT_XML="/usr/share/wayland-protocols/unstable/text-input/text-input-unstable-v3.xml"
if [ ! -f "$TEXT_INPUT_XML" ]; then
    TEXT_INPUT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/text-input/text-input-unstable-v3.xml 2>/dev/null | head -1)"
fi
[ -n "$TEXT_INPUT_XML" ] && [ -f "$TEXT_INPUT_XML" ] || fail "text-input-unstable-v3.xml not found"
# input-method-v2 + virtual-keyboard-v1 live in the wayland-protocols
# crate's staging set; the apt wayland-protocols package does not
# ship them (same fallback pattern as C11's layer-shell lookup).
INPUT_METHOD_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-misc-*/protocols/input-method-unstable-v2.xml 2>/dev/null | head -1)"
[ -n "$INPUT_METHOD_XML" ] && [ -f "$INPUT_METHOD_XML" ] || fail "input-method-unstable-v2.xml not found (run cargo build first)"
VIRTUAL_KEYBOARD_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-misc-*/protocols/virtual-keyboard-unstable-v1.xml 2>/dev/null | head -1)"
[ -n "$VIRTUAL_KEYBOARD_XML" ] && [ -f "$VIRTUAL_KEYBOARD_XML" ] || fail "virtual-keyboard-unstable-v1.xml not found (run cargo build first)"
for proto in xdg-shell text-input-unstable-v3 input-method-unstable-v2 virtual-keyboard-unstable-v1 wlr-layer-shell-unstable-v1; do
    case "$proto" in
        xdg-shell) xml="$XDG_SHELL_XML" ;;
        text-input-unstable-v3) xml="$TEXT_INPUT_XML" ;;
        input-method-unstable-v2) xml="$INPUT_METHOD_XML" ;;
        virtual-keyboard-unstable-v1) xml="$VIRTUAL_KEYBOARD_XML" ;;
        wlr-layer-shell-unstable-v1) xml="$LAYER_SHELL_XML" ;;
    esac
    wayland-scanner client-header "$xml" "$WORK/$proto-client-protocol.h" \
        || fail "wayland-scanner $proto client-header failed"
    wayland-scanner private-code "$xml" "$WORK/$proto-protocol.c" \
        || fail "wayland-scanner $proto private-code failed"
done
# One binary serves all four modes (the osk mode is compiled in with
# -DHAVE_WLR_LAYER_SHELL).
gcc -DHAVE_WLR_LAYER_SHELL -o "$WORK/sevyn-input-method-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/text-input-unstable-v3-protocol.c" \
    "$WORK/input-method-unstable-v2-protocol.c" \
    "$WORK/virtual-keyboard-unstable-v1-protocol.c" \
    "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "input-method client build failed"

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

# move_field <session> <x> <y> <case>: window-move the field to the
# content location, verified by window-status. Returns the surface id
# on stdout (the registry id, for the FOCUS KEYBOARD marker match).
move_field() {
    local session="$1" x="$2" y="$3" case="$4"
    local reply
    reply="$(bridge1 "{\"v\": 1, \"op\": \"window-move\", \"session\": \"$session\", \"x\": $x, \"y\": $y}")" || fail "window-move bridge failed"
    [ "$(jget "$reply" ok)" = "true" ] || fail "window-move failed: $reply"
    sleep 0.5
    reply="$(wstatus1 "\"session\": \"$session\"")"
    check_eq "$(jget "$reply" window x)" "$x" "$case" "field content x after move"
    check_eq "$(jget "$reply" window y)" "$y" "$case" "field content y after move"
    jget "$reply" window surface_id
}

# start_client <mode> <log-name>: map one client mode; sets CLIENT_PID /
# CLIENT_LOG for the caller.
start_client() {
    local mode="$1" log_name="$2"
    local client_log="$WORK/boot1/$log_name.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-input-method-client" "$mode" \
        >"$client_log" 2>&1 &
    CLIENT_PID=$!
    echo "$CLIENT_PID" >"$WORK/boot1/$log_name.pid"
    CLIENT_LOG="$client_log"
    sleep 1
}

# kill_client <pid>: terminate a client and wait for it to exit.
kill_client() {
    local pid="$1"
    kill "$pid" 2>/dev/null || true
    local deadline=$((SECONDS + 10))
    while kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    kill -0 "$pid" 2>/dev/null && fail "client $pid did not exit"
    sleep 0.5
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The IME first, then the field ------------------------------------------
# The IME must exist before the field enables: Smithay discards
# text-input requests while no input-method instance is bound.
start_client ime ime
IME_PID="$CLIENT_PID"; IME_LOG="$CLIENT_LOG"
wait_for "$IME_LOG" "IME READY pid=$IME_PID" "ime READY"
start_client field field
FIELD_PID="$CLIENT_PID"; FIELD_LOG="$CLIENT_LOG"; FIELD_SESSION="runtime:$FIELD_PID"
wait_for "$FIELD_LOG" "TI READY pid=$FIELD_PID" "field READY"
FIELD_ID="$(move_field "$FIELD_SESSION" 100 100 "setup")"

# --- 1. text-input-focus ----------------------------------------------------
begin_case
click 300 200
wait_for "$FIELD_LOG" "TI ENTER" "field TI ENTER"
wait_for "$FIELD_LOG" "TI KEYBOARD ENTER" "field KEYBOARD ENTER"
wait_for "$IME_LOG" "IME ACTIVATE" "ime ACTIVATE"
wait_for "$IME_LOG" "IME SURROUNDING text=hello cursor=5 anchor=5" "ime SURROUNDING"
wait_for "$IME_LOG" "IME CONTENT hint=0 purpose=0" "ime CONTENT"
wait_for "$IME_LOG" "IME DONE count=1" "ime DONE"
check_contains "$COMPOSITOR_LOG1" "FOCUS KEYBOARD surface=$FIELD_ID" "text-input-focus" "FOCUS KEYBOARD names the field"
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-state\"}")"
check_eq "$(jget "$reply" ok)" "true" "text-input-focus" "osk-state ok"
check_eq "$(jget "$reply" summoned)" "false" "text-input-focus" "not summoned on focus alone"
check_absent "$COMPOSITOR_LOG1" "OSK SHOWN" "text-input-focus" "no OSK SHOWN before summon"
end_case "text-input-focus"

# --- 2. ime-commit ----------------------------------------------------------
begin_case
wait_for "$FIELD_LOG" "TI COMMIT text=hello-ime" "field TI COMMIT"
wait_for "$FIELD_LOG" "TI PREEDIT text=pre cursor=0,3" "field TI PREEDIT"
wait_for "$FIELD_LOG" "TI DONE serial=" "field TI DONE"
end_case "ime-commit"

# --- 3. ime-popup -----------------------------------------------------------
begin_case
wait_for "$COMPOSITOR_LOG1" "IME POPUP new" "compositor IME POPUP new"
check_contains "$IME_LOG" "IME POPUP RECT x=10 y=10 w=5 h=20" "ime-popup" "popup rect is the cursor rectangle"
sleep 0.5
capture1 "$WORK/boot1/ime-popup.png"
pixel_is "$WORK/boot1/ime-popup.png" 115 115 magenta "ime-popup" "magenta popup at parent origin + cursor rect"
end_case "ime-popup"

# --- 4. osk-summon ----------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-show\"}")"
check_eq "$(jget "$reply" ok)" "true" "osk-summon" "osk-show ok"
check_eq "$(jget "$reply" summoned)" "true" "osk-summon" "osk-show summoned"
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-state\"}")"
check_eq "$(jget "$reply" summoned)" "true" "osk-summon" "osk-state summoned after show"
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-show\"}")"
check_eq "$(jget "$reply" ok)" "true" "osk-summon" "second osk-show ok (idempotent)"
check_eq "$(jget "$reply" summoned)" "true" "osk-summon" "second osk-show still summoned"
check_contains "$COMPOSITOR_LOG1" "OSK SHOWN" "osk-summon" "OSK SHOWN marker"
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-hide\"}")"
check_eq "$(jget "$reply" ok)" "true" "osk-summon" "osk-hide ok"
check_eq "$(jget "$reply" summoned)" "false" "osk-summon" "osk-hide not summoned"
reply="$(bridge1 "{\"v\": 1, \"op\": \"osk-state\"}")"
check_eq "$(jget "$reply" summoned)" "false" "osk-summon" "osk-state not summoned after hide"
check_contains "$COMPOSITOR_LOG1" "OSK HIDDEN" "osk-summon" "OSK HIDDEN marker"
end_case "osk-summon"

# --- 5. virtual-keyboard ----------------------------------------------------
begin_case
start_client vk vk
VK_PID="$CLIENT_PID"; VK_LOG="$CLIENT_LOG"
wait_for "$VK_LOG" "VK READY pid=$VK_PID" "vk READY"
wait_for "$VK_LOG" "VK SENT key=30" "vk SENT"
wait_for "$FIELD_LOG" "TI KEY key=30 state=pressed" "field VK key pressed"
wait_for "$FIELD_LOG" "TI KEY key=30 state=released" "field VK key released"
end_case "virtual-keyboard"

# --- 6. osk-overlay ---------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"window-maximize\", \"session\": \"$FIELD_SESSION\"}")"
check_eq "$(jget "$reply" ok)" "true" "osk-overlay" "window-maximize ok"
sleep 1
start_client osk osk
OSK_PID="$CLIENT_PID"; OSK_LOG="$CLIENT_LOG"
wait_for "$OSK_LOG" "OSK READY pid=$OSK_PID" "osk READY"
sleep 0.5
capture1 "$WORK/boot1/osk-overlay.png"
pixel_is "$WORK/boot1/osk-overlay.png" 100 700 fieldblue "osk-overlay" "field still reaches (100,700) — no reflow"
pixel_is "$WORK/boot1/osk-overlay.png" 100 790 fieldblue "osk-overlay" "field still reaches (100,790) — no reflow"
pixel_is "$WORK/boot1/osk-overlay.png" 640 700 osk-slate "osk-overlay" "OSK slate at (640,700)"
BEFORE_FOCUS="$(count_matches "$COMPOSITOR_LOG1" "FOCUS KEYBOARD")"
click 640 700
wait_for "$OSK_LOG" "OSK PRESS" "osk PRESS"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "FOCUS KEYBOARD")" "$BEFORE_FOCUS" "osk-overlay" "no new FOCUS KEYBOARD after the OSK click"
check_contains "$COMPOSITOR_LOG1" "FOCUS KEYBOARD surface=$FIELD_ID" "osk-overlay" "last FOCUS KEYBOARD still names the field"
kill_client "$OSK_PID"
sleep 0.5
capture1 "$WORK/boot1/osk-overlay-after.png"
pixel_is "$WORK/boot1/osk-overlay-after.png" 640 700 fieldblue "osk-overlay" "field blue again at (640,700) after the OSK closes"
end_case "osk-overlay"

stop_stack "$WORK/boot1"

if pgrep -f "sevyn-input-method-clien[t]" >/dev/null 2>&1; then
    fail "input-method client processes remain after compositor shutdown"
fi

echo "input-method-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "input-method-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "input-method-check: PASS — input method proven (text-input focus + IME commit + popup + OSK summon + virtual keyboard + OSK overlay)"
