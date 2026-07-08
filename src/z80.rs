//! Zilog Z80 CPU core.
//!
//! Complete documented instruction set plus the commonly-relied-upon
//! undocumented opcodes (IXH/IXL/IYH/IYL halves, SLL, DDCB/FDCB, the
//! undocumented ED NEG/RETN aliases) and undocumented flag behaviour
//! (F3/F5 copies, MEMPTR-independent approximations).
//!
//! Decoding follows the classic `xxyyyzzz` octal decomposition
//! (see "Decoding Z80 Opcodes", Cristian Dinu) which keeps the core
//! compact while covering every opcode.
//!
//! The CPU talks to the outside world exclusively through the [`Bus`]
//! trait, so it has no knowledge of the Spectrum's memory map or ULA.

/// Everything the CPU needs from the machine it is plugged into.
pub trait Bus {
    fn read(&mut self, addr: u16) -> u8;
    fn write(&mut self, addr: u16, val: u8);
    fn io_read(&mut self, port: u16) -> u8;
    fn io_write(&mut self, port: u16, val: u8);
}

// Flag bit masks.
const CF: u8 = 0x01; // carry
const NF: u8 = 0x02; // add/subtract
const PF: u8 = 0x04; // parity / overflow (a.k.a. VF)
const F3: u8 = 0x08; // undocumented, copy of bit 3
const HF: u8 = 0x10; // half carry
const F5: u8 = 0x20; // undocumented, copy of bit 5
const ZF: u8 = 0x40; // zero
const SF: u8 = 0x80; // sign

/// Base T-state cost of every unprefixed opcode. Conditional extras
/// (taken branches, block repeats) are added at execution time; the
/// four prefix bytes (CB/DD/ED/FD) are entered as 0 and charged in
/// their own handlers.
#[rustfmt::skip]
const MAIN_TS: [u8; 256] = [
//  0   1   2   3   4   5   6   7   8   9   A   B   C   D   E   F
    4, 10,  7,  6,  4,  4,  7,  4,  4, 11,  7,  6,  4,  4,  7,  4, // 00
    8, 10,  7,  6,  4,  4,  7,  4, 12, 11,  7,  6,  4,  4,  7,  4, // 10
    7, 10, 16,  6,  4,  4,  7,  4,  7, 11, 16,  6,  4,  4,  7,  4, // 20
    7, 10, 13,  6, 11, 11, 10,  4,  7, 11, 13,  6,  4,  4,  7,  4, // 30
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // 40
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // 50
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // 60
    7,  7,  7,  7,  7,  7,  4,  7,  4,  4,  4,  4,  4,  4,  7,  4, // 70
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // 80
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // 90
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // A0
    4,  4,  4,  4,  4,  4,  7,  4,  4,  4,  4,  4,  4,  4,  7,  4, // B0
    5, 10, 10, 10, 10, 11,  7, 11,  5, 10, 10,  0, 10, 17,  7, 11, // C0 (CB=0)
    5, 10, 10, 11, 10, 11,  7, 11,  5,  4, 10, 11, 10,  0,  7, 11, // D0 (DD=0)
    5, 10, 10, 19, 10, 11,  7, 11,  5,  4, 10,  4, 10,  0,  7, 11, // E0 (ED=0)
    5, 10, 10,  4, 10, 11,  7, 11,  5,  6, 10,  4, 10,  0,  7, 11, // F0 (FD=0)
];

/// Which index register a DD/FD prefix selects.
#[derive(Clone, Copy, PartialEq)]
enum Idx {
    Hl,
    Ix,
    Iy,
}

pub struct Cpu {
    // Main register file. Flags live in `f`.
    pub a: u8, pub f: u8,
    pub b: u8, pub c: u8,
    pub d: u8, pub e: u8,
    pub h: u8, pub l: u8,
    // Alternate register file.
    pub a_: u8, pub f_: u8,
    pub b_: u8, pub c_: u8,
    pub d_: u8, pub e_: u8,
    pub h_: u8, pub l_: u8,
    // Specials.
    pub ix: u16,
    pub iy: u16,
    pub sp: u16,
    pub pc: u16,
    pub i: u8,
    pub r: u8,

    pub iff1: bool,
    pub iff2: bool,
    pub im: u8,
    pub halted: bool,
    /// EI delays interrupt acceptance by one instruction.
    ei_pending: bool,

    /// Running T-state counter (wraps each frame in the machine loop).
    pub tstates: u64,

    /// Precomputed sign/zero/parity flag table for 8-bit results.
    sz53p: [u8; 256],
}

impl Cpu {
    pub fn new() -> Self {
        let mut sz53p = [0u8; 256];
        for i in 0..256usize {
            let mut bits = 0;
            for b in 0..8 {
                bits += (i >> b) & 1;
            }
            let p = if bits & 1 == 0 { PF } else { 0 };
            let base = (i as u8) & (SF | F5 | F3);
            let z = if i == 0 { ZF } else { 0 };
            sz53p[i] = base | z | p;
        }
        Cpu {
            a: 0xff, f: 0xff, b: 0, c: 0, d: 0, e: 0, h: 0, l: 0,
            a_: 0, f_: 0, b_: 0, c_: 0, d_: 0, e_: 0, h_: 0, l_: 0,
            ix: 0, iy: 0, sp: 0xffff, pc: 0, i: 0, r: 0,
            iff1: false, iff2: false, im: 0, halted: false, ei_pending: false,
            tstates: 0,
            sz53p,
        }
    }

    /// Power-on / reset state.
    pub fn reset(&mut self) {
        self.pc = 0;
        self.i = 0;
        self.r = 0;
        self.iff1 = false;
        self.iff2 = false;
        self.im = 0;
        self.halted = false;
        self.ei_pending = false;
    }

