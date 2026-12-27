"""Minimal channel producer for a --layer renderer.

Usage: layer_producer.py SOCKET EVENTS_LOG
Baseline: two buttons on a strip and a third that slides in from outside it. Keeps the
channel live with pings and appends the key of every activate event to EVENTS_LOG.
"""

import json
import socket
import sys
import threading
import time

path, log = sys.argv[1], sys.argv[2]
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

lock = threading.Lock()


def send(message):
    with lock:
        conn.sendall((json.dumps(message) + "\n").encode())


send({"type": "hello", "major": 2, "capabilities": ["channels", "patch", "input"]})
nodes = [
    {"key": "strip", "kind": "rect", "bounds": [0, 0, 1280, 40], "color": [0.1, 0.1, 0.15, 0.9]},
    {"key": "a", "kind": "rect", "bounds": [20, 5, 80, 30], "input": True, "color": [0.2, 0.6, 0.3, 1]},
    {"key": "b", "kind": "rect", "bounds": [120, 5, 80, 30], "input": True, "color": [0.6, 0.3, 0.2, 1]},
]
slider = {"key": "c", "kind": "rect", "bounds": [220, 5, 80, 30], "input": True,
          "color": [0.2, 0.3, 0.6, 1], "transitions": {"offset": 200}}
send({"type": "baseline", "channel": "widget", "epoch": 1, "seq": 1,
      "nodes": nodes + [slider | {"offset": [0, -60]}]})
time.sleep(0.3)
send({"type": "patch", "channel": "widget", "epoch": 1, "seq": 2, "remove": [],
      "upsert": [slider | {"offset": [0, 0]}]})


def ping():
    while True:
        time.sleep(0.2)
        send({"type": "ping"})


threading.Thread(target=ping, daemon=True).start()
for line in conn.makefile():
    message = json.loads(line)
    if message.get("type") == "input" and message.get("event") == "activate":
        with open(log, "a") as out:
            out.write(message["key"] + "\n")
