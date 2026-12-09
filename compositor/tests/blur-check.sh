#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# blur-check.sh — the lock-screen backdrop blur check (P1-B).
#
# Boots the nested compositor under a headless parent compositor and
# proves the compositor blur element with real Wayland clients:
#
#   B1. no blur before the lock — with the M1 client running (a sharp
#       two-tone scene), the compositor log has no BLUR marker at all:
#       the backdrop is a lock-time snapshot, not an always-on pass.
#   B2. the blur runs when the lock engages — after the lock client
#       locks, the compositor snapshots the pre-lock scene
#       (`BLUR SNAPSHOT ... size=1280x800 elements>=1 radius=16`)
#       and draws the blurred backdrop in the locked scene
#       (`BLUR BACKDROP ...`), and the snapshot waits for the live
#       lock surface (its log line comes after the `LOCK SURFACE`
#       line, never before it); the lock surface still presents on
#       top (`LOCK PRESENTED`, `LOCK FRAME`) and `lock-status`
#       reports locked:true. No blur failure is logged
#       (`blur snapshot failed` / `blur backdrop skipped` absent).
#   B3. unlock restores the sharp scene — the trigger unlocks, the
#       capture afterwards reproduces the pre-lock frame
#       byte-identical (the backdrop is gone, not smeared into the
#       scene) and the baseline pixel still reads sharp.
#   B4. a second lock re-snapshots — the backdrop cache is cleared on
#       unlock, so the second engagement snapshots again (exactly
#       two `BLUR SNAPSHOT` lines after the second lock, not one
#       stale buffer and not one snapshot per frame).
#
# What this check does NOT prove: the blur's pixels on screen. A
# capture while locked is refused by design (`refused: sensitive
# surface` — the session-lock check proves that), so no capture can
# read the locked frame back; and the test lock client is opaque
# solid green, so the backdrop is hidden behind it even on screen.
# The pixel-level proof is the Rust tests in `compositor/src/blur.rs`
# (a sharp edge comes out blurred, flat fields come out unchanged —
# the "blurred, not sharp" property on the exact function the
# collector calls). What this check proves is the element: the
# snapshot runs, the backdrop joins the presented locked scene
# exactly once per engagement, and the sharp scene returns on
# unlock. The visible blur itself (a translucent lock surface over
# the blurred desktop) is proven on the GF65 with the real lock UI
# (P4), which leaves its background transparent.
#
# The parent stack is the same as session-lock-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor. No pointer or
# keyboard injection: the blur needs no input, only the lock.
#
# Usage:
#   compositor/tests/blur-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   LOCK_TIMEOUT          seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${LOCK_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-blur-check.XXXXXX)"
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
UNLOCK1_TRIGGER="$WORK/unlock1.trigger"
UNLOCK2_TRIGGER="$WORK/unlock2.trigger"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "blur-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "blur-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "blur-check: FAIL: $*" >&2
    echo "blur-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "blur-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "blur-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "blur-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "blur-check: --- lock1 log ---" >&2
    cat "$LOCK1_LOG" >&2 || true
    echo "blur-check: --- lock2 log ---" >&2
    cat "$LOCK2_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid "$WORK"/client.pid "$WORK"/lock1.pid "$WORK"/lock2.pid; do
        if [ -f "$pid_file" ]; then
            kill "$(cat "$pid_file")" 2>/dev/null || true
        fi
    done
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

# --- Bridge helper ----------------------------------------------------------
# bridge.py <socket> <raw-line>: send one request line, print the one
# reply line. (Same one-shot client as session-lock-check.sh's
# bridge_direct: no supervisor is needed here — this check never
# uses `supervisor-unlock`.)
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
    python3 "$WORK/bridge.py" "$RUNTIME_DIR/sevyn-compositor.sock" "$1"
}

capture() {
    bridge "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}"
}

lock_status() {
    bridge '{"v": 1, "op": "lock-status"}'
}

# --- PNG decoder ------------------------------------------------------------
# pngcheck.py <path> info | pixel <x> <y> | pixel-near <x> <y> r g b tol
# Stdlib only (zlib + struct). (Same decoder as
# session-lock-check.sh; only `info` and `pixel-near` are used here.)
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
# Same lookup as session-lock-check.sh: xdg-shell +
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
WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 \
    >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
echo $! >"$WORK/compositor.pid"
COMPOSITOR_PID="$(cat "$WORK/compositor.pid")"
wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=sevyn-nested-test" "compositor READY"
wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"

