#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# window-policy-check.sh — the window switcher + overview + workspaces
# check (Phase C6).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C6 policy with two real Wayland clients
# (window-policy-client.c — A red, B blue, 640x480 each) against the
# nested backend's single output (1280x800, SEVYN-1):
#
#   1. workspace-list  one workspace, current 0, windows [A, B].
#   2. workspace-switch to 1 creates it (empty, current 1); both
#      windows unmap (screencopy: no red, no blue) and the seat
#      focus clears — a key sent on the empty workspace logs
#      focus=(none), so a hidden window is not receiving keys.
#   3. workspace-switch back to 0 prunes the empty workspace 1 (the
#      list is one workspace again), both windows remap at their
#      saved locations (red + blue back), and focus returns to the
#      topmost window (B).
#   4. workspace-move-window moves B to 1 (blue gone, red stays; the
#      list is ws0=[A], ws1=[B]) and back to 0.
#   5. errors          a negative index / a missing index give
#      "malformed request"; an unknown session gives "unknown window".
#   6. alt-tab         one Alt+Tab opens the switcher (windows mode)
#      and releases to commit: focus moves to B (its configure
#      gains activated=1), "SWITCHER OPEN mode=windows" +
#      "SWITCHER COMMIT" in the log. (Focus is A here — moving B
#      away in case 4 moved focus to A — so MRU is [A, B] and the
#      2nd item, B, is selected.)
#   7. alt-tab-advance Alt held, Tab, Tab, release: the second Tab
#      advances ("SWITCHER SELECT" in the log) and the release
#      commits.
#   8. alt-tab-cancel  Alt held, Tab, Esc, release: "SWITCHER
#      CANCEL" in the log, no commit after it, focus stays on B.
#   9. super-tab       one Cmd+Tab opens the switcher (apps mode —
#      A and B are different apps) and releases to commit: focus
#      moves to A, "SWITCHER OPEN mode=apps" in the log.
#  10. overview-open   F3 opens the overview: "OVERVIEW OPEN" in the
#      log, and a screencopy shows the dim (A's red at (25,281) is
#      dimmed, not full red) with A's live thumbnail red at (300,386).
#  11. overview-pick   clicking B's thumbnail picks it: "OVERVIEW
#      PICK" in the log, B gains activation, and the next screencopy
#      shows full red again (the dim is gone).
#  12. overview-toggle F3 opens, F3 closes ("OVERVIEW OPEN" then
#      "OVERVIEW CLOSE" in the log).
#
# Coordinates: A is the first window, its client at (1,41); B cascades
# by 48, its client at (49,89). Both are 640x480, so (25,281) is A-only
# (red) and (665,329) is B-only (blue). The overview grid for two
# windows is 2 columns x 1 row: cell 0 (A) at (56,48), cell 1 (B) at
# (656,48), each 584x704; the thumbnails are 584x438 centred in them,
# so A's thumbnail centre is (300,386). The script's mousemove_to
# converts compositor points to X points: the nested compositor window
# is a Wayland surface inside Weston's single X window, so xdotool
# coordinates are X coordinates — Weston's title bar over the
# compositor content shifts Y by +30 (measured 2026-12-04, see
# capture-check.sh; no X shift).
#
# What this check does NOT prove: the three-finger swipe (winit
# delivers no touch — the GF65 + a real trackpad is the proof, owed
# after merge), live thumbnails at 60 fps on a real display, or the
# overview drag (pointer drag to an edge — same GF65 proof). The
# switcher/overview chrome is proven here only through the markers
# and the screencopy pixels, not through a visual inspection.
#
# The parent stack is the same as window-ops-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/window-policy-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_WINDOW_POLICY_CLIENT_SRC path to window-policy-client.c
#                          (default: compositor/tests/window-policy-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   WINDOW_POLICY_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_WINDOW_POLICY_CLIENT_SRC:-compositor/tests/window-policy-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${WINDOW_POLICY_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-window-policy-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "window-policy-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "window-policy-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "window-policy-check: FAIL: $*" >&2
    echo "window-policy-check: --- $COMPOSITOR_LOG1 ---" >&2
    cat "$COMPOSITOR_LOG1" >&2 || true
    echo "window-policy-check: --- $COMPOSITOR_ERR1 ---" >&2
    tail -20 "$COMPOSITOR_ERR1" >&2 || true
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-window-policy-clien[t]" 2>/dev/null || true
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
# occurrence. The plain wait_for matches stale lines.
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

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + 30 ))"
}

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
command -v gcc >/dev/null || fail "gcc not found"
command -v wayland-scanner >/dev/null || fail "wayland-scanner not found"
command -v python3 >/dev/null || fail "python3 not found"
command -v xdotool >/dev/null || fail "xdotool not found (the switcher/overview cases drive keys + pointer with it)"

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

