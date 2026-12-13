#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# global-shortcuts-check.sh — the global shortcuts check (Phase C10).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C10 shortcut table with two real Wayland clients
# (global-shortcuts-client.c — A red + inhibitor, B blue, 640x480
# each) against the nested backend's single output (1280x800, SEVYN-1):
#
#   1. snap-left       Ctrl+Left on B: "WINDOW SNAP" marker, status
#                      x=1 y=41 w=638 h=758 snap="left" (the tiling
#                      check's drag-left geometry).
#   2. snap-right      Ctrl+Right: right-half status (x=641 y=41
#                      w=638 h=758 snap="right").
#   3. snap-up         Ctrl+Up: maximized (Top zone maximizes).
#   4. snap-down       Ctrl+Down on the maximized window restores
#                      it (windowed, right-half geometry); Ctrl+Down
#                      on a snapped window un-snaps it (pre-snap
#                      geometry back); Ctrl+Down on a floating window
#                      takes the bottom half.
#   5. lock-super-l    Super+L: the persistent bridge listener sees
#                      {"event":"lock-requested"} and the log has
#                      "LOCK REQUESTED key=super+l".
#   6. lock-ctrl-cmd-q Ctrl+Super+Q: same event, key=ctrl-super+q.
#   7. conflict-inhibitor
#                      Focus A (its inhibitor is active): Ctrl+Left
#                      reaches A ("KEY evdev=105 state=1" in A's
#                      log), no "WINDOW SNAP" marker, geometry
#                      unchanged. Focus B: Ctrl+Left snaps (the
#                      inhibitor is per-surface).
#   8. conflict-menu   Bridge menu-set for B's session with a File
#                      item shortcut "⌃←": focus B, Ctrl+Left
#                      dispatches the item (gap fill 3 — "MENU
#                      SHORTCUT" marker + menu-picked event, the raw
#                      key does NOT reach B), no snap. menu-clear:
#                      Ctrl+Left snaps again.
#   9. lock-bypass     A focused (inhibitor active): Super+L still
#                      emits "lock-requested" — the lock key bypasses
#                      the conflict rule.
#  10. workspace-chord Ctrl+Cmd+Right switches to workspace 1 (list
#                      current=1, windows unmap); Ctrl+Cmd+Left
#                      back to 0 (Left at workspace 0 is a guarded
#                      no-op). Also proves Ctrl+Left no longer
#                      switches (case 1 snapped instead).
#  11. launcher-super-space
#                      Super+Space: the persistent bridge listener
#                      sees {"event":"launcher-requested"} and the
#                      log has "LAUNCHER REQUESTED key=super+space".
#  12. launcher-bypass-inhibitor
#                      Focus A (its inhibitor is active): Super+Space
#                      still emits "launcher-requested" — the
#                      launcher key bypasses the conflict rule, like
#                      the lock key (case 9).
#  13. conflict-text-input
#                      Bridge text-input-active for B's session:
#                      Ctrl+Left reaches B (KEY in B's log, no
#                      "WINDOW SNAP", geometry unchanged) — the text
#                      field's word jump, not a window snap.
#                      text-input-active off: Ctrl+Left snaps again.
#  15. screenshot-print
#                      Print: the persistent bridge listener sees
#                      {"event":"screenshot-requested"} and the log
#                      has "SCREENSHOT REQUESTED key=print".
#                      Shift+Print (Sys_Req) does not fire it.
#  16. volume-keys     XF86AudioRaiseVolume / LowerVolume / Mute:
#                      the listener sees {"event":"volume-key",
#                      "key":"up"|"down"|"mute"} and the log has
#                      "VOLUME KEY up" etc. Two raise presses are
#                      two events (key repeat = one step per press).
#  17. brightness-keys XF86MonBrightnessUp / Down: NOT nested-
#                      provable — parent Weston swallows them (its
#                      desktop-shell backlight binding, no modifier).
#                      Unit-tested + GF65 proof owed; see case 17.
#  14. overview-near-miss
#                      Tightening (gap unit 19): the overview key is
#                      exact now — Ctrl+F3 is an app's key, not the
#                      overview's. With B focused, Ctrl+F3 reaches B
#                      (KEY evdev=61 in B's log), no "OVERVIEW OPEN"
#                      marker, geometry unchanged.
#
# Coordinates: A is the first window, its client at (1,41); B cascades
# by 48, its client at (49,89). Both are 640x480, so (25,281) is A-only
# (red) while B sits at the bottom half, and (665,600) is inside B's
# bottom half (1,441)-(1279,799). The clicks are chosen per case
# against B's current geometry — when B is snapped left it covers A
# entirely, so the script un-snaps B (Ctrl+Down) before clicking A.
# Clicking (25,281) focuses A; clicking (665,600) focuses B. The
# mousemove_to helper converts compositor points to X points: the
# nested compositor window is a Wayland surface inside Weston's single
# X window, so xdotool coordinates are X coordinates — Weston's title
# bar over the compositor content shifts Y by +30 (measured 2026-12-04,
# see capture-check.sh; no X shift).
#
# Weston gets a minimal config moving its binding modifier from Super
# to Mod5 (NOT Ctrl, as the window-policy check does): the C10 check
# sends Ctrl+arrows for snap and Super+L for lock, and Weston's
# modifier must be a key the check never sends, or Weston swallows
# the chords before the nested compositor sees them.
#
# What this check does NOT prove: the Shell acting on
# "lock-requested" (a SevynOS-side follow-up — the lock client must
# listen for the event) or on "launcher-requested" (the same shape —
# the Shell must listen for the event and open Spotlight); the lock
# key or Cmd+Space on a real keyboard / GF65 (the nested xdotool path
# proves the keysym + modifier match, not the physical key).
#
# The parent stack is the same as window-ops-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/global-shortcuts-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   SEVYN_GLOBAL_SHORTCUTS_CLIENT_SRC path to global-shortcuts-client.c
#                          (default: compositor/tests/global-shortcuts-client.c)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 98)
#   GLOBAL_SHORTCUTS_TIMEOUT seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
CLIENT_SRC="${SEVYN_GLOBAL_SHORTCUTS_CLIENT_SRC:-compositor/tests/global-shortcuts-client.c}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-98}"
TIMEOUT="${GLOBAL_SHORTCUTS_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-global-shortcuts-check.XXXXXX)"
mkdir -p "$WORK/boot1/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "global-shortcuts-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "global-shortcuts-check: $1: FAIL: $2" >&2
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    pkill -f "sevyn-global-shortcuts-clien[t]" 2>/dev/null || true
    sleep 1
    for pid_file in "$WORK"/boot1/*.pid; do
        [ -f "$pid_file" ] || continue
        kill -9 "$(cat "$pid_file")" 2>/dev/null || true
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "global-shortcuts-check: FAIL: $*" >&2
    echo "global-shortcuts-check: --- $COMPOSITOR_LOG1 ---" >&2
    cat "$COMPOSITOR_LOG1" >&2 || true
    echo "global-shortcuts-check: --- $COMPOSITOR_ERR1 ---" >&2
    tail -20 "$COMPOSITOR_ERR1" >&2 || true
    exit 1
}

# wait_for <file> <pattern> <what>: poll until the pattern appears.
wait_for() {
    local file="$1" pattern="$2" what="$3"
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
# occurrence. The plain wait_for matches stale lines: the caller
# snapshots `before` with count_matches BEFORE the op that triggers
# the event.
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
    fi
    return 0
}

# check_absent_new <file> <pattern> <before> <case> <what>: ledger when
# the pattern occurred more often than at the `before` count — the
# proof that an event did NOT happen (a forwarded key leaves no snap
# marker behind).
check_absent_new() {
    local now
    now="$(count_matches "$1" "$2")"
    if [ "$now" -gt "$3" ]; then
        CASE_FAIL=1
        ledger_fail "$4" "$5: pattern [$2] occurred (was $3, now $now)"
        return 1
    fi
    return 0
}

# --- JSON helpers -----------------------------------------------------------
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

# events.py <socket> <out-file>: hold one bridge connection open and
# append every line the compositor pushes (unsolicited events such as
# `lock-requested`) to the file. Runs in the background from boot, so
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

# --- Build the client -------------------------------------------------------
XDG_SHELL_XML="/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
INHIBIT_XML="/usr/share/wayland-protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml"
if [ ! -f "$XDG_SHELL_XML" ]; then
    XDG_SHELL_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/stable/xdg-shell/xdg-shell.xml 2>/dev/null | head -1)"
fi
if [ ! -f "$INHIBIT_XML" ]; then
    INHIBIT_XML="$(ls ~/.cargo/registry/src/*/wayland-protocols-*/protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml 2>/dev/null | head -1)"
