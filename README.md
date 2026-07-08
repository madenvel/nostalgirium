# nostalgirium

A **ZX Spectrum 48K emulator backend** written in Rust with **zero external
dependencies** (std only). It emulates the full Zilog Z80 CPU, the ULA
(display, 50.08 Hz frame interrupt, border, keyboard, beeper), runs in real
time, and streams video + audio to clients over a single **WebSocket**
connection while receiving keyboard input and game snapshots the same way.

The emulator is entirely a backend. A reference web frontend is included and
served by the emulator itself, but any WebSocket client can drive it.

```
┌─────────────────────────────┐        WebSocket (one connection)        ┌──────────────┐
│  emulator thread (50.08 Hz) │  ── V: video frame (indexed pixels) ──▶  │              │
│   Z80 ─ ULA ─ RAM/ROM       │  ── A: audio (beeper PCM f32) ────────▶  │   client     │
│                             │  ◀── D:/U:/P: key events ─────────────   │  (browser or │
│   Board = Bus               │  ◀── S: .SNA snapshot upload ─────────   │   native)    │
└─────────────────────────────┘                                          └──────────────┘
```

## Why this design

- **Rust, std-only.** A Z80 at 3.5 MHz is trivial to emulate, so raw speed
  isn't the deciding factor — what Rust buys here is a single self-contained
  binary, an **offline build** (no crates needed), no GC pauses to jitter the
  50 Hz clock, and a type system that catches Z80 flag/register bugs at
  compile time. The WebSocket server, including the RFC 6455 handshake
  (SHA-1 + base64) and framing, is hand-rolled in ~300 lines of `std`.

- **WebSocket, not HTTP polling.** One full-duplex connection is the whole
  "console cable": the server pushes video and audio frames as they are
  produced (no request/response latency), and the client sends key events and
  snapshot uploads back on the same socket. The broadcaster keeps only the
  **latest** frame, so a slow client drops frames instead of accumulating lag
  — this is what keeps rendering real-time. For a purely native client you
  could run the same length-prefixed frames over raw TCP even leaner, but
  WebSocket works directly in a browser *and* from a socket script.

- **Indexed video.** The Spectrum has only 16 colours, so each frame is sent
  as one palette-index byte per pixel (`320×240 = 76.8 KB/frame`, ~3.8 MB/s at
  50 fps) plus a 16-entry palette in the config message. The client expands
  indices to RGBA. ~4× lighter than sending RGBA.

## Build & run

```bash
cargo build --release
./target/release/nostalgirium              # serves http+ws on 127.0.0.1:8080
./target/release/nostalgirium 0.0.0.0:9000 # custom bind address
```

Then open **http://127.0.0.1:8080/** in a browser (Chrome/Firefox/Safari).
Click the **CLICK TO START** overlay (browsers require a user gesture before
audio can play), and you should see the white boot screen with
`© 1982 Sinclair Research Ltd`. Type BASIC — e.g. `P` `4` `2` `Enter` prints
`42`.

> **Important:** the frontend must be loaded *from the emulator*
> (`http://127.0.0.1:8080/`), **not** by opening `web/index.html` as a
> `file://` URL — the page connects to `ws://<same-host>/`, which is empty
> under `file://`.

### The ROM

The 48K ROM (16 KiB, SHA-1 `5ea7c2b8…a426a2`) is **not bundled** — it is
copyright Amstrad plc, so you supply it yourself. Put a 16 KiB image at
`roms/48.rom` (it ships with every Spectrum emulator and is widely available —
see [`roms/README.md`](roms/README.md)). At startup nostalgirium looks for
`$NOSTALGIRIUM_ROM`, then `roms/48.rom`:

```bash
NOSTALGIRIUM_ROM=/path/to/48.rom ./target/release/nostalgirium
```

### Loading games

Three formats are supported — the two dominant snapshot formats and tapes:

| Format | What it is | How it loads |
|--------|------------|--------------|
| `.SNA` | 48K snapshot (registers + 48 KiB RAM) | resumes instantly at the saved PC |
| `.Z80` | snapshot, v1/v2/v3, RLE-compressed | resumes instantly at the saved PC |
| `.TAP` | tape image (blocks of the SAVE format) | instant-loads on the next ROM `LOAD ""` |

At startup:

```bash
./target/release/nostalgirium --sna game.sna
./target/release/nostalgirium --z80 game.z80
./target/release/nostalgirium --tap game.tap    # auto-types LOAD "" for you
```

