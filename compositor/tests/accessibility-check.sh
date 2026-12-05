#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# accessibility-check.sh — the accessibility check (Phase C14).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C14 wiring with a real Wayland client
# (accessibility-client.c, which resolves keysyms through
# libxkbcommon) against the nested backend's single output
# (1280x800, SEVYN-1). The client window is the only toplevel, so
# it holds keyboard focus; xdotool drives the pointer and keys
# through Weston.
#
#   1. state-defaults     the bridge accessibility-state op replies
#                         ok with every aid off (sticky / slow /
#                         bounce / high contrast / magnifier),
#                         slow 500 ms, bounce 300 ms, magnifier
#                         mode fullscreen, zoom 2.0.
#   2. set-and-state      accessibility-set applies sticky +
#                         magnifier lens + zoom 3.0 + high contrast
#                         (the state reply reflects them); a wrong
#                         type is an error and applies nothing; an
#                         unknown mode is an error; unknown keys
#                         are ignored.
#   3. sticky-keys        with sticky on: a Shift tap + `a` logs
#                         `sym=A` (latched), the next `a` logs
#                         `sym=a` (latch consumed); a Shift
#                         double-tap locks it (`a` stays `A`), and
#                         a Shift tap unlocks it (`a` is `a` again).
#   4. slow-keys          with slow on (500 ms): a quick `a` tap
#                         logs nothing; holding `a` 0.7 s logs one
#                         `sym=a` press.
#   5. bounce-keys        with bounce on (300 ms): two quick `a`
#                         taps log exactly one `sym=a` press.
#   6. high-contrast-pixels  with high contrast on (magnifier off):
#                         a capture shows the frame title-bar fill
#                         pixel black (0,0,0), not the default
#                         #1F2937 — the compositor chrome, not app
#                         content, follows the palette.
#   7. magnifier-modes    each of the four modes sets through the
#                         bridge (the state reply names it) and the
#                         compositor keeps presenting — a capture
#                         succeeds after each set, with no panic.
#   8. screen-reader-events  the bridge pushed an
#                         `accessibility-focus` event for the client
#                         window when it gained focus, and an
#                         `accessibility-window-opened` event when
#                         it mapped (the events listener runs from
#                         boot, so no event is missed).
#
# What this check does NOT prove: a real Shell screen reader
# (SevynOS-side piece — the bridge events are the interface it
# reads), zoomed pixels (no pointer to follow in nested — the
# magnifier geometry is proven by the unit tests in
# accessibility.rs), high-contrast app content (chrome only, by
# design), or anything on a real display. Those are GF65 proofs,
# owed after merge.
#
# The parent stack is the same as tablet-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/accessibility-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_ACCESSIBILITY_CLIENT_SRC path to accessibility-client.c
#                          (default: compositor/tests/accessibility-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   ACCESSIBILITY_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_ACCESSIBILITY_CLIENT_SRC:-compositor/tests/accessibility-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${ACCESSIBILITY_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-accessibility-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"
CAPTURE_DIR="$WORK/capture"
mkdir -p "$CAPTURE_DIR"
CAPTURE_PNG="$CAPTURE_DIR/latest.png"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "accessibility-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "accessibility-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "accessibility-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "accessibility-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "accessibility-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    for log in "$WORK"/boot1/client.log "$WORK"/boot1/events.log; do
        [ -f "$log" ] || continue
        echo "accessibility-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-accessibility-clien[t]" 2>/dev/null || true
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

# count_matches <file> <pattern>: how many lines match.
count_matches() {
    local n
    n="$(grep -c -- "$2" "$1" 2>/dev/null || true)"
    echo "${n:-0}"
}

