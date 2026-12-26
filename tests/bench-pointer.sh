#!/bin/sh
# How far hover events fall behind a pointer moving at 1 kHz over a list of rows.
# Usage: tests/nested-hyprland.sh tests/bench-pointer.sh HEARTH_BINARY
set -eu
: "${HYPRLAND_INSTANCE_SIGNATURE:?run through tests/nested-hyprland.sh}"
hearth=$1
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d /tmp/hearth-pointer-XXXXXX)
pids=
trap 'kill $pids 2>/dev/null || true; rm -rf -- "$work"' EXIT
hyprctl output create headless BENCH >/dev/null
hyprctl eval "hl.monitor({output='BENCH',mode='1280x800@60',position='0x0',scale=1})" >/dev/null
sleep 1
for repaint in 0 1; do
  "$hearth" --stage --stage-visible --monitor BENCH --channel desktop \
    --ui-socket "$work/ui-$repaint.sock" --stage-control "$work/ctl-$repaint.sock" 2>"$work/err-$repaint" &
  stage=$!
  python3 -I "$here/support/pointer_lag.py" "$work/ui-$repaint.sock" "$repaint" >"$work/log-$repaint" &
  producer=$!
  pids="$pids $stage $producer"
  sleep 3
  python3 -I "$here/support/vptr.py" 400 700 move
  sleep 1
  end=$(python3 -I "$here/support/vptr.py" 400 700 sweep)
  sleep 6
  python3 -I - "$work/ctl-$repaint.sock" "$work/log-$repaint" "$end" "$repaint" <<'PY'
import json, socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(5); s.connect(sys.argv[1])
s.sendall(b'{"command":"status"}\n')
status = json.loads(s.makefile().readline())
rows = [line.split() for line in open(sys.argv[2])]
end = int(sys.argv[3])
last = max((int(t) for _, _, t in rows), default=0)
inside = None
for key, event, _ in rows:
    inside = key if event == "hover_enter" else None if key == inside and event == "hover_leave" else inside
print(f"repaint={sys.argv[4]} last_event_after_motion_ms={(last - end) / 1e6:.1f} events={len(rows)} "
      f"frames={status['frames']} producer_hover={inside} (want row-17) errors={len(status['errors'])}")
PY
  kill $stage $producer 2>/dev/null || true
  wait $stage $producer 2>/dev/null || true
done
