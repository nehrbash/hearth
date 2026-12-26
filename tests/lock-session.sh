#!/bin/sh
# Drive hearth-lock against a private PAM policy inside a nested Hyprland.
# Usage: tests/nested-hyprland.sh tests/lock-session.sh HEARTH_LOCK OUT_DIR
set -eu
lock=$1 out=$2
mkdir -p "$out"
# A hidden nested compositor may never finish a capture; shots are evidence, not checks.
shot() { timeout 5 grim "$out/$1.png" || echo "no capture: $1"; }
dir=$(mktemp -d /tmp/hearth-lock-XXXXXX)
trap 'kill "$pid" 2>/dev/null || true; rm -rf -- "$dir"' EXIT
gcc -Wall -Wextra -Werror -shared -fPIC "$(dirname "$0")/../fixtures/pam-test.c" -o "$dir/pam_fixture.so" -lpam
printf 'auth required %s mode=password\naccount required %s mode=password\n' \
  "$dir/pam_fixture.so" "$dir/pam_fixture.so" >"$dir/hearth-private"

# A fingerprint policy that succeeds without addressing the user must not unlock.
printf 'auth required %s mode=permit\naccount required %s mode=permit\n' \
  "$dir/pam_fixture.so" "$dir/pam_fixture.so" >"$dir/hearth-silent"
mkdir "$dir/root"
: >"$dir/root/config.scm"
cat >"$dir/root/lock.json" <<'JSON'
{"motion":true,"icon_font":"Sans","icons":{"lock":"L"},
 "palette":{"file":"/nonexistent","object":"colours","colors":{"primary":"primary"}},
 "backdrop":{"wallpaper":true,"shader":"absent.wgsl","images":["absent.png"]},
 "left":["weather","media"],"right":["resources","notifications","fetch"],
 "session":[{"label":"Nothing","command":["true"]}],
 "avatar":{"path":"/nonexistent","frame":"absent.png"},
 "fingerprint":{"service":"hearth-silent"}}
JSON

"$lock" --service hearth-private --config-dir "$dir" --config "$dir/root" \
  ${HEARTH_LOCK_WALLPAPER:+--wallpaper "$HEARTH_LOCK_WALLPAPER"} 2>"$out/lock.log" &
pid=$!
sleep 6
kill -0 "$pid" || { cat "$out/lock.log"; echo "FAIL: locker exited at start or a silent policy unlocked it"; exit 1; }
shot 1-locked

wtype "wrong"
sleep 0.3
shot 2-typed
wtype -k Return
sleep 1.5
kill -0 "$pid" || { echo "FAIL: a wrong password ended the lock"; exit 1; }
shot 3-denied

wtype "hearth-test-secret"
wtype -k Return
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  kill -0 "$pid" 2>/dev/null || break
  sleep 0.25
done
if kill -0 "$pid" 2>/dev/null; then
  shot 4-stuck
  echo "FAIL: the right password did not unlock"
  exit 1
fi
wait "$pid" || { cat "$out/lock.log"; echo "FAIL: locker exited with an error"; exit 1; }
shot 4-unlocked
echo PASS
