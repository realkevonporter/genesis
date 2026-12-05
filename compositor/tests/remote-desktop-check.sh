#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# remote-desktop-check.sh — the remote-desktop check (Phase C16).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C16 wiring with a real remote client (remote-client.c)
# against the M1 window's known scene (test-client.c: subsurface A
# red at (100,100), B blue at (600,100), the empty desktop's clear
# colour (13,13,20) at (1000,700)):
#
#   1. global-advertised  the client logs VIRTUAL POINTER MANAGER
#                         version=2 and creates a virtual pointer +
#                         an ext session + a virtual keyboard.
#   2. capture            ext output source + session + frame +
#                         capture: the same three pixels as
#                         screencopy S4.
#   3. inject-motion      motion_absolute onto the M1 window: the
#                         app log shows PTR ENTER A 199 109.
#   4. inject-click       BTN_LEFT press/release on the window: the
#                         app log shows PTR BUTTON pressed +
#                         released (the click also focuses the window
#                         for the key case).
#   5. inject-key         virtual-keyboard key 30: the app log shows
#                         KEY key=30 pressed + released.
#   6. inject-scroll      axis + axis_discrete + frame on the window:
#                         the app log shows PTR AXIS axis=0
#                         value=10.000000 and the compositor logs
#                         AXIS VERTICAL value=10.
#   7. wlr-no-session     a wlr one-shot capture completes with the
#                         right pixels — and remote-state shows no
#                         session (one-shots are screenshots, not
#                         streams).
#   8. disconnect-clean   press BTN_LEFT, destroy the pointer
#                         WITHOUT releasing: the app log gains exactly
#                         one more PTR BUTTON released
#                         (release-on-destroy), the compositor logs
#                         button-released-on-destroy, and remote-state
#                         shows no session once the client exits.
#   9. session-starts + revoke
#                         a long-running client holds a pointer + an
#                         ext session: remote-state shows 1 session
#                         with kinds [pointer, capture] and the log
#                         carries REMOTE SESSION STARTED; remote-revoke
#                         disconnects the client (REMOTE DISCONNECTED
#                         in its log, REMOTE SESSION REVOKED in the
#                         compositor log) and remote-state is empty
#                         again.
#  10. malformed-revoke    revoking an unknown session id, and
#                         revoking with no session field, both reply
#                         ok=false.
#
# What this check does NOT prove: a real remote client over the
# network (no transport in this piece — the product half), 30 fps
# streaming over a real network (frame rate + encoding live in the
# transport daemon), the Shell's session indicator / revoke UI (a
# SevynOS follow-up rides on remote-state / remote-revoke), or
# pointer behaviour on a real multi-output layout (the union mapping
# is unit-tested; the live proof needs HDMI). Those are GF65 proofs,
# owed after merge (see DESIGN.md).
#
# The parent stack is the same as tablet-check.sh: Xvfb -> headless
# Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/remote-desktop-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   SEVYN_REMOTE_CLIENT_SRC path to remote-client.c
#                          (default: compositor/tests/remote-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   REMOTE_TIMEOUT        seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
REMOTE_CLIENT_SRC="${SEVYN_REMOTE_CLIENT_SRC:-compositor/tests/remote-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${REMOTE_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-remote-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"
# The test client hard-codes its log path (see test-client.c).
CLIENT_HARDCODED_LOG="/tmp/sevyn-m1-client.log"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "remote-desktop-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "remote-desktop-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "remote-desktop-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1"; do
        echo "remote-desktop-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1"; do
        echo "remote-desktop-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    echo "remote-desktop-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "remote-desktop-check: --- remote client log ---" >&2
    cat "$WORK/boot1/remote-client.log" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-remote-clien[t]" 2>/dev/null || true
    pkill -f "sevyn-test-clien[t]" 2>/dev/null || true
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