fi
[ -n "$XDG_SHELL_XML" ] && [ -f "$XDG_SHELL_XML" ] || fail "xdg-shell.xml not found"
[ -n "$INHIBIT_XML" ] && [ -f "$INHIBIT_XML" ] || fail "keyboard-shortcuts-inhibit-unstable-v1.xml not found"
wayland-scanner client-header "$XDG_SHELL_XML" "$WORK/xdg-shell-client-protocol.h" \
    || fail "wayland-scanner xdg-shell client-header failed"
wayland-scanner private-code "$XDG_SHELL_XML" "$WORK/xdg-shell-protocol.c" \
    || fail "wayland-scanner xdg-shell private-code failed"
wayland-scanner client-header "$INHIBIT_XML" "$WORK/keyboard-shortcuts-inhibit-unstable-v1-client-protocol.h" \
    || fail "wayland-scanner inhibit client-header failed"
wayland-scanner private-code "$INHIBIT_XML" "$WORK/keyboard-shortcuts-inhibit-unstable-v1-protocol.c" \
    || fail "wayland-scanner inhibit private-code failed"
gcc -o "$WORK/sevyn-global-shortcuts-client" "$CLIENT_SRC" \
    "$WORK/xdg-shell-protocol.c" \
    "$WORK/keyboard-shortcuts-inhibit-unstable-v1-protocol.c" \
    -I"$WORK" $(pkg-config --cflags --libs wayland-client) \
    || fail "global-shortcuts client build failed"

