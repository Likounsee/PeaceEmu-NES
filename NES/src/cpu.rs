//! Initial Ricoh 2A03 CPU instruction interpreter.
//!
//! Implements a broad subset of official Ricoh 2A03/6502 instructions plus common
//! unofficial NOP encodings used by commercial software. Other unsupported opcodes
//! return errors rather than silently acting as NOPs. Interrupt entry and nominal
//! instruction cycles are modeled; bus-cycle-exact execution remains incomplete.

use crate::bus::CpuBus;
use core::fmt;

/// Processor status flag masks.
pub mod flags {
    /// Carry flag.
    pub const CARRY: u8 = 0x01;
    /// Zero flag.
    pub const ZERO: u8 = 0x02;
    /// Interrupt disable flag.
    pub const INTERRUPT_DISABLE: u8 = 0x04;
    /// Decimal mode flag; the 2A03 ignores decimal arithmetic.
    pub const DECIMAL: u8 = 0x08;
    /// Break bit in pushed status.
    pub const BREAK: u8 = 0x10;
    /// Unused status bit, kept set internally.
    pub const UNUSED: u8 = 0x20;
    /// Overflow flag.
    pub const OVERFLOW: u8 = 0x40;
    /// Negative flag.
    pub const NEGATIVE: u8 = 0x80;
}

/// CPU execution error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuError {
    /// Opcode has not been implemented.
    UnsupportedOpcode {
        /// Unimplemented opcode byte.
        opcode: u8,
        /// Address where the opcode was fetched.
        pc: u16,
    },
}
impl fmt::Display for CpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedOpcode { opcode, pc } => write!(f, "unsupported 2A03 opcode {opcode:#04X} at {pc:#06X}"),
        }
    }
}
impl std::error::Error for CpuError {}

/// Public CPU register snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CpuState {
    /// Accumulator.
    pub a: u8,
    /// X index register.
    pub x: u8,
    /// Y index register.
    pub y: u8,
    /// Stack pointer.
    pub sp: u8,
    /// Program counter.
    pub pc: u16,
    /// Processor status.
    pub status: u8,
}

/// Result of executing one instruction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StepResult {
    /// Instruction address.
    pub pc: u16,
    /// Opcode byte.
    pub opcode: u8,
    /// Nominal CPU cycles consumed.
    pub cycles: u8,
}

/// Ricoh 2A03 CPU state.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Cpu {
    state: CpuState,
    cycles: u64,
    // CLI, SEI and PLP are polled using the pre-instruction I mask.
    // RTI restores I early enough for its normal poll point.
    irq_poll_i_override: Option<bool>,
    // KIL/JAM unofficial opcodes halt the 2A03 until reset.
    jammed: bool,
    jam_opcode: u8,
    // Power-on stack state is unspecified; the first reset sequence decrements it to $FD.
    reset_seen: bool,
}
impl Default for Cpu {
    fn default() -> Self { Self::new() }
}
impl Cpu {
    /// Creates CPU state before reset-vector initialization.
    pub fn new() -> Self {
        Self { state: CpuState { a: 0, x: 0, y: 0, sp: 0xFD, pc: 0, status: flags::INTERRUPT_DISABLE | flags::UNUSED }, cycles: 0, irq_poll_i_override: None, jammed: false, jam_opcode: 0x02, reset_seen: false }
    }
    /// Returns the current registers and flags.
    pub fn state(&self) -> CpuState { self.state }
    /// Returns accumulated nominal CPU cycles.
    pub fn total_cycles(&self) -> u64 { self.cycles }
    /// Adds CPU stall cycles consumed by DMA or another bus-level device.
    pub fn add_stall_cycles(&mut self, cycles: u16) { self.cycles = self.cycles.saturating_add(u64::from(cycles)); }
    /// Sets the program counter; useful for reset initialization and unit tests.
    pub fn set_pc(&mut self, pc: u16) { self.state.pc = pc; }
    /// Performs the hardware reset sequence and loads the reset vector at $FFFC.
    pub fn reset(&mut self, bus: &mut CpuBus) {
        // A hardware reset preserves A/X/Y and the condition flags. It sets I
        // (and the always-high unused bit), decrements SP through the reset bus
        // sequence, and reloads the program counter from the reset vector.
        if !self.reset_seen {
            self.state.sp = 0;
            self.reset_seen = true;
        }
        self.state.status = (self.state.status | flags::INTERRUPT_DISABLE | flags::UNUSED) & !flags::BREAK;
        self.irq_poll_i_override = None;
        self.jammed = false;
        self.jam_opcode = 0x02;

        // The 2A03 reset sequence is seven bus cycles: two discarded reads,
        // three stack-page reads/decrements, then the reset vector. On a
        // power-on reset the initially unspecified SP is driven to $FD; later
        // resets decrement the live stack pointer by three instead of reloading it.
        // The reset sequence consumes seven CPU bus cycles. Keep the PPU/APU
        // startup epoch independent, but advance the shared CPU timeline so
        // mapper write filtering and $4017 parity match the real 2A03.
        let _ = bus.read(self.state.pc);
        let _ = bus.read(self.state.pc);
        for _ in 0..3 {
            let _ = bus.read(0x0100 | u16::from(self.state.sp));
            self.state.sp = self.state.sp.wrapping_sub(1);
        }
        self.state.pc = self.read_word(bus, 0xFFFC);
        for _ in 0..7 {
            bus.advance_cpu_cycle();
        }
        self.cycles = self.cycles.saturating_add(7);
    }