# --- Build the clients ------------------------------------------------------
# Protocol XMLs: xdg-shell + presentation-time from the installed
# wayland-protocols package (else the vendored crate copy), the
# wlr-screencopy + wlr-virtual-pointer XMLs from the
# wayland-protocols-wlr crate, the ext-image-copy-capture /
# ext-image-capture-source XMLs from the installed package (else the
# vendored wayland-protocols crate), and the virtual-keyboard XML
# from the wayland-protocols-misc crate.
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
PRESENTATION_XML="/usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml"
EXT_CAPTURE_XML="/usr/share/wayland-protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml"
EXT_SOURCE_XML="/usr/share/wayland-protocols/staging/ext-image-capture-source/ext-image-capture-source-v1.xml"
EXT_TOPLEVEL_LIST_XML="/usr/share/wayland-protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
    PRESENTATION_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/presentation-time/presentation-time.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_CAPTURE_XML" ]; then
    EXT_CAPTURE_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_SOURCE_XML" ]; then
    EXT_SOURCE_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-image-capture-source/ext-image-capture-source-v1.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$EXT_TOPLEVEL_LIST_XML" ]; then
    EXT_TOPLEVEL_LIST_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml 2>/dev/null | head -1)"
fi
WLR_SCREENSHOT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-screencopy-unstable-v1.xml 2>/dev/null | head -1)"
WLR_VIRTUAL_POINTER_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml 2>/dev/null | head -1)"
VIRTUAL_KEYBOARD_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-misc-*/protocols/virtual-keyboard-unstable-v1.xml 2>/dev/null | head -1)"
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$PRESENTATION_XML" ] && [ -f "$PRESENTATION_XML" ] || fail "presentation-time.xml not found"
[ -n "$WLR_SCREENSHOT_XML" ] && [ -f "$WLR_SCREENSHOT_XML" ] || fail "wlr-screencopy-unstable-v1.xml not found"
[ -n "$WLR_VIRTUAL_POINTER_XML" ] && [ -f "$WLR_VIRTUAL_POINTER_XML" ] || fail "wlr-virtual-pointer-unstable-v1.xml not found"
[ -n "$EXT_CAPTURE_XML" ] && [ -f "$EXT_CAPTURE_XML" ] || fail "ext-image-copy-capture-v1.xml not found"
[ -n "$EXT_SOURCE_XML" ] && [ -f "$EXT_SOURCE_XML" ] || fail "ext-image-capture-source-v1.xml not found"
[ -n "$EXT_TOPLEVEL_LIST_XML" ] && [ -f "$EXT_TOPLEVEL_LIST_XML" ] || fail "ext-foreign-toplevel-list-v1.xml not found"
[ -n "$VIRTUAL_KEYBOARD_XML" ] && [ -f "$VIRTUAL_KEYBOARD_XML" ] || fail "virtual-keyboard-unstable-v1.xml not found"
for proto in xdg-shell presentation-time wlr-screencopy-unstable-v1 wlr-virtual-pointer-unstable-v1 ext-image-copy-capture-v1 ext-image-capture-source-v1 ext-foreign-toplevel-list-v1 virtual-keyboard-unstable-v1; do
    case "$proto" in
        xdg-shell) xml="$XDG_SHELL_XML" ;;
        presentation-time) xml="$PRESENTATION_XML" ;;
        wlr-screencopy-unstable-v1) xml="$WLR_SCREENSHOT_XML" ;;
        wlr-virtual-pointer-unstable-v1) xml="$WLR_VIRTUAL_POINTER_XML" ;;
        ext-image-copy-capture-v1) xml="$EXT_CAPTURE_XML" ;;
        ext-image-capture-source-v1) xml="$EXT_SOURCE_XML" ;;
        ext-foreign-toplevel-list-v1) xml="$EXT_TOPLEVEL_LIST_XML" ;;
        virtual-keyboard-unstable-v1) xml="$VIRTUAL_KEYBOARD_XML" ;;
    esac
    wayland-scanner client-header "$xml" "$WORK/$proto-client-protocol.h" \
        || fail "wayland-scanner $proto client-header failed"
    wayland-scanner private-code "$xml" "$WORK/$proto-protocol.c" \
        || fail "wayland-scanner $proto private-code failed"