At runtime, click **Load game…** in the web UI and pick a `.sna`/`.z80`/`.tap`
file (or send a binary tagged message — see the protocol below). Snapshots
resume immediately; for a `.tap` the tape is *inserted* and loads when you type
`LOAD ""` (J = LOAD, SYM SHIFT + P = `"`).

**How TAP loading works:** rather than emulating the tape signal in real time
(authentic, but ~4–5 minutes for a 48 KiB game), the emulator traps the ROM's
`LD-BYTES` routine at `0x0556` and satisfies each block directly from the tape —
so standard-speed `LOAD ""` is instant. Custom turbo/protected loaders that
don't call the ROM routine aren't handled by the trap (those would need
real-time pulse-level tape emulation).

## WebSocket protocol

On connect the server sends one **text** message (JSON config):

```json
{ "type": "config", "width": 320, "height": 240, "fps": 50.0801,
  "sampleRate": 44120.59, "samplesPerFrame": 881,
  "palette": [[0,0,0],[0,0,205], …16 RGB triples… ] }
```

Then, every frame, two **binary** messages (first byte = type tag):

| Tag  | Meaning | Payload |
|------|---------|---------|
| `V` (0x56) | video frame | `width*height` bytes, one palette index (0–15) per pixel, row-major |
| `A` (0x41) | audio | `samplesPerFrame` × f32 little-endian, mono, bipolar |

Client → server messages:

| Message | Kind | Meaning |
|---------|------|---------|
| `D:<code>` | text | key **down** (held until released) — e.g. `D:KeyA` |
| `U:<code>` | text | key **up** |
| `P:<code>` | text | momentary **tap** (down now, auto-released after a few frames — a full keypress in one message) |
| `R` | text | reset the machine |
| `S`+bytes | binary | upload a `.SNA` snapshot to load |
| `Z`+bytes | binary | upload a `.Z80` snapshot to load |
| `T`+bytes | binary | insert a `.TAP` tape (loads on next `LOAD ""`) |

