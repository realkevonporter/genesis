#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# session-lock-check.sh — the ext-session-lock-v1 (`lock-status` /
# session lock) check.
#
# Boots the nested compositor under a headless parent compositor and
# proves the session-lock wiring (P1) with real Wayland clients:
#
#   L1. lock engages — the M1 client is running first, the lock client
#       asks to lock, the compositor confirms only after a cleared
#       frame is presented (`LOCK CONFIRMED` before the client's
#       `LOCK LOCKED`), the lock surface is configured fullscreen,
#       bridge `lock-status` reports locked:true, and a capture while
#       locked is refused with "refused: sensitive surface"
#       (detail=session lock active) with the last good frame untouched;
#   L2. only the lock surface renders, focus stays on it — pointer
#       sweep / click / key over the M1 window area reach the lock
#       client only (the M1 client gets no new PTR ENTER / BUTTON /
#       KEY), the compositor reports pointer + keyboard focus `lock`,
#       and the render proof is a manager maximize of the M1 toplevel
#       while locked: the client re-commits and its presentation
#       feedback is DISCARDED (no new `PRESENTATION presented`) while
#       the lock surface never logs `LOCK PRESENTATION DISCARDED`;
#       unmaximize discards again;
#   L3. activation refused — a manager `activate` on the M1 app_id
#       while locked is ignored (`MANAGER ACTIVATE IGNORED ... locked`),
#       focus stays on the lock surface and the M1 client gets no new
#       KEY FOCUS;
#   L5. unlock (first lock cycle) — the trigger file (the harness's
#       stand-in for a correct passcode) unlocks: `LOCK UNLOCKED` +
#       `SEVYN UNLOCK`, `lock-status` locked:false, keyboard focus
#       returns to the M1 toplevel, capture succeeds again with the
#       pre-lock pixels (identical hash), and click + key reach the M1
#       client again;
#   L4. fail-closed (second lock cycle) — a fresh lock, then the lock
#       client is killed with SIGKILL: the surface is pruned
#       (`LOCK SURFACE DESTROYED count=1 locked=true live=0`) but the
#       session stays locked (`lock-status` still true, capture still
#       refused), and a second lock attempt is refused with `finished`
#       (`LOCK IGNORED already-locked`).
#   L6. supervisor unlock (A3, third lock cycle) — after L4 proves the
#       session stays locked with the lock client dead, the supervisor
#       (the Runtime — here a persistent bridge client whose pid was
#       passed to the compositor with --runtime-pid) recovers it:
#       `supervisor-unlock` unlocks (`SEVYN SUPERVISOR UNLOCK` +
#       `SEVYN UNLOCK`, `lock-status` locked:false, focus returns to
#       the M1 toplevel, capture reproduces the good frame, input
#       reaches the M1 client again). Two refusals are proven first:
#       L6a — a supervisor-unlock while the lock client is still alive
#       is refused (`lock client alive`); L6b — a supervisor-unlock
#       from any other pid never reaches the op (the bridge rejects
#       the connection at accept time).
#
# Execution order is L1, L2, L3, L5, L4, L6: the first cycle must unlock
# cleanly (L5) before the second cycle can test the killed-client
# path (L4) — a killed lock client can never unlock, which is the
# fail-closed property itself — and only after L4 proves the session
# stays locked does the supervisor recovery (L6) run.
#
# The PNG is decoded with a stdlib-only Python decoder (zlib +
# struct, all five PNG filter types) — no Pillow, no pngcheck — and
# the assertions are on IHDR dimensions and actual pixel values, not
# on file existence.
#
# What this check does NOT prove: the DRM path's lock behaviour (no
# DRM device in CI — the DRM scene collection shares the locked
# branch with the nested backend, and its pixels are proven
# downstream by the QMP screendump oracle in the SevynOS m13 check),
# and the real lock-screen UI (a separate SevynOS piece — this is
# the compositor half only; the test lock client is a solid-green
# fullscreen surface).
#
# The parent stack is the same as nested-check.sh: Xvfb -> headless
# Weston (x11 backend) -> nested compositor. Pointer/keyboard input
# is injected into that X server with xdotool and flows through
# Weston into the nested compositor.
#
# Usage:
#   compositor/tests/session-lock-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 96)
#   LOCK_TIMEOUT          seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-96}"
TIMEOUT="${LOCK_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-lock-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CLIENT_LOG="$WORK/client.log"
CAPTURE_DIR="$WORK/capture"
mkdir -p "$CAPTURE_DIR"
CAPTURE_PNG="$CAPTURE_DIR/latest.png"
# The test client hard-codes its log path (see test-client.c).
CLIENT_HARDCODED_LOG="/tmp/sevyn-m1-client.log"
LOCK1_LOG="$WORK/lock1.log"
LOCK2_LOG="$WORK/lock2.log"
LOCK3_LOG="$WORK/lock3.log"
UNLOCK1_TRIGGER="$WORK/unlock1.trigger"
UNLOCK2_TRIGGER="$WORK/unlock2.trigger"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "session-lock-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "session-lock-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "session-lock-check: FAIL: $*" >&2
    echo "session-lock-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "session-lock-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "session-lock-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "session-lock-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "session-lock-check: --- lock1 log ---" >&2
    cat "$LOCK1_LOG" >&2 || true
    echo "session-lock-check: --- lock2 log ---" >&2
    cat "$LOCK2_LOG" >&2 || true
    echo "session-lock-check: --- lock3 log ---" >&2
    cat "$LOCK3_LOG" >&2 || true
    echo "session-lock-check: --- manager logs ---" >&2
    cat "$WORK"/manager-*.log >&2 || true
    echo "session-lock-check: --- supervisor log ---" >&2
    cat "$WORK/supervisor.log" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid "$WORK"/client.pid "$WORK"/lock1.pid "$WORK"/lock2.pid "$WORK"/lock3.pid "$WORK"/supervisor.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
    # The clients are started by path; match that exact path only
    # (see nested-check.sh for why -x cannot match them).
    pkill -f "sevyn-test-clien[t]" 2>/dev/null || true
    sleep 1
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then
            kill -9 "$(cat "$pid_file")" 2>/dev/null || true
        fi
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

# count_grep <file> <pattern>: how many lines match (0 when absent).
count_grep() {
    if [ -f "$1" ]; then
        grep -c -- "$2" "$1" 2>/dev/null || true
    else
        echo 0
    fi
}