# --- Baseline: the M1 client (sharp two-tone scene) ------------------------
# The M1 window (800x300 at the cascade origin (0,0)): subsurface A
# (left half) is solid 0xFF402020, B (right half) solid 0xFF202040.
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$CLIENT_LOG" 2>&1 &
echo $! >"$WORK/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface committed"

# A good frame before locking: the hash is the "last good frame" B3
# compares against.
C0_REPLY="$(capture)" || C0_REPLY=""
echo "$C0_REPLY" | grep -q '"ok":true' || fail "baseline capture reply not ok: $C0_REPLY"
C0_INFO="$(pngcheck "$CAPTURE_PNG" info)" || C0_INFO=""
[ "$C0_INFO" = "1280 800" ] || fail "baseline PNG info wrong (want '1280 800', got '$C0_INFO')"
pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
    || fail "baseline PNG subsurface A pixel wrong"
HASH_GOOD="$(sha256sum "$CAPTURE_PNG" | cut -d' ' -f1)"
echo "blur-check: baseline good frame $HASH_GOOD"

# --- B1: no blur before the lock -------------------------------------------
if [ "$(count_grep "$COMPOSITOR_LOG" "BLUR ")" = 0 ] \
    && [ "$(count_grep "$COMPOSITOR_LOG" "blur snapshot failed")" = 0 ] \
    && [ "$(count_grep "$COMPOSITOR_LOG" "blur backdrop skipped")" = 0 ]; then
    ledger_pass "B1 no blur before the lock (no BLUR marker, no blur failure)"
else
    ledger_fail "B1" "BLUR markers present before any lock"
fi

# --- B2: the blur runs when the lock engages -------------------------------
rm -f "$LOCK1_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LOCK_LOG="$LOCK1_LOG" \
    SEVYN_LOCK_UNLOCK_TRIGGER="$UNLOCK1_TRIGGER" \
    "$WORK/sevyn-test-client-lock" --lock >"$WORK/lock1.stdout" 2>&1 &
echo $! >"$WORK/lock1.pid"
LOCK1_PID="$(cat "$WORK/lock1.pid")"
wait_for "$LOCK1_LOG" "LOCK LOCKED" "lock client LOCKED"
wait_for "$COMPOSITOR_LOG" "SEVYN LOCK" "SEVYN LOCK marker"
wait_for "$COMPOSITOR_LOG" "LOCK SURFACE label=sevyn-lock size=1280x800" "lock surface configured fullscreen"
wait_for "$LOCK1_LOG" "LOCK READY width=1280 height=800" "lock surface READY"
wait_for "$LOCK1_LOG" "LOCK PRESENTED" "lock surface PRESENTED"
wait_for "$LOCK1_LOG" "LOCK FRAME" "lock surface FRAME"
wait_for "$COMPOSITOR_LOG" "BLUR SNAPSHOT" "BLUR SNAPSHOT marker"
wait_for "$COMPOSITOR_LOG" "BLUR BACKDROP" "BLUR BACKDROP marker"
# Let the lock settle (the lock client commits on frame callbacks):
# a snapshot per frame would show up as extra BLUR SNAPSHOT lines.
sleep 2
B2_OK=1
B2_STATUS="$(lock_status)" || B2_STATUS=""
echo "$B2_STATUS" | grep -q '"locked":true' \
    || { B2_OK=0; echo "blur-check: B2: lock-status not locked:true: $B2_STATUS" >&2; }
SNAPSHOT_LINE="$(grep -m1 "BLUR SNAPSHOT" "$COMPOSITOR_LOG")" || SNAPSHOT_LINE=""
echo "$SNAPSHOT_LINE" | grep -q "size=1280x800" \
    || { B2_OK=0; echo "blur-check: B2: snapshot not at the output size: $SNAPSHOT_LINE" >&2; }
echo "$SNAPSHOT_LINE" | grep -q "radius=16" \
    || { B2_OK=0; echo "blur-check: B2: snapshot not at the lock radius: $SNAPSHOT_LINE" >&2; }
SNAPSHOT_ELEMENTS="$(echo "$SNAPSHOT_LINE" | grep -o "elements=[0-9]*" | cut -d= -f2)" || SNAPSHOT_ELEMENTS=""
[ -n "$SNAPSHOT_ELEMENTS" ] && [ "$SNAPSHOT_ELEMENTS" -ge 1 ] \
    || { B2_OK=0; echo "blur-check: B2: snapshot rendered no elements: $SNAPSHOT_LINE" >&2; }
