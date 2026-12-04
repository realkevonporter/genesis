#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# capture-check.sh — the screen-capture (`capture` op) check.
#
# Boots the nested compositor under a headless parent compositor and
# proves the bridge `capture` op with a real Wayland client:
#
#   C1. capture writes a valid PNG with the compositor's ACTUAL pixels
#       (the test client's known solid colours at known positions:
#       subsurface A red at (100,100), B blue at (600,100), the empty
#       desktop's clear colour at (1000,700); D1(a): the frame title
#       bar's icon at (13,11) and the rendered title text in the
#       strip x 41..200);
#   C2. a second capture overwrites the same single file (identical
#       bytes for an unchanged scene; different bytes once the scene
#       changes — the client is closed and the window is gone — and
#       still exactly one file: no history, S4);
#   C3. a sensitive layer stand-in (namespace `sevyn-lock`, the lock
#       screen's shape) visible → the capture is refused with
#       "refused: sensitive surface", never the sensitive pixels, and
#       the last good frame is untouched;
#   C4. a sensitive toplevel stand-in (app_id `sevyn.lock`, title
#       "Lock Screen") → the same refusal, never its pixels;
#   C5. malformed capture requests (bad JSON, wrong version, unknown
#       op, relative output path) leave the compositor alive and the
#       last good frame untouched;
#   C6. the open menu renders above the client window (M2: surface,
#       label text, separator rule, stacking over subsurface A) and
#       closing it restores the C1 scene byte-for-byte.
#   C7. the macOS window look (item 5): the radius-10 corners render
#       (corner pixels are desktop, never frame fill; a pixel just
#       inside the arc is fill) and the drop shadow darkens the
#       desktop just outside the frame and fades back to clear
#       before its edge.
#   C8. menu input + dispatch (M3): a pointer click on a row picks
#       it (`menu-picked` with the right item), keyboard Down/Return
#       picks it, a click outside the menu and Esc dismiss it
#       (`menu-dismissed`, no pick), and hovering a submenu row
#       opens the submenu (300 ms), which renders above the window.
#       The shell drives the pointer + keys with xdotool; the
#       holder asserts the bridge events.
#
# The PNG is decoded with a stdlib-only Python decoder (zlib +
# struct, all five PNG filter types) — no Pillow, no pngcheck — and
# the assertions are on IHDR dimensions and actual pixel values, not
# on file existence.
#
# What this check does NOT prove: the DRM path's pixels (no DRM
# device in CI — the DRM capture is wired through the same op and
# the same shared implementation, and its pixels are proven
# downstream by the QMP screendump oracle in the SevynOS m13 check),
# and the default output path `/data/screen/latest.png` (the CI user
# cannot write `/data` — the path override exercises the same write /
# overwrite / refusal logic, and the default path is proven on-device
# at the GF65 gate).
#
# The parent stack is the same as nested-check.sh: Xvfb -> headless
# Weston (x11 backend) -> nested compositor. C8 drives the pointer
# + keys with xdotool, so xdotool is required: the nested compositor
# window is a Wayland surface inside Weston's single X window, so
# xdotool coordinates are X coordinates — Weston's title bar over
# the compositor content shifts Y by 30px (measured 2026-12-04:
# the Open/Save boundary, compositor y=132, is X y=162; the menu's
# left edge, compositor x=100, is X x=100 — no X shift). The C8
# shell section converts every compositor point with that +30 Y
# offset and aims at row centres, so a pixel or two of drift in the
# decoration still lands in the right row.
#
# Usage:
#   compositor/tests/capture-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 97)
#   CAPTURE_TIMEOUT       seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-97}"
TIMEOUT="${CAPTURE_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-capture-check.XXXXXX)"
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
# The --layer client hard-codes its own log path (see test-client.c).
LAYER_HARDCODED_LOG="/tmp/sevyn-layer-client.log"
LOCK_CLIENT_LOG="/tmp/sevyn-lock-client.log"
# The C6 menu holder's log (defined here so fail() can print it even
# when an earlier case aborts before C6 runs).
MENU_HOLDER_LOG="$WORK/menu-holder.log"
# The C8 menu-input holder's log (same reason).
MENU_INPUT_HOLDER_LOG="$WORK/menu-input-holder.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "capture-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "capture-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "capture-check: FAIL: $*" >&2
    echo "capture-check: --- compositor.log ---" >&2
    cat "$COMPOSITOR_LOG" >&2 || true
    echo "capture-check: --- compositor.err ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 || true
    echo "capture-check: --- weston.log ---" >&2
    tail -20 "$WESTON_LOG" >&2 || true
    echo "capture-check: --- client log ---" >&2
    cat "$CLIENT_HARDCODED_LOG" >&2 || true
    echo "capture-check: --- layer client log ---" >&2
    cat "$LAYER_HARDCODED_LOG" >&2 || true
    echo "capture-check: --- lock client log ---" >&2
    cat "$LOCK_CLIENT_LOG" >&2 || true
    echo "capture-check: --- menu holder log ---" >&2
    cat "$MENU_HOLDER_LOG" >&2 || true
    echo "capture-check: --- menu input holder log ---" >&2
    cat "$MENU_INPUT_HOLDER_LOG" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid "$WORK"/client.pid "$WORK"/layer-client.pid "$WORK"/lock-client.pid "$WORK"/menu-holder.pid "$WORK"/menu-input-holder.pid; do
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

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v xdotool >/dev/null || fail "xdotool not found (C8 drives the pointer + keys with it)"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v sha256sum >/dev/null || fail "sha256sum not found"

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
    python3 "$WORK/bridge.py" "$RUNTIME_DIR/sevyn-compositor.sock" "$1"
}