# wait_pid_exit <pid> [what]: poll until the pid is gone.
wait_pid_exit() {
    local pid="$1" what="${2:-process $1}"
    local deadline=$((SECONDS + TIMEOUT))
    while kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
        sleep 0.2
    done
    kill -0 "$pid" 2>/dev/null && fail "$what did not exit"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v sha256sum >/dev/null || fail "sha256sum not found"
command -v xdotool >/dev/null || fail "xdotool not found"

# --- Bridge helper ----------------------------------------------------------
# bridge.py <socket> <raw-line>: send one request line, print the one
# reply line. The capture reply is deferred one loop iteration (the
# handler records the request, the backend resolves it after the
# next render), so the read waits up to 10 s.
cat >"$WORK/bridge.py" <<'PYEOF'
import socket
import sys

path, payload = sys.argv[1], sys.argv[2]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(10)
sock.connect(path)
sock.sendall(payload.encode() + b"\n")
buf = b""
while b"\n" not in buf:
    chunk = sock.recv(4096)
    if not chunk:
        print("EOF (no reply)", file=sys.stderr)
        sys.exit(1)
    buf += chunk
print(buf.decode().strip())
PYEOF

bridge() {
    python3 "$WORK/supervisor-call.py" "$WORK/supervisor.ctl" "$1"
}

# bridge_direct() — the one-shot direct bridge client (bridge.py
# above): a process whose pid is NOT the supervisor's, so the bridge
# refuses its connection at accept time once --runtime-pid is set
# (L6b). Kept separate from bridge() on purpose.
bridge_direct() {
    python3 "$WORK/bridge.py" "$RUNTIME_DIR/sevyn-compositor.sock" "$1"
}

# --- The supervisor (the Runtime stand-in) ---------------------------------
# supervisor.py <bridge-socket> <control-socket>: a persistent bridge
# client. It connects to the compositor's bridge socket once
# (retrying until it appears) and keeps that connection for the whole
# check; the test drives it through the control socket (one request
# line per connection, one reply line back). Its pid is the
# supervisor identity — the compositor is launched with
# --runtime-pid <this pid>, so the bridge admits only this process.
# The capture reply is deferred one loop iteration, so the reply read
# waits up to 15 s (10 s for the bridge plus the extra hop).
cat >"$WORK/supervisor.py" <<'PYEOF'
import json
import socket
import sys
import time

bridge_path, control_path = sys.argv[1], sys.argv[2]

bridge = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
bridge.settimeout(15)
deadline = time.time() + 300
while True:
    try:
        bridge.connect(bridge_path)
        break
    except OSError:
        if time.time() > deadline:
            raise
        time.sleep(0.2)

control = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
control.bind(control_path)
control.listen(8)
while True:
    conn, _ = control.accept()
    try:
        buf = b""
        while b"\n" not in buf:
            chunk = conn.recv(4096)
            if not chunk:
                break
            buf += chunk
        if buf:
            bridge.sendall(buf)
            # Read lines until the response arrives. The bridge may
            # deliver queued unsolicited events (e.g. focus-changed,
            # from the M1 client taking focus) ahead of the reply:
            # those are discarded. Responses carry "ok"; events do
            # not — so the reply is the first line that parses as a
            # JSON object with an "ok" key.
            pending = b""
            reply = b""
            while True:
                while b"\n" not in pending:
                    chunk = bridge.recv(4096)
                    if not chunk:
                        break
                    pending += chunk
                if b"\n" not in pending:
                    break
                line, pending = pending.split(b"\n", 1)
                line += b"\n"
                try:
                    obj = json.loads(line)
                except ValueError:
                    continue
                if isinstance(obj, dict) and "ok" in obj:
                    reply = line
                    break
                # Unsolicited event: discard, keep reading.
            conn.sendall(reply)
    finally:
        conn.close()
PYEOF

# supervisor-call.py <control-socket> <raw-line>: send one request
# line to the supervisor daemon, print the one reply line.
cat >"$WORK/supervisor-call.py" <<'PYEOF'
import socket
import sys

path, payload = sys.argv[1], sys.argv[2]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(15)
sock.connect(path)
sock.sendall(payload.encode() + b"\n")
buf = b""
while b"\n" not in buf:
    chunk = sock.recv(4096)
    if not chunk:
        print("EOF (no reply)", file=sys.stderr)
        sys.exit(1)
    buf += chunk
print(buf.decode().strip())
PYEOF

python3 "$WORK/supervisor.py" "$RUNTIME_DIR/sevyn-compositor.sock" "$WORK/supervisor.ctl" >"$WORK/supervisor.log" 2>&1 &
echo $! >"$WORK/supervisor.pid"
SUPERVISOR_PID="$(cat "$WORK/supervisor.pid")"

capture() {
    bridge "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}"
}

lock_status() {
    bridge '{"v": 1, "op": "lock-status"}'
}

# run_manager <log-basename> <target-app-id> <action>: one-shot
# --manager run (adoption-check.sh's interface). The client lists the
# toplevels, exercises one request on the target app_id, prints
# MANAGER DONE and exits on its own (~3 s: LIST_WAIT + ACTION_WAIT).
# Its markers land in $WORK/<log> via SEVYN_MANAGER_LOG; if that file
# comes back empty, the captured stdout is used instead.
run_manager() {
    local log="$1" target="$2" action="$3"
    rm -f "$WORK/$log" "$WORK/$log.stdout"
    WAYLAND_DISPLAY=sevyn-nested-test SEVYN_MANAGER_LOG="$WORK/$log" \
        SEVYN_MANAGER_TARGET_APP_ID="$target" SEVYN_MANAGER_ACTION="$action" \
        "$WORK/sevyn-test-client-manager" --manager >"$WORK/$log.stdout" 2>&1
    if [ ! -s "$WORK/$log" ]; then cp "$WORK/$log.stdout" "$WORK/$log" 2>/dev/null || true; fi
    grep -q "MANAGER DONE" "$WORK/$log" || fail "manager client ($action) never finished (see $WORK/$log)"
}

# --- PNG decoder ------------------------------------------------------------
# pngcheck.py <path> info | pixel <x> <y> | pixel-near <x> <y> r g b tol
# Stdlib only (zlib + struct): parses IHDR, concatenates IDAT,
# decompresses, and undoes all five PNG filter types. Asserts bit
# depth 8, colour type 6 (RGBA), non-interlaced — the shape the
# compositor's `png`-crate encoder writes. (Same decoder as
# capture-check.sh; only `info` and `pixel-near` are used here.)
cat >"$WORK/pngcheck.py" <<'PYEOF'
import struct
import sys
import zlib


def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def decode(path):
    with open(path, "rb") as f:
        data = f.read()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("not a PNG file")
    pos = 8
    width = height = bit_depth = color_type = interlace = None
    idat = b""
    while pos < len(data):
        length, ctype = struct.unpack(">I4s", data[pos:pos + 8])
        chunk = data[pos + 8:pos + 8 + length]
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(
                ">IIBBBBB", chunk
            )
        elif ctype == b"IDAT":
            idat += chunk
        elif ctype == b"IEND":
            break
        pos += 12 + length
    if width is None:
        raise ValueError("no IHDR chunk")
    if (bit_depth, color_type, interlace) != (8, 6, 0):
        raise ValueError(
            f"unexpected IHDR: bit_depth={bit_depth} color_type={color_type} "
            f"interlace={interlace} (want 8 / 6 / 0)"
        )
    raw = zlib.decompress(idat)
    stride = width * 4
    if len(raw) != (stride + 1) * height:
        raise ValueError(f"unexpected pixel data length {len(raw)}")
    pixels = bytearray()
    prev = bytes(stride)
    for y in range(height):
        ftype = raw[y * (stride + 1)]
        row = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        if ftype == 0:
            pass
        elif ftype == 1:
            for i in range(4, stride):
                row[i] = (row[i] + row[i - 4]) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                a = row[i - 4] if i >= 4 else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                a = row[i - 4] if i >= 4 else 0
                b = prev[i]
                c = prev[i - 4] if i >= 4 else 0
                row[i] = (row[i] + paeth(a, b, c)) & 0xFF
        else:
            raise ValueError(f"unknown filter type {ftype}")
        pixels += row
        prev = bytes(row)
    return width, height, bytes(pixels)


def main():
    path, cmd = sys.argv[1], sys.argv[2]
    try:
        width, height, pixels = decode(path)
    except (OSError, ValueError, zlib.error) as err:
        print(f"invalid PNG {path}: {err}", file=sys.stderr)
        return 1
    if cmd == "info":
        print(f"{width} {height}")
        return 0
    x, y = int(sys.argv[3]), int(sys.argv[4])
    if not (0 <= x < width and 0 <= y < height):
        print(f"pixel ({x},{y}) outside {width}x{height}", file=sys.stderr)
        return 1
    off = (y * width + x) * 4
    r, g, b, a = pixels[off:off + 4]
    if cmd == "pixel":
        print(f"{r} {g} {b} {a}")
        return 0
    if cmd == "pixel-near":
        want_r, want_g, want_b, tol = (int(v) for v in sys.argv[5:9])
        if (
            abs(r - want_r) <= tol
            and abs(g - want_g) <= tol
            and abs(b - want_b) <= tol
            and a == 255
        ):
            return 0
        print(
            f"pixel ({x},{y}) is ({r},{g},{b},{a}), want ({want_r},{want_g},{want_b},255) ±{tol}",
            file=sys.stderr,
        )
        return 1
    print(f"unknown command {cmd}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
PYEOF

pngcheck() {
    python3 "$WORK/pngcheck.py" "$@"
}

# --- Build the test clients -------------------------------------------------
# Same lookup as nested-check.sh / capture-check.sh: xdg-shell +
# presentation-time from the installed wayland-protocols package, else
# the vendored crate copy.
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
PRESENTATION_XML="/usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
    PRESENTATION_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/presentation-time/presentation-time.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$PRESENTATION_XML" ] && [ -f "$PRESENTATION_XML" ] || fail "presentation-time.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner private-code failed"
wayland-scanner client-header "$PRESENTATION_XML" "$WORK/presentation-time-client-protocol.h" \
    || fail "wayland-scanner presentation client-header failed"
wayland-scanner private-code "$PRESENTATION_XML" "$WORK/presentation-time-protocol.c" \
    || fail "wayland-scanner presentation private-code failed"
gcc -o "$WORK/sevyn-test-client" "$CLIENT_SRC" "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "test client build failed"

# The lock client (a second binary: the lock mode is compiled in only
# with -DHAVE_SESSION_LOCK). The ext-session-lock-v1 protocol ships
# in the wayland-protocols staging set.
LOCK_XML="/usr/share/wayland-protocols/staging/ext-session-lock/ext-session-lock-v1.xml"
if [ ! -f "$LOCK_XML" ]; then
    LOCK_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/staging/ext-session-lock/ext-session-lock-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$LOCK_XML" ] && [ -f "$LOCK_XML" ] || fail "ext-session-lock-v1.xml not found"
wayland-scanner client-header "$LOCK_XML" "$WORK/ext-session-lock-v1-client-protocol.h" \
    || fail "wayland-scanner session-lock client-header failed"
wayland-scanner private-code "$LOCK_XML" "$WORK/ext-session-lock-v1-protocol.c" \
    || fail "wayland-scanner session-lock private-code failed"
gcc -DHAVE_SESSION_LOCK -o "$WORK/sevyn-test-client-lock" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    "$WORK/ext-session-lock-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "lock test client build failed"

# The manager client (a third binary: the manager mode is compiled in
# only with -DHAVE_WLR_FOREIGN_TOPLEVEL). Same sources as
# adoption-check.sh: wlr foreign-toplevel-management from the
# wayland-protocols-wlr crate, ext-foreign-toplevel-list from the
# wayland-protocols crate, plus pointer-constraints / relative-pointer
# (the default build's pointer-lock stubs need their symbols).
MANAGER_XML=""
LIST_XML=""
for cand in ~/.cargo/registry/src/*/wayland-protocols-wlr-0.3.12/wlr-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml; do
    [ -f "$cand" ] && MANAGER_XML="$cand" && break
done
for cand in ~/.cargo/registry/src/*/wayland-protocols-0.32.13/protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml; do
    [ -f "$cand" ] && LIST_XML="$cand" && break
done
[ -n "$MANAGER_XML" ] && [ -f "$MANAGER_XML" ] || fail "wlr-foreign-toplevel-management-unstable-v1.xml not found"
[ -n "$LIST_XML" ] && [ -f "$LIST_XML" ] || fail "ext-foreign-toplevel-list-v1.xml not found"
wayland-scanner client-header "$MANAGER_XML" "$WORK/wlr-foreign-toplevel-management-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner manager client-header failed"
wayland-scanner private-code "$MANAGER_XML" "$WORK/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    || fail "wayland-scanner manager private-code failed"
wayland-scanner client-header "$LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-client-protocol.h" \
    || fail "wayland-scanner list client-header failed"
wayland-scanner private-code "$LIST_XML" "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    || fail "wayland-scanner list private-code failed"
PC_XML="/usr/share/wayland-protocols/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml"
RP_XML="/usr/share/wayland-protocols/unstable/relative-pointer/relative-pointer-unstable-v1.xml"
[ -f "$PC_XML" ] || fail "pointer-constraints-unstable-v1.xml not found"
[ -f "$RP_XML" ] || fail "relative-pointer-unstable-v1.xml not found"
wayland-scanner client-header "$PC_XML" "$WORK/pointer-constraints-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner pointer-constraints client-header failed"
wayland-scanner private-code "$PC_XML" "$WORK/pointer-constraints-unstable-v1-protocol.c" \
    || fail "wayland-scanner pointer-constraints private-code failed"
wayland-scanner client-header "$RP_XML" "$WORK/relative-pointer-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner relative-pointer client-header failed"
wayland-scanner private-code "$RP_XML" "$WORK/relative-pointer-unstable-v1-protocol.c" \
    || fail "wayland-scanner relative-pointer private-code failed"
gcc -DHAVE_WLR_FOREIGN_TOPLEVEL -o "$WORK/sevyn-test-client-manager" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    "$WORK/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    "$WORK/ext-foreign-toplevel-list-v1-protocol.c" \
    "$WORK/pointer-constraints-unstable-v1-protocol.c" \
    "$WORK/relative-pointer-unstable-v1-protocol.c" \
    -DSEVYN_HAVE_POINTER_CONSTRAINTS=1 -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "manager test client build failed"

# --- Parent stack: Xvfb -> Weston (headless, x11 backend) -----------------
export DISPLAY=":$DISPLAY_NUMBER"
export XDG_RUNTIME_DIR="$RUNTIME_DIR"
Xvfb ":$DISPLAY_NUMBER" -screen 0 1280x800x24 >"$XVFB_LOG" 2>&1 &
echo $! >"$WORK/xvfb.pid"
sleep 2
kill -0 "$(cat "$WORK/xvfb.pid")" 2>/dev/null || fail "Xvfb failed to start (see $XVFB_LOG)"

weston --backend=x11-backend.so --socket=wayland-1 --width=1280 --height=800 \
    >"$WESTON_LOG" 2>&1 &
echo $! >"$WORK/weston.pid"
deadline=$((SECONDS + TIMEOUT))
while [ ! -S "$RUNTIME_DIR/wayland-1" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
[ -S "$RUNTIME_DIR/wayland-1" ] || fail "weston socket never appeared (see $WESTON_LOG)"

# --- The nested compositor -------------------------------------------------
# --runtime-pid is the supervisor identity (A3): the bridge admits
# only the supervisor daemon's pid, and `supervisor-unlock` is honored
# only from it. All bridge traffic in this check goes through the
# supervisor (see bridge()), except the L6b negative test, which
# connects directly from another pid.
WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 --runtime-pid "$SUPERVISOR_PID" \
    >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
echo $! >"$WORK/compositor.pid"
COMPOSITOR_PID="$(cat "$WORK/compositor.pid")"
wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=sevyn-nested-test" "compositor READY"
wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"

# --- Baseline: the M1 client, pointer + key reach it -----------------------
# The M1 window (800x300 at the cascade origin (0,0)): subsurface A
# (left half) is solid 0xFF402020, B (right half) solid 0xFF202040.
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$CLIENT_LOG" 2>&1 &
echo $! >"$WORK/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface committed"
grep -q "PRESENTATION presented" "$CLIENT_HARDCODED_LOG" \
    || fail "client never got presentation-time feedback (PRESENTATION presented)"

# Sweep the pointer across the output; the client must report entering
# one of its two subsurfaces. The nested window's position inside
# Weston is Weston's choice, so the sweep covers the whole output
# instead of assuming a position.
sweep_hit=""
deadline=$((SECONDS + TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ] && [ -z "$sweep_hit" ]; do
    for x in 100 300 500 700 900 1100; do
        for y in 100 300 500 700; do
            xdotool mousemove "$x" "$y"
            sleep 0.1
            if grep -q "PTR ENTER" "$CLIENT_HARDCODED_LOG"; then
                sweep_hit="$x,$y"
                break 2
            fi
        done
    done
done
[ -n "$sweep_hit" ] || fail "pointer sweep never entered a client surface"
echo "session-lock-check: pointer entered a surface at output $sweep_hit"

# Click where the pointer entered, then press a key: both must reach
# the focused surface before the lock engages (the baseline L2
# compares against).
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
grep -q "PTR BUTTON .* button=272 state=pressed" "$CLIENT_HARDCODED_LOG" \
    || fail "client never saw the pointer button press (baseline)"
grep -q "KEY .* key=30 state=pressed" "$CLIENT_HARDCODED_LOG" \
    || fail "client never saw the key press (baseline)"
grep -q "KEY FOCUS window" "$CLIENT_HARDCODED_LOG" \
    || fail "client never got keyboard focus on its toplevel (baseline)"

# A good frame before locking: the hash is the "last good frame" L1
# and L4 compare against, and L5 must reproduce exactly.
C0_REPLY="$(capture)" || C0_REPLY=""
echo "$C0_REPLY" | grep -q '"ok":true' || fail "baseline capture reply not ok: $C0_REPLY"
C0_INFO="$(pngcheck "$CAPTURE_PNG" info)" || C0_INFO=""
[ "$C0_INFO" = "1280 800" ] || fail "baseline PNG info wrong (want '1280 800', got '$C0_INFO')"
pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
    || fail "baseline PNG subsurface A pixel wrong"
HASH_GOOD="$(sha256sum "$CAPTURE_PNG" | cut -d' ' -f1)"
echo "session-lock-check: baseline good frame $HASH_GOOD"

# --- L1: lock engages -------------------------------------------------------
rm -f "$LOCK1_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LOCK_LOG="$LOCK1_LOG" \
    SEVYN_LOCK_UNLOCK_TRIGGER="$UNLOCK1_TRIGGER" \
    "$WORK/sevyn-test-client-lock" --lock >"$WORK/lock1.stdout" 2>&1 &
echo $! >"$WORK/lock1.pid"
LOCK1_PID="$(cat "$WORK/lock1.pid")"
wait_for "$LOCK1_LOG" "LOCK LOCKED" "lock client LOCKED"
wait_for "$COMPOSITOR_LOG" "SEVYN LOCK" "SEVYN LOCK marker"
grep -q "LOCK CONFIRMED" "$COMPOSITOR_LOG" \
    || fail "lock confirmed without a cleared frame (no LOCK CONFIRMED)"
wait_for "$COMPOSITOR_LOG" "LOCK SURFACE label=sevyn-lock size=1280x800" "lock surface configured fullscreen"
wait_for "$LOCK1_LOG" "LOCK READY width=1280 height=800" "lock surface READY"
wait_for "$LOCK1_LOG" "LOCK PRESENTED" "lock surface PRESENTED"
wait_for "$LOCK1_LOG" "LOCK FRAME" "lock surface FRAME"
wait_for "$LOCK1_LOG" "LOCK KEY FOCUS" "lock surface KEY FOCUS"
L1_STATUS="$(lock_status)" || L1_STATUS=""
echo "$L1_STATUS" | grep -q '"locked":true' || ledger_fail "L1" "lock-status not locked:true: $L1_STATUS"
L1_REPLY="$(capture)" || L1_REPLY=""
HASH_L1="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
if echo "$L1_REPLY" | grep -q '"ok":false' \
    && echo "$L1_REPLY" | grep -q 'refused: sensitive surface' \
    && [ "$HASH_L1" = "$HASH_GOOD" ] \
    && grep -q "CAPTURE REFUSED reason=sensitive-surface detail=session lock active" "$COMPOSITOR_LOG"; then
    ledger_pass "L1 lock engages (SEVYN LOCK after cleared frame, lock surface fullscreen + presented + focused, lock-status true, capture refused, good frame untouched)"
else
    ledger_fail "L1" "reply=$L1_REPLY hash=$HASH_L1 (was $HASH_GOOD) status=$L1_STATUS"
fi

# --- L2: only the lock surface renders, focus stays on it ------------------
M1_ENTER_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PTR ENTER")"
M1_BUTTON_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")"
M1_KEY_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")"
M1_KEYFOCUS_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")"
M1_PRESENTED_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION presented")"
M1_DISCARDED_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION discarded")"

# Move off the M1 window area first (to a lock-only region), then back
# onto it: the lock client must report the enter, the M1 client must
# report nothing new.
xdotool mousemove 1200 750
sleep 0.3
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
L2_OK=1
grep -q "LOCK PTR ENTER" "$LOCK1_LOG" \
    || { L2_OK=0; echo "session-lock-check: L2: lock client never saw PTR ENTER" >&2; }
grep -q "LOCK PTR BUTTON button=272 state=pressed" "$LOCK1_LOG" \
    || { L2_OK=0; echo "session-lock-check: L2: lock client never saw the button press" >&2; }
grep -q "LOCK KEY key=30 state=pressed" "$LOCK1_LOG" \
    || { L2_OK=0; echo "session-lock-check: L2: lock client never saw the key press" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "PTR ENTER")" = "$M1_ENTER_BEFORE" ] \
    || { L2_OK=0; echo "session-lock-check: L2: M1 client got a new PTR ENTER while locked" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")" = "$M1_BUTTON_BEFORE" ] \
    || { L2_OK=0; echo "session-lock-check: L2: M1 client got a new PTR BUTTON while locked" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")" = "$M1_KEY_BEFORE" ] \
    || { L2_OK=0; echo "session-lock-check: L2: M1 client got a new KEY while locked" >&2; }
grep -q "POINTER FOCUS surface=lock" "$COMPOSITOR_LOG" \
    || { L2_OK=0; echo "session-lock-check: L2: no POINTER FOCUS surface=lock" >&2; }
grep -q "FOCUS KEYBOARD surface=lock" "$COMPOSITOR_LOG" \
    || { L2_OK=0; echo "session-lock-check: L2: no FOCUS KEYBOARD surface=lock" >&2; }
if [ "$L2_OK" = 1 ]; then
    ledger_pass "L2a input reaches only the lock surface (click + key over the M1 area, M1 silent, focus lock)"
else
    ledger_fail "L2a" "see failures above"
fi

# Render proof: maximize the M1 toplevel while locked. The client
# re-commits (new size) and its presentation feedback must be
# DISCARDED — no new `PRESENTATION presented` — while the lock surface
# is never discarded.
run_manager "manager-max.log" "sevyn.m1.test" "maximize"
grep -q "MANAGER MAXIMIZE app_id=sevyn.m1.test" "$WORK/manager-max.log" \
    || fail "manager client never sent maximize"
wait_for "$COMPOSITOR_LOG" "maximized=true" "manager maximize applied"
sleep 1
M1_PRESENTED_MAX="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION presented")"
M1_DISCARDED_MAX="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION discarded")"
L2B_OK=1
[ "$M1_DISCARDED_MAX" -gt "$M1_DISCARDED_BEFORE" ] \
    || { L2B_OK=0; echo "session-lock-check: L2b: M1 feedback was not discarded after maximize (discarded=$M1_DISCARDED_MAX, was $M1_DISCARDED_BEFORE)" >&2; }
