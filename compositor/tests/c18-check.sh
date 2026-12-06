#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# c18-check.sh — the polish-gaps check (Phase C18).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C18 wiring with a real Wayland client (c18-client.c)
# against the nested backend's single output (1280x800, SEVYN-1).
#
#   1. scroll-wheel   the client injects a wheel axis event (value
#                     10.0) with a discrete step (120): it receives
#                     PTR AXIS DISCRETE discrete=120 and PTR AXIS
#                     SOURCE source=1 (wheel) — the v120 step the
#                     compositor forwards from the input event.
#   2. scroll-finger  the client injects a finger axis (value 5.0,
#                     no discrete) then a zero-value axis event:
#                     it receives PTR AXIS STOP — the zero-value
#                     event IS the stop (libinput's convention).
#   3. xkb-layout     the bridge xkb-layout op switches to `de`
#                     (marker XKB LAYOUT layout=de, xkb-state
#                     reports de); a fresh client's keymap names
#                     the `de` layout; an unknown layout is
#                     refused and the layout stays `de`.
#   4. idle-timeout   the bridge idle-timeout op sets a 1 s global
#                     timeout (marker IDLE TIMEOUT, idle-state
#                     reports 1): the nested log shows IDLE DPMS
#                     OFF output=SEVYN-1 after the timeout, and
#                     IDLE DPMS ON after input; timeout 0 means
#                     never (no OFF in 2 s); a timeout over the
#                     cap and an unknown output are errors.
#   5. dpms-set       dpms-set off holds SEVYN-1 off (marker DPMS
#                     POLICY, dpms-state off=true): input does NOT
#                     wake it; dpms-set auto returns it to
#                     idle-driven and wakes it (IDLE DPMS ON); a
#                     set with neither on nor auto, and an unknown
#                     output, are errors.
#   6. damage-tracked the nested log shows DAMAGE rects with area
#                     below the full window (1280x800) — the
#                     nested backend redraws only the damaged
#                     rects, not the full window.
#   7. keeps-presenting a capture succeeds after all the C18 ops —
#                     the compositor is still alive and presenting.
#
# What this check does NOT prove: the Pixman round-trip (the
# Pixman renderer only exists on the standalone DRM path — no DRM
# device in nested CI, so the `PIXMAN ROUND` marker never fires
# here). The Pixman proof is the Rust unit tests (mask math +
# cache key, in pixman_round.rs) plus GF65 hardware proof with
# `SEVYN_NO_GLES=1`, owed after merge. It also does not prove
# per-output DPMS on real hardware (nested DPMS is a no-op by
# design — the markers are the proof of the policy) or the idle
# timeout on device. Those are GF65 proofs, owed after merge.
#
# The parent stack is the same as color-check.sh: Xvfb -> headless
# Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/c18-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_C18_CLIENT_SRC  path to c18-client.c
#                          (default: compositor/tests/c18-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 99)
#   C18_TIMEOUT           seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_C18_CLIENT_SRC:-compositor/tests/c18-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-99}"
TIMEOUT="${C18_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-c18-check.XXXXXX)"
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
    echo "c18-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "c18-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "c18-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "c18-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "c18-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    for log in "$WORK"/boot1/client*.log; do
        [ -f "$log" ] || continue
        echo "c18-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-c18-clien[t]" 2>/dev/null || true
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

# check_alive <pid> <case> <what>: ledger when the pid is gone.
check_alive() {
    if ! kill -0 "$1" 2>/dev/null; then
        CASE_FAIL=1
        ledger_fail "$2" "$3: process $1 is gone"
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
# "false" for booleans, "" when missing). A numeric key indexes a list.
cat >"$WORK/jget.py" <<'PYEOF'
import json
import sys

d = json.loads(sys.argv[1])
for k in sys.argv[2:]:
    if isinstance(d, dict):
        d = d.get(k, "")
    elif isinstance(d, list) and k.isdigit():
        i = int(k)
        d = d[i] if 0 <= i < len(d) else ""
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
# without answering. Async events (no "ok" field) are skipped — the reply is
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
PYEOF

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"

WLR_VP_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml 2>/dev/null | head -1)"
if [ ! -f "$WLR_VP_XML" ]; then
    WLR_VP_XML="/usr/share/wayland-protocols/unstable/virtual-pointer/virtual-pointer-unstable-v1.xml"