# wslist.py <json>: the workspace-list reply as one flat line —
# "current=<n> ws0=<id,id> ws1=<id>" — so the check can compare it
# with check_eq without parsing JSON in bash. The reply carries the
# list twice: `workspaces` is the nested WorkspaceList
# {"workspaces": [...], "current": N} and `current` is the top-level
# index — both carry the same value.
cat >"$WORK/wslist.py" <<'PYEOF'
import json
import sys

d = json.loads(sys.argv[1])
ws = d.get("workspaces", {})
if isinstance(ws, dict):
    lst = ws.get("workspaces", [])
    current = d.get("current", ws.get("current", ""))
else:
    lst = ws
    current = d.get("current", "")
parts = ["current=%s" % current]
for w in lst:
    parts.append("ws%d=%s" % (w["index"], ",".join(str(i) for i in w["windows"])))
print(" ".join(parts))
PYEOF

wslist() {
    python3 "$WORK/wslist.py" "$1"
}

# --- Bridge helper ----------------------------------------------------------
# bridge.py <socket> <raw-line>: send one request line, print the reply
# line (waits up to 10 s). Exits 1 with "EOF (no reply)" when the peer
# closes without answering. Async events (no "ok" field, e.g. the
# `workspace-changed` event a switch queues) are skipped — the reply is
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

# pixel_rgb <png> <x> <y>: print "r g b" (or fail).
pixel_rgb() {
    python3 "$WORK/pixel.py" "$1" "$2" "$3"
}

