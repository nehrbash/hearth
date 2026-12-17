#!/bin/sh
# Open the capture panel as a bar popout, expect an overlay layer instead of a
# window, and close it with Escape.
# Usage: tests/nested-hyprland.sh tests/popout-panel.sh TARGET_DIR
set -eu
bin=$1
output=$(hyprctl -j monitors | grep -o '"name": *"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/')
"$bin/hearth" panel capture --anchor "$output" right 1856 188 64 24 &
panel=$!
for _ in $(seq 50); do
  hyprctl layers | grep -q 'namespace: hearth-stage' && break
  sleep 0.2
done
hyprctl layers | grep -q 'namespace: hearth-stage' || { echo "FAIL: no popout layer"; exit 1; }
! hyprctl clients | grep -q 'title: Hearth — capture' || { echo "FAIL: popout opened a window"; exit 1; }
sleep 0.5
wtype -k Escape
for _ in $(seq 50); do
  kill -0 "$panel" 2>/dev/null || break
  sleep 0.2
done
if kill -0 "$panel" 2>/dev/null; then kill "$panel"; echo "FAIL: Escape left the popout open"; exit 1; fi
echo PASS
