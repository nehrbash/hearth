#!/bin/sh
# Run a harmless action from the Guix panel with Tab and Return, and check
# that the detached runner finishes after the panel closes.
# Usage: tests/nested-hyprland.sh tests/guix-panel.sh TARGET_DIR
set -eu
bin=$1
dir=$(mktemp -d /tmp/hearth-guix-panel-XXXXXX)
trap 'kill "$panel" 2>/dev/null || true; rm -rf -- "$dir"' EXIT
export XDG_CONFIG_HOME="$dir/config" XDG_STATE_HOME="$dir/state"
unset BURL_DEFAULTS_FILE
mkdir -p "$XDG_CONFIG_HOME/hearth"
printf '%s\n' '{"actions":[{"id":"demo","label":"Demo","command":["sh","-c","echo started; sleep 2; echo finished"]}]}' \
  >"$XDG_CONFIG_HOME/hearth/guix.json"
"$bin/hearth" panel guix &
panel=$!
for _ in $(seq 100); do
  hyprctl clients | grep -q 'title: Hearth — guix' && break
  sleep 0.2
done
hyprctl clients | grep -q 'title: Hearth — guix' || { echo "FAIL: no panel"; exit 1; }
sleep 1.5
wtype -k Tab
sleep 0.2
wtype -k Return
sleep 1
kill "$panel"
status="$XDG_STATE_HOME/hearth/guix/status.json"
grep -q '"exit":null' "$status" || { echo "FAIL: action not running: $(cat "$status" 2>/dev/null)"; exit 1; }
sleep 3
grep -q '"exit":0' "$status" || { echo "FAIL: action did not finish: $(cat "$status")"; exit 1; }
grep -q finished "$XDG_STATE_HOME/hearth/guix/log" || { echo "FAIL: no log"; exit 1; }
echo PASS
