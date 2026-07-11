//! The ZX Spectrum machine (48K and 128K): memory map with 128K bank
//! paging, ULA (display + 50 Hz interrupt), I/O ports, keyboard matrix
//! and beeper.
//!
//! [`Board`] is the [`Bus`] the CPU talks to. [`Spectrum`] owns the CPU
//! and the board and knows how to run exactly one video frame.

use crate::ay::Ay;
use crate::z80::{Bus, Cpu};
use std::collections::HashSet;

// --- Machine models --------------------------------------------------------

/// Which Spectrum is emulated. Everything timing- and paging-dependent
/// hangs off this. (When memory contention is added it belongs here too:
/// the 48K contends 0x4000–0x7FFF, the 128K contends the odd RAM banks.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Model {
    Spectrum48,
    Spectrum128,
}

impl Model {
    pub fn cpu_hz(self) -> u64 {
        match self {
            Model::Spectrum48 => 3_500_000,
            Model::Spectrum128 => 3_546_900,
        }
    }

    /// T-states per video frame: 312 lines × 224 on the 48K,
    /// 311 lines × 228 on the 128K.
    pub fn frame_ts(self) -> u64 {
        match self {
            Model::Spectrum48 => 69_888,
            Model::Spectrum128 => 70_908,
        }
    }

    /// T-state at which the top-left screen pixel is emitted.
    fn screen_start_ts(self) -> i64 {
        match self {
            Model::Spectrum48 => 14_336,
            Model::Spectrum128 => 14_361,
        }
    }

    fn ts_per_line(self) -> i64 {
        match self {
            Model::Spectrum48 => 224,
            Model::Spectrum128 => 228,
        }
    }

    /// Exact frame rate: ≈ 50.08 Hz (48K) / ≈ 50.02 Hz (128K).
    pub fn fps(self) -> f64 {
        self.cpu_hz() as f64 / self.frame_ts() as f64
    }

    /// Playback rate for [`SAMPLES_PER_FRAME`] samples per frame.
    pub fn audio_rate(self) -> f64 {
        SAMPLES_PER_FRAME as f64 * self.fps()
    }

    /// Real-time duration of one frame (for the pacing loop).
    pub fn frame_duration_ns(self) -> u64 {
        self.frame_ts() * 1_000_000_000 / self.cpu_hz()
    }

    pub fn name(self) -> &'static str {
        match self {
            Model::Spectrum48 => "48K",
            Model::Spectrum128 => "128K",
        }
    }
}

// --- Display geometry -----------------------------------------------------

pub const SCREEN_W: usize = 256;
pub const SCREEN_H: usize = 192;
pub const BORDER_L: usize = 32;
pub const BORDER_T: usize = 24;
pub const WIDTH: usize = SCREEN_W + 2 * BORDER_L; // 320
pub const HEIGHT: usize = SCREEN_H + 2 * BORDER_T; // 240

// --- Audio ----------------------------------------------------------------

pub const SAMPLES_PER_FRAME: usize = 881;

/// The 16-entry Spectrum palette as RGB. Colour bit layout: bit0 blue,
/// bit1 red, bit2 green; +8 selects the bright variant.
pub const PALETTE: [[u8; 3]; 16] = {
    let mut p = [[0u8; 3]; 16];
    let mut i = 0;
    while i < 16 {
        let bright = i >= 8;
        let v: u8 = if bright { 0xff } else { 0xcd };
        let c = i & 7;
        let r = if c & 2 != 0 { v } else { 0 };
        let g = if c & 4 != 0 { v } else { 0 };
        let b = if c & 1 != 0 { v } else { 0 };
        p[i] = [r, g, b];
        i += 1;
    }
    p
};

/// The JSON "config" message describing the stream to a client.
pub fn config_json(model: Model, volume: u8) -> String {
    let mut palette = String::from("[");
    for (i, c) in PALETTE.iter().enumerate() {
        if i > 0 {
            palette.push(',');
        }
        palette.push_str(&format!("[{},{},{}]", c[0], c[1], c[2]));
    }
    palette.push(']');
    format!(
        "{{\"type\":\"config\",\"model\":\"{}\",\"width\":{},\"height\":{},\"fps\":{:.4},\"sampleRate\":{:.2},\"samplesPerFrame\":{},\"volume\":{},\"palette\":{}}}",
        model.name(),
        WIDTH,
        HEIGHT,
        model.fps(),
        model.audio_rate(),
        SAMPLES_PER_FRAME,
        volume,
        palette
    )
}

/// Input arriving from a connected client.
pub enum Input {
    /// `KeyboardEvent.code` string + pressed flag (held until released).
    Key(String, bool),
    /// A momentary key press: pressed now, auto-released after a few frames.
    Tap(String),
    /// Load a snapshot (.SNA) into the running machine.
    LoadSna(Vec<u8>),
    /// Load a .Z80 snapshot into the running machine.
    LoadZ80(Vec<u8>),
    /// Insert a .TAP tape (loaded on the next ROM `LOAD`).
    LoadTap(Vec<u8>),
    /// Start/pause real-time tape playback.
    TapeToggle,
    /// Cold-boot as the given machine model.
    SetModel(Model),
    /// Set the overall output volume (0..=100 %).
    SetVolume(u8),
    Reset,
}

/// A parsed .TAP tape: an ordered list of blocks, each running from its
/// flag byte through its checksum byte (the 2-byte length prefixes removed).
pub struct Tape {
    blocks: Vec<Vec<u8>>,
    pos: usize,
}

impl Tape {
    pub fn parse(data: &[u8]) -> Result<Tape, String> {
        let mut blocks = Vec::new();
        let mut i = 0;
        while i + 2 <= data.len() {
            let len = data[i] as usize | (data[i + 1] as usize) << 8;
            i += 2;
            if len == 0 || i + len > data.len() {
                break; // tolerate trailing padding
            }
            blocks.push(data[i..i + len].to_vec());
            i += len;
        }
        if blocks.is_empty() {
            return Err("no TAP blocks found".into());
        }
        Ok(Tape { blocks, pos: 0 })
    }

    fn next_block(&mut self) -> Option<Vec<u8>> {
        let b = self.blocks.get(self.pos).cloned();
        if b.is_some() {
            self.pos += 1;
        }
        b
    }

    fn rewind(&mut self) {
        self.pos = 0;
    }
}

