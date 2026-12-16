#!/bin/sh
# Show notification toasts through a click-through overlay in a nested Hyprland.
# Usage: tests/nested-hyprland.sh tests/notification-popups.sh TARGET_DIR OUT_DIR
set -eu
bin=$1 out=$2
mkdir -p "$out"
dir=$(mktemp -d /tmp/hearth-popups-XXXXXX)
chmod 700 "$dir"
pids=
trap 'kill $pids 2>/dev/null || true; rm -rf -- "$dir"' EXIT
eval "$(dbus-launch --sh-syntax)"
pids="$pids $DBUS_SESSION_BUS_PID"
mkdir -m 700 "$dir/run" "$dir/state"
"$bin/hearth-notifications" --socket "$dir/run/server.sock" --state "$dir/state/history.json" \
  --bus-address "$DBUS_SESSION_BUS_ADDRESS" --no-hyprland-fullscreen 2>"$out/server.log" &
pids="$pids $!"
"$bin/hearth" --stage --channel notification-popups --ui-socket "$dir/run/ui.sock" \
  --stage-control "$dir/run/control.sock" 2>"$out/overlay.log" &
pids="$pids $!"
sleep 2
guile --no-auto-compile -L scheme scheme/notification-popups.scm \
  "$dir/run/ui.sock" "$dir/run/server.sock" "$dir/run/control.sock" 2>"$out/popups.log" &
pids="$pids $!"
sleep 2
status() { "$bin/hearth" stage status --socket "$dir/run/control.sock"; }
status | grep -q '"visible":false' || { status; echo "FAIL: overlay shown without toasts"; exit 1; }

notify-send -a hearth-test "First toast" "Body of the first toast"
notify-send -a hearth-test -u critical "Second toast" "An urgent one"
sleep 2
status | grep -q '"visible":true' || { status; cat "$out/popups.log"; echo "FAIL: toasts did not show the overlay"; exit 1; }
# The channel is sensitive, so stage inspection refuses; the compositor capture is evidence only.
timeout 5 grim "$out/toasts.png" || echo "no capture"

sleep 6
status | grep -q '"visible":false' || { status; echo "FAIL: the overlay stayed up after the toasts expired"; exit 1; }
echo PASS
