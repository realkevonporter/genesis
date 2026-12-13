#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# color-check.sh — the HDR / color-management check (Phase C17).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C17 wiring with a real Wayland client (color-client.c)
# against the nested backend's single output (1280x800, SEVYN-1).
# The client window is the only toplevel, so it holds keyboard focus.
#
#   1. manager-advertised  the color manager is advertised at v3 and
#                         sends its supported TFs (incl. st2084_pq
#                         + hlg), primaries (incl. bt2020), features
#                         (incl. parametric) and intents, then done;
#                         the representation manager sends its
#                         coefficients / chroma locations, then done.
#   2. description-set     the client creates a PQ/BT.2020 description
#                         (creator params, ready + info events name
#                         st2084_pq / bt2020), sets it on its surface,
#                         and the compositor logs the HDR attach.
#   3. preferred-feedback  the feedback's get_preferred returns a
#                         ready description for the nested output
#                         (sRGB — no EDID in nested, so no HDR).
#   4. bridge-state        the bridge color-state op replies ok with
#                         one output: hdr false, hdr_capable false,
#                         primaries srgb, eotf srgb, peak 100.
#   5. bridge-set          color-set hdr:true on SEVYN-1 is refused
#                         (not HDR-capable in nested); hdr:false is
#                         ok; an unknown output is an error; a
#                         missing hdr is an error; the state is
#                         unchanged after the refused sets.
#   6. keeps-presenting    a capture succeeds after the HDR client
#                         maps — the tone-map path (PQ surface on an
#                         SDR output) runs without crashing the frame.
#   7. program-compiled    the compositor compiled the color program
#                         on its first frame.
#
# What this check does NOT prove: PQ on the wire (no HDR display in
# nested — the EDID path is proven by the unit tests in edid.rs and
# the connector apply by the DRM claim path), HDR signalling to a
# real display, or Chromium HDR (adopted elements are not converted
# in v1). Those are GF65 proofs, owed after merge.
#
# The parent stack is the same as accessibility-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/color-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_COLOR_CLIENT_SRC path to color-client.c
#                          (default: compositor/tests/color-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   COLOR_TIMEOUT         seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_COLOR_CLIENT_SRC:-compositor/tests/color-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${COLOR_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-color-check.XXXXXX)"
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
    echo "color-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "color-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "color-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "color-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "color-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    for log in "$WORK"/boot1/client.log; do
        [ -f "$log" ] || continue
        echo "color-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-color-clien[t]" 2>/dev/null || true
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

# The color-management XML: the wayland-protocols crate's copy (0.32.13 —
# the same bindings the compositor uses) first — the system staging copy
# is older and lacks the windows_bt2100 feature the client logs.
COLOR_MGMT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/color-management/color-management-v1.xml 2>/dev/null | head -1)"
if [ ! -f "$COLOR_MGMT_XML" ]; then
    COLOR_MGMT_XML="/usr/share/wayland-protocols/staging/color-management/color-management-v1.xml"
fi
[ -n "$COLOR_MGMT_XML" ] && [ -f "$COLOR_MGMT_XML" ] || fail "color-management XML not found"

# The color-representation XML: the vendored copy (the crate's is an
# older draft — see compositor/src/color/representation.rs).
COLOR_REPR_XML="compositor/protocols/color-representation-v1.xml"
[ -f "$COLOR_REPR_XML" ] || fail "color-representation XML not found: $COLOR_REPR_XML"

wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$COLOR_MGMT_XML" "$WORK/wp-color-management-v1-client-protocol.h" \
    || fail "wayland-scanner color-management client-header failed"
wayland-scanner private-code "$COLOR_MGMT_XML" "$WORK/wp-color-management-v1-protocol.c" \
    || fail "wayland-scanner color-management private-code failed"
wayland-scanner client-header "$COLOR_REPR_XML" "$WORK/wp-color-representation-v1-client-protocol.h" \
    || fail "wayland-scanner color-representation client-header failed"
wayland-scanner private-code "$COLOR_REPR_XML" "$WORK/wp-color-representation-v1-protocol.c" \
    || fail "wayland-scanner color-representation private-code failed"
gcc -o "$WORK/sevyn-color-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/wp-color-management-v1-protocol.c" \
    "$WORK/wp-color-representation-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "color client build failed"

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

# color_state: the color-state reply.
color_state() {
    bridge1 "{\"v\": 1, \"op\": \"color-state\"}"
}