# --- Parent stack -----------------------------------------------------------
# start_stack <boot-dir> <display-number>: Xvfb -> Weston -> nested
# compositor. Sets RUNTIME_DIR, COMPOSITOR_LOG, COMPOSITOR_ERR,
# COMPOSITOR_PID.
#
# Weston gets a minimal config moving its binding modifier from Super
# to Mod5: the window-policy check moves it to Ctrl, but this check
# sends Ctrl+arrows (snap) and Super+L (lock) — Weston's modifier
# must be a key the check never sends, or Weston swallows the chords
# before the nested compositor sees them.
start_stack() {
    local boot_dir="$1" display_number="$2"
    RUNTIME_DIR="$boot_dir/run"
    COMPOSITOR_LOG="$boot_dir/compositor.log"
    COMPOSITOR_ERR="$boot_dir/compositor.err"
    printf '[shell]\nbinding-modifier=mod5\n' > "$boot_dir/weston.ini"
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

# wstatus <session>: the window-status reply for the session's window.
wstatus() {
    bridge1 "{\"v\": 1, \"op\": \"window-status\", \"session\": \"$1\"}"
}

# wgeom <session>: the window-status geometry as "x y w h snap maximized".
wgeom() {
    local reply
    reply="$(wstatus "$1")"
    echo "$(jget "$reply" window x) $(jget "$reply" window y) $(jget "$reply" window w) $(jget "$reply" window h) $(jget "$reply" window snap) $(jget "$reply" window maximized)"
}

# mousemove_to <cx> <cy>: move the pointer to a compositor point.
# Weston's title bar over the compositor content shifts Y by +30
# (measured 2026-12-04, see capture-check.sh; no X shift).
mousemove_to() {
    xdotool mousemove "$1" "$(( $2 + 30 ))"
}

# click_at <cx> <cy>: focus the window under a compositor point.
click_at() {
    mousemove_to "$1" "$2"
    sleep 0.3
    xdotool click 1
    sleep 0.5
}

# ============================ BOOT 1 =======================================
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# The persistent bridge listener: every unsolicited event (notably
# `lock-requested`) lands in this file. Started before any key is
# sent, so no event is missed.
EVENTS_LOG="$WORK/boot1/events.log"
python3 "$WORK/events.py" "$WORK/boot1/run/sevyn-compositor.sock" "$EVENTS_LOG" &
EVENTS_PID=$!

# --- The two windows ---------------------------------------------------------
A_LOG="$WORK/boot1/a.log"
B_LOG="$WORK/boot1/b.log"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-global-shortcuts-client" red sevyn.window-a "Window A" inhibit \
    >"$A_LOG" 2>&1 &
A_PID=$!
echo "$A_PID" >"$WORK/boot1/a.pid"
wait_for "$A_LOG" "GLOBAL-SHORTCUTS READY pid=$A_PID color=red" "A READY"
A_SESSION="runtime:$A_PID"
WAYLAND_DISPLAY=sevyn-nested-test "$WORK/sevyn-global-shortcuts-client" blue sevyn.window-b "Window B" \
    >"$B_LOG" 2>&1 &
B_PID=$!
echo "$B_PID" >"$WORK/boot1/b.pid"
wait_for "$B_LOG" "GLOBAL-SHORTCUTS READY pid=$B_PID color=blue" "B READY"
B_SESSION="runtime:$B_PID"
sleep 1

# The surface ids, for the status comparisons.
A_ID="$(jget "$(wstatus "$A_SESSION")" window surface_id)"
B_ID="$(jget "$(wstatus "$B_SESSION")" window surface_id)"
[ -n "$A_ID" ] && [ -n "$B_ID" ] || fail "surface ids missing (A=$A_ID B=$B_ID)"

# B is focused (mapped second, on top). A is at (1,41), B cascades to
# (49,89); (25,281) is A-only, (665,329) is B-only.

# --- 1. snap-left ------------------------------------------------------------
begin_case
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Left"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 638 758 left false" "snap-left" "B snapped to the left half"
end_case "snap-left"

# --- 2. snap-right -----------------------------------------------------------
begin_case
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Right
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Right"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "641 41 638 758 right false" "snap-right" "B snapped to the right half"
end_case "snap-right"

# --- 3. snap-up (maximize) ---------------------------------------------------
begin_case
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Up
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Up"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 1278 758  true" "snap-up" "B maximized by Ctrl+Up"
end_case "snap-up"

# --- 4. snap-down: restore, re-snap, un-snap, bottom half -------------------
begin_case
# Maximized: Ctrl+Down restores to the pre-maximize geometry (the
# right half — the snap record was cleared by the maximize, the
# manager's restore point is the right-half rect).
BEFORE_RESTORE="$(count_matches "$B_LOG" "CONFIGURE w=638 h=758")"
xdotool key ctrl+Down
wait_for_new "$B_LOG" "CONFIGURE w=638 h=758" "$BEFORE_RESTORE" "restore configure for Ctrl+Down on maximized B"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "641 41 638 758  false" "snap-down" "Ctrl+Down restored the maximized window"
# Re-snap left (pre-snap geometry is now the right half), then
# Ctrl+Down un-snaps to it.
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Left re-snap"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 638 758 left false" "snap-down" "Ctrl+Left re-snapped to the left half"
BEFORE_UNSNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW UNSNAP")"
xdotool key ctrl+Down
wait_for_new "$COMPOSITOR_LOG1" "WINDOW UNSNAP" "$BEFORE_UNSNAP" "unsnap marker for Ctrl+Down on snapped B"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "641 41 638 758  false" "snap-down" "Ctrl+Down un-snapped to the pre-snap geometry"
# Floating: Ctrl+Down takes the bottom half.
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Down
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Down on floating B"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 441 1278 358 bottom false" "snap-down" "Ctrl+Down took the bottom half"
end_case "snap-down"

# --- 5. lock-super-l ---------------------------------------------------------
begin_case
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "lock-requested")"
BEFORE_MARKER="$(count_matches "$COMPOSITOR_LOG1" "LOCK REQUESTED")"
xdotool key super+l
wait_for_new "$EVENTS_LOG" "lock-requested" "$BEFORE_EVENT" "lock-requested event for Super+L"
wait_for_new "$COMPOSITOR_LOG1" "LOCK REQUESTED" "$BEFORE_MARKER" "LOCK REQUESTED marker for Super+L"
check_contains "$COMPOSITOR_LOG1" "LOCK REQUESTED key=super+l" "lock-super-l" "marker names the chord"
end_case "lock-super-l"