[ "$M1_PRESENTED_MAX" = "$M1_PRESENTED_BEFORE" ] \
    || { L2B_OK=0; echo "session-lock-check: L2b: M1 frame was presented while locked (presented=$M1_PRESENTED_MAX, was $M1_PRESENTED_BEFORE)" >&2; }
grep -q "LOCK PRESENTATION DISCARDED" "$LOCK1_LOG" \
    && { L2B_OK=0; echo "session-lock-check: L2b: lock surface frame was discarded" >&2; }
if [ "$L2B_OK" = 1 ]; then
    ledger_pass "L2b render proof (maximize while locked: M1 feedback discarded, no new presented, lock surface never discarded)"
else
    ledger_fail "L2b" "see failures above"
fi

# Unmaximize while still locked: the re-commit discards again (the
# window returns to 800x300 so L5's post-unlock capture matches the
# good frame).
run_manager "manager-unmax.log" "sevyn.m1.test" "unmaximize"
grep -q "MANAGER UNMAXIMIZE app_id=sevyn.m1.test" "$WORK/manager-unmax.log" \
    || fail "manager client never sent unmaximize"
wait_for "$COMPOSITOR_LOG" "maximized=false" "manager unmaximize applied"
sleep 1
M1_PRESENTED_UNMAX="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION presented")"
M1_DISCARDED_UNMAX="$(count_grep "$CLIENT_HARDCODED_LOG" "PRESENTATION discarded")"
if [ "$M1_DISCARDED_UNMAX" -gt "$M1_DISCARDED_MAX" ] \
    && [ "$M1_PRESENTED_UNMAX" = "$M1_PRESENTED_BEFORE" ]; then
    ledger_pass "L2c unmaximize while locked discards again (no new presented)"
