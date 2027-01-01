#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# real-chromium-adoption-check.sh — the Stage 5 real-Chromium adoption
# check (COMPOSITOR_PLAN.md, Stage 5; ~/workspace/sevynos-stage5-browser/SCOPE.md).
#
# The Stage 4 spike (chromium-spike.sh) proved real Chromium's dmabuf
# buffers land as textures, and adoption-check.sh (A1–A17) proved the
# adoption mechanism with a test client as the Chromium stand-in. This
# check proves the two together with the REAL client: a real Chromium
# window, adopted via the bridge `adopt` op into a Browser rect,
# renders its pixels inside that rect.
#
#   R0  real Chromium maps and paints: a capture before adoption shows
#       the page's solid colour somewhere on the output (its standalone
#       cascaded window) — the check never mistakes "Chromium never
#       rendered" for "adoption hid it". R0's bbox is kept: R1 asserts
#       it extended outside the rect, so adoption really moved it.
#   R1  adopt: bridge adopt ok:true + `ADOPTION ADOPTED`, then a
#       capture proves the SAME buffer relocated — the page's red
#       count matches R0 within 2% — with zero red, inactive-
#       titlebar, or infobar pixels outside the rect (a full-image
#       scan — that is the "no second window" and clipping proof in
#       one), and the union of the red/titlebar/infobar bboxes starts
#       at the rect origin within 2 px: the window's GEOMETRY lands
#       at the rect origin (see `GenesisState::adopted_buffer_origin`;
#       before the Stage 5 fix the union-min was the rect origin plus
#       Chrome's shadow offset (16,10)). The Browser chrome strip is
#       intact above the rect, and Chromium opened exactly one
#       toplevel. The page is a SUB-RECTANGLE of the Chromium window —
#       infobar + shadow margins sit around it (no Chromium titlebar:
#       Genesis negotiates server-side decoration by default, so
#       Chromium drops its CSD titlebar and R1 asserts zero
#       inactive-titlebar band) — so the
#       check never asserts the page "fills" the rect. One exception
#       to the full-image scan, the white (infobar) scan only: rows
#       above the client origin are the Genesis frame title-bar band,
#       not Chromium — the frame's white icon/monogram lives there
#       (D1(a)) and would read as stray infobar pixels — so the white
#       scan ignores y < ORIGIN_Y (see `scan`'s y_floor). The red and
#       titlebar scans keep the whole image: a misplaced Chromium
#       window still trips them, and the infobar-inside-the-rect
#       assertion is unchanged.
#   R2  resize: bridge resize to a narrower rect sends
#       xdg_toplevel.configure to real Chromium, which commits a new
#       size (any size other than the initial one — Chrome commits
#       its geometry, 600x338 for a 600x348 configure); a capture
#       proves the red count narrowed but stays large, nothing
#       red/titlebar/infobar falls outside the new rect, the window
#       did not move (union-min still the rect origin), and the freed
#       strip shows the Browser's own content colour.
#   R3  Chromium death: killing the Chromium process emits the
#       `chromium_died` bridge event + `ADOPTION CHROMIUM DIED`, the
#       content area empties back to the Browser's content colour
#       (no red pixel anywhere), and the Browser + compositor stay
#       alive (bridge ping ok:true).
#   R4  clean shutdown, no orphans (no chrome / test-client processes
#       remain).
#   R5  cursor over adopted content (Bug 1): move the pointer onto
#       the page and assert the compositor names a cursor image for
#       the Chromium focus (a `CURSOR IMAGE` marker, kind surface or
#       named — never hidden). The nested backend leaves cursor
#       drawing to the parent compositor, so no capture pixel can
#       show Genesis's cursor element here; the DRM scene's fallback
#       (default arrow when a client cursor surface yields no
#       element) is covered by the Rust unit test in render.rs, and
#       this case proves the trigger side + the marker on real
#       Chromium. The GF65 is the pixel proof of the rendered arrow.
#   R6  pointer accuracy: the probe page draws an 11x11 green marker
#       centred on the last mousemove's client coordinates; moving
#       the pointer (xdotool) to a known output point over the page
#       must put the marker's centre on that point within 1 px.
#       The aim adds the calibration shift measured before R6 (the
#       nested harness delivers X coordinates to the compositor
#       offset by Weston's server-side decoration titlebar); the
#       target and the assertion stay in compositor coordinates, so
#       the calibration cannot hide a compositor offset.
#       This is the Bug 3 regression case: the adopted hit-test used
#       the geometry origin where Smithay requires the buffer origin,
#       so Chromium received every pointer event 16 px left / 10 px
#       up (pre-fix the marker lands 16 left / 10 up).
#   R7  scrollbar drag: press the vertical scrollbar thumb (rightmost
#       ~15 px of the content) and drag it down; the page must scroll,
#       proven by the probe page's fixed scroll indicator turning blue
#       once scrollY passes 100. Pre-fix the press lands 16 px left
#       of the thumb, on the page, and starts a text selection
#       instead — the page never scrolls. The thumb's position is
#       MEASURED from the capture (the longest thumb-grey run in the
#       track column): Chromium's classic scrollbar has arrow buttons
#       at both ends of the track, so the thumb does not start at the
#       track top.
#   R8  grow-resize drag (Bug 2): an interactive resize drag that
#       GROWS the Browser window (800x500 -> 900x580) grows the
#       adopted rect live — the bridge resize op for the grown rect
#       must succeed while the Browser's committed geometry is still
#       800x500 (the fix validates against the EFFECTIVE size:
#       committed max configured), real Chromium commits a larger
#       size, and a capture proves the page grew inside the new rect
#       with nothing outside it and the window unmoved.
#   R9  frame-corner resize of the ADOPTED Browser (G6): R8 grows the
#       Browser through the CLIENT-requested resize path (the
#       stand-in's trigger file asks xdg_toplevel_resize on a press
#       in the chrome strip) — the press never touches the frame.
#       R9 presses the frame's bottom-right corner zone (the outer
#       8 px band of the frame rect) and drags to grow (800x500 ->
#       1000x640). The compositor's frame-first hit-test must claim
#       the press — no PTR BUTTON / RESIZE REQUESTED reaches the
#       Browser stand-in — and start a ResizeGrab for the
#       BottomRight edge (RESIZE GRAB START marker), the drag must
#       configure the Browser to the grown size, the bridge resize
#       for the grown rect must succeed while the Browser's
#       committed geometry is still 800x500, and a capture must
#       prove the page grew inside the new rect with nothing outside
#       it and the window unmoved. R9 also pins the frame-offset rect
#       assertion explicitly: the adopted window lands at the CLIENT
#       (surface) origin + rect — the 41 px title bar sits above the
#       rect and does not shift it — NOT at the frame origin + rect.
#       Growth is proven by the CAPTURE, not by Chromium's committed
#       size: the geometry log does not track a second resize —
#       real Chromium's set_window_geometry saturates at 784x338
#       after the first grow (R8's own log line reads 784x338 while
#       its capture proves the page 885 px wide, and R8's restore
#       changed the rendered pixels with no new SURFACE COMMITTED
#       line at all), so a wait for a new committed size can never
#       pass here. R9 still waits briefly for a commit and logs what
#       arrives, but a silent geometry is an observation, never a
#       verdict.
#
# The Chromium window's own frame: Genesis advertises
# zxdg_decoration_manager_v1 with a server-side default, so Chromium
# draws NO titlebar of its own (standalone it wears the Genesis
# frame; adopted, no header inside the rect). With --no-sandbox it
# still shows an infobar (white, ~35 px tall) above the page, and
# its geometry is inset within its buffer by shadow margins
# (16,10) — the page's red rectangle is offset inside the window by
# that inset, and the window's visible size (768x306 for an 800x348
# window-size) is the geometry, not the buffer. The check measures
# the page and infobar (and asserts the titlebar colour is absent)
# and pins the window by their union-min, so it proves the whole
# window's placement, not just the page's.
#
# The rect geometry is derived from the captured pixels, not assumed:
# the Browser chrome strip's solid grey bounds the Browser window's
# output origin, and the rect is that origin + (0,152). The page is a
# local file with a solid #E02020 background — a colour nothing else
# in the scene uses (Browser chrome #404040, Browser content
# #182818, desktop clear ~(13,13,20)). The page is 3000 px tall, so
# it has a real vertical scrollbar (R7), and it carries two probes
# (R6/R7): an 11x11 green marker (#00E000) centred on the last
# mousemove's client coordinates, and a fixed 24 px strip at the top
# of the viewport that turns blue (#2020E0) once the page has
# scrolled past 100 px. Both colours are unique in the scene.
#
# What this check does NOT prove: the dmabuf path (the spike proves
# it; under this nested backend Chromium may render through SHM or
# llvmpipe — the pixels are the proof here, not the buffer type),
# drag/focus/close behaviour with the real client — except the R8
# grow-resize drag and the R9 frame-corner resize drag, which this check proves with real Chromium
# (adoption-check proves the rest with the stand-in; the GF65 gate
# proves them with the real Browser + Chromium), the DRM backend's pixels (no DRM device
# in CI — proven downstream by the QMP screendump oracle in the
# SevynOS m13 check), or 60 fps (the GF65's proof, never this
# harness's).
#
# Chromium source: a real Chromium snapshot zip (the same shape as
# the spike's /root/chrome-linux.zip). By default it downloads the
# PINNED snapshot revision 1738523 (Chromium 159.0.8150.0) — the same
# snapshot `sevyn browser` launches (sevynos
# v2/image/build-m5-image.sh pins the same revision), so the check
# runs the browser the product ships, not a drifting "latest".
# SEVYN_CHROMIUM_ZIP / SEVYN_CHROMIUM_ZIP_URL / SEVYN_CHROMIUM_BIN
# override it. The download is retried; a missing/unusable Chromium
# fails the run loudly, never silently.
#
# Usage:
#   compositor/tests/real-chromium-adoption-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_TEST_CLIENT_SRC path to test-client.c (default: compositor/tests/test-client.c)
#   SEVYN_CHROMIUM_BIN    path to an already-unpacked chrome binary
#   SEVYN_CHROMIUM_ZIP    path to a local chrome-linux.zip
#   SEVYN_CHROMIUM_ZIP_URL  URL to download chrome-linux.zip from
#                          (default: the download-chromium.appspot.com snapshot)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   REAL_CHROMIUM_TIMEOUT seconds per wait step (default: 30)
#   CHROMIUM_START_TIMEOUT seconds to wait for Chromium's surface (default: 180)
#   RESIZE_TIMEOUT        seconds to wait for Chromium's resize commit (default: 60)
#   SEVYN_CHECK_KEEP_DIR  when set, run artifacts (logs + every capture
#                          PNG) are copied there instead of being deleted
#                          with the work dir (debugging aid)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_TEST_CLIENT_SRC:-compositor/tests/test-client.c}"
CHROMIUM_BIN="${SEVYN_CHROMIUM_BIN:-}"
CHROMIUM_ZIP="${SEVYN_CHROMIUM_ZIP:-}"
CHROMIUM_ZIP_URL="${SEVYN_CHROMIUM_ZIP_URL:-https://commondatastorage.googleapis.com/chromium-browser-snapshots/Linux_x64/1738523/chrome-linux.zip}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${REAL_CHROMIUM_TIMEOUT:-30}"
CHROMIUM_START_TIMEOUT="${CHROMIUM_START_TIMEOUT:-180}"
RESIZE_TIMEOUT="${RESIZE_TIMEOUT:-60}"
SOCKET_NAME="sevyn-real-chromium-test"
# The Browser stand-in's geometry (COMPOSITOR_PLAN.md, Stage 5).
BROWSER_W=800; BROWSER_H=500; CHROME_H=152
RECT_X=0; RECT_Y=152; RECT_W=800; RECT_H=348
# Grow-resize sizes (R8): the Browser grows 800x500 -> 900x580 and
# the adopted rect grows 600x348 -> 900x428.
GROW_W=900; GROW_H=580; GROW_RECT_W=900; GROW_RECT_H=428
# Frame-corner resize sizes (R9): the Browser grows 800x500 ->
# 1000x640 and the adopted rect grows 800x348 -> 1000x488. The
# R9 sizes are deliberately distinct from R8's, so the grown
# configure line (1000x640) is unique to R9 in the Browser log.
R9_W=1000; R9_H=640; R9_RECT_W=1000; R9_RECT_H=488
RESIZED_W=600
OUT_W=1280; OUT_H=800
# The page's solid colour, and the scene's other known colours.
PAGE_R=224; PAGE_G=32; PAGE_B=32
PAGE_TOL=6
# R6/R7 probe colours (see the page below): the pointer marker green
# and the scrolled-indicator blue — colours nothing else uses.
PROBE_R=0; PROBE_G=224; PROBE_B=0
PROBE_TOL=6
SCROLL_R=32; SCROLL_G=32; SCROLL_B=224
SCROLL_TOL=6
CHROME_GRAY_R=64; CHROME_GRAY_G=64; CHROME_GRAY_B=64
CONTENT_R=24; CONTENT_G=40; CONTENT_B=24
CLEAR_R=13; CLEAR_G=13; CLEAR_B=20
# Real Chromium's own window frame (pinned snapshot 159): the
# INACTIVE titlebar colour (221,227,233) it used to draw before
# Genesis advertised zxdg_decoration_manager_v1 — with the
# server-side default negotiated, Chromium draws no titlebar, so
# the check scans for this colour to prove its ABSENCE (and that
# none leaks outside the rect) — and the --no-sandbox infobar
# (white), Chrome UI above the page, scanned to prove the WHOLE
# window (not just the page) renders inside the rect.
TITLEBAR_R=221; TITLEBAR_G=227; TITLEBAR_B=233
TITLEBAR_TOL=4
INFOBAR_R=255; INFOBAR_G=255; INFOBAR_B=255