capture() {
    bridge "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}"
}

# --- PNG decoder ------------------------------------------------------------
# pngcheck.py <path> info | pixel <x> <y> | pixel-near <x> <y> r g b tol \
#     | count-diff <x0> <y0> <x1> <y1> r g b tol
# Stdlib only (zlib + struct): parses IHDR, concatenates IDAT,
# decompresses, and undoes all five PNG filter types. Asserts bit
# depth 8, colour type 6 (RGBA), non-interlaced — the shape the
# compositor's `png`-crate encoder writes. `count-diff` counts the
# pixels in the half-open rect [x0,x1) x [y0,y1) that differ from the
# given RGB by more than `tol` in any channel (title-text proof:
# rendered glyphs differ from the frame fill).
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
    if cmd == "count-diff":
        x0, y0, x1, y1 = (int(v) for v in sys.argv[3:7])
        want_r, want_g, want_b, tol = (int(v) for v in sys.argv[7:11])
        if not (0 <= x0 < x1 <= width and 0 <= y0 < y1 <= height):
            print(
                f"rect ({x0},{y0})-({x1},{y1}) outside {width}x{height}",
                file=sys.stderr,
            )
            return 1
        count = 0
        for y in range(y0, y1):
            for x in range(x0, x1):
                off = (y * width + x) * 4
                r, g, b = pixels[off:off + 3]
                if max(abs(r - want_r), abs(g - want_g), abs(b - want_b)) > tol:
                    count += 1
        print(count)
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

# --- Build the test client -----------------------------------------------
# Same lookup as nested-check.sh: xdg-shell + presentation-time from
# the installed wayland-protocols package, else the vendored crate
# copy.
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

# The layer client (a second binary: the layer mode is compiled in
# only with -DHAVE_WLR_LAYER_SHELL). The wlr-layer-shell protocol
# ships in the wayland-protocols-wlr crate.
LAYER_SHELL_XML="/usr/share/wayland-protocols/unstable/wlr-layer-shell-unstable-v1.xml"
if [ ! -f "$LAYER_SHELL_XML" ]; then
    LAYER_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-wlr-*/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$LAYER_SHELL_XML" ] && [ -f "$LAYER_SHELL_XML" ] || fail "wlr-layer-shell-unstable-v1.xml not found"
wayland-scanner client-header "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner layer-shell client-header failed"
wayland-scanner private-code "$LAYER_SHELL_XML" "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    || fail "wayland-scanner layer-shell private-code failed"
gcc -DHAVE_WLR_LAYER_SHELL -o "$WORK/sevyn-test-client-layer" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" "$WORK/presentation-time-protocol.c" \
    "$WORK/wlr-layer-shell-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "layer test client build failed"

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

# --- Test icon (D1(a)) ------------------------------------------------------
# A 20x20 PNG for the harness app id `m1.test`: magenta field, white
# centre cross. The compositor reads it through SEVYN_ICON_DIR (the
# test seam) — the same `title/<app-id>.png` layout as the image.
ICON_DIR="$WORK/icons"
mkdir -p "$ICON_DIR/title"
python3 - "$ICON_DIR/title/m1.test.png" <<'PYEOF'
import struct
import sys
import zlib


def chunk(ctype, payload):
    return struct.pack(">I", len(payload)) + ctype + payload + struct.pack(
        ">I", zlib.crc32(ctype + payload) & 0xFFFFFFFF
    )


out, size = sys.argv[1], 20
raw = b""
for y in range(size):
    row = b"\x00"
    for x in range(size):
        cross = x in (9, 10) or y in (9, 10)
        row += b"\xff\xff\xff\xff" if cross else b"\xff\x00\xff\xff"
    raw += row
png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(raw, 9))
png += chunk(b"IEND", b"")
with open(out, "wb") as f:
    f.write(png)
PYEOF
[ -s "$ICON_DIR/title/m1.test.png" ] || fail "test icon not generated"

# --- The nested compositor -------------------------------------------------
SEVYN_ICON_DIR="$ICON_DIR" WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 \
    >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
echo $! >"$WORK/compositor.pid"
COMPOSITOR_PID="$(cat "$WORK/compositor.pid")"
wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=sevyn-nested-test" "compositor READY"
wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"

# --- The client -------------------------------------------------------------
# The M1 window (800x300 at the cascade origin (1,41)): subsurface A
# (left half) is solid 0xFF402020, B (right half) solid 0xFF202040.
rm -f "$CLIENT_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-test-client" >"$CLIENT_LOG" 2>&1 &
echo $! >"$WORK/client.pid"
wait_for "$CLIENT_HARDCODED_LOG" "M1CLIENT READY" "client READY"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE COMMITTED id=1 size=800x300" "surface committed"
sleep 0.5