    // ----- 16-bit register pair accessors -------------------------------

    fn bc(&self) -> u16 { (self.b as u16) << 8 | self.c as u16 }
    fn de(&self) -> u16 { (self.d as u16) << 8 | self.e as u16 }
    fn hl(&self) -> u16 { (self.h as u16) << 8 | self.l as u16 }
    fn af(&self) -> u16 { (self.a as u16) << 8 | self.f as u16 }
    fn set_bc(&mut self, v: u16) { self.b = (v >> 8) as u8; self.c = v as u8; }
    fn set_de(&mut self, v: u16) { self.d = (v >> 8) as u8; self.e = v as u8; }
    fn set_hl(&mut self, v: u16) { self.h = (v >> 8) as u8; self.l = v as u8; }
    fn set_af(&mut self, v: u16) { self.a = (v >> 8) as u8; self.f = v as u8; }

    // ----- memory / fetch helpers ---------------------------------------

    fn read(&mut self, bus: &mut impl Bus, addr: u16) -> u8 { bus.read(addr) }
    fn write(&mut self, bus: &mut impl Bus, addr: u16, v: u8) { bus.write(addr, v); }

    fn fetch(&mut self, bus: &mut impl Bus) -> u8 {
        let op = bus.read(self.pc);
        self.pc = self.pc.wrapping_add(1);
        self.inc_r();
        op
    }

    fn fetch16(&mut self, bus: &mut impl Bus) -> u16 {
        let lo = self.read(bus, self.pc) as u16;
        self.pc = self.pc.wrapping_add(1);
        let hi = self.read(bus, self.pc) as u16;
        self.pc = self.pc.wrapping_add(1);
        hi << 8 | lo
    }

    fn imm(&mut self, bus: &mut impl Bus) -> u8 {
        let v = self.read(bus, self.pc);
        self.pc = self.pc.wrapping_add(1);
        v
    }

    /// Bit 7 of R is preserved; only the low 7 bits increment.
    fn inc_r(&mut self) {
        self.r = (self.r & 0x80) | (self.r.wrapping_add(1) & 0x7f);
    }

    fn push16(&mut self, bus: &mut impl Bus, v: u16) {
        self.sp = self.sp.wrapping_sub(1);
        self.write(bus, self.sp, (v >> 8) as u8);
        self.sp = self.sp.wrapping_sub(1);
        self.write(bus, self.sp, v as u8);
    }

    fn pop16(&mut self, bus: &mut impl Bus) -> u16 {
        let lo = self.read(bus, self.sp) as u16;
        self.sp = self.sp.wrapping_add(1);
        let hi = self.read(bus, self.sp) as u16;
        self.sp = self.sp.wrapping_add(1);
        hi << 8 | lo
    }

    // ----- maskable interrupt -------------------------------------------

    /// Assert /INT for one instruction boundary. Called by the machine at
    /// the start of each frame. Honours IFF1 and the EI one-instruction
    /// delay. Only IM1 (used by the Spectrum ROM) and IM0 (treated as IM1)
    /// and IM2 are handled.
    pub fn interrupt(&mut self, bus: &mut impl Bus) {
        if !self.iff1 || self.ei_pending {
            return;
        }
        if self.halted {
            self.halted = false;
            self.pc = self.pc.wrapping_add(1);
        }
        self.iff1 = false;
        self.iff2 = false;
        self.inc_r();
        self.push16(bus, self.pc);
        match self.im {
            2 => {
                let vector = ((self.i as u16) << 8) | 0xff;
                let lo = self.read(bus, vector) as u16;
                let hi = self.read(bus, vector.wrapping_add(1)) as u16;
                self.pc = hi << 8 | lo;
                self.tstates += 19;
            }
            _ => {
                // IM0 on the Spectrum bus reads 0xFF => RST 38h, same as IM1.
                self.pc = 0x0038;
                self.tstates += 13;
            }
        }
    }

    // ----- ALU primitives (all set flags in self.f) ---------------------

    fn add8(&mut self, b: u8, carry: u8) {
        let a = self.a;
        let res16 = a as u16 + b as u16 + carry as u16;
        let res = res16 as u8;
        let half = (a & 0x0f) + (b & 0x0f) + carry;
        let mut f = res & (SF | F5 | F3);
        if res == 0 { f |= ZF; }
        if half & 0x10 != 0 { f |= HF; }
        // overflow: signs of operands equal, result sign differs
        if ((a ^ b) & 0x80 == 0) && ((a ^ res) & 0x80 != 0) { f |= PF; }
        if res16 & 0x100 != 0 { f |= CF; }
        self.a = res;
        self.f = f;
    }

    fn sub8(&mut self, b: u8, carry: u8) {
        let a = self.a;
        let res16 = (a as i16) - (b as i16) - (carry as i16);
        let res = res16 as u8;
        let half = (a & 0x0f) as i16 - (b & 0x0f) as i16 - carry as i16;
        let mut f = NF | (res & (SF | F5 | F3));
        if res == 0 { f |= ZF; }
        if half & 0x10 != 0 { f |= HF; }
        if ((a ^ b) & 0x80 != 0) && ((a ^ res) & 0x80 != 0) { f |= PF; }
        if res16 & 0x100 != 0 { f |= CF; }
        self.a = res;
        self.f = f;
    }

    fn cp8(&mut self, b: u8) {
        // Like SUB but discards result; F3/F5 come from the operand.
        let a = self.a;
        let res16 = (a as i16) - (b as i16);
        let res = res16 as u8;
        let half = (a & 0x0f) as i16 - (b & 0x0f) as i16;
        let mut f = NF | (res & SF) | (b & (F5 | F3));
        if res == 0 { f |= ZF; }
        if half & 0x10 != 0 { f |= HF; }
        if ((a ^ b) & 0x80 != 0) && ((a ^ res) & 0x80 != 0) { f |= PF; }
        if res16 & 0x100 != 0 { f |= CF; }
        self.f = f;
    }