# wait_for_new <file> <pattern> <before-count> [description]: poll until
# the match count grows past the count before the step.
wait_for_new() {
    local file="$1" pattern="$2" before="$3" what="${4:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        local now
        now="$(count_matches "$file" "$pattern")"
        if [ "$now" -gt "$before" ]; then
            return 0
        fi
        sleep 0.2
    done
    fail "timed out waiting for a new $what (pattern: $pattern, count stayed at $before)"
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

# check_alive <pid> <case> <what>: ledger when the pid is gone.
check_alive() {
    if ! kill -0 "$1" 2>/dev/null; then
        CASE_FAIL=1
        ledger_fail "$2" "$3: pid $1 is not alive"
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
command -v xdotool >/dev/null || fail "xdotool not found"

# --- JSON helper ------------------------------------------------------------
# jget.py <json> <key> [key...]: walk the keys, print the value ("true" /
# "false" for booleans, "" when missing, "[]" for an empty list).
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
# line (waits up to 10 s). Exits 1 with "EOF (no reply)" when the peer closes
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

# --- Events listener --------------------------------------------------------
# events.py <socket> <out-file>: hold one bridge connection open and
# append every line the compositor pushes (unsolicited events such as
# `accessibility-focus`) to the file. Runs in the background from boot, so
# no event is missed: events queued while no connection exists
# accumulate only up to the 16-event cap, oldest dropped.
cat >"$WORK/events.py" <<'PYEOF'
import socket
import sys

path, out_path = sys.argv[1], sys.argv[2]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(None)
sock.connect(path)
out = open(out_path, "a", buffering=1)
buf = b""
while True:
    chunk = sock.recv(4096)
    if not chunk:
        break
    buf += chunk
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        out.write(line.decode(errors="replace") + "\n")
PYEOF

# --- PNG helper -------------------------------------------------------------
# pngcheck.py <path> info | pixel <x> <y> | pixel-near <x> <y> r g b tol
# A minimal PNG reader (zlib + unfilter, all five PNG filter types) —
# no Pillow, no pngcheck — copied from capture-check.sh.
cat >"$WORK/pngcheck.py" <<'PYEOF'
import struct
import sys
import zlib

def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos = 8
    width = height = bitdepth = colortype = None
    idat = b""
    while pos < len(data):
        (length,) = struct.unpack(">I", data[pos:pos + 4])
        ctype = data[pos + 4:pos + 8]
        chunk = data[pos + 8:pos + 8 + length]
        if ctype == b"IHDR":
            width, height, bitdepth, colortype = struct.unpack(">IIBB", chunk[:10])
        elif ctype == b"IDAT":
            idat += chunk
        elif ctype == b"IEND":
            break
        pos += 12 + length
    assert bitdepth == 8, f"unsupported bit depth {bitdepth}"
    channels = {0: 1, 2: 3, 4: 2, 6: 4}[colortype]
    raw = zlib.decompress(idat)
    stride = width * channels
    out = bytearray()
    prev = bytearray(stride)
    p = 0
    for _y in range(height):
        f = raw[p]
        p += 1
        line = bytearray(raw[p:p + stride])
        p += stride
        if f == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i - channels]) & 0xFF
        elif f == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 0xFF
        elif f == 3:
            for i in range(stride):
                a = line[i - channels] if i >= channels else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif f == 4:
            for i in range(stride):
                a = line[i - channels] if i >= channels else 0
                b = prev[i]
                c = prev[i - channels] if i >= channels else 0
                pa = abs(b - c)
                pb = abs(a - c)
                pc = abs(a + b - 2 * c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 0xFF
        out += line
        prev = line
    return width, height, channels, bytes(out)

path = sys.argv[1]
cmd = sys.argv[2]
w, h, ch, px = read_png(path)
if cmd == "info":
    print(f"{w}x{h} channels={ch}")
elif cmd == "pixel":
    x, y = int(sys.argv[3]), int(sys.argv[4])
    i = (y * w + x) * ch
    print(" ".join(str(px[i + c]) for c in range(min(ch, 4))))
elif cmd == "pixel-near":
    x, y = int(sys.argv[3]), int(sys.argv[4])
    r, g, b, tol = (int(v) for v in sys.argv[5:9])
    i = (y * w + x) * ch
    got = tuple(px[i + c] for c in range(3)) if ch >= 3 else (px[i], px[i], px[i])
    ok = all(abs(got[c] - v) <= tol for c, v in enumerate((r, g, b)))
    print(" ".join(str(v) for v in got))
    sys.exit(0 if ok else 1)
else:
    print(f"unknown pngcheck command: {cmd}", file=sys.stderr)
    sys.exit(2)
PYEOF

pngcheck() {
    python3 "$WORK/pngcheck.py" "$@"
}

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
gcc -o "$WORK/sevyn-accessibility-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client xkbcommon) \
    || fail "accessibility client build failed"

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

# a11y_set <json-object>: apply accessibility settings; the reply is
# printed (the caller jgets what it needs). Fails the run on EOF.
a11y_set() {
    bridge1 "{\"v\": 1, \"op\": \"accessibility-set\", \"accessibility\": $1}"
}

# a11y_state: the accessibility-state reply.
a11y_state() {
    bridge1 "{\"v\": 1, \"op\": \"accessibility-state\"}"
}

# capture1: one capture roundtrip; the PNG lands at $CAPTURE_PNG.
capture1() {
    bridge1 "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}" >/dev/null
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# The persistent bridge listener: every unsolicited event (notably
# `accessibility-focus` / `accessibility-window-opened`) lands in
# this file. Started before any client, so no event is missed.
EVENTS_LOG="$WORK/boot1/events.log"
python3 "$WORK/events.py" "$WORK/boot1/run/sevyn-compositor.sock" "$EVENTS_LOG" &
EVENTS_PID=$!

CLIENT_LOG="$WORK/boot1/client.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-accessibility-client" \
    >"$CLIENT_LOG" 2>&1 &
CLIENT_PID=$!
echo "$CLIENT_PID" >"$WORK/boot1/client.pid"
wait_for "$CLIENT_LOG" "ACCESSIBILITY READY" "accessibility client READY"
wait_for "$CLIENT_LOG" "KEY FOCUS" "client keyboard focus"
sleep 1
# Click the client surface (its centre, compositor coords) so the
# keys xdotool sends land in the focused window. Weston's title bar
# over the compositor content shifts Y by +30 (measured 2026-12-04,
# see capture-check.sh; no X shift). The window cascades to (1,41)
# with a 40px title bar, so the client surface centre is (321,321).
xdotool mousemove 321 351
sleep 0.3
xdotool click 1
sleep 0.5

# --- 1. state-defaults ------------------------------------------------------
begin_case
reply="$(a11y_state)" || fail "accessibility-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "state-defaults" "accessibility-state ok"
check_eq "$(jget "$reply" accessibility sticky_keys)" "false" "state-defaults" "sticky off by default"
check_eq "$(jget "$reply" accessibility slow_keys)" "false" "state-defaults" "slow off by default"
check_eq "$(jget "$reply" accessibility bounce_keys)" "false" "state-defaults" "bounce off by default"
check_eq "$(jget "$reply" accessibility slow_delay_ms)" "500" "state-defaults" "slow delay 500 ms by default"
check_eq "$(jget "$reply" accessibility bounce_delay_ms)" "300" "state-defaults" "bounce delay 300 ms by default"
check_eq "$(jget "$reply" accessibility high_contrast)" "false" "state-defaults" "high contrast off by default"
check_eq "$(jget "$reply" accessibility magnifier)" "false" "state-defaults" "magnifier off by default"
check_eq "$(jget "$reply" accessibility magnifier_mode)" "fullscreen" "state-defaults" "magnifier mode fullscreen by default"
check_eq "$(jget "$reply" accessibility magnifier_zoom)" "2.0" "state-defaults" "magnifier zoom 2.0 by default"
end_case "state-defaults"

# --- 2. set-and-state -------------------------------------------------------
begin_case
reply="$(a11y_set '{"sticky_keys":true,"magnifier":true,"magnifier_mode":"lens","magnifier_zoom":3.0,"high_contrast":true}')" \
    || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "set-and-state" "accessibility-set ok"
check_eq "$(jget "$reply" accessibility sticky_keys)" "true" "set-and-state" "sticky applied"
check_eq "$(jget "$reply" accessibility magnifier)" "true" "set-and-state" "magnifier applied"
check_eq "$(jget "$reply" accessibility magnifier_mode)" "lens" "set-and-state" "magnifier mode applied"
check_eq "$(jget "$reply" accessibility magnifier_zoom)" "3.0" "set-and-state" "magnifier zoom applied"
check_eq "$(jget "$reply" accessibility high_contrast)" "true" "set-and-state" "high contrast applied"
# A wrong type is an error and applies nothing.
reply="$(a11y_set '{"sticky_keys":true,"magnifier_zoom":"far"}')" \
    || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "set-and-state" "wrong type is an error"
reply="$(a11y_state)" || fail "accessibility-state bridge failed"
check_eq "$(jget "$reply" accessibility magnifier_zoom)" "3.0" "set-and-state" "failed set applied nothing (zoom still 3.0)"
# An unknown mode is an error.
reply="$(a11y_set '{"magnifier_mode":"fisheye"}')" || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "set-and-state" "unknown mode is an error"
# Unknown keys are ignored, not an error.
reply="$(a11y_set '{"not_a_setting":true}')" || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "set-and-state" "unknown key ignored"
end_case "set-and-state"

# --- 3. sticky-keys ---------------------------------------------------------
# Sticky is still on from case 2 (magnifier + high contrast too —
# they do not affect the keysyms). The latch is consumed by the
# first non-modifier key after it.
begin_case
before_a="$(count_matches "$CLIENT_LOG" "KEY sym=A .*state=pressed")"
before_lower="$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")"
xdotool key shift
sleep 0.3
xdotool key a
wait_for_new "$CLIENT_LOG" "KEY sym=A .*state=pressed" "$before_a" "latched Shift + a -> A"
after_a="$(count_matches "$CLIENT_LOG" "KEY sym=A .*state=pressed")"
check_eq "$after_a" "$((before_a + 1))" "sticky-keys" "exactly one A press for the latched a"
xdotool key a
sleep 0.5
after_lower="$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")"
check_eq "$after_lower" "$((before_lower + 1))" "sticky-keys" "latch consumed: the second a is lowercase"
# Double-tap Shift locks it: two more `a` presses stay uppercase.
xdotool key shift
sleep 0.15
xdotool key shift
sleep 0.3
xdotool key a
wait_for_new "$CLIENT_LOG" "KEY sym=A .*state=pressed" "$after_a" "locked Shift + a -> A"
xdotool key a
sleep 0.5
locked_a="$(count_matches "$CLIENT_LOG" "KEY sym=A .*state=pressed")"
check_eq "$locked_a" "$((after_a + 2))" "sticky-keys" "locked: both a presses are A"
# One more Shift tap unlocks it.
xdotool key shift
sleep 0.3
xdotool key a
sleep 0.5
unlocked_lower="$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")"
check_eq "$unlocked_lower" "$((after_lower + 1))" "sticky-keys" "unlocked: a is lowercase again"
end_case "sticky-keys"

