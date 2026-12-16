#!/bin/sh
# Record two seconds of a nested Hyprland output with hearth-record.
# Usage: tests/nested-hyprland.sh tests/record-session.sh TARGET_DIR OUT_DIR
set -eu
bin=$1 out=$2
mkdir -p "$out"
dir=$(mktemp -d /tmp/hearth-record-XXXXXX)
trap '"$bin/hearth-record" stop >/dev/null 2>&1 || true; rm -rf -- "$dir"' EXIT
export HOME="$dir" HEARTH_RECORD_STATE="$dir/recording.json"
"$bin/hearth-record" status | grep -q '"idle"' || { echo "FAIL: not idle at start"; exit 1; }
path=$("$bin/hearth-record" start 2>"$out/record.log") || { cat "$out/record.log"; echo "FAIL: start"; exit 1; }
"$bin/hearth-record" status | grep -q '"recording"' || { echo "FAIL: status does not report the recording"; exit 1; }
! "$bin/hearth-record" start 2>/dev/null || { echo "FAIL: a second recording started"; exit 1; }
sleep 2
saved=$("$bin/hearth-record" stop) || { echo "FAIL: stop"; exit 1; }
[ "$saved" = "$path" ] || { echo "FAIL: stop reported $saved, not $path"; exit 1; }
[ -s "$path" ] || { echo "FAIL: $path is empty"; exit 1; }
"$bin/hearth-record" status | grep -q '"idle"' || { echo "FAIL: not idle after stop"; exit 1; }
cp "$path" "$out/"
echo PASS