# --- C1: capture writes a valid PNG with the actual pixels -----------------
C1_REPLY="$(capture)" || C1_REPLY=""
echo "$C1_REPLY" | grep -q '"ok":true' || ledger_fail "C1" "capture reply not ok: $C1_REPLY"
if [ -f "$CAPTURE_PNG" ]; then
    C1_INFO="$(pngcheck "$CAPTURE_PNG" info)" || C1_INFO=""
    if [ "$C1_INFO" = "1280 800" ]; then
        C1_PIXELS_OK=1
        pngcheck "$CAPTURE_PNG" pixel-near 100 100 64 32 32 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: subsurface A pixel wrong" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near 600 100 32 32 64 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: subsurface B pixel wrong" >&2; }
        # The empty desktop's clear colour (0.05, 0.05, 0.08) is
        # (13, 13, 20) after 8-bit quantisation; ±2 covers rounding.
        pngcheck "$CAPTURE_PNG" pixel-near 1000 700 13 13 20 2 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: background pixel wrong" >&2; }
        # D1(a): the frame title bar draws the icon + title. The
        # frame sits at (0,0) (client at the cascade origin (1,41)):
        # icon 20x20 at (13,11), title 16-bold from x=41. Icon
        # corners magenta, centre white; the fill just left of the
        # icon is the neutral frame colour (31,41,55).
        pngcheck "$CAPTURE_PNG" pixel-near 13 11 255 0 255 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: icon corner pixel wrong" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near 23 21 255 255 255 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: icon centre pixel wrong" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near 32 30 255 0 255 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: icon corner pixel wrong" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near 12 20 31 41 55 0 \
            || { C1_PIXELS_OK=0; echo "capture-check: C1: frame fill left of icon wrong" >&2; }
        # Title text, pixel-proved (not just a log marker): pixels in
        # the title strip that differ from the frame fill —
        # "sevyn-m1-test" in 16-bold leaves hundreds.
        TITLE_COUNT="$(pngcheck "$CAPTURE_PNG" count-diff 41 8 200 32 31 41 55 2)" || TITLE_COUNT=""
        if [ -n "$TITLE_COUNT" ] && [ "$TITLE_COUNT" -ge 50 ]; then
            echo "capture-check: C1: title text rendered ($TITLE_COUNT pixels differ in the title strip)" >&2
        else
            C1_PIXELS_OK=0; echo "capture-check: C1: title text missing (only ${TITLE_COUNT:-?} pixels differ in the title strip)" >&2
        fi
        if [ "$C1_PIXELS_OK" = 1 ] && grep -q "CAPTURE OK width=1280 height=800 path=$CAPTURE_PNG" "$COMPOSITOR_LOG"; then
            ledger_pass "C1 valid PNG with actual pixels (A red, B blue, desktop clear colour, frame icon + title)"
        else
            ledger_fail "C1" "pixel values or CAPTURE OK marker wrong"
        fi
    else
        ledger_fail "C1" "PNG info wrong (want '1280 800', got '$C1_INFO')"
    fi
else
    ledger_fail "C1" "no PNG written at $CAPTURE_PNG"
fi
HASH_C1="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"

# --- C7: macOS window look — radius-10 corners + drop shadow (item 5) ----
# The frame sits at (0,0), 802x342, neutral fill (31,41,55) over the
# desktop clear colour (13,13,20). The corner pixels are (shadowed)
# desktop, never frame fill — a square corner would read as fill
# here — while a pixel just inside the arc is fill. The shadow
# darkens the desktop just outside the frame (right and bottom
# strips differ from clear) and fades back to clear before its edge.
C7_OK=1
C7_CORNER="$(pngcheck "$CAPTURE_PNG" count-diff 0 0 2 2 31 41 55 2)" || C7_CORNER=""
if [ "$C7_CORNER" = "4" ]; then
    echo "capture-check: C7: corner pixels are desktop, not frame fill (radius renders)" >&2
else
    C7_OK=0; echo "capture-check: C7: corner pixels wrong (count-diff=$C7_CORNER, want 4)" >&2
fi
pngcheck "$CAPTURE_PNG" pixel-near 9 9 31 41 55 0 \
    || { C7_OK=0; echo "capture-check: C7: inside-arc pixel not frame fill" >&2; }
C7_SHADOW_R="$(pngcheck "$CAPTURE_PNG" count-diff 803 100 810 300 13 13 20 2)" || C7_SHADOW_R=""
if [ -n "$C7_SHADOW_R" ] && [ "$C7_SHADOW_R" -ge 100 ]; then
    echo "capture-check: C7: shadow darkens the desktop right of the frame ($C7_SHADOW_R pixels differ)" >&2
else
    C7_OK=0; echo "capture-check: C7: no shadow right of the frame (count-diff=$C7_SHADOW_R, want >= 100)" >&2
fi
C7_SHADOW_B="$(pngcheck "$CAPTURE_PNG" count-diff 100 343 700 350 13 13 20 2)" || C7_SHADOW_B=""
if [ -n "$C7_SHADOW_B" ] && [ "$C7_SHADOW_B" -ge 100 ]; then
    echo "capture-check: C7: shadow darkens the desktop below the frame ($C7_SHADOW_B pixels differ)" >&2
else
    C7_OK=0; echo "capture-check: C7: no shadow below the frame (count-diff=$C7_SHADOW_B, want >= 100)" >&2
fi
pngcheck "$CAPTURE_PNG" pixel-near 828 200 13 13 20 2 \
    || { C7_OK=0; echo "capture-check: C7: shadow did not fade by (828,200)" >&2; }
