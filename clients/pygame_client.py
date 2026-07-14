#!/usr/bin/env python3
"""Native low-latency frontend for nostalgirium.

Video + keyboard via pygame, audio via sounddevice (PortAudio). Speaks the
same WebSocket protocol as the web frontend, with the RFC 6455 client side
hand-rolled over a plain socket (stdlib only — see scripts/wsclient_test.py).

Compared to the browser this roughly halves audio latency: the PCM goes
straight into a PortAudio callback with a 30 ms jitter buffer, with no
browser output buffer, no user-gesture gate, and no tab throttling.

    pip install pygame sounddevice
    python3 clients/pygame_client.py [host:port] [game.sna|.z80|.tap]

Keys:  F1     toggle the on-screen key help
       F3/F4  volume down/up        F5  reset        F6  tape play/pause
       F7/F8  boot as 48K/128K      F11 fullscreen   Esc leave fullscreen
Everything else is sent to the Spectrum (Shift = CAPS, Ctrl = SYM SHIFT,
arrows = cursor/Kempston, Right Alt = Kempston fire). Drag & drop a
.sna/.z80/.tap file onto the window to load it.

Video is scaled by the largest integer factor that fits the window (crisp
pixels, black borders). The default window is 3x (960x720).
"""

import argparse
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import threading
import time

os.environ.setdefault("PYGAME_HIDE_SUPPORT_PROMPT", "1")
try:
    import pygame
except ImportError:
    sys.exit("pygame is required:  pip install pygame")
try:
    import sounddevice as sd

    _SD_ERR = None
except Exception as e:  # missing module or missing PortAudio library
    sd, _SD_ERR = None, e

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
GAME_TAGS = {"sna": b"S", "z80": b"Z", "tap": b"T"}


# ---------------------------------------------------------------------------
# WebSocket client (RFC 6455 over a plain socket, stdlib only)
# ---------------------------------------------------------------------------

class WSError(Exception):
    pass