WORK="$(mktemp -d /tmp/sevyn-real-chromium-check.XXXXXX)"
RUNTIME_DIR="$WORK/run"
mkdir -p "$RUNTIME_DIR"
COMPOSITOR_LOG="$WORK/compositor.log"
COMPOSITOR_ERR="$WORK/compositor.err"
WESTON_LOG="$WORK/weston.log"
XVFB_LOG="$WORK/xvfb.log"
CHROMIUM_LOG="$WORK/chromium.log"
BRIDGE_IN="$WORK/bridge-in.txt"
BRIDGE_OUT="$WORK/bridge-out.txt"
: > "$BRIDGE_IN"; : > "$BRIDGE_OUT"
CAPTURE_DIR="$WORK/capture"
mkdir -p "$CAPTURE_DIR"
CAPTURE_PNG="$CAPTURE_DIR/latest.png"
BROWSER_LOG="$WORK/client-browser.log"

PASS_COUNT=0
FAIL_COUNT=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "real-chromium-adoption-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "real-chromium-adoption-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "real-chromium-adoption-check: FAIL: $*" >&2
    echo "real-chromium-adoption-check: --- ledger ---" >&2
    echo "real-chromium-adoption-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT" >&2
    echo "real-chromium-adoption-check: --- compositor.log (tail) ---" >&2
    tail -40 "$COMPOSITOR_LOG" >&2 2>/dev/null || true
    echo "real-chromium-adoption-check: --- compositor.err (tail) ---" >&2
    tail -20 "$COMPOSITOR_ERR" >&2 2>/dev/null || true
    echo "real-chromium-adoption-check: --- chromium.log (tail) ---" >&2
    tail -40 "$CHROMIUM_LOG" >&2 2>/dev/null || true
    echo "real-chromium-adoption-check: --- weston.log (tail) ---" >&2
    tail -20 "$WESTON_LOG" >&2 2>/dev/null || true
    exit 1
}