// --- Real-time tape playback ------------------------------------------------
//
// Standard-speed pulse timings in T-states, as the ROM's SAVE writes them.
// TAP files carry no timing information, so these are the only timings a
// TAP can mean; loaders that bit-bang the EAR line at standard speed work.

const PILOT_PULSE: u64 = 2168;
const SYNC1_PULSE: u64 = 667;
const SYNC2_PULSE: u64 = 735;
const BIT0_PULSE: u64 = 855;
const BIT1_PULSE: u64 = 1710;
/// Header blocks (flag < 0x80) get the long pilot, data blocks the short.
const HEADER_PILOTS: u32 = 8063;
const DATA_PILOTS: u32 = 3223;
/// Silence between blocks (~1 s), as on a real SAVE.
const BLOCK_GAP: u64 = 3_500_000;

enum TapePhase {
    Pilot { left: u32 },
    Sync { second: bool },
    Data { byte: usize, mask: u8, second_half: bool },
    Gap,
}

/// Replays TAP blocks as an EAR pulse train against a global T-state clock.
/// Advanced lazily from I/O reads; each pulse boundary toggles the level.
struct TapePlayer {
    block: Vec<u8>,
    phase: TapePhase,
    level: u8,
    /// Global T-state of the next edge. While paused this holds the
    /// *remaining* time instead (rebased on resume).
    next_edge: u64,
}

impl TapePlayer {
    /// Start playback from the tape's current block. None at end of tape.
    fn new(tape: &mut Tape, now: u64) -> Option<TapePlayer> {
        let block = tape.next_block()?;
        Some(TapePlayer {
            phase: TapePhase::Pilot { left: pilot_count(&block) },
            block,
            level: 0,
            next_edge: now + PILOT_PULSE,
        })
    }

    fn bit_pulse(&self, byte: usize, mask: u8) -> u64 {
        if self.block[byte] & mask != 0 { BIT1_PULSE } else { BIT0_PULSE }
    }

    /// Process one edge: toggle the level (gaps don't toggle) and schedule
    /// the next one. Returns false when the tape has run out.
    fn step(&mut self, tape: &mut Tape) -> bool {
        match self.phase {
            TapePhase::Pilot { left } => {
                self.level ^= 1;
                if left > 1 {
                    self.phase = TapePhase::Pilot { left: left - 1 };
                    self.next_edge += PILOT_PULSE;
                } else {
                    self.phase = TapePhase::Sync { second: false };
                    self.next_edge += SYNC1_PULSE;
                }
            }
            TapePhase::Sync { second: false } => {
                self.level ^= 1;
                self.phase = TapePhase::Sync { second: true };
                self.next_edge += SYNC2_PULSE;
            }
            TapePhase::Sync { second: true } => {
                self.level ^= 1;
                self.phase = TapePhase::Data { byte: 0, mask: 0x80, second_half: false };
                self.next_edge += self.bit_pulse(0, 0x80);
            }
            TapePhase::Data { byte, mask, second_half } => {
                self.level ^= 1;
                if !second_half {
                    self.phase = TapePhase::Data { byte, mask, second_half: true };
                    self.next_edge += self.bit_pulse(byte, mask);
                } else {
                    let (nb, nm) = if mask == 1 { (byte + 1, 0x80) } else { (byte, mask >> 1) };
                    if nb < self.block.len() {
                        self.phase = TapePhase::Data { byte: nb, mask: nm, second_half: false };
                        self.next_edge += self.bit_pulse(nb, nm);
                    } else {
                        self.phase = TapePhase::Gap;
                        self.next_edge += BLOCK_GAP;
                    }
                }
            }
            TapePhase::Gap => match tape.next_block() {
                Some(b) => {
                    self.phase = TapePhase::Pilot { left: pilot_count(&b) };
                    self.block = b;
                    self.next_edge += PILOT_PULSE;
                }
                None => return false,
            },
        }
        true
    }
}

fn pilot_count(block: &[u8]) -> u32 {
    if block.first().copied().unwrap_or(0) < 0x80 { HEADER_PILOTS } else { DATA_PILOTS }
}

/// The Spectrum bus: ROM + banked RAM, ULA state and I/O.
pub struct Board {
    pub model: Model,
    /// ROM image: 16 KiB (48K) or 2 × 16 KiB (128K editor + 48K BASIC),
    /// zero-padded to 32 KiB.
    rom: Box<[u8]>,
    /// 8 RAM banks × 16 KiB. The 48K uses banks 5, 2, 0 (fixed mapping).
    ram: Box<[u8]>,
    /// Last write to port 0x7FFD (128K paging latch): bits 0-2 RAM bank at
    /// 0xC000, bit 3 shadow screen (bank 7), bit 4 ROM select, bit 5 locks
    /// the latch until reset. Stays 0 on the 48K.
    paging: u8,
    /// Current absolute T-state within the frame (updated by the run loop
    /// before each CPU step) — used to timestamp border/beeper changes.
    pub now: u64,
    /// T-states elapsed before this frame since power-on (monotonic tape
    /// clock: `frame_base + now` is "now" in absolute time).
    frame_base: u64,

    border: u8,
    /// Beeper level 0..=3 (bit4 speaker << 1 | bit3 MIC).
    speaker: u8,
    ear_in: u8,

    /// 8 keyboard half-rows, low 5 bits, 1 = released.
    keyboard: [u8; 8],
    pressed: HashSet<String>,
    /// Keys pressed since the last frame boundary (guaranteed a full frame of
    /// "down" before they can be released — so very fast taps aren't missed).
    fresh: HashSet<String>,
    /// Releases deferred because the key was only just pressed this frame.
    pending_release: HashSet<String>,
    /// Momentary taps awaiting auto-release: (code, frames remaining).
    taps: Vec<(String, u32)>,

    /// (tstate, colour) border changes this frame.
    border_events: Vec<(u64, u8)>,
    /// (tstate, level 0..=3) beeper changes this frame.
    speaker_events: Vec<(u64, u8)>,

    /// AY-3-8912 sound chip (wired up on the 128K only).
    pub ay: Ay,

