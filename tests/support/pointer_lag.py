"""Producer for bench-pointer.sh: a list of hoverable rows that logs when hover events arrive.

Usage: pointer_lag.py UI_SOCKET REPAINT
REPAINT 1 answers each hover with a patch, as a panel that redraws on hover does.
Prints `KEY EVENT MONOTONIC_NS` for each input event.
"""

import json
import socket
import sys
import time

path, repaint = sys.argv[1], sys.argv[2] == "1"
for _ in range(100):
    conn = socket.socket(socket.AF_UNIX)
    try:
        conn.connect(path)
        break
    except OSError:
        conn.close()
        time.sleep(0.1)
else:
    sys.exit("no renderer socket")


def send(message):
    conn.sendall((json.dumps(message) + "\n").encode())


rows = [{"key": "back", "kind": "rect", "bounds": [0, 0, 1280, 800], "color": [0.05, 0.05, 0.08, 1]}]
for i in range(20):
    y = 40 * i
    rows += [
        {"key": f"row-{i}", "kind": "rect", "bounds": [100, y, 600, 40], "input": True,
         "color": [0.1, 0.1, 0.15, 1], "transition_ms": 150,
         "states": {"hover": {"color": [0.3, 0.5, 0.3, 1]}}},
        {"key": f"name-{i}", "kind": "text", "bounds": [120, y + 4, 300, 20], "text": f"Row number {i}",
         "font_size": 14, "color": [1, 1, 1, 1]},
        {"key": f"note-{i}", "kind": "text", "bounds": [120, y + 22, 500, 16],
         "text": f"A longer line of secondary text for {i}", "font_size": 11, "color": [0.7, 0.7, 0.7, 1]},
    ]
send({"type": "hello", "major": 2, "capabilities": ["channels", "patch", "input"]})
send({"type": "baseline", "channel": "desktop", "epoch": 1, "seq": 1, "nodes": rows})
seq = 1
for line in conn.makefile():
    message = json.loads(line)
    if message.get("type") != "input":
        continue
    print(message["key"], message["event"], time.monotonic_ns(), flush=True)
    if repaint:
        seq += 1
        send({"type": "patch", "channel": "desktop", "epoch": 1, "seq": seq, "remove": [],
              "upsert": [{**rows[-1], "text": f"Hovered {seq}"}]})