    /// Executes one instruction. Unsupported opcodes return an error.
    pub fn step(&mut self, bus: &mut CpuBus) -> Result<StepResult, CpuError> {
        let pc = self.state.pc;
        if self.jammed {
            // A jammed 2A03 keeps issuing reads at the locked PC address. This
            // is still a real CPU bus cycle: PPU/APU time advances and mapped
            // reads retain their normal side effects, while registers and
            // interrupt state remain frozen.
            let _ = bus.read(self.state.pc);
            self.cycles = self.cycles.saturating_add(1);
            return Ok(StepResult { pc, opcode: self.jam_opcode, cycles: 1 });
        }
        if bus.take_nmi_request() {
            // NMI supersedes the pending maskable-IRQ poll. In particular, do not
            // carry a pre-instruction I-mask sample into the NMI handler,
            // where I is set by interrupt entry.
            self.irq_poll_i_override = None;
            // Interrupt entry spends two cycles reading the next opcode address
            // before the stack writes. These reads matter for memory-mapped I/O.
            let _ = bus.read(self.state.pc);
            let _ = bus.read(self.state.pc);
            self.push(bus, (self.state.pc >> 8) as u8);
            self.push(bus, self.state.pc as u8);
            self.push(bus, (self.state.status | flags::UNUSED) & !flags::BREAK);
            self.set_flag(flags::INTERRUPT_DISABLE, true);
            self.state.pc = self.read_word(bus, 0xFFFA);
            bus.mark_interrupt_entry_completed();
            self.cycles = self.cycles.saturating_add(7);
            self.state.status |= flags::UNUSED;
            return Ok(StepResult { pc, opcode: 0xFF, cycles: 7 });
        }
        let irq_disabled_at_poll = self.irq_poll_i_override
            .take()
            .unwrap_or_else(|| self.flag(flags::INTERRUPT_DISABLE));
        if bus.irq_pending_at_cpu_poll() && !irq_disabled_at_poll {
            // IRQ/NMI entry has two discarded reads before pushing the return state.
            let _ = bus.read(self.state.pc);
            let _ = bus.read(self.state.pc);
            self.push(bus, (self.state.pc >> 8) as u8);
            self.push(bus, self.state.pc as u8);
            let vector = Self::select_interrupt_vector(bus, 0xFFFE);
            self.push(bus, (self.state.status | flags::UNUSED) & !flags::BREAK);
            self.set_flag(flags::INTERRUPT_DISABLE, true);
            self.state.pc = Self::read_interrupt_vector(bus, vector);
            bus.mark_interrupt_entry_completed();
            self.cycles = self.cycles.saturating_add(7);
            self.state.status |= flags::UNUSED;
            return Ok(StepResult { pc, opcode: 0xFE, cycles: 7 });
        }
        let opcode = self.fetch(bus);
        // The second cycle of implied instructions is a real read from the
        // next PC address. Keep it in bus order instead of letting Machine
        // advance this cycle only after the instruction has finished.
        if Self::has_implied_dummy_read(opcode) {
            let _ = bus.read(self.state.pc);
        }
        let cycles = match opcode {
            // Common stable unofficial NOPs. Addressed forms perform the read, and
            // absolute-X forms charge the page-cross penalty used by the 2A03.
            0xEA | 0x1A | 0x3A | 0x5A | 0x7A | 0xDA | 0xFA => 2,
            0x80 | 0x82 | 0x89 | 0xC2 | 0xE2 => { self.fetch(bus); 2 }
            0x04 | 0x44 | 0x64 => { let a = self.fetch(bus) as u16; let _ = bus.read(a); 3 }
            0x14 | 0x34 | 0x54 | 0x74 | 0xD4 | 0xF4 => {
                let base = self.fetch(bus);
                let _ = bus.read(base as u16);
                let a = base.wrapping_add(self.state.x) as u16;
                let _ = bus.read(a);
                4
            }
            0x0C => { let a = self.fetch_word(bus); let _ = bus.read(a); 4 }
            0x1C | 0x3C | 0x5C | 0x7C | 0xDC | 0xFC => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.x as u16);
                let _ = Self::read_indexed(bus, base, address);
                4 + u8::from(base & 0xFF00 != address & 0xFF00)
            }
            // Stable unofficial immediate operations, adapted to this interpreter's
            // register/flag helpers from established 2A03 opcode tables.
            0x0B | 0x2B => { // ANC #imm
                self.state.a &= self.fetch(bus);
                self.set_nz(self.state.a);
                self.set_flag(flags::CARRY, self.state.a & 0x80 != 0);
                2
            }
            0x4B => { // ALR #imm: AND followed by logical shift right.
                self.state.a &= self.fetch(bus);
                self.set_flag(flags::CARRY, self.state.a & 1 != 0);
                self.state.a >>= 1;
                self.set_nz(self.state.a);
                2
            }
            0x6B => { // ARR #imm: AND followed by rotate right through carry.
                self.state.a &= self.fetch(bus);
                self.state.a = (self.state.a >> 1)
                    | if self.flag(flags::CARRY) { 0x80 } else { 0 };
                self.set_nz(self.state.a);
                self.set_flag(flags::CARRY, self.state.a & 0x40 != 0);
                self.set_flag(flags::OVERFLOW, ((self.state.a >> 6) ^ (self.state.a >> 5)) & 1 != 0);
                2
            }
            0xCB => { // AXS #imm: X = (A & X) - imm.
                let lhs = self.state.a & self.state.x;
                let operand = self.fetch(bus);
                self.set_flag(flags::CARRY, lhs >= operand);
                self.state.x = lhs.wrapping_sub(operand);
                self.set_nz(self.state.x);
                2
            }
            0x8B => { // XAA #imm is unstable; model the commonly observed A & X & immediate form.
                self.state.a &= self.state.x & self.fetch(bus);
                self.set_nz(self.state.a);
                2
            }
            0xA9 => { let v = self.fetch(bus); self.state.a = v; self.set_nz(v); 2 }
            0xA5 => { let a = self.fetch(bus) as u16; let v = bus.read(a); self.state.a = v; self.set_nz(v); 3 }
            0xAD => { let a = self.fetch_word(bus); let v = bus.read(a); self.state.a = v; self.set_nz(v); 4 }
            0xB5 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; let v = bus.read(a); self.state.a = v; self.set_nz(v); 4 }
            0xBD => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); let v = Self::read_indexed(bus, base, a); self.state.a = v; self.set_nz(v); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xB9 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); let v = Self::read_indexed(bus, base, a); self.state.a = v; self.set_nz(v); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xA1 => { let a = self.indirect_x(bus); let v = bus.read(a); self.state.a = v; self.set_nz(v); 6 }
            0xB1 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); let v = Self::read_indexed(bus, base, a); self.state.a = v; self.set_nz(v); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xA3 => { let a = self.indirect_x(bus); let v = bus.read(a); self.state.a = v; self.state.x = v; self.set_nz(v); 6 }
            0xB3 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); let v = Self::read_indexed(bus, base, a); self.state.a = v; self.state.x = v; self.set_nz(v); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xA2 => { let v = self.fetch(bus); self.state.x = v; self.set_nz(v); 2 }
            // LAX immediate ($AB) is unstable on NMOS 6502 revisions, but is used
            // by real NES software; model the common observed A=X=operand behavior.
            0xAB => { let v = self.fetch(bus); self.state.a = v; self.state.x = v; self.set_nz(v); 2 }
            0xA0 => { let v = self.fetch(bus); self.state.y = v; self.set_nz(v); 2 }
            0xA6 => { let a = self.fetch(bus) as u16; let v = bus.read(a); self.state.x = v; self.set_nz(v); 3 }
            0xAE => { let a = self.fetch_word(bus); let v = bus.read(a); self.state.x = v; self.set_nz(v); 4 }
            0xB6 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.y) as u16; let v = bus.read(a); self.state.x = v; self.set_nz(v); 4 }
            0xBE => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); let v = Self::read_indexed(bus, base, a); self.state.x = v; self.set_nz(v); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            // Stable unofficial LAX loads one value into both A and X.
            0xA7 => { let a = self.fetch(bus) as u16; let v = bus.read(a); self.state.a = v; self.state.x = v; self.set_nz(v); 3 }
            0xAF => { let a = self.fetch_word(bus); let v = bus.read(a); self.state.a = v; self.state.x = v; self.set_nz(v); 4 }
            0xB7 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.y) as u16; let v = bus.read(a); self.state.a = v; self.state.x = v; self.set_nz(v); 4 }
            0xBF => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); let v = Self::read_indexed(bus, base, a); self.state.a = v; self.state.x = v; self.set_nz(v); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xBB => { // LAS: A, X and SP share memory & stack pointer.
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.y as u16);
                // LAS is an indexed read: on a page crossing the 2A03
                // performs the wrong-page dummy access before the final read.
                let value = Self::read_indexed(bus, base, address) & self.state.sp;
                self.state.a = value;
                self.state.x = value;
                self.state.sp = value;
                self.set_nz(value);
                4 + u8::from(base & 0xFF00 != address & 0xFF00)
            }
            0xA4 => { let a = self.fetch(bus) as u16; let v = bus.read(a); self.state.y = v; self.set_nz(v); 3 }
            0xAC => { let a = self.fetch_word(bus); let v = bus.read(a); self.state.y = v; self.set_nz(v); 4 }
            0xB4 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; let v = bus.read(a); self.state.y = v; self.set_nz(v); 4 }
            0xBC => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); let v = Self::read_indexed(bus, base, a); self.state.y = v; self.set_nz(v); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            // Unstable NMOS 2A03 stores. Following established opcode-table behavior,
            // the data mask uses the base address high byte + 1; crossing a page also
            // corrupts the destination high byte to the value written.
            0x93 => {
                let base = self.indirect_y(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                let value = self.state.a & self.state.x & ((base >> 8) as u8).wrapping_add(1);
                let target = if base & 0xFF00 != address & 0xFF00 {
                    (u16::from(value) << 8) | (address & 0x00FF)
                } else { address };
                bus.write(target, value);
                6
            }
            0x9F => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                let value = self.state.a & self.state.x & ((base >> 8) as u8).wrapping_add(1);
                let target = if base & 0xFF00 != address & 0xFF00 {
                    (u16::from(value) << 8) | (address & 0x00FF)
                } else { address };
                bus.write(target, value);
                5
            }
            0x9B => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                self.state.sp = self.state.a & self.state.x;
                let value = self.state.sp & ((base >> 8) as u8).wrapping_add(1);
                let target = if base & 0xFF00 != address & 0xFF00 {
                    (u16::from(value) << 8) | (address & 0x00FF)
                } else { address };
                bus.write(target, value);
                5
            }
            0x9C => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.x as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                let value = self.state.y & ((base >> 8) as u8).wrapping_add(1);
                let target = if base & 0xFF00 != address & 0xFF00 {
                    (u16::from(value) << 8) | (address & 0x00FF)
                } else { address };
                bus.write(target, value);
                5
            }
            0x9E => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                let value = self.state.x & ((base >> 8) as u8).wrapping_add(1);
                let target = if base & 0xFF00 != address & 0xFF00 {
                    (u16::from(value) << 8) | (address & 0x00FF)
                } else { address };
                bus.write(target, value);
                5
            }
            0x85 => { let a = self.fetch(bus) as u16; bus.write(a, self.state.a); 3 }
            0x8D => { let a = self.fetch_word(bus); bus.write(a, self.state.a); 4 }
            0x86 => { let a = self.fetch(bus) as u16; bus.write(a, self.state.x); 3 }
            0x84 => { let a = self.fetch(bus) as u16; bus.write(a, self.state.y); 3 }
            0x95 => { let base = self.fetch(bus) as u16; let _ = bus.read(base); let a = base.wrapping_add(self.state.x as u16) & 0x00FF; bus.write(a, self.state.a); 4 }
            0x9D => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); Self::dummy_indexed_store_read(bus, base, a); bus.write(a, self.state.a); 5 }
            0x99 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); Self::dummy_indexed_store_read(bus, base, a); bus.write(a, self.state.a); 5 }
            0x81 => { let a = self.indirect_x(bus); bus.write(a, self.state.a); 6 }
            0x91 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); Self::dummy_indexed_store_read(bus, base, a); bus.write(a, self.state.a); 6 }
            0x96 => { let base = self.fetch(bus) as u16; let _ = bus.read(base); let a = base.wrapping_add(self.state.y as u16) & 0x00FF; bus.write(a, self.state.x); 4 }
            0x8E => { let a = self.fetch_word(bus); bus.write(a, self.state.x); 4 }
            0x94 => { let base = self.fetch(bus) as u16; let _ = bus.read(base); let a = base.wrapping_add(self.state.x as u16) & 0x00FF; bus.write(a, self.state.y); 4 }
            0x8C => { let a = self.fetch_word(bus); bus.write(a, self.state.y); 4 }
            // Stable unofficial SAX stores A & X without changing flags.
            0x87 => { let a = self.fetch(bus) as u16; bus.write(a, self.state.a & self.state.x); 3 }
            0x8F => { let a = self.fetch_word(bus); bus.write(a, self.state.a & self.state.x); 4 }
            0x97 => { let base = self.fetch(bus) as u16; let _ = bus.read(base); let a = base.wrapping_add(self.state.y as u16) & 0x00FF; bus.write(a, self.state.a & self.state.x); 4 }
            0x83 => { let a = self.indirect_x(bus); bus.write(a, self.state.a & self.state.x); 6 }
            0xAA => { self.state.x = self.state.a; self.set_nz(self.state.x); 2 }
            0xA8 => { self.state.y = self.state.a; self.set_nz(self.state.y); 2 }
            0x8A => { self.state.a = self.state.x; self.set_nz(self.state.a); 2 }
            0x98 => { self.state.a = self.state.y; self.set_nz(self.state.a); 2 }
            0xE8 => { self.state.x = self.state.x.wrapping_add(1); self.set_nz(self.state.x); 2 }
            0xE6 => { let a = self.fetch(bus) as u16; let old = bus.read(a); bus.write(a, old); let v = old.wrapping_add(1); bus.write(a, v); self.set_nz(v); 5 }
            0xEE => { let a = self.fetch_word(bus); let old = bus.read(a); bus.write(a, old); let v = old.wrapping_add(1); bus.write(a, v); self.set_nz(v); 6 }
            0xF6 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; let old = bus.read(a); bus.write(a, old); let v = old.wrapping_add(1); bus.write(a, v); self.set_nz(v); 6 }
            0xFE => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); Self::dummy_indexed_store_read(bus, base, a); let old = bus.read(a); bus.write(a, old); let v = old.wrapping_add(1); bus.write(a, v); self.set_nz(v); 7 }
            0xC6 => { let a = self.fetch(bus) as u16; let old = bus.read(a); bus.write(a, old); let v = old.wrapping_sub(1); bus.write(a, v); self.set_nz(v); 5 }
            0xCE => { let a = self.fetch_word(bus); let old = bus.read(a); bus.write(a, old); let v = old.wrapping_sub(1); bus.write(a, v); self.set_nz(v); 6 }
            0xD6 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; let old = bus.read(a); bus.write(a, old); let v = old.wrapping_sub(1); bus.write(a, v); self.set_nz(v); 6 }
            0xDE => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); Self::dummy_indexed_store_read(bus, base, a); let old = bus.read(a); bus.write(a, old); let v = old.wrapping_sub(1); bus.write(a, v); self.set_nz(v); 7 }
            0xC8 => { self.state.y = self.state.y.wrapping_add(1); self.set_nz(self.state.y); 2 }
            0xCA => { self.state.x = self.state.x.wrapping_sub(1); self.set_nz(self.state.x); 2 }
            0x88 => { self.state.y = self.state.y.wrapping_sub(1); self.set_nz(self.state.y); 2 }
            0x0A => { self.state.a = self.shift(self.state.a, 0); 2 }
            0x2A => { self.state.a = self.shift(self.state.a, 1); 2 }
            0x4A => { self.state.a = self.shift(self.state.a, 2); 2 }
            0x6A => { self.state.a = self.shift(self.state.a, 3); 2 }
            0x06 | 0x26 | 0x46 | 0x66 => { let a = self.fetch(bus) as u16; let old = bus.read(a); let v = self.shift(old, (opcode >> 5) & 3); bus.write(a, old); bus.write(a, v); 5 }
            0x16 | 0x36 | 0x56 | 0x76 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; let old = bus.read(a); let v = self.shift(old, (opcode >> 5) & 3); bus.write(a, old); bus.write(a, v); 6 }
            0x0E | 0x2E | 0x4E | 0x6E => { let a = self.fetch_word(bus); let old = bus.read(a); let v = self.shift(old, (opcode >> 5) & 3); bus.write(a, old); bus.write(a, v); 6 }
            0x1E | 0x3E | 0x5E | 0x7E => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); Self::dummy_indexed_store_read(bus, base, a); let old = bus.read(a); let v = self.shift(old, (opcode >> 5) & 3); bus.write(a, old); bus.write(a, v); 7 }
            0x69 => { let v = self.fetch(bus); self.adc(v); 2 }
            0x65 => { let a = self.fetch(bus) as u16; self.adc(bus.read(a)); 3 }
            0x75 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.adc(bus.read(a)); 4 }
            0x6D => { let a = self.fetch_word(bus); self.adc(bus.read(a)); 4 }
            0x7D => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.adc(Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x79 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.adc(Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x61 => { let a = self.indirect_x(bus); self.adc(bus.read(a)); 6 }
            0x71 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.adc(Self::read_indexed(bus, base, a)); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xE9 | 0xEB => { let v = self.fetch(bus); self.adc(!v); 2 }
            0xE5 => { let a = self.fetch(bus) as u16; self.adc(!bus.read(a)); 3 }
            0xF5 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.adc(!bus.read(a)); 4 }
            0xED => { let a = self.fetch_word(bus); self.adc(!bus.read(a)); 4 }
            0xFD => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.adc(!Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xF9 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.adc(!Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xE1 => { let a = self.indirect_x(bus); self.adc(!bus.read(a)); 6 }
            0xF1 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.adc(!Self::read_indexed(bus, base, a)); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x29 => { let v = self.fetch(bus); self.state.a &= v; self.set_nz(self.state.a); 2 }
            0x25 => { let a = self.fetch(bus) as u16; self.state.a &= bus.read(a); self.set_nz(self.state.a); 3 }
            0x2D => { let a = self.fetch_word(bus); self.state.a &= bus.read(a); self.set_nz(self.state.a); 4 }
            0x35 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.state.a &= bus.read(a); self.set_nz(self.state.a); 4 }
            0x3D => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.state.a &= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x39 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a &= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x21 => { let a = self.indirect_x(bus); self.state.a &= bus.read(a); self.set_nz(self.state.a); 6 }
            0x31 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a &= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x05 => { let a = self.fetch(bus) as u16; self.state.a |= bus.read(a); self.set_nz(self.state.a); 3 }
            0x15 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.state.a |= bus.read(a); self.set_nz(self.state.a); 4 }
            0x19 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a |= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x1D => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.state.a |= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x01 => { let a = self.indirect_x(bus); self.state.a |= bus.read(a); self.set_nz(self.state.a); 6 }
            0x11 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a |= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x0D => { let a = self.fetch_word(bus); self.state.a |= bus.read(a); self.set_nz(self.state.a); 4 }
            0x45 => { let a = self.fetch(bus) as u16; self.state.a ^= bus.read(a); self.set_nz(self.state.a); 3 }
            0x55 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.state.a ^= bus.read(a); self.set_nz(self.state.a); 4 }
            0x59 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a ^= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x5D => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.state.a ^= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x41 => { let a = self.indirect_x(bus); self.state.a ^= bus.read(a); self.set_nz(self.state.a); 6 }
            0x51 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.state.a ^= Self::read_indexed(bus, base, a); self.set_nz(self.state.a); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0x4D => { let a = self.fetch_word(bus); self.state.a ^= bus.read(a); self.set_nz(self.state.a); 4 }
            0x09 => { let v = self.fetch(bus); self.state.a |= v; self.set_nz(self.state.a); 2 }
            0x49 => { let v = self.fetch(bus); self.state.a ^= v; self.set_nz(self.state.a); 2 }
            0xC1 => { let a = self.indirect_x(bus); self.compare(self.state.a, bus.read(a)); 6 }
            0xC5 => { let a = self.fetch(bus) as u16; self.compare(self.state.a, bus.read(a)); 3 }
            0xD1 => { let base = self.indirect_y(bus); let a = base.wrapping_add(self.state.y as u16); self.compare(self.state.a, Self::read_indexed(bus, base, a)); 5 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xC9 => { let v = self.fetch(bus); self.compare(self.state.a, v); 2 }
            0xE0 => { let v = self.fetch(bus); self.compare(self.state.x, v); 2 }
            0xC0 => { let v = self.fetch(bus); self.compare(self.state.y, v); 2 }
            0xCD => { let a = self.fetch_word(bus); self.compare(self.state.a, bus.read(a)); 4 }
            0xD5 => { let base = self.fetch(bus); let _ = bus.read(base as u16); let a = base.wrapping_add(self.state.x) as u16; self.compare(self.state.a, bus.read(a)); 4 }
            0xDD => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.x as u16); self.compare(self.state.a, Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xD9 => { let base = self.fetch_word(bus); let a = base.wrapping_add(self.state.y as u16); self.compare(self.state.a, Self::read_indexed(bus, base, a)); 4 + u8::from(base & 0xFF00 != a & 0xFF00) }
            0xE4 => { let a = self.fetch(bus) as u16; self.compare(self.state.x, bus.read(a)); 3 }
            0xEC => { let a = self.fetch_word(bus); self.compare(self.state.x, bus.read(a)); 4 }
            0xC4 => { let a = self.fetch(bus) as u16; self.compare(self.state.y, bus.read(a)); 3 }
            0xCC => { let a = self.fetch_word(bus); self.compare(self.state.y, bus.read(a)); 4 }
            0x4C => { self.state.pc = self.fetch_word(bus); 3 }
            0x6C => {
                let pointer = self.fetch_word(bus);
                let lo = bus.read(pointer) as u16;
                // The original 6502 wraps the high-byte read within the pointer's page.
                let high_address = (pointer & 0xFF00) | (pointer.wrapping_add(1) & 0x00FF);
                let hi = bus.read(high_address) as u16;
                self.state.pc = (hi << 8) | lo;
                5
            }
            0x20 => {
                // JSR fetches the low target byte, performs a stack dummy read,
                // pushes the address of the high operand, and only then fetches it.
                let target_low = self.fetch(bus) as u16;
                let _ = bus.read(0x0100 | u16::from(self.state.sp));
                let ret = self.state.pc;
                self.push(bus, (ret >> 8) as u8);
                self.push(bus, ret as u8);
                let target_high = self.fetch(bus) as u16;
                self.state.pc = (target_high << 8) | target_low;
                6
            }
            0x60 => {
                // RTS has a stack dummy read and a final read at the pulled
                // return address before incrementing PC.
                let _ = bus.read(0x0100 | u16::from(self.state.sp));
                let lo = self.pop(bus) as u16;
                let hi = self.pop(bus) as u16;
                let return_address = (hi << 8) | lo;
                let _ = bus.read(return_address);
                self.state.pc = return_address.wrapping_add(1);
                6
            }
            0x40 => {
                // RTI's first stack cycle is a discarded read at the current SP.
                let _ = bus.read(0x0100 | u16::from(self.state.sp));
                self.state.status = (self.pop(bus) | flags::UNUSED) & !flags::BREAK;
                let lo = self.pop(bus) as u16;
                let hi = self.pop(bus) as u16;
                self.state.pc = (hi << 8) | lo;
                6
            }
            0x48 => { self.push(bus, self.state.a); 3 }
            0x68 => {
                let _ = bus.read(0x0100 | u16::from(self.state.sp));
                self.state.a = self.pop(bus);
                self.set_nz(self.state.a);
                4
            }
            0x08 => { self.push(bus, self.state.status | flags::BREAK | flags::UNUSED); 3 }
            0x28 => {
                let _ = bus.read(0x0100 | u16::from(self.state.sp));
                let irq_disabled_before_plp = self.flag(flags::INTERRUPT_DISABLE);
                self.state.status = (self.pop(bus) | flags::UNUSED) & !flags::BREAK;
                // PLP restores I before its normal IRQ poll point, but the
                // 2A03 uses the pre-PLP mask for this instruction's poll.
                self.irq_poll_i_override = Some(irq_disabled_before_plp);
                4
            }
            0x18 => { self.set_flag(flags::CARRY, false); 2 }
            0x38 => { self.set_flag(flags::CARRY, true); 2 }
            0x58 => {
                self.irq_poll_i_override = Some(self.flag(flags::INTERRUPT_DISABLE));
                self.set_flag(flags::INTERRUPT_DISABLE, false);
                2
            }
            0x78 => {
                self.irq_poll_i_override = Some(self.flag(flags::INTERRUPT_DISABLE));
                self.set_flag(flags::INTERRUPT_DISABLE, true);
                2
            }
            0xD8 => { self.set_flag(flags::DECIMAL, false); 2 }
            0xF8 => { self.set_flag(flags::DECIMAL, true); 2 }
            0xB8 => { self.set_flag(flags::OVERFLOW, false); 2 }
            0x24 => { let a = self.fetch(bus) as u16; let v = bus.read(a); self.set_flag(flags::ZERO, self.state.a & v == 0); self.set_flag(flags::OVERFLOW, v & 0x40 != 0); self.set_flag(flags::NEGATIVE, v & 0x80 != 0); 3 }
            0x2C => { let a = self.fetch_word(bus); let v = bus.read(a); self.set_flag(flags::ZERO, self.state.a & v == 0); self.set_flag(flags::OVERFLOW, v & 0x40 != 0); self.set_flag(flags::NEGATIVE, v & 0x80 != 0); 4 }
            0x10 => self.branch(bus, !self.flag(flags::NEGATIVE)),
            0x30 => self.branch(bus, self.flag(flags::NEGATIVE)),
            0x50 => self.branch(bus, !self.flag(flags::OVERFLOW)),
            0x70 => self.branch(bus, self.flag(flags::OVERFLOW)),
            0x90 => self.branch(bus, !self.flag(flags::CARRY)),
            0xB0 => self.branch(bus, self.flag(flags::CARRY)),
            0xD0 => self.branch(bus, !self.flag(flags::ZERO)),
            0xF0 => self.branch(bus, self.flag(flags::ZERO)),
            0x9A => { self.state.sp = self.state.x; 2 }
            0xBA => { self.state.x = self.state.sp; self.set_nz(self.state.x); 2 }
            0x00 => {
                // BRK consumes its padding byte as a real bus read before stacking PC.
                // This matters when the next address is mapped to side-effecting I/O.
                let _ = self.fetch(bus);
                self.push(bus, (self.state.pc >> 8) as u8); self.push(bus, self.state.pc as u8);
                let vector = Self::select_interrupt_vector(bus, 0xFFFE);
                self.push(bus, self.state.status | flags::BREAK | flags::UNUSED);
                self.set_flag(flags::INTERRUPT_DISABLE, true);
                self.state.pc = Self::read_interrupt_vector(bus, vector);
                bus.mark_interrupt_entry_completed();
                7
            }
            // Stable composite unofficial RMW instructions adapted to local CPU helpers.
            _ if Self::is_unofficial_rmw(opcode) => self.unofficial_rmw(bus, opcode),
            // NMOS 6502 KIL/JAM encodings halt the processor indefinitely until reset.
            0x02 | 0x12 | 0x22 | 0x32 | 0x42 | 0x52 | 0x62 | 0x72 |
            0x92 | 0xB2 | 0xD2 | 0xF2 => {
                self.jammed = true;
                self.jam_opcode = opcode;
                2
            }
            _ => return Err(CpuError::UnsupportedOpcode { opcode, pc }),
        };
        self.state.status |= flags::UNUSED;
        self.cycles += cycles as u64;
        Ok(StepResult { pc, opcode, cycles })
    }

    fn has_implied_dummy_read(opcode: u8) -> bool {
        matches!(opcode,
            // Official implied and accumulator instructions.
            0x0A | 0x18 | 0x2A | 0x38 | 0x4A | 0x58 | 0x6A | 0x78 |
            0x08 | 0x28 | 0x40 | 0x48 | 0x60 | 0x68 |
            0x88 | 0x8A | 0x98 | 0x9A | 0xA8 | 0xAA | 0xB8 | 0xBA |
            0xC8 | 0xCA | 0xD8 | 0xE8 | 0xF8 |
            // Stable implied unofficial NOPs and KIL/JAM opcodes.
            0xEA | 0x1A | 0x3A | 0x5A | 0x7A | 0xDA | 0xFA |
            0x02 | 0x12 | 0x22 | 0x32 | 0x42 | 0x52 | 0x62 | 0x72 |
            0x92 | 0xB2 | 0xD2 | 0xF2
        )
    }

    fn is_unofficial_rmw(opcode: u8) -> bool {
        matches!(opcode,
            0x03 | 0x07 | 0x0F | 0x13 | 0x17 | 0x1B | 0x1F |
            0x23 | 0x27 | 0x2F | 0x33 | 0x37 | 0x3B | 0x3F |
            0x43 | 0x47 | 0x4F | 0x53 | 0x57 | 0x5B | 0x5F |
            0x63 | 0x67 | 0x6F | 0x73 | 0x77 | 0x7B | 0x7F |
            0xC3 | 0xC7 | 0xCF | 0xD3 | 0xD7 | 0xDB | 0xDF |
            0xE3 | 0xE7 | 0xEF | 0xF3 | 0xF7 | 0xFB | 0xFF)
    }

    /// Executes stable unofficial read-modify-write opcodes with nominal instruction timing.
    /// Dummy bus writes and per-cycle address glitches are not yet modeled.
    fn unofficial_rmw(&mut self, bus: &mut CpuBus, opcode: u8) -> u8 {
        // (operation, addressing mode, nominal cycles)
        // Modes: (indirect,X), zero page, absolute, (indirect),Y, zero page,X,
        // absolute,Y and absolute,X.
        let (operation, mode, cycles) = match opcode {
            0x03 => (0, 0, 8), 0x07 => (0, 1, 5), 0x0F => (0, 2, 6), 0x13 => (0, 3, 8), 0x17 => (0, 4, 6), 0x1B => (0, 5, 7), 0x1F => (0, 6, 7),
            0x23 => (1, 0, 8), 0x27 => (1, 1, 5), 0x2F => (1, 2, 6), 0x33 => (1, 3, 8), 0x37 => (1, 4, 6), 0x3B => (1, 5, 7), 0x3F => (1, 6, 7),
            0x43 => (2, 0, 8), 0x47 => (2, 1, 5), 0x4F => (2, 2, 6), 0x53 => (2, 3, 8), 0x57 => (2, 4, 6), 0x5B => (2, 5, 7), 0x5F => (2, 6, 7),
            0x63 => (3, 0, 8), 0x67 => (3, 1, 5), 0x6F => (3, 2, 6), 0x73 => (3, 3, 8), 0x77 => (3, 4, 6), 0x7B => (3, 5, 7), 0x7F => (3, 6, 7),
            0xC3 => (4, 0, 8), 0xC7 => (4, 1, 5), 0xCF => (4, 2, 6), 0xD3 => (4, 3, 8), 0xD7 => (4, 4, 6), 0xDB => (4, 5, 7), 0xDF => (4, 6, 7),
            0xE3 => (5, 0, 8), 0xE7 => (5, 1, 5), 0xEF => (5, 2, 6), 0xF3 => (5, 3, 8), 0xF7 => (5, 4, 6), 0xFB => (5, 5, 7), 0xFF => (5, 6, 7),
            _ => unreachable!("guarded by is_unofficial_rmw"),
        };
        let address = match mode {
            0 => self.indirect_x(bus),
            1 => self.fetch(bus) as u16,
            2 => self.fetch_word(bus),
            3 => {
                let base = self.indirect_y(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                address
            }
            4 => {
                let base = self.fetch(bus);
                let _ = bus.read(base as u16);
                base.wrapping_add(self.state.x) as u16
            }
            5 => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.y as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                address
            }
            _ => {
                let base = self.fetch_word(bus);
                let address = base.wrapping_add(self.state.x as u16);
                Self::dummy_indexed_store_read(bus, base, address);
                address
            }
        };
        let value = bus.read(address);
        let modified = match operation {
            0 => { let v = self.shift(value, 0); self.state.a |= v; self.set_nz(self.state.a); v } // SLO
            1 => { let v = self.shift(value, 1); self.state.a &= v; self.set_nz(self.state.a); v } // RLA
            2 => { let v = self.shift(value, 2); self.state.a ^= v; self.set_nz(self.state.a); v } // SRE
            3 => { let v = self.shift(value, 3); self.adc(v); v } // RRA: ROR carry feeds ADC
            4 => { let v = value.wrapping_sub(1); self.compare(self.state.a, v); v } // DCP
            _ => { let v = value.wrapping_add(1); self.adc(!v); v } // ISC/ISB
        };
        // NMOS 6502 RMW instructions write the original byte before the result.
        // The first write can trigger memory-mapped register and mapper side effects.
        bus.write(address, value);
        bus.write(address, modified);
        cycles
    }

    fn indirect_x(&mut self, bus: &mut CpuBus) -> u16 {
        let zero_page = self.fetch(bus);
        // The 6502 performs a dummy read of the unindexed zero-page operand before
        // adding X and reading the effective pointer.
        let _ = bus.read(zero_page as u16);
        let pointer = zero_page.wrapping_add(self.state.x);
        let lo = bus.read(pointer as u16) as u16;
        let hi = bus.read(pointer.wrapping_add(1) as u16) as u16;
        (hi << 8) | lo
    }
    fn indirect_y(&mut self, bus: &mut CpuBus) -> u16 {
        let pointer = self.fetch(bus);
        let lo = bus.read(pointer as u16) as u16;
        let hi = bus.read(pointer.wrapping_add(1) as u16) as u16;
        (hi << 8) | lo
    }
    fn fetch(&mut self, bus: &mut CpuBus) -> u8 {
        let v = bus.read(self.state.pc); self.state.pc = self.state.pc.wrapping_add(1); v
    }
    fn fetch_word(&mut self, bus: &mut CpuBus) -> u16 {
        let lo = self.fetch(bus) as u16; let hi = self.fetch(bus) as u16; (hi << 8) | lo
    }
    fn read_word(&mut self, bus: &mut CpuBus, a: u16) -> u16 {
        let lo = bus.read(a) as u16; let hi = bus.read(a.wrapping_add(1)) as u16; (hi << 8) | lo
    }
    /// Selects the IRQ/BRK vector after the return PC has been pushed.
    ///
    /// The 2A03 samples the higher-priority NMI request at the end of the
    /// fourth interrupt-entry cycle. The selected vector is then fixed for
    /// both byte reads: an NMI arriving during the status push or either
    /// vector read is deferred until the first handler instruction completes.
    fn select_interrupt_vector(bus: &mut CpuBus, irq_vector: u16) -> u16 {
        if bus.take_nmi_request_for_interrupt_vector() { 0xFFFA } else { irq_vector }
    }

    /// Reads both bytes from the vector already selected for this entry.
    fn read_interrupt_vector(bus: &mut CpuBus, vector: u16) -> u16 {
        let lo = bus.read(vector) as u16;
        let hi = bus.read(vector.wrapping_add(1)) as u16;
        (hi << 8) | lo
    }
    fn push(&mut self, bus: &mut CpuBus, v: u8) {
        bus.write(0x0100 | self.state.sp as u16, v); self.state.sp = self.state.sp.wrapping_sub(1);
    }
    fn pop(&mut self, bus: &mut CpuBus) -> u8 {
        self.state.sp = self.state.sp.wrapping_add(1); bus.read(0x0100 | self.state.sp as u16)
    }
    fn flag(&self, mask: u8) -> bool { self.state.status & mask != 0 }
    fn set_flag(&mut self, mask: u8, on: bool) {
        if on { self.state.status |= mask; } else { self.state.status &= !mask; }
    }
    fn set_nz(&mut self, v: u8) {
        self.set_flag(flags::ZERO, v == 0); self.set_flag(flags::NEGATIVE, v & 0x80 != 0);
    }
    fn adc(&mut self, v: u8) {
        let a = self.state.a; let sum = a as u16 + v as u16 + u16::from(self.flag(flags::CARRY));
        let r = sum as u8;
        self.set_flag(flags::CARRY, sum > 0xFF);
        self.set_flag(flags::OVERFLOW, (!(a ^ v) & (a ^ r) & 0x80) != 0);
        self.state.a = r; self.set_nz(r);
    }
    fn shift(&mut self, value: u8, kind: u8) -> u8 {
        let carry_in = u8::from(self.flag(flags::CARRY));
        let result = match kind {
            0 => { self.set_flag(flags::CARRY, value & 0x80 != 0); value.wrapping_shl(1) }
            1 => { self.set_flag(flags::CARRY, value & 0x80 != 0); (value << 1) | carry_in }
            2 => { self.set_flag(flags::CARRY, value & 0x01 != 0); value >> 1 }
            _ => { self.set_flag(flags::CARRY, value & 0x01 != 0); (value >> 1) | (carry_in << 7) }
        };
        self.set_nz(result);
        result
    }
    fn compare(&mut self, a: u8, b: u8) {
        self.set_flag(flags::CARRY, a >= b); self.set_nz(a.wrapping_sub(b));
    }
    /// Performs the extra wrong-page read used by indexed read instructions when
    /// the effective address crosses a 256-byte page boundary.
    fn read_indexed(bus: &mut CpuBus, base: u16, address: u16) -> u8 {
        if base & 0xFF00 != address & 0xFF00 {
            let dummy = (base & 0xFF00) | (address & 0x00FF);
            let _ = bus.read(dummy);
        }
        bus.read(address)
    }

    /// Performs the mandatory wrong-page/dummy read before an indexed store.
    /// Unlike indexed loads, stores always perform this bus access, even without page crossing.
    fn dummy_indexed_store_read(bus: &mut CpuBus, base: u16, address: u16) {
        let dummy = (base & 0xFF00) | (address & 0x00FF);
        let _ = bus.read(dummy);
    }

    fn branch(&mut self, bus: &mut CpuBus, take: bool) -> u8 {
        let offset = self.fetch(bus) as i8;
        if !take { return 2; }

        // A taken 6502 branch performs a dummy read at the sequential PC. When
        // crossing a page, it then reads the intermediate address with the old
        // high byte and target low byte before the target instruction executes.
        let sequential_pc = self.state.pc;
        let target_pc = sequential_pc.wrapping_add_signed(offset as i16);
        let page_crossed = sequential_pc & 0xFF00 != target_pc & 0xFF00;

        // The 2A03 has a special IRQ poll point for a taken branch that stays
        // on the same page: an IRQ arriving during its final dummy-read cycle
        // is deferred until after the following instruction. Other instructions,
        // including page-crossing branches, sample at their final cycle boundary.
        if !page_crossed {
            bus.poll_irq_before_final_cycle();
        }

        let _ = bus.read(sequential_pc);
        self.state.pc = target_pc;
        if page_crossed {
            let intermediate = (sequential_pc & 0xFF00) | (target_pc & 0x00FF);
            let _ = bus.read(intermediate);
            4
        } else {
            3
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::CpuBusAccessKind;
    fn setup(program: &[u8]) -> (Cpu, CpuBus) {
        let mut bus = CpuBus::new();
        for (i, v) in program.iter().copied().enumerate() { bus.write(0x0600 + i as u16, v); }
        let mut cpu = Cpu::new(); cpu.set_pc(0x0600); (cpu, bus)
    }
    #[test]
    fn implied_opcodes_perform_the_second_bus_read_in_instruction_order() {
        let implied = [
            0x0A, 0x18, 0x2A, 0x38, 0x4A, 0x58, 0x6A, 0x78,
            0x88, 0x8A, 0x98, 0x9A, 0xA8, 0xAA, 0xB8, 0xBA,
            0xC8, 0xCA, 0xD8, 0xE8, 0xF8, 0xEA, 0x1A, 0x3A,
            0x5A, 0x7A, 0xDA, 0xFA, 0x02, 0x12, 0x22, 0x32,
            0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2,
        ];
        for opcode in implied {
            let (mut cpu, mut bus) = setup(&[opcode, 0xEA]);
            bus.begin_cpu_instruction();
            let result = cpu.step(&mut bus).unwrap();
            let bus_cycles = bus.end_cpu_instruction();
            assert_eq!(result.cycles, 2, "opcode {opcode:#04X}");
            assert_eq!(bus_cycles, 2, "opcode {opcode:#04X} must perform its dummy read before the next instruction");
        }
    }

    #[test]
    fn pha_and_php_read_the_next_pc_before_writing_the_stack() {
        for opcode in [0x08, 0x48] {
            let (mut cpu, mut bus) = setup(&[opcode, 0xEA]);
            cpu.state.a = 0x5A;
            bus.clear_bus_trace();

            bus.begin_cpu_instruction();
            let result = cpu.step(&mut bus).unwrap();
            let bus_cycles = bus.end_cpu_instruction();

            assert_eq!(result.cycles, 3, "opcode {opcode:#04X}");
            assert_eq!(bus_cycles, 3, "opcode {opcode:#04X}");
            let trace = bus.bus_trace();
            assert_eq!(
                trace.iter().map(|entry| entry.address).collect::<Vec<_>>(),
                [0x0600, 0x0601, 0x01FD],
                "PHA/PHP must fetch, dummy-read the next PC, then write the stack"
            );
            assert_eq!(
                trace.iter().map(|entry| entry.kind).collect::<Vec<_>>(),
                [CpuBusAccessKind::Read, CpuBusAccessKind::Read, CpuBusAccessKind::Write],
                "the third cycle must be the stack write"
            );
            assert_eq!(trace[2].value, if opcode == 0x48 { 0x5A } else { cpu.state.status | flags::BREAK | flags::UNUSED });
        }
    }

    #[test] fn lda_adc_sta_sets_flags_and_cycles() {
        let (mut c, mut b) = setup(&[0xA9, 0x7F, 0x69, 1, 0x8D, 0, 2]);
        assert_eq!(c.step(&mut b).unwrap().cycles, 2); c.step(&mut b).unwrap();
        assert_eq!(c.state().a, 0x80); assert_ne!(c.state().status & flags::OVERFLOW, 0);
        assert_ne!(c.state().status & flags::NEGATIVE, 0); c.step(&mut b).unwrap();
        assert_eq!(b.read(0x0200), 0x80); assert_eq!(c.total_cycles(), 8);
    }
    #[test]
    fn unofficial_lax_loads_accumulator_and_x_with_shared_flags() {
        let (mut cpu, mut bus) = setup(&[0xA7, 0x10, 0xBF, 0xFF, 0x02]);
        bus.write(0x0010, 0x80);
        bus.write(0x0300, 0x00);
        cpu.state.a = 0x11;
        cpu.state.x = 0x22;
        cpu.state.y = 1;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!((cpu.state.a, cpu.state.x), (0x80, 0x80));
        assert_ne!(cpu.state.status & flags::NEGATIVE, 0);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5, "LAX absolute,Y adds a cycle on page crossing");
        assert_eq!((cpu.state.a, cpu.state.x), (0x00, 0x00));
        assert_ne!(cpu.state.status & flags::ZERO, 0);
    }

    #[test]
    fn unofficial_lax_immediate_loads_both_registers_and_updates_flags() {
        let (mut cpu, mut bus) = setup(&[0xAB, 0x80, 0xAB, 0x00]);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!((cpu.state().a, cpu.state().x), (0x80, 0x80));
        assert_ne!(cpu.state().status & flags::NEGATIVE, 0);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!((cpu.state().a, cpu.state().x), (0x00, 0x00));
        assert_ne!(cpu.state().status & flags::ZERO, 0);
    }

    #[test]
    fn unofficial_las_loads_a_x_and_stack_pointer_with_page_cross_penalty() {
        let (mut cpu, mut bus) = setup(&[0xBB, 0xFF, 0x02]);
        cpu.state.y = 1;
        cpu.state.sp = 0xF3;
        bus.write(0x0200, 0x11); // Wrong-page dummy read must not supply the result.
        bus.write(0x0300, 0x8F);
        bus.clear_bus_trace();
        bus.begin_cpu_instruction();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.end_cpu_instruction(), 5);
        assert_eq!((cpu.state.a, cpu.state.x, cpu.state.sp), (0x83, 0x83, 0x83));
        assert_ne!(cpu.state.status & flags::NEGATIVE, 0);
        assert_eq!(
            bus.bus_trace().iter().map(|entry| entry.address).collect::<Vec<_>>(),
            [0x0600, 0x0601, 0x0602, 0x0200, 0x0300],
            "LAS must issue the wrong-page dummy read before its effective-address read"
        );

        cpu.state.y = 0;
        cpu.state.sp = 0xFF;
        cpu.set_pc(0x0600);
        bus.write(0x0600, 0xBB);
        bus.write(0x0601, 0x00);
        bus.write(0x0602, 0x03);
        bus.write(0x0300, 0x42);
        bus.clear_bus_trace();
        bus.begin_cpu_instruction();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(bus.end_cpu_instruction(), 4);
        assert_eq!((cpu.state.a, cpu.state.x, cpu.state.sp), (0x42, 0x42, 0x42));
        assert_eq!(
            bus.bus_trace().iter().map(|entry| entry.address).collect::<Vec<_>>(),
            [0x0600, 0x0601, 0x0602, 0x0300],
            "LAS must not add a wrong-page read when the indexed address stays in-page"
        );
    }

    #[test]
    fn unofficial_sax_stores_accumulator_and_x_without_changing_flags() {
        let (mut cpu, mut bus) = setup(&[0x87, 0x10, 0x97, 0x20, 0x8F, 0x00, 0x03]);
        cpu.state.a = 0xF3;
        cpu.state.x = 0x5A;
        cpu.state.status = flags::CARRY | flags::UNUSED;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!(bus.read(0x0010), 0x52);
        assert_eq!(cpu.state.status, flags::CARRY | flags::UNUSED);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(bus.read(0x0020), 0x52);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(bus.read(0x0300), 0x52);
        assert_eq!(cpu.state.status, flags::CARRY | flags::UNUSED);
    }

    #[test] fn compare_sets_zero_and_carry() {
        let (mut c, mut b) = setup(&[0xA9, 0x10, 0xC9, 0x10]);
        c.step(&mut b).unwrap(); c.step(&mut b).unwrap();
        assert_ne!(c.state().status & flags::ZERO, 0); assert_ne!(c.state().status & flags::CARRY, 0);
    }
    #[test] fn branch_uses_signed_relative_offset() {
        let (mut c, mut b) = setup(&[0xD0, 2, 0xEA, 0xEA, 0xA9, 0x44]);
        c.step(&mut b).unwrap(); assert_eq!(c.state().pc, 0x0604);
        c.step(&mut b).unwrap(); assert_eq!(c.state().a, 0x44);
    }
    #[test]
    fn status_stack_and_transfer_opcodes_work() {
        let (mut cpu, mut bus) = setup(&[
            0x38, // SEC
            0x08, // PHP
            0x18, // CLC
            0x28, // PLP
            0xA9, 0x42, // LDA #$42
            0x48, // PHA
            0xA9, 0x00, // LDA #0
            0x68, // PLA
            0xAA, // TAX
            0x9A, // TXS
            0xBA, // TSX
        ]);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a, 0x42);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().x, cpu.state().sp);
    }

    #[test]
    fn conditional_branches_cover_negative_carry_and_overflow() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0x80, // LDA #$80 => N set
            0x30, 0x02, // BMI skip two bytes
            0xA9, 0x00,
            0x38, // SEC
            0xB0, 0x02, // BCS skip two bytes
            0xA9, 0x00,
            0xB8, // CLV
            0x50, 0x02, // BVC skip two bytes
            0xA9, 0x00,
        ]);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!(cpu.state().pc, 0x0606);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!(cpu.state().pc, 0x060B);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!(cpu.state().pc, 0x0610);
    }

    #[test]
    fn unofficial_sbc_immediate_alias_matches_official_sbc() {
        let (mut official, mut official_bus) = setup(&[0xA9, 0x50, 0x38, 0xE9, 0x10]);
        let (mut unofficial, mut unofficial_bus) = setup(&[0xA9, 0x50, 0x38, 0xEB, 0x10]);
        for _ in 0..3 {
            official.step(&mut official_bus).unwrap();
            unofficial.step(&mut unofficial_bus).unwrap();
        }
        assert_eq!(official.state(), unofficial.state());
        assert_eq!(official.total_cycles(), unofficial.total_cycles());
    }

    #[test]
    fn taken_branch_performs_dummy_reads_and_preserves_target_and_cycles() {
        let (mut cpu, mut bus) = setup(&[0xD0, 0x02, 0xEA, 0xEA, 0xA9, 0x44]);
        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 3);
        assert_eq!(cpu.state().pc, 0x0604);

        let mut bus = CpuBus::new();
        bus.write(0x06FD, 0xD0);
        bus.write(0x06FE, 0x02);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x06FD);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().pc, 0x0701);
    }

    #[test]
    fn zero_page_indexed_reads_perform_the_unindexed_dummy_read() {
        // These addressing modes always spend a bus cycle reading the original
        // zero-page operand before accessing the X/Y-indexed effective address.
        // The discarded read is observable for memory-mapped bus behavior and
        // is distinct from the final data read.
        let opcodes = [
            0xB5, // LDA zp,X
            0xB6, // LDX zp,Y
            0xB7, // LAX zp,Y
            0xB4, // LDY zp,X
            0x75, // ADC zp,X
            0xF5, // SBC zp,X
            0x35, // AND zp,X
            0x15, // ORA zp,X
            0x55, // EOR zp,X
            0xD5, // CMP zp,X
        ];

        for opcode in opcodes {
            let (mut cpu, mut bus) = setup(&[opcode, 0x10]);
            cpu.state.x = 1;
            cpu.state.y = 1;
            cpu.state.a = 0x42;
            bus.write(0x0010, 0xA5);
            bus.write(0x0011, 0x24);
            bus.clear_bus_trace();

            let result = cpu.step(&mut bus).unwrap();

            assert_eq!(result.cycles, 4, "opcode {opcode:#04X}");
            assert_eq!(
                bus.bus_trace().iter().map(|entry| entry.address).collect::<Vec<_>>(),
                [0x0600, 0x0601, 0x0010, 0x0011],
                "opcode {opcode:#04X} must read the unindexed zero-page byte before its effective address"
            );
        }
    }

    #[test]
    fn indexed_read_performs_wrong_page_bus_access_on_page_crossing() {
        let (mut cpu, mut bus) = setup(&[0xA2, 0x17, 0xBD, 0xFF, 0x40]); // LDX #$17; LDA $40FF,X
        bus.set_controller_state(0, 1);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        cpu.step(&mut bus).unwrap();
        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 5);
        // The intermediate read hits $4016, consuming A from the controller and
        // leaving its value on the open bus subsequently read from unmapped $4116.
        assert_eq!(cpu.state().a, 0x41);
        assert_eq!(bus.read(0x4016) & 1, 0);
    }

    #[test]
    fn branch_page_crossing_adds_cycle_in_both_directions() {
        let mut bus = CpuBus::new();
        bus.write(0x06FD, 0xD0); // BNE from $06FD; offset is at $06FE, next PC=$06FF
        bus.write(0x06FE, 0x02); // target $0701 crosses page
        let mut cpu = Cpu::new();
        cpu.set_pc(0x06FD);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().pc, 0x0701);

        bus.write(0x0700, 0xD0); // branch backward across page from $0702 to $06FE
        bus.write(0x0701, 0xFC);
        cpu.set_pc(0x0700);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().pc, 0x06FE);
    }

    #[test]
    fn untaken_branch_always_uses_two_cycles_even_near_page_boundary() {
        let mut bus = CpuBus::new();
        bus.write(0x06FD, 0xD0);
        bus.write(0x06FE, 0x7F);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x06FD);
        // Z is set, so BNE is not taken.
        // Set status through a small instruction sequence rather than exposing a mutator.
        bus.write(0x0600, 0xA9);
        bus.write(0x0601, 0x00);
        cpu.set_pc(0x0600);
        cpu.step(&mut bus).unwrap();
        cpu.set_pc(0x06FD);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.state().pc, 0x06FF);
    }

    #[test]
    fn irq_is_deferred_while_interrupt_disable_is_set_and_pushes_state_when_enabled() {
        let (mut cpu, mut bus) = setup(&[0x58, 0xEA]); // CLI; NOP
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x07;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.write(0x4017, 0x00);
        // The frame-counter write resets the sequencer after its 3/4-cycle delay.
        bus.tick_apu(29_834);
        assert!(bus.irq_pending());
        // IRQ is masked before CLI, so CLI executes first.
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x58);
        let following = cpu.step(&mut bus).unwrap();
        assert_eq!(following.opcode, 0xEA, "CLI must allow one following instruction before IRQ entry");
        let irq = cpu.step(&mut bus).unwrap();
        assert_eq!(irq.cycles, 7);
        assert_eq!(cpu.state().pc, 0x0700);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
        assert_eq!(bus.read(0x01FD), 0x06); // return PC high byte
        assert_eq!(bus.read(0x01FC), 0x02); // return PC low byte after the deferred instruction
        assert_eq!(bus.read(0x01FB) & flags::BREAK, 0);
    }

    #[test]
    fn cli_then_plp_uses_the_pre_plp_i_sample_without_a_second_delay() {
        let (mut cpu, mut bus) = setup(&[0x58, 0x28, 0xEA]); // CLI; PLP; NOP
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x07;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.write(0x01FE, flags::INTERRUPT_DISABLE | flags::UNUSED);
        bus.write(0x4017, 0x00);
        bus.tick_apu(29_834);
        assert!(bus.irq_pending());

        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x58);
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x28);
        let irq = cpu.step(&mut bus).unwrap();
        assert_eq!(irq.opcode, 0xFE, "the IRQ must be taken immediately after PLP");
        assert_eq!(cpu.state().pc, 0x0700);
        assert_eq!(bus.read(0x01FE), 0x06);
        assert_eq!(bus.read(0x01FD), 0x02);
    }

    #[test]
    fn plp_defers_irq_polling_for_one_instruction_when_it_clears_interrupt_disable() {
        let (mut cpu, mut bus) = setup(&[0x28, 0xEA]); // PLP; NOP
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x07;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.write(0x01FE, flags::UNUSED); // PLP restores I=0 from the stack.
        bus.write(0x4017, 0x00);
        // The frame-counter write resets the sequencer after its 3/4-cycle delay.
        bus.tick_apu(29_834);
        assert!(bus.irq_pending());

        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x28);
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0xEA);
        let irq = cpu.step(&mut bus).unwrap();
        assert_eq!(irq.opcode, 0xFE);
        assert_eq!(irq.cycles, 7);
        assert_eq!(cpu.state().pc, 0x0700);
    }

    #[test]
    fn irq_is_not_taken_when_interrupt_disable_flag_is_set() {
        let (mut cpu, mut bus) = setup(&[0xEA]);
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x07;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.tick_apu(29_834);
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0xEA);
        assert_eq!(cpu.state().pc, 0x0601);
    }

    #[test]
    fn nmi_takes_priority_over_a_pending_apu_irq() {
        let (mut cpu, mut bus) = setup(&[0x58, 0xEA]); // CLI; NOP
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFA] = 0x00;
        image[16 + 0x3FFB] = 0x90;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x70;
        image[16 + 0x1000] = 0xEA;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        cpu.step(&mut bus).unwrap(); // Clear I before either interrupt.
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line(); // Seed the CPU-side NMI latch at this fixture boundary.
        bus.tick_apu(29_834);
        assert!(bus.irq_pending());
        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 7);
        assert_eq!(result.opcode, 0xFF, "NMI must win over maskable IRQ");
        assert_eq!(cpu.state().pc, 0x9000);
        assert!(bus.irq_pending(), "servicing NMI must not acknowledge the APU IRQ");
    }

    #[test]
    fn brk_pushes_incremented_pc_and_break_status_then_uses_irq_vector() {
        let (mut cpu, mut bus) = setup(&[0x00, 0xEA]);
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x34;
        image[16 + 0x3FFF] = 0x12;
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 7);
        assert_eq!(cpu.state().pc, 0x1234);
        assert_eq!(bus.read(0x01FD), 0x06);
        assert_eq!(bus.read(0x01FC), 0x02);
        assert_ne!(bus.read(0x01FB) & flags::BREAK, 0);
        assert_ne!(bus.read(0x01FB) & flags::UNUSED, 0);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
    }

    #[test]
    fn nmi_before_vector_latch_hijacks_both_irq_vector_bytes() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFA] = 0x78;
        image[16 + 0x3FFB] = 0x56;
        image[16 + 0x3FFE] = 0x34;
        image[16 + 0x3FFF] = 0x12;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line();

        let vector = Cpu::select_interrupt_vector(&mut bus, 0xFFFE);
        assert_eq!(vector, 0xFFFA);
        assert_eq!(Cpu::read_interrupt_vector(&mut bus, vector), 0x5678);
        assert!(!bus.take_nmi_request(), "the NMI edge is consumed by vector hijacking");
    }

    #[test]
    fn nmi_after_vector_latch_cannot_half_hijack_irq_vector() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFA] = 0x78;
        image[16 + 0x3FFB] = 0x56;
        image[16 + 0x3FFE] = 0x34;
        image[16 + 0x3FFF] = 0x12;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());

        // The IRQ vector is latched before the status push. An NMI arriving
        // after that point must not replace only the vector's high byte.
        let vector = Cpu::select_interrupt_vector(&mut bus, 0xFFFE);
        assert_eq!(vector, 0xFFFE);
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line();

        assert_eq!(Cpu::read_interrupt_vector(&mut bus, vector), 0x1234);
        assert!(bus.take_nmi_request(),
            "a late NMI remains pending instead of creating a mixed IRQ/NMI address");
    }

    #[test]
    fn nmi_during_final_brk_vector_cycle_waits_for_first_handler_instruction() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16] = 0x00; // BRK at $8000.
        image[16 + 0x1000] = 0x38; // SEC at IRQ vector $9000.
        image[16 + 0x1100] = 0xEA; // NOP at NMI vector $9100.
        image[16 + 0x3FFA] = 0x00;
        image[16 + 0x3FFB] = 0x91;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x90;

        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.write(0x2000, 0x80); // Enable NMI before VBlank.
        // Start 18 PPU dots before VBlank set. The NMI edge reaches the CPU
        // while BRK reads the vector high byte, after vector hijacking is done.
        bus.tick_ppu(241 * 341 + 324);

        let mut cpu = Cpu::new();
        cpu.set_pc(0x8000);
        bus.begin_cpu_instruction();
        let brk = cpu.step(&mut bus).unwrap();
        assert_eq!(bus.end_cpu_instruction(), 7);
        bus.finish_cpu_instruction();
        assert_eq!(brk.opcode, 0x00);
        assert_eq!(cpu.state.pc, 0x9000, "late NMI must not retroactively hijack the BRK vector");
        assert!(!bus.take_nmi_request(), "NMI sampled during BRK entry is deferred");

        bus.begin_cpu_instruction();
        let first_handler_instruction = cpu.step(&mut bus).unwrap();
        assert_eq!(bus.end_cpu_instruction(), 2);
        bus.finish_cpu_instruction();
        assert_eq!(first_handler_instruction.opcode, 0x38,
            "the first IRQ-handler instruction must execute before the deferred NMI");
        assert_eq!(cpu.state.pc, 0x9001);

        bus.begin_cpu_instruction();
        let nmi = cpu.step(&mut bus).unwrap();
        assert_eq!(bus.end_cpu_instruction(), 7);
        bus.finish_cpu_instruction();
        assert_eq!(nmi.opcode, 0xFF);
        assert_eq!(cpu.state.pc, 0x9100);
    }

    #[test]
    fn indirect_jmp_reproduces_the_original_6502_page_wrap_bug() {
        let mut bus = CpuBus::new();
        // JMP ($02FF) reads its high byte from $0200 on the NMOS 6502/2A03,
        // not from $0300. Keep a conflicting value at $0300 to catch regressions.
        bus.write(0x0600, 0x6C);
        bus.write(0x0601, 0xFF);
        bus.write(0x0602, 0x02);
        bus.write(0x02FF, 0x34);
        bus.write(0x0200, 0x12);
        bus.write(0x0300, 0x56);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 5);
        assert_eq!(cpu.state().pc, 0x1234);
    }

    #[test]
    fn indexed_store_performs_dummy_read_before_writing_target() {
        let mut bus = CpuBus::new();
        bus.set_controller_state(0, 0b0000_0010); // A=0, B=1.
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        bus.write(0x0600, 0x9D); // STA $40FF,X; dummy read is $4016.
        bus.write(0x0601, 0xFF);
        bus.write(0x0602, 0x40);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.x = 0x17;
        cpu.state.a = 0x55;

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 5);
        assert_eq!(bus.read(0x4016) & 1, 1, "dummy read must advance the controller shift register");
    }

    #[test]
    fn adc_and_sbc_remain_binary_when_decimal_flag_is_set_on_the_2a03() {
        let (mut cpu, mut bus) = setup(&[
            0xF8,       // SED: the 2A03 stores D but ignores decimal arithmetic.
            0xA9, 0x09, // LDA #$09
            0x18,       // CLC
            0x69, 0x01, // ADC #$01 -> $0A, not BCD $10
            0x38,       // SEC
            0xE9, 0x01, // SBC #$01 -> $09, not BCD $09 via decimal correction
        ]);

        for _ in 0..4 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.state().a, 0x0A);
        assert_ne!(cpu.state().status & flags::DECIMAL, 0);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a, 0x09);
        assert_ne!(cpu.state().status & flags::DECIMAL, 0);
    }

    #[test]
    fn status_flag_instructions_and_php_plp_round_trip_are_consistent() {
        let (mut cpu, mut bus) = setup(&[
            0x38, // SEC
            0xF8, // SED (decimal flag is stored, arithmetic remains 2A03 binary)
            0xB8, // CLV
            0x58, // CLI
            0x08, // PHP
            0x18, // CLC
            0xD8, // CLD
            0x78, // SEI
            0x28, // PLP
        ]);
        for _ in 0..5 { cpu.step(&mut bus).unwrap(); }
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_ne!(cpu.state().status & flags::DECIMAL, 0);
        assert_eq!(cpu.state().status & flags::OVERFLOW, 0);
        assert_eq!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);

        for _ in 0..3 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.state().status & flags::CARRY, 0);
        assert_eq!(cpu.state().status & flags::DECIMAL, 0);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
        cpu.step(&mut bus).unwrap(); // PLP restores the status captured by PHP.
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_ne!(cpu.state().status & flags::DECIMAL, 0);
        assert_eq!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
        assert_ne!(cpu.state().status & flags::UNUSED, 0);
        assert_eq!(cpu.state().status & flags::BREAK, 0);
    }

    #[test]
    fn all_stable_unofficial_rmw_opcodes_are_recognized() {
        let opcodes = [
            0x03, 0x07, 0x0F, 0x13, 0x17, 0x1B, 0x1F,
            0x23, 0x27, 0x2F, 0x33, 0x37, 0x3B, 0x3F,
            0x43, 0x47, 0x4F, 0x53, 0x57, 0x5B, 0x5F,
            0x63, 0x67, 0x6F, 0x73, 0x77, 0x7B, 0x7F,
            0xC3, 0xC7, 0xCF, 0xD3, 0xD7, 0xDB, 0xDF,
            0xE3, 0xE7, 0xEF, 0xF3, 0xF7, 0xFB, 0xFF,
        ];
        assert_eq!(opcodes.len(), 42);
        for opcode in opcodes {
            assert!(Cpu::is_unofficial_rmw(opcode), "opcode {opcode:#04X} not recognized");
        }
        for opcode in [0x02, 0x04, 0x0B, 0x20, 0x80, 0xA9, 0xEA, 0xFF_u8.wrapping_sub(1)] {
            assert!(!Cpu::is_unofficial_rmw(opcode), "unexpected RMW opcode {opcode:#04X}");
        }
    }

    #[test]
    fn unofficial_composite_rmw_families_update_memory_registers_and_flags() {
        let (mut cpu, mut bus) = setup(&[
            0x07, 0x10, // SLO $10
            0x27, 0x11, // RLA $11
            0x47, 0x12, // SRE $12
            0x67, 0x13, // RRA $13
            0xC7, 0x14, // DCP $14
            0xE7, 0x15, // ISC $15
        ]);
        for (address, value) in [(0x10, 0x40), (0x11, 0x03), (0x12, 0x03), (0x13, 0x02), (0x14, 0x05), (0x15, 0x01)] {
            bus.write(address, value);
        }
        cpu.state.a = 0x01;
        cpu.state.status |= flags::CARRY;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x10), 0x80);
        assert_eq!(cpu.state.a, 0x81); // SLO
        assert_ne!(cpu.state.status & flags::NEGATIVE, 0);

        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x11), 0x06);
        assert_eq!(cpu.state.a, 0x00); // RLA
        assert_ne!(cpu.state.status & flags::ZERO, 0);

        cpu.state.a = 0xFF;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x12), 0x01);
        assert_eq!(cpu.state.a, 0xFE); // SRE

        cpu.state.a = 0x10;
        cpu.state.status &= !flags::CARRY;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x13), 0x01);
        assert_eq!(cpu.state.a, 0x11); // RRA

        cpu.state.a = 0x04;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x14), 0x04);
        assert_ne!(cpu.state.status & flags::ZERO, 0); // DCP compares equal

        cpu.state.a = 0x10;
        cpu.state.status |= flags::CARRY;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x15), 0x02);
        assert_eq!(cpu.state.a, 0x0E); // ISC: $10 - $02
    }

    #[test]
    fn unofficial_immediate_anc_alr_arr_and_axs_update_expected_state() {
        // ANC #$80: A=$80, N and C set. ALR #$03: A=$01, C set.
        // ARR #$FF with C set rotates $01 to $80; reload A=$03 before testing AXS.
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0xFF, // LDA #$FF
            0x0B, 0x80, // ANC #$80 -> A=$80, C=N=1
            0xA9, 0x03, // LDA #$03
            0x4B, 0x03, // ALR #$03 -> A=$01, C=1
            0x6B, 0xFF, // ARR #$FF -> A=$80, C=0, N=1, V=0
            0xA9, 0x03, // LDA #$03 (prepare A & X = $03 for AXS)
            0xA2, 0x03, // LDX #$03
            0xCB, 0x01, // AXS #$01 -> X=$02, C=1
        ]);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.state().a, 0x80);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_ne!(cpu.state().status & flags::NEGATIVE, 0);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a, 0x01);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a, 0x80);
        assert_eq!(cpu.state().status & flags::CARRY, 0);
        assert_ne!(cpu.state().status & flags::NEGATIVE, 0);
        assert_eq!(cpu.state().status & flags::OVERFLOW, 0);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap(); // AXS #$01
        assert_eq!(cpu.state().x, 0x02);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_eq!(cpu.state().status & flags::ZERO, 0);
    }

    #[test] fn kil_opcode_is_modeled_as_a_cpu_jam() {
        let (mut c, mut b) = setup(&[0x02, 0xA9, 0x55]);
        assert_eq!(c.step(&mut b).unwrap().cycles, 2);
        assert_eq!(c.step(&mut b).unwrap().cycles, 1);
        assert_eq!(c.state().pc, 0x0601);
        assert_eq!(c.state().a, 0);
    }
    #[test]
    fn nmi_pushes_cpu_state_and_jumps_to_nmi_vector() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFA] = 0x00; // $FFFA points to the $9000 NMI handler
        image[16 + 0x3FFB] = 0x90;
        image[16 + 0x0600] = 0xEA;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        let mut cpu = Cpu::new();
        cpu.set_pc(0x8600);
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line(); // Seed the CPU-side NMI latch at this fixture boundary.
        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 7);
        assert_eq!(result.opcode, 0xFF);
        assert_eq!(cpu.state().pc, 0x9000);
        assert_eq!(bus.read(0x01FD), 0x86);
        assert_eq!(bus.read(0x01FC), 0x00);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
    }

    #[test] fn reset_loads_vector_from_nrom_cartridge() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFC] = 0x34;
        image[16 + 0x3FFD] = 0x12;
        let cartridge = crate::cartridge::Cartridge::parse(&image).unwrap();
        let mut bus = CpuBus::new();
        bus.insert_cartridge(cartridge);
        let mut cpu = Cpu::new();
        cpu.reset(&mut bus);
        assert_eq!(cpu.state().pc, 0x1234);
        assert_eq!(cpu.state().sp, 0xFD);
        assert_eq!(cpu.total_cycles(), 7);
    }
    #[test]
    fn reset_runs_seven_bus_cycles_and_soft_reset_decrements_live_stack() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFC] = 0x34;
        image[16 + 0x3FFD] = 0x12;
        let cartridge = crate::cartridge::Cartridge::parse(&image).unwrap();
        let mut bus = CpuBus::new();
        bus.insert_cartridge(cartridge);
        let mut cpu = Cpu::new();

        cpu.reset(&mut bus);
        assert_eq!(cpu.state().pc, 0x1234);
        assert_eq!(cpu.state().sp, 0xFD);
        assert_eq!(cpu.total_cycles(), 7);
        assert_eq!(bus.ppu_position(), (261, 0));

        cpu.state.a = 0x12;
        cpu.state.x = 0x34;
        cpu.state.y = 0x56;
        cpu.state.status = flags::CARRY | flags::ZERO | flags::BREAK;
        cpu.state.sp = 0x80;
        cpu.reset(&mut bus);
        assert_eq!(cpu.state().a, 0x12, "hardware reset must preserve A");
        assert_eq!(cpu.state().x, 0x34, "hardware reset must preserve X");
        assert_eq!(cpu.state().y, 0x56, "hardware reset must preserve Y");
        assert_eq!(cpu.state().status, flags::CARRY | flags::ZERO | flags::INTERRUPT_DISABLE | flags::UNUSED,
            "hardware reset must preserve condition flags, set I, and clear the nonphysical B flag");
        assert_eq!(cpu.state().sp, 0x7D, "soft reset must decrement the existing SP three times");
        assert_eq!(cpu.total_cycles(), 14);
        assert_eq!(bus.ppu_position(), (261, 0));
    }

    #[test] fn indexed_zero_page_and_absolute_reads_work() {
        let (mut cpu, mut bus) = setup(&[0xA2, 0x01, 0xB5, 0x20, 0xBD, 0xFF, 0x02]);
        bus.write(0x0021, 0x35);
        bus.write(0x0300, 0xA7);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().a, 0x35);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().a, 0xA7);
    }
    #[test] fn indexed_indirect_load_and_store_work() {
        let (mut cpu, mut bus) = setup(&[0xA2, 0x04, 0xA1, 0x20, 0x81, 0x20]);
        bus.write(0x0024, 0x00);
        bus.write(0x0025, 0x02);
        bus.write(0x0200, 0x6C);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().a, 0x6C);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(bus.read(0x0200), 0x6C);
    }
    #[test] fn shifts_rotate_and_bit_set_expected_flags() {
        let (mut c, mut b) = setup(&[0xA9, 0x81, 0x0A, 0x6A, 0xA9, 0xC0, 0x85, 0x10, 0x24, 0x10]);
        c.step(&mut b).unwrap();
        assert_eq!(c.state().a, 0x81);
        c.step(&mut b).unwrap();
        assert_eq!(c.state().a, 0x02);
        assert_ne!(c.state().status & flags::CARRY, 0);
        c.step(&mut b).unwrap();
        assert_eq!(c.state().a, 0x81);
        assert_eq!(c.state().status & flags::CARRY, 0);
        c.step(&mut b).unwrap();
        c.step(&mut b).unwrap();
        c.step(&mut b).unwrap();
        assert_eq!(c.state().a, 0xC0);
        assert_ne!(c.state().status & flags::NEGATIVE, 0);
        assert_ne!(c.state().status & flags::OVERFLOW, 0);
    }

    #[test] fn adc_sbc_and_indexed_logical_ops_work() {
        let (mut c, mut b) = setup(&[0xA9, 0x10, 0x69, 0x05, 0xE9, 0x02, 0xA2, 1, 0x15, 0x20, 0x55, 0x20]);
        b.write(0x21, 0x03);
        for _ in 0..6 { c.step(&mut b).unwrap(); }
        assert_eq!(c.state().a, 0x10);
    }

    #[test]
    fn and_absolute_y_and_indirect_y_apply_page_cross_penalty() {
        let (mut cpu, mut bus) = setup(&[
            0xA0, 0x01,             // LDY #1
            0xA9, 0xFF,             // LDA #$FF
            0x39, 0xFF, 0x02,       // AND $02FF,Y -> $0300 (cross)
            0x31, 0x20,             // AND ($20),Y -> $0300 (cross)
        ]);
        bus.write(0x0300, 0x7F);
        bus.write(0x20, 0xFF);
        bus.write(0x21, 0x02);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().a, 0x7F);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().a, 0x7F);
    }

    #[test]
    fn cmp_zero_page_and_indirect_y_update_flags_and_cycles() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0x80,       // LDA #$80
            0xC5, 0x20,       // CMP $20
            0xA0, 0x01,       // LDY #1
            0xD1, 0x30,       // CMP ($30),Y
        ]);
        bus.write(0x20, 0x80);
        bus.write(0x30, 0xFF);
        bus.write(0x31, 0x02);
        bus.write(0x0300, 0x7F);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_ne!(cpu.state().status & flags::ZERO, 0);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_eq!(cpu.state().a, 0x80);
    }

    #[test]
    fn bit_sets_zero_negative_and_overflow_from_memory() {
        let (mut cpu, mut bus) = setup(&[0xA9, 0x40, 0x24, 0x10, 0xA9, 0x00, 0x2C, 0x10, 0x02]);
        bus.write(0x10, 0xC0);
        bus.write(0x0210, 0x80);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().status & flags::ZERO, 0);
        assert_ne!(cpu.state().status & flags::NEGATIVE, 0);
        assert_ne!(cpu.state().status & flags::OVERFLOW, 0);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_ne!(cpu.state().status & flags::ZERO, 0);
        assert_ne!(cpu.state().status & flags::NEGATIVE, 0);
        assert_eq!(cpu.state().status & flags::OVERFLOW, 0);
    }

    #[test] fn indirect_jmp_preserves_original_6502_page_wrap_bug() {
        let (mut cpu, mut bus) = setup(&[0x6C, 0xFF, 0x02]);
        bus.write(0x02FF, 0x34);
        bus.write(0x0200, 0x12);
        bus.write(0x0300, 0x99);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().pc, 0x1234);
    }

    #[test]
    fn rti_restores_status_and_program_counter_from_stack() {
        let (mut cpu, mut bus) = setup(&[0x40]);
        bus.write(0x01FE, flags::CARRY | flags::OVERFLOW | flags::BREAK);
        bus.write(0x01FF, 0x34);
        bus.write(0x0100, 0x12);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().pc, 0x1234);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_ne!(cpu.state().status & flags::OVERFLOW, 0);
        assert_eq!(cpu.state().status & flags::BREAK, 0);
        assert_ne!(cpu.state().status & flags::UNUSED, 0);
        assert_eq!(cpu.state().sp, 0x00);
    }

    #[test] fn jsr_and_rts_round_trip() {
        let (mut c, mut b) = setup(&[0x20, 6, 6, 0xA9, 0x55, 0xEA, 0xA9, 0x77, 0x60]);
        c.step(&mut b).unwrap(); assert_eq!(c.state().pc, 0x0606);
        c.step(&mut b).unwrap(); c.step(&mut b).unwrap();
        assert_eq!(c.state().pc, 0x0603);
        c.step(&mut b).unwrap(); assert_eq!(c.state().a, 0x55);
    }

    #[test]
    fn indexed_inc_performs_dummy_read_before_target_access() {
        let (mut cpu, mut bus) = setup(&[
            0xA2, 0x17,             // LDX #$17
            0xFE, 0xFF, 0x40,       // INC $40FF,X: dummy read $4016, target $4116
            0xAD, 0x16, 0x40,       // LDA $4016: should now read controller B
        ]);
        bus.set_controller_state(0, 0b0000_0010);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 7);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a & 1, 1, "indexed INC must consume controller A during its dummy read");
    }

    #[test]
    fn unofficial_xaa_uses_common_and_mask_model() {
        let (mut cpu, mut bus) = setup(&[0x8B, 0xF3]);
        cpu.state.a = 0xCC;
        cpu.state.x = 0x5A;
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.state.a, 0x40);
        assert_eq!(cpu.state.status & (flags::NEGATIVE | flags::ZERO), 0);
    }

    #[test]
    fn absolute_x_unofficial_nop_preserves_page_cross_cycles() {
        let (mut cpu, mut bus) = setup(&[0xA2, 0x01, 0x1C, 0xFF, 0x40]);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state.pc, 0x0605);
    }

    #[test]
    fn unofficial_rmw_updates_memory_accumulator_and_carry() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0x01,       // LDA #$01
            0x07, 0x20,       // SLO $20: ASL memory, then ORA into A
        ]);
        bus.write(0x20, 0x81);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x20), 0x02);
        assert_eq!(cpu.state().a, 0x03);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
    }

    #[test]
    fn indirect_addressing_wraps_pointer_reads_inside_zero_page() {
        let (mut cpu, mut bus) = setup(&[
            0xA2, 0x01, // LDX #1
            0xA1, 0xFE, // LDA ($FE,X): pointer wraps to $FF, high byte wraps to $00
            0xA0, 0x01, // LDY #1
            0xB1, 0xFF, // LDA ($FF),Y: high byte comes from $00
        ]);
        bus.write(0x00FF, 0x00);
        bus.write(0x0000, 0x02);
        bus.write(0x0001, 0x03);
        bus.write(0x0200, 0x5A);
        bus.write(0x0201, 0xA5);

        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().a, 0x5A);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().a, 0xA5);
    }

    #[test]
    fn taken_branches_charge_page_crossing_cycles_in_both_directions() {
        let (mut cpu, mut bus) = setup(&[]);
        // BNE at $06FD: after fetching its operand PC=$06FF, +2 crosses into $07xx.
        bus.write(0x06FD, 0xD0);
        bus.write(0x06FE, 0x02);
        cpu.set_pc(0x06FD);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().pc, 0x0701);

        // Put the next branch at $0700 and use a negative offset to cross back to $06xx.
        bus.write(0x0700, 0xD0);
        bus.write(0x0701, 0xFC); // PC=$0702, -4 => $06FE
        cpu.set_pc(0x0700);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.state().pc, 0x06FE);
    }

    #[test]
    fn unofficial_nop_encodings_consume_operands_without_changing_registers_or_flags() {
        let program = [
            0xA9, 0x55,       // LDA #$55
            0xA2, 0x01,       // LDX #1
            0xA0, 0x80,       // LDY #$80
            0x04, 0x20,       // NOP zero page
            0x14, 0x20,       // NOP zero page,X
            0x80, 0xEA,       // NOP immediate (operand itself is an opcode byte)
            0x0C, 0x00, 0x02, // NOP absolute
            0x1A,             // NOP implied
        ];
        let (mut cpu, mut bus) = setup(&program);
        bus.write(0x0020, 0xAA);
        bus.write(0x0021, 0xBB);
        bus.write(0x0200, 0xCC);
        for _ in 0..3 { cpu.step(&mut bus).unwrap(); }
        let before = cpu.state();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 3);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.state().a, before.a);
        assert_eq!(cpu.state().x, before.x);
        assert_eq!(cpu.state().y, before.y);
        assert_eq!(cpu.state().status, before.status);
    }

    #[test]
    fn unofficial_absolute_x_nop_charges_page_cross_cycle() {
        let (mut cpu, mut bus) = setup(&[0xA2, 0x01, 0x1C, 0xFF, 0x02]);
        bus.write(0x0300, 0x42);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().pc, 0x0605);
    }


    #[test]
    fn unofficial_rmw_slo_covers_all_seven_addressing_modes_and_nominal_cycles() {
        let program = [
            0xA2, 0x01,             // LDX #1
            0xA0, 0x01,             // LDY #1
            0x03, 0x20,             // SLO ($20,X) -> $0200
            0x07, 0x24,             // SLO $24
            0x0F, 0x01, 0x02,       // SLO $0201
            0x13, 0x30,             // SLO ($30),Y -> $0201
            0x17, 0x23,             // SLO $23,X -> $24
            0x1B, 0xFF, 0x01,       // SLO $01FF,Y -> $0200
            0x1F, 0xFF, 0x01,       // SLO $01FF,X -> $0200
        ];
        let (mut cpu, mut bus) = setup(&program);
        bus.write(0x0021, 0x00);
        bus.write(0x0022, 0x02);
        bus.write(0x0030, 0x00);
        bus.write(0x0031, 0x02);
        bus.write(0x0024, 0x01);
        bus.write(0x0200, 0x01);
        bus.write(0x0201, 0x01);

        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2); // LDX
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2); // LDY
        for expected_cycles in [8, 5, 6, 8, 6, 7, 7] {
            let result = cpu.step(&mut bus).unwrap();
            assert_eq!(result.cycles, expected_cycles, "opcode {:#04X}", result.opcode);
        }
        assert_eq!(bus.read(0x0200), 0x08); // Three RMW instructions target this byte.
        assert_eq!(bus.read(0x0201), 0x04); // Two RMW instructions target this byte.
        assert_eq!(bus.read(0x0024), 0x04); // Zero-page and zero-page,X forms.
    }
    #[test]
    fn ahx_indirect_indexed_uses_pointer_base_for_mask_and_page_corruption() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0xFF, // LDA #$FF
            0xA2, 0x0F, // LDX #$0F
            0xA0, 0x02, // LDY #$02
            0x93, 0x10, // AHX ($10),Y
        ]);
        bus.write(0x0010, 0xFF);
        bus.write(0x0011, 0x20);
        for _ in 0..3 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(bus.read(0x0101), 0x01);
    }

    #[test]
    fn unstable_indexed_stores_mask_data_and_model_page_cross_corruption() {
        let (mut cpu, mut bus) = setup(&[
            0xA2, 0x0F,       // LDX #$0F
            0xA0, 0x02,       // LDY #$02
            0x9E, 0xFF, 0x20, // SHX $20FF,Y -> crossing writes $01 to $0101
            0xA9, 0xFF,       // LDA #$FF
            0x9F, 0x10, 0x02, // AHX $0210,Y -> $0212, mask $03, value $03
            0x9C, 0x10, 0x02, // SHY $0210,X -> $021F, value $03 & Y = $02
        ]);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x0101), 0x01);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 2);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x0212), 0x03);
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(bus.read(0x021F), 0x02);
    }

    #[test]
    fn tas_sets_stack_pointer_before_masked_store() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0x3F,       // LDA #$3F
            0xA2, 0x1F,       // LDX #$1F
            0xA0, 0x01,       // LDY #$01
            0x9B, 0x00, 0x02, // TAS $0200,Y: SP=A&X=$1F; value=$1F & $03=$03
        ]);
        for _ in 0..3 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 5);
        assert_eq!(cpu.state().sp, 0x1F);
        assert_eq!(bus.read(0x0201), 0x03);
    }
    #[test]
    fn kil_opcodes_jam_cpu_until_reset() {
        for opcode in [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2] {
            let (mut cpu, mut bus) = setup(&[opcode, 0xA9, 0x55]);
            let before_pc = cpu.state().pc;
            let first = cpu.step(&mut bus).unwrap();
            assert_eq!(first.opcode, opcode);
            assert_eq!(first.cycles, 2);
            assert_eq!(cpu.state().pc, before_pc + 1);

            let jammed = cpu.step(&mut bus).unwrap();
            assert_eq!(jammed.opcode, opcode);
            assert_eq!(jammed.cycles, 1);
            assert_eq!(cpu.state().pc, before_pc + 1, "KIL must stop instruction fetch");
            assert_eq!(cpu.state().a, 0, "the following LDA must not execute");

            cpu.reset(&mut bus);
            cpu.set_pc(0x0600);
            assert_eq!(cpu.step(&mut bus).unwrap().opcode, opcode);
        }
    }

    #[test]
    fn unofficial_rmw_families_chain_shift_compare_and_arithmetic_flags() {
        let (mut cpu, mut bus) = setup(&[
            0xA9, 0xFF,       // LDA #$FF
            0x07, 0x10,       // SLO $10
            0x27, 0x11,       // RLA $11
            0x47, 0x12,       // SRE $12
            0x67, 0x13,       // RRA $13
            0xC7, 0x14,       // DCP $14
            0xE7, 0x15,       // ISC $15
        ]);
        bus.write(0x0010, 0x80);
        bus.write(0x0011, 0x80);
        bus.write(0x0012, 0x03);
        bus.write(0x0013, 0x02);
        bus.write(0x0014, 0x02);
        bus.write(0x0015, 0x01);
        for expected in [2, 5, 5, 5, 5, 5, 5] {
            assert_eq!(cpu.step(&mut bus).unwrap().cycles, expected);
        }
        assert_eq!(bus.read(0x0010), 0x00);
        assert_eq!(bus.read(0x0011), 0x01);
        assert_eq!(bus.read(0x0012), 0x01);
        assert_eq!(bus.read(0x0013), 0x81);
        assert_eq!(bus.read(0x0014), 0x01);
        assert_eq!(bus.read(0x0015), 0x02);
        assert_ne!(cpu.state().status & flags::UNUSED, 0);
    }

}