# --- 6. lock-ctrl-cmd-q ------------------------------------------------------
begin_case
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "lock-requested")"
BEFORE_MARKER="$(count_matches "$COMPOSITOR_LOG1" "LOCK REQUESTED")"
xdotool key ctrl+super+q
wait_for_new "$EVENTS_LOG" "lock-requested" "$BEFORE_EVENT" "lock-requested event for Ctrl+Super+Q"
wait_for_new "$COMPOSITOR_LOG1" "LOCK REQUESTED" "$BEFORE_MARKER" "LOCK REQUESTED marker for Ctrl+Super+Q"
check_contains "$COMPOSITOR_LOG1" "LOCK REQUESTED key=ctrl-super+q" "lock-ctrl-cmd-q" "marker names the chord"
end_case "lock-ctrl-cmd-q"

# --- 7. conflict-inhibitor ---------------------------------------------------
# Focus A (click its A-only strip): its inhibitor activates, and
# Ctrl+Left must reach A instead of snapping it.
begin_case
BEFORE_ACTIVE="$(count_matches "$A_LOG" "INHIBITOR ACTIVE")"
click_at 25 281
wait_for_new "$A_LOG" "INHIBITOR ACTIVE" "$BEFORE_ACTIVE" "A's inhibitor active on focus"
BEFORE_KEY="$(count_matches "$A_LOG" "KEY evdev=105 state=1")"
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
BEFORE_GEOM="$(wgeom "$A_SESSION")"
xdotool key ctrl+Left
wait_for_new "$A_LOG" "KEY evdev=105 state=1" "$BEFORE_KEY" "Left key reached A with the inhibitor active"
sleep 0.5
check_absent_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "conflict-inhibitor" "no snap while A's inhibitor is active"
check_eq "$(wgeom "$A_SESSION")" "$BEFORE_GEOM" "conflict-inhibitor" "A's geometry unchanged"
check_contains "$COMPOSITOR_LOG1" "SHORTCUT CONFLICT key=XK_Left source=inhibitor" "conflict-inhibitor" "conflict marker names the inhibitor"
# The inhibitor is per-surface: focus B (bottom half — click inside
# it) and the same key snaps.
click_at 665 600
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Left on B"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 638 758 left false" "conflict-inhibitor" "B snaps with no inhibitor"
end_case "conflict-inhibitor"