else
    ledger_fail "L2c" "discarded=$M1_DISCARDED_UNMAX (was $M1_DISCARDED_MAX) presented=$M1_PRESENTED_UNMAX (was $M1_PRESENTED_BEFORE)"
fi

# --- L3: activation refused -------------------------------------------------
M1_KEYFOCUS_L3_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")"
FOCUS1_L3_BEFORE="$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")"
run_manager "manager-act.log" "sevyn.m1.test" "activate"
grep -q "MANAGER ACTIVATE app_id=sevyn.m1.test" "$WORK/manager-act.log" \
    || fail "manager client never sent activate"
wait_for "$COMPOSITOR_LOG" "MANAGER ACTIVATE IGNORED" "manager activate refused"
sleep 0.5
L3_OK=1
grep -qE "MANAGER ACTIVATE IGNORED id=[0-9]+ locked" "$COMPOSITOR_LOG" \
    || { L3_OK=0; echo "session-lock-check: L3: no MANAGER ACTIVATE IGNORED ... locked marker" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")" = "$M1_KEYFOCUS_L3_BEFORE" ] \
    || { L3_OK=0; echo "session-lock-check: L3: M1 client got keyboard focus while locked" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")" = "$FOCUS1_L3_BEFORE" ] \
    || { L3_OK=0; echo "session-lock-check: L3: compositor moved keyboard focus to surface 1 while locked" >&2; }
