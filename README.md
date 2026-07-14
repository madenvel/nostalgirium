# nostalgirium

A **ZX Spectrum 48K/128K emulator backend** written in Rust with **zero
external dependencies** (std only). It emulates the full Zilog Z80 CPU, the
ULA (display, 50 Hz frame interrupt, mid-scanline border, keyboard, beeper),
the 128K's memory banking and **AY-3-8912** sound chip, and real-time tape
playback. It runs in real time and streams video + audio to clients over a
single **WebSocket** connection while receiving keyboard input and game
snapshots the same way.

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

### Prebuilt binaries

Each tagged release ships a self-contained server binary for Linux, Windows,
macOS (Intel) and macOS (Apple Silicon) on the
[Releases page](https://github.com/madenvel/nostalgirium/releases). Download
the archive for your OS, unpack it, supply the ROMs (see below), and run it —
there is nothing else to install (the Linux build is statically linked). The
Python client is not shipped; run it from source.

### From source

```bash
cargo build --release
./target/release/nostalgirium              # 48K, serves http+ws on 127.0.0.1:8080
./target/release/nostalgirium 0.0.0.0:9000 # custom bind address
./target/release/nostalgirium --model 128  # boot the 128K (needs roms/128.rom)
```

### Cutting a release (maintainers)

Releases are built by [`.github/workflows/release.yml`](.github/workflows/release.yml).
Bump `version` in `Cargo.toml`, then push a matching tag:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

The workflow cross-builds all four targets, checks the tag matches
`Cargo.toml`, and publishes a GitHub Release with the archives and a
`SHA256SUMS` file. (Because the crate has zero dependencies, each target
builds with just `cargo build`; the only extra prerequisite is `musl-tools`
for the static Linux target.) A manual **Run workflow** dispatch dry-runs the
build without releasing. ARM Linux (Raspberry Pi) isn't built yet — it needs
a cross linker; add `aarch64-unknown-linux-musl` via
[`cross`](https://github.com/cross-rs/cross) when wanted.

Then open **http://127.0.0.1:8080/** in a browser (Chrome/Firefox/Safari).
Click the **CLICK TO START** overlay (browsers require a user gesture before
audio can play), and you should see the white boot screen with
`© 1982 Sinclair Research Ltd`. Type BASIC — e.g. `P` `4` `2` `Enter` prints
`42`.

> **Important:** the frontend must be loaded *from the emulator*
> (`http://127.0.0.1:8080/`), **not** by opening `web/index.html` as a
> `file://` URL — the page connects to `ws://<same-host>/`, which is empty
> under `file://`.

### Native client (lower audio latency)

[`clients/pygame_client.py`](clients/pygame_client.py) is a single-file
native frontend: a pygame window (crisp integer-scaled pixels) plus
sounddevice/PortAudio audio, with the WebSocket client side hand-rolled over
a plain socket. Compared to a browser it roughly halves audio latency — the
PCM goes straight into a PortAudio callback behind a 30 ms jitter buffer,
with no browser output buffer, no click-to-start gesture, and no tab
throttling. It runs anywhere Python does:

```bash
pip install pygame-ce sounddevice     # pygame-ce = pygame fork with wheels
                                      # for new Pythons; plain pygame works
                                      # too, as do distro packages (Fedora:
                                      # dnf install python3-pygame python3-sounddevice)
python3 clients/pygame_client.py                          # 127.0.0.1:8080
python3 clients/pygame_client.py 192.168.1.5:9000 game.z80
```

**F1** shows an on-screen list of every shortcut and key mapping (also
hinted briefly at startup). **F3/F4** volume, **F5** reset, **F6** tape
play/pause, **F7/F8** boot 48K/128K, **F11** fullscreen — and drag & drop a
`.sna`/`.z80`/`.tap` onto the window to load it. It reconnects automatically
if the emulator restarts.

### The ROMs

The ROMs are **not bundled** — they are copyright Amstrad plc, so you supply
them yourself (they ship with every Spectrum emulator and are widely
available — see [`roms/README.md`](roms/README.md)):

- **`roms/48.rom`** (16 KiB, SHA-1 `5ea7c2b8…a426a2`) — required.
  Override path with `$NOSTALGIRIUM_ROM`.
- **`roms/128.rom`** (32 KiB: the 128 editor ROM followed by the 48K BASIC
  ROM) — optional, only needed to run 128K software.
  Override path with `$NOSTALGIRIUM_ROM128`.

```bash
NOSTALGIRIUM_ROM=/path/to/48.rom ./target/release/nostalgirium
```

### Loading games

Three formats are supported — the two dominant snapshot formats and tapes:

| Format | What it is | How it loads |
|--------|------------|--------------|
| `.SNA` | snapshot, 48K and 128K variants | resumes instantly at the saved PC |
| `.Z80` | snapshot, v1/v2/v3, 48K and 128K, RLE-compressed | resumes instantly at the saved PC |
| `.TAP` | tape image (blocks of the SAVE format) | instant-loads on the next ROM `LOAD ""`; custom loaders play in real time |

Snapshots carry their machine model: loading a 128K snapshot on a 48K
machine (or vice versa) switches the emulated model automatically — 128K
snapshots restore the banking latch and the AY register file, so music
carries on where it left off. (128K software needs `roms/128.rom`.)

At startup:

```bash
./target/release/nostalgirium --sna game.sna
./target/release/nostalgirium --z80 game128.z80                 # 128K auto-detected
./target/release/nostalgirium --tap game.tap                    # auto-types LOAD "" for you
./target/release/nostalgirium --tap game.tap --tape-realtime    # authentic-speed loading
```

At runtime, click **Load game…** in the web UI and pick a `.sna`/`.z80`/`.tap`
file (or send a binary tagged message — see the protocol below). Snapshots
resume immediately; for a `.tap` the tape is *inserted* and loads when you type
`LOAD ""` (J = LOAD, SYM SHIFT + P = `"`).

**How TAP loading works:** two mechanisms share the same tape position.

1. **The trap (instant).** The emulator traps the ROM's `LD-BYTES` routine at
   `0x0556` and satisfies each block directly from the tape, so standard
   `LOAD ""` finishes immediately instead of taking ~4–5 minutes.
2. **Real-time pulses.** The tape can also play as a genuine EAR pulse train
   (standard SAVE timings) on bit 6 of port `0xFE`. Playback starts
   automatically when a program polls the port hard for two consecutive
   frames — i.e. a custom loader that bit-bangs the EAR line instead of
   calling the ROM — and pauses itself after ~1 s of silence, keeping the
   position for multiload games. The **Tape ▶/⏸** button (or the `TAPE`
   message) toggles playback manually, and machine reset rewinds the tape.

Because both mechanisms share the position, protected games whose BASIC stub
loads via the ROM and whose main code uses a custom loader work end-to-end.
Run with `--tape-realtime` to disable the trap entirely: every load then runs
at authentic speed, with the classic border stripes and loading sound. (TAP
carries no timing information, so loaders needing non-standard timings —
true turbo `.TZX` releases — are still out of scope.)

## WebSocket protocol

On connect the server sends one **text** message (JSON config); it is sent
again if the stream parameters change (e.g. a snapshot switches the model,
which nudges `fps`/`sampleRate`):

```json
{ "type": "config", "model": "48K", "width": 320, "height": 240,
  "fps": 50.0801, "sampleRate": 44120.59, "samplesPerFrame": 881,
  "volume": 100, "palette": [[0,0,0],[0,0,205], …16 RGB triples… ] }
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
| `R` | text | reset the machine (also rewinds the tape) |
| `TAPE` | text | start/pause real-time tape playback |
| `M:48` / `M:128` | text | cold-boot as the 48K / 128K machine (128K needs its ROM); the config is re-sent |
| `V:<0-100>` | text | overall output volume, percent (squared taper); applied to the emulator's final mix and re-announced via the config, so all clients' sliders stay in sync |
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
./target/release/nostalgirium --banktest           # 128K bank paging + lock bit (no ROM needed)
./target/release/nostalgirium --aytest             # AY tone frequency + level check
./target/release/nostalgirium --bordertest         # mid-scanline border rendering check

python3 scripts/make_test_sna.py test.sna
python3 scripts/make_test_z80.py test.z80          # v1 RLE-compressed
python3 scripts/make_test_tap.py test.tap          # BASIC "10 BORDER 5", autostart
python3 scripts/make_test_z80_128.py test128.z80   # 128K: self-verifying bank check
python3 scripts/make_test_sna_128.py test128.sna   # 128K SNA variant of the same
./target/release/nostalgirium --loadtest game.z80 300  # load snapshot (model auto-detected), run N frames
./target/release/nostalgirium --taptest  test.tap      # insert tape, auto-type LOAD "", verify it runs
./target/release/nostalgirium --taptest-rt test.tap    # same but through real-time pulses + the real ROM loader
./target/release/nostalgirium --gametest game.z80      # probe which keys the game responds to (input diagnosis)
```

The 128K self-tests run machine-code programs poked straight into RAM, so
they need no 128K ROM; `--loadtest` on the 128K generators reports **border
green** when the in-machine bank check passes.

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
- **Machine models**: 48K (69888 T-states/frame → 50.08 Hz) and 128K
  (3.5469 MHz, 70908 T-states/frame → 50.02 Hz), selected at startup or
  automatically by the loaded snapshot.
- **Memory**: 48K — 16 KiB ROM + 48 KiB RAM; 128K — 2×16 KiB ROMs + 8×16 KiB
  RAM banks with the full `0x7FFD` paging latch (RAM bank at `0xC000`,
  shadow screen in bank 7, ROM select, lock bit).
- **ULA/display**: correct interleaved screen layout, ink/paper/bright/flash
  attributes, border rendered at mid-scanline resolution (2 pixels per
  T-state), per-model frame timing.
- **Ports**: `0xFE` — border (bits 0–2), beeper/MIC (bits 3–4) on write;
  keyboard (bits 0–4) and tape EAR (bit 6) on read. 128K: `0x7FFD` paging,
  `0xFFFD`/`0xBFFD` AY register select/data.
- **Sound**: beeper transitions timestamped per T-state; on the 128K the
  **AY-3-8912** (3 tone channels, noise, envelopes, logarithmic DAC) is
  synthesised at the real chip rate and mixed in; a DC blocker cleans up
  the final PCM stream.
- **Tape**: instant ROM-trap loading plus real-time pulse-level playback
  with standard SAVE timings (see "How TAP loading works").

### Known simplifications

- No **memory contention** (ULA cycle-stealing) — timing is accurate to the
  base T-state tables, which is enough for the ROM, BASIC, and the vast
  majority of software; contention-dependent demoscene effects won't be
  cycle-exact. This is the next accuracy step: it means charging each
  memory access at its position *within* an instruction, and the contention
  pattern belongs on `Model` (the 48K contends `0x4000–0x7FFF`, the 128K
  its odd banks).
- `.TAP` pulse playback always uses standard SAVE timings — TAP files carry
  no timing data. True turbo loaders ship as `.TZX`, which isn't supported.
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
src/machine.rs   Spectrum: Model (48K/128K), banked memory, ULA render,
                 ports, keyboard, beeper, .SNA/.Z80 snapshots, .TAP tape
                 (LD-BYTES trap + real-time pulse player)
src/ay.rs        AY-3-8912 sound chip (tone/noise/envelope synthesis)
src/ws.rs        std-only WebSocket server + static file serving
src/main.rs      entry point: emulator thread, real-time pacing, self-tests
web/index.html   reference frontend (canvas + Web Audio + keyboard + loader)
roms/            you provide roms/48.rom (+ roms/128.rom) here (see roms/README.md)
scripts/         Python test clients + synthetic snapshot/tape generators
```

## License

Source code is [MIT](LICENSE). The ZX Spectrum ROMs are **not** part of this
repository (they are copyright Amstrad plc) — see [`roms/README.md`](roms/README.md).