    /// Inserted tape, if any. Blocks are consumed either instantly by the
    /// LD-BYTES trap or pulse-by-pulse by `player` — both share `pos`.
    tape: Option<Tape>,
    player: Option<TapePlayer>,
    playing: bool,
    /// Set by an explicit pause: blocks the auto-start heuristic until an
    /// explicit start (auto-pauses don't set it, so multiloads resume).
    manual_pause: bool,
    /// When false (--tape-realtime), the LD-BYTES trap never fires and even
    /// the ROM loader reads the tape from real-time pulses.
    trap_enabled: bool,
    /// (tstate, level 0/1) tape EAR edges this frame, for the audio mix.
    ear_events: Vec<(u64, u8)>,
    /// ULA port reads this frame / last frame — a sustained storm of them
    /// is a loader polling the EAR line, which auto-starts playback.
    ula_reads: u32,
    prev_ula_reads: u32,
    /// Consecutive frames with no ULA reads while playing (auto-pause).
    quiet_frames: u32,

    /// Debug: histogram of I/O port low-bytes read.
    port_log: std::collections::BTreeMap<u8, u32>,
}

impl Board {
    pub fn new(rom: &[u8], model: Model) -> Self {
        let mut r = vec![0u8; 0x8000];
        let n = rom.len().min(0x8000);
        r[..n].copy_from_slice(&rom[..n]);
        Board {
            model,
            rom: r.into_boxed_slice(),
            ram: vec![0u8; 8 * 0x4000].into_boxed_slice(),
            paging: 0,
            now: 0,
            frame_base: 0,
            border: 7,
            speaker: 0,
            ear_in: 0,
            keyboard: [0x1f; 8],
            pressed: HashSet::new(),
            fresh: HashSet::new(),
            pending_release: HashSet::new(),
            taps: Vec::new(),
            border_events: Vec::with_capacity(64),
            speaker_events: Vec::with_capacity(4096),
            ay: Ay::new(),
            tape: None,
            player: None,
            playing: false,
            manual_pause: false,
            trap_enabled: true,
            ear_events: Vec::with_capacity(512),
            ula_reads: 0,
            prev_ula_reads: 0,
            quiet_frames: 0,
            port_log: std::collections::BTreeMap::new(),
        }
    }

    // --- memory map ---------------------------------------------------------

    /// Offset of the currently paged ROM within `rom`.
    fn rom_base(&self) -> usize {
        if self.model == Model::Spectrum128 && self.paging & 0x10 != 0 {
            0x4000
        } else {
            0
        }
    }

    /// RAM bank currently paged at 0xC000.
    fn top_bank(&self) -> usize {
        if self.model == Model::Spectrum128 {
            (self.paging & 7) as usize
        } else {
            0
        }
    }

    /// RAM bank the ULA displays (bank 7 when the shadow screen is selected).
    fn screen_bank(&self) -> usize {
        if self.model == Model::Spectrum128 && self.paging & 8 != 0 {
            7
        } else {
            5
        }
    }

    /// Is the 48K BASIC ROM the one currently executing? The tape trap must
    /// only fire inside that ROM — on the 128K it is ROM 1.
    pub fn rom48_active(&self) -> bool {
        self.model == Model::Spectrum48 || self.paging & 0x10 != 0
    }

    /// Restore the power-on paging state (ROM 0, bank 0, normal screen);
    /// this also clears the lock bit, which only reset can.
    pub fn reset_paging(&mut self) {
        self.paging = 0;
    }

    /// Set the paging latch directly (snapshot restore bypasses the lock).
    pub fn set_paging(&mut self, v: u8) {
        self.paging = v & 0x3f;
    }

    /// Load a 16 KiB page directly into a RAM bank (snapshot restore).
    pub fn write_bank(&mut self, bank: usize, data: &[u8]) {
        let n = data.len().min(0x4000);
        self.ram[bank * 0x4000..bank * 0x4000 + n].copy_from_slice(&data[..n]);
    }

    fn mem_read(&self, addr: u16) -> u8 {
        let a = addr as usize;
        match a >> 14 {
            0 => self.rom[self.rom_base() + (a & 0x3fff)],
            1 => self.ram[5 * 0x4000 + (a & 0x3fff)],
            2 => self.ram[2 * 0x4000 + (a & 0x3fff)],
            _ => self.ram[self.top_bank() * 0x4000 + (a & 0x3fff)],
        }
    }

    /// Debug read of memory as the CPU sees it (used by the self-tests).
    pub fn peek(&self, addr: u16) -> u8 {
        self.mem_read(addr)
    }

    /// Debug write through the CPU's memory map (used by the self-tests).
    pub fn poke(&mut self, addr: u16, val: u8) {
        self.write(addr, val);
    }

    /// Debug read of a byte inside a specific RAM bank (self-tests).
    pub fn peek_bank(&self, bank: usize, off: usize) -> u8 {
        self.ram[bank * 0x4000 + off]
    }

    /// Debug I/O read (used by the keyboard-matrix self-test).
    pub fn io_read_dbg(&mut self, port: u16) -> u8 {
        self.io_read(port)
    }

    /// Debug: distinct low-byte I/O ports read + counts (for diagnosing how a
    /// game reads input). Keyed by `port & 0xFF` so keyboard half-rows collapse.
    pub fn port_read_summary(&self) -> std::collections::BTreeMap<u8, u32> {
        self.port_log.clone()
    }

    fn begin_frame(&mut self) {
        self.border_events.clear();
        self.border_events.push((0, self.border));
        self.speaker_events.clear();
        self.speaker_events.push((0, self.speaker));
        self.ear_events.clear();
        let ear = if self.playing {
            self.player.as_ref().map_or(0, |p| p.level)
        } else {
            0
        };
        self.ear_events.push((0, ear));
        self.ay.begin_frame();
    }

    // --- keyboard ---------------------------------------------------------

    pub fn apply_key(&mut self, code: &str, down: bool) {
        if down {
            self.pressed.insert(code.to_string());
            self.fresh.insert(code.to_string());
            self.pending_release.remove(code);
        } else if self.fresh.contains(code) {
            // Pressed and released within the same frame — hold it for this
            // frame and release at the frame boundary so it isn't missed.
            self.pending_release.insert(code.to_string());
        } else {
            self.pressed.remove(code);
        }
        self.recompute_keyboard();
    }

    /// Called once per frame (after execution): apply deferred key releases
    /// and clear the "pressed this frame" set.
    fn end_frame_keys(&mut self) {
        if !self.pending_release.is_empty() {
            for code in self.pending_release.drain().collect::<Vec<_>>() {
                self.pressed.remove(&code);
            }
            self.recompute_keyboard();
        }
        self.fresh.clear();
    }

