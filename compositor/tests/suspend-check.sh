#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# suspend-check.sh — the suspend / lid check (Phase C15).
#
# Boots the nested compositor under a headless parent compositor and
# proves the C15 wiring with bridge ops against the nested backend's
# single output (1280x800, SEVYN-1). There is no lid switch in the
# sandbox — no /dev/input, no uinput, and the nested backend delivers
# no switch events — so the libinput SwitchToggle arm is proven by
# the `lid-simulate` test hook (gated on `SEVYN_TEST_LID=1`), and the
# real lid close/open is proven on the GF65 after merge (see
# DESIGN.md). Nested has no kernel to suspend, so a suspend is a dry
# run: the phase machine still runs (lock grace, phase, events,
# DPMS), the executor writes nothing, and the resume path proves
# the state machine without touching the host. The real sysfs write
# is proven by the unit tests in power.rs (override path) and on the
# GF65.
#
#   1. power-state-default  power-state replies ok: lid open,
#                         policy clamshell, phase awake, 0 suspends,
#                         0 resumes, DPMS on, idle-suspend defaults
#                         (900 s battery / 1800 s AC), lid_action
#                         suspend.
#   2. lid-close-no-external-sleeps
#                         lid-simulate closed=true with no external
#                         display: the default clamshell policy
#                         falls back to Sleep — lid closed, phase
#                         pre-suspend; after the 1 s lock grace the
#                         dry-run suspend + resume completes (phase
#                         awake, 1 suspend, 1 resume) and the log
#                         carries SUSPENDING reason=lid-closed +
#                         RESUMED.
#   3. lid-open-wakes     lid-simulate closed=false: lid open,
#                         phase awake, log carries "lid opened".
#   4. lid-close-clamshell-default
#                         no policy is set — the default is
#                         clamshell. A lid close with external=true:
#                         no suspend (still 1 suspend), internal
#                         panel off, DPMS re-apply logged; lid open
#                         clears the panel hold; then the policy is
#                         set to sleep and back to clamshell, proving
#                         the op still works both ways.
#   5. power-suspend-menu power-suspend reason=menu: after the
#                         grace, 2 suspends / 2 resumes, log
#                         carries SUSPENDING reason=menu.
#   6. malformed-policy   power-lid-policy with a bogus policy (and
#                         with no policy) replies ok=false.
#   9. power-policy-set   power-policy-set round-trips the
#                         idle-suspend thresholds + lid_action,
#                         a partial set changes only the provided
#                         field, and a bogus lid_action / over-cap
#                         threshold is malformed and changes
#                         nothing.
#  10. lid-action-lock-ignore
#                         lid_action=lock: a lid close requests a
#                         lock and does not suspend;
#                         lid_action=ignore: a lid close does
#                         neither. Back to suspend after.
#  11. idle-suspend       both idle-suspend thresholds set to 2 s
#                         with the machine already idle longer:
#                         SUSPENDING reason=idle, one more
#                         suspend/resume cycle; thresholds then
#                         set to 0 (never) so it does not repeat.
#   8. logind-simulate   logind-simulate prepare-sleep queues the
#                         lock request (LOGIND PREPARE-FOR-SLEEP),
#                         resumed arms the resume re-modeset
#                         (cleared nested), session-unlock queues
#                         unlock-requested without unlocking, and a
#                         bogus event is malformed. The gated
#                         second boot refuses logind-simulate too.
#   7. lid-simulate-gated a second boot WITHOUT SEVYN_TEST_LID=1:
#                         lid-simulate replies ok=false (the test
#                         hook must not fire in production), while
#                         power-state still works. This boot also
#                         carries SEVYN_IDLE_SUSPEND_*_SECS env
#                         overrides, proving the startup values.
#
# What this check does NOT prove: a real lid switch event reaching
# the compositor (no switch device in the sandbox), a real
# power/sleep key press (no input device to inject one — the
# keybinding rows and held-edge tracking are unit-tested, the
# dispatch follows the volume-key shape), an idle inhibitor
# holding off idle suspend (needs a client holding
# zwp_idle_inhibit — the decision table is unit-tested), AC vs
# battery threshold selection on real hardware (the supply
# parsing is unit-tested; the sandbox has no power supplies, so
# it reads as AC), the sysfs write to /sys/power/state on real
# hardware, the DRM pause/activate around a real suspend, or the
# desktop surviving a real resume. Those are GF65 proofs, owed
# after merge.
#
# The parent stack is the same as tablet-check.sh: Xvfb ->
# headless Weston (x11 backend) -> nested compositor.
#
# Usage:
#   compositor/tests/suspend-check.sh
#
# Environment (all optional):
#   SEVYN_COMPOSITOR_BIN  path to sevyn-compositor
#                          (default: compositor/target/debug/sevyn-compositor)
#   DISPLAY_NUMBER        X display number for Xvfb (default: 99)
#   SUSPEND_TIMEOUT       seconds per wait step (default: 30)
#
# Exit 0 when every case passes, non-zero otherwise. All processes
# are killed on exit (success or failure).