BACKDROP_LINE="$(grep -m1 "BLUR BACKDROP" "$COMPOSITOR_LOG")" || BACKDROP_LINE=""
echo "$BACKDROP_LINE" | grep -q "size=1280x800" \
    || { B2_OK=0; echo "blur-check: B2: backdrop not at the output size: $BACKDROP_LINE" >&2; }
# The snapshot waits for the live lock surface: its log line comes
# after the LOCK SURFACE line, never before it.
SURFACE_LINE="$(grep -n "LOCK SURFACE label=sevyn-lock" "$COMPOSITOR_LOG" | head -1 | cut -d: -f1)" || SURFACE_LINE=""
SNAPSHOT_LINENO="$(grep -n "BLUR SNAPSHOT" "$COMPOSITOR_LOG" | head -1 | cut -d: -f1)" || SNAPSHOT_LINENO=""
[ -n "$SURFACE_LINE" ] && [ -n "$SNAPSHOT_LINENO" ] && [ "$SNAPSHOT_LINENO" -gt "$SURFACE_LINE" ] \
    || { B2_OK=0; echo "blur-check: B2: snapshot (line $SNAPSHOT_LINENO) not after the lock surface (line $SURFACE_LINE)" >&2; }
# Exactly one snapshot for the engagement: the cache reuses the
# buffer on later frames instead of re-rendering it.
[ "$(count_grep "$COMPOSITOR_LOG" "BLUR SNAPSHOT")" = 1 ] \
    || { B2_OK=0; echo "blur-check: B2: snapshot count is $(count_grep "$COMPOSITOR_LOG" "BLUR SNAPSHOT"), want 1" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "BLUR BACKDROP")" = 1 ] \
    || { B2_OK=0; echo "blur-check: B2: backdrop count is $(count_grep "$COMPOSITOR_LOG" "BLUR BACKDROP"), want 1" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "blur snapshot failed")" = 0 ] \
    || { B2_OK=0; echo "blur-check: B2: a blur snapshot failed" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "blur backdrop skipped")" = 0 ] \
    || { B2_OK=0; echo "blur-check: B2: the blur backdrop was skipped" >&2; }
if [ "$B2_OK" = 1 ]; then
    ledger_pass "B2 blur runs on lock (snapshot 1280x800 elements=$SNAPSHOT_ELEMENTS radius=16 after the lock surface, backdrop in the scene, lock surface still presents, lock-status true)"
else
    ledger_fail "B2" "see failures above"
fi

# --- B3: unlock restores the sharp scene ------------------------------------
touch "$UNLOCK1_TRIGGER"
wait_pid_exit "$LOCK1_PID" "lock client 1"
wait "$LOCK1_PID" 2>/dev/null
LOCK1_STATUS=$?
[ "$LOCK1_STATUS" -eq 0 ] || fail "lock client 1 exited with status $LOCK1_STATUS, not 0"
grep -q "LOCK UNLOCKED" "$LOCK1_LOG" || fail "lock client 1 never logged LOCK UNLOCKED"
wait_for "$COMPOSITOR_LOG" "SEVYN UNLOCK" "SEVYN UNLOCK marker"
B3_STATUS="$(lock_status)" || B3_STATUS=""
B3_OK=1
echo "$B3_STATUS" | grep -q '"locked":false' \
    || { B3_OK=0; echo "blur-check: B3: lock-status not locked:false after unlock: $B3_STATUS" >&2; }
B3_REPLY="$(capture)" || B3_REPLY=""
HASH_B3="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
echo "$B3_REPLY" | grep -q '"ok":true' \
    || { B3_OK=0; echo "blur-check: B3: capture after unlock not ok: $B3_REPLY" >&2; }
[ "$HASH_B3" = "$HASH_GOOD" ] \
    || { B3_OK=0; echo "blur-check: B3: post-unlock frame differs from the good frame (now $HASH_B3, was $HASH_GOOD)" >&2; }
pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
    || { B3_OK=0; echo "blur-check: B3: post-unlock subsurface A pixel wrong" >&2; }
if [ "$B3_OK" = 1 ]; then
    ledger_pass "B3 unlock restores the sharp scene (lock-status false, capture reproduces the good frame)"
else
    ledger_fail "B3" "see failures above"
fi

