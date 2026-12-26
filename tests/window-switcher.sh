#!/bin/sh
# Switch back to the previous window with Return, then close one with Ctrl+W.
# Usage: tests/nested-hyprland.sh tests/window-switcher.sh TARGET_DIR
set -eu
bin=$1
trap 'kill "$panel" "$one" "$two" 2>/dev/null || true' EXIT
active() { hyprctl -j activewindow | grep -m1 '"title"' | cut -d'"' -f4; }
count() { hyprctl -j clients | grep -c '"pid"'; }
open_panel() {
  "$bin/hearth" panel switcher &
  panel=$!
  for _ in $(seq 100); do
    hyprctl layers | grep -q 'namespace: hearth-stage' && break
    sleep 0.2
  done
  hyprctl layers | grep -q 'namespace: hearth-stage' || { echo "FAIL: no panel"; exit 1; }
  sleep 1.5
}
alacritty -T first >/dev/null 2>&1 &
one=$!
sleep 1.5
alacritty -T second >/dev/null 2>&1 &
two=$!
sleep 1.5
[ "$(active)" = second ] || { echo "FAIL: setup focus is '$(active)'"; exit 1; }
open_panel
wtype -k Return
sleep 1
[ "$(active)" = first ] || { echo "FAIL: Return focused '$(active)'"; exit 1; }
open_panel
before=$(count)
wtype -M ctrl -k w -m ctrl
sleep 1.5
[ "$(count)" -lt "$before" ] || { echo "FAIL: Ctrl+W closed nothing"; exit 1; }
echo PASS