    /// Momentary key press: held for `TAP_FRAMES` frames then auto-released,
    /// so it is guaranteed to be seen across at least one keyboard-scan
    /// interrupt. This is the single-message "send a keypress" command.
    pub fn tap(&mut self, code: &str) {
        const TAP_FRAMES: u32 = 3;
        self.apply_key(code, true);
        // Refresh the countdown if the same key is tapped again.
        self.taps.retain(|(c, _)| c != code);
        self.taps.push((code.to_string(), TAP_FRAMES));
    }

    /// Advance auto-release countdowns by one frame; release expired taps.
    fn tick_taps(&mut self) {
        if self.taps.is_empty() {
            return;
        }
        let mut expired: Vec<String> = Vec::new();
        for (code, left) in self.taps.iter_mut() {
            if *left == 0 {
                expired.push(code.clone());
            } else {
                *left -= 1;
            }
        }
        if !expired.is_empty() {
            self.taps.retain(|(_, left)| *left > 0);
            for code in expired {
                // Only release if not also being physically held.
                self.apply_key(&code, false);
            }
        }
    }

    pub fn set_border(&mut self, c: u8) {
        self.border = c & 7;
    }

    // --- tape ---------------------------------------------------------------

    pub fn insert_tape(&mut self, t: Tape) {
        self.tape = Some(t);
        self.player = None;
        self.playing = false;
        self.manual_pause = false;
    }

    pub fn set_trap_enabled(&mut self, on: bool) {
        self.trap_enabled = on;
    }

    /// Should the LD-BYTES trap fire? Only with a tape inserted, the trap
    /// allowed, the 48K BASIC ROM executing, and no pulse playback state at
    /// all — a *paused* player still sits mid-block on a position `Tape.pos`
    /// has already moved past, so trapping then would skip that block and
    /// desynchronize the tape. Resuming playback (or rewinding) resolves it.
    pub fn tape_trap_ready(&self) -> bool {
        self.tape.is_some() && self.trap_enabled && self.player.is_none() && self.rom48_active()
    }

    /// Hand the next tape block to the LD-BYTES trap.
    pub fn tape_next_block(&mut self) -> Option<Vec<u8>> {
        self.tape.as_mut().and_then(|t| t.next_block())
    }

    /// Rewind to the start of the tape and stop playback (machine reset).
    pub fn rewind_tape(&mut self) {
        if let Some(t) = &mut self.tape {
            t.rewind();
        }
        self.player = None;
        self.playing = false;
        self.manual_pause = false;
    }

    /// Start (or resume) real-time playback from the current tape position.
    pub fn start_tape(&mut self) {
        if self.playing {
            return;
        }
        let now = self.frame_base + self.now;
        if let Some(p) = &mut self.player {
            // Was paused: next_edge holds the remaining time — rebase it.
            p.next_edge += now;
        } else {
            let Some(t) = &mut self.tape else { return };
            match TapePlayer::new(t, now) {
                Some(p) => self.player = Some(p),
                None => return, // at end of tape
            }
        }
        self.playing = true;
        self.quiet_frames = 0;
        eprintln!("[tape] playing");
    }

    /// Pause playback, keeping the position (next_edge becomes relative).
    pub fn pause_tape(&mut self) {
        if !self.playing {
            return;
        }
        let now = self.frame_base + self.now;
        if let Some(p) = &mut self.player {
            p.next_edge = p.next_edge.saturating_sub(now);
        }
        self.playing = false;
        eprintln!("[tape] paused");
    }

    pub fn tape_toggle(&mut self) {
        if self.playing {
            self.pause_tape();
            self.manual_pause = true;
        } else {
            self.manual_pause = false;
            self.start_tape();
        }
    }

    /// Current EAR level, advancing the pulse train up to "now". Records
    /// each edge for the audio mix; stops everything at end of tape.
    fn tape_ear(&mut self) -> u8 {
        let t_global = self.frame_base + self.now;
        let (Some(player), Some(tape)) = (&mut self.player, &mut self.tape) else {
            return self.ear_in;
        };
        let mut ended = false;
        while player.next_edge <= t_global {
            let edge_t = player.next_edge;
            let before = player.level;
            if !player.step(tape) {
                ended = true;
                break;
            }
            if player.level != before {
                self.ear_events.push((edge_t.saturating_sub(self.frame_base), player.level));
            }
        }
        let level = player.level;
        if ended {
            self.player = None;
            self.playing = false;
            eprintln!("[tape] end of tape");
        }
        level
    }

    /// Per-frame tape housekeeping: auto-start playback when a loader
    /// polls the ULA port hard for two consecutive frames (the trap covers
    /// ROM loads, so a storm means a custom loader — or the ROM itself in
    /// --tape-realtime mode); auto-pause after ~1 s of silence.
    fn tape_frame_end(&mut self) {
        let reads = self.ula_reads;
        if self.playing {
            if reads == 0 {
                self.quiet_frames += 1;
                if self.quiet_frames >= 50 {
                    self.pause_tape();
                }
            } else {
                self.quiet_frames = 0;
            }
        } else if !self.manual_pause
            && self.tape.is_some()
            && reads >= 800
            && self.prev_ula_reads >= 800
        {
            self.start_tape();
        }
        self.prev_ula_reads = reads;
        self.ula_reads = 0;
    }

    /// Load 48 KiB of RAM (0x4000..0xFFFF) from a snapshot body, through
    /// the current bank mapping.
    pub fn load_ram48(&mut self, ram: &[u8]) {
        let n = ram.len().min(0xC000);
        for (i, &b) in ram[..n].iter().enumerate() {
            self.write(0x4000 + i as u16, b);
        }
    }

    fn recompute_keyboard(&mut self) {
        self.keyboard = [0x1f; 8];
        // Collect first to avoid borrowing `pressed` while mutating keyboard.
        for code in self.pressed.iter() {
            for &(row, bit) in host_key_matrix(code) {
                self.keyboard[row as usize] &= !(1 << bit);
            }
        }
    }

    // --- rendering --------------------------------------------------------

    /// Map an output row to the T-state at which its scanline begins.
    fn row_tstate(&self, out_row: usize) -> u64 {
        let t = self.model.screen_start_ts()
            + (out_row as i64 - BORDER_T as i64) * self.model.ts_per_line();
        t.clamp(0, self.model.frame_ts() as i64 - 1) as u64
    }