set -u
cd "$(dirname "$0")/../.." || exit 1

COMPOSITOR_BIN="${SEVYN_COMPOSITOR_BIN:-compositor/target/debug/sevyn-compositor}"
DISPLAY_NUMBER="${DISPLAY_NUMBER:-99}"
TIMEOUT="${SUSPEND_TIMEOUT:-30}"

WORK="$(mktemp -d /tmp/sevyn-suspend-check.XXXXXX)"
mkdir -p "$WORK/boot1/run" "$WORK/boot2/run"
COMPOSITOR_LOG1="$WORK/boot1/compositor.log"
COMPOSITOR_ERR1="$WORK/boot1/compositor.err"
COMPOSITOR_LOG2="$WORK/boot2/compositor.log"
COMPOSITOR_ERR2="$WORK/boot2/compositor.err"

PASS_COUNT=0
FAIL_COUNT=0
CASE_FAIL=0

ledger_pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "suspend-check: $1: PASS"
}

ledger_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "suspend-check: $1: FAIL: $2" >&2
}

# fail <message>: infrastructure failure — abort the whole check.
fail() {
    echo "suspend-check: FAIL: $*" >&2
    for log in "$COMPOSITOR_LOG1" "$COMPOSITOR_LOG2"; do
        echo "suspend-check: --- $log ---" >&2
        cat "$log" >&2 || true
    done
    for log in "$COMPOSITOR_ERR1" "$COMPOSITOR_ERR2"; do
        echo "suspend-check: --- $log ---" >&2
        tail -20 "$log" >&2 || true
    done
    exit 1
}