cleanup() {
    if [ -n "${SEVYN_CHECK_KEEP_DIR:-}" ]; then
        mkdir -p "$SEVYN_CHECK_KEEP_DIR"
        for f in compositor.log compositor.err weston.log xvfb.log chromium.log bridge-out.txt bridge-in.txt bridge-runtime.log; do
            [ -f "$WORK/$f" ] && cp -a "$WORK/$f" "$SEVYN_CHECK_KEEP_DIR/$f" 2>/dev/null || true
        done
        cp -a "$CAPTURE_DIR/." "$SEVYN_CHECK_KEEP_DIR/" 2>/dev/null || true
        echo "real-chromium-adoption-check: run artifacts kept in $SEVYN_CHECK_KEEP_DIR"
    fi
    if [ -f "$WORK/bridge-runtime.pid" ]; then
        kill "$(cat "$WORK/bridge-runtime.pid")" 2>/dev/null || true
    fi
    pkill -x chrome 2>/dev/null || true
    pkill -f "sevyn-test-clien[t]" 2>/dev/null || true
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then kill "$(cat "$pid_file")" 2>/dev/null || true; fi
    done
    sleep 1
    pkill -9 -x chrome 2>/dev/null || true
    for pid_file in "$WORK"/xvfb.pid "$WORK"/weston.pid "$WORK"/compositor.pid; do
        if [ -f "$pid_file" ]; then kill -9 "$(cat "$pid_file")" 2>/dev/null || true; fi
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

# wait_count <file> <pattern> <n> [timeout] [description]: poll until the
# pattern appears at least <n> times in the file.
wait_count() {
    local file="$1" pattern="$2" n="$3" timeout="${4:-$TIMEOUT}" what="${5:-$pattern x$n}"
    local deadline=$((SECONDS + timeout))
    while [ "$SECONDS" -lt "$deadline" ]; do
        local c
        c="$(grep -c -- "$pattern" "$file" 2>/dev/null || true)"
        if [ "${c:-0}" -ge "$n" ] 2>/dev/null; then return 0; fi
        sleep 0.5
    done
    fail "timed out waiting for $what (pattern: $pattern in $file)"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v xdotool >/dev/null || fail "xdotool not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v curl >/dev/null || fail "curl not found"
command -v unzip >/dev/null || fail "unzip not found"
command -v sha256sum >/dev/null || fail "sha256sum not found"

# --- Chromium acquisition ---------------------------------------------------
# A real Chromium snapshot zip (the spike's shape): an unpacked
# binary, a local zip, or a download. The download is retried; a
# missing/unusable Chromium fails loudly, never silently.
if [ -n "$CHROMIUM_BIN" ]; then
    [ -x "$CHROMIUM_BIN" ] || fail "SEVYN_CHROMIUM_BIN is not executable: $CHROMIUM_BIN"
    CHROME="$CHROMIUM_BIN"
else
    CHROMIUM_DIR="$WORK/chrome-linux"
    if [ -n "$CHROMIUM_ZIP" ]; then
        [ -f "$CHROMIUM_ZIP" ] || fail "SEVYN_CHROMIUM_ZIP not found: $CHROMIUM_ZIP"
        echo "real-chromium-adoption-check: unzipping $CHROMIUM_ZIP ..."
        unzip -q "$CHROMIUM_ZIP" -d "$WORK" || fail "unzip of $CHROMIUM_ZIP failed"
    else
        echo "real-chromium-adoption-check: downloading Chromium snapshot ($CHROMIUM_ZIP_URL) ..."
        curl --retry 3 --retry-delay 5 -L -o "$WORK/chrome-linux.zip" "$CHROMIUM_ZIP_URL" \
            || fail "Chromium snapshot download failed: $CHROMIUM_ZIP_URL"
        unzip -q "$WORK/chrome-linux.zip" -d "$WORK" || fail "unzip of the downloaded snapshot failed"
    fi
    CHROME="$CHROMIUM_DIR/chrome"
    [ -x "$CHROME" ] || fail "no chrome binary in the Chromium snapshot ($CHROME)"
fi
echo "real-chromium-adoption-check: chromium: $("$CHROME" --version 2>/dev/null || echo 'version query failed')"
MISSING_LIBS="$(ldd "$CHROME" 2>/dev/null | grep "not found" || true)"
[ -z "$MISSING_LIBS" ] || fail "Chromium is missing runtime libraries (install them first): $MISSING_LIBS"

# --- Bridge client (bridge.py, runtime mode) --------------------------------
# Copied from adoption-check.sh: one persistent "Runtime" connection.
# The harness appends one JSON request line per request to the infile;
# response lines (and event lines such as chromium_died) are appended
# to the outfile. The compositor is launched with --runtime-pid=<this
# process's pid>, so the bridge admits ONLY this process (production
# shape: init passes the Runtime pid at launch).
cat >"$WORK/bridge.py" <<'PYEOF'
# SPDX-License-Identifier: GPL-3.0-or-later
"""bridge.py — the adoption harness's bridge-socket client (runtime mode).

Usage:
  bridge.py runtime <socket> <infile> <outfile>
      Hold one persistent connection (the Runtime). Append one JSON
      request line to <infile> per request; response lines (and event
      lines such as chromium_died) are appended to <outfile>.
"""
import json
import select
import socket
import sys
import time


def read_lines(sock, buf, timeout):
    """Read until a full line is available or timeout; returns lines."""
    end = time.time() + timeout
    lines = []
    while time.time() < end:
        if b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            lines.append(line.decode(errors="replace"))
            continue
        r, _, _ = select.select([sock], [], [], min(0.2, max(0.01, end - time.time())))
        if not r:
            continue
        try:
            chunk = sock.recv(4096)
        except OSError:
            break
        if not chunk:
            break
        buf += chunk
    return lines, buf


def main():
    sock_path, infile, outfile = sys.argv[2], sys.argv[3], sys.argv[4]

    def connect_retry():
        deadline = time.time() + 60
        while True:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(30)
            try:
                s.connect(sock_path)
                s.setblocking(False)
                return s
            except OSError:
                s.close()
                if time.time() > deadline:
                    raise
                time.sleep(0.2)

    sock = connect_retry()
    buf = b""
    offset = 0
    out = open(outfile, "a", buffering=1)
    while True:
        try:
            with open(infile, "r") as f:
                f.seek(offset)
                for line in f:
                    line = line.strip()
                    if not line:
                        continue
                    if sock is not None:
                        sock.sendall((line + "\n").encode())
                offset = f.tell()
        except FileNotFoundError:
            pass
        if sock is not None:
            lines, buf = read_lines(sock, buf, 0.2)
            for line in lines:
                out.write(line + "\n")
        time.sleep(0.05)


if __name__ == "__main__":
    sys.exit(main())
PYEOF

# bridge_req <json>: send one request over the persistent Runtime
# connection and wait for its response line. Prints the response.
# Returns 0 when a response arrived, 1 on timeout.
bridge_req() {
    local json="$1"
    local before
    before="$(wc -l < "$BRIDGE_OUT" | tr -d ' ')"
    printf '%s\n' "$json" >> "$BRIDGE_IN"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        local line
        line="$(tail -n +"$((before + 1))" "$BRIDGE_OUT" 2>/dev/null | grep -m1 '"ok"' || true)"
        if [ -n "$line" ]; then
            printf '%s\n' "$line"
            return 0
        fi
        sleep 0.2
    done
    return 1
}
# bridge_req_ok <json>: send + assert the response is ok:true.
bridge_req_ok() {
    local resp
    resp="$(bridge_req "$1")" || return 1
    echo "$resp" | grep -q '"ok": *true' || return 1
    printf '%s\n' "$resp"
    return 0
}
# bridge_event_wait <pattern> [what]: poll the bridge outfile (which
# carries events on the Runtime connection) for the pattern.
bridge_event_wait() {
    local pattern="$1" what="${2:-$pattern}"
    local deadline=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if grep -q -- "$pattern" "$BRIDGE_OUT" 2>/dev/null; then return 0; fi
        sleep 0.5
    done
    return 1
}

# --- PNG decoder + scan -----------------------------------------------------
# pngcheck.py <path> info | pixel <x> <y> | pixel-near <x> <y> r g b tol
#                 | bbox <r> <g> <b> <tol>
#                 | scan <r> <g> <b> <tol> <rx> <ry> <rw> <rh> [y_floor]
# Stdlib only (zlib + struct): parses IHDR, concatenates IDAT,
# decompresses, and undoes all five PNG filter types. Asserts bit
# depth 8, colour type 6 (RGBA), non-interlaced — the shape the
# compositor's `png`-crate encoder writes. `scan` counts every pixel
# near the given colour in the whole image, reports its bounding box,
# and counts how many fall outside the given rect expanded by a 1 px
# grace ring (the "no second window / clipped" measurement). `bbox`
# reports the bounding box + count of pixels near a colour (the
# Browser chrome strip's box bounds the Browser window's origin).
# The optional `y_floor` ignores rows above it entirely (count,
# bbox, outside) — the white scan passes the client origin so the
# Genesis frame title-bar band above it (frame icon/monogram, white)
# is not mistaken for Chromium's infobar; the red and titlebar scans
# pass none, so a misplaced window still trips them.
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


def near(px, want, tol):
    return (
        abs(px[0] - want[0]) <= tol
        and abs(px[1] - want[1]) <= tol
        and abs(px[2] - want[2]) <= tol
        and px[3] == 255
    )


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
    if cmd in ("pixel", "pixel-near"):
        x, y = int(sys.argv[3]), int(sys.argv[4])
        if not (0 <= x < width and 0 <= y < height):
            print(f"pixel ({x},{y}) outside {width}x{height}", file=sys.stderr)
            return 1
        off = (y * width + x) * 4
        r, g, b, a = pixels[off:off + 4]
        if cmd == "pixel":
            print(f"{r} {g} {b} {a}")
            return 0
        want_r, want_g, want_b, tol = (int(v) for v in sys.argv[5:9])
        if near((r, g, b, a), (want_r, want_g, want_b), tol):
            return 0
        print(
            f"pixel ({x},{y}) is ({r},{g},{b},{a}), want ({want_r},{want_g},{want_b},255) ±{tol}",
            file=sys.stderr,
        )
        return 1
    if cmd == "bbox":
        want = tuple(int(v) for v in sys.argv[3:6])
        tol = int(sys.argv[6])
        count = 0
        minx, miny, maxx, maxy = width, height, -1, -1
        for y in range(height):
            for x in range(width):
                off = (y * width + x) * 4
                if near(pixels[off:off + 4], want, tol):
                    count += 1
                    minx, miny = min(minx, x), min(miny, y)
                    maxx, maxy = max(maxx, x), max(maxy, y)
        if count == 0:
            print("count=0 bbox=none")
        else:
            print(f"count={count} bbox={minx},{miny},{maxx},{maxy}")
        return 0
    if cmd == "scan":
        want = tuple(int(v) for v in sys.argv[3:6])
        tol = int(sys.argv[6])
        rx, ry, rw, rh = (int(v) for v in sys.argv[7:11])
        # Optional 12th arg: ignore rows above this y entirely
        # (count, bbox, outside) — the frame title-bar band, see
        # the header comment. Default 0: no rows ignored.
        y_floor = int(sys.argv[11]) if len(sys.argv) > 11 else 0
        count = 0
        outside = 0
        minx, miny, maxx, maxy = width, height, -1, -1
        for y in range(y_floor, height):
            for x in range(width):
                off = (y * width + x) * 4
                if near(pixels[off:off + 4], want, tol):
                    count += 1
                    minx, miny = min(minx, x), min(miny, y)
                    maxx, maxy = max(maxx, x), max(maxy, y)
                    if not (
                        rx - 1 <= x < rx + rw + 1 and ry - 1 <= y < ry + rh + 1
                    ):
                        outside += 1
        if count == 0:
            print("count=0 bbox=none outside=0")
        else:
            print(f"count={count} bbox={minx},{miny},{maxx},{maxy} outside={outside}")
        return 0
    if cmd == "colruns":
        # colruns <x> <r> <g> <b> <tol> <y0> <y1>: runs of pixels near
        # the colour in column <x> between rows <y0> and <y1>
        # (inclusive). Prints one "start-end" line per run, in order.
        # (R7 uses it to find the scrollbar thumb: the longest grey
        # run in the track column.)
        x = int(sys.argv[3])
        want = tuple(int(v) for v in sys.argv[4:7])
        tol = int(sys.argv[7])
        y0, y1 = int(sys.argv[8]), int(sys.argv[9])
        runs = []
        start = None
        for y in range(y0, y1 + 1):
            off = (y * width + x) * 4
            if near(pixels[off:off + 4], want, tol):
                if start is None:
                    start = y
            else:
                if start is not None:
                    runs.append((start, y - 1))
                    start = None
        if start is not None:
            runs.append((start, y1))
        for a, b in runs:
            print(f"{a}-{b}")
        return 0
    print(f"unknown command {cmd}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
PYEOF

pngcheck() {
    python3 "$WORK/pngcheck.py" "$@"
}

# capture: one bridge `capture` op over the persistent Runtime
# connection, writing to $CAPTURE_PNG. The reply is deferred one loop
# iteration, so bridge_req waits for the ok:true line (up to TIMEOUT).
capture() {
    bridge_req "{\"v\": 1, \"op\": \"capture\", \"path\": \"$CAPTURE_PNG\"}"
}
# capture_png: capture + assert the reply is ok:true and the PNG is
# 1280x800. Echoes nothing on success; returns 1 on failure. With
# SEVYN_CHECK_KEEP_DIR set, each capture is also preserved as
# capture-<n>.png there (the bridge overwrites latest.png, so without
# this only the last frame survives for debugging).
CAPTURE_N=0
capture_png() {
    local reply
    reply="$(capture)" || return 1
    echo "$reply" | grep -q '"ok": *true' || return 1
    [ -f "$CAPTURE_PNG" ] || return 1
    [ "$(pngcheck "$CAPTURE_PNG" info)" = "$OUT_W $OUT_H" ] || return 1
    if [ -n "${SEVYN_CHECK_KEEP_DIR:-}" ]; then
        mkdir -p "$SEVYN_CHECK_KEEP_DIR"
        cp -a "$CAPTURE_PNG" "$SEVYN_CHECK_KEEP_DIR/capture-$CAPTURE_N.png" 2>/dev/null || true
    fi
    CAPTURE_N=$((CAPTURE_N + 1))
    return 0
}
# scan_value <scan-output> <key>: extract count=/outside= from a scan line.
scan_value() {
    echo "$1" | grep -o "$2=[0-9]*" | cut -d= -f2
}
# scan_bbox <scan-output>: the bbox= field, or "none".
scan_bbox() {
    echo "$1" | grep -o "bbox=[^ ]*" | cut -d= -f2
}
# bbox_field <bbox> <n>: the n-th comma field of a bbox (1=minx,
# 2=miny, 3=maxx, 4=maxy); empty when the bbox is "none".
bbox_field() {
    [ "$1" = "none" ] && return 0
    echo "$1" | cut -d, -f"$2"
}
# within_tol <value> <want> <tol>: true when |value-want| <= tol.
within_tol() {
    local d=$(( $1 - $2 ))
    d=${d#-}
    [ "$d" -le "$3" ]
}

# --- Build the test client -----------------------------------------------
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

# --- The nested compositor + the Runtime bridge connection -----------------
# The Runtime connection first (its pid is the Runtime's pid, passed
# to the compositor with --runtime-pid), then the compositor — the
# same shape as adoption-check.sh.
python3 "$WORK/bridge.py" runtime "$RUNTIME_DIR/sevyn-compositor.sock" "$BRIDGE_IN" "$BRIDGE_OUT" \
    >"$WORK/bridge-runtime.log" 2>&1 &
echo $! >"$WORK/bridge-runtime.pid"
sleep 0.5
kill -0 "$(cat "$WORK/bridge-runtime.pid")" 2>/dev/null \
    || fail "bridge runtime client died on start"
WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket "$SOCKET_NAME" --size 1280x800 \
    --runtime-pid "$(cat "$WORK/bridge-runtime.pid")" \
    >"$COMPOSITOR_LOG" 2>"$COMPOSITOR_ERR" &
echo $! >"$WORK/compositor.pid"
COMPOSITOR_PID="$(cat "$WORK/compositor.pid")"
wait_for "$COMPOSITOR_LOG" "SEVYN READY socket=$SOCKET_NAME" "compositor READY"
wait_for "$COMPOSITOR_LOG" "SEVYN FIRST FRAME PRESENTED" "first presented frame"

# --- The Browser stand-in ----------------------------------------------------
rm -f "$BROWSER_LOG"
WAYLAND_DISPLAY="$SOCKET_NAME" SEVYN_CLIENT_MODE="browser" SEVYN_CLIENT_LOG="$BROWSER_LOG" \
    SEVYN_TEST_CLIENT_RESIZE_TRIGGER="$WORK/resize-trigger" SEVYN_TEST_CLIENT_RESIZE_EDGE=bottom_right \
    "$WORK/sevyn-test-client" >"$WORK/browser.stdout" 2>&1 &
echo $! >"$WORK/browser.pid"
BROWSER_PID="$(cat "$WORK/browser.pid")"
wait_for "$BROWSER_LOG" "BROWSER READY" "Browser READY"
wait_for "$COMPOSITOR_LOG" "SURFACE COMMITTED id=.* size=${BROWSER_W}x${BROWSER_H}" "Browser surface committed"
BROWSER_SESSION="$(grep -m1 "SESSION ASSOCIATED.*pid=$BROWSER_PID" "$COMPOSITOR_LOG" | sed 's/.*session=\([^ ]*\).*/\1/')"
[ -n "$BROWSER_SESSION" ] || fail "could not read the Browser session from the compositor log"
BROWSER_SURFACE="$(grep -m1 "SURFACE CREATED.*pid=$BROWSER_PID" "$COMPOSITOR_LOG" | grep -o "id=[0-9]*" | head -1 | cut -d= -f2)"
[ -n "$BROWSER_SURFACE" ] || fail "could not read the Browser surface id from the compositor log"
echo "real-chromium-adoption-check: browser pid=$BROWSER_PID session=$BROWSER_SESSION surface=$BROWSER_SURFACE"

# --- Real Chromium -----------------------------------------------------------
# The page: a local file, solid #E02020, no margins, 3000 px tall
# (so it has a real vertical scrollbar), carrying the R6/R7 probes:
# #probe is an 11x11 green marker centred on the last mousemove's
# client coordinates (hidden until the first mousemove, so R0–R2 see
# a plain red page), and #scrollind is a fixed 24 px strip at the
# top of the viewport that turns blue once the page has scrolled
# past 100 px. Both are pointer-events:none, so they never disturb
# the input they measure.
cat >"$WORK/page.html" <<'HTMLEOF'
<!doctype html><html><head><meta charset="utf-8"><title>sevyn-red</title><style>html,body{margin:0;padding:0;background:#E02020}body{height:3000px}#probe{position:fixed;left:-100px;top:-100px;width:11px;height:11px;background:#00E000;pointer-events:none;z-index:9999;display:none}#scrollind{position:fixed;left:0;top:0;width:100%;height:24px;background:transparent;pointer-events:none;z-index:9998}</style></head><body><div id="probe"></div><div id="scrollind"></div><script>var probe=document.getElementById('probe');var ind=document.getElementById('scrollind');document.addEventListener('mousemove',function(e){probe.style.display='block';probe.style.left=(e.clientX-5)+'px';probe.style.top=(e.clientY-5)+'px';});window.addEventListener('scroll',function(){if(window.scrollY>100){ind.style.background='#2020E0';}});</script></body></html>
HTMLEOF
WAYLAND_DISPLAY="$SOCKET_NAME" XDG_RUNTIME_DIR="$RUNTIME_DIR" "$CHROME" \
    --ozone-platform=wayland --no-sandbox --disable-dev-shm-usage \
    --no-first-run --disable-default-apps --disable-extensions \
    --disable-sync --disable-background-networking \
    --window-size=800,348 --app="file://$WORK/page.html" \
    --user-data-dir="$WORK/chromium-profile" \
    --enable-logging=stderr >"$CHROMIUM_LOG" 2>&1 &
echo $! >"$WORK/chromium-launcher.pid"
# Chromium cold start under llvmpipe is slow (the spike allows 180 s
# in the guest); wait for its surface in the compositor log. The
# signal is the compositor log (SURFACE CREATED), never the launcher
# pid — chrome forks and the launcher exits while the browser runs.
# NOTE: with --app=file://... Chromium's app_id is a derived
# `chrome-<hash>-Default`, not `chromium` (the spike's
# --app=about:blank gave `chromium`). That is fine — adoption matches
# by pid and the app_id is a sanity check only — and this check logs
# the live value rather than asserting it.
wait_count "$COMPOSITOR_LOG" "SURFACE CREATED" 2 "$CHROMIUM_START_TIMEOUT" "Chromium surface"
CHROMIUM_LINE="$(grep "SURFACE CREATED" "$COMPOSITOR_LOG" | grep -v "pid=$BROWSER_PID" | head -1)"
CHROMIUM_PID="$(echo "$CHROMIUM_LINE" | grep -o "pid=[0-9]*" | head -1 | cut -d= -f2)"
CHROMIUM_SURFACE="$(echo "$CHROMIUM_LINE" | grep -o "id=[0-9]*" | head -1 | cut -d= -f2)"
[ -n "$CHROMIUM_PID" ] && [ -n "$CHROMIUM_SURFACE" ] \
    || fail "could not read the Chromium surface/pid from the compositor log"
CHROMIUM_APP_ID="$(grep -m1 "SURFACE METADATA id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" | grep -o "app_id=[^ ]*" | cut -d= -f2)"
echo "real-chromium-adoption-check: chromium pid=$CHROMIUM_PID surface=$CHROMIUM_SURFACE app_id=${CHROMIUM_APP_ID:-(not yet reported)}"
# Exactly one Chromium toplevel: a second window (first-run dialog,
# restore prompt, ...) would be a second surface for this pid. Folded
# into the R1 verdict below (not a separate ledger line, so one
# failure counts once).
CHROMIUM_WINDOWS="$(grep -c "SURFACE CREATED.*pid=$CHROMIUM_PID" "$COMPOSITOR_LOG" || true)"
R1_WINDOWS_OK=1
if [ "${CHROMIUM_WINDOWS:-0}" != 1 ]; then
    R1_WINDOWS_OK=0
    echo "real-chromium-adoption-check: R1: Chromium opened $CHROMIUM_WINDOWS toplevels, want exactly 1" >&2
else
    echo "real-chromium-adoption-check: Chromium opened exactly one toplevel"
fi
# The surface's committed size is the GEOMETRY size (the configure
# size minus Chrome's shadow margins): for --window-size=800,348 it
# is 768x306. R2 asserts the resized commit differs from it. Creation
# precedes the first buffer commit, so wait for the COMMITTED line
# rather than reading it immediately.
wait_count "$COMPOSITOR_LOG" "SURFACE COMMITTED id=$CHROMIUM_SURFACE size=" 1 60 "Chromium first commit"
CHROMIUM_SIZE="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
CHROMIUM_W="$(echo "$CHROMIUM_SIZE" | cut -dx -f1)"
CHROMIUM_H="$(echo "$CHROMIUM_SIZE" | cut -dx -f2)"
[ -n "$CHROMIUM_W" ] && [ -n "$CHROMIUM_H" ] \
    || fail "could not read Chromium's committed size (surface $CHROMIUM_SURFACE)"
echo "real-chromium-adoption-check: chromium committed size=${CHROMIUM_W}x${CHROMIUM_H}"
sleep 2

# --- R0: Chromium painted before adoption -------------------------------------
# R0's bbox is kept for R1: adoption must have MOVED the window, so
# the pre-adopt bbox has to extend outside the rect the window is
# adopted into (the rect origin is only known after R1's capture).
if capture_png; then
    R0_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL 0 0 $OUT_W $OUT_H)"
    R0_COUNT="$(scan_value "$R0_SCAN" count)"
    R0_BBOX="$(scan_bbox "$R0_SCAN")"
    if [ "${R0_COUNT:-0}" -gt 100000 ] 2>/dev/null; then
        ledger_pass "R0 Chromium painted pre-adopt ($R0_COUNT red pixels, bbox $R0_BBOX)"
    else
        ledger_fail "R0" "too few red pixels pre-adopt (count=$R0_COUNT, want >100000) — Chromium did not paint"
    fi
else
    ledger_fail "R0" "capture before adoption failed"
fi

# --- R1: adopt + pixel proof ---------------------------------------------------
# What proves the adopted window: the SAME buffer, relocated — the
# page's red count is unchanged (the page is a sub-rectangle of the
# Chromium window: infobar + shadow margins sit around it, and no
# Chromium titlebar — server-side decoration is negotiated), no
# red/titlebar/infobar pixel falls outside the rect, and the
# union of the three bboxes starts at the rect origin — the geometry
# lands at the rect origin, not the buffer (see
# `GenesisState::adopted_buffer_origin`; before the Stage 5 fix the
# union-min was (16,162), the shadow offset, and the titlebar was
# misaligned with the rect).
R1_OK=1
ADOPT_REPLY="$(bridge_req "{\"v\": 1, \"op\": \"adopt\", \"session\": \"$BROWSER_SESSION\", \"chromium_pid\": $CHROMIUM_PID, \"rect\": {\"x\": $RECT_X, \"y\": $RECT_Y, \"w\": $RECT_W, \"h\": $RECT_H}}")" || ADOPT_REPLY=""
echo "$ADOPT_REPLY" | grep -q '"ok": *true' \
    || { R1_OK=0; echo "real-chromium-adoption-check: R1: adopt reply not ok: $ADOPT_REPLY" >&2; }
grep -q "ADOPTION ADOPTED session=$BROWSER_SESSION browser=$BROWSER_SURFACE chromium=$CHROMIUM_SURFACE pid=$CHROMIUM_PID rect=$RECT_X,$RECT_Y,$RECT_W,$RECT_H" "$COMPOSITOR_LOG" \
    || { R1_OK=0; echo "real-chromium-adoption-check: R1: ADOPTION ADOPTED marker missing" >&2; }
sleep 2
if capture_png; then
    # The Browser origin from the chrome strip's grey box (the strip
    # is the top 152 rows of the window, solid grey, unique in the
    # scene) — the rect in output coordinates is origin + (0,152).
    GRAY_BOX="$(pngcheck "$CAPTURE_PNG" bbox $CHROME_GRAY_R $CHROME_GRAY_G $CHROME_GRAY_B 0)"
    GRAY_BBOX="$(scan_bbox "$GRAY_BOX")"
    ORIGIN_X="$(echo "$GRAY_BBOX" | cut -d, -f1)"
    ORIGIN_Y="$(echo "$GRAY_BBOX" | cut -d, -f2)"
    if [ "$GRAY_BBOX" = "none" ] || [ -z "$ORIGIN_X" ] || [ -z "$ORIGIN_Y" ]; then
        R1_OK=0
        echo "real-chromium-adoption-check: R1: Browser chrome strip not found in the capture" >&2
    else
        echo "real-chromium-adoption-check: R1: browser origin=($ORIGIN_X,$ORIGIN_Y) chrome bbox=$GRAY_BBOX"
        RECT_OX=$((ORIGIN_X + RECT_X)); RECT_OY=$((ORIGIN_Y + RECT_Y))
        R1_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL $RECT_OX $RECT_OY $RECT_W $RECT_H)"
        R1_COUNT="$(scan_value "$R1_SCAN" count)"
        R1_OUTSIDE="$(scan_value "$R1_SCAN" outside)"
        R1_BBOX="$(scan_bbox "$R1_SCAN")"
        R1_GRAY="$(pngcheck "$CAPTURE_PNG" scan $TITLEBAR_R $TITLEBAR_G $TITLEBAR_B $TITLEBAR_TOL $RECT_OX $RECT_OY $RECT_W $RECT_H)"
        R1_GRAY_COUNT="$(scan_value "$R1_GRAY" count)"
        R1_GRAY_OUTSIDE="$(scan_value "$R1_GRAY" outside)"
        R1_GRAY_BBOX="$(scan_bbox "$R1_GRAY")"
        R1_WHITE="$(pngcheck "$CAPTURE_PNG" scan $INFOBAR_R $INFOBAR_G $INFOBAR_B 0 $RECT_OX $RECT_OY $RECT_W $RECT_H $ORIGIN_Y)"
        R1_WHITE_COUNT="$(scan_value "$R1_WHITE" count)"
        R1_WHITE_OUTSIDE="$(scan_value "$R1_WHITE" outside)"
        R1_WHITE_BBOX="$(scan_bbox "$R1_WHITE")"
        echo "real-chromium-adoption-check: R1: red count=$R1_COUNT (R0=$R0_COUNT) outside=$R1_OUTSIDE bbox=$R1_BBOX"
        echo "real-chromium-adoption-check: R1: titlebar count=$R1_GRAY_COUNT outside=$R1_GRAY_OUTSIDE bbox=$R1_GRAY_BBOX"
        echo "real-chromium-adoption-check: R1: infobar count=$R1_WHITE_COUNT outside=$R1_WHITE_OUTSIDE bbox=$R1_WHITE_BBOX"
        # Same buffer relocated: the red count matches R0 within 2%.
        R0_LO=$((R0_COUNT * 98 / 100)); R0_HI=$((R0_COUNT * 102 / 100))
        { [ "${R1_COUNT:-0}" -ge "$R0_LO" ] && [ "${R1_COUNT:-0}" -le "$R0_HI" ]; } 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: red count $R1_COUNT is not R0's $R0_COUNT ±2% (same buffer, relocated)" >&2; }
        # Nothing outside the rect: no second window, clip holds.
        [ "${R1_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: $R1_OUTSIDE red pixels outside the rect (second window or unclipped)" >&2; }
        # No Chromium titlebar band: Genesis advertises
        # zxdg_decoration_manager_v1 and defaults every toplevel to
        # server-side decoration, so Chromium drops its own CSD
        # titlebar (standalone it gets the Genesis frame; adopted,
        # no frame is drawn inside the rect — no double header).
        # Before the decoration manager existed this asserted the
        # opposite (inactive-titlebar pixels inside the rect). The
        # bound is not zero: a handful of infobar-text antialiasing
        # pixels land within tolerance of the titlebar colour (4
        # locally, 0 in CI), while a real titlebar band across the
        # 800px rect is tens of thousands.
        [ "${R1_GRAY_COUNT:-99999}" -lt 100 ] 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: $R1_GRAY_COUNT inactive-titlebar pixels inside the rect (server-side decoration should have removed Chromium's own titlebar)" >&2; }
        [ "${R1_GRAY_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: $R1_GRAY_OUTSIDE titlebar pixels outside the rect" >&2; }
        [ "${R1_WHITE_COUNT:-0}" -gt 0 ] 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: no infobar pixels inside the rect" >&2; }
        [ "${R1_WHITE_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: $R1_WHITE_OUTSIDE infobar pixels outside the rect" >&2; }
        # Geometry at the rect origin: the union of the window's
        # parts starts at (RECT_OX, RECT_OY) within 2 px (a 1 px
        # border may shift a colour's bbox by a pixel).
        UNION_MINX=""; UNION_MINY=""
        for B in "$R1_BBOX" "$R1_GRAY_BBOX" "$R1_WHITE_BBOX"; do
            BX="$(bbox_field "$B" 1)"; BY="$(bbox_field "$B" 2)"
            [ -n "$BX" ] || continue
            [ -z "$UNION_MINX" ] || [ "$BX" -lt "$UNION_MINX" ] && UNION_MINX="$BX"
            [ -z "$UNION_MINY" ] || [ "$BY" -lt "$UNION_MINY" ] && UNION_MINY="$BY"
        done
        echo "real-chromium-adoption-check: R1: window union-min=($UNION_MINX,$UNION_MINY) rect origin=($RECT_OX,$RECT_OY)"
        { within_tol "${UNION_MINX:-9999}" "$RECT_OX" 2 && within_tol "${UNION_MINY:-9999}" "$RECT_OY" 2; } \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: window does not start at the rect origin (union-min ($UNION_MINX,$UNION_MINY), want ($RECT_OX,$RECT_OY) ±2)" >&2; }
        # R0's window extended outside the rect — adoption moved it.
        R0_MAXX="$(bbox_field "${R0_BBOX:-none}" 3)"; R0_MINY="$(bbox_field "${R0_BBOX:-none}" 2)"
        { [ "${R0_MAXX:-0}" -gt $((RECT_OX + RECT_W)) ] || [ "${R0_MINY:-9999}" -lt "$RECT_OY" ]; } 2>/dev/null \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: pre-adopt bbox $R0_BBOX never extended outside the rect — adoption did not move the window" >&2; }
        # Chrome strip intact above the rect, desktop clear below the
        # window, desktop clear right of the window.
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 400)) $((ORIGIN_Y + 76)) $CHROME_GRAY_R $CHROME_GRAY_G $CHROME_GRAY_B 0 \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: chrome strip pixel wrong" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 400)) $((ORIGIN_Y + BROWSER_H + 10)) $CLEAR_R $CLEAR_G $CLEAR_B 2 \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: pixel below the Browser window is not the desktop clear colour" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near 1000 700 $CLEAR_R $CLEAR_G $CLEAR_B 2 \
            || { R1_OK=0; echo "real-chromium-adoption-check: R1: desktop pixel wrong" >&2; }
    fi
else
    R1_OK=0
    echo "real-chromium-adoption-check: R1: capture after adoption failed" >&2
fi
if [ "$R1_OK" = 1 ] && [ "$R1_WINDOWS_OK" = 1 ]; then
    ledger_pass "R1 adopt ok:true, same buffer relocated ($R1_COUNT red px, R0=$R0_COUNT), window at the rect origin, zero red/titlebar/infobar outside it, one Chromium toplevel"
else
    ledger_fail "R1" "see failures above"
fi

# --- R2: resize via compositor configure ---------------------------------------
# Real Chromium must honour the compositor configure and commit a new
# size (up to RESIZE_TIMEOUT; cold llvmpipe is slow). The committed
# size is NOT the configure size: Chrome commits its geometry, which
# is the configure size minus the shadow margins — for the pinned
# snapshot the resize configure 600x348 commits 600x338. So wait for
# ANY new COMMITTED line for the surface, read the size it reports,
# and assert only that it changed from the initial size and that its
# width is the configure width. A timeout is an R2 FAIL, not an
# abort — R3/R4 can still run.
R2_OK=1
ORIGIN_X="${ORIGIN_X:-0}"; ORIGIN_Y="${ORIGIN_Y:-0}"
RESIZE_REPLY="$(bridge_req "{\"v\": 1, \"op\": \"resize\", \"session\": \"$BROWSER_SESSION\", \"rect\": {\"x\": $RECT_X, \"y\": $RECT_Y, \"w\": $RESIZED_W, \"h\": $RECT_H}}")" || RESIZE_REPLY=""
echo "$RESIZE_REPLY" | grep -q '"ok": *true' \
    || { R2_OK=0; echo "real-chromium-adoption-check: R2: resize reply not ok: $RESIZE_REPLY" >&2; }
grep -q "ADOPTION RESIZED session=$BROWSER_SESSION size=${RESIZED_W}x${RECT_H} rect=$RECT_X,$RECT_Y,$RESIZED_W,$RECT_H" "$COMPOSITOR_LOG" \
    || { R2_OK=0; echo "real-chromium-adoption-check: R2: ADOPTION RESIZED marker missing" >&2; }
R2_COMMITTED=0
R2_DEADLINE=$((SECONDS + RESIZE_TIMEOUT))
while [ "$SECONDS" -lt "$R2_DEADLINE" ]; do
    R2_LAST="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" 2>/dev/null | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
    if [ -n "$R2_LAST" ] && [ "$R2_LAST" != "${CHROMIUM_W}x${CHROMIUM_H}" ]; then R2_COMMITTED=1; break; fi
    sleep 0.5
done
if [ "$R2_COMMITTED" != 1 ]; then
    R2_OK=0
    echo "real-chromium-adoption-check: R2: Chromium never committed a new size after resize" >&2
else
    R2_SIZE="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
    R2_W="$(echo "$R2_SIZE" | cut -dx -f1)"; R2_H="$(echo "$R2_SIZE" | cut -dx -f2)"
    echo "real-chromium-adoption-check: R2: chromium committed size=${R2_SIZE} (initial ${CHROMIUM_W}x${CHROMIUM_H})"
    [ "$R2_SIZE" != "${CHROMIUM_W}x${CHROMIUM_H}" ] \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: committed size did not change after resize" >&2; }
    [ "${R2_W:-0}" = "$RESIZED_W" ] 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: committed width $R2_W is not the configure width $RESIZED_W" >&2; }
    { [ "${R2_H:-0}" -gt 0 ] && [ "${R2_H:-0}" -le "$RECT_H" ]; } 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: committed height $R2_H outside (0, $RECT_H]" >&2; }
fi
echo "real-chromium-adoption-check: R2: committed sizes for chromium surface $CHROMIUM_SURFACE:"
grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" | tail -5 || true
sleep 2
if capture_png; then
    R2_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $RESIZED_W $RECT_H)"
    R2_COUNT="$(scan_value "$R2_SCAN" count)"
    R2_OUTSIDE="$(scan_value "$R2_SCAN" outside)"
    R2_BBOX="$(scan_bbox "$R2_SCAN")"
    R2_GRAY="$(pngcheck "$CAPTURE_PNG" scan $TITLEBAR_R $TITLEBAR_G $TITLEBAR_B $TITLEBAR_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $RESIZED_W $RECT_H)"
    R2_GRAY_COUNT="$(scan_value "$R2_GRAY" count)"
    R2_GRAY_OUTSIDE="$(scan_value "$R2_GRAY" outside)"
    R2_GRAY_BBOX="$(scan_bbox "$R2_GRAY")"
    R2_WHITE="$(pngcheck "$CAPTURE_PNG" scan $INFOBAR_R $INFOBAR_G $INFOBAR_B 0 $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $RESIZED_W $RECT_H $ORIGIN_Y)"
    R2_WHITE_OUTSIDE="$(scan_value "$R2_WHITE" outside)"
    R2_WHITE_BBOX="$(scan_bbox "$R2_WHITE")"
    echo "real-chromium-adoption-check: R2: red count=$R2_COUNT (R1=$R1_COUNT) outside=$R2_OUTSIDE bbox=$R2_BBOX"
    echo "real-chromium-adoption-check: R2: titlebar count=$R2_GRAY_COUNT outside=$R2_GRAY_OUTSIDE bbox=$R2_GRAY_BBOX"
    # The window narrowed: red count dropped from R1 but stays large,
    # nothing red/titlebar/infobar outside the new rect, and the
    # window still starts at the rect origin (resize must not move
    # it — the geometry-offset fix is placement, not size).
    { [ "${R2_COUNT:-0}" -lt "${R1_COUNT:-0}" ] && [ "${R2_COUNT:-0}" -gt 100000 ]; } 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: red count $R2_COUNT is not below R1's $R1_COUNT and above 100000" >&2; }
    [ "${R2_OUTSIDE:-1}" = "0" ] 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: $R2_OUTSIDE red pixels outside the resized rect" >&2; }
    [ "${R2_GRAY_OUTSIDE:-1}" = "0" ] 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: $R2_GRAY_OUTSIDE titlebar pixels outside the resized rect" >&2; }
    [ "${R2_WHITE_OUTSIDE:-1}" = "0" ] 2>/dev/null \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: $R2_WHITE_OUTSIDE infobar pixels outside the resized rect" >&2; }
    R2_MINX=""; R2_MINY=""
    for B in "$R2_BBOX" "$R2_GRAY_BBOX" "$R2_WHITE_BBOX"; do
        BX="$(bbox_field "$B" 1)"; BY="$(bbox_field "$B" 2)"
        [ -n "$BX" ] || continue
        [ -z "$R2_MINX" ] || [ "$BX" -lt "$R2_MINX" ] && R2_MINX="$BX"
        [ -z "$R2_MINY" ] || [ "$BY" -lt "$R2_MINY" ] && R2_MINY="$BY"
    done
    echo "real-chromium-adoption-check: R2: window union-min=($R2_MINX,$R2_MINY) rect origin=($((ORIGIN_X + RECT_X)),$((ORIGIN_Y + RECT_Y)))"
    { within_tol "${R2_MINX:-9999}" $((ORIGIN_X + RECT_X)) 2 && within_tol "${R2_MINY:-9999}" $((ORIGIN_Y + RECT_Y)) 2; } \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: window moved on resize (union-min ($R2_MINX,$R2_MINY))" >&2; }
    # The freed strip (x 600..800 of the content area) shows the
    # Browser's own content colour again; the kept half stays red.
    pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 700)) $((ORIGIN_Y + 326)) $CONTENT_R $CONTENT_G $CONTENT_B 0 \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: freed strip is not the Browser content colour" >&2; }
    pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 300)) $((ORIGIN_Y + 326)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
        || { R2_OK=0; echo "real-chromium-adoption-check: R2: kept half of the rect is not red" >&2; }
else
    R2_OK=0
    echo "real-chromium-adoption-check: R2: capture after resize failed" >&2
fi
if [ "$R2_OK" = 1 ]; then
    ledger_pass "R2 resize via compositor configure ($R2_SIZE committed), red narrowed inside the new rect, window unmoved"
else
    ledger_fail "R2" "see failures above"
fi

# --- Pointer helpers (R6/R7) -------------------------------------------------
# The nested backend: Weston forwards the X pointer to the
# compositor's winit window as absolute pointer motion, so xdotool
# moves the compositor's pointer 1:1 in output coordinates (the same
# path adoption-check.sh drives its probes with).
ptr_move() {
    xdotool mousemove "$1" "$2"
}
# log_count <file> <pattern>: number of matching lines (0 when none).
log_count() {
    grep -c -- "$2" "$1" 2>/dev/null || true
}
# --- R5: cursor over the adopted content ---------------------------------------
# Bug 1: over the adopted page the pointer focus is Chromium, so
# Chromium alone owns the cursor image — and a client cursor surface
# that yielded no element used to blank the pointer entirely (no
# fallback to the default arrow). Move the pointer onto the page and
# assert the compositor records a cursor image for the Chromium
# focus, and that the latest transition is not Hidden. The nested
# backend draws no cursor of its own (the parent compositor does),
# so this case asserts the marker + focus, not capture pixels; the
# fallback itself is the Rust unit test in render.rs, and the GF65
# is the pixel proof of the rendered arrow.
R5_OK=1
CURSOR_X=$((ORIGIN_X + 300)); CURSOR_Y=$((ORIGIN_Y + 300))
CURSOR_MARKERS_BEFORE="$(grep -c "CURSOR IMAGE" "$COMPOSITOR_LOG" 2>/dev/null || true)"
xdotool mousemove "$CURSOR_X" "$CURSOR_Y" \
    || { R5_OK=0; echo "real-chromium-adoption-check: R5: xdotool mousemove to ($CURSOR_X,$CURSOR_Y) failed" >&2; }
sleep 2
CURSOR_MARKERS_AFTER="$(grep -c "CURSOR IMAGE" "$COMPOSITOR_LOG" 2>/dev/null || true)"
[ "${CURSOR_MARKERS_AFTER:-0}" -gt "${CURSOR_MARKERS_BEFORE:-0}" ] 2>/dev/null \
    || { R5_OK=0; echo "real-chromium-adoption-check: R5: no new CURSOR IMAGE marker after moving over the page (before=$CURSOR_MARKERS_BEFORE after=$CURSOR_MARKERS_AFTER)" >&2; }
grep -q "POINTER FOCUS surface=$CHROMIUM_SURFACE" "$COMPOSITOR_LOG" \
    || { R5_OK=0; echo "real-chromium-adoption-check: R5: pointer focus is not the Chromium surface after moving over the page" >&2; }
CURSOR_LAST="$(grep "CURSOR IMAGE" "$COMPOSITOR_LOG" 2>/dev/null | tail -1)"
[ -n "$CURSOR_LAST" ] \
    || { R5_OK=0; echo "real-chromium-adoption-check: R5: no CURSOR IMAGE marker in the compositor log" >&2; }
echo "$CURSOR_LAST" | grep -q "kind=hidden" \
    && { R5_OK=0; echo "real-chromium-adoption-check: R5: latest cursor image is hidden over the page: $CURSOR_LAST" >&2; }
echo "$CURSOR_LAST" | grep -q "focus=$CHROMIUM_SURFACE" \
    || { R5_OK=0; echo "real-chromium-adoption-check: R5: latest cursor image is not for the Chromium focus: $CURSOR_LAST" >&2; }
echo "real-chromium-adoption-check: R5: latest cursor image: $CURSOR_LAST"
if capture_png; then
    pngcheck "$CAPTURE_PNG" pixel-near "$CURSOR_X" "$CURSOR_Y" $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
        || { R5_OK=0; echo "real-chromium-adoption-check: R5: pixel under the pointer is not the page colour after the move" >&2; }
else
    R5_OK=0
    echo "real-chromium-adoption-check: R5: capture after the pointer move failed" >&2
fi
if [ "$R5_OK" = 1 ]; then
    ledger_pass "R5 cursor over adopted content: pointer focus is Chromium, latest CURSOR IMAGE is not hidden ($CURSOR_LAST)"
else
    ledger_fail "R5" "see failures above"
fi


# log_last <file> <pattern>: the last matching line.
log_last() {
    grep -- "$2" "$1" 2>/dev/null | tail -1
}

# --- Pointer-shift calibration (R6/R7 aim) -----------------------------------
# The nested harness does not deliver X pointer coordinates 1:1 to
# the compositor: Weston's desktop shell draws a server-side
# decoration titlebar (~32 px) on the compositor's window, so the
# compositor's pointer sits that far above the xdotool point. (The
# compositor's own hit-test never sees the difference: in the first
# CI run of this check, the adopted hit-test ran for the pointer the
# compositor actually had — (200,302) for an xdotool aim of
# (200,334) — with the correct buffer origin and leaf (0,0).) The
# shift is a property of the harness, not of the compositor under
# test, so R6/R7 aim through it: measure it once here, from the
# Browser stand-in's PTR ENTER log — the normal-window path, which
# is independent of the adopted branch under test — and add it to
# every xdotool aim. The assertions still compare against
# compositor (output) coordinates from the captures, so the
# calibration cannot hide a compositor offset: it only removes the
# harness's. (It must not be measured from the R6 marker itself:
# the marker reports the compositor's pointer, so calibrating from
# it would calibrate away the very bug R6 exists to catch.)
SHIFT_X=0; SHIFT_Y=0
CAL_OK=1
if capture_png; then
    CAL_GRAY="$(pngcheck "$CAPTURE_PNG" bbox $CHROME_GRAY_R $CHROME_GRAY_G $CHROME_GRAY_B 0)"
    CAL_BBOX="$(scan_bbox "$CAL_GRAY")"
    CAL_OX="$(bbox_field "$CAL_BBOX" 1)"; CAL_OY="$(bbox_field "$CAL_BBOX" 2)"
    if [ -z "$CAL_OX" ] || [ -z "$CAL_OY" ]; then
        CAL_OK=0
        echo "real-chromium-adoption-check: calibration: Browser chrome strip not found in the capture" >&2
    fi
else
    CAL_OK=0
    echo "real-chromium-adoption-check: calibration: capture failed" >&2
fi
if [ "$CAL_OK" = 1 ]; then
    # A point in the Browser chrome strip (above the adopted rect),
    # so the enter lands on the Browser surface itself.
    CAL_CX=$((CAL_OX + 400)); CAL_CY=$((CAL_OY + 76))
    ptr_move $((OUT_W - 20)) $((OUT_H - 20))
    sleep 0.5
    CAL_BEFORE="$(log_count "$BROWSER_LOG" "PTR ENTER")"
    ptr_move "$CAL_CX" "$CAL_CY"
    sleep 0.5
    CAL_NOW="$(log_count "$BROWSER_LOG" "PTR ENTER")"
    if [ "${CAL_NOW:-0}" -le "${CAL_BEFORE:-0}" ] 2>/dev/null; then
        CAL_OK=0
        echo "real-chromium-adoption-check: calibration: no PTR ENTER in the Browser log after moving to ($CAL_CX,$CAL_CY)" >&2
    else
        CAL_LAST="$(log_last "$BROWSER_LOG" "PTR ENTER")"
        CAL_LX="$(echo "$CAL_LAST" | awk '{print $(NF-1)}')"
        CAL_LY="$(echo "$CAL_LAST" | awk '{print $NF}')"
        CAL_GX=$((CAL_OX + CAL_LX)); CAL_GY=$((CAL_OY + CAL_LY))
        SHIFT_X=$((CAL_CX - CAL_GX)); SHIFT_Y=$((CAL_CY - CAL_GY))
        echo "real-chromium-adoption-check: calibration: aimed ($CAL_CX,$CAL_CY), compositor pointer ($CAL_GX,$CAL_GY), shift=($SHIFT_X,$SHIFT_Y)"
    fi
fi

# --- R6: pointer accuracy over the adopted content ---------------------------
# The Bug 3 regression case: the adopted hit-test used the geometry
# origin where Smithay requires the buffer origin, so Chromium
# received every pointer event 16 px left / 10 px up of the real
# point. The probe page draws an 11x11 green marker centred on the
# last mousemove's client coordinates; moving the pointer to a known
# output point over the page must put the marker's centre on that
# point within 1 px. (Pre-fix the marker lands 16 left / 10 up.)
# The marker is positioned from the page's own client coordinates,
# so the assertion needs no assumption about Chrome's titlebar /
# infobar / shadow layout: the marker belongs at the output point
# the pointer was moved to. The xdotool aim adds the calibration
# shift measured above; the target and the assertion stay in
# compositor (output) coordinates. The marker's centre is read from its
# top-left corner (+5): the compositor's cursor arrow extends
# down-right from the pointer and can cover the marker's
# bottom-right, but never its top-left.
R6_OK=1
if [ "$CAL_OK" != 1 ]; then
    R6_OK=0
    echo "real-chromium-adoption-check: R6: skipped — pointer-shift calibration failed" >&2
fi
R6_MINX=""; R6_MINY=""; R6_MAXX=""; R6_MAXY=""
if capture_png; then
    R6_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL 0 0 $OUT_W $OUT_H)"
    R6_BBOX="$(scan_bbox "$R6_SCAN")"
    R6_MINX="$(bbox_field "$R6_BBOX" 1)"; R6_MINY="$(bbox_field "$R6_BBOX" 2)"
    R6_MAXX="$(bbox_field "$R6_BBOX" 3)"; R6_MAXY="$(bbox_field "$R6_BBOX" 4)"
    if [ -z "$R6_MINX" ] || [ -z "$R6_MINY" ] || [ -z "$R6_MAXX" ] || [ -z "$R6_MAXY" ]; then
        R6_OK=0
        echo "real-chromium-adoption-check: R6: no red page bbox in the capture" >&2
    else
        echo "real-chromium-adoption-check: R6: page bbox=$R6_BBOX"
    fi