done
gcc -o "$WORK/sevyn-test-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "test client build failed"
# The image-capture-source protocol references the foreign-toplevel
# list's handle (the toplevel source manager), so its generated code
# needs that protocol's interface symbol at link time.
gcc -o "$WORK/sevyn-remote-client" "$REMOTE_CLIENT_SRC" \
    "$WORK/wlr-screencopy-unstable-v1-protocol.c" \
    "$WORK/wlr-virtual-pointer-unstable-v1-protocol.c" \
    "$WORK/ext-image-copy-capture-v1-protocol.c" \
    "$WORK/ext-image-capture-source-v1-protocol.c" \
    "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    "$WORK/virtual-keyboard-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "remote client build failed"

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

# run_case <name>: run the remote client for one case. Sets CASE_FAIL
# when the client exits non-zero or misses its PASS line; the caller
# ledgers via end_case.
run_case() {
    local name="$1"
    rm -f "$WORK/boot1/remote-client.log"
    WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-remote-client" "$name" \
        >"$WORK/boot1/remote-client.log" 2>&1
    local status=$?
    if [ "$status" -ne 0 ] || ! grep -q "REMOTE $name PASS" "$WORK/boot1/remote-client.log"; then
        CASE_FAIL=1
        ledger_fail "$name" "$(cat "$WORK/boot1/remote-client.log" 2>/dev/null | tail -3 | tr '\n' ' ')"
    fi
}

# count_lines <file> <pattern>: how many lines match (0 when the file
# is missing).
count_lines() {
    if [ -f "$1" ]; then
        grep -c -- "$2" "$1" 2>/dev/null || true
    else
        echo 0
    fi
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The M1 window (800x300 at the cascade origin (1,41)) ------------------
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$WORK/boot1/client.log" 2>&1 &
echo $! >"$WORK/boot1/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"
wait_for "$COMPOSITOR_LOG1" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface committed"
sleep 0.5

# --- 1. global-advertised ---------------------------------------------------
begin_case
run_case "global-advertised"
check_contains "$WORK/boot1/remote-client.log" "REMOTE VIRTUAL POINTER MANAGER version=2" "global-advertised" "manager advertised at v2"
check_contains "$WORK/boot1/remote-client.log" "REMOTE READY pointer+session+keyboard" "global-advertised" "pointer + session + keyboard created"
end_case "global-advertised"

# --- 2. capture -------------------------------------------------------------
begin_case
run_case "capture"
end_case "capture"

# --- 3. inject-motion -------------------------------------------------------
begin_case
run_case "inject-motion"
check_contains "$CLIENT_HARDCODED_LOG" "PTR ENTER A 199 109" "inject-motion" "app saw the pointer enter at the target"
end_case "inject-motion"

# --- 4. inject-click --------------------------------------------------------
begin_case
run_case "inject-click"
check_contains "$CLIENT_HARDCODED_LOG" "PTR BUTTON A button=272 state=pressed" "inject-click" "app saw the press"
check_contains "$CLIENT_HARDCODED_LOG" "PTR BUTTON A button=272 state=released" "inject-click" "app saw the release"
end_case "inject-click"

# --- 5. inject-key ----------------------------------------------------------
begin_case
run_case "inject-key"
check_contains "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed" "inject-key" "app saw the key press"
check_contains "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=released" "inject-key" "app saw the key release"
end_case "inject-key"

# --- 6. inject-scroll -------------------------------------------------------
begin_case
run_case "inject-scroll"
check_contains "$CLIENT_HARDCODED_LOG" "PTR AXIS axis=0 value=10.000000" "inject-scroll" "app saw the vertical scroll"
check_contains "$COMPOSITOR_LOG1" "AXIS VERTICAL value=10" "inject-scroll" "compositor routed the scroll"
end_case "inject-scroll"

# --- 7. wlr-no-session ------------------------------------------------------
begin_case
run_case "wlr-no-session"
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-state\"}")" || fail "remote-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "wlr-no-session" "remote-state ok"
check_eq "$(jget "$reply" remote sessions)" "[]" "wlr-no-session" "no session from a one-shot capture"
end_case "wlr-no-session"

