#!/bin/sh
# Pick the first wallpaper in the panel with Tab and Return.
# Usage: tests/nested-hyprland.sh tests/wallpaper-panel.sh TARGET_DIR
set -eu
bin=$1
dir=$(mktemp -d /tmp/hearth-wallpaper-panel-XXXXXX)
trap 'kill "$panel" 2>/dev/null || true; rm -rf -- "$dir"' EXIT
export HEARTH_WALLPAPER_DIR="$dir/walls" HEARTH_WALLPAPER_STATE="$dir/state" XDG_CACHE_HOME="$dir/cache"
mkdir "$HEARTH_WALLPAPER_DIR"
convert -size 1920x1080 gradient:'#203040-#a0b0c0' "$HEARTH_WALLPAPER_DIR/a.png"
convert -size 1920x1080 xc:'#804020' "$HEARTH_WALLPAPER_DIR/b.jpg"
"$bin/hearth" panel wallpaper &
panel=$!
for _ in $(seq 50); do
  hyprctl clients | grep -q 'title: Hearth — wallpaper' && break
  sleep 0.2
done
hyprctl clients | grep -q 'title: Hearth — wallpaper' || { echo "FAIL: no panel"; exit 1; }
sleep 1.5
wtype -k Tab
sleep 0.2
wtype -k Return
sleep 1.5
[ "$(cat "$dir/state" 2>/dev/null)" = "$HEARTH_WALLPAPER_DIR/a.png" ] ||
  { echo "FAIL: selection is '$(cat "$dir/state" 2>/dev/null)'"; exit 1; }
echo PASS
