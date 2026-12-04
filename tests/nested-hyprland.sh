#!/bin/sh
# Run a command inside a private Hyprland session nested in, and hidden from, the parent.
# Usage: tests/nested-hyprland.sh COMMAND [ARG...]
#
# HEARTH_NESTED_HYPRLAND  compositor binary (default: Home's Hyprland; Cellar
#                         builds lack the host GPU transformation)
# HEARTH_NESTED_WORKSPACE parent special workspace that hides the nested window
#                         (default special:hearth-tests)
# HEARTH_NESTED_TIMEOUT   seconds to wait for readiness (default 20)
set -eu

[ "$#" -gt 0 ] || { echo "usage: $0 COMMAND [ARG...]" >&2; exit 64; }

compositor=${HEARTH_NESTED_HYPRLAND:-$HOME/.guix-home/profile/bin/Hyprland}
hidden=${HEARTH_NESTED_WORKSPACE:-special:hearth-tests}
timeout=${HEARTH_NESTED_TIMEOUT:-20}
command -v hyprctl >/dev/null || { echo "hyprctl not found" >&2; exit 69; }
[ -x "$compositor" ] || { echo "no compositor at $compositor" >&2; exit 69; }

# Aquamarine has no headless primary backend: without a parent display or a DRM
# seat, backend creation fails, so the session always nests in the parent.
parent_display=${WAYLAND_DISPLAY:?needs a parent Wayland session}
case $parent_display in
  /*) ;;
  *) parent_display=${XDG_RUNTIME_DIR:?}/$parent_display ;;
esac

# Unix socket paths cap near 107 bytes, so stay out of long TMPDIR values.
runtime=$(mktemp -d /tmp/hearth-nested-XXXXXX)
chmod 700 "$runtime"
pid=

cleanup() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ -n "$pid" ]; then
    kill -s TERM -- "-$pid" 2>/dev/null || kill -s TERM "$pid" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    kill -s KILL -- "-$pid" 2>/dev/null || kill -s KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  if [ "$status" -ne 0 ] && [ -n "${HEARTH_NESTED_KEEP_LOG:-}" ] &&
     [ -f "$runtime/compositor.log" ]; then
    cp "$runtime/compositor.log" "$HEARTH_NESTED_KEEP_LOG" || true
  fi
  case $runtime in
    /tmp/hearth-nested-*) rm -rf -- "$runtime" ;;
  esac
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM

# An empty output name matches the nested window's output.
cat >"$runtime/test.lua" <<'LUA'
hl.monitor({output='',mode='1280x800@60',position='auto',scale=1})
hl.config({misc={disable_hyprland_logo=true,disable_splash_rendering=true}})
LUA

fail() {
  echo "nested-hyprland: $1" >&2
  [ -f "$runtime/compositor.log" ] && tail -n 30 "$runtime/compositor.log" >&2
  exit 1
}

# Subshell so nothing here leaks into the test environment.
(
  export XDG_RUNTIME_DIR=$runtime
  export HYPRLAND_NO_SD_NOTIFY=1 HYPRLAND_NO_SD_VARS=1
  unset HYPRLAND_INSTANCE_SIGNATURE DISPLAY WAYLAND_SOCKET
  export WAYLAND_DISPLAY=$parent_display
  export AQ_DRM_DEVICES=/dev/null AQ_NO_KMS_REQUIREMENT=1
  exec setsid "$compositor" --config "$runtime/test.lua" \
    >"$runtime/compositor.log" 2>&1
) &
pid=$!

signature=
elapsed=0
limit=$((timeout * 10))
while [ "$elapsed" -lt "$limit" ]; do
  kill -0 "$pid" 2>/dev/null || fail "compositor exited during startup"
  for socket in "$runtime"/hypr/*/.socket.sock; do
    [ -S "$socket" ] || continue
    signature=${socket%/.socket.sock}
    signature=${signature##*/}
  done
  [ -n "$signature" ] && break
  sleep 0.1
  elapsed=$((elapsed + 1))
done
[ -n "$signature" ] || fail "no control socket within ${timeout}s"

ctl() { XDG_RUNTIME_DIR=$runtime hyprctl -i "$signature" "$@"; }

while ! ctl monitors -j 2>/dev/null | grep -q '"name"'; do
  elapsed=$((elapsed + 1))
  [ "$elapsed" -lt "$limit" ] || fail "no output within ${timeout}s"
  sleep 0.1
done

display=
while [ -z "$display" ]; do
  for socket in "$runtime"/wayland-*; do
    case $socket in *.lock) continue ;; esac
    [ -S "$socket" ] && display=${socket##*/}
  done
  [ -n "$display" ] && break
  elapsed=$((elapsed + 1))
  [ "$elapsed" -lt "$limit" ] || fail "no Wayland socket within ${timeout}s"
  sleep 0.1
done

# Hosts with a parent window rule never show it; elsewhere it flashes once.
if [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
  hyprctl dispatch movetoworkspacesilent "$hidden,pid:$pid" >/dev/null 2>&1 || true
fi

# Tests must not reach the owner's bus or X server.
unset DISPLAY DBUS_SESSION_BUS_ADDRESS
export XDG_RUNTIME_DIR=$runtime
export WAYLAND_DISPLAY=$display
export HYPRLAND_INSTANCE_SIGNATURE=$signature
export HEARTH_REQUIRE_DISPLAY=1
# A foreground command would defer the HUP/TERM trap until it exits.
"$@" <&0 &
child=$!
trap 'kill -s TERM "$child" 2>/dev/null; exit 130' INT
trap 'kill -s TERM "$child" 2>/dev/null; exit 143' HUP TERM
wait "$child"