L3_STATUS="$(lock_status)" || L3_STATUS=""
echo "$L3_STATUS" | grep -q '"locked":true' \
    || { L3_OK=0; echo "session-lock-check: L3: lock-status not locked:true after refused activation: $L3_STATUS" >&2; }
if [ "$L3_OK" = 1 ]; then
    ledger_pass "L3 activation refused (manager activate ignored while locked, focus stays lock)"
else
    ledger_fail "L3" "see failures above"
fi

# --- L5: unlock (first lock cycle) ------------------------------------------
# The trigger file is the harness's stand-in for a correct passcode:
# the lock client calls unlock_and_destroy and exits.
FOCUS1_L5_BEFORE="$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")"
POINTER1_L5_BEFORE="$(count_grep "$COMPOSITOR_LOG" "POINTER FOCUS surface=1")"
M1_KEYFOCUS_L5_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")"
M1_BUTTON_L5_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")"
M1_KEY_L5_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")"
touch "$UNLOCK1_TRIGGER"
wait_pid_exit "$LOCK1_PID" "lock client 1"
wait "$LOCK1_PID" 2>/dev/null
LOCK1_STATUS=$?
[ "$LOCK1_STATUS" -eq 0 ] || fail "lock client 1 exited with status $LOCK1_STATUS, not 0"
grep -q "LOCK UNLOCKED" "$LOCK1_LOG" || fail "lock client 1 never logged LOCK UNLOCKED"
wait_for "$COMPOSITOR_LOG" "SEVYN UNLOCK" "SEVYN UNLOCK marker"
L5_STATUS="$(lock_status)" || L5_STATUS=""
L5_OK=1
echo "$L5_STATUS" | grep -q '"locked":false' \
    || { L5_OK=0; echo "session-lock-check: L5: lock-status not locked:false after unlock: $L5_STATUS" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")" -gt "$FOCUS1_L5_BEFORE" ] \
    || { L5_OK=0; echo "session-lock-check: L5: keyboard focus did not return to surface 1" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "POINTER FOCUS surface=1")" -gt "$POINTER1_L5_BEFORE" ] \
    || { L5_OK=0; echo "session-lock-check: L5: pointer focus did not return to surface 1" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")" -gt "$M1_KEYFOCUS_L5_BEFORE" ] \
    || { L5_OK=0; echo "session-lock-check: L5: M1 client never re-got keyboard focus" >&2; }