    fn and8(&mut self, b: u8) {
        self.a &= b;
        self.f = self.sz53p[self.a as usize] | HF;
    }
    fn or8(&mut self, b: u8) {
        self.a |= b;
        self.f = self.sz53p[self.a as usize];
    }
    fn xor8(&mut self, b: u8) {
        self.a ^= b;
        self.f = self.sz53p[self.a as usize];
    }

    fn inc8(&mut self, v: u8) -> u8 {
        let res = v.wrapping_add(1);
        let mut f = self.f & CF; // carry preserved
        f |= res & (SF | F5 | F3);
        if res == 0 { f |= ZF; }
        if res & 0x0f == 0 { f |= HF; }
        if v == 0x7f { f |= PF; }
        self.f = f;
        res
    }
    fn dec8(&mut self, v: u8) -> u8 {
        let res = v.wrapping_sub(1);
        let mut f = (self.f & CF) | NF;
        f |= res & (SF | F5 | F3);
        if res == 0 { f |= ZF; }
        if res & 0x0f == 0x0f { f |= HF; }
        if v == 0x80 { f |= PF; }
        self.f = f;
        res
    }

    fn add16(&mut self, a: u16, b: u16) -> u16 {
        let res = a as u32 + b as u32;
        let mut f = self.f & (SF | ZF | PF);
        f |= ((res >> 8) as u8) & (F5 | F3);
        if (a & 0x0fff) + (b & 0x0fff) > 0x0fff { f |= HF; }
        if res & 0x10000 != 0 { f |= CF; }
        self.f = f;
        res as u16
    }
    fn adc16(&mut self, b: u16) {
        let a = self.hl();
        let carry = (self.f & CF) as u32;
        let res = a as u32 + b as u32 + carry;
        let r = res as u16;
        let mut f = ((r >> 8) as u8) & (SF | F5 | F3);
        if r == 0 { f |= ZF; }
        if (a & 0x0fff) + (b & 0x0fff) + carry as u16 > 0x0fff { f |= HF; }
        if ((a ^ b) & 0x8000 == 0) && ((a ^ r) & 0x8000 != 0) { f |= PF; }
        if res & 0x10000 != 0 { f |= CF; }
        self.set_hl(r);
        self.f = f;
    }
    fn sbc16(&mut self, b: u16) {
        let a = self.hl();
        let carry = (self.f & CF) as i32;
        let res = a as i32 - b as i32 - carry;
        let r = res as u16;
        let mut f = NF | (((r >> 8) as u8) & (SF | F5 | F3));
        if r == 0 { f |= ZF; }
        if (a & 0x0fff) as i32 - (b & 0x0fff) as i32 - carry < 0 { f |= HF; }
        if ((a ^ b) & 0x8000 != 0) && ((a ^ r) & 0x8000 != 0) { f |= PF; }
        if res & 0x10000 != 0 { f |= CF; }
        self.set_hl(r);
        self.f = f;
    }

    fn daa(&mut self) {
        let a = self.a;
        let mut correction = 0u8;
        let mut carry = self.f & CF;
        if (self.f & HF != 0) || (a & 0x0f) > 9 {
            correction |= 0x06;
        }
        if carry != 0 || a > 0x99 {
            correction |= 0x60;
            carry = CF;
        }
        let res = if self.f & NF != 0 {
            a.wrapping_sub(correction)
        } else {
            a.wrapping_add(correction)
        };
        let half = if self.f & NF != 0 {
            (self.f & HF != 0) && (a & 0x0f) < 6
        } else {
            (a & 0x0f) > 9
        };
        let mut f = self.f & NF;
        f |= carry;
        if half { f |= HF; }
        f |= self.sz53p[res as usize];
        self.a = res;
        self.f = f;
    }