# --- 8. conflict-menu --------------------------------------------------------
# B is snapped left (from case 7). Un-snap it first (Ctrl+Down -> the
# right half — re-snaps keep the ORIGINAL pre-snap geometry, so B's
# restore point is still the right half from case 4), so the
# menu-shadowed key and the re-snap after menu-clear are both visible
# in the geometry.
begin_case
BEFORE_UNSNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW UNSNAP")"
xdotool key ctrl+Down
wait_for_new "$COMPOSITOR_LOG1" "WINDOW UNSNAP" "$BEFORE_UNSNAP" "unsnap marker for Ctrl+Down before menu-set"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "641 41 638 758  false" "conflict-menu" "B un-snapped to the right half"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"menu-set\", \"session\": \"$B_SESSION\", \"menu\": {\"id\": \"file\", \"title\": \"File\", \"items\": [{\"id\": \"go-left\", \"label\": \"Go Left\", \"shortcut\": \"⌃←\"}]}}")"
check_eq "$(jget "$REPLY" ok)" "true" "conflict-menu" "menu-set ok"
BEFORE_KEY="$(count_matches "$B_LOG" "KEY evdev=105 state=1")"
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "menu-picked")"
BEFORE_GEOM="$(wgeom "$B_SESSION")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "MENU SHORTCUT menu=file item=go-left" 0 "menu shortcut dispatched for Ctrl+Left"
wait_for_new "$EVENTS_LOG" "menu-picked" "$BEFORE_EVENT" "menu-picked event for the dispatched shortcut"
sleep 0.5
check_absent_new "$B_LOG" "KEY evdev=105 state=1" "$BEFORE_KEY" "conflict-menu" "raw Left key did not reach B (dispatched, not forwarded)"
check_absent_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "conflict-menu" "no snap while B's menu claims Ctrl+Left"
check_eq "$(wgeom "$B_SESSION")" "$BEFORE_GEOM" "conflict-menu" "B's geometry unchanged"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"menu-clear\", \"session\": \"$B_SESSION\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "conflict-menu" "menu-clear ok"
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Left after menu-clear"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 638 758 left false" "conflict-menu" "B snaps again after menu-clear"
end_case "conflict-menu"

# --- 9. lock-bypass-inhibitor ------------------------------------------------
# B is snapped left (from case 8) and covers A. Un-snap it first
# (Ctrl+Down -> the bottom half), then focus A and lock: Super+L
# still emits lock-requested with the inhibitor active.
begin_case
BEFORE_UNSNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW UNSNAP")"
xdotool key ctrl+Down
wait_for_new "$COMPOSITOR_LOG1" "WINDOW UNSNAP" "$BEFORE_UNSNAP" "unsnap marker for Ctrl+Down before focusing A"
sleep 0.5
click_at 25 281
sleep 0.5
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "lock-requested")"
xdotool key super+l
wait_for_new "$EVENTS_LOG" "lock-requested" "$BEFORE_EVENT" "lock-requested event with A's inhibitor active"
check_contains "$COMPOSITOR_LOG1" "LOCK REQUESTED key=super+l" "lock-bypass-inhibitor" "lock marker present"
end_case "lock-bypass-inhibitor"

# --- 10. workspace-moved-chord ----------------------------------------------
# Left at workspace 0 is a guarded no-op (no workspace -1), so the
# proof runs Right first (0 -> 1, creates workspace 1) then Left
# (1 -> 0).
begin_case
click_at 665 600
sleep 0.5
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-list\"}")"
check_eq "$(jget "$REPLY" current)" "0" "workspace-chord" "starts on workspace 0"
xdotool key ctrl+super+Right
sleep 1
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-list\"}")"
check_eq "$(jget "$REPLY" current)" "1" "workspace-chord" "Ctrl+Cmd+Right switched to workspace 1"
xdotool key ctrl+super+Left
sleep 1
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"workspace-list\"}")"
check_eq "$(jget "$REPLY" current)" "0" "workspace-chord" "Ctrl+Cmd+Left switched back to workspace 0"
end_case "workspace-chord"