else
    R6_OK=0
    echo "real-chromium-adoption-check: R6: capture before the pointer probe failed" >&2
fi
if [ "$R6_OK" = 1 ]; then
    # A point well inside the page: clear of the scrollbar (right
    # edge), the scroll-indicator strip (top 24 px of the viewport)
    # and the window edges.
    R6_TX=$((R6_MINX + 200)); R6_TY=$((R6_MINY + 100))
    # From a neutral point first, so the move onto the target is a
    # fresh enter + motion. The aim adds the calibration shift (the
    # harness's X-to-compositor offset); the target itself stays in
    # compositor (output) coordinates.
    ptr_move $((OUT_W - 20)) $((OUT_H - 20))
    sleep 0.5
    ptr_move $((R6_TX + SHIFT_X)) $((R6_TY + SHIFT_Y))
    sleep 2
    if capture_png; then
        R6_PROBE="$(pngcheck "$CAPTURE_PNG" scan $PROBE_R $PROBE_G $PROBE_B $PROBE_TOL 0 0 $OUT_W $OUT_H)"
        R6_PROBE_BBOX="$(scan_bbox "$R6_PROBE")"
        R6_PROBE_COUNT="$(scan_value "$R6_PROBE" count)"
        echo "real-chromium-adoption-check: R6: probe count=$R6_PROBE_COUNT bbox=$R6_PROBE_BBOX target=($R6_TX,$R6_TY)"
        if [ "${R6_PROBE_COUNT:-0}" -lt 30 ] 2>/dev/null; then
            R6_OK=0
            echo "real-chromium-adoption-check: R6: no green pointer marker in the capture (count=$R6_PROBE_COUNT, want >=30) — Chromium never got the mousemove" >&2
        else
            R6_PMINX="$(bbox_field "$R6_PROBE_BBOX" 1)"; R6_PMINY="$(bbox_field "$R6_PROBE_BBOX" 2)"
            R6_CX=$((R6_PMINX + 5)); R6_CY=$((R6_PMINY + 5))
            echo "real-chromium-adoption-check: R6: marker centre=($R6_CX,$R6_CY) target=($R6_TX,$R6_TY)"
            { within_tol "$R6_CX" "$R6_TX" 1 && within_tol "$R6_CY" "$R6_TY" 1; } \
                || { R6_OK=0; echo "real-chromium-adoption-check: R6: marker centre ($R6_CX,$R6_CY) is not the pointer target ($R6_TX,$R6_TY) ±1 — Chromium got the wrong pointer coordinates" >&2; }
        fi
    else
        R6_OK=0
        echo "real-chromium-adoption-check: R6: capture after the pointer move failed" >&2
    fi