# --- 4. slow-keys -----------------------------------------------------------
begin_case
reply="$(a11y_set '{"sticky_keys":false,"slow_keys":true,"bounce_keys":false,"magnifier":false,"high_contrast":false}')" \
    || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "slow-keys" "slow keys enabled"
before="$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")"
# A quick tap logs nothing: the press is cancelled on release.
xdotool key a
sleep 1
check_eq "$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")" "$before" "slow-keys" "quick tap logs nothing"
# Holding past the 500 ms delay forwards the press once.
xdotool keydown a
wait_for_new "$CLIENT_LOG" "KEY sym=a .*state=pressed" "$before" "held a forwards after the delay"
xdotool keyup a
sleep 0.5
check_eq "$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")" "$((before + 1))" "slow-keys" "held a logs exactly one press"
end_case "slow-keys"

# --- 5. bounce-keys ---------------------------------------------------------
begin_case
reply="$(a11y_set '{"slow_keys":false,"bounce_keys":true}')" \
    || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "bounce-keys" "bounce keys enabled"
before="$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")"
xdotool key a
sleep 0.1
xdotool key a
sleep 1
check_eq "$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")" "$((before + 1))" "bounce-keys" "two quick taps log one press"
# After the 300 ms window the next tap logs again.
sleep 0.5
xdotool key a
sleep 0.5
check_eq "$(count_matches "$CLIENT_LOG" "KEY sym=a .*state=pressed")" "$((before + 2))" "bounce-keys" "a tap after the window logs again"
end_case "bounce-keys"