# --- 8. disconnect-clean ----------------------------------------------------
begin_case
released_before="$(count_lines "$CLIENT_HARDCODED_LOG" "PTR BUTTON A button=272 state=released")"
run_case "disconnect-clean"
released_after="$(count_lines "$CLIENT_HARDCODED_LOG" "PTR BUTTON A button=272 state=released")"
check_eq "$released_after" "$((released_before + 1))" "disconnect-clean" "exactly one release from the destroy (release-on-destroy)"
check_contains "$COMPOSITOR_LOG1" "VIRTUAL POINTER button-released-on-destroy button=272" "disconnect-clean" "compositor released the held button on destroy"
wait_for "$COMPOSITOR_LOG1" "REMOTE SESSION STOPPED" "session stopped"
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-state\"}")" || fail "remote-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "disconnect-clean" "remote-state ok after the disconnect"
check_eq "$(jget "$reply" remote sessions)" "[]" "disconnect-clean" "no session after the disconnect"
end_case "disconnect-clean"

# --- 9. session-starts + revoke ---------------------------------------------
begin_case
rm -f "$WORK/boot1/remote-revoke.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-remote-client" "revoke" \
    >"$WORK/boot1/remote-revoke.log" 2>&1 &
REVOKE_PID=$!
echo "$REVOKE_PID" >"$WORK/boot1/remote-revoke.pid"
wait_for "$WORK/boot1/remote-revoke.log" "REMOTE READY pointer+session" "revoke client READY"
wait_for "$COMPOSITOR_LOG1" "REMOTE SESSION STARTED" "session started"
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-state\"}")" || fail "remote-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "session-starts" "remote-state ok"
# One session, kinds [pointer, capture], one pointer + one capture.
if ! echo "$reply" | grep -Eq '"sessions":\[\{"session":[0-9]+,"kinds":\["pointer","capture"\],"pointers":1,"captures":1\}\]'; then
    CASE_FAIL=1
    ledger_fail "session-starts" "expected one session with kinds [pointer, capture], got [$reply]"
fi
session_id="$(python3 -c "import json,sys; print(json.loads(sys.argv[1])['remote']['sessions'][0]['session'])" "$reply")"
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-revoke\", \"remote_session\": $session_id}")" || fail "remote-revoke bridge failed"
check_eq "$(jget "$reply" ok)" "true" "revoke" "remote-revoke ok"
check_eq "$(jget "$reply" remote sessions)" "[]" "revoke" "no session after the revoke"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$REVOKE_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
if kill -0 "$REVOKE_PID" 2>/dev/null; then
    CASE_FAIL=1
    ledger_fail "revoke" "revoke client did not exit after the revoke"
    kill -9 "$REVOKE_PID" 2>/dev/null || true
else
    wait "$REVOKE_PID"
    check_eq "$?" "0" "revoke" "revoke client exit status"
fi
check_contains "$WORK/boot1/remote-revoke.log" "REMOTE DISCONNECTED" "revoke" "client saw the disconnect"
check_contains "$WORK/boot1/remote-revoke.log" "REMOTE revoke PASS" "revoke" "revoke case passed"
check_contains "$COMPOSITOR_LOG1" "REMOTE SESSION REVOKED session=$session_id" "revoke" "compositor logged the revoke"
end_case "session-starts+revoke"

# --- 10. malformed-revoke ----------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-revoke\", \"remote_session\": 999999}")" || fail "remote-revoke bridge failed"
check_eq "$(jget "$reply" ok)" "false" "malformed-revoke" "unknown session id refused"
reply="$(bridge1 "{\"v\": 1, \"op\": \"remote-revoke\"}")" || fail "remote-revoke bridge failed"
check_eq "$(jget "$reply" ok)" "false" "malformed-revoke" "missing session refused"
end_case "malformed-revoke"

kill "$(cat "$WORK/boot1/client.pid")" 2>/dev/null || true
stop_stack "$WORK/boot1"

if pgrep -f "sevyn-remote-clien[t]" >/dev/null 2>&1; then
    fail "remote client processes remain after compositor shutdown"
fi
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    fail "test client processes remain after compositor shutdown"
fi

echo "remote-desktop-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "remote-desktop-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "remote-desktop-check: PASS — remote desktop proven (global advertised + capture + motion/click/key/scroll injection + one-shot creates no session + disconnect-clean + session start/revoke + malformed revoke)"