# capture1: one capture roundtrip; the PNG lands at $CAPTURE_PNG.
capture1() {
    bridge1 "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}" >/dev/null
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

CLIENT_LOG="$WORK/boot1/client.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-color-client" \
    >"$CLIENT_LOG" 2>&1 &
CLIENT_PID=$!
echo "$CLIENT_PID" >"$WORK/boot1/client.pid"
wait_for "$CLIENT_LOG" "COLOR READY" "color client READY"
wait_for "$CLIENT_LOG" "COLOR MANAGER DONE" "color manager done"
wait_for "$CLIENT_LOG" "COLOR DESCRIPTION READY" "PQ/BT.2020 description ready"
wait_for "$CLIENT_LOG" "COLOR DESCRIPTION TF st2084_pq" "description TF is PQ"
wait_for "$CLIENT_LOG" "COLOR DESCRIPTION PRIMARIES bt2020" "description primaries are BT.2020"
wait_for "$CLIENT_LOG" "COLOR DESCRIPTION SET" "description set on the surface"
wait_for "$CLIENT_LOG" "COLOR PREFERRED READY" "preferred description ready"
wait_for "$CLIENT_LOG" "COLOR PREFERRED TF srgb" "preferred TF is sRGB"
sleep 1

# --- 1. manager-advertised --------------------------------------------------
begin_case
check_contains "$CLIENT_LOG" "COLOR MANAGER TF st2084_pq" "manager-advertised" "PQ advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER TF hlg" "manager-advertised" "HLG advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER TF ext_linear" "manager-advertised" "ext_linear advertised (the v2+ sRGB spelling)"
check_contains "$CLIENT_LOG" "COLOR MANAGER PRIMARIES bt2020" "manager-advertised" "BT.2020 advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER PRIMARIES srgb" "manager-advertised" "sRGB primaries advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER FEATURE parametric" "manager-advertised" "parametric feature advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER FEATURE icc_v2_v4" "manager-advertised" "ICC feature advertised"
check_contains "$CLIENT_LOG" "COLOR ICC READY" "manager-advertised" "ICC matrix/TRC description ready"
check_contains "$CLIENT_LOG" "COLOR MANAGER INTENT perceptual" "manager-advertised" "perceptual intent advertised"
check_contains "$CLIENT_LOG" "COLOR MANAGER DONE" "manager-advertised" "manager done"
check_contains "$CLIENT_LOG" "COLOR REPRESENTATION COEFFICIENTS" "manager-advertised" "representation coefficients advertised"
check_contains "$CLIENT_LOG" "COLOR REPRESENTATION CHROMA" "manager-advertised" "representation chroma locations advertised"
check_contains "$CLIENT_LOG" "COLOR REPRESENTATION SET" "manager-advertised" "representation set"
end_case "manager-advertised"

# --- 2. description-set -----------------------------------------------------
begin_case
check_contains "$CLIENT_LOG" "COLOR DESCRIPTION TF st2084_pq" "description-set" "description TF is PQ"
check_contains "$CLIENT_LOG" "COLOR DESCRIPTION PRIMARIES bt2020" "description-set" "description primaries are BT.2020"
check_contains "$COMPOSITOR_ERR1" "COLOR client attached an HDR image description" "description-set" "compositor logged the HDR attach"
end_case "description-set"

# --- 3. preferred-feedback --------------------------------------------------
begin_case
check_contains "$CLIENT_LOG" "COLOR PREFERRED TF srgb" "preferred-feedback" "preferred TF is sRGB (nested SDR)"
check_contains "$CLIENT_LOG" "COLOR PREFERRED PRIMARIES srgb" "preferred-feedback" "preferred primaries are sRGB"
end_case "preferred-feedback"

# --- 4. bridge-state --------------------------------------------------------
begin_case
reply="$(color_state)" || fail "color-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "bridge-state" "color-state ok"
check_eq "$(jget "$reply" color 0 name)" "SEVYN-1" "bridge-state" "one output, SEVYN-1"
check_eq "$(jget "$reply" color 0 hdr)" "false" "bridge-state" "hdr false by default"
check_eq "$(jget "$reply" color 0 hdr_capable)" "false" "bridge-state" "not HDR-capable in nested (no EDID)"
check_eq "$(jget "$reply" color 0 primaries)" "srgb" "bridge-state" "primaries srgb by default"
check_eq "$(jget "$reply" color 0 eotf)" "srgb" "bridge-state" "eotf srgb by default"
check_eq "$(jget "$reply" color 0 peak_luminance)" "100" "bridge-state" "peak 100 by default"
end_case "bridge-state"

# --- 5. bridge-set ----------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"color-set\", \"output\": \"SEVYN-1\", \"hdr\": true}")" \
    || fail "color-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "bridge-set" "hdr:true refused (not HDR-capable)"
reply="$(bridge1 "{\"v\": 1, \"op\": \"color-set\", \"output\": \"SEVYN-1\", \"hdr\": false}")" \
    || fail "color-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "bridge-set" "hdr:false ok"
check_eq "$(jget "$reply" color 0 hdr)" "false" "bridge-set" "still SDR after hdr:false"
reply="$(bridge1 "{\"v\": 1, \"op\": \"color-set\", \"output\": \"SEVYN-9\", \"hdr\": false}")" \
    || fail "color-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "bridge-set" "unknown output is an error"
reply="$(bridge1 "{\"v\": 1, \"op\": \"color-set\", \"output\": \"SEVYN-1\"}")" \
    || fail "color-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "bridge-set" "missing hdr is an error"
reply="$(color_state)" || fail "color-state bridge failed"
check_eq "$(jget "$reply" color 0 hdr)" "false" "bridge-set" "state unchanged after the refused sets"
end_case "bridge-set"

# --- 6. keeps-presenting ----------------------------------------------------
begin_case
capture1 || fail "capture bridge failed"
[ -f "$CAPTURE_PNG" ] || { CASE_FAIL=1; ledger_fail "keeps-presenting" "no capture PNG"; }
check_alive "$COMPOSITOR_PID" "keeps-presenting" "compositor alive after the HDR client mapped"
end_case "keeps-presenting"

# --- 7. program-compiled ----------------------------------------------------
begin_case
check_contains "$COMPOSITOR_LOG1" "COLOR PROGRAM compiled" "program-compiled" "color program compiled"
end_case "program-compiled"

# --- Shutdown ---------------------------------------------------------------
stop_stack "$WORK/boot1"

echo "color-check: $PASS_COUNT PASS, $FAIL_COUNT FAIL"
[ "$FAIL_COUNT" -eq 0 ]
