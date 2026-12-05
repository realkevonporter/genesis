#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# tablet-check.sh — the tablet check (Phase C13).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C13 wiring with real Wayland clients
# (tablet-client.c) against the nested backend's single output
# (1280x800, SEVYN-1). There is no tablet device in the sandbox —
# no /dev/input, no uinput, and the nested backend delivers no
# tablet events — so this check proves the advertisement + binding +
# seat half; the routing half (proximity / axis / tip / button, the
# state machine, two-tool independence) is proven by the unit tests
# in tablet.rs, and the input-to-client flow is proven on real
# hardware after merge (GF65 + a real tablet — see DESIGN.md).
#
#   1. global-advertised  the client logs TABLET MANAGER version=1
#                         + TABLET SEAT + TABLET READY: the
#                         zwp_tablet_manager_v2 global is advertised
#                         at v1, binds, and yields a tablet seat.
#   2. no-devices-announced  after 1 s with no tablet hardware: no
#                         TABLET ADDED / TOOL ADDED in the client
#                         log and no TABLET ADDED / TABLET TOOL
#                         ADDED marker in the compositor log.
#   3. tablet-state       the bridge tablet-state op replies ok
#                         with tablets=[] (no tablet connected).
#   4. seat-bind-twice    a second client binds the manager and
#                         takes a seat: both clients log TABLET
#                         MANAGER + TABLET SEAT + TABLET READY, both
#                         stay alive, the compositor logs no panic
#                         and no TABLET ADDED, and tablet-state
#                         still replies ok with tablets=[].
#
# What this check does NOT prove: pen input reaching a client
# (proximity / pressure / tilt / tip-down delivery), the tool
# cursor image (recorded, not rendered in v1), pad support (out of
# scope — Smithay 0.7 has no pad objects), or anything on a real
# display. Those are GF65 + real-tablet proofs, owed after merge.
#
# The parent stack is the same as input-method-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/tablet-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TABLET_CLIENT_SRC path to tablet-client.c
#                          (default: compositor/tests/tablet-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   TABLET_TIMEOUT        seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TABLET_CLIENT_SRC:-compositor/tests/tablet-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${TABLET_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-tablet-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "tablet-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "tablet-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "tablet-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "tablet-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "tablet-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-tablet-clien[t]" 2>/dev/null || true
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

# --- Build the client -------------------------------------------------------
TABLET_XML="/usr/share/wayland-protocols/unstable/tablet/tablet-unstable-v2.xml"
if [ ! -f "$TABLET_XML" ]; then
    TABLET_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/tablet/tablet-unstable-v2.xml 2>/dev/null | head -1)"
fi
[ -n "$TABLET_XML" ] && [ -f "$TABLET_XML" ] || fail "tablet-unstable-v2.xml not found"
wayland-scanner client-header "$TABLET_XML" "$WORK/tablet-unstable-v2-client-protocol.h" \
    || fail "wayland-scanner tablet client-header failed"
wayland-scanner private-code "$TABLET_XML" "$WORK/tablet-unstable-v2-protocol.c" \
    || fail "wayland-scanner tablet private-code failed"
gcc -o "$WORK/sevyn-tablet-client" "$CLIENT_SRC" \
    "$WORK/tablet-unstable-v2-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "tablet client build failed"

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

# start_client <log-name>: start one tablet client; sets CLIENT_PID /
# CLIENT_LOG for the caller.
start_client() {
    local log_name="$1"
    local client_log="$WORK/boot1/$log_name.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-tablet-client" \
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

start_client tablet1
TABLET1_PID="$CLIENT_PID"; TABLET1_LOG="$CLIENT_LOG"
wait_for "$TABLET1_LOG" "TABLET READY" "tablet client READY"

# --- 1. global-advertised ---------------------------------------------------
begin_case
check_contains "$TABLET1_LOG" "TABLET MANAGER version=1" "global-advertised" "manager advertised at v1"
check_contains "$TABLET1_LOG" "TABLET SEAT" "global-advertised" "tablet seat obtained"
check_contains "$TABLET1_LOG" "TABLET READY" "global-advertised" "client reached READY"
check_absent "$COMPOSITOR_LOG1" "TABLET TOOL ADDED" "global-advertised" "no tool registered without a device"
end_case "global-advertised"

# --- 2. no-devices-announced ------------------------------------------------
begin_case
sleep 1
check_absent "$TABLET1_LOG" "TABLET ADDED" "no-devices-announced" "no tablet announced without hardware"
check_absent "$TABLET1_LOG" "TOOL ADDED" "no-devices-announced" "no tool announced without hardware"
check_absent "$TABLET1_LOG" "PAD ADDED" "no-devices-announced" "no pad announced (no pad objects in v1)"
check_absent "$COMPOSITOR_LOG1" "TABLET ADDED" "no-devices-announced" "no TABLET ADDED marker without hardware"
end_case "no-devices-announced"

# --- 3. tablet-state --------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"tablet-state\"}")" || fail "tablet-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "tablet-state" "tablet-state ok"
check_eq "$(jget "$reply" op)" "tablet-state" "tablet-state" "tablet-state op"
check_eq "$(jget "$reply" tablets)" "[]" "tablet-state" "no tablets when none connected"
end_case "tablet-state"

# --- 4. seat-bind-twice -----------------------------------------------------
begin_case
start_client tablet2
TABLET2_PID="$CLIENT_PID"; TABLET2_LOG="$CLIENT_LOG"
wait_for "$TABLET2_LOG" "TABLET READY" "second tablet client READY"
check_contains "$TABLET2_LOG" "TABLET MANAGER version=1" "seat-bind-twice" "second client sees the manager at v1"
check_contains "$TABLET2_LOG" "TABLET SEAT" "seat-bind-twice" "second client takes a seat"
check_alive "$TABLET1_PID" "seat-bind-twice" "first client still alive"
check_alive "$TABLET2_PID" "seat-bind-twice" "second client still alive"
check_absent "$COMPOSITOR_LOG1" "panicked" "seat-bind-twice" "no compositor panic on the second bind"
check_absent "$COMPOSITOR_LOG1" "TABLET ADDED" "seat-bind-twice" "still no tablet announced"
reply="$(bridge1 "{\"v\": 1, \"op\": \"tablet-state\"}")" || fail "tablet-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "seat-bind-twice" "tablet-state ok after the second bind"
check_eq "$(jget "$reply" tablets)" "[]" "seat-bind-twice" "still no tablets after the second bind"
kill_client "$TABLET2_PID"
sleep 0.5
check_alive "$TABLET1_PID" "seat-bind-twice" "first client survives the second client's exit"
end_case "seat-bind-twice"

kill_client "$TABLET1_PID"
stop_stack "$WORK/boot1"

if pgrep -f "sevyn-tablet-clien[t]" >/dev/null 2>&1; then
    fail "tablet client processes remain after compositor shutdown"
fi

echo "tablet-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "tablet-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "tablet-check: PASS — tablet proven (global advertised + no devices announced + tablet-state + seat bind twice)"
