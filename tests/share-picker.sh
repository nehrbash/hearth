#!/bin/sh
# Cancel hearth-share-picker with Escape, pick the focused screen with Return, and
# the window after it with Tab and Return.
# Usage: tests/nested-hyprland.sh tests/share-picker.sh TARGET_DIR
set -eu
bin=$1
out=$(mktemp /tmp/hearth-share-XXXXXX)
trap 'rm -f -- "$out"' EXIT
export XDPH_WINDOW_SHARING_LIST='7[HC>]test[HT>]A window[HE>]0[HA>]'

# The panel is a window or an overlay, as the config root's panels.json says.
shown() { { hyprctl clients; hyprctl layers; } | grep -q 'title: Hearth — share\|namespace: hearth-stage'; }

# pick KEY... : open the picker, press each key, and wait for it to answer.
pick() {
  "$bin/hearth-share-picker" --allow-token >"$out" &
  picker=$!
  for _ in $(seq 50); do
    shown && break
    sleep 0.2
  done
  shown || { echo "FAIL: share panel did not open"; exit 1; }
  sleep 0.5
  for key; do
    wtype -k "$key"
    sleep 0.2
  done
  for _ in $(seq 50); do
    kill -0 "$picker" 2>/dev/null || break
    sleep 0.2
  done
  if kill -0 "$picker" 2>/dev/null; then kill "$picker"; echo "FAIL: picker still running after $*"; exit 1; fi
  wait "$picker" || { echo "FAIL: picker exited $? after $*"; exit 1; }
}

pick Escape
[ ! -s "$out" ] || { echo "FAIL: cancel printed $(cat "$out")"; exit 1; }

screen=$(hyprctl -j monitors | grep -o '"name": *"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/')
pick Return
reply=$(cat "$out")
[ "$reply" = "[SELECTION]r/screen:$screen" ] || { echo "FAIL: Return printed '$reply', not screen:$screen"; exit 1; }
pick Tab Return
reply=$(cat "$out")
[ "$reply" = "[SELECTION]r/window:7" ] || { echo "FAIL: Tab Return printed '$reply', not window:7"; exit 1; }
echo PASS
