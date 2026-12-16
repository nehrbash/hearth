#!/bin/sh
# Paint a wallpaper on the nested outputs, switch it, and expect no errors.
# Usage: tests/nested-hyprland.sh tests/wallpaper-session.sh TARGET_DIR
set -eu
bin=$1
dir=$(mktemp -d /tmp/hearth-wallpaper-XXXXXX)
trap 'kill "$painter" 2>/dev/null || true; rm -rf -- "$dir"' EXIT
export HEARTH_WALLPAPER_STATE="$dir/path.txt"
convert -size 320x200 gradient:'#203040-#a0b0c0' "$dir/a.png"
convert -size 200x320 xc:'#804020' "$dir/b.png"
"$bin/hearth-wallpaper" set "$dir/a.png"
[ "$("$bin/hearth-wallpaper" get)" = "$dir/a.png" ] || { echo "FAIL: get"; exit 1; }
"$bin/hearth-wallpaper" 2>"$dir/log" &
painter=$!
outputs=$(hyprctl monitors | grep -c '^Monitor ')
for _ in $(seq 50); do
  [ "$(hyprctl layers | grep -c 'namespace: hearth-wallpaper')" -ge "$outputs" ] && break
  sleep 0.2
done
[ "$(hyprctl layers | grep -c 'namespace: hearth-wallpaper')" -ge "$outputs" ] || { echo "FAIL: not on every output"; exit 1; }
"$bin/hearth-wallpaper" set "$dir/b.png"
sleep 2.5
kill -0 "$painter" || { cat "$dir/log"; echo "FAIL: painter exited"; exit 1; }
! "$bin/hearth-wallpaper" set "$dir/missing.png" 2>/dev/null || { echo "FAIL: set accepted a missing image"; exit 1; }
[ ! -s "$dir/log" ] || { cat "$dir/log"; echo "FAIL: painter reported errors"; exit 1; }
echo PASS
