//! AY-3-8912 programmable sound generator (the 128K's music chip).
//!
//! Register writes are timestamped with the T-state they happen at (same
//! scheme as the beeper) and the waveform is synthesised once per frame in
//! [`Ay::render`], stepping the tone/noise/envelope generators at the real
//! chip rate: the AY is clocked at CPU/2 and its counters advance at ÷8 of
//! that, each tone-period hit toggling the output (a half cycle), so the
//! audible frequency is clock/(16·period) as per the datasheet. Generator
//! state persists across frames.

/// One PSG tick in CPU T-states (AY clock = CPU/2, counters at ÷8).
const TICK_TS: u64 = 16;

/// Which bits of each register are implemented (writes are masked).
const REG_MASK: [u8; 16] = [
    0xff, 0x0f, 0xff, 0x0f, 0xff, 0x0f, 0x1f, 0xff,
    0x1f, 0x1f, 0x1f, 0xff, 0xff, 0x0f, 0xff, 0xff,
];

/// Measured output level of the 16-step logarithmic DAC, normalised.
const DAC: [f32; 16] = [
    0.0000, 0.0137, 0.0205, 0.0291, 0.0424, 0.0618, 0.0847, 0.1369,
    0.1690, 0.2647, 0.3527, 0.4499, 0.5704, 0.6873, 0.8482, 1.0000,
];

/// How loud one AY channel is in the final mix (3 channels ≈ 0.6 peak,
/// sharing headroom with the ±0.3 beeper).
const GAIN: f32 = 0.20;

pub struct Ay {
    /// Live register file — what the CPU reads back.
    regs: [u8; 16],
    selected: u8,
    /// (tstate, reg, value) writes this frame, in time order.
    events: Vec<(u64, u8, u8)>,

    // Synthesis state (lags the live registers, catching up event by event
    // as render walks the frame).
    sregs: [u8; 16],
    tone_cnt: [u32; 3],
    tone_out: [bool; 3],
    noise_cnt: u32,
    /// Halves the noise rate: the LFSR advances every second period hit.
    noise_pre: bool,
    lfsr: u32,
    noise_out: bool,
    env_cnt: u32,
    /// Envelope steps since the last shape write. A ramp is 32 internal
    /// steps (pairs map to the 16 DAC levels), as on the real chip.
    env_pos: u64,
    /// T-state (within the current frame) of the next PSG tick.
    tick_t: u64,
    /// Last computed mix level, held across samples with no tick in them.
    last_out: f32,
}

impl Ay {
    pub fn new() -> Self {
        Ay {
            regs: [0; 16],
            selected: 0,
            events: Vec::with_capacity(256),
            sregs: [0; 16],
            tone_cnt: [0; 3],
            tone_out: [false; 3],
            noise_cnt: 0,
            noise_pre: false,
            lfsr: 1,
            noise_out: false,
            env_cnt: 0,
            env_pos: 0,
            tick_t: 0,
            last_out: 0.0,
        }
    }

    pub fn reset(&mut self) {
        *self = Ay::new();
    }

    pub fn begin_frame(&mut self) {
        self.events.clear();
    }

    /// OUT 0xFFFD — select a register.
    pub fn select(&mut self, v: u8) {
        self.selected = v & 0x0f;
    }

    /// OUT 0xBFFD — write the selected register at T-state `t`.
    pub fn write_data(&mut self, val: u8, t: u64) {
        let r = self.selected;
        self.regs[r as usize] = val & REG_MASK[r as usize];
        self.events.push((t, r, val));
    }

    /// IN 0xFFFD — read the selected register back.
    pub fn read_data(&self) -> u8 {
        self.regs[self.selected as usize]
    }

    /// Restore the whole register file at once (snapshot load).
    pub fn load_state(&mut self, regs: &[u8; 16], selected: u8) {
        for r in 0..16 {
            self.regs[r] = regs[r] & REG_MASK[r];
            self.sregs[r] = self.regs[r];
        }
        self.selected = selected & 0x0f;
        self.env_pos = 0;
        self.env_cnt = 0;
    }

    /// Apply a register write to the synthesis state.
    fn apply(&mut self, reg: u8, val: u8) {
        self.sregs[reg as usize] = val & REG_MASK[reg as usize];
        if reg == 13 {
            // Writing the envelope shape restarts the envelope.
            self.env_pos = 0;
            self.env_cnt = 0;
        }
    }