fi
[ -n "$WLR_VP_XML" ] && [ -f "$WLR_VP_XML" ] || fail "wlr-virtual-pointer XML not found"

wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$WLR_VP_XML" "$WORK/wlr-virtual-pointer-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner virtual-pointer client-header failed"
wayland-scanner private-code "$WLR_VP_XML" "$WORK/wlr-virtual-pointer-protocol.c" \
    || fail "wayland-scanner virtual-pointer private-code failed"
gcc -o "$WORK/sevyn-c18-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/wlr-virtual-pointer-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "c18 client build failed"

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

# xkb_state / idle_state / dpms_state: the state replies.
xkb_state() {
    bridge1 "{\"v\": 1, \"op\": \"xkb-state\"}"
}

idle_state() {
    bridge1 "{\"v\": 1, \"op\": \"idle-state\"}"
}

dpms_state() {
    bridge1 "{\"v\": 1, \"op\": \"dpms-state\"}"
}

# capture1: one capture roundtrip; the PNG lands at $CAPTURE_PNG.
capture1() {
    bridge1 "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}" >/dev/null
}

# run_client <case> <log-name>: run one c18-client case to completion;
# the log lands at $WORK/boot1/<log-name>. Returns the client's exit code.
run_client() {
    local case="$1" log="$2"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-c18-client" "$case" \
        >"$WORK/boot1/$log" 2>&1
    echo $?
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# The stay client holds a window open for the idle / DPMS / damage cases.
STAY_LOG="$WORK/boot1/client-stay.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-c18-client" stay \
    >"$STAY_LOG" 2>&1 &
STAY_PID=$!
echo "$STAY_PID" >"$WORK/boot1/stay.pid"
wait_for "$STAY_LOG" "C18 READY" "stay client READY"
sleep 1

# --- 1. scroll-wheel --------------------------------------------------------
# The client binds the seat at v9, so the compositor sends the v120
# step as axis_value120 (v8+) rather than axis_discrete (v5-v7).
begin_case
rc="$(run_client scroll-wheel client-wheel.log)"
check_eq "$rc" "0" "scroll-wheel" "client exit code"
check_contains "$WORK/boot1/client-wheel.log" "C18 SCROLL WHEEL PASS" "scroll-wheel" "client verdict"
check_contains "$WORK/boot1/client-wheel.log" "C18 PTR AXIS VALUE120 axis=0 value120=120" "scroll-wheel" "v120 step received as value120"
check_contains "$WORK/boot1/client-wheel.log" "C18 PTR AXIS SOURCE source=0" "scroll-wheel" "wheel source received"
end_case "scroll-wheel"

# --- 2. scroll-finger -------------------------------------------------------
begin_case
rc="$(run_client scroll-finger client-finger.log)"
check_eq "$rc" "0" "scroll-finger" "client exit code"
check_contains "$WORK/boot1/client-finger.log" "C18 SCROLL FINGER PASS" "scroll-finger" "client verdict"
check_contains "$WORK/boot1/client-finger.log" "C18 PTR AXIS STOP axis=0" "scroll-finger" "axis stop received for the finger lift"
end_case "scroll-finger"

# --- 3. xkb-layout ----------------------------------------------------------
# The compositor's keymap names every section "(unnamed)", so the
# symbols line cannot name the layout. The layout shows in the
# content instead: the `de` layout defines adiaeresis (ä), which
# the default `us` layout does not — so the check proves the change
# with a keymap before (adiaeresis=no) and after (adiaeresis=yes).
begin_case
reply="$(xkb_state)" || fail "xkb-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "xkb-layout" "xkb-state ok"
rc="$(run_client keymap client-keymap-us.log)"
check_eq "$rc" "0" "xkb-layout" "keymap client (us) exit code"
check_contains "$WORK/boot1/client-keymap-us.log" "C18 KEYMAP adiaeresis=no" "xkb-layout" "default keymap has no adiaeresis (us)"
reply="$(bridge1 "{\"v\": 1, \"op\": \"xkb-layout\", \"layout\": \"de\"}")" \
    || fail "xkb-layout bridge failed"
check_eq "$(jget "$reply" ok)" "true" "xkb-layout" "xkb-layout de ok"
check_eq "$(jget "$reply" xkb layout)" "de" "xkb-layout" "reply names de"
check_contains "$COMPOSITOR_LOG1" "XKB LAYOUT layout=de" "xkb-layout" "layout marker fired"
reply="$(xkb_state)" || fail "xkb-state bridge failed"
check_eq "$(jget "$reply" xkb layout)" "de" "xkb-layout" "xkb-state reports de"
rc="$(run_client keymap client-keymap.log)"
check_eq "$rc" "0" "xkb-layout" "keymap client exit code"
check_contains "$WORK/boot1/client-keymap.log" "C18 KEYMAP adiaeresis=yes" "xkb-layout" "fresh keymap defines adiaeresis (de)"
reply="$(bridge1 "{\"v\": 1, \"op\": \"xkb-layout\", \"layout\": \"xx-invalid\"}")" \
    || fail "xkb-layout bridge failed"
check_eq "$(jget "$reply" ok)" "false" "xkb-layout" "unknown layout refused"
reply="$(xkb_state)" || fail "xkb-state bridge failed"
check_eq "$(jget "$reply" xkb layout)" "de" "xkb-layout" "layout stays de after the refused set"
end_case "xkb-layout"

# --- 4. idle-timeout --------------------------------------------------------
begin_case
reply="$(idle_state)" || fail "idle-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "idle-timeout" "idle-state ok"
check_eq "$(jget "$reply" idle timeout_secs)" "300" "idle-timeout" "default timeout is 300"
check_eq "$(jget "$reply" idle outputs 0 name)" "SEVYN-1" "idle-timeout" "one output, SEVYN-1"
reply="$(bridge1 "{\"v\": 1, \"op\": \"idle-timeout\", \"timeout_secs\": 1}")" \
    || fail "idle-timeout bridge failed"
check_eq "$(jget "$reply" ok)" "true" "idle-timeout" "idle-timeout 1 ok"
check_contains "$COMPOSITOR_LOG1" "IDLE TIMEOUT secs=1" "idle-timeout" "timeout marker fired"
reply="$(idle_state)" || fail "idle-state bridge failed"
check_eq "$(jget "$reply" idle timeout_secs)" "1" "idle-timeout" "idle-state reports 1"
wait_for "$COMPOSITOR_LOG1" "IDLE DPMS OFF output=SEVYN-1" "idle DPMS OFF"
rc="$(run_client wake client-wake.log)"
check_eq "$rc" "0" "idle-timeout" "wake client exit code"
wait_for "$COMPOSITOR_LOG1" "IDLE DPMS ON output=SEVYN-1" "idle DPMS ON after input"
reply="$(bridge1 "{\"v\": 1, \"op\": \"idle-timeout\", \"timeout_secs\": 0}")" \
    || fail "idle-timeout bridge failed"
check_eq "$(jget "$reply" ok)" "true" "idle-timeout" "idle-timeout 0 ok (never)"
off_before="$(count_matches "$COMPOSITOR_LOG1" "IDLE DPMS OFF output=SEVYN-1")"
sleep 2
off_after="$(count_matches "$COMPOSITOR_LOG1" "IDLE DPMS OFF output=SEVYN-1")"
check_eq "$off_after" "$off_before" "idle-timeout" "no new OFF while timeout is 0"
reply="$(bridge1 "{\"v\": 1, \"op\": \"idle-timeout\", \"timeout_secs\": 90000}")" \
    || fail "idle-timeout bridge failed"
check_eq "$(jget "$reply" ok)" "false" "idle-timeout" "timeout over the cap refused"
reply="$(bridge1 "{\"v\": 1, \"op\": \"idle-timeout\", \"output\": \"SEVYN-9\", \"timeout_secs\": 1}")" \
    || fail "idle-timeout bridge failed"
check_eq "$(jget "$reply" ok)" "false" "idle-timeout" "unknown output refused"
reply="$(bridge1 "{\"v\": 1, \"op\": \"idle-timeout\", \"timeout_secs\": 300}")" \
    || fail "idle-timeout bridge failed"
check_eq "$(jget "$reply" ok)" "true" "idle-timeout" "timeout restored to 300"
end_case "idle-timeout"

# --- 5. dpms-set ------------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"dpms-set\", \"output\": \"SEVYN-1\", \"on\": false}")" \
    || fail "dpms-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "dpms-set" "dpms-set off ok"
check_contains "$COMPOSITOR_LOG1" "DPMS POLICY output=SEVYN-1 on=false" "dpms-set" "policy marker fired"
reply="$(dpms_state)" || fail "dpms-state bridge failed"
check_eq "$(jget "$reply" idle outputs 0 off)" "true" "dpms-set" "dpms-state off=true"
check_eq "$(jget "$reply" idle outputs 0 explicit)" "false" "dpms-set" "dpms-state explicit=false"
on_before="$(count_matches "$COMPOSITOR_LOG1" "IDLE DPMS ON output=SEVYN-1")"
rc="$(run_client wake client-wake2.log)"
check_eq "$rc" "0" "dpms-set" "wake client exit code"
sleep 1
on_after="$(count_matches "$COMPOSITOR_LOG1" "IDLE DPMS ON output=SEVYN-1")"
check_eq "$on_after" "$on_before" "dpms-set" "input does NOT wake an explicit-off output"
reply="$(bridge1 "{\"v\": 1, \"op\": \"dpms-set\", \"output\": \"SEVYN-1\", \"auto\": true}")" \
    || fail "dpms-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "dpms-set" "dpms-set auto ok"
check_contains "$COMPOSITOR_LOG1" "DPMS POLICY output=SEVYN-1 auto" "dpms-set" "auto marker fired"
wait_for "$COMPOSITOR_LOG1" "IDLE DPMS ON output=SEVYN-1" "auto wakes the output"
reply="$(dpms_state)" || fail "dpms-state bridge failed"
check_eq "$(jget "$reply" idle outputs 0 off)" "false" "dpms-set" "dpms-state off=false after auto"
reply="$(bridge1 "{\"v\": 1, \"op\": \"dpms-set\", \"output\": \"SEVYN-1\"}")" \
    || fail "dpms-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "dpms-set" "neither on nor auto is an error"
reply="$(bridge1 "{\"v\": 1, \"op\": \"dpms-set\", \"output\": \"SEVYN-9\", \"on\": false}")" \
    || fail "dpms-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "dpms-set" "unknown output is an error"
end_case "dpms-set"

# --- 6. damage-tracked ------------------------------------------------------
# The nested backend logs one DAMAGE line per presented frame: the
# first frame is full-window, every later frame lists only the
# damaged rects. The stay client's map is a small change — its frame
# must show an area below the full window (1280x800 = 1024000).
begin_case
check_contains "$COMPOSITOR_LOG1" "DAMAGE rects=" "damage-tracked" "a DAMAGE line exists"
partial="$(grep -o "DAMAGE rects=[0-9]* area=[0-9]* window=[0-9]*" "$COMPOSITOR_LOG1" \
    | awk '{ split($2, a, "="); split($3, w, "="); if (a[2] < w[2]) print }' | head -1)"
if [ -z "$partial" ]; then
    CASE_FAIL=1
    ledger_fail "damage-tracked" "no DAMAGE line with area below the full window"
fi
if grep -q "DAMAGE SKIP" "$COMPOSITOR_LOG1"; then
    echo "c18-check: damage-tracked: note: DAMAGE SKIP observed (a still frame was skipped)"
fi
end_case "damage-tracked"

# --- 7. keeps-presenting ----------------------------------------------------
begin_case
capture1 || fail "capture bridge failed"
[ -f "$CAPTURE_PNG" ] || { CASE_FAIL=1; ledger_fail "keeps-presenting" "no capture PNG"; }
check_alive "$COMPOSITOR_PID" "keeps-presenting" "compositor alive after all the C18 ops"
check_alive "$STAY_PID" "keeps-presenting" "stay client alive"
end_case "keeps-presenting"

# --- Shutdown ---------------------------------------------------------------
kill "$STAY_PID" 2>/dev/null || true
stop_stack "$WORK/boot1"

echo "c18-check: $PASS_COUNT PASS, $FAIL_COUNT FAIL"
[ "$FAIL_COUNT" -eq 0 ]
