#!/bin/sh
# Flash the volume OSD through a pass-through overlay in a nested Hyprland.
# Usage: tests/nested-hyprland.sh tests/volume-osd.sh TARGET_DIR OUT_DIR
set -eu
bin=$1 out=$2
mkdir -p "$out"
dir=$(mktemp -d /tmp/hearth-osd-XXXXXX)
chmod 700 "$dir"
pids=
trap 'exec 3>&-; kill $pids 2>/dev/null || true; rm -rf -- "$dir"' EXIT
envelope() {
  printf '{"service":"pipewire","status":"available","state":{"defaults":{"sink":"s"},"nodes":[{"kind":"sink","name":"s","channel_volumes_linear":[%s,%s],"mute":%s}]}}\n' "$1" "$1" "$2"
}
"$bin/hearth" --stage --channel volume-osd --ui-socket "$dir/ui.sock" \
  --stage-control "$dir/control.sock" 2>"$out/overlay.log" &
pids="$pids $!"
sleep 2
mkfifo "$dir/audio"
guile --no-auto-compile -L scheme scheme/volume-osd.scm "$dir/ui.sock" "$dir/control.sock" \
  <"$dir/audio" 2>"$out/osd.log" &
pids="$pids $!"
exec 3>"$dir/audio"
status() { "$bin/hearth" stage status --socket "$dir/control.sock"; }

envelope 0.125 false >&3
sleep 1
status | grep -q '"visible":false' || { status; echo "FAIL: the first observation showed the OSD"; exit 1; }

envelope 0.216 false >&3
sleep 0.5
status | grep -q '"visible":true' || { status; cat "$out/osd.log"; echo "FAIL: a volume change did not show the OSD"; exit 1; }
"$bin/hearth" stage inspect --socket "$dir/control.sock" --png "$out/osd.png" >/dev/null || echo "no capture"

sleep 2
status | grep -q '"visible":false' || { status; echo "FAIL: the OSD stayed up"; exit 1; }

envelope 0.216 true >&3
sleep 0.5
status | grep -q '"visible":true' || { status; echo "FAIL: muting did not show the OSD"; exit 1; }
echo PASS