fi
if [ "$R6_OK" = 1 ]; then
    ledger_pass "R6 pointer accuracy: marker centre ($R6_CX,$R6_CY) is the pointer target ($R6_TX,$R6_TY) ±1"
else
    ledger_fail "R6" "see failures above"
fi

# --- R7: scrollbar drag scrolls the page --------------------------------------
# The Bug 3 symptom: the vertical scrollbar (rightmost ~15 px of the
# content) was unreachable — pointing at it delivered a point 16 px
# left of it, inside the page. Press the scrollbar thumb and drag it
# down: the page must scroll, proven by the probe page's fixed scroll
# indicator turning blue once scrollY passes 100. Pre-fix the press
# lands on the page and starts a text selection instead, so the page
# never scrolls and the indicator stays transparent.
# The thumb geometry is derived from the R6 capture's red bbox (the
# page viewport's box): the classic scrollbar track is the rightmost
# 15 px of the viewport, so its centre is the red bbox's right edge
# + 8. The thumb's vertical span is MEASURED from the capture — the
# longest run of thumb-grey in the track column — because Chromium's
# classic scrollbar has arrow buttons at both ends of the track, so
# the thumb does not start at the track top.
R7_OK=1
if [ "$R6_OK" != 1 ]; then
    R7_OK=0
    echo "real-chromium-adoption-check: R7: skipped — R6 did not establish the page bbox" >&2