    /// Render the frame into a palette-indexed buffer (one byte 0..=15 per
    /// pixel). `flash` selects the flash phase (ink/paper swapped).
    pub fn render_indexed(&self, out: &mut [u8], flash: bool) {
        debug_assert_eq!(out.len(), WIDTH * HEIGHT);
        // Border first, at mid-scanline resolution: the ULA emits 2 pixels
        // per T-state, so each output pixel maps to a T-state within its
        // line and a border change takes effect part-way across a row.
        // Both the pixel clock and the event list are time-ordered, so one
        // monotonic walk covers the whole frame.
        let ev = &self.border_events;
        let mut ei = 0;
        for r in 0..HEIGHT {
            let row_ts = self.row_tstate(r) as i64;
            let row = &mut out[r * WIDTH..(r + 1) * WIDTH];
            for (x, px) in row.iter_mut().enumerate() {
                // Floor division: plain `/` rounds toward zero, which would
                // misalign odd pixels left of the screen area by a T-state.
                let t = (row_ts + (x as i64 - BORDER_L as i64).div_euclid(2)).max(0) as u64;
                while ei + 1 < ev.len() && ev[ei + 1].0 <= t {
                    ei += 1;
                }
                *px = ev[ei].1;
            }
        }
        // Screen over the border (from the displayed bank — 5, or the
        // 128K shadow screen in bank 7).
        let sb = self.screen_bank() * 0x4000;
        for sy in 0..SCREEN_H {
            let out_y = BORDER_T + sy;
            for cx in 0..32 {
                let pix_off = ((sy & 0x07) << 8)
                    | ((sy & 0x38) << 2)
                    | ((sy & 0xc0) << 5)
                    | cx;
                let attr_off = 0x1800 + (sy >> 3) * 32 + cx;
                let bits = self.ram[sb + pix_off];
                let attr = self.ram[sb + attr_off];
                let mut ink = attr & 0x07;
                let mut paper = (attr >> 3) & 0x07;
                let bright = (attr >> 6) & 1;
                if attr & 0x80 != 0 && flash {
                    std::mem::swap(&mut ink, &mut paper);
                }
                let ink_idx = ink + bright * 8;
                let paper_idx = paper + bright * 8;
                let base = out_y * WIDTH + BORDER_L + cx * 8;
                for bit in 0..8 {
                    let on = (bits >> (7 - bit)) & 1;
                    out[base + bit] = if on != 0 { ink_idx } else { paper_idx };
                }
            }
        }
    }

    /// Render this frame's beeper waveform (plus the tape EAR signal, at
    /// tape-recorder volume) as bipolar f32 samples.
    pub fn render_audio(&self, out: &mut [f32]) {
        debug_assert_eq!(out.len(), SAMPLES_PER_FRAME);
        let frame_ts = self.model.frame_ts();
        let mut ei = 0;
        let mut ej = 0;
        let ev = &self.speaker_events;
        let te = &self.ear_events;
        for (i, s) in out.iter_mut().enumerate() {
            let t = (i as u64 * frame_ts) / SAMPLES_PER_FRAME as u64;
            while ei + 1 < ev.len() && ev[ei + 1].0 <= t {
                ei += 1;
            }
            while ej + 1 < te.len() && te[ej + 1].0 <= t {
                ej += 1;
            }
            // level 0..=3 -> roughly -0.3..+0.3, DC-free-ish
            let level = ev[ei].1 as f32;
            *s = (level / 3.0 - 0.5) * 0.6 + te[ej].1 as f32 * 0.08;
        }
    }
}

impl Bus for Board {
    fn read(&mut self, addr: u16) -> u8 {
        self.mem_read(addr)
    }

    fn write(&mut self, addr: u16, val: u8) {
        let a = addr as usize;
        match a >> 14 {
            0 => {} // ROM — ignore writes
            1 => self.ram[5 * 0x4000 + (a & 0x3fff)] = val,
            2 => self.ram[2 * 0x4000 + (a & 0x3fff)] = val,
            _ => self.ram[self.top_bank() * 0x4000 + (a & 0x3fff)] = val,
        }
    }

    fn io_read(&mut self, port: u16) -> u8 {
        *self.port_log.entry(port as u8).or_insert(0) += 1;
        if port & 1 == 0 {
            self.ula_reads += 1;
            // ULA: keyboard on bits 0-4, EAR on bit 6.
            let hi = (port >> 8) as u8;
            let mut keys = 0x1f;
            for row in 0..8 {
                if hi & (1 << row) == 0 {
                    keys &= self.keyboard[row];
                }
            }
            let ear = if self.playing { self.tape_ear() } else { self.ear_in };
            // bits 5,7 read as 1; bit 6 is EAR (tape in).
            0xa0 | (ear << 6) | (keys & 0x1f)
        } else if self.model == Model::Spectrum128 && port & 0xc002 == 0xc000 {
            // AY register read (0xFFFD: A15=A14=1, A1=0).
            self.ay.read_data()
        } else if port & 0xff == 0x1f {
            // Kempston joystick (active-high): right/left/down/up/fire.
            let mut j = 0u8;
            if self.pressed.contains("ArrowRight") { j |= 0x01; }
            if self.pressed.contains("ArrowLeft") { j |= 0x02; }
            if self.pressed.contains("ArrowDown") { j |= 0x04; }
            if self.pressed.contains("ArrowUp") { j |= 0x08; }
            if self.pressed.contains("AltRight") { j |= 0x10; }
            j
        } else {
            // Unattached port: approximate the floating bus as 0xFF.
            0xff
        }
    }

    fn io_write(&mut self, port: u16, val: u8) {
        if port & 1 == 0 {
            let new_border = val & 0x07;
            if new_border != self.border {
                self.border = new_border;
                self.border_events.push((self.now, new_border));
            }
            let level = ((val >> 4) & 1) << 1 | ((val >> 3) & 1);
            if level != self.speaker {
                self.speaker = level;
                self.speaker_events.push((self.now, level));
            }
        }
        if self.model == Model::Spectrum128 {
            // Paging latch at 0x7FFD (decoded as A15=0, A1=0). Bit 5 locks
            // the latch until reset (used to turn the machine into a 48K).
            if port & 0x8002 == 0 && self.paging & 0x20 == 0 {
                self.paging = val & 0x3f;
            }
            // AY: 0xFFFD selects a register, 0xBFFD writes it.
            if port & 0xc002 == 0xc000 {
                self.ay.select(val);
            } else if port & 0xc002 == 0x8000 {
                self.ay.write_data(val, self.now);
            }
        }
    }
}

/// One rendered frame handed to the streaming layer.
pub struct Frame {
    pub video: Vec<u8>,   // WIDTH*HEIGHT palette indices
    pub audio: Vec<f32>,  // SAMPLES_PER_FRAME
}