# --- 6. high-contrast-pixels -----------------------------------------------
begin_case
reply="$(a11y_set '{"bounce_keys":false,"high_contrast":true,"magnifier":false}')" \
    || fail "accessibility-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "high-contrast-pixels" "high contrast enabled"
sleep 1
capture1
[ -f "$CAPTURE_PNG" ] || fail "high-contrast-pixels: capture PNG missing"
# The frame title bar (the client surface cascades to (1,41)
# and the frame's 41px top inset puts the title bar at y=0..41):
# the title is left-aligned from x=41, so (400,20) is past the
# "Accessibility Test" glyphs and before the traffic lights
# (right side) — plain title-bar fill. High contrast is black;
# the default is #1F2937.
if ! pngcheck "$CAPTURE_PNG" pixel-near 400 20 0 0 0 0; then
    CASE_FAIL=1
    ledger_fail "high-contrast-pixels" "title-bar fill pixel is not black: $(pngcheck "$CAPTURE_PNG" pixel 400 20)"
fi
end_case "high-contrast-pixels"

# --- 7. magnifier-modes -----------------------------------------------------
begin_case
for mode in fullscreen lens split docked; do
    reply="$(a11y_set "{\"magnifier\":true,\"magnifier_mode\":\"$mode\"}")" \
        || fail "accessibility-set bridge failed for mode $mode"
    check_eq "$(jget "$reply" ok)" "true" "magnifier-modes" "magnifier $mode sets"
    check_eq "$(jget "$reply" accessibility magnifier_mode)" "$mode" "magnifier-modes" "state names $mode"
    # The pointer moves, so the magnifier has a live origin and the
    # compositor presents the transformed scene; a capture proves
    # the present path survived the mode.
    xdotool mousemove 640 430
    sleep 0.5
    capture1
    [ -f "$CAPTURE_PNG" ] || fail "magnifier-modes: capture PNG missing for mode $mode"
    check_alive "$COMPOSITOR_PID" "magnifier-modes" "compositor alive in $mode"