#[cfg(test)]
mod interrupt_bus_cycle_regression_tests {
    use super::*;

    #[test]
    fn nmi_entry_performs_two_dummy_reads_before_pushing_state() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFA] = 0x00;
        image[16 + 0x3FFB] = 0x90;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.set_controller_state(0, 0b0000_0001);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);

        let mut cpu = Cpu::new();
        cpu.set_pc(0x4016); // Reads here shift the controller serial port.
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line(); // Seed the CPU-side NMI latch at this fixture boundary.

        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 7);
        assert_eq!(cpu.state().pc, 0x9000);
        assert_eq!(bus.read(0x4016) & 1, 0, "two discarded reads must consume the first two controller bits");
    }
}


#[cfg(test)]
mod brk_stack_regression_tests {
    use super::*;

    #[test]
    fn brk_pushes_pc_after_padding_and_break_marked_status() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        // Interrupt vectors are read from cartridge PRG-ROM, not writable CPU RAM.
        image[16 + 0x3FFE] = 0x34;
        image[16 + 0x3FFF] = 0x12;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.write(0x0600, 0x00);
        bus.write(0x0601, 0xEA);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 7);
        assert_eq!(cpu.state().pc, 0x1234);
        assert_eq!(bus.read(0x01FD), 0x06, "BRK pushes the high byte of PC after its padding byte");
        assert_eq!(bus.read(0x01FC), 0x02, "BRK return address points after the padding byte");
        assert_eq!(bus.read(0x01FB) & (flags::BREAK | flags::UNUSED), flags::BREAK | flags::UNUSED);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);
    }
    #[test]
    fn brk_padding_byte_read_advances_controller_serial_port() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x3FFE] = 0x00;
        image[16 + 0x3FFF] = 0x90;
        let mut bus = CpuBus::new();
        bus.insert_cartridge(crate::cartridge::Cartridge::parse(&image).unwrap());
        bus.set_controller_state(0, 0b0000_0001);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);

        // $4015 supplies BRK as the opcode; the padding byte is read from $4016.
        bus.write(0x4015, 0x00);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x4015);
        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.opcode, 0x00);
        assert_eq!(cpu.state().pc, 0x9000);
        assert_eq!(bus.read(0x4016) & 1, 0,
            "BRK must consume the first controller bit while reading its padding byte");
    }

}