L5_REPLY="$(capture)" || L5_REPLY=""
HASH_L5="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$L5_REPLY" | grep -q '"ok":true' \
    || { L5_OK=0; echo "session-lock-check: L5: capture after unlock not ok: $L5_REPLY" >&2; }
[ "$HASH_L5" = "$HASH_GOOD" ] \
    || { L5_OK=0; echo "session-lock-check: L5: post-unlock frame differs from the good frame (now $HASH_L5, was $HASH_GOOD)" >&2; }
pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
    || { L5_OK=0; echo "session-lock-check: L5: post-unlock subsurface A pixel wrong" >&2; }
if [ "$L5_OK" = 1 ]; then
    ledger_pass "L5 unlock (trigger unlocks, lock-status false, focus returns to M1, capture reproduces the good frame)"
else
    ledger_fail "L5" "see failures above"
fi

# Click + key reach the M1 client again after the unlock.
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
L5B_OK=1
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")" -gt "$M1_BUTTON_L5_BEFORE" ] \
    || { L5B_OK=0; echo "session-lock-check: L5b: M1 client never saw the button press after unlock" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")" -gt "$M1_KEY_L5_BEFORE" ] \
    || { L5B_OK=0; echo "session-lock-check: L5b: M1 client never saw the key press after unlock" >&2; }
if [ "$L5B_OK" = 1 ]; then
    ledger_pass "L5b input reaches the M1 client again after unlock"
else
    ledger_fail "L5b" "see failures above"
fi

# --- L4: fail-closed (second lock cycle) ------------------------------------
rm -f "$LOCK2_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LOCK_LOG="$LOCK2_LOG" \
    SEVYN_LOCK_UNLOCK_TRIGGER="$UNLOCK2_TRIGGER" \
    "$WORK/sevyn-test-client-lock" --lock >"$WORK/lock2.stdout" 2>&1 &