fi
if [ "$R7_OK" = 1 ]; then
R7_PAGE_H=$((R6_MAXY - R6_MINY + 1))
R7_TRACK_X=$((R6_MAXX + 8))
R7_RUNS="$(pngcheck "$CAPTURE_PNG" colruns $R7_TRACK_X 139 139 139 8 $R6_MINY $R6_MAXY)"
R7_THUMB_TOP=""; R7_THUMB_BOT=""; R7_BEST=0
for R7_RUN in $R7_RUNS; do
    R7_A="${R7_RUN%-*}"; R7_B="${R7_RUN#*-}"
    R7_LEN=$((R7_B - R7_A + 1))
    if [ "$R7_LEN" -gt "$R7_BEST" ]; then
        R7_BEST="$R7_LEN"; R7_THUMB_TOP="$R7_A"; R7_THUMB_BOT="$R7_B"
    fi
done
if [ -z "$R7_THUMB_TOP" ] || [ "$R7_BEST" -lt 10 ]; then
    R7_OK=0
    echo "real-chromium-adoption-check: R7: no scrollbar thumb found in the track column (runs: ${R7_RUNS:-none})" >&2
fi
fi
if [ "$R7_OK" = 1 ]; then
R7_THUMB_Y=$(((R7_THUMB_TOP + R7_THUMB_BOT) / 2))
R7_DRAG=120
echo "real-chromium-adoption-check: R7: page height=$R7_PAGE_H thumb=$R7_THUMB_TOP-$R7_THUMB_BOT centre=($R7_TRACK_X,$R7_THUMB_Y) drag=$R7_DRAG"
fi
# Preconditions (fail loudly, not silently): a classic scrollbar
# track is visible at the viewport's right edge (the mid-track pixel
# is not page-red — an overlay scrollbar would show red here and
# this case could not run as designed), and the scroll indicator is
# still transparent (its probe pixel is page-red) before the drag.
if [ "$R7_OK" = 1 ]; then
if pngcheck "$CAPTURE_PNG" pixel-near "$R7_TRACK_X" $((R6_MINY + R7_PAGE_H / 2)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL; then
    R7_OK=0
    echo "real-chromium-adoption-check: R7: no classic scrollbar track at the viewport's right edge (pixel is page-red) — overlay scrollbars or no scrollbar" >&2
fi
fi
if [ "$R7_OK" = 1 ]; then
    pngcheck "$CAPTURE_PNG" pixel-near $((R6_MINX + 100)) $((R6_MINY + 12)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
        || { R7_OK=0; echo "real-chromium-adoption-check: R7: scroll indicator is not transparent before the drag (its pixel is not page-red)" >&2; }
fi
if [ "$R7_OK" = 1 ]; then
    # The aim adds the calibration shift, as in R6; the thumb
    # geometry itself stays in compositor (output) coordinates.
    ptr_move $((R7_TRACK_X + SHIFT_X)) $((R7_THUMB_Y + SHIFT_Y))
    sleep 0.5
    xdotool mousedown 1
    sleep 0.3
    R7_I=1
    while [ "$R7_I" -le 6 ]; do
        ptr_move $((R7_TRACK_X + SHIFT_X)) $((R7_THUMB_Y + SHIFT_Y + R7_DRAG * R7_I / 6))
        sleep 0.15
        R7_I=$((R7_I + 1))
    done
    xdotool mouseup 1
    sleep 2
    if capture_png; then
        pngcheck "$CAPTURE_PNG" pixel-near $((R6_MINX + 100)) $((R6_MINY + 12)) $SCROLL_R $SCROLL_G $SCROLL_B $SCROLL_TOL \
            || { R7_OK=0; echo "real-chromium-adoption-check: R7: scroll indicator is not blue after the thumb drag — the page did not scroll (press missed the thumb)" >&2; }
    else
        R7_OK=0
        echo "real-chromium-adoption-check: R7: capture after the thumb drag failed" >&2
    fi
fi
if [ "$R7_OK" = 1 ]; then
    ledger_pass "R7 scrollbar drag: thumb drag scrolled the page (scroll indicator blue)"
else
    ledger_fail "R7" "see failures above"
fi

# --- R8: grow-resize drag (Bug 2) --------------------------------------------------
# An interactive resize drag that GROWS the Browser window must grow
# the adopted rect live. The press arms the resize request in the
# Browser stand-in (trigger file); each drag motion configures the
# Browser to the dragged size, which the stand-in acks but never
# commits — so when the bridge resize op for the grown rect arrives,
# the Browser's committed geometry is still 800x500. Under the old
# validation that op was rejected with "rect outside browser window"
# and the WebView froze at the old size; the fix validates against
# the EFFECTIVE size (committed max configured), so it must succeed,
# real Chromium must commit a larger size, and the page must fill
# the grown rect (the capture is the proof of the rendered size —
# the committed geometry excludes Chromium's shadow/frame insets,
# so it never equals the rect exactly). Gated on R2: without the
# narrowed rect the grown comparison has no baseline.
if [ "$R2_OK" != 1 ]; then
    ledger_fail "R8" "blocked: R2 resize failed"
else
R8_OK=1
R8_PRESS_X=$((ORIGIN_X + 400)); R8_PRESS_Y=$((ORIGIN_Y + 75))
touch "$WORK/resize-trigger"
xdotool mousemove "$R8_PRESS_X" "$R8_PRESS_Y"; sleep 0.3
xdotool mousedown 1; sleep 0.3
R8_DEADLINE=$((SECONDS + TIMEOUT))
while [ "$SECONDS" -lt "$R8_DEADLINE" ]; do
    grep -q "RESIZE REQUESTED edge=bottom_right" "$BROWSER_LOG" 2>/dev/null && break
    sleep 0.2
done
grep -q "RESIZE REQUESTED edge=bottom_right" "$BROWSER_LOG" 2>/dev/null \
    || { R8_OK=0; echo "real-chromium-adoption-check: R8: the Browser stand-in never requested an interactive resize after the chrome press (no RESIZE REQUESTED)" >&2; }
if [ "$R8_OK" = 1 ]; then
    for step in 1 2 3 4 5; do
        xdotool mousemove $((R8_PRESS_X + step * 20)) $((R8_PRESS_Y + step * 16)); sleep 0.2
    done
    R8_DEADLINE=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$R8_DEADLINE" ]; do
        grep -q "M1CLIENT toplevel configure size=${GROW_W}x${GROW_H}" "$BROWSER_LOG" 2>/dev/null && break
        sleep 0.2
    done
    grep -q "M1CLIENT toplevel configure size=${GROW_W}x${GROW_H}" "$BROWSER_LOG" 2>/dev/null \
        || { R8_OK=0; echo "real-chromium-adoption-check: R8: the resize drag never configured the Browser to ${GROW_W}x${GROW_H}" >&2; }
fi
if [ "$R8_OK" = 1 ]; then
    R8_RESIZE_REPLY="$(bridge_req "{\"v\": 1, \"op\": \"resize\", \"session\": \"$BROWSER_SESSION\", \"rect\": {\"x\": $RECT_X, \"y\": $RECT_Y, \"w\": $GROW_RECT_W, \"h\": $GROW_RECT_H}}")" || R8_RESIZE_REPLY=""
    echo "$R8_RESIZE_REPLY" | grep -q '"ok": *true' \
        || { R8_OK=0; echo "real-chromium-adoption-check: R8: resize to the grown rect not ok: $R8_RESIZE_REPLY" >&2; }
    grep -q "ADOPTION RESIZED session=$BROWSER_SESSION size=${GROW_RECT_W}x${GROW_RECT_H} rect=$RECT_X,$RECT_Y,$GROW_RECT_W,$GROW_RECT_H" "$COMPOSITOR_LOG" \
        || { R8_OK=0; echo "real-chromium-adoption-check: R8: ADOPTION RESIZED marker missing for the grown rect" >&2; }
fi
# Release the grab and disarm the trigger however the drag went —
# the adopted rect must already be the grown size; no further input
# follows.
xdotool mouseup 1; sleep 0.3
rm -f "$WORK/resize-trigger"
if [ "$R8_OK" = 1 ]; then
    R8_COMMITTED=0
    R8_DEADLINE=$((SECONDS + RESIZE_TIMEOUT))
    while [ "$SECONDS" -lt "$R8_DEADLINE" ]; do
        R8_LAST="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" 2>/dev/null | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
        if [ -n "$R8_LAST" ] && [ "$R8_LAST" != "$R2_SIZE" ]; then R8_COMMITTED=1; break; fi
        sleep 0.5
    done
    if [ "$R8_COMMITTED" != 1 ]; then
        R8_OK=0
        echo "real-chromium-adoption-check: R8: Chromium never committed a new size after the grown resize" >&2
    else
        R8_SIZE="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
        R8_W="$(echo "$R8_SIZE" | cut -dx -f1)"; R8_H="$(echo "$R8_SIZE" | cut -dx -f2)"
        echo "real-chromium-adoption-check: R8: chromium committed size=${R8_SIZE} (R2 ${R2_SIZE})"
        [ "$R8_SIZE" != "$R2_SIZE" ] \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: committed size did not change after the grown resize" >&2; }
        # The committed size is Chromium's set_window_geometry, which
        # excludes its own shadow/frame insets — it is NOT the configure
        # size (a 900x428 configure commits 784x338; a 600x348 one
        # commits 600x338; an 800x348 window reports 768x306). So assert
        # only that it GREW from R2's size, never that it equals the
        # rect: the capture below is the proof of the rendered size.
        { [ "${R8_W:-0}" -gt "${R2_W:-0}" ] && [ "${R8_H:-0}" -ge "${R2_H:-0}" ]; } 2>/dev/null \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: committed size $R8_SIZE did not grow from R2's $R2_SIZE" >&2; }
    fi
fi
sleep 2
if [ "$R8_OK" = 1 ]; then
    if capture_png; then
        R8_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $GROW_RECT_W $GROW_RECT_H)"
        R8_COUNT="$(scan_value "$R8_SCAN" count)"
        R8_OUTSIDE="$(scan_value "$R8_SCAN" outside)"
        R8_BBOX="$(scan_bbox "$R8_SCAN")"
        R8_GRAY="$(pngcheck "$CAPTURE_PNG" scan $TITLEBAR_R $TITLEBAR_G $TITLEBAR_B $TITLEBAR_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $GROW_RECT_W $GROW_RECT_H)"
        R8_GRAY_OUTSIDE="$(scan_value "$R8_GRAY" outside)"
        R8_GRAY_BBOX="$(scan_bbox "$R8_GRAY")"
        R8_WHITE="$(pngcheck "$CAPTURE_PNG" scan $INFOBAR_R $INFOBAR_G $INFOBAR_B 0 $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $GROW_RECT_W $GROW_RECT_H $ORIGIN_Y)"
        R8_WHITE_OUTSIDE="$(scan_value "$R8_WHITE" outside)"
        R8_WHITE_BBOX="$(scan_bbox "$R8_WHITE")"
        echo "real-chromium-adoption-check: R8: red count=$R8_COUNT (R2=$R2_COUNT) outside=$R8_OUTSIDE bbox=$R8_BBOX"
        # The page grew: red count above R2's and large, nothing
        # red/titlebar/infobar outside the grown rect, the window
        # still starts at the rect origin, and the grown area (x
        # 850, beyond the old 600 width) is red.
        { [ "${R8_COUNT:-0}" -gt "${R2_COUNT:-0}" ] && [ "${R8_COUNT:-0}" -gt 100000 ]; } 2>/dev/null \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: red count $R8_COUNT is not above R2's $R2_COUNT and above 100000" >&2; }
        [ "${R8_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: $R8_OUTSIDE red pixels outside the grown rect" >&2; }
        [ "${R8_GRAY_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: $R8_GRAY_OUTSIDE titlebar pixels outside the grown rect" >&2; }
        [ "${R8_WHITE_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: $R8_WHITE_OUTSIDE infobar pixels outside the grown rect" >&2; }
        R8_MINX=""; R8_MINY=""
        for B in "$R8_BBOX" "$R8_GRAY_BBOX" "$R8_WHITE_BBOX"; do
            BX="$(bbox_field "$B" 1)"; BY="$(bbox_field "$B" 2)"
            [ -n "$BX" ] || continue
            [ -z "$R8_MINX" ] || [ "$BX" -lt "$R8_MINX" ] && R8_MINX="$BX"
            [ -z "$R8_MINY" ] || [ "$BY" -lt "$R8_MINY" ] && R8_MINY="$BY"
        done
        echo "real-chromium-adoption-check: R8: window union-min=($R8_MINX,$R8_MINY) rect origin=($((ORIGIN_X + RECT_X)),$((ORIGIN_Y + RECT_Y)))"
        { within_tol "${R8_MINX:-9999}" $((ORIGIN_X + RECT_X)) 2 && within_tol "${R8_MINY:-9999}" $((ORIGIN_Y + RECT_Y)) 2; } \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: window moved on the grown resize (union-min ($R8_MINX,$R8_MINY))" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 850)) $((ORIGIN_Y + 326)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: grown area (x 850) is not red" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 300)) $((ORIGIN_Y + 326)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
            || { R8_OK=0; echo "real-chromium-adoption-check: R8: kept half of the rect is not red" >&2; }
    else
        R8_OK=0
        echo "real-chromium-adoption-check: R8: capture after the grown resize failed" >&2
    fi
fi
if [ "$R8_OK" = 1 ]; then
    ledger_pass "R8 grow-resize drag: Browser configured to ${GROW_W}x${GROW_H} while committed stayed 800x500, bridge resize to the grown rect accepted ($R8_SIZE committed), page grew inside the new rect, window unmoved"
else
    ledger_fail "R8" "see failures above"
fi
# Restore the 800x348 rect so R3/R4 run in the shape R2 left them.
bridge_req "{\"v\": 1, \"op\": \"resize\", \"session\": \"$BROWSER_SESSION\", \"rect\": {\"x\": $RECT_X, \"y\": $RECT_Y, \"w\": $RECT_W, \"h\": $RECT_H}}" >/dev/null 2>&1 || true
fi

# --- R9: frame-corner resize of the adopted Browser (G6) ----------------------
# R8 grows the Browser through the CLIENT-requested resize path: the
# stand-in's trigger file asks xdg_toplevel_resize on a press in the
# chrome strip, so the press never touches the frame. R9 is the
# genuinely new coverage: press the frame's bottom-right corner zone
# and drag to grow. The compositor's frame-first hit-test must claim
# the press (no PTR BUTTON / RESIZE REQUESTED reaches the Browser
# stand-in — the press never reaches either client) and start a
# ResizeGrab for the BottomRight edge; the drag configures the
# Browser to the grown size; the bridge resize for the grown rect
# must succeed while the Browser's committed geometry is still
# 800x500; and a capture must prove the page grew inside the new
# rect with nothing outside it and the window unmoved. R9 also pins
# the frame-offset rect assertion explicitly (see the capture
# section): the adopted window lands at the CLIENT origin + rect,
# not the frame origin + rect. Growth is proven by the capture, not
# by the committed-size log (see the commit-observation block
# below): Chromium's set_window_geometry saturates at 784x338 after
# the first grow, so no new SURFACE COMMITTED line can show a
# second growth even though the pixels do.
# Gated on R1/R2 (the rect origin + Chromium commit baseline) and on
# the pointer-shift calibration: the corner zone is only 8 px, so
# the aim must add the calibration shift, as in R6/R7.
if [ "$R2_OK" != 1 ] || [ "$R1_OK" != 1 ] || [ "$CAL_OK" != 1 ]; then
    ledger_fail "R9" "blocked: R1/R2/calibration did not establish the rect origin, the Chromium baseline, or the pointer shift"
else
R9_OK=1
# The frame rect at R9 start: the Browser client is (ORIGIN_X,
# ORIGIN_Y) 800x500 (committed — the stand-in never commits the
# R8 grow), so the frame is (ORIGIN_X-1, ORIGIN_Y-41, 802, 542)
# and its bottom-right corner zone is the outer 8 px band:
# x in [ORIGIN_X+793, ORIGIN_X+801), y in [ORIGIN_Y+493,
# ORIGIN_Y+501). Press (ORIGIN_X+797, ORIGIN_Y+497) — inside the
# zone, clear of the title-bar button zone and of the content.
R9_PRESS_X=$((ORIGIN_X + 797)); R9_PRESS_Y=$((ORIGIN_Y + 497))
R9_DX=200; R9_DY=140
# Baseline: the red count and Chromium's committed size before the
# drag, so the growth assertions compare against the R8-restored
# rect (800x348), not against R2's narrowed rect.
R9_COUNT_BEFORE=""
if capture_png; then
    R9_BASE_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL 0 0 $OUT_W $OUT_H)"
    R9_COUNT_BEFORE="$(scan_value "$R9_BASE_SCAN" count)"
    echo "real-chromium-adoption-check: R9: baseline red count=$R9_COUNT_BEFORE (rect 800x348)"
    [ "${R9_COUNT_BEFORE:-0}" -gt 100000 ] 2>/dev/null \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: baseline red count $R9_COUNT_BEFORE is not above 100000 — the adopted page is not where R8 left it" >&2; }