#[cfg(test)]

#[cfg(test)]
mod indirect_jump_and_branch_regressions {
    use super::*;

    #[test]
    fn indirect_jmp_wraps_high_byte_read_inside_pointer_page() {
        let (mut cpu, mut bus) = {
            let mut bus = CpuBus::new();
            bus.write(0x0600, 0x6C); // JMP ($02FF)
            bus.write(0x0601, 0xFF);
            bus.write(0x0602, 0x02);
            bus.write(0x02FF, 0x34);
            bus.write(0x0200, 0x12);
            bus.write(0x0300, 0x99); // The NMOS 6502 does not read this address.
            let mut cpu = Cpu::new();
            cpu.set_pc(0x0600);
            (cpu, bus)
        };

        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.cycles, 5);
        assert_eq!(cpu.state().pc, 0x1234);
    }

    #[test]
    fn taken_branch_reports_three_cycles_without_crossing_and_four_with_crossing() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0xD0);
        bus.write(0x0601, 0xFE);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.status &= !flags::ZERO;
        let same_page = cpu.step(&mut bus).unwrap();
        assert_eq!(same_page.cycles, 3);
        assert_eq!(cpu.state().pc, 0x0600);

        cpu.set_pc(0x06FC);
        bus.write(0x06FC, 0xD0);
        bus.write(0x06FD, 0x02); // $06FE + 2 -> $0700.
        let cross_page = cpu.step(&mut bus).unwrap();
        assert_eq!(cross_page.cycles, 4);
        assert_eq!(cpu.state().pc, 0x0700);
    }
}