if [ "$C7_OK" = 1 ]; then
    ledger_pass "C7 macOS window look (radius-10 corners render, drop shadow with falloff)"
else
    ledger_fail "C7" "see failures above"
fi

# --- C6: the open menu renders above the client window (M2) ---------------
# The holder opens one bridge connection, registers the "file" menu
# (Open / Save / separator / Quit) and opens it at (100,100) — over
# the M1 client's subsurface A (red) — holds it 15 s, then closes it.
# The menu is 220x101, so it covers (100,100)-(320,201). The menu
# surface at (110,105) proves the render AND the stacking (above the
# window: red underneath would show if the menu were below it); the
# label text, the separator rule, and the window red just left of the
# menu pin the rest. After the close, the window red is back where
# the menu was, and the scene is byte-identical to C1 (the menu left
# no residue). Runs while the M1 client is alive, between C1 and C2
# (C2's repeat-capture assertion then re-proves the restored scene).
cat >"$WORK/menu-holder.py" <<'PYEOF'
import json
import os
import socket
import sys
import time

sock_path = sys.argv[1]
# The session is runtime:<pid> (SO_PEERCRED, see runtime_bridge.rs),
# so the holder computes its own — the menu is owned by this session.
session = f"runtime:{os.getpid()}"
menu = {
    "id": "file",
    "title": "File",
    "items": [
        {"id": "open", "label": "Open"},
        {"id": "save", "label": "Save"},
        {"separator": True},
        {"id": "quit", "label": "Quit"},
    ],
}


def send(sock, payload):
    sock.sendall((json.dumps(payload) + "\n").encode())
    buf = b""
    while b"\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise RuntimeError("EOF (no reply)")
        buf += chunk
    reply = json.loads(buf.decode().strip())
    print(f"reply: {reply}", flush=True)
    if not reply.get("ok"):
        raise RuntimeError(f"bridge op failed: {reply}")
    return reply


sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(10)
sock.connect(sock_path)
send(sock, {"v": 1, "op": "menu-set", "session": session, "menu": menu})
send(sock, {"v": 1, "op": "menu-open", "session": session, "menu": "file", "x": 100, "y": 100})
print("MENU OPEN", flush=True)
time.sleep(15)
send(sock, {"v": 1, "op": "menu-close", "session": session})
print("MENU CLOSED", flush=True)
sock.close()
PYEOF
python3 "$WORK/menu-holder.py" "$RUNTIME_DIR/sevyn-compositor.sock" >"$MENU_HOLDER_LOG" 2>&1 &
echo $! >"$WORK/menu-holder.pid"
wait_for "$MENU_HOLDER_LOG" "MENU OPEN" "menu open"
sleep 0.5
C6_REPLY="$(capture)" || C6_REPLY=""
C6_OK=1
echo "$C6_REPLY" | grep -q '"ok":true' || { C6_OK=0; echo "capture-check: C6: capture reply not ok: $C6_REPLY" >&2; }
if [ -f "$CAPTURE_PNG" ]; then
    # The menu surface (RGB #1F2937) at (110,105) — inside the menu,
    # left of the "Open" label, over subsurface A's red: the menu is
    # above the window.
    pngcheck "$CAPTURE_PNG" pixel-near 110 105 31 41 55 0 \
        || { C6_OK=0; echo "capture-check: C6: menu surface pixel wrong" >&2; }
    # The window red just left of the menu — the window is still
    # there underneath.
    pngcheck "$CAPTURE_PNG" pixel-near 90 105 64 32 32 0 \
        || { C6_OK=0; echo "capture-check: C6: window red left of menu wrong" >&2; }
    # The "Open" label, pixel-proved: glyphs in the first row's
    # label area that differ from the surface fill.
    MENU_LABEL_COUNT="$(pngcheck "$CAPTURE_PNG" count-diff 114 104 180 132 31 41 55 2)" || MENU_LABEL_COUNT=""
    if [ -n "$MENU_LABEL_COUNT" ] && [ "$MENU_LABEL_COUNT" -ge 20 ]; then
        echo "capture-check: C6: menu label rendered ($MENU_LABEL_COUNT pixels differ in the label area)" >&2
    else
        C6_OK=0; echo "capture-check: C6: menu label missing (only ${MENU_LABEL_COUNT:-?} pixels differ in the label area)" >&2
    fi
    # The separator rule (RGB #4B5563) at its row's center (the
    # separator starts at menu y 160, the rule at y 164).
    pngcheck "$CAPTURE_PNG" pixel-near 150 164 75 85 99 0 \
        || { C6_OK=0; echo "capture-check: C6: separator rule pixel wrong" >&2; }
else
    C6_OK=0; echo "capture-check: C6: no PNG written at $CAPTURE_PNG" >&2
fi
if [ "$C6_OK" = 1 ]; then
    ledger_pass "C6 menu renders above the window (surface, label, separator, stacking)"
else
    ledger_fail "C6" "see failures above"