cleanup() {
    for pid_file in "$WORK"/boot1/*.pid "$WORK"/boot2/*.pid; do
        [ -f "$pid_file" ] || continue
        kill "$(cat "$pid_file")" 2>/dev/null || true
    done
    sleep 1
    for pid_file in "$WORK"/boot1/*.pid "$WORK"/boot2/*.pid; do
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

[ -x "$COMPOSITOR_BIN" ] || fail "compositor binary not found: $COMPOSITOR_BIN (run cargo build first)"
command -v Xvfb >/dev/null || fail "Xvfb not found"
command -v weston >/dev/null || fail "weston not found"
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
# bridge (e.g. a `lid-changed` event after a lid-simulate): those
# lines carry no "ok" field, so they are skipped — the reply is the
# first line that parses as JSON with an "ok" key.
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

# --- Parent stack -----------------------------------------------------------
# start_stack <boot-dir> <display-number> [compositor args...]: Xvfb ->
# Weston -> nested compositor. Sets the globals for that boot:
# RUNTIME_DIR, COMPOSITOR_LOG, COMPOSITOR_ERR, COMPOSITOR_PID.
# The compositor inherits SEVYN_TEST_LID from this script's
# environment at spawn time: export it before boot 1, unset it
# before boot 2.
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

# bridge2 <raw-line>: one bridge roundtrip on boot 2's socket.
bridge2() {
    python3 "$WORK/bridge.py" "$WORK/boot2/run/sevyn-compositor.sock" "$1"
}

# ============================ BOOT 1 =======================================
# The lid-simulate test hook is on for this boot.
export SEVYN_TEST_LID=1
export SEVYN_TEST_LOGIND=1
start_stack "$WORK/boot1" "$DISPLAY_NUMBER"

# --- 1. power-state-default -------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "power-state-default" "power-state ok"
check_eq "$(jget "$reply" op)" "power-state" "power-state-default" "power-state op"
check_eq "$(jget "$reply" power lid_closed)" "false" "power-state-default" "lid open at boot"
check_eq "$(jget "$reply" power lid_policy)" "clamshell" "power-state-default" "default policy is clamshell"
check_eq "$(jget "$reply" power phase)" "awake" "power-state-default" "phase awake at boot"
check_eq "$(jget "$reply" power suspend_count)" "0" "power-state-default" "no suspends yet"
check_eq "$(jget "$reply" power resume_count)" "0" "power-state-default" "no resumes yet"
check_eq "$(jget "$reply" power dpms_on)" "true" "power-state-default" "DPMS on at boot"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "900" "power-state-default" "idle-suspend battery default is 900s"
check_eq "$(jget "$reply" power idle_suspend_ac_secs)" "1800" "power-state-default" "idle-suspend AC default is 1800s"
check_eq "$(jget "$reply" power lid_action)" "suspend" "power-state-default" "lid_action defaults to suspend"
end_case "power-state-default"

# --- 2. lid-close-no-external-sleeps --------------------------------------
# The default is clamshell, but nested has no external display, so
# the clamshell lid close falls back to Sleep and suspends.
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": true}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "lid-close-no-external-sleeps" "lid-simulate ok"
check_eq "$(jget "$reply" power lid_closed)" "true" "lid-close-no-external-sleeps" "lid closed after simulate"
check_eq "$(jget "$reply" power phase)" "pre-suspend" "lid-close-no-external-sleeps" "phase pre-suspend during the lock grace"
# Past the 1 s lock grace: the dry-run suspend + resume completes.
sleep 3
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power phase)" "awake" "lid-close-no-external-sleeps" "phase awake after the suspend cycle"
check_eq "$(jget "$reply" power suspend_count)" "1" "lid-close-no-external-sleeps" "one suspend after the lid close"
check_eq "$(jget "$reply" power resume_count)" "1" "lid-close-no-external-sleeps" "one resume after the lid close"
check_contains "$COMPOSITOR_LOG1" "SUSPENDING reason=lid-closed" "lid-close-no-external-sleeps" "SUSPENDING marker with the lid reason"
check_contains "$COMPOSITOR_LOG1" "RESUMED after 1 suspend" "lid-close-no-external-sleeps" "RESUMED marker after the first suspend"
end_case "lid-close-no-external-sleeps"

# --- 3. lid-open-wakes ------------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": false}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "lid-open-wakes" "lid-simulate ok"
check_eq "$(jget "$reply" power lid_closed)" "false" "lid-open-wakes" "lid open after simulate"
check_eq "$(jget "$reply" power phase)" "awake" "lid-open-wakes" "phase awake after the lid opens"
check_contains "$COMPOSITOR_LOG1" "LID OPENED" "lid-open-wakes" "LID OPENED marker in the log"
end_case "lid-open-wakes"

# --- 4. lid-close-clamshell-default ---------------------------------------
# No policy is set: the default is clamshell, so the lid close
# with an external display must stay awake without any op.
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power lid_policy)" "clamshell" "lid-close-clamshell-default" "policy is clamshell by default, unset"
# Lid close with an external display: no suspend, internal panel off.
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": true, \"external\": true}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "lid-close-clamshell-default" "lid-simulate ok"
check_eq "$(jget "$reply" power lid_closed)" "true" "lid-close-clamshell-default" "lid closed after simulate"
check_eq "$(jget "$reply" power internal_panel_off)" "true" "lid-close-clamshell-default" "internal panel held off in clamshell"
check_eq "$(jget "$reply" power phase)" "awake" "lid-close-clamshell-default" "no suspend in clamshell"
sleep 2
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power suspend_count)" "1" "lid-close-clamshell-default" "still one suspend — clamshell did not suspend"
check_eq "$(jget "$reply" power internal_panel_off)" "true" "lid-close-clamshell-default" "internal panel still held off"
check_contains "$COMPOSITOR_ERR1" "internal panel DPMS apply" "lid-close-clamshell-default" "DPMS re-apply logged on the clamshell transition"
# Lid open clears the panel hold.
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": false}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" power internal_panel_off)" "false" "lid-close-clamshell-default" "internal panel back on after the lid opens"
# The policy op still works both ways; leave the default in place.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-lid-policy\", \"policy\": \"sleep\"}")" || fail "power-lid-policy bridge failed"
check_eq "$(jget "$reply" power lid_policy)" "sleep" "lid-close-clamshell-default" "policy set to sleep"
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-lid-policy\", \"policy\": \"clamshell\"}")" || fail "power-lid-policy bridge failed"
check_eq "$(jget "$reply" power lid_policy)" "clamshell" "lid-close-clamshell-default" "policy back to clamshell (the default)"
end_case "lid-close-clamshell-default"

# --- 5. power-suspend-menu --------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-suspend\", \"reason\": \"menu\"}")" || fail "power-suspend bridge failed"
check_eq "$(jget "$reply" ok)" "true" "power-suspend-menu" "power-suspend ok"
check_eq "$(jget "$reply" power phase)" "pre-suspend" "power-suspend-menu" "phase pre-suspend during the lock grace"
sleep 3
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power phase)" "awake" "power-suspend-menu" "phase awake after the suspend cycle"
check_eq "$(jget "$reply" power suspend_count)" "2" "power-suspend-menu" "two suspends after the menu request"
check_eq "$(jget "$reply" power resume_count)" "2" "power-suspend-menu" "two resumes after the menu request"
check_contains "$COMPOSITOR_LOG1" "SUSPENDING reason=menu" "power-suspend-menu" "SUSPENDING marker with the menu reason"
check_contains "$COMPOSITOR_LOG1" "RESUMED after 2 suspends" "power-suspend-menu" "RESUMED marker after the second suspend"
end_case "power-suspend-menu"

# --- 6. malformed-policy ----------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-lid-policy\", \"policy\": \"bogus\"}")" || fail "power-lid-policy bridge failed"
check_eq "$(jget "$reply" ok)" "false" "malformed-policy" "bogus policy rejected"
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-lid-policy\"}")" || fail "power-lid-policy bridge failed"
check_eq "$(jget "$reply" ok)" "false" "malformed-policy" "missing policy rejected"
end_case "malformed-policy"

# --- 9. power-policy-set ----------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"idle_suspend_battery_secs\": 600, \"idle_suspend_ac_secs\": 1200, \"lid_action\": \"lock\"}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "power-policy-set" "power-policy-set ok"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "600" "power-policy-set" "battery threshold set"
check_eq "$(jget "$reply" power idle_suspend_ac_secs)" "1200" "power-policy-set" "AC threshold set"
check_eq "$(jget "$reply" power lid_action)" "lock" "power-policy-set" "lid_action set to lock"
# Round-trip through power-state.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "600" "power-policy-set" "battery threshold round-trips"
check_eq "$(jget "$reply" power lid_action)" "lock" "power-policy-set" "lid_action round-trips"
# A partial set changes only the provided field.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"idle_suspend_ac_secs\": 0}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" power idle_suspend_ac_secs)" "0" "power-policy-set" "partial set: AC threshold now 0 (never)"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "600" "power-policy-set" "partial set: battery threshold unchanged"
check_eq "$(jget "$reply" power lid_action)" "lock" "power-policy-set" "partial set: lid_action unchanged"
# Malformed values change nothing.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"lid_action\": \"bogus\"}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "power-policy-set" "bogus lid_action rejected"
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"idle_suspend_battery_secs\": 86401}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" ok)" "false" "power-policy-set" "over-cap threshold rejected"
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "600" "power-policy-set" "malformed sets changed nothing"
check_eq "$(jget "$reply" power lid_action)" "lock" "power-policy-set" "lid_action still lock for the next case"
end_case "power-policy-set"

# --- 10. lid-action-lock-ignore ---------------------------------------------
# lid_action=lock (from the previous case): a lid close with no
# external display requests a lock and does NOT suspend.
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": true}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "lid-action-lock-ignore" "lid-simulate ok (lock)"
check_eq "$(jget "$reply" power phase)" "awake" "lid-action-lock-ignore" "lid_action=lock does not suspend"
check_contains "$COMPOSITOR_LOG1" "LID CLOSED action=lock" "lid-action-lock-ignore" "lock action marker"
sleep 2
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power suspend_count)" "2" "lid-action-lock-ignore" "still two suspends after the lock lid close"
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": false}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" power lid_closed)" "false" "lid-action-lock-ignore" "lid reopened (lock)"
# lid_action=ignore: a lid close does nothing at all.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"lid_action\": \"ignore\"}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" power lid_action)" "ignore" "lid-action-lock-ignore" "lid_action set to ignore"
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": true}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" power phase)" "awake" "lid-action-lock-ignore" "lid_action=ignore does not suspend"
check_eq "$(jget "$reply" power internal_panel_off)" "false" "lid-action-lock-ignore" "lid_action=ignore does not hold the panel off"
check_contains "$COMPOSITOR_LOG1" "LID CLOSED action=ignore" "lid-action-lock-ignore" "ignore action marker"
sleep 2
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power suspend_count)" "2" "lid-action-lock-ignore" "still two suspends after the ignore lid close"
reply="$(bridge1 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": false}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" power lid_closed)" "false" "lid-action-lock-ignore" "lid reopened (ignore)"
# Restore the default lid action.
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"lid_action\": \"suspend\"}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" power lid_action)" "suspend" "lid-action-lock-ignore" "lid_action back to suspend (the default)"
end_case "lid-action-lock-ignore"

# --- 11. idle-suspend -------------------------------------------------------
# No input has arrived all boot, so global idle time is already
# well past 2 s: setting both thresholds to 2 s (the sandbox has
# no power supplies, so it reads as AC — set both so the case
# does not depend on that) must suspend with reason=idle. The
# thresholds go back to 0 (never) as soon as the suspend fires,
# before the post-resume idle clock can reach 2 s again.
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"idle_suspend_battery_secs\": 2, \"idle_suspend_ac_secs\": 2}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" ok)" "true" "idle-suspend" "tiny thresholds set"
wait_for "$COMPOSITOR_LOG1" "SUSPENDING reason=idle" "idle suspend firing"
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-policy-set\", \"idle_suspend_battery_secs\": 0, \"idle_suspend_ac_secs\": 0}")" || fail "power-policy-set bridge failed"
check_eq "$(jget "$reply" power idle_suspend_ac_secs)" "0" "idle-suspend" "thresholds back to 0 (never)"
sleep 3
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power phase)" "awake" "idle-suspend" "phase awake after the idle suspend cycle"
check_eq "$(jget "$reply" power suspend_count)" "3" "idle-suspend" "exactly one idle suspend (no repeat at 0)"
check_eq "$(jget "$reply" power resume_count)" "3" "idle-suspend" "three resumes after the idle suspend"
check_contains "$COMPOSITOR_LOG1" "RESUMED after 3 suspends" "idle-suspend" "RESUMED marker after the idle suspend"
end_case "idle-suspend"

# --- 8. logind-simulate -----------------------------------------------------
begin_case
reply="$(bridge1 "{\"v\": 1, \"op\": \"logind-simulate\", \"reason\": \"prepare-sleep\"}")" || fail "logind-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "logind-simulate" "prepare-sleep ok"
check_contains "$COMPOSITOR_LOG1" "LOGIND PREPARE-FOR-SLEEP" "logind-simulate" "prepare marker"
reply="$(bridge1 "{\"v\": 1, \"op\": \"logind-simulate\", \"reason\": \"resumed\"}")" || fail "logind-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "logind-simulate" "resumed ok"
check_contains "$COMPOSITOR_LOG1" "LOGIND RESUMED" "logind-simulate" "resumed marker"
sleep 1
reply="$(bridge1 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" power resume_modeset_pending)" "false" "logind-simulate" "resume re-modeset armed then cleared nested"
reply="$(bridge1 "{\"v\": 1, \"op\": \"logind-simulate\", \"reason\": \"session-unlock\"}")" || fail "logind-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "true" "logind-simulate" "session-unlock ok"
check_contains "$COMPOSITOR_LOG1" "LOGIND SESSION UNLOCK" "logind-simulate" "session unlock marker"
reply="$(bridge1 "{\"v\": 1, \"op\": \"lock-status\"}")" || fail "lock-status bridge failed"
check_eq "$(jget "$reply" locked)" "false" "logind-simulate" "session-unlock did not unlock anything by itself"
reply="$(bridge1 "{\"v\": 1, \"op\": \"logind-simulate\", \"reason\": \"bogus\"}")" || fail "logind-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "false" "logind-simulate" "bogus logind event rejected"
end_case "logind-simulate"

check_absent "$COMPOSITOR_LOG1" "panicked" "boot1-no-panic" "no compositor panic in boot 1"
stop_stack "$WORK/boot1"

# ============================ BOOT 2 =======================================
# The lid-simulate test hook is OFF for this boot: the op must refuse.
# The idle-suspend env overrides are ON, proving the startup values
# (both far above this boot's lifetime, so nothing idle-suspends).
unset SEVYN_TEST_LID
unset SEVYN_TEST_LOGIND
export SEVYN_IDLE_SUSPEND_BATTERY_SECS=1234
export SEVYN_IDLE_SUSPEND_AC_SECS=2345
start_stack "$WORK/boot2" "$((DISPLAY_NUMBER + 1))"

# --- 7. lid-simulate-gated --------------------------------------------------
begin_case
reply="$(bridge2 "{\"v\": 1, \"op\": \"lid-simulate\", \"closed\": true}")" || fail "lid-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "false" "lid-simulate-gated" "lid-simulate refused without SEVYN_TEST_LID=1"
check_contains <(echo "$reply") "SEVYN_TEST_LID" "lid-simulate-gated" "refusal names the gate"
reply="$(bridge2 "{\"v\": 1, \"op\": \"power-state\"}")" || fail "power-state bridge failed"
check_eq "$(jget "$reply" ok)" "true" "lid-simulate-gated" "power-state still works on the gated boot"
check_eq "$(jget "$reply" power lid_closed)" "false" "lid-simulate-gated" "lid still open — the gated simulate did nothing"
check_eq "$(jget "$reply" power idle_suspend_battery_secs)" "1234" "lid-simulate-gated" "battery threshold from SEVYN_IDLE_SUSPEND_BATTERY_SECS"
check_eq "$(jget "$reply" power idle_suspend_ac_secs)" "2345" "lid-simulate-gated" "AC threshold from SEVYN_IDLE_SUSPEND_AC_SECS"
reply="$(bridge2 "{\"v\": 1, \"op\": \"logind-simulate\", \"reason\": \"prepare-sleep\"}")" || fail "logind-simulate bridge failed"
check_eq "$(jget "$reply" ok)" "false" "lid-simulate-gated" "logind-simulate refused without SEVYN_TEST_LOGIND=1"
check_contains <(echo "$reply") "SEVYN_TEST_LOGIND" "lid-simulate-gated" "logind refusal names the gate"
end_case "lid-simulate-gated"

check_absent "$COMPOSITOR_LOG2" "panicked" "boot2-no-panic" "no compositor panic in boot 2"
stop_stack "$WORK/boot2"

echo "suspend-check: PASS=$PASS_COUNT FAIL=$FAIL_COUNT"
if [ "$FAIL_COUNT" -gt 0 ]; then
    echo "suspend-check: FAIL — $FAIL_COUNT case(s) failed" >&2
    exit 1
fi
echo "suspend-check: PASS — suspend + lid proven (power-state + lid-close-no-external-sleeps + lid-open-wakes + clamshell-default + menu suspend + malformed policy + power-policy-set + lid-action lock/ignore + idle suspend + logind simulate + gated simulate)"