#[cfg(test)]
mod indexed_read_and_decimal_regressions {
    use super::*;

    #[test]
    fn indexed_absolute_load_adds_cycle_only_when_crossing_page() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0xB9); // LDA $06FF,Y
        bus.write(0x0601, 0xFF);
        bus.write(0x0602, 0x06);
        bus.write(0x06FF, 0x11);
        bus.write(0x0700, 0x22);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.y = 0;
        let same_page = cpu.step(&mut bus).unwrap();
        assert_eq!(same_page.cycles, 4);
        assert_eq!(cpu.state().a, 0x11);

        cpu.set_pc(0x0600);
        cpu.state.y = 1;
        let crossed = cpu.step(&mut bus).unwrap();
        assert_eq!(crossed.cycles, 5);
        assert_eq!(cpu.state().a, 0x22);
    }

    #[test]
    fn nes_2a03_adc_ignores_decimal_flag() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0x69); // ADC #$01
        bus.write(0x0601, 0x01);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.a = 0x09;
        cpu.state.status |= flags::DECIMAL;
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.state().a, 0x0A, "the NES 2A03 does not perform BCD arithmetic");
    }
}


#[cfg(test)]
mod indexed_indirect_cycle_regressions {
    use super::*;

    #[test]
    fn indirect_indexed_load_adds_a_cycle_only_on_page_crossing() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0xB1); // LDA ($20),Y
        bus.write(0x0601, 0x20);
        bus.write(0x0020, 0xFF);
        bus.write(0x0021, 0x06);
        bus.write(0x06FF, 0x34);
        bus.write(0x0700, 0x56);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.y = 0;
        let same_page = cpu.step(&mut bus).unwrap();
        assert_eq!(same_page.cycles, 5);
        assert_eq!(cpu.state().a, 0x34);

        cpu.set_pc(0x0600);
        cpu.state.y = 1;
        let crossed = cpu.step(&mut bus).unwrap();
        assert_eq!(crossed.cycles, 6);
        assert_eq!(cpu.state().a, 0x56);
    }
}


