#!/bin/sh
# Drive hearth-idle stages inside a nested Hyprland.
# Usage: tests/nested-hyprland.sh tests/idle-session.sh HEARTH_IDLE OUT_DIR
set -eu
idle=$1 out=$2
mkdir -p "$out"
dir=$(mktemp -d /tmp/hearth-idle-XXXXXX)
pid=
trap 'kill $pid 2>/dev/null || true; rm -rf -- "$dir"' EXIT

"$idle" --timeout 1 "echo idled >>'$dir/events'" --resume "echo resumed >>'$dir/events'" \
  --timeout 60 "echo late >>'$dir/events'" 2>"$out/idle.log" &
pid=$!
sleep 2.5
kill -0 "$pid" || { cat "$out/idle.log"; echo "FAIL: hearth-idle exited"; exit 1; }
grep -qx idled "$dir/events" || { echo "FAIL: the one-second stage did not fire"; exit 1; }
! grep -q late "$dir/events" || { echo "FAIL: the sixty-second stage fired early"; exit 1; }
! grep -q resumed "$dir/events" || { echo "FAIL: resumed without input"; exit 1; }

wtype -k Shift_L
sleep 0.5
grep -qx resumed "$dir/events" || { cat "$dir/events"; echo "FAIL: input did not resume the stage"; exit 1; }
sleep 2
[ "$(grep -cx idled "$dir/events")" -eq 2 ] || { cat "$dir/events"; echo "FAIL: the stage did not re-arm after input"; exit 1; }

kill "$pid"
: >"$dir/events"
: >"$dir/awake"
"$idle" --inhibit-file "$dir/awake" --timeout 3 "echo idled >>'$dir/events'" 2>>"$out/idle.log" &
pid=$!
sleep 5
! grep -q idled "$dir/events" || { echo "FAIL: a held stage fired"; exit 1; }
rm "$dir/awake"
sleep 7
grep -qx idled "$dir/events" || { echo "FAIL: the stage did not fire after the hold ended"; exit 1; }
echo PASS