fi
# Wait for the holder to close the menu and exit, then capture the
# restored scene: the window red is back where the menu was, and the
# scene is byte-identical to C1 (the menu left no residue).
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/menu-holder.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/menu-holder.pid")" 2>/dev/null && fail "menu holder did not exit"
wait_for "$MENU_HOLDER_LOG" "MENU CLOSED" "menu closed"
sleep 1
C6B_REPLY="$(capture)" || C6B_REPLY=""
HASH_C6B="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
C6B_OK=1
echo "$C6B_REPLY" | grep -q '"ok":true' || { C6B_OK=0; echo "capture-check: C6b: capture reply not ok: $C6B_REPLY" >&2; }
pngcheck "$CAPTURE_PNG" pixel-near 110 105 64 32 32 0 \
    || { C6B_OK=0; echo "capture-check: C6b: menu did not vanish (pixel not window red)" >&2; }
if [ "$HASH_C6B" = "$HASH_C1" ]; then
    echo "capture-check: C6b: scene restored byte-identical to C1" >&2
else
    C6B_OK=0; echo "capture-check: C6b: scene not restored (hash $HASH_C6B, was $HASH_C1)" >&2
fi
if [ "$C6B_OK" = 1 ]; then
    ledger_pass "C6b menu close restores the scene (window red back, bytes identical to C1)"
else
    ledger_fail "C6b" "see failures above"
fi

# --- C8: menu input + dispatch (M3) ----------------------------------------
# The holder opens the File menu (Open / Save / separator / Export▸
# (PDF,PNG) / Quit) at (100,100) once per case and asserts the bridge
# events; the shell drives the pointer + keys with xdotool. Runs
# while the M1 client is alive, after C6b (the scene is restored)
# and before C2 (which re-proves the restored scene).
#
# The holder's reader thread is what makes this work: the bridge
# sends unsolicited events (`menu-picked`, `menu-dismissed`,
# `focus-changed`) on the same socket as the op replies, and an
# event line can arrive between a request and its reply — a naive
# one-line-per-request reader would mistake the event for the
# reply (seen live 2026-12-04: a `focus-changed` event answered a
# `menu-open`). So the reader buffers every line; `send()` matches
# replies by `op`, `wait_event()` matches events by kind + item.
cat >"$WORK/menu-input-holder.py" <<'PYEOF'
import json
import os
import queue
import socket
import sys
import threading
import time

sock_path = sys.argv[1]
# The session is runtime:<pid> (SO_PEERCRED, see runtime_bridge.rs),
# so the holder computes its own — the menu is owned by this session.
session = f"runtime:{os.getpid()}"
# File = Open / Save / separator / Export▸(PDF,PNG) / Quit, opened
# at (100,100): 220x129, rows Open 104..132, Save 132..160,
# separator 160..169, Export 169..197, Quit 197..225; the submenu
# is (320,169)-(540,233). The same geometry the unit tests pin.
menu = {
    "id": "file",
    "title": "File",
    "items": [
        {"id": "open", "label": "Open"},
        {"id": "save", "label": "Save"},
        {"separator": True},
        {"id": "export", "label": "Export", "submenu": [
            {"id": "pdf", "label": "PDF"},
            {"id": "png", "label": "PNG"},
        ]},
        {"id": "quit", "label": "Quit"},
    ],
}

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
# No timeout on this socket: the reader thread below blocks in
# `recv` indefinitely, and a timeout would kill it — `recv` raises
# `TimeoutError` (an `OSError`) after 10 s idle, the `except
# OSError: break` would end the reader, and every later reply
# (e.g. the `menu-close` after C8e's 15 s hold) would never arrive.
# The main thread still bounds each `send()` through the queue in
# `pump()` instead. (Seen live 2026-12-04: the reader died at 10 s
# idle and the C8e `menu-close` never got its reply.)
sock.settimeout(None)
sock.connect(sock_path)
lines = queue.Queue()


def reader():
    buf = b""
    while True:
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            # Defensive: a timeout is "no data yet", not a dead
            # socket — keep reading (see the `settimeout(None)`
            # note above; this only fires if a timeout is set).
            continue
        except OSError:
            break
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            lines.put(line.decode())


threading.Thread(target=reader, daemon=True).start()
replies = {}
events = []


def pump(timeout=0.5):
    end = time.time() + timeout
    while True:
        try:
            line = lines.get(timeout=max(0, end - time.time()))
        except queue.Empty:
            return
        msg = json.loads(line)
        if "event" in msg:
            events.append(msg)
        elif "op" in msg:
            replies[msg["op"]] = msg


def send(payload, timeout=5):
    replies.pop(payload["op"], None)
    sock.sendall((json.dumps(payload) + "\n").encode())
    end = time.time() + timeout
    while time.time() < end:
        pump(timeout=0.5)
        if payload["op"] in replies:
            reply = replies.pop(payload["op"])
            if not reply.get("ok"):
                raise RuntimeError(f"bridge op failed: {reply}")
            return reply
    raise RuntimeError(f"no reply for {payload['op']}")


def open_menu():
    send({"v": 1, "op": "menu-open", "session": session, "menu": "file", "x": 100, "y": 100})


def wait_event(kind, item=None, timeout=10):
    end = time.time() + timeout
    while time.time() < end:
        pump(timeout=0.5)
        for event in list(events):
            if event.get("event") == kind and (item is None or event.get("item") == item):
                events.remove(event)
                return event
    return None


def fail(detail):
    print(f"C8 FAIL {detail}", flush=True)
    sys.exit(1)


send({"v": 1, "op": "menu-set", "session": session, "menu": menu})