#[cfg(test)]
mod unofficial_rmw_addressing_matrix_regressions {
    use super::*;

    fn setup(program: &[u8]) -> (Cpu, CpuBus) {
        let mut bus = CpuBus::new();
        for (i, value) in program.iter().copied().enumerate() {
            bus.write(0x0600 + i as u16, value);
        }
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        (cpu, bus)
    }

    const CYCLES: [u8; 7] = [8, 5, 6, 8, 6, 7, 7];
    const OPERANDS: [[u8; 2]; 7] = [
        [0x20, 0x00], // (indirect,X)
        [0x30, 0x00], // zero page
        [0x00, 0x03], // absolute
        [0x24, 0x00], // (indirect),Y
        [0x2C, 0x00], // zero page,X
        [0xFF, 0x02], // absolute,Y (page crossing)
        [0xFF, 0x02], // absolute,X (page crossing)
    ];
    const FAMILIES: [[u8; 7]; 5] = [
        [0x23, 0x27, 0x2F, 0x33, 0x37, 0x3B, 0x3F], // RLA
        [0x43, 0x47, 0x4F, 0x53, 0x57, 0x5B, 0x5F], // SRE
        [0x63, 0x67, 0x6F, 0x73, 0x77, 0x7B, 0x7F], // RRA
        [0xC3, 0xC7, 0xCF, 0xD3, 0xD7, 0xDB, 0xDF], // DCP
        [0xE3, 0xE7, 0xEF, 0xF3, 0xF7, 0xFB, 0xFF], // ISC
    ];