# --- 11. launcher-super-space ---------------------------------------------
# B is focused (from case 10). Super+Space opens the launcher: the
# persistent bridge listener sees {"event":"launcher-requested"} and
# the log has "LAUNCHER REQUESTED key=super+space". The launcher key
# bypasses the conflict rule, so no inhibitor / menu setup is needed
# — B has neither.
begin_case
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "launcher-requested")"
BEFORE_MARKER="$(count_matches "$COMPOSITOR_LOG1" "LAUNCHER REQUESTED")"
xdotool key super+space
wait_for_new "$EVENTS_LOG" "launcher-requested" "$BEFORE_EVENT" "launcher-requested event for Super+Space"
wait_for_new "$COMPOSITOR_LOG1" "LAUNCHER REQUESTED" "$BEFORE_MARKER" "LAUNCHER REQUESTED marker for Super+Space"
check_contains "$COMPOSITOR_LOG1" "LAUNCHER REQUESTED key=super+space" "launcher-super-space" "marker names the chord"
end_case "launcher-super-space"

# --- 12. launcher-bypass-inhibitor -----------------------------------------
# B is in the bottom half (from case 9's un-snap) and A is at (1,41),
# so (25,281) is A-only: clicking it focuses A and activates its
# inhibitor. Super+Space still emits "launcher-requested" — the
# launcher key bypasses the conflict rule, like the lock key (case 9).
begin_case
click_at 25 281
sleep 0.5
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "launcher-requested")"
xdotool key super+space
wait_for_new "$EVENTS_LOG" "launcher-requested" "$BEFORE_EVENT" "launcher-requested event with A's inhibitor active"
check_contains "$COMPOSITOR_LOG1" "LAUNCHER REQUESTED key=super+space" "launcher-bypass-inhibitor" "launcher marker present"
end_case "launcher-bypass-inhibitor"

# --- 13. conflict-text-input -------------------------------------------------
# B is in the bottom half (from case 9's un-snap); A is at (1,41), so
# (665,600) is B-only: clicking it focuses B. With text-input-active
# on for B's session, Ctrl+Left must reach B (word jump) instead of
# snapping; with it off, Ctrl+Left snaps again.
begin_case
click_at 665 600
sleep 0.5
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"text-input-active\", \"session\": \"$B_SESSION\", \"active\": true}")"
check_eq "$(jget "$REPLY" ok)" "true" "conflict-text-input" "text-input-active on ok"
BEFORE_KEY="$(count_matches "$B_LOG" "KEY evdev=105 state=1")"
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
BEFORE_GEOM="$(wgeom "$B_SESSION")"
xdotool key ctrl+Left
wait_for_new "$B_LOG" "KEY evdev=105 state=1" "$BEFORE_KEY" "Left key reached B with text input active"
sleep 0.5
check_absent_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "conflict-text-input" "no snap while B's text input is active"
check_eq "$(wgeom "$B_SESSION")" "$BEFORE_GEOM" "conflict-text-input" "B's geometry unchanged"
check_contains "$COMPOSITOR_LOG1" "SHORTCUT CONFLICT key=XK_Left source=text-input" "conflict-text-input" "conflict marker names text input"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"text-input-active\", \"session\": \"$B_SESSION\", \"active\": false}")"
check_eq "$(jget "$REPLY" ok)" "true" "conflict-text-input" "text-input-active off ok"
BEFORE_SNAP="$(count_matches "$COMPOSITOR_LOG1" "WINDOW SNAP")"
xdotool key ctrl+Left
wait_for_new "$COMPOSITOR_LOG1" "WINDOW SNAP" "$BEFORE_SNAP" "snap marker for Ctrl+Left after text-input-active off"
sleep 0.5
check_eq "$(wgeom "$B_SESSION")" "1 41 638 758 left false" "conflict-text-input" "B snaps again after text-input-active off"
end_case "conflict-text-input"