# pixel_is_red <png> <x> <y> <case> <what>: the pixel is A's red.
pixel_is_red() {
    local rgb r g b
    rgb="$(pixel_rgb "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    if [ "$r" -lt 200 ] || [ "$g" -gt 50 ] || [ "$b" -gt 50 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected red, got ($r,$g,$b)"
        return 1
    fi
    return 0
}

# pixel_is_blue <png> <x> <y> <case> <what>: the pixel is B's blue.
pixel_is_blue() {
    local rgb r g b
    rgb="$(pixel_rgb "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    if [ "$b" -lt 200 ] || [ "$r" -gt 50 ] || [ "$g" -gt 50 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected blue, got ($r,$g,$b)"
        return 1
    fi
    return 0
}

# pixel_not_red <png> <x> <y> <case> <what>: the pixel is not A's red.
pixel_not_red() {
    local rgb r
    rgb="$(pixel_rgb "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"
    if [ "$r" -ge 200 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected the window gone, pixel still red ($rgb)"
        return 1
    fi
    return 0
}

# pixel_not_blue <png> <x> <y> <case> <what>: the pixel is not B's blue.
pixel_not_blue() {
    local rgb b
    rgb="$(pixel_rgb "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    b="${rgb##* }"
    if [ "$b" -ge 200 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected the window gone, pixel still blue ($rgb)"
        return 1
    fi
    return 0
}

# pixel_is_dimmed_red <png> <x> <y> <case> <what>: the pixel is A's red
# under the overview dim (black at alpha 140 over red 255 -> ~115, so
# the band 80..170 allows for blending + rounding, but not full red
# and not gone).
pixel_is_dimmed_red() {
    local rgb r g b
    rgb="$(pixel_rgb "$1" "$2" "$3")" || {
        CASE_FAIL=1
        ledger_fail "$4" "$5: pixel read failed"
        return 1
    }
    r="${rgb%% *}"; rgb="${rgb#* }"; g="${rgb%% *}"; b="${rgb##* }"
    if [ "$r" -lt 80 ] || [ "$r" -gt 170 ] || [ "$g" -gt 50 ] || [ "$b" -gt 50 ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: expected dimmed red, got ($r,$g,$b)"
        return 1
    fi
    return 0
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
gcc -o "$WORK/sevyn-window-policy-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "window-policy client build failed"

# --- Parent stack -----------------------------------------------------------
# start_stack <boot-dir> <display-number>: Xvfb -> Weston -> nested
# compositor. Sets RUNTIME_DIR, COMPOSITOR_LOG, COMPOSITOR_ERR,
# COMPOSITOR_PID.
#
# Weston gets a minimal config moving its binding modifier from Super
# to Ctrl: Weston's desktop shell binds Super+Tab to its own task
# switcher and swallows the Tab press (and the Super release) — the
# nested compositor never sees the C6 Cmd+Tab trigger. With the
# modifier moved to Ctrl, Super+Tab passes through untouched. The
# check sends no Ctrl+Tab (and no Ctrl+arrows), so nothing else in
# it collides with Weston's Ctrl bindings.
start_stack() {
    local boot_dir="$1" display_number="$2"
    RUNTIME_DIR="$boot_dir/run"
    COMPOSITOR_LOG="$boot_dir/compositor.log"
    COMPOSITOR_ERR="$boot_dir/compositor.err"
    printf '[shell]\nbinding-modifier=ctrl\n' > "$boot_dir/weston.ini"
    export DISPLAY=":$display_number"
    export XDG_RUNTIME_DIR="$RUNTIME_DIR"
    Xvfb ":$display_number" -screen 0 1280x800x24 >"$boot_dir/xvfb.log" 2>&1 &
    echo $! >"$boot_dir/xvfb.pid"
    sleep 2
    kill -0 "$(cat "$boot_dir/xvfb.pid")" 2>/dev/null || fail "Xvfb failed to start (see $boot_dir/xvfb.log)"
    weston --backend=x11-backend.so --socket=wayland-1 --width=1280 --height=800 \
        --config="$boot_dir/weston.ini" \
        >"$boot_dir/weston.log" 2>&1 &
    echo $! >"$boot_dir/weston.pid"
    local deadline=$((SECONDS + TIMEOUT))
    while [ ! -S "$RUNTIME_DIR/wayland-1" ] && [ "$SECONDS" -lt "$deadline" ]; do sleep 0.2; done
    [ -S "$RUNTIME_DIR/wayland-1" ] || fail "weston socket never appeared (see $boot_dir/weston.log)"
    WAYLAND_DISPLAY=wayland-1 "$COMPOSITOR_BIN" --socket sevyn-nested-test --size 1280x800 \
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

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- The two windows ---------------------------------------------------------
A_LOG="$WORK/boot1/a.log"
B_LOG="$WORK/boot1/b.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-policy-client" red sevyn.window-a "Window A" \
    >"$A_LOG" 2>&1 &
A_PID=$!
echo "$A_PID" >"$WORK/boot1/a.pid"
wait_for "$A_LOG" "WINDOW-POLICY READY pid=$A_PID color=red" "A READY"
A_SESSION="runtime:$A_PID"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-window-policy-client" blue sevyn.window-b "Window B" \
    >"$B_LOG" 2>&1 &
B_PID=$!
echo "$B_PID" >"$WORK/boot1/b.pid"
wait_for "$B_LOG" "WINDOW-POLICY READY pid=$B_PID color=blue" "B READY"
B_SESSION="runtime:$B_PID"
sleep 1

# The surface ids, for the workspace-list comparisons.
A_ID="$(jget "$(bridge1 "{\"v\": 1, \"op\": \"window-status\", \"session\": \"$A_SESSION\"}")" window surface_id)"
B_ID="$(jget "$(bridge1 "{\"v\": 1, \"op\": \"window-status\", \"session\": \"$B_SESSION\"}")" window surface_id)"
[ -n "$A_ID" ] && [ -n "$B_ID" ] || fail "surface ids missing (A=$A_ID B=$B_ID)"

# --- 1. workspace-list -------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-list\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "workspace-list" "list ok"
check_eq "$(wslist "$REPLY")" "current=0 ws0=$A_ID,$B_ID" "workspace-list" "one workspace, current 0, [A, B]"
end_case "workspace-list"

# --- 2. workspace-switch to 1 (creates it; both windows unmap) ---------------
begin_case
BEFORE_NONE="$(count_matches "$COMPOSITOR_LOG1" "focus=(none)")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-switch\", \"index\": 1}")"
check_eq "$(jget "$REPLY" ok)" "true" "workspace-switch" "switch ok"
check_eq "$(wslist "$REPLY")" "current=1 ws0=$A_ID,$B_ID ws1=" "workspace-switch" "created workspace 1, current 1"
# The empty workspace clears the seat focus — the hidden windows must
# not keep receiving keys. Smithay never calls `focus_changed` on a
# clear (it only calls `old_focus.leave()`), so there is no
# "surface=(none)" marker to wait for; the proof is a key event's
# focus label instead — send a harmless letter key and read the
# KEY line it logs.
xdotool key a
wait_for_new "$COMPOSITOR_LOG1" "focus=(none)" "$BEFORE_NONE" "a key on the empty workspace sees no focus"
sleep 1
capture1 "$WORK/boot1/ws1.png"
pixel_not_red "$WORK/boot1/ws1.png" 25 281 "workspace-switch" "A unmapped on workspace 1"
pixel_not_blue "$WORK/boot1/ws1.png" 665 329 "workspace-switch" "B unmapped on workspace 1"
end_case "workspace-switch"

# --- 3. workspace-switch back to 0 (prunes empty workspace 1) ---------------
begin_case
BEFORE_B="$(count_matches "$COMPOSITOR_LOG1" "FOCUS KEYBOARD surface=$B_ID")"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-switch\", \"index\": 0}")"
check_eq "$(jget "$REPLY" ok)" "true" "workspace-switch-back" "switch ok"
check_eq "$(wslist "$REPLY")" "current=0 ws0=$A_ID,$B_ID" "workspace-switch-back" "empty workspace 1 pruned, one workspace again"
# Focus returns to the topmost window of the workspace (B, mapped
# last, on top).
wait_for_new "$COMPOSITOR_LOG1" "FOCUS KEYBOARD surface=$B_ID" "$BEFORE_B" "focus back on B (the topmost window)"
sleep 1
capture1 "$WORK/boot1/ws0.png"
pixel_is_red "$WORK/boot1/ws0.png" 25 281 "workspace-switch-back" "A remapped on workspace 0"
pixel_is_blue "$WORK/boot1/ws0.png" 665 329 "workspace-switch-back" "B remapped on workspace 0"
end_case "workspace-switch-back"

# --- 4. workspace-move-window (B to 1 and back) ------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-move-window\", \"session\": \"$B_SESSION\", \"index\": 1}")"
check_eq "$(jget "$REPLY" ok)" "true" "workspace-move-window" "move ok"
check_eq "$(wslist "$REPLY")" "current=0 ws0=$A_ID ws1=$B_ID" "workspace-move-window" "B moved to workspace 1"
sleep 1
capture1 "$WORK/boot1/moved.png"
pixel_is_red "$WORK/boot1/moved.png" 25 281 "workspace-move-window" "A stays on workspace 0"
pixel_not_blue "$WORK/boot1/moved.png" 665 329 "workspace-move-window" "B gone from workspace 0"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-move-window\", \"surface_id\": $B_ID, \"index\": 0}")"
check_eq "$(jget "$REPLY" ok)" "true" "workspace-move-window" "move back ok"
check_eq "$(wslist "$REPLY")" "current=0 ws0=$A_ID,$B_ID ws1=" "workspace-move-window" "B back on workspace 0 (ws1 empty, kept until a switch)"
sleep 1
capture1 "$WORK/boot1/moved-back.png"
pixel_is_blue "$WORK/boot1/moved-back.png" 665 329 "workspace-move-window" "B back on workspace 0"
end_case "workspace-move-window"

# --- 5. errors ----------------------------------------------------------------
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-switch\", \"index\": -1}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "negative index not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "errors" "negative index error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-switch\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "missing index not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "errors" "missing index error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-move-window\", \"session\": \"runtime:999999\", \"index\": 1}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "unknown session not ok"
check_eq "$(jget "$REPLY" error)" "unknown window" "errors" "unknown session error"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-move-window\", \"session\": \"$B_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "errors" "move without index not ok"
check_eq "$(jget "$REPLY" error)" "malformed request" "errors" "move without index error"
end_case "errors"

# --- 6. alt-tab (open + commit on release) ------------------------------------
# Moving B away in case 4 moved focus to A (and moving it back does
# not restore focus), so focus is A and MRU is [A, B]: one Alt+Tab
# opens the switcher with B selected (2nd in MRU) and the Alt release
# commits it — B gains activation.
begin_case
BEFORE_B="$(count_matches "$B_LOG" "activated=1")"
BEFORE_OPEN="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER OPEN mode=windows")"
BEFORE_COMMIT="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER COMMIT")"
xdotool key alt+Tab
wait_for_new "$B_LOG" "activated=1" "$BEFORE_B" "B activated by the Alt+Tab commit"
check_contains "$COMPOSITOR_LOG1" "SWITCHER OPEN mode=windows" "alt-tab" "switcher opened in windows mode"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "SWITCHER OPEN mode=windows")" "$((BEFORE_OPEN + 1))" "alt-tab" "one windows-mode open"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "SWITCHER COMMIT")" "$((BEFORE_COMMIT + 1))" "alt-tab" "one commit on release"
end_case "alt-tab"

# --- 7. alt-tab-advance (Tab again before release) -----------------------------
# Focus is B, MRU is [B, A]: Alt+Tab opens with A selected, a second
# Tab advances to B, the release commits B.
begin_case
BEFORE_SELECT="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER SELECT")"
BEFORE_COMMIT="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER COMMIT")"
xdotool keydown alt
xdotool key Tab
sleep 0.3
xdotool key Tab
wait_for_new "$COMPOSITOR_LOG1" "SWITCHER SELECT" "$BEFORE_SELECT" "second Tab advances the selection"
xdotool keyup alt
wait_for_new "$COMPOSITOR_LOG1" "SWITCHER COMMIT" "$BEFORE_COMMIT" "release commits after the advance"
end_case "alt-tab-advance"