    /// Advance every generator by one PSG tick.
    fn step_tick(&mut self) {
        for ch in 0..3 {
            let period = ((((self.sregs[2 * ch + 1] as u32) & 0x0f) << 8)
                | self.sregs[2 * ch] as u32)
                .max(1);
            self.tone_cnt[ch] += 1;
            if self.tone_cnt[ch] >= period {
                self.tone_cnt[ch] = 0;
                self.tone_out[ch] = !self.tone_out[ch];
            }
        }
        let np = ((self.sregs[6] & 0x1f) as u32).max(1);
        self.noise_cnt += 1;
        if self.noise_cnt >= np {
            self.noise_cnt = 0;
            self.noise_pre = !self.noise_pre;
            if self.noise_pre {
                // 17-bit LFSR, taps 0 and 3 (the chip's real polynomial).
                let bit = (self.lfsr ^ (self.lfsr >> 3)) & 1;
                self.lfsr = (self.lfsr >> 1) | (bit << 16);
                self.noise_out = self.lfsr & 1 != 0;
            }
        }
        let ep = ((((self.sregs[12] as u32) << 8) | self.sregs[11] as u32)).max(1);
        self.env_cnt += 1;
        if self.env_cnt >= ep {
            self.env_cnt = 0;
            self.env_pos = self.env_pos.saturating_add(1);
        }
    }

    /// Envelope volume for the current position and shape (R13:
    /// CONT/ATT/ALT/HOLD bits; 32 internal steps per ramp, halved to the
    /// 16 DAC levels).
    fn env_vol(&self) -> u8 {
        let shape = self.sregs[13] & 0x0f;
        let cont = shape & 8 != 0;
        let att = shape & 4 != 0;
        let alt = shape & 2 != 0;
        let hold = shape & 1 != 0;
        let pos = self.env_pos;
        if pos < 32 {
            let ph = (pos as u8) >> 1;
            return if att { ph } else { 15 - ph };
        }
        if !cont {
            return 0;
        }
        if hold {
            let end = if att { 15u8 } else { 0 };
            return if alt { 15 - end } else { end };
        }
        let ph = ((pos % 32) as u8) >> 1;
        let odd_cycle = (pos / 32) & 1 == 1;
        if att ^ (alt && odd_cycle) { ph } else { 15 - ph }
    }

    /// Instantaneous mix of the three channels (0.0..=3.0).
    fn output(&self) -> f32 {
        let mixer = self.sregs[7];
        let mut sum = 0.0;
        for ch in 0..3 {
            let tone_dis = mixer & (1 << ch) != 0;
            let noise_dis = mixer & (8 << ch) != 0;
            if (self.tone_out[ch] || tone_dis) && (self.noise_out || noise_dis) {
                let v = self.sregs[8 + ch];
                let vol = if v & 0x10 != 0 { self.env_vol() } else { v & 0x0f };
                sum += DAC[vol as usize];
            }
        }
        sum
    }

    /// Synthesise this frame's AY output and mix it into `out` (which
    /// already holds the beeper waveform).
    pub fn render(&mut self, out: &mut [f32], frame_ts: u64) {
        let n = out.len() as u64;
        let mut ei = 0;
        for (i, s) in out.iter_mut().enumerate() {
            let t_end = ((i as u64 + 1) * frame_ts) / n;
            let mut acc = 0f32;
            let mut ticks = 0u32;
            while self.tick_t < t_end {
                while ei < self.events.len() && self.events[ei].0 <= self.tick_t {
                    let (_, r, v) = self.events[ei];
                    self.apply(r, v);
                    ei += 1;
                }
                self.step_tick();
                acc += self.output();
                ticks += 1;
                self.tick_t += TICK_TS;
            }
            if ticks > 0 {
                // Average the ticks inside this sample (cheap band-limiting).
                self.last_out = acc / ticks as f32;
            }
            *s += self.last_out * GAIN;
        }
        // Writes that landed after the final tick still take effect.
        while ei < self.events.len() {
            let (_, r, v) = self.events[ei];
            self.apply(r, v);
            ei += 1;
        }
        // Rebase the tick clock into the next frame.
        self.tick_t -= frame_ts;
    }
}