pub struct Spectrum {
    pub cpu: Cpu,
    pub board: Board,
    frame_no: u64,
    video: Vec<u8>,
    audio: Vec<f32>,
    /// DC-blocker state (previous input/output sample), kept across frames.
    dc_x: f32,
    dc_y: f32,
    /// Output volume in percent, and the amplitude it maps to (squared
    /// taper, so half slider ≈ -12 dB — closer to perceived loudness).
    volume: u8,
    vol_amp: f32,
}

impl Spectrum {
    pub fn new(rom: &[u8], model: Model) -> Self {
        let mut cpu = Cpu::new();
        cpu.reset();
        Spectrum {
            cpu,
            board: Board::new(rom, model),
            frame_no: 0,
            video: vec![0u8; WIDTH * HEIGHT],
            audio: vec![0f32; SAMPLES_PER_FRAME],
            dc_x: 0.0,
            dc_y: 0.0,
            volume: 100,
            vol_amp: 1.0,
        }
    }

    pub fn set_volume(&mut self, percent: u8) {
        self.volume = percent.min(100);
        let f = self.volume as f32 / 100.0;
        self.vol_amp = f * f;
    }

    pub fn volume(&self) -> u8 {
        self.volume
    }

    pub fn model(&self) -> Model {
        self.board.model
    }

    pub fn reset(&mut self) {
        self.cpu.reset();
        self.board.reset_paging();
        self.board.ay.reset();
        self.board.rewind_tape();
    }

    /// Render the current screen into an indexed buffer (used by the
    /// headless self-test / snapshot-test modes).
    pub fn snapshot(&self) -> Vec<u8> {
        let mut fb = vec![0u8; WIDTH * HEIGHT];
        self.board.render_indexed(&mut fb, false);
        fb
    }

    /// Load a .SNA snapshot (48K or 128K variant, told apart by size) into
    /// the running machine. 48K resumes at the PC popped from the snapshot's
    /// stack (as the format requires); 128K stores the PC in its trailer.
    /// The machine model must already match — the caller switches models.
    pub fn load_sna(&mut self, data: &[u8]) -> Result<(), String> {
        const HDR: usize = 27;
        let model = sna_model(data)?;
        if model != self.board.model {
            return Err(format!("snapshot needs the {} machine", model.name()));
        }
        let rd16 = |i: usize| data[i] as u16 | (data[i + 1] as u16) << 8;
        let c = &mut self.cpu;
        c.i = data[0];
        let hl_ = rd16(1); c.h_ = (hl_ >> 8) as u8; c.l_ = hl_ as u8;
        let de_ = rd16(3); c.d_ = (de_ >> 8) as u8; c.e_ = de_ as u8;
        let bc_ = rd16(5); c.b_ = (bc_ >> 8) as u8; c.c_ = bc_ as u8;
        let af_ = rd16(7); c.a_ = (af_ >> 8) as u8; c.f_ = af_ as u8;
        let hl = rd16(9); c.h = (hl >> 8) as u8; c.l = hl as u8;
        let de = rd16(11); c.d = (de >> 8) as u8; c.e = de as u8;
        let bc = rd16(13); c.b = (bc >> 8) as u8; c.c = bc as u8;
        c.iy = rd16(15);
        c.ix = rd16(17);
        let iff2 = data[19] & 0x04 != 0;
        c.r = data[20];
        let af = rd16(21); c.a = (af >> 8) as u8; c.f = af as u8;
        c.sp = rd16(23);
        c.im = data[25];
        c.iff1 = iff2;
        c.iff2 = iff2;
        c.halted = false;
        c.tstates = 0;

        self.board.set_border(data[26] & 7);

        if model == Model::Spectrum48 {
            self.board.load_ram48(&data[HDR..HDR + 0xC000]);
            // The saved PC sits on the stack; pop it (equivalent to RETN).
            let sp = self.cpu.sp;
            let lo = self.board.peek(sp) as u16;
            let hi = self.board.peek(sp.wrapping_add(1)) as u16;
            self.cpu.pc = hi << 8 | lo;
            self.cpu.sp = sp.wrapping_add(2);
        } else {
            // 128K layout: banks 5, 2 and the one paged at 0xC000, then a
            // trailer (PC, port 0x7FFD, TR-DOS flag), then the remaining
            // banks in ascending order.
            let trailer = HDR + 0xC000;
            let paging = data[trailer + 2];
            let top = (paging & 7) as usize;
            let banks_left = if top == 2 || top == 5 { 6 } else { 5 };
            if data.len() < trailer + 4 + banks_left * 0x4000 {
                return Err("128K SNA truncated for its paging byte".into());
            }
            self.board.set_paging(paging);
            self.board.write_bank(5, &data[HDR..HDR + 0x4000]);
            self.board.write_bank(2, &data[HDR + 0x4000..HDR + 0x8000]);
            self.board.write_bank(top, &data[HDR + 0x8000..HDR + 0xC000]);
            self.cpu.pc = rd16(trailer);
            let mut off = trailer + 4;
            for bank in 0..8 {
                if bank == 5 || bank == 2 || bank == top {
                    continue;
                }
                self.board.write_bank(bank, &data[off..off + 0x4000]);
                off += 0x4000;
            }
        }
        Ok(())
    }