    // rotates / shifts operating on a value, returning the result.
    fn rlc(&mut self, v: u8) -> u8 {
        let carry = v >> 7;
        let res = (v << 1) | carry;
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn rrc(&mut self, v: u8) -> u8 {
        let carry = v & 1;
        let res = (v >> 1) | (carry << 7);
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn rl(&mut self, v: u8) -> u8 {
        let carry = v >> 7;
        let res = (v << 1) | (self.f & CF);
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn rr(&mut self, v: u8) -> u8 {
        let carry = v & 1;
        let res = (v >> 1) | ((self.f & CF) << 7);
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn sla(&mut self, v: u8) -> u8 {
        let carry = v >> 7;
        let res = v << 1;
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn sra(&mut self, v: u8) -> u8 {
        let carry = v & 1;
        let res = (v >> 1) | (v & 0x80);
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn sll(&mut self, v: u8) -> u8 {
        // undocumented: shift left, bit 0 set to 1
        let carry = v >> 7;
        let res = (v << 1) | 1;
        self.f = self.sz53p[res as usize] | carry;
        res
    }
    fn srl(&mut self, v: u8) -> u8 {
        let carry = v & 1;
        let res = v >> 1;
        self.f = self.sz53p[res as usize] | carry;
        res
    }

    fn bit(&mut self, bitnum: u8, v: u8) {
        let mut f = (self.f & CF) | HF;
        f |= v & (F5 | F3);
        if v & (1 << bitnum) == 0 {
            f |= ZF | PF;
        }
        if bitnum == 7 && v & 0x80 != 0 {
            f |= SF;
        }
        self.f = f;
    }

    // Accumulator rotates (A-specific flag behaviour).
    fn rlca(&mut self) {
        let carry = self.a >> 7;
        self.a = (self.a << 1) | carry;
        self.f = (self.f & (SF | ZF | PF)) | carry | (self.a & (F5 | F3));
    }
    fn rrca(&mut self) {
        let carry = self.a & 1;
        self.a = (self.a >> 1) | (carry << 7);
        self.f = (self.f & (SF | ZF | PF)) | carry | (self.a & (F5 | F3));
    }
    fn rla(&mut self) {
        let carry = self.a >> 7;
        self.a = (self.a << 1) | (self.f & CF);
        self.f = (self.f & (SF | ZF | PF)) | carry | (self.a & (F5 | F3));
    }
    fn rra(&mut self) {
        let carry = self.a & 1;
        self.a = (self.a >> 1) | ((self.f & CF) << 7);
        self.f = (self.f & (SF | ZF | PF)) | carry | (self.a & (F5 | F3));
    }

    // ----- register-slot access under an index prefix -------------------
    //
    // `sub_hl` is true when H/L should be read as IXH/IXL (i.e. prefixed
    // *and* the instruction does not touch (IX+d)). `mem` is the resolved
    // (IX+d)/(HL) address for the memory slot (index 6).

    fn get_r(&mut self, bus: &mut impl Bus, idx: u8, sub: Idx, mem: u16) -> u8 {
        match idx {
            0 => self.b,
            1 => self.c,
            2 => self.d,
            3 => self.e,
            4 => match sub { Idx::Hl => self.h, Idx::Ix => (self.ix >> 8) as u8, Idx::Iy => (self.iy >> 8) as u8 },
            5 => match sub { Idx::Hl => self.l, Idx::Ix => self.ix as u8, Idx::Iy => self.iy as u8 },
            6 => self.read(bus, mem),
            7 => self.a,
            _ => unreachable!(),
        }
    }

    fn set_r(&mut self, bus: &mut impl Bus, idx: u8, sub: Idx, mem: u16, v: u8) {
        match idx {
            0 => self.b = v,
            1 => self.c = v,
            2 => self.d = v,
            3 => self.e = v,
            4 => match sub {
                Idx::Hl => self.h = v,
                Idx::Ix => self.ix = (self.ix & 0x00ff) | (v as u16) << 8,
                Idx::Iy => self.iy = (self.iy & 0x00ff) | (v as u16) << 8,
            },
            5 => match sub {
                Idx::Hl => self.l = v,
                Idx::Ix => self.ix = (self.ix & 0xff00) | v as u16,
                Idx::Iy => self.iy = (self.iy & 0xff00) | v as u16,
            },
            6 => self.write(bus, mem, v),
            7 => self.a = v,
            _ => unreachable!(),
        }
    }

    // rp[] table (BC, DE, HL/IX/IY, SP) get/set.
    fn get_rp(&self, p: u8, idx: Idx) -> u16 {
        match p {
            0 => self.bc(),
            1 => self.de(),
            2 => self.idx16(idx),
            3 => self.sp,
            _ => unreachable!(),
        }
    }
    fn set_rp(&mut self, p: u8, idx: Idx, v: u16) {
        match p {
            0 => self.set_bc(v),
            1 => self.set_de(v),
            2 => self.set_idx16(idx, v),
            3 => self.sp = v,
            _ => unreachable!(),
        }
    }
    // rp2[] table (BC, DE, HL/IX/IY, AF).
    fn get_rp2(&self, p: u8, idx: Idx) -> u16 {
        match p {
            0 => self.bc(),
            1 => self.de(),
            2 => self.idx16(idx),
            3 => self.af(),
            _ => unreachable!(),
        }
    }
    fn set_rp2(&mut self, p: u8, idx: Idx, v: u16) {
        match p {
            0 => self.set_bc(v),
            1 => self.set_de(v),
            2 => self.set_idx16(idx, v),
            3 => self.set_af(v),
            _ => unreachable!(),
        }
    }

    fn idx16(&self, idx: Idx) -> u16 {
        match idx { Idx::Hl => self.hl(), Idx::Ix => self.ix, Idx::Iy => self.iy }
    }
    fn set_idx16(&mut self, idx: Idx, v: u16) {
        match idx { Idx::Hl => self.set_hl(v), Idx::Ix => self.ix = v, Idx::Iy => self.iy = v }
    }

    fn cond(&self, y: u8) -> bool {
        match y {
            0 => self.f & ZF == 0,
            1 => self.f & ZF != 0,
            2 => self.f & CF == 0,
            3 => self.f & CF != 0,
            4 => self.f & PF == 0,
            5 => self.f & PF != 0,
            6 => self.f & SF == 0,
            7 => self.f & SF != 0,
            _ => unreachable!(),
        }
    }

    fn alu(&mut self, y: u8, v: u8) {
        match y {
            0 => self.add8(v, 0),
            1 => self.add8(v, self.f & CF),
            2 => self.sub8(v, 0),
            3 => self.sub8(v, self.f & CF),
            4 => self.and8(v),
            5 => self.xor8(v),
            6 => self.or8(v),
            7 => self.cp8(v),
            _ => unreachable!(),
        }
    }

    fn rot(&mut self, y: u8, v: u8) -> u8 {
        match y {
            0 => self.rlc(v),
            1 => self.rrc(v),
            2 => self.rl(v),
            3 => self.rr(v),
            4 => self.sla(v),
            5 => self.sra(v),
            6 => self.sll(v),
            7 => self.srl(v),
            _ => unreachable!(),
        }
    }

    // ----- main step ----------------------------------------------------

    /// Execute one instruction, returning T-states consumed.
    pub fn step(&mut self, bus: &mut impl Bus) -> u64 {
        let start = self.tstates;
        let clear_ei = self.ei_pending;

        if self.halted {
            // HALT executes NOPs until an interrupt arrives.
            self.tstates += 4;
            self.inc_r();
            return self.tstates - start;
        }

        let op = self.fetch(bus);
        match op {
            0xdd => self.prefixed(bus, Idx::Ix),
            0xfd => self.prefixed(bus, Idx::Iy),
            0xcb => self.exec_cb(bus, Idx::Hl, 0),
            0xed => self.exec_ed(bus),
            _ => {
                self.tstates += MAIN_TS[op as usize] as u64;
                self.exec_main(bus, op, Idx::Hl);
            }
        }

        if clear_ei {
            self.ei_pending = false;
        }
        self.tstates - start
    }

    /// Handle a DD/FD prefix: read the real opcode and dispatch, mapping
    /// HL→IX/IY and (HL)→(IX+d)/(IY+d) as appropriate.
    fn prefixed(&mut self, bus: &mut impl Bus, idx: Idx) {
        let op = self.fetch(bus);
        if op == 0xcb {
            // DDCB/FDCB: displacement then sub-opcode.
            let d = self.imm(bus) as i8;
            let base = self.idx16(idx);
            let mem = base.wrapping_add(d as u16);
            let sub = self.fetch(bus);
            self.exec_ddcb(bus, mem, sub);
            return;
        }
        if op == 0xdd || op == 0xfd || op == 0xed {
            // Consecutive prefixes: the last one wins; the leading DD/FD is
            // effectively a 4 T-state NOP. Re-dispatch.
            self.tstates += 4;
            match op {
                0xdd => self.prefixed(bus, Idx::Ix),
                0xfd => self.prefixed(bus, Idx::Iy),
                0xed => self.exec_ed(bus),
                _ => unreachable!(),
            }
            return;
        }
        // Charge prefix (4) + base cost; DD-specific adjustments are folded
        // into exec_main via the timing tweaks below.
        self.tstates += 4 + MAIN_TS[op as usize] as u64;
        self.exec_main(bus, op, idx);
    }

    /// The bulk of the unprefixed (and DD/FD-mapped) instruction set.
    fn exec_main(&mut self, bus: &mut impl Bus, op: u8, idx: Idx) {
        let x = op >> 6;
        let y = (op >> 3) & 7;
        let z = op & 7;
        let p = y >> 1;
        let q = y & 1;

        // Decide whether this opcode touches the (HL)/(IX+d) memory slot,
        // which determines both displacement reading and H/L substitution.
        let uses_mem = match x {
            0 => y == 6 && (z == 4 || z == 5 || z == 6),
            1 => (y == 6) ^ (z == 6), // LD r,(HL)/LD (HL),r, but not HALT
            2 => z == 6,
            _ => false,
        };
        let prefixed = idx != Idx::Hl;
        let (sub, mem, extra) = if uses_mem && prefixed {
            let d = self.imm(bus) as i8;
            let base = self.idx16(idx);
            // (IX+d): H/L stay real; add the index-addressing time.
            (Idx::Hl, base.wrapping_add(d as u16), disp_extra(x, z))
        } else if uses_mem {
            (Idx::Hl, self.hl(), 0)
        } else {
            (idx, 0, 0)
        };
        self.tstates += extra;

        match x {
            0 => match z {
                0 => match y {
                    0 => {} // NOP
                    1 => { // EX AF,AF'
                        std::mem::swap(&mut self.a, &mut self.a_);
                        std::mem::swap(&mut self.f, &mut self.f_);
                    }
                    2 => { // DJNZ d
                        let d = self.imm(bus) as i8;
                        self.b = self.b.wrapping_sub(1);
                        if self.b != 0 {
                            self.pc = self.pc.wrapping_add(d as u16);
                            self.tstates += 5;
                        }
                    }
                    3 => { // JR d
                        let d = self.imm(bus) as i8;
                        self.pc = self.pc.wrapping_add(d as u16);
                    }
                    _ => { // JR cc,d  (y = 4..7)
                        let d = self.imm(bus) as i8;
                        if self.cond(y - 4) {
                            self.pc = self.pc.wrapping_add(d as u16);
                            self.tstates += 5;
                        }
                    }
                },
                1 => {
                    if q == 0 { // LD rp,nn
                        let nn = self.fetch16(bus);
                        self.set_rp(p, idx, nn);
                    } else { // ADD HL,rp
                        let a = self.idx16(idx);
                        let b = self.get_rp(p, idx);
                        let r = self.add16(a, b);
                        self.set_idx16(idx, r);
                    }
                }
                2 => match (q, p) {
                    (0, 0) => { let a = self.bc(); self.write(bus, a, self.a); }      // LD (BC),A
                    (0, 1) => { let a = self.de(); self.write(bus, a, self.a); }      // LD (DE),A
                    (0, 2) => { let nn = self.fetch16(bus); let v = self.idx16(idx);  // LD (nn),HL
                                self.write(bus, nn, v as u8);
                                self.write(bus, nn.wrapping_add(1), (v >> 8) as u8); }
                    (0, 3) => { let nn = self.fetch16(bus); self.write(bus, nn, self.a); } // LD (nn),A
                    (1, 0) => { let a = self.bc(); self.a = self.read(bus, a); }      // LD A,(BC)
                    (1, 1) => { let a = self.de(); self.a = self.read(bus, a); }      // LD A,(DE)
                    (1, 2) => { let nn = self.fetch16(bus);                           // LD HL,(nn)
                                let lo = self.read(bus, nn) as u16;
                                let hi = self.read(bus, nn.wrapping_add(1)) as u16;
                                self.set_idx16(idx, hi << 8 | lo); }
                    (1, 3) => { let nn = self.fetch16(bus); self.a = self.read(bus, nn); } // LD A,(nn)
                    _ => unreachable!(),
                },
                3 => { // INC/DEC rp
                    let v = self.get_rp(p, idx);
                    let v = if q == 0 { v.wrapping_add(1) } else { v.wrapping_sub(1) };
                    self.set_rp(p, idx, v);
                }
                4 => { let v = self.get_r(bus, y, sub, mem); let r = self.inc8(v); self.set_r(bus, y, sub, mem, r); } // INC r
                5 => { let v = self.get_r(bus, y, sub, mem); let r = self.dec8(v); self.set_r(bus, y, sub, mem, r); } // DEC r
                6 => { let n = self.imm(bus); self.set_r(bus, y, sub, mem, n); } // LD r,n
                7 => match y {
                    0 => self.rlca(),
                    1 => self.rrca(),
                    2 => self.rla(),
                    3 => self.rra(),
                    4 => self.daa(),
                    5 => { self.a = !self.a; // CPL
                           self.f = (self.f & (SF | ZF | PF | CF)) | HF | NF | (self.a & (F5 | F3)); }
                    6 => { // SCF
                        self.f = (self.f & (SF | ZF | PF)) | CF | (self.a & (F5 | F3));
                    }
                    7 => { // CCF
                        let carry = self.f & CF;
                        self.f = (self.f & (SF | ZF | PF)) | (carry << 4) | (carry ^ CF) | (self.a & (F5 | F3));
                    }
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            },
            1 => {
                if y == 6 && z == 6 { // HALT
                    self.halted = true;
                    self.pc = self.pc.wrapping_sub(1);
                } else { // LD r,r'
                    // `sub` already encodes the correct rule: it is Idx::Hl
                    // whenever (IX+d)/(IY+d) memory is used (so the register
                    // side stays real H/L), and the index otherwise (so e.g.
                    // LD IXH,IXL works). get_r/set_r treat index 6 as memory
                    // regardless of `sub`.
                    let v = self.get_r(bus, z, sub, mem);
                    self.set_r(bus, y, sub, mem, v);
                }
            }
            2 => { let v = self.get_r(bus, z, sub, mem); self.alu(y, v); } // ALU A,r
            3 => match z {
                0 => { // RET cc
                    if self.cond(y) {
                        self.pc = self.pop16(bus);
                        self.tstates += 6;
                    }
                }
                1 => {
                    if q == 0 { // POP rp2
                        let v = self.pop16(bus);
                        self.set_rp2(p, idx, v);
                    } else { match p {
                        0 => self.pc = self.pop16(bus),               // RET
                        1 => { // EXX
                            std::mem::swap(&mut self.b, &mut self.b_);
                            std::mem::swap(&mut self.c, &mut self.c_);
                            std::mem::swap(&mut self.d, &mut self.d_);
                            std::mem::swap(&mut self.e, &mut self.e_);
                            std::mem::swap(&mut self.h, &mut self.h_);
                            std::mem::swap(&mut self.l, &mut self.l_);
                        }
                        2 => self.pc = self.idx16(idx),               // JP (HL)/(IX)/(IY)
                        3 => self.sp = self.idx16(idx),               // LD SP,HL
                        _ => unreachable!(),
                    }}
                }
                2 => { let nn = self.fetch16(bus); if self.cond(y) { self.pc = nn; } } // JP cc,nn
                3 => match y {
                    0 => { let nn = self.fetch16(bus); self.pc = nn; }   // JP nn
                    1 => unreachable!(),                                 // CB handled earlier
                    2 => { let n = self.imm(bus); let port = (self.a as u16) << 8 | n as u16; // OUT (n),A
                           bus.io_write(port, self.a); }
                    3 => { let n = self.imm(bus); let port = (self.a as u16) << 8 | n as u16; // IN A,(n)
                           self.a = bus.io_read(port); }
                    4 => { // EX (SP),HL/IX/IY
                        let lo = self.read(bus, self.sp) as u16;
                        let hi = self.read(bus, self.sp.wrapping_add(1)) as u16;
                        let v = self.idx16(idx);
                        self.write(bus, self.sp, v as u8);
                        self.write(bus, self.sp.wrapping_add(1), (v >> 8) as u8);
                        self.set_idx16(idx, hi << 8 | lo);
                    }
                    5 => { // EX DE,HL (unaffected by prefix)
                        std::mem::swap(&mut self.d, &mut self.h);
                        std::mem::swap(&mut self.e, &mut self.l);
                    }
                    6 => { self.iff1 = false; self.iff2 = false; }      // DI
                    7 => { self.iff1 = true; self.iff2 = true; self.ei_pending = true; } // EI
                    _ => unreachable!(),
                },
                4 => { // CALL cc,nn
                    let nn = self.fetch16(bus);
                    if self.cond(y) {
                        self.push16(bus, self.pc);
                        self.pc = nn;
                        self.tstates += 7;
                    }
                }
                5 => {
                    if q == 0 { // PUSH rp2
                        let v = self.get_rp2(p, idx);
                        self.push16(bus, v);
                    } else { // CALL nn (p==0); DD/ED/FD handled before reaching here
                        let nn = self.fetch16(bus);
                        self.push16(bus, self.pc);
                        self.pc = nn;
                    }
                }
                6 => { let n = self.imm(bus); self.alu(y, n); }         // ALU A,n
                7 => { // RST
                    self.push16(bus, self.pc);
                    self.pc = (y as u16) * 8;
                }
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    }

    // ----- CB-prefixed (rotate/shift/bit) -------------------------------

    fn exec_cb(&mut self, bus: &mut impl Bus, _idx: Idx, _disp: u16) {
        let op = self.fetch(bus);
        let x = op >> 6;
        let y = (op >> 3) & 7;
        let z = op & 7;
        let is_mem = z == 6;
        let mem = self.hl();
        // timing
        self.tstates += match (x, is_mem) {
            (1, true) => 12,  // BIT n,(HL)
            (_, true) => 15,  // RES/SET/rot (HL)
            _ => 8,
        };
        match x {
            0 => { // rot/shift
                let v = if is_mem { self.read(bus, mem) } else { self.get_r(bus, z, Idx::Hl, mem) };
                let r = self.rot(y, v);
                if is_mem { self.write(bus, mem, r); } else { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            1 => { // BIT
                let v = if is_mem { self.read(bus, mem) } else { self.get_r(bus, z, Idx::Hl, mem) };
                self.bit(y, v);
                if is_mem {
                    // (HL) BIT: F3/F5 come from high byte of address (MEMPTR).
                    self.f = (self.f & !(F5 | F3)) | ((mem >> 8) as u8 & (F5 | F3));
                }
            }
            2 => { // RES
                let v = if is_mem { self.read(bus, mem) } else { self.get_r(bus, z, Idx::Hl, mem) };
                let r = v & !(1 << y);
                if is_mem { self.write(bus, mem, r); } else { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            3 => { // SET
                let v = if is_mem { self.read(bus, mem) } else { self.get_r(bus, z, Idx::Hl, mem) };
                let r = v | (1 << y);
                if is_mem { self.write(bus, mem, r); } else { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            _ => unreachable!(),
        }
    }

    /// DDCB / FDCB: operate on (IX+d)/(IY+d). The undocumented forms also
    /// copy the result into register `z` (except z==6).
    fn exec_ddcb(&mut self, bus: &mut impl Bus, mem: u16, op: u8) {
        let x = op >> 6;
        let y = (op >> 3) & 7;
        let z = op & 7;
        self.tstates += if x == 1 { 20 } else { 23 };
        let v = self.read(bus, mem);
        match x {
            0 => {
                let r = self.rot(y, v);
                self.write(bus, mem, r);
                if z != 6 { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            1 => {
                self.bit(y, v);
                self.f = (self.f & !(F5 | F3)) | ((mem >> 8) as u8 & (F5 | F3));
            }
            2 => {
                let r = v & !(1 << y);
                self.write(bus, mem, r);
                if z != 6 { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            3 => {
                let r = v | (1 << y);
                self.write(bus, mem, r);
                if z != 6 { self.set_r(bus, z, Idx::Hl, mem, r); }
            }
            _ => unreachable!(),
        }
    }

    // ----- ED-prefixed --------------------------------------------------

    fn exec_ed(&mut self, bus: &mut impl Bus) {
        let op = self.fetch(bus);
        let x = op >> 6;
        let y = (op >> 3) & 7;
        let z = op & 7;
        let p = y >> 1;
        let q = y & 1;

        if x == 1 {
            match z {
                0 => { // IN r,(C)  (y==6 => IN (C), only sets flags)
                    let port = self.bc();
                    let v = bus.io_read(port);
                    self.f = self.sz53p[v as usize] | (self.f & CF);
                    if y != 6 { self.set_r(bus, y, Idx::Hl, 0, v); }
                    self.tstates += 12;
                }
                1 => { // OUT (C),r  (y==6 => OUT (C),0)
                    let port = self.bc();
                    let v = if y == 6 { 0 } else { self.get_r(bus, y, Idx::Hl, 0) };
                    bus.io_write(port, v);
                    self.tstates += 12;
                }
                2 => { // SBC/ADC HL,rp
                    let b = self.get_rp(p, Idx::Hl);
                    if q == 0 { self.sbc16(b); } else { self.adc16(b); }
                    self.tstates += 15;
                }
                3 => { // LD (nn),rp / LD rp,(nn)
                    let nn = self.fetch16(bus);
                    if q == 0 {
                        let v = self.get_rp(p, Idx::Hl);
                        self.write(bus, nn, v as u8);
                        self.write(bus, nn.wrapping_add(1), (v >> 8) as u8);
                    } else {
                        let lo = self.read(bus, nn) as u16;
                        let hi = self.read(bus, nn.wrapping_add(1)) as u16;
                        self.set_rp(p, Idx::Hl, hi << 8 | lo);
                    }
                    self.tstates += 20;
                }
                4 => { // NEG
                    let a = self.a;
                    self.a = 0;
                    self.sub8(a, 0);
                    self.tstates += 8;
                }
                5 => { // RETN / RETI
                    self.iff1 = self.iff2;
                    self.pc = self.pop16(bus);
                    self.tstates += 14;
                }
                6 => { // IM
                    self.im = match y & 3 { 0 | 1 => match y { 2 | 6 => 1, _ => 0 }, 2 => 1, 3 => 2, _ => 0 };
                    // Simpler mapping: y=0/4 -> IM0, y=2/6 -> IM1, y=3/7 -> IM2, y=1/5 -> IM0
                    self.im = match y { 0 | 1 | 4 | 5 => 0, 2 | 6 => 1, 3 | 7 => 2, _ => 0 };
                    self.tstates += 8;
                }
                7 => { match y {
                    0 => { self.i = self.a; self.tstates += 9; }          // LD I,A
                    1 => { self.r = self.a; self.tstates += 9; }          // LD R,A
                    2 => { // LD A,I
                        self.a = self.i;
                        self.f = self.sz53p[self.a as usize] | (self.f & CF) | if self.iff2 { PF } else { 0 };
                        self.f &= !PF; if self.iff2 { self.f |= PF; }
                        self.tstates += 9;
                    }
                    3 => { // LD A,R
                        self.a = self.r;
                        self.f = (self.f & CF) | (self.a & (SF | F5 | F3));
                        if self.a == 0 { self.f |= ZF; }
                        if self.iff2 { self.f |= PF; }
                        self.tstates += 9;
                    }
                    4 => { // RRD
                        let hl = self.hl();
                        let m = self.read(bus, hl);
                        let new_m = (m >> 4) | (self.a << 4);
                        self.a = (self.a & 0xf0) | (m & 0x0f);
                        self.write(bus, hl, new_m);
                        self.f = self.sz53p[self.a as usize] | (self.f & CF);
                        self.tstates += 18;
                    }
                    5 => { // RLD
                        let hl = self.hl();
                        let m = self.read(bus, hl);
                        let new_m = (m << 4) | (self.a & 0x0f);
                        self.a = (self.a & 0xf0) | (m >> 4);
                        self.write(bus, hl, new_m);
                        self.f = self.sz53p[self.a as usize] | (self.f & CF);
                        self.tstates += 18;
                    }
                    _ => { self.tstates += 8; } // NOP
                }}
                _ => unreachable!(),
            }
        } else if x == 2 && z <= 3 && y >= 4 {
            self.block(bus, y, z);
        } else {
            // Invalid ED opcode: behaves as a pair of NOPs (8 T-states).
            self.tstates += 8;
        }
    }

    /// Block instructions LDI/LDD/LDIR/LDDR, CPI…, INI…, OUTI….
    fn block(&mut self, bus: &mut impl Bus, y: u8, z: u8) {
        self.tstates += 16;
        let repeat;
        match z {
            0 => { // LDI/LDD/LDIR/LDDR
                let hl = self.hl();
                let de = self.de();
                let v = self.read(bus, hl);
                self.write(bus, de, v);
                let dir = if y & 1 == 0 { 1u16 } else { 0xffffu16 }; // even y=inc, odd y=dec
                self.set_hl(hl.wrapping_add(dir));
                self.set_de(de.wrapping_add(dir));
                let bc = self.bc().wrapping_sub(1);
                self.set_bc(bc);
                let n = self.a.wrapping_add(v);
                let mut f = self.f & (SF | ZF | CF);
                if n & 0x08 != 0 { f |= F3; }
                if n & 0x02 != 0 { f |= F5; }
                if bc != 0 { f |= PF; }
                self.f = f;
                repeat = y >= 6 && bc != 0;
            }
            1 => { // CPI/CPD/CPIR/CPDR
                let hl = self.hl();
                let v = self.read(bus, hl);
                let dir = if y & 1 == 0 { 1u16 } else { 0xffffu16 };
                self.set_hl(hl.wrapping_add(dir));
                let bc = self.bc().wrapping_sub(1);
                self.set_bc(bc);
                let result = self.a.wrapping_sub(v);
                let half = (self.a & 0x0f) < (v & 0x0f);
                let mut f = (self.f & CF) | NF;
                if result & SF != 0 { f |= SF; }
                if result == 0 { f |= ZF; }
                if half { f |= HF; }
                let n = result.wrapping_sub(if half { 1 } else { 0 });
                if n & 0x08 != 0 { f |= F3; }
                if n & 0x02 != 0 { f |= F5; }
                if bc != 0 { f |= PF; }
                self.f = f;
                repeat = y >= 6 && bc != 0 && result != 0;
            }
            2 => { // INI/IND/INIR/INDR
                let port = self.bc();
                let v = bus.io_read(port);
                let hl = self.hl();
                self.write(bus, hl, v);
                let dir = if y & 1 == 0 { 1u16 } else { 0xffffu16 };
                self.set_hl(hl.wrapping_add(dir));
                self.b = self.b.wrapping_sub(1);
                let mut f = self.sz53p[self.b as usize] & (SF | ZF | F5 | F3);
                if self.b == 0 { f |= ZF; }
                if v & 0x80 != 0 { f |= NF; }
                self.f = f; // (H/P/C undocumented details approximated)
                repeat = y >= 6 && self.b != 0;
            }
            3 => { // OUTI/OUTD/OTIR/OTDR
                let hl = self.hl();
                let v = self.read(bus, hl);
                self.b = self.b.wrapping_sub(1);
                let port = self.bc();
                bus.io_write(port, v);
                let dir = if y & 1 == 0 { 1u16 } else { 0xffffu16 };
                self.set_hl(hl.wrapping_add(dir));
                let mut f = self.sz53p[self.b as usize] & (SF | ZF | F5 | F3);
                if self.b == 0 { f |= ZF; }
                if v & 0x80 != 0 { f |= NF; }
                self.f = f;
                repeat = y >= 6 && self.b != 0;
            }
            _ => unreachable!(),
        }
        if repeat {
            self.pc = self.pc.wrapping_sub(2);
            self.tstates += 5;
        }
    }
}

/// Extra T-states for (IX+d)/(IY+d) memory addressing on top of prefix+base.
fn disp_extra(x: u8, z: u8) -> u64 {
    // INC/DEC (IX+d): base 11 + prefix 4 => needs +8 to reach 23.
    // LD r,(IX+d)/LD (IX+d),r/ALU (IX+d): base 7 + prefix 4 => +8 to reach 19.
    // LD (IX+d),n: base 10 + prefix 4 => +5 to reach 19.
    match (x, z) {
        (0, 4) | (0, 5) => 8, // INC/DEC (IX+d) -> 23
        (0, 6) => 5,          // LD (IX+d),n   -> 19
        _ => 8,               // LD/ALU (IX+d) -> 19
    }
}