class WS:
    """One client connection. Reads happen on the network thread; sends can
    come from both the UI thread (keys) and the network thread (pong), hence
    the send lock. The server never fragments messages (see src/ws.rs)."""

    def __init__(self, host, port):
        self.sock = socket.create_connection((host, port), timeout=5)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = b""
        self.send_lock = threading.Lock()
        key = base64.b64encode(os.urandom(16)).decode()
        req = (
            f"GET / HTTP/1.1\r\nHost: {host}:{port}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode())
        resp = b""
        while b"\r\n\r\n" not in resp:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise WSError("closed during handshake")
            resp += chunk
        head, self.buf = resp.split(b"\r\n\r\n", 1)
        if b" 101 " not in head.split(b"\r\n", 1)[0] + b" ":
            raise WSError("handshake refused: " + head.split(b"\r\n", 1)[0].decode(errors="replace"))
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest())
        if accept not in head:
            raise WSError("bad Sec-WebSocket-Accept")
        self.sock.settimeout(None)

    def _exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise WSError("connection closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def read_message(self):
        """Return (opcode, payload) for the next text/binary message,
        transparently answering pings."""
        while True:
            b0, b1 = self._exact(2)
            op, ln = b0 & 0x0F, b1 & 0x7F
            if ln == 126:
                ln = struct.unpack(">H", self._exact(2))[0]
            elif ln == 127:
                ln = struct.unpack(">Q", self._exact(8))[0]
            payload = self._exact(ln) if ln else b""
            if op == 0x9:  # ping
                self._send_frame(0xA, payload)
            elif op == 0x8:  # close
                raise WSError("server closed the connection")
            elif op in (0x1, 0x2):
                return op, payload
            # anything else (pong, stray continuation): skip

    def _send_frame(self, op, data):
        n = len(data)
        if n < 126:
            hdr = bytes([0x80 | op, 0x80 | n])
        elif n < 65536:
            hdr = bytes([0x80 | op, 0x80 | 126]) + struct.pack(">H", n)
        else:
            hdr = bytes([0x80 | op, 0x80 | 127]) + struct.pack(">Q", n)
        mask = os.urandom(4)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
        with self.send_lock:
            self.sock.sendall(hdr + mask + masked)

    def send_text(self, s):
        self._send_frame(0x1, s.encode())

    def send_binary(self, data):
        self._send_frame(0x2, data)

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# Audio: PortAudio callback fed from a bounded ring buffer
# ---------------------------------------------------------------------------

class AudioPlayer:
    """The server sends one ~20 ms chunk of mono f32 PCM per video frame.
    The callback drains a ring buffer; playback starts once MIN_FILL is
    buffered and the buffer is capped at MAX_FILL (dropping the oldest
    audio), the same bounded-lead policy as the web frontend — this is also
    what absorbs the tiny rate mismatch when the device can't open at the
    stream's exact rate and we fall back to 44100 Hz (~0.05% drift)."""

    MIN_FILL = 0.030  # seconds buffered before playback (re)starts
    MAX_FILL = 0.070  # cap: beyond this the oldest audio is dropped

    def __init__(self):
        self.stream = None
        self.want_rate = 0.0
        self.rate = 44100
        self.buf = bytearray()
        self.lock = threading.Lock()
        self.primed = False
        self.min_bytes = self.max_bytes = 0
        if sd is None:
            print(f"audio disabled: sounddevice unavailable ({_SD_ERR}) — pip install sounddevice")

    def open(self, rate):
        if sd is None or abs(rate - self.want_rate) < 0.5:
            return
        self.want_rate = rate
        if self.stream:
            self.stream.close()
            self.stream = None
        err = None
        for r in (rate, 44100.0):
            try:
                stream = sd.RawOutputStream(
                    samplerate=r, channels=1, dtype="float32",
                    blocksize=256, latency="low", callback=self._cb,
                )
                stream.start()
            except Exception as e:
                err = e
                continue
            with self.lock:
                self.rate = r
                self.min_bytes = int(self.MIN_FILL * r) * 4
                self.max_bytes = int(self.MAX_FILL * r) * 4
                self.buf.clear()
                self.primed = False
            self.stream = stream
            drift = "" if r == rate else f" (stream is {rate:.1f} Hz; drift absorbed by the buffer cap)"
            print(f"audio: {r:.1f} Hz, device latency {stream.latency * 1000:.0f} ms{drift}")
            return
        print(f"audio disabled: could not open output stream ({err})")

    def push(self, data):
        if not self.stream:
            return
        with self.lock:
            self.buf += data
            if len(self.buf) > self.max_bytes:
                del self.buf[: len(self.buf) - self.min_bytes]

    def _cb(self, out, frames, _time, _status):
        nbytes = frames * 4
        with self.lock:
            if self.primed and len(self.buf) >= nbytes:
                out[:nbytes] = bytes(self.buf[:nbytes])
                del self.buf[:nbytes]
            else:
                # Underrun (or not yet primed): play silence and wait for
                # MIN_FILL before resuming, so we don't stutter chunk-by-chunk.
                self.primed = len(self.buf) >= self.min_bytes
                out[:nbytes] = b"\x00" * nbytes

    def latency(self):
        """Estimated added latency in seconds: our buffer + the device's."""
        if not self.stream:
            return None
        with self.lock:
            buffered = len(self.buf) / 4 / self.rate
        try:
            return buffered + self.stream.latency
        except Exception:
            return buffered


# ---------------------------------------------------------------------------
# Keyboard: SDL scancode -> browser KeyboardEvent.code string
# (exactly the names the backend maps in src/machine.rs host_key_matrix).
# Scancodes are physical key positions, which is precisely what
# KeyboardEvent.code means — so this matches the web frontend on any layout.
# ---------------------------------------------------------------------------

KEYMAP = {pygame.KSCAN_A + i: "Key" + chr(ord("A") + i) for i in range(26)}
KEYMAP.update({pygame.KSCAN_1 + i: f"Digit{i + 1}" for i in range(9)})
KEYMAP.update({
    pygame.KSCAN_0: "Digit0",
    pygame.KSCAN_RETURN: "Enter", pygame.KSCAN_KP_ENTER: "NumpadEnter",
    pygame.KSCAN_SPACE: "Space",
    pygame.KSCAN_LSHIFT: "ShiftLeft", pygame.KSCAN_RSHIFT: "ShiftRight",
    pygame.KSCAN_LCTRL: "ControlLeft", pygame.KSCAN_RCTRL: "ControlRight",
    pygame.KSCAN_RALT: "AltRight",  # Kempston fire
    pygame.KSCAN_BACKSPACE: "Backspace", pygame.KSCAN_DELETE: "Delete",
    pygame.KSCAN_LEFT: "ArrowLeft", pygame.KSCAN_RIGHT: "ArrowRight",
    pygame.KSCAN_UP: "ArrowUp", pygame.KSCAN_DOWN: "ArrowDown",
    pygame.KSCAN_CAPSLOCK: "CapsLock",
    pygame.KSCAN_COMMA: "Comma", pygame.KSCAN_PERIOD: "Period",
    pygame.KSCAN_SEMICOLON: "Semicolon", pygame.KSCAN_APOSTROPHE: "Quote",
    pygame.KSCAN_SLASH: "Slash", pygame.KSCAN_MINUS: "Minus",
    pygame.KSCAN_EQUALS: "Equal",
})


# ---------------------------------------------------------------------------
# Shared state between the network thread and the UI loop
# ---------------------------------------------------------------------------

class State:
    def __init__(self):
        self.lock = threading.Lock()
        self.ws = None          # current connection, None while (re)connecting
        self.cfg = None         # last config JSON (dict)
        self.frame = None       # latest V: payload (bytes, one index per pixel)
        self.new_frame = False
        self.vframes = 0        # V: counter, for the fps meter
        self.status = "connecting"
        self.running = True

    def send(self, text):
        """Best-effort text message; drops silently while disconnected."""
        with self.lock:
            ws = self.ws
        if ws:
            try:
                ws.send_text(text)
            except OSError:
                pass


def send_game(state, path):
    ext = path.rsplit(".", 1)[-1].lower()
    tag = GAME_TAGS.get(ext)
    if not tag:
        print(f"not a loadable file (want .sna/.z80/.tap): {path}")
        return
    with open(path, "rb") as f:
        data = f.read()
    with state.lock:
        ws = state.ws
    if not ws:
        print("not connected — game not sent")
        return
    try:
        ws.send_binary(tag + data)
        print(f"sent {os.path.basename(path)} ({len(data)} bytes, tag {tag.decode()})")
    except OSError as e:
        print(f"upload failed: {e}")


def net_thread(state, audio, host, port, game):
    while state.running:
        try:
            ws = WS(host, port)
        except (OSError, WSError) as e:
            with state.lock:
                state.status = f"connecting to {host}:{port}… ({e})"
            time.sleep(1)
            continue
        with state.lock:
            state.ws = ws
            state.status = "ok"
        print(f"connected to {host}:{port}")
        if game:
            send_game(state, game)
            game = None  # only on the first successful connect
        try:
            while state.running:
                op, payload = ws.read_message()
                if op == 0x1:  # text: config JSON
                    cfg = json.loads(payload)
                    with state.lock:
                        state.cfg = cfg
                    print(f"config: {cfg['model']} {cfg['width']}x{cfg['height']} "
                          f"@ {cfg['fps']:.2f} fps, {cfg['sampleRate']:.1f} Hz, "
                          f"volume {cfg['volume']}%")
                    audio.open(cfg["sampleRate"])
                elif payload[:1] == b"V":
                    with state.lock:
                        state.frame = payload[1:]
                        state.new_frame = True
                        state.vframes += 1
                elif payload[:1] == b"A":
                    audio.push(payload[1:])
        except (OSError, WSError, ValueError, KeyError) as e:
            if state.running:
                print(f"disconnected: {e}")
        with state.lock:
            state.ws = None
            state.status = f"reconnecting to {host}:{port}…"
        ws.close()
        time.sleep(1)


# ---------------------------------------------------------------------------
# UI loop
# ---------------------------------------------------------------------------

# On-screen help. Each entry is (key, description); description None marks a
# section heading, an empty pair a blank spacer. The Spectrum-key rows mirror
# the host->matrix mapping in src/machine.rs host_key_matrix.
HELP_LINES = [
    ("Client controls", None),
    ("F1", "toggle this help"),
    ("F3 / F4", "volume down / up"),
    ("F5", "reset the machine"),
    ("F6", "tape play / pause"),
    ("F7 / F8", "boot as 48K / 128K"),
    ("F11 / Esc", "fullscreen on / off"),
    ("drag & drop", "load .sna / .z80 / .tap"),
    ("", None),
    ("Spectrum keys", None),
    ("Shift", "CAPS SHIFT"),
    ("Ctrl", "SYM SHIFT"),
    ("Arrows", "cursor keys / Kempston"),
    ("Right Alt", "Kempston fire"),
    ("Backspace", "DELETE"),
]


# On-screen text scales with the window so it stays as readable as the
# integer-scaled video. Fonts are cached by pixel size (SysFont is not free).
_FONT_CACHE = {}


def ui_font(screen):
    """A window-relative UI font: ~1/22 of the window height, bounded so it
    stays legible on tiny windows and doesn't overwhelm huge ones."""
    px = max(14, min(screen.get_height() // 22, 96))
    font = _FONT_CACHE.get(px)
    if font is None:
        font = pygame.font.SysFont(None, px)
        _FONT_CACHE[px] = font
    return font


def render_help(screen, font):
    """Draw the key-assignment panel centred over the current frame. All
    spacing derives from the font's line height, so the panel scales with it."""
    lh = font.get_linesize()
    pad, gap = lh, lh                                   # margin, key->desc gap
    key_w = max((font.size(a)[0] for a, b in HELP_LINES if b is not None), default=0)
    col2 = key_w + gap
    content_w = max(
        (font.size(a)[0] if b is None else col2 + font.size(b)[0])
        for a, b in HELP_LINES)
    panel_w, panel_h = content_w + 2 * pad, len(HELP_LINES) * lh + 2 * pad
    sw, sh = screen.get_size()
    x0, y0 = (sw - panel_w) // 2, (sh - panel_h) // 2
    panel = pygame.Surface((panel_w, panel_h), pygame.SRCALPHA)
    panel.fill((12, 14, 22, 224))                       # translucent backdrop
    pygame.draw.rect(panel, (110, 120, 150), panel.get_rect(), width=max(1, lh // 16))
    screen.blit(panel, (x0, y0))
    x, y = x0 + pad, y0 + pad
    for a, b in HELP_LINES:
        if b is None:
            if a:
                screen.blit(font.render(a, True, (120, 205, 255)), (x, y))
        else:
            screen.blit(font.render(a, True, (255, 225, 120)), (x, y))
            screen.blit(font.render(b, True, (225, 228, 235)), (x + col2, y))
        y += lh


def draw(screen, state, show_help=False, show_hint=False):
    with state.lock:
        cfg, frame, status = state.cfg, state.frame, state.status
        state.new_frame = False
    screen.fill((0, 0, 0))
    if cfg and frame and len(frame) == cfg["width"] * cfg["height"]:
        w, h = cfg["width"], cfg["height"]
        img = pygame.image.frombuffer(frame, (w, h), "P")  # zero-copy, indexed
        img.set_palette([tuple(c) for c in cfg["palette"]])
        sw, sh = screen.get_size()
        k = max(1, min(sw // w, sh // h))
        scaled = pygame.transform.scale(img.convert(screen), (w * k, h * k))
        screen.blit(scaled, ((sw - w * k) // 2, (sh - h * k) // 2))
    font = ui_font(screen)
    if status != "ok":
        screen.blit(font.render(status, True, (255, 255, 255), (0, 0, 0)), (8, 8))
    if show_help:
        render_help(screen, font)
    elif show_hint:
        hint = font.render("F1  help", True, (140, 140, 150))
        screen.blit(hint, (10, screen.get_height() - hint.get_height() - 8))
    pygame.display.flip()


def main():
    ap = argparse.ArgumentParser(
        description="Native pygame/sounddevice frontend for nostalgirium.",
        epilog="F1 help, F3/F4 volume, F5 reset, F6 tape, F7/F8 48K/128K, "
               "F11 fullscreen; drag & drop a game file to load it.")
    ap.add_argument("address", nargs="?", default="127.0.0.1:8080",
                    help="emulator host:port (default 127.0.0.1:8080)")
    ap.add_argument("game", nargs="?", help=".sna/.z80/.tap to load on connect")
    ap.add_argument("--scale", type=int, default=3, help="initial window scale (default 3)")
    args = ap.parse_args()

    # Allow `pygame_client.py game.sna` with the address defaulted.
    if args.game is None and args.address.rsplit(".", 1)[-1].lower() in GAME_TAGS:
        args.address, args.game = "127.0.0.1:8080", args.address
    if args.game and not os.path.isfile(args.game):
        sys.exit(f"no such file: {args.game}")
    if ":" in args.address:
        host, port = args.address.rsplit(":", 1)
    else:
        host, port = args.address, ""
    host, port = host or "127.0.0.1", int(port or 8080)

    # Init only what we use: the mixer must stay closed (sounddevice owns audio).
    pygame.display.init()
    pygame.font.init()
    win_size = (320 * args.scale, 240 * args.scale)
    screen = pygame.display.set_mode(win_size, pygame.RESIZABLE)
    pygame.display.set_caption("nostalgirium")

    state = State()
    audio = AudioPlayer()
    threading.Thread(target=net_thread, daemon=True,
                     args=(state, audio, host, port, args.game)).start()

    fullscreen = show_help = False
    clock = pygame.time.Clock()
    start_t = time.monotonic()
    last_draw = last_title = 0.0
    fps_frames, fps_t = 0, start_t

    while state.running:
        for ev in pygame.event.get():
            if ev.type == pygame.QUIT:
                state.running = False
            elif ev.type == pygame.DROPFILE:
                send_game(state, ev.file)
            elif ev.type == pygame.KEYDOWN:
                if ev.key == pygame.K_F1:
                    show_help = not show_help
                elif ev.key == pygame.K_F11 or (ev.key == pygame.K_ESCAPE and fullscreen):
                    fullscreen = ev.key == pygame.K_F11 and not fullscreen
                    if fullscreen:
                        win_size = screen.get_size()
                        screen = pygame.display.set_mode((0, 0), pygame.FULLSCREEN)
                    else:
                        screen = pygame.display.set_mode(win_size, pygame.RESIZABLE)
                elif ev.key in (pygame.K_F3, pygame.K_F4):
                    with state.lock:
                        vol = state.cfg["volume"] if state.cfg else 100
                    step = -5 if ev.key == pygame.K_F3 else 5
                    state.send(f"V:{max(0, min(100, vol + step))}")
                elif ev.key == pygame.K_F5:
                    state.send("R")
                elif ev.key == pygame.K_F6:
                    state.send("TAPE")
                elif ev.key == pygame.K_F7:
                    state.send("M:48")
                elif ev.key == pygame.K_F8:
                    state.send("M:128")
                elif ev.scancode in KEYMAP:
                    state.send("D:" + KEYMAP[ev.scancode])
            elif ev.type == pygame.KEYUP and ev.scancode in KEYMAP:
                state.send("U:" + KEYMAP[ev.scancode])

        now = time.monotonic()
        with state.lock:
            dirty = state.new_frame
        show_hint = not show_help and now - start_t < 6.0
        # Redraw on a new frame, on a slow-poll heartbeat, or while the
        # startup hint is still counting down (it must repaint to disappear).
        if dirty or now - last_draw > 0.1 or show_hint:
            draw(screen, state, show_help, show_hint)
            last_draw = now

        if now - last_title > 1.0:
            with state.lock:
                model = state.cfg["model"] if state.cfg else "?"
                frames = state.vframes
            fps = (frames - fps_frames) / (now - fps_t)
            fps_frames, fps_t = frames, now
            lat = audio.latency()
            audio_s = f"audio {lat * 1000:.0f} ms" if lat is not None else "audio off"
            pygame.display.set_caption(
                f"nostalgirium {model} — {fps:.1f} fps — {audio_s} — {host}:{port}")
            last_title = now

        clock.tick(200)  # poll events at ~5 ms granularity

    with state.lock:
        if state.ws:
            state.ws.close()
    pygame.quit()


if __name__ == "__main__":
    main()