else
    R9_OK=0
    echo "real-chromium-adoption-check: R9: baseline capture failed" >&2
fi
R9_BEFORE_SIZE="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" 2>/dev/null | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
# Settle: Chromium's commit for R8's restore configure (800x348)
# may still be in flight when the baseline capture returns — read
# again after 2 s so the baseline is the settled size, not a stale
# R8-drag size a late restore commit would then "change" without
# any real growth.
sleep 2
R9_BEFORE_SIZE="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" 2>/dev/null | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
[ -n "$R9_BEFORE_SIZE" ] \
    || { R9_OK=0; echo "real-chromium-adoption-check: R9: no committed size for the Chromium surface before the drag" >&2; }
echo "real-chromium-adoption-check: R9: chromium committed size before the drag=${R9_BEFORE_SIZE:-unknown}"
# Counts before the press: the ResizeGrab marker must be NEW (R8's
# client-requested resize already logged one), and the press must
# not reach the Browser stand-in at all.
R9_GRABS_BEFORE="$(log_count "$COMPOSITOR_LOG" "RESIZE GRAB START")"
R9_PTRBTN_BEFORE="$(log_count "$BROWSER_LOG" "PTR BUTTON")"
R9_RESREQ_BEFORE="$(log_count "$BROWSER_LOG" "RESIZE REQUESTED")"
if [ "$R9_OK" = 1 ]; then
    # The aim adds the calibration shift, as in R6/R7; the press
    # point itself stays in compositor (output) coordinates.
    ptr_move $((R9_PRESS_X + SHIFT_X)) $((R9_PRESS_Y + SHIFT_Y)); sleep 0.3
    xdotool mousedown 1; sleep 0.3
    for step in 1 2 3 4 5; do
        ptr_move $((R9_PRESS_X + SHIFT_X + R9_DX * step / 5)) $((R9_PRESS_Y + SHIFT_Y + R9_DY * step / 5)); sleep 0.2
    done
    R9_DEADLINE=$((SECONDS + TIMEOUT))
    while [ "$SECONDS" -lt "$R9_DEADLINE" ]; do
        grep -q "M1CLIENT toplevel configure size=${R9_W}x${R9_H}" "$BROWSER_LOG" 2>/dev/null && break
        sleep 0.2
    done
    grep -q "M1CLIENT toplevel configure size=${R9_W}x${R9_H}" "$BROWSER_LOG" 2>/dev/null \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: the frame-corner drag never configured the Browser to ${R9_W}x${R9_H}" >&2; }
fi
# Release the grab however the drag went — the adopted rect must
# already be the grown size; no further input follows.
xdotool mouseup 1; sleep 0.3
if [ "$R9_OK" = 1 ]; then
    R9_GRABS_AFTER="$(log_count "$COMPOSITOR_LOG" "RESIZE GRAB START")"
    [ "${R9_GRABS_AFTER:-0}" -gt "${R9_GRABS_BEFORE:-0}" ] 2>/dev/null \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: no new RESIZE GRAB START marker after the frame-corner press (before=$R9_GRABS_BEFORE after=$R9_GRABS_AFTER)" >&2; }
    R9_GRAB_LAST="$(log_last "$COMPOSITOR_LOG" "RESIZE GRAB START")"
    echo "$R9_GRAB_LAST" | grep -q "edges=BottomRight" \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: latest RESIZE GRAB START is not a BottomRight grab: $R9_GRAB_LAST" >&2; }
    echo "real-chromium-adoption-check: R9: latest resize grab: $R9_GRAB_LAST"
    # The frame claimed the press: the Browser stand-in saw no
    # button and issued no client resize request of its own.
    R9_PTRBTN_AFTER="$(log_count "$BROWSER_LOG" "PTR BUTTON")"
    R9_RESREQ_AFTER="$(log_count "$BROWSER_LOG" "RESIZE REQUESTED")"
    [ "${R9_PTRBTN_AFTER:-0}" = "${R9_PTRBTN_BEFORE:-0}" ] 2>/dev/null \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: the frame-corner press reached the Browser client (PTR BUTTON before=$R9_PTRBTN_BEFORE after=$R9_PTRBTN_AFTER) — the frame did not claim it" >&2; }
    [ "${R9_RESREQ_AFTER:-0}" = "${R9_RESREQ_BEFORE:-0}" ] 2>/dev/null \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: the Browser stand-in issued a resize request of its own (RESIZE REQUESTED before=$R9_RESREQ_BEFORE after=$R9_RESREQ_AFTER) — the corner press took the client path, not the frame path" >&2; }