# --- 8. alt-tab-cancel (Esc, no commit) ----------------------------------------
# Focus is B, MRU is [B, A]: Alt+Tab opens with A selected, Esc
# cancels, the Alt release commits nothing.
begin_case
BEFORE_CANCEL="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER CANCEL")"
BEFORE_COMMIT="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER COMMIT")"
BEFORE_A="$(count_matches "$A_LOG" "activated=1")"
xdotool keydown alt
xdotool key Tab
sleep 0.3
xdotool key Escape
wait_for_new "$COMPOSITOR_LOG1" "SWITCHER CANCEL" "$BEFORE_CANCEL" "Esc cancels the switcher"
xdotool keyup alt
sleep 1
check_eq "$(count_matches "$COMPOSITOR_LOG1" "SWITCHER COMMIT")" "$BEFORE_COMMIT" "alt-tab-cancel" "no commit after the cancel"
check_eq "$(count_matches "$A_LOG" "activated=1")" "$BEFORE_A" "alt-tab-cancel" "focus stayed on B (A never activated)"
end_case "alt-tab-cancel"

# --- 9. super-tab (apps mode) ---------------------------------------------------
# A and B are different apps, so apps mode has one item per app: focus
# is B, MRU is [B, A], one Cmd+Tab opens with A's app selected and the
# Cmd release commits it — A gains activation.
begin_case
BEFORE_A="$(count_matches "$A_LOG" "activated=1")"
BEFORE_OPEN="$(count_matches "$COMPOSITOR_LOG1" "SWITCHER OPEN mode=apps")"
xdotool key super+Tab
wait_for_new "$A_LOG" "activated=1" "$BEFORE_A" "A activated by the Cmd+Tab commit"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "SWITCHER OPEN mode=apps")" "$((BEFORE_OPEN + 1))" "super-tab" "one apps-mode open"
end_case "super-tab"