# C8a: pointer pick — the shell clicks the Save row; the holder
# expects menu-picked item save.
open_menu()
events.clear()
print("C8A READY", flush=True)
if wait_event("menu-picked", "save") is None:
    fail("C8a: no menu-picked save after the pointer click")
print("C8A PICKED save", flush=True)

# C8b: keyboard pick — the shell sends Down Down Return; no hover
# is set, so Down highlights Open, Down highlights Save, Return
# picks it. (The pointer is still over the Save row from C8a, but
# it did not move, so no motion re-set the hover.)
open_menu()
events.clear()
print("C8B READY", flush=True)
if wait_event("menu-picked", "save") is None:
    fail("C8b: no menu-picked save after Down Down Return")
print("C8B PICKED save", flush=True)

# C8c: click-away — the shell clicks empty desktop; the holder
# expects menu-dismissed and no pick at all.
open_menu()
events.clear()
print("C8C READY", flush=True)
if wait_event("menu-dismissed") is None:
    fail("C8c: no menu-dismissed after the click-away")
if any(e.get("event") == "menu-picked" for e in events):
    fail("C8c: a pick fired on the click-away")
print("C8C DISMISSED", flush=True)

# C8d: Esc — the shell sends Escape; same expectation as C8c.
open_menu()
events.clear()
print("C8D READY", flush=True)
if wait_event("menu-dismissed") is None:
    fail("C8d: no menu-dismissed after Escape")
if any(e.get("event") == "menu-picked" for e in events):
    fail("C8d: a pick fired on Escape")
print("C8D DISMISSED", flush=True)

# C8e: submenu hover-open — the shell moves the pointer onto the
# Export row and leaves it there; the 300 ms hover opens the
# submenu, and the holder holds it open for the shell's capture.
open_menu()
events.clear()
print("C8E READY", flush=True)
time.sleep(1.5)
print("SUBMENU OPEN", flush=True)
time.sleep(15)
send({"v": 1, "op": "menu-close", "session": session})
print("MENU CLOSED", flush=True)
sock.close()
print("C8 DONE", flush=True)
PYEOF
python3 "$WORK/menu-input-holder.py" "$RUNTIME_DIR/sevyn-compositor.sock" >"$MENU_INPUT_HOLDER_LOG" 2>&1 &
echo $! >"$WORK/menu-input-holder.pid"
# X coordinates are compositor coordinates + 30px in Y (Weston's
# title bar — see the header); every click aims at a row centre.
# C8a: pointer pick — click the Save row centre, compositor
# (200,146) = X (200,176): Open is 104..132, Save 132..160.
wait_for "$MENU_INPUT_HOLDER_LOG" "C8A READY" "C8a menu open"
xdotool mousemove 200 176 click 1
wait_for "$MENU_INPUT_HOLDER_LOG" "C8A PICKED save" "C8a pointer pick"
# C8b: keyboard pick — Down Down Return picks Save. The C8a click
# left X focus on the compositor window, so the keys reach it.
wait_for "$MENU_INPUT_HOLDER_LOG" "C8B READY" "C8b menu open"
xdotool key Down Down Return
wait_for "$MENU_INPUT_HOLDER_LOG" "C8B PICKED save" "C8b keyboard pick"
# C8c: click-away — compositor (600,600) = X (600,630), empty
# desktop below the 800x300 client window: dismiss, no pick.
wait_for "$MENU_INPUT_HOLDER_LOG" "C8C READY" "C8c menu open"
xdotool mousemove 600 630 click 1
wait_for "$MENU_INPUT_HOLDER_LOG" "C8C DISMISSED" "C8c click-away dismiss"
# C8d: Esc dismisses, no pick.
wait_for "$MENU_INPUT_HOLDER_LOG" "C8D READY" "C8d menu open"
xdotool key Escape
wait_for "$MENU_INPUT_HOLDER_LOG" "C8D DISMISSED" "C8d Esc dismiss"
# C8e: submenu hover-open — move onto the Export row centre,
# compositor (300,183) = X (300,213), and hold it: the submenu
# (320,169)-(540,233) renders above the window, over subsurface
# A's red at (330,175).
wait_for "$MENU_INPUT_HOLDER_LOG" "C8E READY" "C8e menu open"
xdotool mousemove 300 213
wait_for "$MENU_INPUT_HOLDER_LOG" "SUBMENU OPEN" "C8e submenu open"
C8_REPLY="$(capture)" || C8_REPLY=""
C8_OK=1
echo "$C8_REPLY" | grep -q '"ok":true' || { C8_OK=0; echo "capture-check: C8e: capture reply not ok: $C8_REPLY" >&2; }
if [ -f "$CAPTURE_PNG" ]; then
    # The submenu surface (RGB #1F2937) at (330,175) — inside the
    # submenu's first row, left of the "PDF" label, over
    # subsurface A's red: the submenu renders AND stacks above
    # the window.
    pngcheck "$CAPTURE_PNG" pixel-near 330 175 31 41 55 0 \
        || { C8_OK=0; echo "capture-check: C8e: submenu surface pixel wrong" >&2; }
else
    C8_OK=0; echo "capture-check: C8e: no PNG written at $CAPTURE_PNG" >&2