    /// Load a .Z80 snapshot (versions 1, 2 and 3; 48K and 128K hardware),
    /// with RLE decompression. Resumes at the snapshot's saved PC. The
    /// machine model must already match — the caller switches models.
    pub fn load_z80(&mut self, data: &[u8]) -> Result<(), String> {
        let model = z80_model(data)?;
        if model != self.board.model {
            return Err(format!("snapshot needs the {} machine", model.name()));
        }
        let rd16 = |i: usize| data[i] as u16 | (data[i + 1] as u16) << 8;
        let c = &mut self.cpu;
        c.a = data[0]; c.f = data[1];
        c.c = data[2]; c.b = data[3];
        c.l = data[4]; c.h = data[5];
        let pc_v1 = rd16(6);
        c.sp = rd16(8);
        c.i = data[10];
        let b12 = if data[12] == 0xFF { 1 } else { data[12] };
        c.r = (data[11] & 0x7f) | ((b12 & 0x01) << 7);
        let border = (b12 >> 1) & 0x07;
        let compressed = b12 & 0x20 != 0;
        c.e = data[13]; c.d = data[14];
        c.c_ = data[15]; c.b_ = data[16];
        c.e_ = data[17]; c.d_ = data[18];
        c.l_ = data[19]; c.h_ = data[20];
        c.a_ = data[21]; c.f_ = data[22];
        c.iy = rd16(23);
        c.ix = rd16(25);
        c.iff1 = data[27] != 0;
        c.iff2 = data[28] != 0;
        c.im = data[29] & 0x03;
        c.halted = false;
        c.tstates = 0;
        self.board.set_border(border);

        if pc_v1 != 0 {
            // Version 1: a single 48 KiB block at offset 30.
            self.cpu.pc = pc_v1;
            let body = &data[30..];
            let ram = if compressed {
                decompress_z80(body, 0xC000)
            } else {
                body.to_vec()
            };
            self.board.load_ram48(&ram);
        } else {
            // Version 2/3: extended header + paged memory blocks.
            let add_len = rd16(30) as usize;
            self.cpu.pc = rd16(32);
            if model == Model::Spectrum128 {
                // Byte 35 = last 0x7FFD write; 38 = selected AY register;
                // 39..55 = the AY register file.
                self.board.set_paging(data[35]);
                if data.len() >= 55 {
                    let mut regs = [0u8; 16];
                    regs.copy_from_slice(&data[39..55]);
                    self.board.ay.load_state(&regs, data[38]);
                }
            }
            let mut off = 32 + add_len;
            while off + 3 <= data.len() {
                let blk_len = rd16(off) as usize;
                let page = data[off + 2];
                off += 3;
                let (raw, consumed) = if blk_len == 0xFFFF {
                    if off + 0x4000 > data.len() {
                        break;
                    }
                    (data[off..off + 0x4000].to_vec(), 0x4000)
                } else {
                    if off + blk_len > data.len() {
                        break;
                    }
                    (decompress_z80(&data[off..off + blk_len], 0x4000), blk_len)
                };
                off += consumed;
                if model == Model::Spectrum128 {
                    // 128K page numbers: 3..=10 map to RAM banks 0..=7.
                    if (3..=10).contains(&page) {
                        self.board.write_bank(page as usize - 3, &raw);
                    }
                } else {
                    // 48K page numbers: 8->0x4000, 4->0x8000, 5->0xC000.
                    let addr = match page {
                        8 => 0x4000u16,
                        4 => 0x8000,
                        5 => 0xC000,
                        _ => continue,
                    };
                    for (i, &byte) in raw.iter().take(0x4000).enumerate() {
                        self.board.write(addr.wrapping_add(i as u16), byte);
                    }
                }
            }
        }
        Ok(())
    }

    /// Insert a .TAP tape. It loads instantly when the ROM next executes a
    /// `LOAD` (see [`Spectrum::tape_trap`]), or in real time from pulses if
    /// a custom loader polls the EAR line (or the trap is disabled).
    pub fn load_tap(&mut self, data: &[u8]) -> Result<(), String> {
        self.board.insert_tape(Tape::parse(data)?);
        Ok(())
    }

    /// Intercept the ROM's LD-BYTES (0x0556) and satisfy it directly from the
    /// next tape block: on entry A = expected flag byte, carry = LOAD/VERIFY,
    /// IX = destination, DE = byte count. Returns via RET with carry = success.
    fn tape_trap(&mut self) {
        let expected = self.cpu.a;
        let is_load = self.cpu.f & 0x01 != 0;
        let ix0 = self.cpu.ix;
        let de0 = (self.cpu.d as u16) << 8 | self.cpu.e as u16;

        let block = match self.board.tape_next_block() {
            Some(b) if b.len() >= 2 => b,
            _ => return self.tape_ret(false),
        };
        let flag = block[0];
        if flag != expected {
            // Wrong block type — report error; the ROM tries the next block.
            return self.tape_ret(false);
        }
        let payload = &block[1..block.len() - 1];
        let checksum = block[block.len() - 1];
        let mut sum = flag;
        for &b in payload {
            sum ^= b;
        }
        let n = (de0 as usize).min(payload.len());
        if is_load {
            for i in 0..n {
                self.board.write(ix0.wrapping_add(i as u16), payload[i]);
            }
        }
        self.cpu.ix = ix0.wrapping_add(n as u16);
        let rem = de0 - n as u16;
        self.cpu.d = (rem >> 8) as u8;
        self.cpu.e = rem as u8;
        let ok = sum == checksum && de0 as usize <= payload.len();
        self.tape_ret(ok);
    }

    /// Return from the trapped LD-BYTES: set the carry (success) flag,
    /// re-enable interrupts (as the real routine does) and pop the return PC.
    fn tape_ret(&mut self, success: bool) {
        if success {
            self.cpu.f |= 0x01;
        } else {
            self.cpu.f &= !0x01;
        }
        self.cpu.iff1 = true;
        self.cpu.iff2 = true;
        let sp = self.cpu.sp;
        let lo = self.board.peek(sp) as u16;
        let hi = self.board.peek(sp.wrapping_add(1)) as u16;
        self.cpu.pc = hi << 8 | lo;
        self.cpu.sp = sp.wrapping_add(2);
        self.cpu.tstates += 200;
    }

    /// Run one full video frame and return the rendered result.
    pub fn run_frame(&mut self) -> Frame {
        let frame_ts = self.board.model.frame_ts();
        self.board.tick_taps();
        self.board.begin_frame();
        // The frame's interrupt fires at its start (ROM sits in HALT waiting).
        self.cpu.interrupt(&mut self.board);
        while self.cpu.tstates < frame_ts {
            // Instant tape load: intercept the ROM's LD-BYTES entry (0x0556).
            // Only when the 48K BASIC ROM is the one executing (on the 128K
            // that address is data in ROM 0), the trap is enabled, and the
            // tape isn't already playing in real time.
            if self.cpu.pc == 0x0556 && self.board.tape_trap_ready() {
                self.tape_trap();
            }
            self.board.now = self.cpu.tstates;
            self.cpu.step(&mut self.board);
        }
        self.cpu.tstates -= frame_ts;

        let flash = (self.frame_no >> 4) & 1 != 0; // swap every 16 frames
        self.board.render_indexed(&mut self.video, flash);
        self.board.render_audio(&mut self.audio);
        if self.board.model == Model::Spectrum128 {
            self.board.ay.render(&mut self.audio, frame_ts);
        }
        // One-pole DC blocker over the final mix: the idle beeper level and
        // the unipolar AY both carry DC. ~10 Hz cutoff — inaudible droop.
        // The volume scale applies last, to everything.
        for s in self.audio.iter_mut() {
            let x = *s;
            let y = x - self.dc_x + 0.9985 * self.dc_y;
            self.dc_x = x;
            self.dc_y = y;
            *s = y * self.vol_amp;
        }
        self.board.end_frame_keys();
        self.board.tape_frame_end();
        self.board.frame_base += frame_ts;
        self.frame_no = self.frame_no.wrapping_add(1);

        Frame {
            video: self.video.clone(),
            audio: self.audio.clone(),
        }
    }
}