`<code>` is a browser [`KeyboardEvent.code`](https://developer.mozilla.org/docs/Web/API/KeyboardEvent/code)
string (`KeyA`, `Digit1`, `Enter`, `Space`, `ShiftLeft`, `ArrowUp`, …).

## Keyboard

The 8×5 Spectrum key matrix is read through port `0xFE` (half-row selected by
the high address byte). The mapping from host keys to matrix positions —
including the **special keys** — lives on the backend
([`host_key_matrix`](src/machine.rs)):

- **Shift** → CAPS SHIFT, **Ctrl** → SYM SHIFT (hold them for shifted symbols).
- **Backspace** → CAPS SHIFT + 0 (DELETE), **arrows** → CAPS SHIFT + 5/6/7/8
  (Sinclair cursor keys), plus a handful of convenience symbols
  (`,` `.` `;` `"` `?` `-` `=`).
- **Kempston joystick** (port `0x1F`): **arrow keys** = directions,
  **Right&nbsp;Alt** = fire — so joystick-only games are playable. (Unhandled
  I/O ports return the idle floating-bus value, and Kempston reads `0` when no
  direction is held — never a phantom "all pressed".)

Because the emulator only delivers matrix state, the Spectrum's input *modes*
(the `K`/`L`/`C`/`E`/`G` cursors) are handled by the ROM exactly as on real
hardware — holding CAPS/SYM lets you reach every symbol and keyword.

**Held keys are flicker-free.** Linux/X11 auto-repeat fires `keyup`+`keydown`
pairs while a key is held; the frontend debounces releases so a held key stays
down (no erratic control), and the backend guarantees any key is held for at
least one full frame, so even a very fast tap is never missed.

**Games use their own keys.** Once you load a game, its controls are whatever
the game defines — check its instructions. (E.g. Dizzy - Magic Island: 6/7 =
left/right, SPACE = jump, ENTER = action/start.) The emulator faithfully
delivers the matrix; it can't know a given game's key bindings.

## Testing

The binary has headless self-test modes that validate the core without a
browser (used during development):

```bash
./target/release/nostalgirium --selftest 100       # boot, dump screen as ASCII + stats
./target/release/nostalgirium --keytest            # type "PRINT 42", verify output + matrix + beeper

python3 scripts/make_test_sna.py test.sna
python3 scripts/make_test_z80.py test.z80          # v1 RLE-compressed
python3 scripts/make_test_tap.py test.tap          # BASIC "10 BORDER 5", autostart
./target/release/nostalgirium --loadtest game.z80 300  # load snapshot, run N frames, dump screen + I/O ports read
./target/release/nostalgirium --taptest  test.tap      # insert tape, auto-type LOAD "", verify it runs
./target/release/nostalgirium --gametest game.z80      # probe which keys the game responds to (input diagnosis)
```

`--loadtest` also prints which **I/O ports** the game reads (keyboard `0xFE`,
Kempston `0x1F`, …), and `--gametest` taps each control key from a fresh load
and reports which advance the game — handy for diagnosing "the game won't
respond" (usually: it just needs its own specific keys).

End-to-end streaming (no browser) with the included Python clients:

```bash
./target/release/nostalgirium &
python3 scripts/wsclient_test.py                  # handshake, frame rate, payload sizes, input
python3 scripts/wsupload_test.py test.sna         # upload a snapshot, confirm the stream changes
```

## What's emulated

- **Z80**: full documented instruction set + the commonly-used undocumented
  opcodes (IXH/IXL/IYH/IYL halves, SLL, DDCB/FDCB, undocumented flag copies
  F3/F5), IM 1 maskable interrupt with the EI one-instruction delay.
- **Memory**: 16 KiB ROM (write-protected) + 48 KiB RAM.
- **ULA/display**: correct interleaved screen layout, ink/paper/bright/flash
  attributes, per-scanline border, 69888 T-states/frame → 50.08 Hz.
- **Ports**: `0xFE` — border (bits 0–2), beeper/MIC (bits 3–4) on write;
  keyboard (bits 0–4) on read.
- **Beeper**: speaker transitions are timestamped per T-state and rendered to
  a PCM waveform each frame.

### Known simplifications

- No **memory contention** (ULA cycle-stealing) — timing is accurate to the
  base T-state tables, which is enough for the ROM, BASIC, and the vast
  majority of software; a few contention/border-timing demoscene effects
  won't be cycle-exact.
- Border effects are sampled per scanline (not mid-scanline).
- `.TAP` loading uses a ROM trap (instant, standard loader). Turbo/protected
  loaders would need real-time pulse-level tape emulation via the `EAR` bit.
- No live tape (`EAR`) audio input — the input-device scope is beeper +
  display + keyboard, as specified.

## Recommended frontend

**Plain HTML + vanilla JavaScript** (what `web/index.html` already is) is the
right frontend, and here's why it beats the alternatives for this project:

- The rendering path is a two-line hot loop — expand palette indices into an
  `ImageData` and `putImageData` to a `<canvas>` scaled up with
  `image-rendering: pixelated`. No framework, no build step, no dependencies —
  it mirrors the zero-dependency backend and stays a single served file.
- The three browser APIs you need are all native and low-latency: **WebSocket**
  (binaryType `"arraybuffer"`), **Canvas 2D**, and **Web Audio** (schedule each
  frame's PCM buffer back-to-back for gapless beeper sound).
- Keyboard capture is trivial and precise with `KeyboardEvent.code`, which maps
  cleanly onto the Spectrum matrix — and lets the *backend* own the special-key
  logic.

If you outgrow vanilla JS, the natural steps up, in order:

1. **TypeScript** (same code, add types) — the only change I'd make by default
   for a larger UI; keep the canvas/audio path identical.
2. **WebGL / WebGPU shader** for the display if you want CRT scanline/phosphor
   effects or integer-scaling filters — feed the indexed frame + palette as
   textures and expand in the fragment shader (also offloads the CPU).
3. A **native client** (Rust + `wgpu`/`winit`, or C + SDL2) only if you need
   the lowest possible latency or to run without a browser — point it at a raw
   TCP variant of the same framed protocol.

I would *not* reach for React/Vue here: there's no component tree or app
state to manage — it's one canvas being blitted 50×/second — so a framework
adds a build toolchain and overhead for no benefit.

## Layout

```
src/z80.rs       Z80 CPU core (Bus trait, full instruction set, interrupts)
src/machine.rs   Spectrum: memory, ULA render, ports, keyboard, beeper,
                 .SNA/.Z80 snapshots, .TAP tape (LD-BYTES trap)
src/ws.rs        std-only WebSocket server + static file serving
src/main.rs      entry point: emulator thread, real-time pacing, self-tests
web/index.html   reference frontend (canvas + Web Audio + keyboard + loader)
roms/            you provide roms/48.rom here (see roms/README.md)
scripts/         Python test clients + synthetic snapshot/tape generators
```

## License

Source code is [MIT](LICENSE). The ZX Spectrum 48K ROM is **not** part of this
repository (it is copyright Amstrad plc) — see [`roms/README.md`](roms/README.md).