fi
# The holder closes the menu and exits; its exit code + verdict
# lines decide C8a–C8d (a missing line means that case's event
# never arrived — the holder fails the case itself after 10 s).
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/menu-input-holder.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/menu-input-holder.pid")" 2>/dev/null && fail "menu input holder did not exit"
wait "$(cat "$WORK/menu-input-holder.pid")"
HOLDER_STATUS=$?
[ "$HOLDER_STATUS" -eq 0 ] || { C8_OK=0; echo "capture-check: C8: holder exited $HOLDER_STATUS" >&2; }
grep -q "C8 DONE" "$MENU_INPUT_HOLDER_LOG" || { C8_OK=0; echo "capture-check: C8: holder did not finish" >&2; }
if [ "$C8_OK" = 1 ]; then
    ledger_pass "C8 menu input + dispatch (pointer pick, keyboard pick, click-away + Esc dismiss, submenu hover-open + render)"
else
    ledger_fail "C8" "see failures above"
fi

# --- C2: a second capture overwrites the same single file ------------------
if [ -n "$HASH_C1" ]; then
    C2_REPLY="$(capture)" || C2_REPLY=""
    HASH_C2="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
    if echo "$C2_REPLY" | grep -q '"ok":true' && [ "$HASH_C2" = "$HASH_C1" ] \
        && [ "$(find "$CAPTURE_DIR" -type f | wc -l)" = 1 ]; then
        ledger_pass "C2 repeat capture overwrites one file (identical bytes, still one file)"
    else
        ledger_fail "C2" "repeat capture reply=$C2_REPLY hash changed or file count wrong"
    fi
else
    ledger_fail "C2" "skipped (C1 produced no PNG)"
fi

# Close the M1 client via the bridge, then capture the changed scene:
# the bytes must change (the window is gone) and there must still be
# exactly one file.
SESSION="$(grep -o "SESSION ASSOCIATED session=[^ ]*" "$COMPOSITOR_LOG" | head -1 | cut -d= -f2)"
if [ -n "$SESSION" ]; then
    CLOSE_REPLY="$(bridge "{\"v\": 1, \"op\": \"close\", \"session\": \"$SESSION\"}")" || CLOSE_REPLY=""
    echo "$CLOSE_REPLY" | grep -q '"ok":true' || fail "bridge close failed: $CLOSE_REPLY"
    deadline=$((SECONDS + TIMEOUT))
    while kill -0 "$(cat "$WORK/client.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
        sleep 0.2
    done
    kill -0 "$(cat "$WORK/client.pid")" 2>/dev/null && fail "client did not exit after bridge close"
    sleep 0.5
    C2B_REPLY="$(capture)" || C2B_REPLY=""
    HASH_C2B="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
    if echo "$C2B_REPLY" | grep -q '"ok":true' && [ -n "$HASH_C2B" ] && [ "$HASH_C2B" != "$HASH_C1" ] \
        && [ "$(find "$CAPTURE_DIR" -type f | wc -l)" = 1 ] \
        && pngcheck "$CAPTURE_PNG" pixel-near 100 100 13 13 20 2; then
        ledger_pass "C2b scene change rewrites the one file (bytes change, window gone, still one file)"
    else
        ledger_fail "C2b" "post-close capture reply=$C2B_REPLY hash=$HASH_C2B (was $HASH_C1)"
    fi
else
    ledger_fail "C2b" "skipped (no session id in the compositor log)"
fi
HASH_GOOD="$HASH_C2B"

# --- C3: sensitive layer stand-in → refused, never its pixels --------------
rm -f "$LAYER_HARDCODED_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_LAYER_NAMESPACE=sevyn-lock \
    "$WORK/sevyn-test-client-layer" --layer >"$WORK/layer-client.log" 2>&1 &
echo $! >"$WORK/layer-client.pid"
wait_for "$LAYER_HARDCODED_LOG" "LAYER CONFIGURE width=1280 height=800" "layer client configured fullscreen"
wait_for "$COMPOSITOR_LOG" "SEVYN LAYER SURFACE namespace=sevyn-lock layer=Background mapped=true" "sensitive layer mapped"
C3_REPLY="$(capture)" || C3_REPLY=""
HASH_C3="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
if echo "$C3_REPLY" | grep -q '"ok":false' \
    && echo "$C3_REPLY" | grep -q 'refused: sensitive surface' \
    && [ "$HASH_C3" = "$HASH_GOOD" ] \
    && grep -q "CAPTURE REFUSED reason=sensitive-surface detail=layer namespace=sevyn-lock" "$COMPOSITOR_LOG"; then
    ledger_pass "C3 sensitive layer refused (no pixels, last good frame untouched)"
else
    ledger_fail "C3" "reply=$C3_REPLY hash=$HASH_C3 (was $HASH_GOOD)"