echo $! >"$WORK/lock2.pid"
LOCK2_PID="$(cat "$WORK/lock2.pid")"
wait_for "$LOCK2_LOG" "LOCK LOCKED" "second lock client LOCKED"
# "SEVYN LOCK" is a substring of several markers (LOCK CONFIRMED,
# LOCK SURFACE, ...), so count the per-cycle confirmation instead:
# one LOCK CONFIRMED per lock engagement.
[ "$(count_grep "$COMPOSITOR_LOG" "LOCK CONFIRMED")" = 2 ] \
    || fail "second lock did not produce a second LOCK CONFIRMED marker"
L4_STATUS="$(lock_status)" || L4_STATUS=""
echo "$L4_STATUS" | grep -q '"locked":true' || fail "second lock-status not locked:true: $L4_STATUS"
L4_REPLY="$(capture)" || L4_REPLY=""
HASH_L4="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$L4_REPLY" | grep -q '"ok":false' && echo "$L4_REPLY" | grep -q 'refused: sensitive surface' \
    && [ "$HASH_L4" = "$HASH_GOOD" ] \
    || fail "capture while second lock active not refused or frame changed: $L4_REPLY hash=$HASH_L4"

# --- L6a: supervisor-unlock refused while the lock client is alive ---------
# The supervisor is the recovery path for a DEAD lock client, not a
# general unlock API: with lock client 2 alive and its surface live,
# the op refuses and the session stays locked.
L6A_REPLY="$(bridge '{"v": 1, "op": "supervisor-unlock"}')" || L6A_REPLY=""
L6A_STATUS="$(lock_status)" || L6A_STATUS=""
L6A_OK=1
echo "$L6A_REPLY" | grep -q '"ok":false' && echo "$L6A_REPLY" | grep -q 'lock client alive' \
    || { L6A_OK=0; echo "session-lock-check: L6a: supervisor-unlock while the lock client is alive not refused with 'lock client alive': $L6A_REPLY" >&2; }
echo "$L6A_STATUS" | grep -q '"locked":true' \
    || { L6A_OK=0; echo "session-lock-check: L6a: lock-status not locked:true after refused supervisor-unlock: $L6A_STATUS" >&2; }
if [ "$L6A_OK" = 1 ]; then
    ledger_pass "L6a supervisor-unlock refused while the lock client is alive (lock client alive, session stays locked)"
else
    ledger_fail "L6a" "see failures above"
fi

# --- L6b: supervisor-unlock from an unprivileged peer never reaches the op -
# A direct bridge connection from any pid but the supervisor's is
# refused at accept time (the bridge admits only --runtime-pid), so
# the one-shot client gets EOF and no reply — and the session stays
# locked. The rejection marker is polled for (the accept runs on the
# compositor's next loop iteration, not synchronously with the
# connect).
L6B_REPLY="$(bridge_direct '{"v": 1, "op": "supervisor-unlock"}' 2>/dev/null)" || L6B_REPLY="CONNECTION REFUSED"
L6B_STATUS="$(lock_status)" || L6B_STATUS=""
L6B_OK=1
echo "$L6B_REPLY" | grep -q '"ok":true' \
    && { L6B_OK=0; echo "session-lock-check: L6b: unprivileged supervisor-unlock returned ok: $L6B_REPLY" >&2; }
echo "$L6B_STATUS" | grep -q '"locked":true' \
    || { L6B_OK=0; echo "session-lock-check: L6b: lock-status not locked:true after unprivileged supervisor-unlock: $L6B_STATUS" >&2; }
L6B_REJECTED=0
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if grep -q "bridge: rejected a connection from pid=" "$COMPOSITOR_ERR" 2>/dev/null; then L6B_REJECTED=1; break; fi
    sleep 0.5
done
[ "$L6B_REJECTED" = 1 ] \
    || { L6B_OK=0; echo "session-lock-check: L6b: no bridge rejection marker for the unprivileged peer" >&2; }
if [ "$L6B_OK" = 1 ]; then
    ledger_pass "L6b unprivileged supervisor-unlock refused (connection rejected at accept, session stays locked)"
else
    ledger_fail "L6b" "see failures above"
fi

# Kill the lock client with SIGKILL — no unlock, no cleanup, no
# goodbye. The session must stay locked.
kill -9 "$LOCK2_PID" 2>/dev/null || fail "could not kill lock client 2"
wait_pid_exit "$LOCK2_PID" "lock client 2 (SIGKILL)"
wait_for "$COMPOSITOR_LOG" "LOCK SURFACE DESTROYED count=1 locked=true live=0" "lock surface pruned after kill"
L4B_STATUS="$(lock_status)" || L4B_STATUS=""
L4B_OK=1
echo "$L4B_STATUS" | grep -q '"locked":true' \
    || { L4B_OK=0; echo "session-lock-check: L4: lock-status not locked:true after killing the lock client: $L4B_STATUS" >&2; }
L4B_REPLY="$(capture)" || L4B_REPLY=""
HASH_L4B="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$L4B_REPLY" | grep -q '"ok":false' && echo "$L4B_REPLY" | grep -q 'refused: sensitive surface' \
    || { L4B_OK=0; echo "session-lock-check: L4: capture after kill not refused: $L4B_REPLY" >&2; }
[ "$HASH_L4B" = "$HASH_GOOD" ] \
    || { L4B_OK=0; echo "session-lock-check: L4: good frame changed after kill (now $HASH_L4B, was $HASH_GOOD)" >&2; }
if [ "$L4B_OK" = 1 ]; then
    ledger_pass "L4a fail-closed (killed lock client: surface pruned, session stays locked, capture still refused)"
else
    ledger_fail "L4a" "see failures above"
fi

# A second lock attempt while the dead client's session stands is
# refused with `finished` — the session stays locked.
rm -f "$LOCK3_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LOCK_LOG="$LOCK3_LOG" \
    "$WORK/sevyn-test-client-lock" --lock >"$WORK/lock3.stdout" 2>&1 &
echo $! >"$WORK/lock3.pid"
LOCK3_PID="$(cat "$WORK/lock3.pid")"
wait_for "$LOCK3_LOG" "LOCK DONE finished" "third lock client finished"
wait_pid_exit "$LOCK3_PID" "lock client 3"
wait "$LOCK3_PID" 2>/dev/null
LOCK3_STATUS=$?
[ "$LOCK3_STATUS" -eq 0 ] || fail "lock client 3 exited with status $LOCK3_STATUS, not 0"
L4C_OK=1
grep -q "LOCK IGNORED already-locked" "$COMPOSITOR_LOG" \
    || { L4C_OK=0; echo "session-lock-check: L4b: no LOCK IGNORED already-locked marker" >&2; }