# --- 14. overview-near-miss ---------------------------------------------------
# Tightening (gap unit 19): the overview key is exact now — Ctrl+F3 is
# an app's key, not the overview's. B is snapped left (from case 13),
# so (25,281) is inside B's left half and focuses it (B is topmost
# there). Ctrl+F3 must reach B (F3 is evdev 61) and open nothing.
begin_case
click_at 25 281
sleep 0.5
BEFORE_KEY="$(count_matches "$B_LOG" "KEY evdev=61 state=1")"
BEFORE_OVERVIEW="$(count_matches "$COMPOSITOR_LOG1" "OVERVIEW OPEN")"
BEFORE_GEOM="$(wgeom "$B_SESSION")"
xdotool key ctrl+F3
wait_for_new "$B_LOG" "KEY evdev=61 state=1" "$BEFORE_KEY" "F3 key reached B with Ctrl held"
sleep 0.5
check_absent_new "$COMPOSITOR_LOG1" "OVERVIEW OPEN" "$BEFORE_OVERVIEW" "overview-near-miss" "no overview opened for Ctrl+F3"
check_eq "$(wgeom "$B_SESSION")" "$BEFORE_GEOM" "overview-near-miss" "B's geometry unchanged"
end_case "overview-near-miss"

# --- 15. screenshot-print -----------------------------------------------------
# Print (gap unit 24) is a lock-style bypass after the modal branches:
# the bridge listener sees "screenshot-requested" and the marker names
# the chord. Shift+Print is Sys_Req, a different keysym with Shift
# held — exactness means it must NOT fire.
begin_case
BEFORE_EVENT="$(count_matches "$EVENTS_LOG" "screenshot-requested")"
BEFORE_MARKER="$(count_matches "$COMPOSITOR_LOG1" "SCREENSHOT REQUESTED")"
xdotool key Print
wait_for_new "$EVENTS_LOG" "screenshot-requested" "$BEFORE_EVENT" "screenshot-requested event for Print"
wait_for_new "$COMPOSITOR_LOG1" "SCREENSHOT REQUESTED" "$BEFORE_MARKER" "SCREENSHOT REQUESTED marker for Print"
check_contains "$COMPOSITOR_LOG1" "SCREENSHOT REQUESTED key=print" "screenshot-print" "marker names the chord"
xdotool key shift+Print
sleep 0.5
check_absent_new "$EVENTS_LOG" "screenshot-requested" "$((BEFORE_EVENT + 1))" "screenshot-print" "Shift+Print does not fire"
end_case "screenshot-print"

# --- 16. volume-keys ----------------------------------------------------------
# The XF86 volume keys (gap unit 25) queue "volume-key" with the
# direction and log "VOLUME KEY <dir>". Two raise presses are two
# events: hold-to-ramp is key repeat, one step per press, no timer.
begin_case
BEFORE_UP="$(count_matches "$EVENTS_LOG" '"key":"up"')"
xdotool key XF86AudioRaiseVolume
xdotool key XF86AudioRaiseVolume
wait_for_new "$EVENTS_LOG" '"key":"up"' "$((BEFORE_UP + 1))" "second volume-key up event (repeat = step)"
check_contains "$COMPOSITOR_LOG1" "VOLUME KEY up" "volume-keys" "up marker present"
BEFORE_DOWN="$(count_matches "$EVENTS_LOG" '"key":"down"')"
xdotool key XF86AudioLowerVolume
wait_for_new "$EVENTS_LOG" '"key":"down"' "$BEFORE_DOWN" "volume-key down event"
check_contains "$COMPOSITOR_LOG1" "VOLUME KEY down" "volume-keys" "down marker present"
BEFORE_MUTE="$(count_matches "$EVENTS_LOG" '"key":"mute"')"
xdotool key XF86AudioMute
wait_for_new "$EVENTS_LOG" '"key":"mute"' "$BEFORE_MUTE" "volume-key mute event"
check_contains "$COMPOSITOR_LOG1" "VOLUME KEY mute" "volume-keys" "mute marker present"
end_case "volume-keys"

# --- 17. brightness-keys: NOT nested-provable -------------------------------
# The XF86 brightness keys (gap unit 27) share the volume keys'
# dispatch arm exactly (case 16 proves it live), and the table +
# event shape are unit-tested (keybindings.rs / shortcuts.rs).
# They cannot be proven through this harness: the parent Weston
# desktop-shell binds KEY_BRIGHTNESSUP/DOWN with no modifiers to
# its own backlight_binding and swallows them before the nested
# compositor sees them (CI on 44f78de8 + 9bbc4dd4: volume-keys
# PASS in the same run, brightness-key event never arrives; the
# binding-modifier move above cannot help — the backlight binding
# takes no modifier). The real path is libinput on hardware:
# GF65 brightness-key proof is owed after the pin bump + nightly.


