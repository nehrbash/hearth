#!/bin/sh
# A panel that shares the keyboard takes it on opening, gives it to a window on another
# output, and takes it back when the pointer returns.
# Usage: tests/nested-hyprland.sh tests/shared-keyboard.sh TARGET_DIR CONFIG_DIR PANEL
set -eu
bin=$1 config=$2 name=$3
here=$(cd "$(dirname "$0")" && pwd)
typed=$(mktemp /tmp/hearth-shared-XXXXXX)
panel= window=
trap 'kill $panel $window 2>/dev/null || true; rm -f -- "$typed"' EXIT
for output in LEFT RIGHT; do hyprctl output create headless $output >/dev/null; done
hyprctl eval "hl.monitor({output='LEFT',mode='1280x800@60',position='0x0',scale=1})" >/dev/null
hyprctl eval "hl.monitor({output='RIGHT',mode='1280x800@60',position='1280x0',scale=1})" >/dev/null
hyprctl eval "hl.monitor({output='WAYLAND-1',disabled=true})" >/dev/null
sleep 1
point() { python3 -I "$here/support/vptr.py" "$1" 400 "$2"; sleep 0.5; }
point 1900 move
alacritty -e sh -c "stty raw -echo; cat >'$typed'" >/dev/null 2>&1 &
window=$!
sleep 1.5
point 200 move
HEARTH_BIN=$bin "$bin/hearth" panel "$name" --config "$config" >/dev/null 2>&1 &
panel=$!
sleep 4
expect() {
  sleep 0.5
  [ "$(cat "$typed")" = "$1" ] || { echo "FAIL: $2: the window has '$(cat "$typed")'"; exit 1; }
}
wtype 1; expect "" "the panel did not take the keyboard"
point 1900 click
wtype a; expect a "the other output cannot be used"
point 200 move
wtype 2; expect a "the panel did not take the keyboard back"
echo PASS