# --- 10. overview-open (F3: dim + live thumbnail pixels) -------------------------
begin_case
BEFORE_OPEN="$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW OPEN")"
xdotool key F3
wait_for_new "$COMPOSITOR_LOG1" "OVERVIEW OPEN" "$BEFORE_OPEN" "overview opened on F3"
sleep 1
capture1 "$WORK/boot1/overview.png"
pixel_is_dimmed_red "$WORK/boot1/overview.png" 25 281 "overview-open" "A's red dimmed under the overview"
pixel_is_red "$WORK/boot1/overview.png" 300 386 "overview-open" "A's live thumbnail is red"
end_case "overview-open"

# --- 11. overview-pick (click B's thumbnail) ---------------------------------------
# B's thumbnail centre is (948,386) — clicking it picks B (A holds
# focus now), the overview closes, and the dim is gone.
begin_case
BEFORE_B="$(count_matches "$B_LOG" "activated=1")"
BEFORE_PICK="$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW PICK")"
mousemove_to 948 386
xdotool click 1
wait_for_new "$B_LOG" "activated=1" "$BEFORE_B" "B activated by the overview pick"
check_eq "$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW PICK")" "$((BEFORE_PICK + 1))" "overview-pick" "one pick"
sleep 1
capture1 "$WORK/boot1/picked.png"
pixel_is_red "$WORK/boot1/picked.png" 25 281 "overview-pick" "full red again — the dim is gone"
end_case "overview-pick"

# --- 12. overview-toggle (F3 opens, F3 closes) --------------------------------------
begin_case
BEFORE_OPEN="$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW OPEN")"
BEFORE_CLOSE="$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW CLOSE")"
xdotool key F3
wait_for_new "$COMPOSITOR_LOG1" "OVERVIEW OPEN" "$BEFORE_OPEN" "F3 re-opens the overview"
xdotool key F3
wait_for_new "$COMPOSITOR_LOG1" "OVERVIEW CLOSE" "$BEFORE_CLOSE" "F3 closes the overview"
end_case "overview-toggle"

# --- Shutdown ------------------------------------------------------------------
kill "$A_PID" "$B_PID" 2>/dev/null || true
sleep 1
stop_stack "$WORK/boot1"

echo "window-policy-check: $PASS_COUNT passed, $FAIL_COUNT failed"
[ "$FAIL_COUNT" -eq 0 ]