fi
if [ "$R9_OK" = 1 ]; then
    R9_RESIZE_REPLY="$(bridge_req "{\"v\": 1, \"op\": \"resize\", \"session\": \"$BROWSER_SESSION\", \"rect\": {\"x\": $RECT_X, \"y\": $RECT_Y, \"w\": $R9_RECT_W, \"h\": $R9_RECT_H}}")" || R9_RESIZE_REPLY=""
    echo "$R9_RESIZE_REPLY" | grep -q '"ok": *true' \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: resize to the grown rect not ok: $R9_RESIZE_REPLY" >&2; }
    grep -q "ADOPTION RESIZED session=$BROWSER_SESSION size=${R9_RECT_W}x${R9_RECT_H} rect=$RECT_X,$RECT_Y,$R9_RECT_W,$R9_RECT_H" "$COMPOSITOR_LOG" \
        || { R9_OK=0; echo "real-chromium-adoption-check: R9: ADOPTION RESIZED marker missing for the grown rect" >&2; }
fi
if [ "$R9_OK" = 1 ]; then
    # Commit observation only, NOT a verdict: Chromium's committed
    # geometry does not track a second resize. The evidence from
    # the first CI run of this case (run 46388645509): R8's grow
    # logged 784x338 while its capture proved the page 885 px wide,
    # and R8's restore then changed the rendered pixels (red
    # 289285 -> 193785) with NO new SURFACE COMMITTED line at all —
    # Chromium's set_window_geometry saturates at 784x338 after
    # the first grow, so a wait for a different committed size can
    # never pass here, even though the configure reached Chromium
    # and the pixels follow it. Wait briefly (15 s) and log what
    # arrives; the capture below is the growth proof.
    R9_COMMITTED=0
    R9_SIZE="$R9_BEFORE_SIZE"
    R9_DEADLINE=$((SECONDS + 15))
    while [ "$SECONDS" -lt "$R9_DEADLINE" ]; do
        R9_LAST="$(grep "SURFACE COMMITTED id=$CHROMIUM_SURFACE " "$COMPOSITOR_LOG" 2>/dev/null | tail -1 | grep -o "size=[0-9]*x[0-9]*" | cut -d= -f2)"
        if [ -n "$R9_LAST" ] && [ "$R9_LAST" != "$R9_BEFORE_SIZE" ]; then R9_COMMITTED=1; R9_SIZE="$R9_LAST"; break; fi
        sleep 0.5
    done
    if [ "$R9_COMMITTED" = 1 ]; then
        echo "real-chromium-adoption-check: R9: chromium committed size=${R9_SIZE} (before ${R9_BEFORE_SIZE})"
    else
        echo "real-chromium-adoption-check: R9: no new SURFACE COMMITTED line within 15 s (before ${R9_BEFORE_SIZE}) — Chromium's geometry log does not track a second resize; the capture below is the growth proof"
    fi
fi
sleep 2
if [ "$R9_OK" = 1 ]; then
    if capture_png; then
        R9_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $R9_RECT_W $R9_RECT_H)"
        R9_COUNT="$(scan_value "$R9_SCAN" count)"
        R9_OUTSIDE="$(scan_value "$R9_SCAN" outside)"
        R9_BBOX="$(scan_bbox "$R9_SCAN")"
        R9_GRAY="$(pngcheck "$CAPTURE_PNG" scan $TITLEBAR_R $TITLEBAR_G $TITLEBAR_B $TITLEBAR_TOL $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $R9_RECT_W $R9_RECT_H)"
        R9_GRAY_OUTSIDE="$(scan_value "$R9_GRAY" outside)"
        R9_GRAY_BBOX="$(scan_bbox "$R9_GRAY")"
        R9_WHITE="$(pngcheck "$CAPTURE_PNG" scan $INFOBAR_R $INFOBAR_G $INFOBAR_B 0 $((ORIGIN_X + RECT_X)) $((ORIGIN_Y + RECT_Y)) $R9_RECT_W $R9_RECT_H $ORIGIN_Y)"
        R9_WHITE_OUTSIDE="$(scan_value "$R9_WHITE" outside)"
        R9_WHITE_BBOX="$(scan_bbox "$R9_WHITE")"
        echo "real-chromium-adoption-check: R9: red count=$R9_COUNT (before=$R9_COUNT_BEFORE) outside=$R9_OUTSIDE bbox=$R9_BBOX"
        # The page grew: red count above the pre-drag baseline and
        # large, nothing red/titlebar/infobar outside the grown
        # rect, and the grown area (x 950, beyond the old 800
        # width) is red.
        { [ "${R9_COUNT:-0}" -gt "${R9_COUNT_BEFORE:-0}" ] && [ "${R9_COUNT:-0}" -gt 100000 ]; } 2>/dev/null \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: red count $R9_COUNT is not above the pre-drag $R9_COUNT_BEFORE and above 100000" >&2; }
        [ "${R9_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: $R9_OUTSIDE red pixels outside the grown rect" >&2; }
        [ "${R9_GRAY_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: $R9_GRAY_OUTSIDE titlebar pixels outside the grown rect" >&2; }
        [ "${R9_WHITE_OUTSIDE:-1}" = "0" ] 2>/dev/null \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: $R9_WHITE_OUTSIDE infobar pixels outside the grown rect" >&2; }
        R9_MINX=""; R9_MINY=""
        for B in "$R9_BBOX" "$R9_GRAY_BBOX" "$R9_WHITE_BBOX"; do
            BX="$(bbox_field "$B" 1)"; BY="$(bbox_field "$B" 2)"
            [ -n "$BX" ] || continue
            [ -z "$R9_MINX" ] || [ "$BX" -lt "$R9_MINX" ] && R9_MINX="$BX"
            [ -z "$R9_MINY" ] || [ "$BY" -lt "$R9_MINY" ] && R9_MINY="$BY"
        done
        echo "real-chromium-adoption-check: R9: window union-min=($R9_MINX,$R9_MINY) rect origin=($((ORIGIN_X + RECT_X)),$((ORIGIN_Y + RECT_Y)))"
        { within_tol "${R9_MINX:-9999}" $((ORIGIN_X + RECT_X)) 2 && within_tol "${R9_MINY:-9999}" $((ORIGIN_Y + RECT_Y)) 2; } \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: window moved on the grown resize (union-min ($R9_MINX,$R9_MINY))" >&2; }
        # The frame-offset rect assertion: the window starts at the
        # CLIENT origin + rect, not the frame origin + rect. The
        # frame origin is (ORIGIN_X-1, ORIGIN_Y-41) — the 1 px
        # border and the 41 px title bar above the client — so the
        # union-min minus the rect origin must be (1, 41), not
        # (0, 0): the title bar sits above the rect and does not
        # shift it.
        R9_OFF_X=$((${R9_MINX:-9999} - RECT_X)); R9_OFF_Y=$((${R9_MINY:-9999} - RECT_Y))
        echo "real-chromium-adoption-check: R9: union-min minus rect origin=($R9_OFF_X,$R9_OFF_Y), want the client-origin offset (1,41), not the frame-origin offset (0,0)"
        { within_tol "${R9_OFF_X:-9999}" 1 2 && within_tol "${R9_OFF_Y:-9999}" 41 2; } \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: window does not land at the client origin + rect (offset ($R9_OFF_X,$R9_OFF_Y), want (1,41) ±2)" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 950)) $((ORIGIN_Y + 326)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: grown area (x 950) is not red" >&2; }
        pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 300)) $((ORIGIN_Y + 326)) $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL \
            || { R9_OK=0; echo "real-chromium-adoption-check: R9: kept half of the rect is not red" >&2; }
    else
        R9_OK=0
        echo "real-chromium-adoption-check: R9: capture after the grown resize failed" >&2
    fi
fi
if [ "$R9_OK" = 1 ]; then
    ledger_pass "R9 frame-corner resize: BottomRight ResizeGrab from the frame corner (no press reached the client), Browser configured to ${R9_W}x${R9_H} while committed stayed 800x500, bridge resize to the grown rect accepted, page grew inside the new rect (red $R9_COUNT vs baseline $R9_COUNT_BEFORE; committed size ${R9_SIZE:-unknown}), window unmoved at the client origin + rect (offset (1,41), not the frame origin)"
else
    ledger_fail "R9" "see failures above"
fi
fi

# --- R3: Chromium death empties the content area -------------------------------
R3_OK=1
kill -TERM "$CHROMIUM_PID" 2>/dev/null || R3_OK=0
wait_for "$COMPOSITOR_LOG" "ADOPTION CHROMIUM DIED session=$BROWSER_SESSION chromium=$CHROMIUM_SURFACE pid=$CHROMIUM_PID" "ADOPTION CHROMIUM DIED" \
    || R3_OK=0
bridge_event_wait '"event": *"chromium_died"' "chromium_died bridge event" \
    || { R3_OK=0; echo "real-chromium-adoption-check: R3: no chromium_died event on the Runtime connection" >&2; }
sleep 1
if capture_png; then
    R3_SCAN="$(pngcheck "$CAPTURE_PNG" scan $PAGE_R $PAGE_G $PAGE_B $PAGE_TOL 0 0 $OUT_W $OUT_H)"
    R3_COUNT="$(scan_value "$R3_SCAN" count)"
    echo "real-chromium-adoption-check: R3: red count after death=$R3_COUNT"
    [ "${R3_COUNT:-1}" = "0" ] 2>/dev/null \
        || { R3_OK=0; echo "real-chromium-adoption-check: R3: $R3_COUNT red pixels remain after Chromium died" >&2; }
    pngcheck "$CAPTURE_PNG" pixel-near $((ORIGIN_X + 300)) $((ORIGIN_Y + 326)) $CONTENT_R $CONTENT_G $CONTENT_B 0 \
        || { R3_OK=0; echo "real-chromium-adoption-check: R3: content area did not empty back to the Browser content colour" >&2; }
else
    R3_OK=0
    echo "real-chromium-adoption-check: R3: capture after Chromium death failed" >&2
fi
PING_REPLY="$(bridge_req '{"v": 1, "op": "ping"}')" || PING_REPLY=""
echo "$PING_REPLY" | grep -q '"ok": *true' \
    || { R3_OK=0; echo "real-chromium-adoption-check: R3: bridge ping after Chromium death failed: $PING_REPLY" >&2; }
kill -0 "$BROWSER_PID" 2>/dev/null \
    || { R3_OK=0; echo "real-chromium-adoption-check: R3: Browser stand-in died with Chromium" >&2; }
kill -0 "$COMPOSITOR_PID" 2>/dev/null \
    || { R3_OK=0; echo "real-chromium-adoption-check: R3: compositor died with Chromium" >&2; }
if [ "$R3_OK" = 1 ]; then
    ledger_pass "R3 Chromium death: chromium_died event + marker, content area emptied, Browser + compositor alive"
else
    ledger_fail "R3" "see failures above"
fi

# --- R4: clean shutdown, no orphans --------------------------------------------
R4_OK=1
CLOSE_REPLY="$(bridge_req "{\"v\": 1, \"op\": \"close\", \"session\": \"$BROWSER_SESSION\"}")" || CLOSE_REPLY=""
echo "$CLOSE_REPLY" | grep -q '"ok": *true' \
    || { R4_OK=0; echo "real-chromium-adoption-check: R4: bridge close failed: $CLOSE_REPLY" >&2; }
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$BROWSER_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
kill -0 "$BROWSER_PID" 2>/dev/null && { R4_OK=0; echo "real-chromium-adoption-check: R4: Browser stand-in did not exit after bridge close" >&2; }
kill -TERM "$COMPOSITOR_PID"
deadline=$((SECONDS + TIMEOUT))
while kill -0 "$COMPOSITOR_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
kill -0 "$COMPOSITOR_PID" 2>/dev/null && fail "compositor did not exit on SIGTERM"
wait "$COMPOSITOR_PID"
COMPOSITOR_STATUS=$?
[ "$COMPOSITOR_STATUS" -eq 0 ] \
    || { R4_OK=0; echo "real-chromium-adoption-check: R4: compositor exited with status $COMPOSITOR_STATUS, not 0" >&2; }
grep -q "SEVYN SHUTDOWN clean" "$COMPOSITOR_LOG" \
    || { R4_OK=0; echo "real-chromium-adoption-check: R4: missing SHUTDOWN clean marker" >&2; }
if pgrep -x chrome >/dev/null 2>&1; then
    R4_OK=0
    echo "real-chromium-adoption-check: R4: chrome processes remain after shutdown" >&2
fi
if pgrep -f "sevyn-test-clien[t]" >/dev/null 2>&1; then
    R4_OK=0
    echo "real-chromium-adoption-check: R4: test client processes remain after shutdown" >&2
fi
if [ "$R4_OK" = 1 ]; then
    ledger_pass "R4 clean shutdown, no orphans"
else
    ledger_fail "R4" "see failures above"
fi

echo "real-chromium-adoption-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "real-chromium-adoption-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "real-chromium-adoption-check: PASS — real Chromium adopted into the Browser rect (pixels inside, clipped, no second window), resized via compositor configure, grown live by a resize drag, grown live again by a frame-corner resize drag with the window at the client origin + rect, cursor image named over the adopted page, pointer accurate within 1 px, scrollbar drag scrolls the page, death empties the content area"