    fn configure_target(bus: &mut CpuBus, cpu: &mut Cpu, mode: usize) -> u16 {
        match mode {
            0 => {
                cpu.state.x = 4;
                bus.write(0x0024, 0x00);
                bus.write(0x0025, 0x03);
                0x0300
            }
            1 => 0x0030,
            2 => 0x0300,
            3 => {
                cpu.state.y = 1;
                bus.write(0x0024, 0xFF);
                bus.write(0x0025, 0x02);
                0x0300
            }
            4 => {
                cpu.state.x = 4;
                0x0030
            }
            5 => {
                cpu.state.y = 1;
                0x0300
            }
            _ => {
                cpu.state.x = 1;
                0x0300
            }
        }
    }

    #[test]
    fn rla_sre_rra_dcp_and_isc_cover_every_addressing_mode() {
        for (family, opcodes) in FAMILIES.iter().enumerate() {
            for (mode, opcode) in opcodes.iter().copied().enumerate() {
                let operands = OPERANDS[mode];
                let (mut cpu, mut bus) = setup(&[opcode, operands[0], operands[1]]);
                let target = configure_target(&mut bus, &mut cpu, mode);
                bus.write(target, 0x03);
                cpu.state.status |= flags::UNUSED;
                let expected_memory = match family {
                    0 => { cpu.state.a = 0xF0; cpu.state.status |= flags::CARRY; 0x07 }
                    1 => { cpu.state.a = 0xF0; cpu.state.status &= !flags::CARRY; 0x01 }
                    2 => { cpu.state.a = 0x10; cpu.state.status &= !flags::CARRY; 0x01 }
                    3 => { cpu.state.a = 0x02; cpu.state.status &= !flags::CARRY; 0x02 }
                    _ => { cpu.state.a = 0x10; cpu.state.status |= flags::CARRY; 0x04 }
                };

                assert_eq!(cpu.step(&mut bus).unwrap().cycles, CYCLES[mode],
                    "opcode {opcode:#04X} has incorrect nominal cycles");
                assert_eq!(bus.read(target), expected_memory,
                    "opcode {opcode:#04X} modified the wrong address or byte");

                match family {
                    0 => assert_eq!(cpu.state.a, 0x00, "RLA must AND the rotated byte into A"),
                    1 => assert_eq!(cpu.state.a, 0xF1, "SRE must XOR the shifted byte into A"),
                    2 => assert_eq!(cpu.state.a, 0x12, "RRA must feed rotate carry into ADC"),
                    3 => {
                        assert_ne!(cpu.state.status & flags::CARRY, 0, "DCP compare should set carry on equality");
                        assert_ne!(cpu.state.status & flags::ZERO, 0, "DCP compare should set zero on equality");
                    }
                    _ => assert_eq!(cpu.state.a, 0x0C, "ISC must increment memory then subtract with carry"),
                }
            }
        }
    }
}

#[cfg(test)]
mod indirect_addressing_bus_trace_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    fn reads(bus: &CpuBus) -> Vec<u16> {
        bus.bus_trace()
            .iter()
            .filter(|entry| entry.kind == CpuBusAccessKind::Read)
            .map(|entry| entry.address)
            .collect()
    }

    #[test]
    fn indexed_indirect_x_wraps_pointer_in_zero_page_and_keeps_dummy_read() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0xA1); // LDA ($FF,X)
        bus.write(0x0601, 0xFF);
        bus.write(0x00FF, 0x34);
        bus.write(0x0000, 0x12); // Pointer high byte wraps from $FF to $00.
        bus.write(0x1234, 0xA7);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.x = 0;
        bus.clear_bus_trace();

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 6);
        assert_eq!(cpu.state.a, 0xA7);
        assert_eq!(reads(&bus), [0x0600, 0x0601, 0x00FF, 0x00FF, 0x0000, 0x1234]);
    }

    #[test]
    fn indirect_indexed_y_reads_wrong_page_before_cross_page_data() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0xB1); // LDA ($20),Y
        bus.write(0x0601, 0x20);
        bus.write(0x0020, 0xFF);
        bus.write(0x0021, 0x06); // Base $06FF + Y=1 => $0700.
        bus.write(0x0600, 0xB1); // Wrong-page read at $0600 is still observable.
        bus.write(0x0700, 0x5C);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.y = 1;
        bus.clear_bus_trace();

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 6);
        assert_eq!(cpu.state.a, 0x5C);
        assert_eq!(reads(&bus), [0x0600, 0x0601, 0x0020, 0x0021, 0x0600, 0x0700]);
    }
}


#[cfg(test)]
mod official_rmw_bus_trace_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    fn trace(bus: &CpuBus) -> Vec<(CpuBusAccessKind, u16, u8)> {
        bus.bus_trace()
            .iter()
            .map(|entry| (entry.kind, entry.address, entry.value))
            .collect()
    }

    #[test]
    fn asl_rol_lsr_and_ror_write_old_then_new_value_in_every_memory_mode() {
        let families = [
            [0x06, 0x16, 0x0E, 0x1E], // ASL
            [0x26, 0x36, 0x2E, 0x3E], // ROL
            [0x46, 0x56, 0x4E, 0x5E], // LSR
            [0x66, 0x76, 0x6E, 0x7E], // ROR
        ];
        let expected_cycles = [5, 6, 6, 7];

        for (family, opcodes) in families.iter().enumerate() {
            for (mode, opcode) in opcodes.iter().copied().enumerate() {
                let mut bus = CpuBus::new();
                let operand = match mode {
                    0 => [0x30, 0x00],
                    1 => [0x2C, 0x00], // $2C + X=4 -> $30
                    2 => [0x30, 0x02],
                    _ => [0xFC, 0x02], // $02FC + X=4 -> $0300
                };
                bus.write(0x0600, opcode);
                bus.write(0x0601, operand[0]);
                if mode >= 2 {
                    bus.write(0x0602, operand[1]);
                }
                let target = match mode {
                    0 | 1 => 0x0030,
                    2 => 0x0230,
                    _ => 0x0300,
                };
                bus.write(target, 0x81);
                let mut cpu = Cpu::new();
                cpu.set_pc(0x0600);
                cpu.state.x = 4;
                cpu.state.status = flags::UNUSED | flags::CARRY;
                bus.clear_bus_trace();

                let result = cpu.step(&mut bus).unwrap();

                assert_eq!(result.cycles, expected_cycles[mode],
                    "opcode {opcode:#04X} nominal cycle count");
                let mut expected = vec![
                    (CpuBusAccessKind::Read, 0x0600, opcode),
                    (CpuBusAccessKind::Read, 0x0601, operand[0]),
                ];
                if mode >= 2 {
                    expected.push((CpuBusAccessKind::Read, 0x0602, operand[1]));
                }
                match mode {
                    1 => expected.push((CpuBusAccessKind::Read, 0x002C, 0x00)),
                    3 => expected.push((CpuBusAccessKind::Read, 0x0200, 0x00)),
                    _ => {}
                }
                expected.push((CpuBusAccessKind::Read, target, 0x81));
                expected.push((CpuBusAccessKind::Write, target, 0x81));
                let modified = match family {
                    0 => 0x02, // ASL
                    1 => 0x03, // ROL with carry-in set
                    2 => 0x40, // LSR
                    _ => 0xC0, // ROR with carry-in set
                };
                expected.push((CpuBusAccessKind::Write, target, modified));

                assert_eq!(trace(&bus), expected,
                    "opcode {opcode:#04X} must expose the complete RMW bus sequence");
                assert_eq!(bus.read(target), modified,
                    "opcode {opcode:#04X} final memory value");
            }
        }
    }
}

#[cfg(test)]
mod stack_control_flow_bus_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    fn trace_pairs(bus: &CpuBus) -> Vec<(CpuBusAccessKind, u16)> {
        bus.bus_trace().iter().map(|entry| (entry.kind, entry.address)).collect()
    }

    #[test]
    fn jsr_fetches_high_operand_after_stack_writes() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0x20); // JSR $1234
        bus.write(0x0601, 0x34);
        bus.write(0x0602, 0x12);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        bus.clear_bus_trace();

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.cycles, 6);
        assert_eq!(cpu.state().pc, 0x1234);
        let trace = trace_pairs(&bus);
        assert_eq!(bus.read(0x01FD), 0x06);
        assert_eq!(bus.read(0x01FC), 0x02);
        assert_eq!(trace, vec![
            (CpuBusAccessKind::Read, 0x0600),
            (CpuBusAccessKind::Read, 0x0601),
            (CpuBusAccessKind::Read, 0x01FD),
            (CpuBusAccessKind::Write, 0x01FD),
            (CpuBusAccessKind::Write, 0x01FC),
            (CpuBusAccessKind::Read, 0x0602),
        ]);
    }

    #[test]
    fn rts_performs_stack_dummy_and_return_address_reads() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0x60);
        bus.write(0x01FE, 0x34);
        bus.write(0x01FF, 0x12);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        bus.clear_bus_trace();

        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().pc, 0x1235);
        assert_eq!(trace_pairs(&bus), vec![
            (CpuBusAccessKind::Read, 0x0600),
            (CpuBusAccessKind::Read, 0x0601),
            (CpuBusAccessKind::Read, 0x01FD),
            (CpuBusAccessKind::Read, 0x01FE),
            (CpuBusAccessKind::Read, 0x01FF),
            (CpuBusAccessKind::Read, 0x1234),
        ]);
    }

    #[test]
    fn rti_performs_stack_dummy_read_before_restoring_state() {
        let mut bus = CpuBus::new();
        bus.write(0x0600, 0x40);
        bus.write(0x01FE, flags::UNUSED | flags::CARRY);
        bus.write(0x01FF, 0x78);
        bus.write(0x0100, 0x56);
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        bus.clear_bus_trace();

        assert_eq!(cpu.step(&mut bus).unwrap().cycles, 6);
        assert_eq!(cpu.state().pc, 0x5678);
        assert_ne!(cpu.state().status & flags::CARRY, 0);
        assert_eq!(trace_pairs(&bus), vec![
            (CpuBusAccessKind::Read, 0x0600),
            (CpuBusAccessKind::Read, 0x0601),
            (CpuBusAccessKind::Read, 0x01FD),
            (CpuBusAccessKind::Read, 0x01FE),
            (CpuBusAccessKind::Read, 0x01FF),
            (CpuBusAccessKind::Read, 0x0100),
        ]);
    }

    #[test]
    fn pla_and_plp_read_the_current_stack_slot_before_popping() {
        for (opcode, value) in [(0x68, 0x80), (0x28, flags::CARRY | flags::UNUSED)] {
            let mut bus = CpuBus::new();
            bus.write(0x0600, opcode);
            bus.write(0x01FE, value);
            let mut cpu = Cpu::new();
            cpu.set_pc(0x0600);
            bus.clear_bus_trace();

            assert_eq!(cpu.step(&mut bus).unwrap().cycles, 4);
            let trace = trace_pairs(&bus);
            assert_eq!(trace, vec![
                (CpuBusAccessKind::Read, 0x0600),
                (CpuBusAccessKind::Read, 0x0601),
                (CpuBusAccessKind::Read, 0x01FD),
                (CpuBusAccessKind::Read, 0x01FE),
            ], "opcode {opcode:#04X} must perform the discarded stack read");
            if opcode == 0x68 {
                assert_eq!(cpu.state().a, value);
            } else {
                assert_ne!(cpu.state().status & flags::CARRY, 0);
            }
        }
    }
}



#[cfg(test)]
mod sei_irq_poll_regressions {
    use super::*;

    fn frame_irq_near_assertion() -> CpuBus {
        let mut bus = CpuBus::new();
        bus.write(0x4017, 0x00);
        bus.tick_apu(29_831);
        assert!(!bus.irq_pending(), "fixture must begin just before frame IRQ assertion");
        bus
    }

    fn pending_frame_irq() -> CpuBus {
        let mut bus = frame_irq_near_assertion();
        bus.tick_apu(2);
        assert!(bus.irq_pending(), "fixture must assert the frame IRQ");
        bus
    }

    #[test]
    fn sei_does_not_mask_an_irq_sampled_with_the_old_clear_i_flag() {
        let mut bus = frame_irq_near_assertion();
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.status &= !flags::INTERRUPT_DISABLE;
        bus.write(0x0600, 0x78);
        bus.write(0x0601, 0xEA);

        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x78);
        assert_ne!(cpu.state.status & flags::INTERRUPT_DISABLE, 0);
        bus.tick_apu(2); // IRQ asserts during SEI's elapsed cycles, after its poll.
        assert!(bus.irq_pending());
        let irq = cpu.step(&mut bus).unwrap();
        assert_eq!(irq.opcode, 0xFE);
        assert_eq!(irq.cycles, 7);
        assert_eq!(bus.read(0x01FB) & flags::INTERRUPT_DISABLE, flags::INTERRUPT_DISABLE);
    }

    #[test]
    fn sei_keeps_irq_masked_when_i_was_already_set_at_the_poll() {
        let mut bus = pending_frame_irq();
        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        bus.write(0x0600, 0x78);
        bus.write(0x0601, 0xEA);

        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x78);
        let next = cpu.step(&mut bus).unwrap();
        assert_eq!(next.opcode, 0xEA);
        assert_eq!(next.cycles, 2);
    }
}


#[cfg(test)]
mod nmi_irq_poll_priority_regressions {
    use super::*;
    use crate::cartridge::Cartridge;

    #[test]
    fn nmi_discards_sei_pre_update_irq_sample_before_entering_handler() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[16 + 0x1000] = 0xEA; // NOP at NMI vector $9000.
        image[16 + 0x3FFA] = 0x00;
        image[16 + 0x3FFB] = 0x90;

        let mut bus = CpuBus::new();
        bus.insert_cartridge(Cartridge::parse(&image).unwrap());
        bus.write(0x4017, 0x00);
        bus.tick_apu(29_831);
        assert!(!bus.irq_pending(), "fixture must begin just before frame IRQ assertion");

        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.status &= !flags::INTERRUPT_DISABLE;
        bus.write(0x0600, 0x78); // SEI samples I=0, then sets I=1.
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0x78);
        assert_ne!(cpu.state.status & flags::INTERRUPT_DISABLE, 0);
        bus.tick_apu(2); // IRQ asserts during SEI's cycles, after its poll.
        assert!(bus.irq_pending());

        // Raise NMI before the next instruction boundary. NMI must win, and
        // the old SEI poll sample must not leak into the handler's first step.
        bus.tick_ppu(243 * 341 + 1);
        bus.write(0x2000, 0x80);
        bus.sample_nmi_line(); // Seed the CPU-side NMI latch at this fixture boundary.
        assert_eq!(cpu.step(&mut bus).unwrap().opcode, 0xFF);
        assert_eq!(cpu.state().pc, 0x9000);

        let handler = cpu.step(&mut bus).unwrap();
        assert_eq!(handler.opcode, 0xEA,
            "the NMI handler's first instruction must execute while I remains set");
        assert_eq!(handler.pc, 0x9000);
        assert_ne!(cpu.state.status & flags::INTERRUPT_DISABLE, 0);
    }
}


