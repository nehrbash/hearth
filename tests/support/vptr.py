"""Click at a point of the compositor's layout through zwlr_virtual_pointer_v1.

Usage: vptr.py X Y WIDTH HEIGHT [right]   (WIDTH and HEIGHT are the layout extent)
"""

import os
import socket
import struct
import sys

x, y, width, height = (int(value) for value in sys.argv[1:5])
button = 0x111 if sys.argv[5:] == ["right"] else 0x110
path = os.environ["WAYLAND_DISPLAY"]
if not path.startswith("/"):
    path = os.path.join(os.environ["XDG_RUNTIME_DIR"], path)
conn = socket.socket(socket.AF_UNIX)
conn.connect(path)


def pad(data):
    return data + b"\0" * (-len(data) % 4)


def string(text):
    raw = text.encode() + b"\0"
    return struct.pack("<I", len(raw)) + pad(raw)


def send(obj, opcode, body=b""):
    conn.sendall(struct.pack("<II", obj, ((8 + len(body)) << 16) | opcode) + body)


def events():
    buffer = b""
    while True:
        while len(buffer) >= 8:
            obj, word = struct.unpack_from("<II", buffer)
            size = word >> 16
            if len(buffer) < size:
                break
            yield obj, word & 0xFFFF, buffer[8:size]
            buffer = buffer[size:]
        chunk = conn.recv(4096)
        if not chunk:
            sys.exit("compositor closed the connection")
        buffer += chunk


stream = events()


def roundtrip(callback, on_event=None):
    send(1, 0, struct.pack("<I", callback))
    for obj, opcode, body in stream:
        if obj == callback and opcode == 0:
            return
        if on_event:
            on_event(obj, opcode, body)


globals_ = {}


def collect(obj, opcode, body):
    if obj == 2 and opcode == 0:
        name, length = struct.unpack_from("<II", body)
        interface = body[8 : 8 + length - 1].decode()
        version = struct.unpack_from("<I", body, 8 + len(pad(b"\0" * length)))[0]
        globals_.setdefault(interface, (name, version))


send(1, 1, struct.pack("<I", 2))
roundtrip(3, collect)

for needed in ("wl_seat", "zwlr_virtual_pointer_manager_v1"):
    if needed not in globals_:
        sys.exit(f"compositor lacks {needed}")


def bind(interface, new_id):
    name, version = globals_[interface]
    send(2, 0, struct.pack("<I", name) + string(interface) + struct.pack("<II", version, new_id))


bind("wl_seat", 4)
bind("zwlr_virtual_pointer_manager_v1", 5)
send(5, 0, struct.pack("<II", 4, 6))
send(6, 1, struct.pack("<IIIII", 0, x, y, width, height))
send(6, 4)
roundtrip(7)
for time_ms, state in ((1, 1), (2, 0)):
    send(6, 2, struct.pack("<III", time_ms, button, state))
    send(6, 4)
roundtrip(8)