# --- 18. app-global-shortcuts -------------------------------------------------
# Wave 2: an app binds its own chords over the bridge (portal
# shape). F9 + Ctrl+Alt+T bind; Super+L is refused (reserved by
# the system lock chord — an app can never shadow it). Pressing
# F9 queues activated + deactivated on the bridge listener and
# the key does not reach the focused client; after unbind, F9
# forwards again and no event fires.
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"global-shortcuts-bind\", \"session\": \"runtime:4242\", \"shortcuts\": [{\"id\": \"talk\", \"description\": \"Push to talk\", \"preferred_trigger\": \"F9\"}, {\"id\": \"term\", \"description\": \"Terminal\", \"preferred_trigger\": \"CTRL+ALT+t\"}, {\"id\": \"lock-steal\", \"description\": \"Nope\", \"preferred_trigger\": \"LOGO+l\"}]}")"
check_eq "$(jget "$REPLY" ok)" "true" "app-global-shortcuts" "bind reply ok"
case "$REPLY" in
    *"reserved by system shortcut super+l"*) ;;
    *) CASE_FAIL=1; ledger_fail "app-global-shortcuts" "Super+L bind not refused as reserved: $REPLY" ;;
esac
BEFORE_ACT="$(count_matches "$EVENTS_LOG" "global-shortcut-activated")"
BEFORE_DEACT="$(count_matches "$EVENTS_LOG" "global-shortcut-deactivated")"
BEFORE_KEY="$(count_matches "$B_LOG" "KEY evdev=67 state=1")"
xdotool key F9
wait_for_new "$EVENTS_LOG" "global-shortcut-activated" "$BEFORE_ACT" "F9 activated event"
wait_for_new "$EVENTS_LOG" "global-shortcut-deactivated" "$BEFORE_DEACT" "F9 deactivated event on release"
check_contains "$COMPOSITOR_LOG1" "GLOBAL SHORTCUT ACTIVATED session=runtime:4242 id=talk trigger=F9" "app-global-shortcuts" "activation marker names session/id/trigger"
sleep 0.5
check_absent_new "$B_LOG" "KEY evdev=67 state=1" "$BEFORE_KEY" "app-global-shortcuts" "F9 did not reach the focused client"
xdotool key ctrl+alt+t
wait_for_new "$EVENTS_LOG" '"id":"term"' "$BEFORE_ACT" "Ctrl+Alt+T activated event"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"global-shortcuts-unbind\", \"session\": \"runtime:4242\"}")"
check_eq "$(jget "$REPLY" ok)" "true" "app-global-shortcuts" "unbind reply ok"
BEFORE_ACT="$(count_matches "$EVENTS_LOG" "global-shortcut-activated")"
xdotool key F9
sleep 0.5
check_absent_new "$EVENTS_LOG" "global-shortcut-activated" "$BEFORE_ACT" "app-global-shortcuts" "F9 after unbind fires nothing"
end_case "app-global-shortcuts"

# --- 19. pointer-warp ----------------------------------------------------------
# Wave 2: bridge pointer-warp to a point, clamped off-screen, and
# to a window centre; pointer-state reads the landing back.
begin_case
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"pointer-warp\", \"x\": 100, \"y\": 120}")"
check_eq "$(jget "$REPLY" pointer x)" "100.0" "pointer-warp" "warp lands at x=100"
check_eq "$(jget "$REPLY" pointer clamped)" "false" "pointer-warp" "in-bounds warp not clamped"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"pointer-state\"}")"
check_eq "$(jget "$REPLY" pointer y)" "120.0" "pointer-warp" "pointer-state reads y=120"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"pointer-warp\", \"x\": 99999, \"y\": -50}")"
check_eq "$(jget "$REPLY" pointer clamped)" "true" "pointer-warp" "off-screen warp reports clamped"
check_eq "$(jget "$REPLY" pointer x)" "1280.0" "pointer-warp" "off-screen warp clamps to the output union"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"pointer-warp\", \"session\": \"$B_SESSION\"}")"
check_eq "$(jget "$REPLY" pointer target)" "window" "pointer-warp" "window-centre warp by session"
check_eq "$(jget "$REPLY" pointer clamped)" "false" "pointer-warp" "window centre is in bounds"
REPLY="$(bridge1 "{\"v\": 1, \"op\": \"pointer-warp\", \"x\": 10, \"y\": 10, \"output\": \"SEVYN-1\"}")"
check_eq "$(jget "$REPLY" ok)" "false" "pointer-warp" "two aims at once is malformed"
check_contains "$COMPOSITOR_LOG1" "POINTER WARP target=point" "pointer-warp" "warp marker present"
end_case "pointer-warp"

# --- Shutdown ------------------------------------------------------------------
kill "$A_PID" "$B_PID" "$EVENTS_PID" 2>/dev/null || true
sleep 1
stop_stack "$WORK/boot1"

echo "global-shortcuts-check: $PASS_COUNT passed, $FAIL_COUNT failed"
[ "$FAIL_COUNT" -eq 0 ]