#[cfg(test)]
mod irq_entry_bus_trace_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    #[test]
    fn irq_entry_reads_pc_twice_then_pushes_state_before_fetching_vector() {
        let mut bus = CpuBus::new();
        bus.write(0x4017, 0x00);
        bus.tick_apu(29_831);
        bus.tick_apu(2);
        assert!(bus.irq_pending(), "fixture must begin with a frame IRQ");

        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.state.status = flags::UNUSED; // IRQs enabled; B is clear.
        bus.clear_bus_trace();

        let result = cpu.step(&mut bus).unwrap();

        assert_eq!(result.opcode, 0xFE, "the pending IRQ must be serviced");
        assert_eq!(result.cycles, 7);
        assert_eq!(cpu.state().sp, 0xFA);
        assert_ne!(cpu.state().status & flags::INTERRUPT_DISABLE, 0);

        let accesses: Vec<_> = bus.bus_trace().iter()
            .map(|entry| (entry.kind, entry.address))
            .collect();
        assert_eq!(accesses, vec![
            (CpuBusAccessKind::Read, 0x0600),
            (CpuBusAccessKind::Read, 0x0600),
            (CpuBusAccessKind::Write, 0x01FD),
            (CpuBusAccessKind::Write, 0x01FC),
            (CpuBusAccessKind::Write, 0x01FB),
            (CpuBusAccessKind::Read, 0xFFFE),
            (CpuBusAccessKind::Read, 0xFFFF),
        ], "IRQ entry must preserve the seven-cycle 2A03 bus ordering");
        assert_eq!(bus.read(0x01FB) & (flags::BREAK | flags::UNUSED), flags::UNUSED,
            "IRQ pushes B=0 and the unused bit set");
    }
}

#[cfg(test)]
mod reset_cycle_regressions {
    use super::*;

    #[test]
    fn hardware_reset_advances_the_shared_cpu_cycle_timeline_by_seven() {
        let mut cpu = Cpu::new();
        let mut bus = CpuBus::new();

        cpu.reset(&mut bus);
        assert_eq!(cpu.total_cycles(), 7);
        assert_eq!(bus.cpu_cycle(), 7);

        cpu.reset(&mut bus);
        assert_eq!(cpu.total_cycles(), 14);
        assert_eq!(bus.cpu_cycle(), 14,
            "subsequent hardware resets also consume seven shared CPU cycles");
    }
}




#[cfg(test)]
mod branch_and_reset_bus_matrix_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    const BRANCHES: [(u8, u8, bool); 8] = [
        (0x10, flags::NEGATIVE, false), // BPL
        (0x30, flags::NEGATIVE, true),  // BMI
        (0x50, flags::OVERFLOW, false), // BVC
        (0x70, flags::OVERFLOW, true),  // BVS
        (0x90, flags::CARRY, false),    // BCC
        (0xB0, flags::CARRY, true),     // BCS
        (0xD0, flags::ZERO, false),     // BNE
        (0xF0, flags::ZERO, true),      // BEQ
    ];

    fn execute_branch(opcode: u8, status: u8, pc: u16, offset: u8)
        -> (Cpu, CpuBus, StepResult, Vec<u16>, u16)
    {
        let mut bus = CpuBus::new();
        bus.write(pc, opcode);
        bus.write(pc.wrapping_add(1), offset);
        let mut cpu = Cpu::new();
        cpu.set_pc(pc);
        cpu.state.status = status | flags::UNUSED;
        bus.clear_bus_trace();
        bus.begin_cpu_instruction();
        let result = cpu.step(&mut bus).unwrap();
        let cycles = bus.end_cpu_instruction();
        let trace = bus.bus_trace().iter()
            .filter(|entry| entry.kind == CpuBusAccessKind::Read)
            .map(|entry| entry.address)
            .collect();
        (cpu, bus, result, trace, cycles)
    }

    #[test]
    fn all_conditional_branches_emit_the_correct_taken_and_not_taken_bus_cycles() {
        for (opcode, mask, set_to_take) in BRANCHES {
            let taken_status = if set_to_take { mask } else { 0 };
            let not_taken_status = if set_to_take { 0 } else { mask };

            let (cpu, _, result, trace, cycles) =
                execute_branch(opcode, not_taken_status, 0x0600, 0x02);
            assert_eq!(result.cycles, 2, "not-taken opcode {opcode:#04X}");
            assert_eq!(cycles, 2, "not-taken bus cycles for {opcode:#04X}");
            assert_eq!(cpu.state().pc, 0x0602);
            assert_eq!(trace, [0x0600, 0x0601]);

            let (cpu, _, result, trace, cycles) =
                execute_branch(opcode, taken_status, 0x0600, 0x02);
            assert_eq!(result.cycles, 3, "same-page opcode {opcode:#04X}");
            assert_eq!(cycles, 3, "same-page bus cycles for {opcode:#04X}");
            assert_eq!(cpu.state().pc, 0x0604);
            assert_eq!(trace, [0x0600, 0x0601, 0x0602]);

            let (cpu, _, result, trace, cycles) =
                execute_branch(opcode, taken_status, 0x06FD, 0x02);
            assert_eq!(result.cycles, 4, "page-cross opcode {opcode:#04X}");
            assert_eq!(cycles, 4, "page-cross bus cycles for {opcode:#04X}");
            assert_eq!(cpu.state().pc, 0x0701);
            assert_eq!(trace, [0x06FD, 0x06FE, 0x06FF, 0x0601]);
        }
    }

    #[test]
    fn reset_exposes_the_seven_hardware_bus_accesses_in_order() {
        let mut cpu = Cpu::new();
        let mut bus = CpuBus::new();
        bus.clear_bus_trace();

        cpu.reset(&mut bus);

        let trace: Vec<_> = bus.bus_trace().iter()
            .map(|entry| (entry.kind, entry.address))
            .collect();
        assert_eq!(trace, [
            (CpuBusAccessKind::Read, 0x0000),
            (CpuBusAccessKind::Read, 0x0000),
            (CpuBusAccessKind::Read, 0x0100),
            (CpuBusAccessKind::Read, 0x01FF),
            (CpuBusAccessKind::Read, 0x01FE),
            (CpuBusAccessKind::Read, 0xFFFC),
            (CpuBusAccessKind::Read, 0xFFFD),
        ]);
        assert_eq!(cpu.state().sp, 0xFD);
        assert_eq!(cpu.total_cycles(), 7);
        assert_eq!(bus.cpu_cycle(), 7);
    }
}


#[cfg(test)]
mod jam_halt_bus_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    const JAM_OPCODES: [u8; 12] = [
        0x02, 0x12, 0x22, 0x32, 0x42, 0x52,
        0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2,
    ];

    #[test]
    fn every_kil_opcode_enters_halt_and_repeats_reads_at_the_locked_pc() {
        for opcode in JAM_OPCODES {
            let mut bus = CpuBus::new();
            bus.write(0x0600, opcode);
            bus.write(0x0601, 0xA5);
            let mut cpu = Cpu::new();
            cpu.set_pc(0x0600);
            bus.clear_bus_trace();

            let first = cpu.step(&mut bus).unwrap();
            assert_eq!(first.cycles, 2, "initial KIL cycles for {opcode:#04X}");
            assert_eq!(first.opcode, opcode);
            assert_eq!(cpu.state().pc, 0x0601);
            assert!(cpu.jammed);

            let second = cpu.step(&mut bus).unwrap();
            let third = cpu.step(&mut bus).unwrap();
            assert_eq!(second.cycles, 1, "first halted cycle for {opcode:#04X}");
            assert_eq!(third.cycles, 1, "second halted cycle for {opcode:#04X}");
            assert_eq!(second.opcode, opcode);
            assert_eq!(third.opcode, opcode);
            assert_eq!(cpu.state().pc, 0x0601, "halted PC must remain locked");
            assert_eq!(cpu.total_cycles(), 4);

            let trace: Vec<_> = bus.bus_trace().iter()
                .filter(|entry| entry.kind == CpuBusAccessKind::Read)
                .map(|entry| entry.address)
                .collect();
            assert_eq!(trace, [0x0600, 0x0601, 0x0601, 0x0601],
                "KIL must dummy-read the next byte once, then keep reading the locked address");
        }
    }

    #[test]
    fn reset_releases_kil_and_resumes_from_the_reset_vector() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\\x1A");
        image[4] = 1;
        image[16 + 0x3FFC] = 0x34;
        image[16 + 0x3FFD] = 0x12;
        let cartridge = crate::cartridge::Cartridge::parse(&image).unwrap();
        let mut bus = CpuBus::new();
        bus.insert_cartridge(cartridge);
        bus.write(0x0600, 0x02);

        let mut cpu = Cpu::new();
        cpu.set_pc(0x0600);
        cpu.step(&mut bus).unwrap();
        assert!(cpu.jammed);

        cpu.reset(&mut bus);
        assert!(!cpu.jammed);
        assert_eq!(cpu.state().pc, 0x1234);

        let result = cpu.step(&mut bus).unwrap();
        assert_eq!(result.pc, 0x1234);
        assert_eq!(result.opcode, 0x00, "empty NROM begins with BRK");
    }
}

#[cfg(test)]
mod opcode_matrix_regressions {
    use super::*;

    #[test]
    fn every_opcode_byte_has_a_defined_2a03_execution_path() {
        for opcode in 0..=u8::MAX {
            let mut bus = CpuBus::new();
            let mut cpu = Cpu::new();
            cpu.set_pc(0x0600);
            bus.write(0x0600, opcode);
            bus.write(0x0601, 0);
            bus.write(0x0602, 0);

            let result = cpu.step(&mut bus);
            assert!(
                result.is_ok(),
                "opcode {opcode:#04X} must have a defined 2A03 execution path: {result:?}"
            );
        }
    }
}


#[cfg(test)]
mod unofficial_rmw_bus_trace_regressions {
    use super::*;
    use crate::bus::CpuBusAccessKind;

    fn trace(bus: &CpuBus) -> Vec<(CpuBusAccessKind, u16, u8)> {
        bus.bus_trace()
            .iter()
            .map(|entry| (entry.kind, entry.address, entry.value))
            .collect()
    }

    const OPCODES: [[u8; 7]; 6] = [
        [0x03, 0x07, 0x0F, 0x13, 0x17, 0x1B, 0x1F], // SLO
        [0x23, 0x27, 0x2F, 0x33, 0x37, 0x3B, 0x3F], // RLA
        [0x43, 0x47, 0x4F, 0x53, 0x57, 0x5B, 0x5F], // SRE
        [0x63, 0x67, 0x6F, 0x73, 0x77, 0x7B, 0x7F], // RRA
        [0xC3, 0xC7, 0xCF, 0xD3, 0xD7, 0xDB, 0xDF], // DCP
        [0xE3, 0xE7, 0xEF, 0xF3, 0xF7, 0xFB, 0xFF], // ISC
    ];

    const OPERANDS: [[u8; 2]; 7] = [
        [0x20, 0x00], // (indirect,X)
        [0x30, 0x00], // zero page
        [0x00, 0x03], // absolute
        [0x24, 0x00], // (indirect),Y
        [0x2C, 0x00], // zero page,X
        [0xFF, 0x02], // absolute,Y
        [0xFF, 0x02], // absolute,X
    ];

    fn configure(bus: &mut CpuBus, cpu: &mut Cpu, mode: usize) -> u16 {
        match mode {
            0 => {
                cpu.state.x = 4;
                bus.write(0x0024, 0x00);
                bus.write(0x0025, 0x03);
                0x0300
            }
            1 => 0x0030,
            2 => 0x0300,
            3 => {
                cpu.state.y = 1;
                bus.write(0x0024, 0xFF);
                bus.write(0x0025, 0x02);
                0x0300
            }
            4 => {
                cpu.state.x = 4;
                0x0030
            }
            5 => {
                cpu.state.y = 1;
                0x0300
            }
            _ => {
                cpu.state.x = 1;
                0x0300
            }
        }
    }


    #[test]
    fn every_opcode_accounts_for_each_cpu_bus_cycle() {
        for opcode in 0u8..=u8::MAX {
            let mut bus = CpuBus::new();
            let mut cpu = Cpu::new();
            cpu.set_pc(0x0600);
            cpu.state.a = 0x55;
            cpu.state.x = 0;
            cpu.state.y = 0;
            cpu.state.sp = 0xFD;
            cpu.state.status = flags::UNUSED | flags::INTERRUPT_DISABLE;

            // Keep operands and all indirect pointers deterministic and inside
            // ordinary RAM, so this test isolates CPU microcycle accounting.
            bus.write(0x0600, opcode);
            bus.write(0x0601, 0x00);
            bus.write(0x0602, 0x06);
            bus.write(0x0000, 0x00);
            bus.write(0x0001, 0x06);
            bus.write(0x0600, opcode);
            bus.write(0x0601, 0x00);
            bus.write(0x0602, 0x06);
            bus.write(0xFFFA, 0x00);
            bus.write(0xFFFB, 0x06);
            bus.write(0xFFFC, 0x00);
            bus.write(0xFFFD, 0x06);
            bus.write(0xFFFE, 0x00);
            bus.write(0xFFFF, 0x06);

            bus.begin_cpu_instruction();
            let result = cpu.step(&mut bus).unwrap_or_else(|error| {
                panic!("opcode {opcode:#04X} must have an execution path: {error}")
            });
            let bus_cycles = bus.end_cpu_instruction();

            assert_eq!(
                bus_cycles, u16::from(result.cycles),
                "opcode {opcode:#04X} reports {} cycles but emitted {bus_cycles} CPU bus accesses",
                result.cycles
            );
        }
    }

    #[test]
    fn all_unofficial_rmw_families_emit_dummy_and_final_writes_in_every_addressing_mode() {
        let expected_cycles = [8, 5, 6, 8, 6, 7, 7];
        let expected_modified = [0x04, 0x04, 0x01, 0x01, 0x01, 0x03];

        for (family, opcodes) in OPCODES.iter().enumerate() {
            for (mode, opcode) in opcodes.iter().copied().enumerate() {
                let mut bus = CpuBus::new();
                let mut cpu = Cpu::new();
                cpu.set_pc(0x0600);
                cpu.state.a = 0;
                cpu.state.status = flags::UNUSED;
                bus.write(0x0600, opcode);
                bus.write(0x0601, OPERANDS[mode][0]);
                bus.write(0x0602, OPERANDS[mode][1]);
                let target = configure(&mut bus, &mut cpu, mode);
                bus.write(target, 0x02);
                bus.clear_bus_trace();

                let result = cpu.step(&mut bus).unwrap();
                let actual = trace(&bus);
                let mut expected = vec![
                    (CpuBusAccessKind::Read, 0x0600, opcode),
                    (CpuBusAccessKind::Read, 0x0601, OPERANDS[mode][0]),
                ];
                if mode == 2 || mode >= 5 {
                    expected.push((CpuBusAccessKind::Read, 0x0602, OPERANDS[mode][1]));
                }
                match mode {
                    0 => expected.extend([
                        (CpuBusAccessKind::Read, 0x0020, 0x00),
                        (CpuBusAccessKind::Read, 0x0024, 0x00),
                        (CpuBusAccessKind::Read, 0x0025, 0x03),
                    ]),
                    3 => expected.extend([
                        (CpuBusAccessKind::Read, 0x0024, 0xFF),
                        (CpuBusAccessKind::Read, 0x0025, 0x02),
                        (CpuBusAccessKind::Read, 0x0200, 0x00),
                    ]),
                    4 => expected.push((CpuBusAccessKind::Read, 0x002C, 0x00)),
                    5 | 6 => expected.push((CpuBusAccessKind::Read, 0x0200, 0x00)),
                    _ => {}
                }
                expected.push((CpuBusAccessKind::Read, target, 0x02));
                expected.push((CpuBusAccessKind::Write, target, 0x02));
                expected.push((CpuBusAccessKind::Write, target, expected_modified[family]));

                assert_eq!(result.cycles, expected_cycles[mode],
                    "opcode {opcode:#04X}: nominal cycle count");
                assert_eq!(actual, expected,
                    "opcode {opcode:#04X}: bus reads and original/final RMW writes");
                assert_eq!(bus.read(target), expected_modified[family],
                    "opcode {opcode:#04X}: final memory value");
            }
        }
    }
}