fi
# The layer client must be gone before C4, or its refusal would mask
# the toplevel's.
kill "$(cat "$WORK/layer-client.pid")" 2>/dev/null || true
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$(cat "$WORK/layer-client.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
done
kill -0 "$(cat "$WORK/layer-client.pid")" 2>/dev/null && fail "layer client did not exit"
wait_for "$COMPOSITOR_LOG" "SEVYN LAYER SURFACE DESTROYED namespace=sevyn-lock" "sensitive layer destroyed"

# --- C4: sensitive toplevel stand-in → refused, never its pixels -----------
rm -f "$LOCK_CLIENT_LOG"
WAYLAND_DISPLAY=sevyn-nested-test SEVYN_CLIENT_APP_ID=sevyn.lock \
    SEVYN_CLIENT_TITLE="Lock Screen" SEVYN_CLIENT_LOG="$LOCK_CLIENT_LOG" \
    "$WORK/sevyn-test-client" >"$WORK/lock-client.log" 2>&1 &
echo $! >"$WORK/lock-client.pid"
wait_for "$LOCK_CLIENT_LOG" "M1CLIENT READY" "lock client READY"
wait_for "$COMPOSITOR_LOG" "SEVYN SURFACE METADATA .* app_id=sevyn.lock title=Lock Screen" "lock surface metadata"
sleep 0.5
C4_REPLY="$(capture)" || C4_REPLY=""
HASH_C4="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
if echo "$C4_REPLY" | grep -q '"ok":false' \
    && echo "$C4_REPLY" | grep -q 'refused: sensitive surface' \
    && [ "$HASH_C4" = "$HASH_GOOD" ] \
    && grep -q "CAPTURE REFUSED reason=sensitive-surface detail=toplevel app_id=sevyn.lock title=Lock Screen" "$COMPOSITOR_LOG"; then
    ledger_pass "C4 sensitive toplevel refused (no pixels, last good frame untouched)"
else
    ledger_fail "C4" "reply=$C4_REPLY hash=$HASH_C4 (was $HASH_GOOD)"
fi
# Close the lock client again through the bridge (its session is the
# last ASSOCIATED line); the compositor must stay alive for C5.
LOCK_SESSION="$(grep -o "SESSION ASSOCIATED session=[^ ]*" "$COMPOSITOR_LOG" | tail -1 | cut -d= -f2)"
if [ -n "$LOCK_SESSION" ]; then
    CLOSE_REPLY="$(bridge "{\"v\": 1, \"op\": \"close\", \"session\": \"$LOCK_SESSION\"}")" || CLOSE_REPLY=""
    echo "$CLOSE_REPLY" | grep -q '"ok":true' || fail "bridge close of lock client failed: $CLOSE_REPLY"
    deadline=$((SECONDS + TIMEOUT))
    while kill -0 "$(cat "$WORK/lock-client.pid")" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do
        sleep 0.2
    done
    kill -0 "$(cat "$WORK/lock-client.pid")" 2>/dev/null && fail "lock client did not exit after bridge close"
fi

# --- C5: malformed requests leave the compositor alive ----------------------
C5_OK=1
C5_BAD_JSON="$(bridge 'this is not json')" || C5_BAD_JSON=""
echo "$C5_BAD_JSON" | grep -q '"ok":false' && echo "$C5_BAD_JSON" | grep -q 'malformed request' \
    || { C5_OK=0; echo "capture-check: C5: bad JSON reply wrong: $C5_BAD_JSON" >&2; }
C5_VERSION="$(bridge '{"v": 2, "op": "capture"}')" || C5_VERSION=""
echo "$C5_VERSION" | grep -q '"ok":false' && echo "$C5_VERSION" | grep -q 'unsupported protocol version' \
    || { C5_OK=0; echo "capture-check: C5: wrong-version reply wrong: $C5_VERSION" >&2; }
C5_UNKNOWN="$(bridge '{"v": 1, "op": "bogus"}')" || C5_UNKNOWN=""
echo "$C5_UNKNOWN" | grep -q '"ok":false' && echo "$C5_UNKNOWN" | grep -q 'unknown op' \
    || { C5_OK=0; echo "capture-check: C5: unknown-op reply wrong: $C5_UNKNOWN" >&2; }
C5_RELATIVE="$(bridge '{"v": 1, "op": "capture", "path": "relative/latest.png"}')" || C5_RELATIVE=""
echo "$C5_RELATIVE" | grep -q '"ok":false' && echo "$C5_RELATIVE" | grep -q 'malformed request' \
    || { C5_OK=0; echo "capture-check: C5: relative-path reply wrong: $C5_RELATIVE" >&2; }
C5_PING="$(bridge '{"v": 1, "op": "ping"}')" || C5_PING=""
echo "$C5_PING" | grep -q '"ok":true' \
    || { C5_OK=0; echo "capture-check: C5: ping after malformed requests failed: $C5_PING" >&2; }
kill -0 "$COMPOSITOR_PID" 2>/dev/null \
    || { C5_OK=0; echo "capture-check: C5: compositor died" >&2; }
HASH_C5="$(sha256sum "$CAPTURE_PNG" 2>/dev/null | cut -d' ' -f1)"
[ "$HASH_C5" = "$HASH_GOOD" ] \
    || { C5_OK=0; echo "capture-check: C5: last good frame changed (was $HASH_GOOD, now $HASH_C5)" >&2; }
if [ "$C5_OK" = 1 ]; then
    ledger_pass "C5 malformed requests refused, compositor alive, last good frame untouched"
else
    ledger_fail "C5" "see failures above"
fi

# --- Clean shutdown, no orphans ---------------------------------------------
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

echo "capture-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "capture-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "capture-check: PASS — screen capture proven (valid PNG with real pixels, menu render + stacking + clean close, menu input + dispatch, overwrite/no-history, S3 refusal for layer + toplevel, malformed requests harmless)"
