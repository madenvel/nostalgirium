#!/usr/bin/env python3
"""Minimal WebSocket client to validate the nostalgirium stream end-to-end.

Performs the RFC6455 handshake by hand (no deps), reads the config message
and a batch of video/audio frames, sends a key event, and reports stats.
"""
import socket, base64, hashlib, os, struct, sys, json, time

HOST, PORT = "127.0.0.1", 8080
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

# Leftover bytes read past the HTTP header (the server sends the config frame
# immediately after the handshake response, often in the same TCP segment).
LEFTOVER = b""

def recv_exact(sock, n):
    global LEFTOVER
    buf = LEFTOVER[:n]
    LEFTOVER = LEFTOVER[n:]
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise ConnectionError("closed")
        buf += chunk
    return buf

def read_frame(sock):
    b0, b1 = recv_exact(sock, 2)
    opcode = b0 & 0x0f
    length = b1 & 0x7f
    if length == 126:
        length = struct.unpack(">H", recv_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack(">Q", recv_exact(sock, 8))[0]
    payload = recv_exact(sock, length) if length else b""
    return opcode, payload

def send_text(sock, s):
    data = s.encode()
    mask = os.urandom(4)
    masked = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
    hdr = bytes([0x81, 0x80 | len(data)])  # FIN+text, masked, len<126
    sock.sendall(hdr + mask + masked)

def main():
    s = socket.create_connection((HOST, PORT))
    key = base64.b64encode(os.urandom(16)).decode()
    req = (f"GET / HTTP/1.1\r\nHost: {HOST}:{PORT}\r\nUpgrade: websocket\r\n"
           f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
           f"Sec-WebSocket-Version: 13\r\n\r\n")
    s.sendall(req.encode())

    # Read + validate handshake response, preserving any bytes past the header.
    global LEFTOVER
    resp = b""
    while b"\r\n\r\n" not in resp:
        resp += s.recv(1024)
    head, rest = resp.split(b"\r\n\r\n", 1)
    LEFTOVER = rest
    head = head.decode()
    assert "101" in head.split("\r\n")[0], head
    expect = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    accept = next(l.split(":", 1)[1].strip() for l in head.split("\r\n")
                  if l.lower().startswith("sec-websocket-accept:"))
    assert accept == expect, f"bad accept {accept} != {expect}"
    print("handshake: OK (Sec-WebSocket-Accept verified)")

    cfg = None
    vcount = acount = 0
    vbytes = abytes = 0
    sent_key = False
    t0 = time.time()
    while time.time() - t0 < 2.0:
        op, payload = read_frame(s)
        if op == 0x1:  # text = config
            cfg = json.loads(payload)
            print("config:", json.dumps(cfg))
        elif op == 0x2:  # binary
            tag = payload[0:1]
            if tag == b"V":
                vcount += 1; vbytes = len(payload)
            elif tag == b"A":
                acount += 1; abytes = len(payload)
            if not sent_key and cfg:
                send_text(s, "D:KeyP")  # press P
                sent_key = True
                print("sent key event: D:KeyP")
    dt = time.time() - t0
    print(f"video frames: {vcount} ({vcount/dt:.1f}/s), payload {vbytes} bytes")
    print(f"audio frames: {acount} ({acount/dt:.1f}/s), payload {abytes} bytes")
    if cfg:
        exp_v = cfg["width"] * cfg["height"] + 1
        exp_a = cfg["samplesPerFrame"] * 4 + 1
        print(f"video payload expected {exp_v}: {'OK' if vbytes==exp_v else 'MISMATCH'}")
        print(f"audio payload expected {exp_a}: {'OK' if abytes==exp_a else 'MISMATCH'}")
    ok = cfg and vcount > 80 and acount > 80 and vbytes == cfg["width"]*cfg["height"]+1
    print("RESULT:", "PASS" if ok else "FAIL")
    s.close()

if __name__ == "__main__":
    main()