# --- B4: a second lock re-snapshots ------------------------------------------
rm -f "$LOCK2_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LOCK_LOG="$LOCK2_LOG" \
    SEVYN_LOCK_UNLOCK_TRIGGER="$UNLOCK2_TRIGGER" \
    "$WORK/sevyn-test-client-lock" --lock >"$WORK/lock2.stdout" 2>&1 &
echo $! >"$WORK/lock2.pid"
LOCK2_PID="$(cat "$WORK/lock2.pid")"
wait_for "$LOCK2_LOG" "LOCK LOCKED" "second lock client LOCKED"
wait_for "$LOCK2_LOG" "LOCK READY width=1280 height=800" "second lock surface READY"
# The second engagement must snapshot again: two BLUR SNAPSHOT
# lines total (one per engagement), not one stale buffer.
B4_DEADLINE=$((SECONDS + TIMEOUT))
while [ "$(count_grep "$COMPOSITOR_LOG" "BLUR SNAPSHOT")" -lt 2 ] && [ "$SECONDS" -lt "$B4_DEADLINE" ]; do sleep 0.2; done
sleep 1
B4_OK=1
[ "$(count_grep "$COMPOSITOR_LOG" "BLUR SNAPSHOT")" = 2 ] \
    || { B4_OK=0; echo "blur-check: B4: snapshot count is $(count_grep "$COMPOSITOR_LOG" "BLUR SNAPSHOT"), want 2" >&2; }
[ "$(count_grep "$COMPOSITOR_LOG" "BLUR BACKDROP")" = 2 ] \
    || { B4_OK=0; echo "blur-check: B4: backdrop count is $(count_grep "$COMPOSITOR_LOG" "BLUR BACKDROP"), want 2" >&2; }
B4_STATUS="$(lock_status)" || B4_STATUS=""
echo "$B4_STATUS" | grep -q '"locked":true' \
    || { B4_OK=0; echo "blur-check: B4: lock-status not locked:true on the second lock: $B4_STATUS" >&2; }
if [ "$B4_OK" = 1 ]; then
    ledger_pass "B4 second lock re-snapshots (fresh snapshot per engagement, backdrop in the scene again)"
else
    ledger_fail "B4" "see failures above"
fi

# Unlock the second lock and prove the sharp scene once more.
touch "$UNLOCK2_TRIGGER"
wait_pid_exit "$LOCK2_PID" "lock client 2"
wait "$LOCK2_PID" 2>/dev/null
LOCK2_STATUS=$?
[ "$LOCK2_STATUS" -eq 0 ] || fail "lock client 2 exited with status $LOCK2_STATUS, not 0"
B4B_REPLY="$(capture)" || B4B_REPLY=""
HASH_B4B="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
if echo "$B4B_REPLY" | grep -q '"ok":true' && [ "$HASH_B4B" = "$HASH_GOOD" ]; then
    ledger_pass "B4b sharp scene restored after the second unlock"
else
    ledger_fail "B4b" "reply=$B4B_REPLY hash=$HASH_B4B (was $HASH_GOOD)"
fi

# --- Clean shutdown, no orphans ---------------------------------------------
kill -TERM "$COMPOSITOR_PID"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$COMPOSITOR_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$COMPOSITOR_PID" 2>/dev/null && fail "compositor did not exit on SIGTERM"
wait "$COMPOSITOR_PID" 2>/dev/null
COMPOSITOR_STATUS=$?
[ "$COMPOSITOR_STATUS" -eq 0 ] || fail "compositor exited with status $COMPOSITOR_STATUS, not 0"
# The shutdown marker is the assertion (same as session-lock-check.sh):
# stderr is NOT asserted — headless Mesa prints Zink/EGL warnings
# (`MESA: error: ZINK: vkCreateInstance failed`) on this stack that
# have nothing to do with the compositor, and grepping stderr for
# ERROR fails on that environment noise.
grep -q "SEVYN SHUTDOWN clean" "$COMPOSITOR_LOG" || fail "missing SHUTDOWN clean marker"
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    fail "test client processes remain after compositor shutdown"
fi
ledger_pass "shutdown (clean exit on SIGTERM, SHUTDOWN clean, no orphans)"

# --- Tally ------------------------------------------------------------------
echo "blur-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "blur-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "blur-check: PASS — lock-screen blur proven (no blur before the lock, snapshot + backdrop once per engagement, lock surface still presents, sharp scene restored on unlock, second lock re-snapshots)"
