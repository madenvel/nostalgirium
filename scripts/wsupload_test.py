#!/usr/bin/env python3
"""Validate WebSocket snapshot upload: connect, check the boot border is
white, upload a .sna via a binary 'S' message, then confirm the streamed
frames change to the snapshot's red border."""
import socket, base64, hashlib, os, struct, sys, json, time

HOST, PORT = "127.0.0.1", 8080
SNA = sys.argv[1]

LEFTOVER = b""

def recv_exact(s, n):
    global LEFTOVER
    b = LEFTOVER[:n]
    LEFTOVER = LEFTOVER[n:]
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c: raise ConnectionError("closed")
        b += c
    return b

def read_frame(s):
    b0, b1 = recv_exact(s, 2)
    ln = b1 & 0x7f
    if ln == 126: ln = struct.unpack(">H", recv_exact(s, 2))[0]
    elif ln == 127: ln = struct.unpack(">Q", recv_exact(s, 8))[0]
    return b0 & 0x0f, (recv_exact(s, ln) if ln else b"")

def send_binary(s, data):
    mask = os.urandom(4)
    masked = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
    n = len(data)
    if n < 126: hdr = bytes([0x82, 0x80 | n])
    elif n < 65536: hdr = bytes([0x82, 0x80 | 126]) + struct.pack(">H", n)
    else: hdr = bytes([0x82, 0x80 | 127]) + struct.pack(">Q", n)
    s.sendall(hdr + mask + masked)

s = socket.create_connection((HOST, PORT))
key = base64.b64encode(os.urandom(16)).decode()
s.sendall((f"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
           f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
resp = b""
while b"\r\n\r\n" not in resp: resp += s.recv(1024)
LEFTOVER = resp.split(b"\r\n\r\n", 1)[1]

cfg = None
def border_of(payload):  # top-left pixel = border colour index
    return payload[1]

# Read config + a boot frame.
boot_border = None
for _ in range(200):
    op, p = read_frame(s)
    if op == 0x1: cfg = json.loads(p)
    elif op == 0x2 and p[:1] == b"V" and cfg:
        boot_border = border_of(p); break
print("boot border index:", boot_border, "(expect 7 = white)")

# Upload the file, tagged by extension ('S' sna, 'Z' z80, 'T' tap).
data = open(SNA, "rb").read()
ext = SNA.lower().rsplit(".", 1)[-1]
tag = {"z80": b"Z", "tap": b"T"}.get(ext, b"S")
send_binary(s, tag + data)
print(f"uploaded {len(data)}-byte {ext} (tag {tag.decode()})")

# Watch for the border to change to the snapshot's red (2).
changed = None
t0 = time.time()
while time.time() - t0 < 2.0:
    op, p = read_frame(s)
    if op == 0x2 and p[:1] == b"V":
        b = border_of(p)
        if b != boot_border:
            changed = b; break
print("post-load border index:", changed, "(expect 2 = red)")
print("RESULT:", "PASS" if changed == 2 else "FAIL")
s.close()
