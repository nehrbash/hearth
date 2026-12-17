#!/bin/sh
# A --layer strip with two buttons takes clicks on the buttons and passes the rest through
# to the window beneath it.
# Usage: tests/nested-hyprland.sh tests/layer-input.sh TARGET_DIR [SCREENSHOT.png]
set -eu
bin=$1
shot=${2:-}
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d /tmp/hearth-layer-input-XXXXXX)
trap 'kill "$strip" "$producer" "$term" 2>/dev/null || true; rm -rf -- "$dir"' EXIT
: >"$dir/clicks"
: >"$dir/mouse"
alacritty -T under -e sh -c "stty raw -echo; printf '\\033[?1000h\\033[?1006h'; cat -v >'$dir/mouse'" \
  >/dev/null 2>&1 &
term=$!
sleep 2
"$bin/hearth" --layer --edge top --thickness 40 --ui-socket "$dir/ui.sock" 2>"$dir/log" &
strip=$!
for _ in $(seq 100); do
  hyprctl layers | grep -q 'namespace: hearth' && break
  sleep 0.2
done
python3 -I "$here/support/layer_producer.py" "$dir/ui.sock" "$dir/clicks" &
producer=$!
sleep 2
size() { hyprctl -j monitors | grep -m1 "\"$1\"" | tr -dc 0-9; }
width=$(size width)
height=$(size height)
click() { python3 -I "$here/support/vptr.py" "$1" "$2" "$width" "$height"; sleep 0.5; }
[ -z "$shot" ] || grim "$shot" || echo "grim cannot capture the nested output"
click 60 20
click 160 20
click 600 20
click 1000 20
click 600 600
echo "producer got: $(tr '\n' ' ' <"$dir/clicks")"
echo "window got: $(wc -c <"$dir/mouse") bytes"
[ "$(cat "$dir/clicks")" = "a
b" ] || { echo "FAIL: buttons did not receive exactly their clicks"; cat "$dir/log"; exit 1; }
presses=$(grep -o '\[<0;[0-9]*;[0-9]*M' "$dir/mouse" | wc -l)
[ "$presses" -eq 3 ] || { echo "FAIL: window saw $presses presses, want 3 (600,20 1000,20 600,600)"; cat -v "$dir/mouse"; exit 1; }
! grep -qi 'error' "$dir/log" || { cat "$dir/log"; echo "FAIL: renderer reported errors"; exit 1; }
echo PASS