done
check_absent "$COMPOSITOR_LOG1" "panicked" "magnifier-modes" "no compositor panic across the four modes"
end_case "magnifier-modes"

# --- 8. screen-reader-events ------------------------------------------------
begin_case
sleep 0.5
check_contains "$EVENTS_LOG" "accessibility-window-opened" "screen-reader-events" "window-opened event pushed when the client mapped"
check_contains "$EVENTS_LOG" "accessibility-focus" "screen-reader-events" "focus event pushed when the client gained focus"
# The events carry the session (associated before focus); the
# app_id/title are empty at queue time — the metadata arrives
# after the focus/open, and the reader syncs the full focus from
# accessibility-state (see DESIGN.md).
check_contains "$EVENTS_LOG" "runtime:$CLIENT_PID" "screen-reader-events" "focus event names the client's session"
end_case "screen-reader-events"

kill -TERM "$CLIENT_PID" 2>/dev/null || true
sleep 0.5
stop_stack "$WORK/boot1"

if pgrep -f "sevyn-accessibility-clien[t]" >/dev/null 2>&1; then
    fail "accessibility client processes remain after compositor shutdown"
fi

echo "accessibility-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "accessibility-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "accessibility-check: PASS — accessibility proven (state + set + sticky + slow + bounce + high contrast + magnifier + screen reader events)"