/// Which machine a .SNA snapshot is for, told apart by its exact size:
/// 48K images are 49179 bytes; the 128K variant appends a trailer plus the
/// remaining banks (131103, or 147487 when the paged bank duplicates 2/5).
pub fn sna_model(data: &[u8]) -> Result<Model, String> {
    match data.len() {
        49179 => Ok(Model::Spectrum48),
        131103 | 147487 => Ok(Model::Spectrum128),
        n => Err(format!("unrecognised SNA size: {} bytes", n)),
    }
}

/// Which machine a .Z80 snapshot is for. Version 1 is always 48K; v2/v3
/// declare hardware in byte 34 (whose meaning shifted between versions).
pub fn z80_model(data: &[u8]) -> Result<Model, String> {
    if data.len() < 30 {
        return Err("Z80 too short".into());
    }
    let pc_v1 = data[6] as u16 | (data[7] as u16) << 8;
    if pc_v1 != 0 {
        return Ok(Model::Spectrum48); // version 1
    }
    if data.len() < 55 {
        return Err("Z80 v2/v3 header truncated".into());
    }
    let add_len = data[30] as usize | (data[31] as usize) << 8;
    let hw = data[34];
    match (add_len, hw) {
        (23, 0 | 1) => Ok(Model::Spectrum48), // v2
        (23, 3 | 4) => Ok(Model::Spectrum128),
        (_, 0 | 1 | 3) => Ok(Model::Spectrum48), // v3
        (_, 4 | 5) => Ok(Model::Spectrum128),
        _ => Err(format!("unsupported .Z80 hardware mode {} (only 48K/128K)", hw)),
    }
}

/// Decompress a .Z80 RLE stream (`ED ED count value` = `value`×`count`),
/// stopping at `limit` output bytes.
fn decompress_z80(data: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit);
    let mut i = 0;
    while i < data.len() && out.len() < limit {
        if data[i] == 0xED && i + 1 < data.len() && data[i + 1] == 0xED {
            if i + 3 < data.len() {
                let count = data[i + 2] as usize;
                let val = data[i + 3];
                for _ in 0..count {
                    if out.len() >= limit {
                        break;
                    }
                    out.push(val);
                }
                i += 4;
            } else {
                out.push(data[i]);
                i += 1;
            }
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

/// Map a browser `KeyboardEvent.code` to the Spectrum key matrix. Returns
/// the (row, bit) pairs to hold down; composite keys (e.g. DELETE, cursor
/// keys) return CAPS/SYM SHIFT plus the base key. Special-key handling
/// lives here on the backend, per the "keyboard mapped to a port" design.
fn host_key_matrix(code: &str) -> &'static [(u8, u8)] {
    const CAPS: (u8, u8) = (0, 0);
    const SYM: (u8, u8) = (7, 1);
    match code {
        // Letters
        "KeyA" => &[(1, 0)], "KeyB" => &[(7, 4)], "KeyC" => &[(0, 3)],
        "KeyD" => &[(1, 2)], "KeyE" => &[(2, 2)], "KeyF" => &[(1, 3)],
        "KeyG" => &[(1, 4)], "KeyH" => &[(6, 4)], "KeyI" => &[(5, 2)],
        "KeyJ" => &[(6, 3)], "KeyK" => &[(6, 2)], "KeyL" => &[(6, 1)],
        "KeyM" => &[(7, 2)], "KeyN" => &[(7, 3)], "KeyO" => &[(5, 1)],
        "KeyP" => &[(5, 0)], "KeyQ" => &[(2, 0)], "KeyR" => &[(2, 3)],
        "KeyS" => &[(1, 1)], "KeyT" => &[(2, 4)], "KeyU" => &[(5, 3)],
        "KeyV" => &[(0, 4)], "KeyW" => &[(2, 1)], "KeyX" => &[(0, 2)],
        "KeyY" => &[(5, 4)], "KeyZ" => &[(0, 1)],
        // Digits
        "Digit1" => &[(3, 0)], "Digit2" => &[(3, 1)], "Digit3" => &[(3, 2)],
        "Digit4" => &[(3, 3)], "Digit5" => &[(3, 4)], "Digit6" => &[(4, 4)],
        "Digit7" => &[(4, 3)], "Digit8" => &[(4, 2)], "Digit9" => &[(4, 1)],
        "Digit0" => &[(4, 0)],
        // Core control keys
        "Enter" | "NumpadEnter" => &[(6, 0)],
        "Space" => &[(7, 0)],
        "ShiftLeft" | "ShiftRight" => &[CAPS],
        "ControlLeft" | "ControlRight" => &[SYM],
        // (AltRight is reserved for Kempston fire — see io_read.)
        // Composite convenience keys
        "Backspace" | "Delete" => &[CAPS, (4, 0)],   // CAPS+0 = DELETE
        "ArrowLeft" => &[CAPS, (3, 4)],              // CAPS+5
        "ArrowDown" => &[CAPS, (4, 4)],              // CAPS+6
        "ArrowUp" => &[CAPS, (4, 3)],                // CAPS+7
        "ArrowRight" => &[CAPS, (4, 2)],             // CAPS+8
        "CapsLock" => &[CAPS, (3, 1)],               // CAPS+2 = CAPS LOCK
        "Comma" => &[SYM, (7, 3)],                   // SYM+N = ,
        "Period" => &[SYM, (7, 2)],                  // SYM+M = .
        "Semicolon" => &[SYM, (5, 1)],               // SYM+O = ;
        "Quote" => &[SYM, (5, 0)],                   // SYM+P = "
        "Slash" => &[SYM, (0, 3)],                   // SYM+C = ?
        "Minus" => &[SYM, (6, 3)],                   // SYM+J = -
        "Equal" => &[SYM, (6, 1)],                   // SYM+L = =
        _ => &[],
    }
}