L4C_STATUS="$(lock_status)" || L4C_STATUS=""
echo "$L4C_STATUS" | grep -q '"locked":true' \
    || { L4C_OK=0; echo "session-lock-check: L4b: lock-status not locked:true after refused re-lock: $L4C_STATUS" >&2; }
L4C_REPLY="$(capture)" || L4C_REPLY=""
HASH_L4C="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$L4C_REPLY" | grep -q '"ok":false' && echo "$L4C_REPLY" | grep -q 'refused: sensitive surface' \
    || { L4C_OK=0; echo "session-lock-check: L4b: capture after refused re-lock not refused: $L4C_REPLY" >&2; }
[ "$HASH_L4C" = "$HASH_GOOD" ] \
    || { L4C_OK=0; echo "session-lock-check: L4b: good frame changed after refused re-lock (now $HASH_L4C, was $HASH_GOOD)" >&2; }
if [ "$L4C_OK" = 1 ]; then
    ledger_pass "L4b re-lock refused while locked (finished, LOCK IGNORED already-locked, session stays locked)"
else
    ledger_fail "L4b" "see failures above"
fi

# --- L6c: supervisor unlock recovers the session (third lock cycle) ---------
# The lock client is dead (L4a) and a re-lock was refused (L4b): the
# session is stranded locked. The supervisor recovers it — the same
# unlock the client itself would have taken.
UNLOCK_L6_BEFORE="$(count_grep "$COMPOSITOR_LOG" "SEVYN UNLOCK")"
SUPERVISOR_UNLOCK_L6_BEFORE="$(count_grep "$COMPOSITOR_LOG" "SEVYN SUPERVISOR UNLOCK")"
FOCUS1_L6_BEFORE="$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")"
POINTER1_L6_BEFORE="$(count_grep "$COMPOSITOR_LOG" "POINTER FOCUS surface=1")"
M1_KEYFOCUS_L6_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")"
M1_BUTTON_L6_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")"
M1_KEY_L6_BEFORE="$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")"
L6C_REPLY="$(bridge '{"v": 1, "op": "supervisor-unlock"}')" || L6C_REPLY=""
L6C_STATUS="$(lock_status)" || L6C_STATUS=""
L6C_OK=1
echo "$L6C_REPLY" | grep -q '"ok":true' \
    || { L6C_OK=0; echo "session-lock-check: L6c: supervisor-unlock not ok: $L6C_REPLY" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "SEVYN SUPERVISOR UNLOCK")" -gt "$SUPERVISOR_UNLOCK_L6_BEFORE" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: no new SEVYN SUPERVISOR UNLOCK marker" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "SEVYN UNLOCK")" -gt "$UNLOCK_L6_BEFORE" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: no new SEVYN UNLOCK marker after supervisor-unlock" >&2; }
echo "$L6C_STATUS" | grep -q '"locked":false' \
    || { L6C_OK=0; echo "session-lock-check: L6c: lock-status not locked:false after supervisor-unlock: $L6C_STATUS" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "FOCUS KEYBOARD surface=1")" -gt "$FOCUS1_L6_BEFORE" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: keyboard focus did not return to surface 1" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "POINTER FOCUS surface=1")" -gt "$POINTER1_L6_BEFORE" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: pointer focus did not return to surface 1" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY FOCUS")" -gt "$M1_KEYFOCUS_L6_BEFORE" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: M1 client never re-got keyboard focus" >&2; }
L6C_CAPTURE="$(capture)" || L6C_CAPTURE=""
HASH_L6C="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$L6C_CAPTURE" | grep -q '"ok":true' \
    || { L6C_OK=0; echo "session-lock-check: L6c: capture after supervisor-unlock not ok: $L6C_CAPTURE" >&2; }
[ "$HASH_L6C" = "$HASH_GOOD" ] \
    || { L6C_OK=0; echo "session-lock-check: L6c: post-supervisor-unlock frame differs from the good frame (now $HASH_L6C, was $HASH_GOOD)" >&2; }
pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
    || { L6C_OK=0; echo "session-lock-check: L6c: post-supervisor-unlock subsurface A pixel wrong" >&2; }
if [ "$L6C_OK" = 1 ]; then
    ledger_pass "L6c supervisor unlock recovers the session (SEVYN SUPERVISOR UNLOCK + SEVYN UNLOCK, lock-status false, focus returns to M1, capture reproduces the good frame)"
else
    ledger_fail "L6c" "see failures above"
fi

# Click + key reach the M1 client again after the supervisor unlock.
xdotool mousemove "${sweep_hit%,*}" "${sweep_hit#*,}"
sleep 0.3
xdotool click 1
sleep 0.3
xdotool key a
sleep 0.5
L6D_OK=1
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "PTR BUTTON")" -gt "$M1_BUTTON_L6_BEFORE" ] \
    || { L6D_OK=0; echo "session-lock-check: L6d: M1 client never saw the button press after supervisor-unlock" >&2; }
[ "$(count_grep "$CLIENT_HARDCODED_LOG" "KEY .* key=30 state=pressed")" -gt "$M1_KEY_L6_BEFORE" ] \
    || { L6D_OK=0; echo "session-lock-check: L6d: M1 client never saw the key press after supervisor-unlock" >&2; }
if [ "$L6D_OK" = 1 ]; then
    ledger_pass "L6d input reaches the M1 client again after supervisor unlock"
else
    ledger_fail "L6d" "see failures above"
fi

# --- Clean shutdown, no orphans ---------------------------------------------
# The session was recovered by the supervisor unlock (L6c), so it is
# unlocked here; the compositor must still exit cleanly on SIGTERM.
kill -TERM "$COMPOSITOR_PID"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$COMPOSITOR_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$COMPOSITOR_PID" 2>/dev/null && fail "compositor did not exit on SIGTERM"
wait "$COMPOSITOR_PID"
COMPOSITOR_STATUS=$?
[ "$COMPOSITOR_STATUS" -eq 0 ] || fail "compositor exited with status $COMPOSITOR_STATUS, not 0"
grep -q "SEVYN SHUTDOWN clean" "$COMPOSITOR_LOG" || fail "missing SHUTDOWN clean marker"
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    fail "test client processes remain after compositor shutdown"
fi

echo "session-lock-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "session-lock-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "session-lock-check: PASS — session lock proven (engage + cleared-frame confirm, lock-only render + focus, activation refused, clean unlock restores the scene, killed client stays locked, re-lock refused, supervisor recovers a dead lock client)"
