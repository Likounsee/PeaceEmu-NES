//! NES picture processing unit registers, video memory, timing, and snapshot renderer.

use serde_big_array::BigArray;

use crate::cartridge::{Cartridge, Mirroring};
#[cfg(feature = "ppu-timing-diagnostics")]
use std::collections::VecDeque;

/// One dot-accurate PPU timing event retained for hardware diagnostics.
#[cfg(feature = "ppu-timing-diagnostics")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PpuTimingEvent {
    /// Absolute PPU dot counter.
    pub cycle: u64,
    /// Scanline at the event.
    pub scanline: u16,
    /// Dot within the scanline at the event.
    pub dot: u16,
    /// Event category for PPU timing transitions and NMI sampling (status reads remain in the bus trace).
    pub kind: &'static str,
    /// PPUSTATUS after the event's side effect.
    pub status: u8,
    /// PPUCTRL at the event.
    pub ctrl: u8,
    /// NMI output line after the event.
    pub nmi_line: bool,
    /// PPU-internal pending NMI edge after the event.
    pub nmi_pending: bool,
    /// Whether the one-dot VBlank-to-NMI propagation delay is active.
    pub nmi_vblank_delay: bool,
    /// Whether a dot-0 PPUSTATUS read has suppressed the upcoming VBlank set.
    pub suppress_vblank: bool,
}

#[cfg(feature = "ppu-timing-diagnostics")]
const TIMING_EVENT_CAPACITY: usize = 4096;

// The 2C02 I/O data latch holds a high bit for roughly 600 ms without a
// refresh. At the NTSC PPU clock this is about 3.22 million PPU dots.
const PPU_IO_LATCH_DECAY_DOTS: u64 = 3_221_600;

/// PPU register, memory, and NTSC beam state.
///
/// Implements CPU-visible registers, pattern/nametable/palette access, OAM storage,
/// VBlank/NMI state, dot-stepped scanline timing, and per-dot background/sprite output.
/// The rendering pipeline is substantially modeled but is not yet cycle-perfect 2C02 logic.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Ppu {
    ctrl: u8,
    mask: u8,
    status: u8,
    oam_addr: u8,
    #[serde(with = "BigArray")]
    oam: [u8; 256],
    /// Secondary-OAM bytes produced by the dot-driven sprite evaluator.
    sprite_line_oam: [[u8; 4]; 8],
    sprite_line_indices: [u8; 8],
    sprite_line_count: u8,
    /// Pattern bytes fetched for the eight hardware sprite slots on the prior line.
    sprite_pattern_low: [u8; 8],
    sprite_pattern_high: [u8; 8],
    sprite_pattern_valid: [bool; 8],
    /// Low-plane reads completed in the current sprite-fetch window.
    sprite_pattern_low_valid: [bool; 8],
    /// Per-slot X countdowns and live pattern shifters for pixel composition.
    sprite_x_counter: [u8; 8],
    sprite_shift_low: [u8; 8],
    sprite_shift_high: [u8; 8],
    sprite_line: u16,
    /// Sprite evaluation state: n selects the primary-OAM sprite and m its byte.
    eval_n: u8,
    /// Number of primary-OAM sprite-index advances since evaluation began.
    /// The 6-bit n counter wraps, but evaluation ends only after a full 64-entry walk.
    eval_n_steps: u8,
    eval_m: u8,
    eval_latch: u8,
    eval_copying: bool,
    /// Destination byte within the current secondary-OAM sprite while the
    /// primary OAM walk may be misaligned by a nonzero OAMADDR.
    eval_copy_byte: u8,
    eval_target_y: u8,
    eval_oam: [[u8; 4]; 8],
    eval_indices: [u8; 8],
    eval_count: u8,
    /// Active until the first post-eight-sprite in-range comparison.
    eval_overflow_detection: bool,
    #[serde(with = "BigArray")]
    nametables: [u8; 4096],
    palette: [u8; 32],
    v: u16,
    t: u16,
    fine_x: u8,
    write_latch: bool,
    read_buffer: u8,
    open_bus: u8,
    open_bus_last_high: [u64; 8],
    scanline: u16,
    dot: u16,
    odd_frame: bool,
    /// Odd-frame dot-skip decision sampled one dot before the omitted dot.
    odd_frame_skip_pending: bool,
    frame_scroll_v: u16,
    frame_fine_x: u8,
    frame_scroll_valid: bool,
    line_scroll_v: u16,
    /// Screen X at which the current line's latched scroll address became active.
    line_scroll_start_x: usize,
    nmi_pending: bool,
    nmi_line: bool,
    /// One-dot propagation delay from the VBlank flag to the NMI output.
    nmi_vblank_delay: bool,
    suppress_vblank: bool,
    /// Preserves the pre-clear VBlank value for a CPU read on pre-render dot 1.
    vblank_clear_race: bool,
    /// Completed 256x240 background image, stored as 6-bit NES palette indices.
    framebuffer: Vec<u8>,
    background_opaque: Vec<bool>,
    /// Background fetch latches: tile and attribute data stay stable for the
    /// eight output pixels sourced from the same fetched tile.
    bg_tile_cache_valid: bool,
    bg_tile_cache_tile_addr: u16,
    bg_tile_cache_pattern_base: u16,
    bg_tile_cache_fine_y: u8,
    bg_tile_cache_start_x: usize,
    bg_tile_cache_low: u8,
    bg_tile_cache_high: u8,
    bg_tile_cache_palette_id: u8,
    // Dot-clocked background fetch pipeline (2C02-style 16-bit shifters).
    bg_pattern_shift_low: u16,
    bg_pattern_shift_high: u16,
    bg_attribute_shift_low: u16,
    bg_attribute_shift_high: u16,
    bg_next_tile_id: u8,
    bg_next_attribute: u8,
    bg_next_pattern_low: u8,
    bg_next_pattern_high: u8,
    bg_pipeline_primed: bool,
    ppu_cycle: u64,
    mapper_a12_high: bool,
    mapper_bus_initialized: bool,
    mapper_bus_events: Vec<(u16, u64)>,
    /// Bounded history of VBlank, PPUSTATUS, and NMI timing transitions.
    #[cfg(feature = "ppu-timing-diagnostics")]
    #[serde(skip)]
    timing_events: VecDeque<PpuTimingEvent>,
}

impl Default for Ppu {
    fn default() -> Self {
        Self {
            ctrl: 0, mask: 0, status: 0, oam_addr: 0, oam: [0; 256],
            sprite_line_oam: [[0xFF; 4]; 8], sprite_line_indices: [0xFF; 8],
            sprite_line_count: 0,
            sprite_pattern_low: [0; 8], sprite_pattern_high: [0; 8],
            sprite_pattern_valid: [false; 8],
            sprite_pattern_low_valid: [false; 8],
            sprite_x_counter: [0; 8], sprite_shift_low: [0; 8], sprite_shift_high: [0; 8],
            sprite_line: u16::MAX,
            eval_n: 0, eval_n_steps: 0, eval_m: 0, eval_latch: 0xFF, eval_copying: false, eval_copy_byte: 0,
            eval_target_y: 0, eval_oam: [[0xFF; 4]; 8],
            eval_indices: [0xFF; 8], eval_count: 0, eval_overflow_detection: false,
            nametables: [0; 4096], palette: [0; 32], v: 0, t: 0,
            fine_x: 0, write_latch: false, read_buffer: 0, open_bus: 0, open_bus_last_high: [0; 8],
            scanline: 261, dot: 0, odd_frame: false, odd_frame_skip_pending: false, frame_scroll_v: 0, frame_fine_x: 0,
            frame_scroll_valid: false, line_scroll_v: 0, line_scroll_start_x: 0,
            nmi_pending: false, nmi_line: false, nmi_vblank_delay: false, suppress_vblank: false, vblank_clear_race: false,
            framebuffer: vec![0; 256 * 240], background_opaque: vec![false; 256 * 240],
            bg_tile_cache_valid: false, bg_tile_cache_tile_addr: 0,
            bg_tile_cache_pattern_base: 0,
            bg_tile_cache_fine_y: 0, bg_tile_cache_start_x: 0,
            bg_tile_cache_low: 0, bg_tile_cache_high: 0, bg_tile_cache_palette_id: 0,
            bg_pattern_shift_low: 0, bg_pattern_shift_high: 0,
            bg_attribute_shift_low: 0, bg_attribute_shift_high: 0,
            bg_next_tile_id: 0, bg_next_attribute: 0,
            bg_next_pattern_low: 0, bg_next_pattern_high: 0,
            bg_pipeline_primed: false,
            ppu_cycle: 0, mapper_a12_high: false, mapper_bus_initialized: false, mapper_bus_events: Vec::new(),
            #[cfg(feature = "ppu-timing-diagnostics")]
            timing_events: VecDeque::with_capacity(TIMING_EVENT_CAPACITY),
        }
    }
}

/// Converts the OAM Y byte to the first visible scanline. The NES treats
/// $FF as scanline 0 because sprite Y is offset by one with 8-bit wraparound.
#[inline]
fn sprite_top(oam_y: u8) -> usize {
    oam_y.wrapping_add(1) as usize
}

/// The cycle-driven OAM evaluator treats $FF as an out-of-range Y value.
/// Pixel composition still uses the wrapped coordinate above.
#[inline]
fn sprite_eval_top(oam_y: u8) -> usize {
    if oam_y == 0xFF { 256 } else { usize::from(oam_y) + 1 }
}

impl Ppu {
    /// Creates a PPU in its pre-render scanline.
    pub fn new() -> Self { Self::default() }

    fn decay_open_bus(&mut self) {
        for bit in 0..8 {
            let mask = 1u8 << bit;
            if self.open_bus & mask != 0
                && self.ppu_cycle.saturating_sub(self.open_bus_last_high[bit]) >= PPU_IO_LATCH_DECAY_DOTS
            {
                self.open_bus &= !mask;
            }
        }
    }

    fn drive_open_bus(&mut self, value: u8, driven_mask: u8) {
        for bit in 0..8 {
            let mask = 1u8 << bit;
            if driven_mask & mask == 0 {
                continue;
            }
            if value & mask != 0 {
                self.open_bus |= mask;
                self.open_bus_last_high[bit] = self.ppu_cycle;
            } else {
                self.open_bus &= !mask;
                self.open_bus_last_high[bit] = self.ppu_cycle;
            }
        }
    }

    /// Reads one CPU-visible PPU register (register address is mirrored to 0..7).
    pub fn cpu_read_register(&mut self, register: u16, cartridge: Option<&Cartridge>) -> u8 {
        self.decay_open_bus();
        let mut driven_mask = 0;
        let value = match register & 7 {
            2 => {
                driven_mask = 0xE0;
                if (self.scanline == 241 && self.dot <= 30)
                    || (self.scanline == 261 && self.dot <= 3)
                {
                    self.record_timing_event("STATUS_READ");
                }
                let mut value = (self.status & 0xE0) | (self.open_bus & 0x1F);
                // The vblank flag is set at scanline 241 dot 1. A $2002 read
                // on dot 0 suppresses that event; a read on dot 1 races the set
                // and must still return bit 7 clear even if the event just fired.
                if self.scanline == 261 && self.dot == 1 && self.vblank_clear_race {
                    // The CPU read on the clear dot sees the old flag value; the
                    // PPU's internal status bit has already been cleared below.
                    value |= 0x80;
                }
                let read_races_vblank_set = self.scanline == 241 && self.dot == 1;
                if self.scanline == 241 && self.dot == 0 {
                    self.suppress_vblank = true;
                    self.record_timing_event("VBLANK_SUPPRESSED");
                    value &= !0x80;
                } else if read_races_vblank_set {
                    // The CPU samples the old status value before the PPU's
                    // dot-1 set takes effect. Keep the newly-set internal flag
                    // and its delayed NMI propagation for the following dot.
                    value &= !0x80;
                } else if self.scanline == 241 && self.dot == 2 {
                    // One dot after the set, bit 7 is visible but the CPU may
                    // still suppress the not-yet-sampled NMI output edge.
                    self.nmi_pending = false;
                }
                if !read_races_vblank_set {
                    self.status &= !0x80;
                    self.nmi_vblank_delay = false;
                }
                self.vblank_clear_race = false;
                self.update_nmi_line();
                self.write_latch = false;
                if (self.scanline == 241 && self.dot <= 30)
                    || (self.scanline == 261 && self.dot <= 3)
                {
                    self.record_timing_event("STATUS_READ_COMPLETE");
                }
                value
            }
            4 => {
                driven_mask = 0xFF;
                // During secondary-OAM clear (dots 1-64 on visible and pre-render
                // scanlines), the internal OAM bus is forced to $FF. Returning the
                // byte at OAMADDR here leaks primary OAM contents that the 2C02 does
                // not expose during this phase.
                let evaluation_phase = self.rendering_oam_evaluation_phase();
                let value = if self.rendering_oam_clear_phase() {
                    // Secondary-OAM clear drives all ones onto the internal OAM bus.
                    0xFF
                } else if evaluation_phase {
                    // During dots 65-256, OAMDATA exposes the byte currently latched
                    // by the evaluator's primary-OAM read, not OAM[OAMADDR].
                    self.eval_latch
                } else if self.rendering_oam_fetch_phase() {
                    // Sprite fetches use secondary OAM and the primary OAM bus is
                    // not available to the CPU during this interval.
                    0xFF
                } else {
                    self.oam[self.oam_addr as usize]
                };
                // Attribute bytes expose only palette and priority/flip bits.
                // The three unused attribute bits are electrically low on reads.
                let attribute_byte = if evaluation_phase {
                    self.eval_m == 2
                } else {
                    self.oam_addr & 3 == 2
                };
                if attribute_byte { value & !0x1C } else { value }
            },
            7 => {
                let address = self.v & 0x3FFF;
                self.record_mapper_bus_address(if address >= 0x3F00 {
                    address.wrapping_sub(0x1000)
                } else {
                    address
                });
                let fetched = self.mem_read(address, cartridge);
                driven_mask = if address < 0x3F00 { 0xFF } else { 0x3F };
                let value = if address < 0x3F00 {
                    let old = self.read_buffer;
                    self.read_buffer = fetched;
                    old
                } else {
                    self.read_buffer = self.mem_read(address.wrapping_sub(0x1000), cartridge);
                    // Palette RAM drives only PPU data bits 0-5; bits 6-7 retain
                    // the PPU I/O latch just like other partially-driven reads.
                    (fetched & 0x3F) | (self.open_bus & 0xC0)
                };
                self.increment_vram_address();
                // The PPUDATA access also leaves the incremented VRAM address
                // on the external PPU address bus. MMC3 must see A12 transitions
                // at boundaries such as $0FFF -> $1000.
                if address < 0x3F00 {
                    self.record_mapper_bus_address(self.v & 0x3FFF);
                }
                self.sync_visible_scroll_after_vram_access();
                value
            }
            _ => self.open_bus,
        };
        self.drive_open_bus(value, driven_mask);
        value
    }

    /// Writes one CPU-visible PPU register (register address is mirrored to 0..7).
    pub fn cpu_write_register(&mut self, register: u16, value: u8, cartridge: Option<&mut Cartridge>) {
        self.drive_open_bus(value, 0xFF);
        match register & 7 {
            0 => {
                let nmi_was_enabled = self.ctrl & 0x80 != 0;
                self.ctrl = value;
                self.t = (self.t & !0x0C00) | (((value as u16) & 3) << 10);
                // Disabling NMI before the CPU samples the rising edge cancels
                // that edge. A later PPUSTATUS read is different: once the
                // output edge has propagated (dot 3 and later), the CPU-side
                // edge detector must retain it even though the status read
                // subsequently lowers the PPU output line.
                if nmi_was_enabled && value & 0x80 == 0 {
                    self.nmi_pending = false;
                }
                self.update_nmi_line();
                self.record_timing_event("PPUCTRL_WRITE");
            }
            1 => self.mask = value,
            3 => {
                // The 2C02 forces OAMADDR to zero throughout sprite fetch.
                // A CPU $2003 store during that interval must not leave a transient
                // nonzero address for a following $2004 access in the same bus slot.
                self.oam_addr = if self.rendering_oam_fetch_phase() { 0 } else { value };
            }
            4 => {
                // OAM is shared with the renderer. During visible/pre-render
                // rendering fetches, CPU OAMDATA writes are ignored and OAMADDR
                // advances by four; allowing ordinary byte writes here lets games
                // mutate the sprite list at impossible times and changes later
                // sprite selection compared with a real 2C02.
                if self.rendering_oam_fetch_phase() {
                    // During sprite fetch, OAMADDR is forced to zero by the PPU
                    // every dot. A CPU write cannot sneak a byte into primary OAM.
                } else if self.rendering_oam_access_blocked() {
                    self.oam_addr = self.oam_addr.wrapping_add(4);
                } else {
                    self.oam[self.oam_addr as usize] = value;
                    self.oam_addr = self.oam_addr.wrapping_add(1);
                }
            }
            5 => {
                if !self.write_latch {
                    self.fine_x = value & 7;
                    self.t = (self.t & !0x001F) | ((value as u16) >> 3);
                    // This renderer samples fine-X directly for each emitted pixel.
                    // Anchor a visible mid-scanline change at the beam so it cannot
                    // shift pixels that have already been produced on this line.
                    if self.scanline < 240
                        && (1..=256).contains(&self.dot)
                        && self.mask & 0x08 != 0
                    {
                        self.line_scroll_start_x = self.dot as usize;
                    }
                } else {
                    self.t = (self.t & !0x73E0) | (((value as u16) & 0xF8) << 2) | (((value as u16) & 7) << 12);
                }
                self.write_latch = !self.write_latch;
            }
            6 => {
                if !self.write_latch { self.t = (self.t & 0x00FF) | (((value as u16) & 0x3F) << 8); }
                else {
                    self.t = (self.t & 0x7F00) | value as u16;
                    self.v = self.t;
                    // Pattern/nametable addresses are driven onto the external
                    // PPU bus. Palette RAM ($3F00-$3FFF) is internal and must not
                    // create a mapper-visible A12 transition.
                    let address = self.v & 0x3FFF;
                    if address < 0x3F00 {
                        self.record_mapper_bus_address(address);
                    }
                    // A mid-scanline $2006 write changes the address used by
                    // subsequent background pixels. Keep the current scanline's
                    // sampling origin in step with the beam instead of applying
                    // the new address retroactively to pixels already emitted.
                    if self.scanline < 240 && (1..=256).contains(&self.dot) && self.mask & 0x18 != 0 {
                        self.line_scroll_v = self.v;
                        self.line_scroll_start_x = self.dot as usize;
                    }
                }
                self.write_latch = !self.write_latch;
            }
            7 => {
                let address = self.v & 0x3FFF;
                // Palette RAM is internal to the PPU. Unlike a palette read,
                // which performs a hidden nametable refill at address - $1000,
                // a palette write does not issue that external memory access.
                if address < 0x3F00 {
                    self.record_mapper_bus_address(address);
                }
                self.mem_write(address, value, cartridge);
                self.increment_vram_address();
                // A PPUDATA write also exposes the incremented address to mapper
                // circuitry, including an A12 low-to-high boundary crossing.
                if address < 0x3F00 {
                    self.record_mapper_bus_address(self.v & 0x3FFF);
                }
                self.sync_visible_scroll_after_vram_access();
            }
            _ => {}
        }
    }

    /// Accepts one byte from the OAM DMA engine.
    ///
    /// DMA writes are a separate bus master from CPU $2004 stores: they must
    /// reach primary OAM even when ordinary CPU OAMDATA writes are blocked by
    /// the renderer. Keep the DMA address increment here so the machine can
    /// interleave source reads and destination writes at their actual cycle slots.
    pub(crate) fn dma_write_oam_byte(&mut self, value: u8) {
        self.oam[self.oam_addr as usize] = value;
        self.oam_addr = self.oam_addr.wrapping_add(1);
    }

    /// Returns whether rendering owns OAM and blocks CPU OAMDATA writes.
    ///
    /// The 2C02 uses primary OAM during visible and pre-render rendering
    /// periods. Outside those periods, software can access OAM normally.
    /// True while the PPU is clearing secondary OAM and forces its OAM data bus high.
    fn rendering_oam_clear_phase(&self) -> bool {
        self.mask & 0x18 != 0
            && (self.scanline < 240 || self.scanline == 261)
            && (1..=64).contains(&self.dot)
    }

    fn rendering_oam_access_blocked(&self) -> bool {
        self.mask & 0x18 != 0
            && (self.scanline < 240 || self.scanline == 261)
            && (1..=256).contains(&self.dot)
    }

    /// OAM evaluator reads primary OAM on odd dots 65-255 and consumes the
    /// latched byte on even dots through dot 256.
    fn rendering_oam_evaluation_phase(&self) -> bool {
        self.mask & 0x18 != 0
            && (self.scanline < 240 || self.scanline == 261)
            && (65..=256).contains(&self.dot)
    }

    /// Sprite pattern/secondary-OAM fetch interval, when primary OAM is unavailable.
    fn rendering_oam_fetch_phase(&self) -> bool {
        self.mask & 0x18 != 0
            && (self.scanline < 240 || self.scanline == 261)
            && (257..=320).contains(&self.dot)
    }

    /// Advances the PPU by a number of dots and updates vblank timing.
    pub fn tick(&mut self, dots: u32) -> u32 {
        self.tick_with_cartridge(dots, None)
    }

    /// Advances the PPU while allowing visible scanlines to fetch cartridge pattern data.
    pub(crate) fn tick_with_cartridge(&mut self, dots: u32, cartridge: Option<&Cartridge>) -> u32 {
        let mut crossed_scanlines = 0;
        for _ in 0..dots {
            // The clear-dot read window lasts only until the next PPU dot.
            self.vblank_clear_race = false;
            self.ppu_cycle = self.ppu_cycle.wrapping_add(1);
            // The odd-frame skip decision is sampled at pre-render dot 338;
            // the following dot (340) is omitted when the decision was latched.
            if self.scanline == 261 && self.dot == 338 {
                self.odd_frame_skip_pending = self.odd_frame && self.mask & 0x18 != 0;
            }
            if self.scanline == 261 && self.dot == 339 && self.odd_frame_skip_pending {
                self.odd_frame_skip_pending = false;
                self.dot = 0;
                self.scanline = 0;
                self.odd_frame = false;
                crossed_scanlines += 1;
                continue;
            }
            self.dot += 1;
            self.update_mapper_a12_bus(cartridge);
            if self.dot == 1 && self.scanline < 240 {
                for slot in 0..8 {
                    self.sprite_x_counter[slot] = self.sprite_line_oam[slot][3];
                }
            }

            // Latch the scroll address at the start of each visible scanline. The
            // live v register is changed by coarse-X fetches and the dot-256 Y increment,
            // so using it at the end of the line would shift the row being rendered.
            if self.dot == 1 && self.scanline < 240 {
                self.line_scroll_v = self.v;
                self.line_scroll_start_x = 0;
                self.bg_tile_cache_valid = false;
            }

            // Emit the background pixel before testing sprite zero, so hit detection
            // uses the exact opacity/alignment of the pixel visible at this beam dot.
            // Re-decoding the background independently here can disagree with the renderer.
            if (1..=256).contains(&self.dot) && self.scanline < 240 {
                let x = (self.dot - 1) as usize;
                let y = self.scanline as usize;
                if self.bg_pipeline_primed {
                    self.render_background_pixel_from_shifters(x, y);
                } else {
                    // Preserve deterministic output before the first pre-render
                    // background prefetch has primed the hardware shifters.
                    self.render_background_pixel(x, y, cartridge);
                }
                if self.status & 0x40 == 0 && self.sprite_zero_hit_at(x, y, cartridge) {
                    self.status |= 0x40;
                }
                // Composite sprites at the beam position rather than painting the
                // entire row at dot 256. Mid-scanline OAM, CHR-RAM and palette writes
                // can then affect only pixels the PPU has not emitted yet.
                self.render_sprite_pixel(x, y, cartridge);
                self.clock_sprite_output_pipeline();
            }

            // The pixel mux samples the current shifter MSBs for this beam dot.
            // Advance/reload the background shifters only after that pixel has
            // been emitted; doing it before composition drops the leftmost bit
            // of every fetched tile and advances tile boundaries one pixel early.
            self.clock_background_fetch_pipeline(cartridge);

            if self.dot == 256 && (self.scanline < 240 || self.scanline == 261) {
                if self.scanline == 261 {
                    // OAM evaluation is disabled on the pre-render line, but the
                    // secondary-OAM contents from the previous visible frame remain
                    // connected to the eight sprite fetch/output units. Fetch all
                    // eight retained slots; do not identify any as sprite zero,
                    // whose hit detector is disabled during pre-render.
                    self.sprite_line = 0;
                    self.sprite_line_count = if self.mask & 0x18 != 0 { 8 } else { 0 };
                    self.sprite_line_indices = [0xFF; 8];
                } else if self.mask & 0x18 == 0 {
                    // Do not reuse a previous secondary-OAM snapshot when rendering
                    // was disabled throughout this visible-line evaluation window.
                    self.sprite_line = u16::MAX;
                    self.sprite_line_count = 0;
                }
            }

            // During visible and pre-render scanlines, the rendering pipeline advances
            // coarse X every tile, increments Y at dot 256, and copies scroll fields at
            // the hardware reload points. Pixel fetches are still approximated by a line renderer.
            if self.mask & 0x18 != 0 && (self.scanline < 240 || self.scanline == 261) {
                if ((1..=256).contains(&self.dot) || (328..=336).contains(&self.dot))
                    && self.dot % 8 == 0
                {
                    self.increment_coarse_x();
                }
                if self.dot == 256 {
                    self.increment_y();
                }
                // OAMADDR is held at zero throughout the sprite-fetch interval,
                // dots 257-320, not merely pulsed at dot 257. A CPU $2003 write
                // during this interval must not leave a nonzero address behind.
                if (257..=320).contains(&self.dot) {
                    self.oam_addr = 0;
                }
                if self.dot == 257 {
                    self.v = (self.v & !0x041F) | (self.t & 0x041F);
                }
                if self.scanline == 261 && (280..=304).contains(&self.dot) {
                    self.v = (self.v & !0x7BE0) | (self.t & 0x7BE0);
                }
            }

            // Preserve the upcoming frame's starting scroll even when rendering is
            // disabled during pre-render. In that case hardware does not copy t into v,
            // so latch the current v rather than retaining a stale prior-frame snapshot.
            if self.scanline == 261 && self.dot == 304 {
                self.frame_scroll_v = self.v;
                self.frame_fine_x = self.fine_x;
                self.frame_scroll_valid = true;
            }

            if self.scanline == 241 && self.dot == 1 {
                if !self.suppress_vblank {
                    self.status |= 0x80;
                    self.nmi_vblank_delay = true;
                    self.record_timing_event("VBLANK_SET");
                    self.update_nmi_line();
                } else {
                    self.record_timing_event("VBLANK_SET_SUPPRESSED");
                }
                self.suppress_vblank = false;
            }
            if self.scanline == 241 && self.dot == 2 && self.nmi_vblank_delay {
                self.nmi_vblank_delay = false;
                self.update_nmi_line();
            }
            if self.scanline == 261 && self.dot == 1 {
                self.vblank_clear_race = self.status & 0x80 != 0;
                self.status &= !0xE0;
                self.nmi_vblank_delay = false;
                self.record_timing_event("VBLANK_CLEAR");
                self.update_nmi_line();
            }
            // Complete the dot's pixel work before publishing the next line's
            // secondary OAM. In particular, dot 256 still belongs to the old line.
            self.clock_sprite_evaluator();
            self.clock_sprite_pattern_fetch(cartridge);

            if self.dot >= 341 {
                self.dot = 0;
                self.scanline += 1;
                crossed_scanlines += 1;
                if self.scanline >= 262 { self.scanline = 0; self.odd_frame = !self.odd_frame; }
            }
        }
        crossed_scanlines
    }

    /// Clocks background tile fetches and the pattern/attribute shift registers.
    ///
    /// Fetch phases follow the eight-dot cadence: nametable at phase 1, attribute
    /// at 3, pattern low/high at 5/7, then load the fetched bytes at phase 0.
    /// The shifters are maintained alongside the existing pixel compositor; the
    /// next stage can switch pixel selection to their fine-X-selected output.
    fn clock_background_fetch_pipeline(&mut self, cartridge: Option<&Cartridge>) {
        let rendering_line = self.scanline < 240 || self.scanline == 261;
        let fetch_window = (1..=256).contains(&self.dot) || (321..=336).contains(&self.dot);
        if !rendering_line || !fetch_window || self.mask & 0x18 == 0 {
            return;
        }

        self.bg_pattern_shift_low <<= 1;
        self.bg_pattern_shift_high <<= 1;
        self.bg_attribute_shift_low <<= 1;
        self.bg_attribute_shift_high <<= 1;

        match self.dot & 7 {
            1 => {
                let address = 0x2000 | (self.v & 0x0FFF);
                self.bg_next_tile_id = self.mem_read(address, cartridge);
            }
            3 => {
                let address = 0x23C0
                    | (self.v & 0x0C00)
                    | ((self.v >> 4) & 0x38)
                    | ((self.v >> 2) & 0x07);
                let attribute = self.mem_read(address, cartridge);
                let shift = (((self.v >> 4) & 4) | (self.v & 2)) as u8;
                self.bg_next_attribute = (attribute >> shift) & 3;
            }
            5 => {
                let table = if self.ctrl & 0x10 != 0 { 0x1000 } else { 0 };
                let address = table + u16::from(self.bg_next_tile_id) * 16 + ((self.v >> 12) & 7);
                self.bg_next_pattern_low = self.mem_read(address, cartridge);
            }
            7 => {
                let table = if self.ctrl & 0x10 != 0 { 0x1000 } else { 0 };
                let address = table + u16::from(self.bg_next_tile_id) * 16 + ((self.v >> 12) & 7) + 8;
                self.bg_next_pattern_high = self.mem_read(address, cartridge);
            }
            0 => {
                self.bg_pattern_shift_low =
                    (self.bg_pattern_shift_low & 0xFF00) | u16::from(self.bg_next_pattern_low);
                self.bg_pattern_shift_high =
                    (self.bg_pattern_shift_high & 0xFF00) | u16::from(self.bg_next_pattern_high);
                self.bg_attribute_shift_low =
                    (self.bg_attribute_shift_low & 0xFF00)
                        | if self.bg_next_attribute & 1 != 0 { 0x00FF } else { 0 };
                self.bg_attribute_shift_high =
                    (self.bg_attribute_shift_high & 0xFF00)
                        | if self.bg_next_attribute & 2 != 0 { 0x00FF } else { 0 };
                // The first complete two-tile prefetch primes the shifters.
                // This normally happens on the pre-render line, but rendering may
                // be enabled only after power-on or partway through a frame. In
                // that case the first visible-line prefetch must also be allowed
                // to hand output over from the snapshot fallback to the live beam.
                if self.dot == 336 {
                    self.bg_pipeline_primed = true;
                }
            }
            _ => {}
        }
    }

    /// Tracks mapper-visible A12 transitions at scheduled pattern-fetch slots.
    fn update_mapper_a12_bus(&mut self, cartridge: Option<&Cartridge>) {
        // Publish the initial bus level once. Without this baseline event, an MMC3
        // mapper first seeing A12 high cannot measure how long the bus was low.
        if !self.mapper_bus_initialized {
            self.mapper_bus_events.push((0, self.ppu_cycle.saturating_sub(1)));
            self.mapper_bus_initialized = true;
        }
        if self.mask & 0x18 == 0 || !(self.scanline < 240 || self.scanline == 261) {
            if self.mapper_a12_high {
                self.mapper_a12_high = false;
                self.mapper_bus_events.push((0, self.ppu_cycle));
            }
            return;
        }
        let dot = self.dot;
        let mut address = 0u16;
        if (1..=256).contains(&dot) || (321..=336).contains(&dot) {
            let phase = (dot - 1) & 7;
            if (3..=7).contains(&phase) {
                // The background pattern address is present on the setup dot
                // before the pattern-low read (dot 4 for the first visible
                // fetch group, dot 324 for the pre-render prefetch). MMC3
                // samples this address transition on M2, not the data-read dot.
                let tile_address = 0x2000 | (self.v & 0x0FFF);
                let tile = self.mem_read(tile_address, cartridge) as u16;
                let fine_y = (self.v >> 12) & 7;
                let pattern_base = if self.ctrl & 0x10 != 0 { 0x1000 } else { 0 };
                address = pattern_base + tile * 16 + fine_y;
            }
        } else if (257..=320).contains(&dot) {
            let phase = (dot - 257) & 7;
            if (3..=7).contains(&phase) {
                // The external address bus presents the sprite pattern address
                // on the setup dot before the pattern-low read (dot 260 for the
                // first slot). MMC3 clocks A12 from this address transition.
                // Mapper-visible sprite fetches read secondary OAM, not the matching
                // primary-OAM slot. Selected sprites may come from any of the 64 entries.
                let slot = ((dot - 257) / 8) as usize;
                let target_y = if self.scanline == 261 { 0 } else { self.scanline as usize + 1 };
                let sprite = self.sprite_line_oam[slot];
                let top = sprite_top(sprite[0]);
                let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
                // All eight slots drive the pattern bus, including unused slots
                // whose secondary-OAM bytes were cleared to $FF.
                let row = target_y.wrapping_sub(top) % height;
                address = self.sprite_pattern_address(sprite[1] as usize, sprite[2], row);
            }
        }
        let high = address & 0x1000 != 0;
        if high != self.mapper_a12_high {
            #[cfg(feature = "ppu-timing-diagnostics")]
            self.record_timing_event(if high { "MAPPER_A12_RISE" } else { "MAPPER_A12_FALL" });
            self.mapper_a12_high = high;
            self.mapper_bus_events.push((if high { 0x1000 } else { 0 }, self.ppu_cycle));
        }
    }

    /// Records an address driven by a CPU-initiated PPUDATA access on the
    /// external PPU bus. Palette accesses use the hidden nametable refill address.
    fn record_mapper_bus_address(&mut self, address: u16) {
        let high = address & 0x1000 != 0;
        // CPU-driven PPUDATA accesses are explicit observations of the external
        // PPU address bus. Publish them even when the PPU's cached A12 level is
        // unchanged: the mapper may need this low-level observation to establish
        // the start of its eight-dot filter window (for example after reset or
        // cartridge attachment). MMC3 ignores repeated levels once synchronized.
        self.mapper_a12_high = high;
        self.mapper_bus_events.push((if high { 0x1000 } else { 0 }, self.ppu_cycle));
    }

    pub(crate) fn take_mapper_bus_events(&mut self) -> Vec<(u16, u64)> {
        core::mem::take(&mut self.mapper_bus_events)
    }

    /// Resolves a sprite row to its low-plane CHR address.
    ///
    /// In 8x16 mode tile bit 0 selects the pattern table and the even tile
    /// starts the pair; vertical flipping reverses the whole 16-pixel sprite.
    /// Keeping this calculation shared prevents sprite-zero detection and
    /// sprite composition from disagreeing about CHR addresses.
    fn sprite_pattern_address(&self, tile_index: usize, attributes: u8, row_in_sprite: usize) -> u16 {
        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        let source_y = if attributes & 0x80 != 0 {
            height - 1 - row_in_sprite
        } else {
            row_in_sprite
        };
        let (pattern_base, tile, row) = if height == 16 {
            (
                if tile_index & 1 != 0 { 0x1000u16 } else { 0 },
                (tile_index & 0xFE) + source_y / 8,
                source_y % 8,
            )
        } else {
            (
                if self.ctrl & 0x08 != 0 { 0x1000u16 } else { 0 },
                tile_index,
                source_y,
            )
        };
        pattern_base + (tile * 16 + row) as u16
    }

    /// Samples one sprite pixel using the same flip/address rules for composition and hit tests.
    ///
    /// `screen_x` is the pixel offset from the sprite's left edge (0..8); horizontal
    /// and vertical flips are applied here so sprite-zero detection cannot drift from
    /// the sprite image rendered at the same beam coordinate.
    fn sprite_pixel(
        &self,
        tile_index: usize,
        attributes: u8,
        row_in_sprite: usize,
        screen_x: usize,
        cartridge: Option<&Cartridge>,
    ) -> u8 {
        if screen_x >= 8 { return 0; }
        let address = self.sprite_pattern_address(tile_index, attributes, row_in_sprite);
        let bit = if attributes & 0x40 != 0 { screen_x } else { 7 - screen_x };
        ((self.mem_read(address, cartridge) >> bit) & 1)
            | (((self.mem_read(address + 8, cartridge) >> bit) & 1) << 1)
    }

    /// Checks sprite-zero/background opacity for one beam pixel.
    ///
    /// This is deliberately separate from scanline composition: games such as SMB poll
    /// the hit flag mid-scanline and immediately change scroll registers. The flag must
    /// become visible at the overlapping pixel, not after dot 256.
    fn sprite_zero_hit_at(&mut self, x: usize, y: usize, cartridge: Option<&Cartridge>) -> bool {
        self.evaluate_sprite_line_if_needed(y);
        if x >= 255 || self.mask & 0x18 != 0x18
            || (x < 8 && self.mask & 0x06 != 0x06)
        {
            return false;
        }

        let Some(sprite_zero_slot) = self.sprite_line_indices[..self.sprite_line_count as usize]
            .iter()
            .position(|&index| index == 0)
        else {
            return false;
        };
        let sprite = self.sprite_line_oam[sprite_zero_slot];
        let sprite_top = sprite_top(sprite[0]);
        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        if y < sprite_top || y >= sprite_top + height {
            return false;
        }
        let sprite_left = sprite[3] as usize;
        if x < sprite_left || x >= sprite_left + 8 {
            return false;
        }

        // Background opacity is taken from the pixel already emitted at this dot.
        // This keeps sprite-zero hit in lockstep with fine-X, masking and scroll rendering.
        if !self.background_opaque[y * 256 + x] {
            return false;
        }

        let attributes = sprite[2];
        let row_in_sprite = y - sprite_top;
        let pixel = if self.sprite_pattern_valid[sprite_zero_slot] {
            if self.sprite_x_counter[sprite_zero_slot] != 0 { return false; }
            self.fetched_sprite_pixel(sprite_zero_slot, attributes, x - sprite_left).unwrap_or(0)
        } else {
            self.sprite_pixel(sprite[1] as usize, attributes, row_in_sprite, x - sprite_left, cartridge)
        };
        pixel != 0
    }

    /// Renders one background pixel when the emulated beam reaches it.
    ///
    /// Pixel-at-a-time output prevents writes to palette/mask/CHR-visible state later in
    /// a scanline from retroactively changing pixels already emitted by the PPU.
    fn render_background_pixel(&mut self, x: usize, y: usize, cartridge: Option<&Cartridge>) {
        if x >= 256 || y >= 240 { return; }
        let index = y * 256 + x;
        let bg_enabled = self.mask & 0x08 != 0;
        let show_bg_left = self.mask & 0x02 != 0;
        if !bg_enabled || (x < 8 && !show_bg_left) {
            self.framebuffer[index] = self.output_color(self.palette[0]);
            self.background_opaque[index] = false;
            return;
        }

        // Resolve the tile currently supplying this screen pixel. Pattern and
        // attribute bytes are fetched once at the first pixel that consumes the
        // tile, then held for the remainder of its eight-pixel span. This models
        // the PPU's tile latches more closely than rereading CHR/nametable RAM for
        // every pixel, and makes mid-tile writes affect subsequent fetches only.
        let scroll_v = self.line_scroll_v;
        let fine_x = self.fine_x as usize;
        let base_nt_x = ((scroll_v >> 10) & 1) as usize;
        let nt_y = ((scroll_v >> 11) & 1) as usize;
        let base_coarse_x = (scroll_v & 0x1F) as usize;
        let coarse_y = ((scroll_v >> 5) & 0x1F) as usize;
        let fine_y = ((scroll_v >> 12) & 7) as usize;
        let pattern_base = if self.ctrl & 0x10 != 0 { 0x1000u16 } else { 0 };
        let scroll_x = base_coarse_x * 8 + fine_x + x.saturating_sub(self.line_scroll_start_x);
        let tile_x = scroll_x / 8;
        let nt_x = base_nt_x ^ ((tile_x / 32) & 1);
        let nametable = 0x2000u16 + ((nt_y * 2 + nt_x) as u16) * 0x400;
        let coarse_x = tile_x % 32;
        let tile_addr = nametable + (coarse_y * 32 + coarse_x) as u16;
        let cache_matches = self.bg_tile_cache_valid
            && self.bg_tile_cache_tile_addr == tile_addr
            && self.bg_tile_cache_pattern_base == pattern_base
            && self.bg_tile_cache_fine_y == fine_y as u8
            && self.bg_tile_cache_start_x == self.line_scroll_start_x;
        if !cache_matches {
            let tile = self.mem_read(tile_addr, cartridge) as u16;
            let pattern_addr = pattern_base + tile * 16 + fine_y as u16;
            self.bg_tile_cache_low = self.mem_read(pattern_addr, cartridge);
            self.bg_tile_cache_high = self.mem_read(pattern_addr + 8, cartridge);
            let attr_addr = nametable + 0x3C0 + ((coarse_y / 4) * 8 + coarse_x / 4) as u16;
            let attr = self.mem_read(attr_addr, cartridge);
            let shift = (((coarse_y % 4) / 2) * 4 + ((coarse_x % 4) / 2) * 2) as u8;
            self.bg_tile_cache_palette_id = (attr >> shift) & 3;
            self.bg_tile_cache_tile_addr = tile_addr;
            self.bg_tile_cache_pattern_base = pattern_base;
            self.bg_tile_cache_fine_y = fine_y as u8;
            self.bg_tile_cache_start_x = self.line_scroll_start_x;
            self.bg_tile_cache_valid = true;
        }

        let col = (scroll_x % 8) as u16;
        let pixel = ((self.bg_tile_cache_low >> (7 - col)) & 1)
            | (((self.bg_tile_cache_high >> (7 - col)) & 1) << 1);
        self.background_opaque[index] = pixel != 0;
        if pixel == 0 {
            self.framebuffer[index] = self.output_color(self.palette[0]);
        } else {
            let palette_index = (self.bg_tile_cache_palette_id * 4 + pixel) as usize;
            self.framebuffer[index] = self.output_color(self.palette[palette_index]);
        }
    }

    /// Emits the background pixel selected by the live 2C02 pattern/attribute shifters.
    ///
    /// The high bit of each 16-bit register is the pixel at the beam; fine-X selects
    /// a subpixel offset into the fetched tile stream. This keeps output synchronized
    /// with the dot-driven fetch pipeline rather than independently rereading VRAM.
    fn render_background_pixel_from_shifters(&mut self, x: usize, y: usize) {
        if x >= 256 || y >= 240 { return; }
        let index = y * 256 + x;
        if self.mask & 0x08 == 0 || (x < 8 && self.mask & 0x02 == 0) {
            self.framebuffer[index] = self.output_color(self.palette[0]);
            self.background_opaque[index] = false;
            return;
        }

        let bit = 0x8000u16 >> self.fine_x;
        let pixel = (((self.bg_pattern_shift_low & bit) != 0) as u8)
            | ((((self.bg_pattern_shift_high & bit) != 0) as u8) << 1);
        let palette_id = (((self.bg_attribute_shift_low & bit) != 0) as u8)
            | ((((self.bg_attribute_shift_high & bit) != 0) as u8) << 1);
        self.background_opaque[index] = pixel != 0;
        let palette_index = if pixel == 0 {
            0
        } else {
            (palette_id * 4 + pixel) as usize
        };
        self.framebuffer[index] = self.output_color(self.palette[palette_index]);
    }

    /// Draws the highest-priority opaque sprite pixel at the current beam position.
    ///
    /// The first eight sprites intersecting a scanline participate, in OAM order.
    /// OAM bytes are latched for the line; pattern and palette memory remain live so
    /// CHR-RAM and palette writes affect only pixels not yet emitted.
    fn render_sprite_pixel(&mut self, x: usize, y: usize, cartridge: Option<&Cartridge>) {
        if x >= 256 || y >= 240 || self.mask & 0x10 == 0
            || (x < 8 && self.mask & 0x04 == 0)
        {
            return;
        }

        // Candidates and their OAM bytes are latched once per scanline. This avoids
        // rescanning all 64 entries for every pixel and prevents mid-line OAM writes
        // from retroactively changing the selected secondary-OAM sprites.
        self.evaluate_sprite_line_if_needed(y);
        for slot in 0..self.sprite_line_count as usize {
            let sprite = self.sprite_line_oam[slot];
            let top = sprite_top(sprite[0]);
            let left = sprite[3] as usize;
            let tile = sprite[1] as usize;
            let attributes = sprite[2];
            let pixel = if self.sprite_pattern_valid[slot] {
                if self.sprite_x_counter[slot] != 0 { continue; }
                self.fetched_sprite_pixel(slot, attributes, x.saturating_sub(left)).unwrap_or(0)
            } else {
                if x < left || x >= left + 8 { continue; }
                self.sprite_pixel(tile, attributes, y.saturating_sub(top), x - left, cartridge)
            };
            if pixel == 0 { continue; }
            // A hidden opaque sprite still blocks lower-priority sprites.
            if attributes & 0x20 == 0 || !self.background_opaque[y * 256 + x] {
                let palette_index = 0x10 + ((attributes as usize & 3) * 4) + pixel as usize;
                let color = self.palette[Self::palette_index(0x3F00 + palette_index as u16)];
                self.framebuffer[y * 256 + x] = self.output_color(color);
            }
            return;
        }
    }

    /// Performs the two CHR reads for each secondary-OAM sprite slot.
    ///
    /// The eight slots occupy dots 257-320. Pattern planes are fetched on
    /// phases 4 and 6 of each eight-dot slot and retained for the following line.
    fn clock_sprite_pattern_fetch(&mut self, cartridge: Option<&Cartridge>) {
        let rendering_line = self.scanline < 240 || self.scanline == 261;
        if !rendering_line {
            return;
        }

        // A new sprite-fetch window invalidates the previous line's fetched
        // pattern data even when rendering is disabled at dot 257. Otherwise,
        // enabling sprites partway through the window can expose stale shifters
        // from the preceding scanline before the current line has fetched them.
        if self.dot == 257 {
            self.sprite_pattern_valid = [false; 8];
            self.sprite_pattern_low_valid = [false; 8];
        }
        if self.mask & 0x18 == 0 || !(257..=320).contains(&self.dot) {
            return;
        }
        let phase = (self.dot - 257) & 7;
        if phase != 4 && phase != 6 {
            return;
        }
        let slot = ((self.dot - 257) / 8) as usize;
        let sprite = self.sprite_line_oam[slot];
        let target_y = if self.scanline == 261 { 0 } else { self.scanline as usize + 1 };
        let top = sprite_top(sprite[0]);
        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        let row = target_y.wrapping_sub(top) % height;
        let address = self.sprite_pattern_address(sprite[1] as usize, sprite[2], row);
        if phase == 4 {
            self.sprite_pattern_low[slot] = self.mem_read(address, cartridge);
            self.sprite_pattern_low_valid[slot] = true;
        } else {
            let high = self.mem_read(address + 8, cartridge);
            self.sprite_pattern_high[slot] = high;
            // Reverse flipped bytes at fetch time so output shifters always emit
            // their most-significant bit from the sprite's left edge.
            if sprite[2] & 0x40 != 0 {
                self.sprite_shift_low[slot] = self.sprite_pattern_low[slot].reverse_bits();
                self.sprite_shift_high[slot] = high.reverse_bits();
            } else {
                self.sprite_shift_low[slot] = self.sprite_pattern_low[slot];
                self.sprite_shift_high[slot] = high;
            }
            // A high-plane fetch alone cannot make this slot usable: if rendering
            // was enabled after phase 4, the low byte still belongs to an older
            // scanline (or power-on state). Publish the pair only after both reads
            // have occurred in this fetch window.
            self.sprite_pattern_valid[slot] = self.sprite_pattern_low_valid[slot];
        }
    }

    /// Advances sprite X counters and pattern shifters after the current pixel.
    fn clock_sprite_output_pipeline(&mut self) {
        // The sprite output units are clocked only while either rendering
        // layer is active. With rendering disabled, X delays and pattern
        // shifters must retain their state rather than silently consuming pixels.
        if self.mask & 0x18 == 0 {
            return;
        }
        for slot in 0..self.sprite_line_count as usize {
            if self.sprite_x_counter[slot] != 0 {
                self.sprite_x_counter[slot] -= 1;
            } else if self.sprite_pattern_valid[slot] {
                self.sprite_shift_low[slot] <<= 1;
                self.sprite_shift_high[slot] <<= 1;
            }
        }
    }

    /// Reads the current MSB of the fetched sprite shifters. Direct renderer/debug
    /// calls retain coordinate-based sampling when the beam was not clocked.
    fn fetched_sprite_pixel(&self, slot: usize, _attributes: u8, _screen_x: usize) -> Option<u8> {
        if !self.sprite_pattern_valid[slot] { return None; }
        Some(((self.sprite_shift_low[slot] >> 7) & 1)
            | (((self.sprite_shift_high[slot] >> 7) & 1) << 1))
    }

    /// Advances the 6-bit primary-OAM sprite index and ends evaluation only
    /// after all 64 entries have been visited from the OAMADDR-selected start.
    #[inline]
    fn advance_sprite_eval_n(&mut self) {
        self.eval_n = self.eval_n.wrapping_add(1) & 0x3F;
        self.eval_n_steps = self.eval_n_steps.saturating_add(1);
    }

    /// Advances the 2C02 sprite evaluator by one PPU dot.
    ///
    /// Dots 1-64 clear secondary OAM. Dots 65-256 scan primary OAM using
    /// n/m byte counters, copying the first eight in-range sprites and then
    /// running the diagonal overflow scan. This is cycle-driven so CPU OAM
    /// writes between dots can affect sprites that have not yet been evaluated.
    fn clock_sprite_evaluator(&mut self) {
        // The 2C02 does not run OAM initialization or sprite evaluation on
        // the pre-render scanline. Sprite fetch still runs there, but line 0
        // must not inherit a freshly evaluated sprite list from this line.
        let rendering_line = self.scanline < 240;
        if self.dot == 1 {
            // The evaluator's target is derived from the beam even when rendering
            // is currently disabled. Games may enable rendering partway through
            // dots 1-256; in that case the evaluator must resume against this
            // scanline's successor rather than a stale target from the prior line.
            self.eval_target_y = if self.scanline == 261 { 0 } else { (self.scanline + 1) as u8 };
            self.eval_n = 0;
            self.eval_n_steps = 0;
            self.eval_m = 0;
            self.eval_latch = 0xFF;
            self.eval_copying = false;
            self.eval_copy_byte = 0;
            self.eval_count = 0;
            self.eval_overflow_detection = false;
        }
        if !rendering_line || self.mask & 0x18 == 0 {
            return;
        }

        if self.dot == 1 {
            self.eval_oam = [[0xFF; 4]; 8];
            self.eval_indices = [0xFF; 8];
        }

        if (1..=64).contains(&self.dot) {
            if self.dot % 2 == 0 {
                let index = (self.dot / 2 - 1) as usize;
                if index < 32 {
                    self.eval_oam[index / 4][index % 4] = 0xFF;
                }
            }
            return;
        }
        // OAMADDR seeds the primary-OAM evaluator at the beginning of dot 65.
        // Its high six bits select n and its low two bits select m, so a nonzero
        // low field makes the first Y comparison consume a tile/attribute/X byte.
        if self.dot == 65 {
            self.eval_n = (self.oam_addr >> 2) & 0x3F;
            self.eval_n_steps = 0;
            self.eval_m = self.oam_addr & 3;
            self.eval_copy_byte = 0;
        }

        // Some callers (debug views and timing-focused tests) can place the beam
        // directly at dot 255 instead of advancing through dots 1-255. In that
        // case no evaluator state exists yet; synthesize the line once rather than
        // publishing an empty secondary OAM. Normal emulation always takes the
        // cycle-by-cycle path above.
        if self.dot == 256
            && self.eval_n == 0
            && self.eval_n_steps == 0
            && self.eval_m == 0
            && self.eval_count == 0
            && !self.eval_copying
        {
            let target = if self.scanline == 261 { 0 } else { self.scanline as usize + 1 };
            self.eval_target_y = target as u8;
            // A sparse/manual beam jump can leave a cached line from a previous
            // frame; force the compatibility snapshot to rebuild for this target.
            self.sprite_line = u16::MAX;
            self.evaluate_sprite_line_if_needed(target);
            self.update_sprite_overflow(self.scanline as usize);
            return;
        }
        if !(65..=256).contains(&self.dot) || self.eval_n_steps >= 64 {
            if self.dot == 256 {
                self.sprite_line_oam = self.eval_oam;
                self.sprite_line_indices = self.eval_indices;
                self.sprite_line_count = self.eval_count;
                self.sprite_line = self.eval_target_y as u16;
            }
            return;
        }

        // Odd dots read one primary-OAM byte; even dots consume that byte.
        if self.dot & 1 != 0 {
            let address = usize::from(self.eval_n) * 4 + usize::from(self.eval_m);
            self.eval_latch = self.oam[address];
            return;
        }

        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        let value = self.eval_latch;
        if self.eval_count < 8 {
            if !self.eval_copying {
                let top = sprite_eval_top(value);
                if (self.eval_target_y as usize) >= top
                    && (self.eval_target_y as usize) < top + height
                {
                    let slot = self.eval_count as usize;
                    self.eval_oam[slot][0] = value;
                    self.eval_indices[slot] = self.eval_n;
                    self.eval_copy_byte = 1;
                    self.eval_m = (self.eval_m + 1) & 3;
                    if self.eval_m == 0 {
                        self.advance_sprite_eval_n();
                    }
                    self.eval_copying = true;
                } else {
                    // A failed Y comparison advances n but leaves the byte
                    // offset m intact; misaligned OAMADDR walks stay misaligned.
                    self.advance_sprite_eval_n();
                }
            } else {
                let slot = self.eval_count as usize;
                let byte = usize::from(self.eval_copy_byte);
                self.eval_oam[slot][byte] = value;
                self.eval_copy_byte += 1;
                self.eval_m = (self.eval_m + 1) & 3;
                if self.eval_m == 0 {
                    self.advance_sprite_eval_n();
                }
                if self.eval_copy_byte >= 4 {
                    self.eval_copy_byte = 0;
                    self.eval_count += 1;
                    if self.eval_count == 8 {
                        self.eval_overflow_detection = true;
                    }
                    self.eval_copying = false;
                }
            }
        } else {
            // After eight sprites, the hardware's broken n/m walk may compare
            // tile/attribute/X bytes as though they were Y coordinates.
            let top = sprite_eval_top(value);
            // An out-of-range comparison after secondary OAM fills advances
            // both n and m without carry, producing the diagonal overflow bug.
            // The first in-range comparison sets overflow and disables that
            // glitch; subsequent cycles resume normal n-only advancement.
            if self.eval_overflow_detection {
                if (self.eval_target_y as usize) >= top
                    && (self.eval_target_y as usize) < top + height
                {
                    self.status |= 0x20;
                    self.eval_overflow_detection = false;
                } else {
                    self.advance_sprite_eval_n();
                    self.eval_m = (self.eval_m + 1) & 3;
                }
            } else {
                self.advance_sprite_eval_n();
                self.eval_m = 0;
            }
            if self.eval_n_steps >= 64 {
                self.sprite_line = self.eval_target_y as u16;
            }
        }
        if self.dot == 256 {
            self.sprite_line_oam = self.eval_oam;
            self.sprite_line_indices = self.eval_indices;
            self.sprite_line_count = self.eval_count;
            self.sprite_line = self.eval_target_y as u16;
        }
    }

    /// Fallback for direct renderer calls that did not advance the PPU beam.
    /// Normal emulation fills this line through clock_sprite_evaluator().
    fn evaluate_sprite_line_if_needed(&mut self, y: usize) {
        if y >= 240 || (self.sprite_line == y as u16 && (self.ppu_cycle != 0 || self.dot != 0)) {
            return;
        }
        self.sprite_line = y as u16;
        self.sprite_line_count = 0;
        self.sprite_line_oam = [[0xFF; 4]; 8];
        self.sprite_line_indices = [0xFF; 8];
        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        for index in 0..64usize {
            let base = index * 4;
            let top = sprite_top(self.oam[base]);
            if y < top || y >= top + height { continue; }
            let slot = self.sprite_line_count as usize;
            if slot == 8 { break; }
            self.sprite_line_oam[slot].copy_from_slice(&self.oam[base..base + 4]);
            self.sprite_line_indices[slot] = index as u8;
            self.sprite_line_count += 1;
        }
    }
    /// Emulates the sprite-overflow scan for the following scanline.
    ///
    /// After the first eight in-range sprites, the 2C02's overflow logic does not
    /// keep checking only Y bytes: its n/m counters can walk diagonally through
    /// tile, attribute and X bytes. This intentionally reproduces the resulting
    /// false positives and false negatives instead of using a simple sprite count.
    fn update_sprite_overflow(&mut self, y: usize) {
        // Sprite evaluation at dot 256 selects sprites for the following scanline.
        let target_y = if y == 261 { 0 } else { y + 1 };
        let height = if self.ctrl & 0x20 != 0 { 16usize } else { 8usize };
        let in_range = |oam_y: u8| {
            let top = sprite_eval_top(oam_y);
            target_y >= top && target_y < top + height
        };

        let mut found = 0usize;
        let mut next_sprite = 0usize;
        for sprite in 0..64usize {
            if in_range(self.oam[sprite * 4]) {
                found += 1;
                if found == 8 {
                    next_sprite = sprite + 1;
                    break;
                }
            }
        }
        if found < 8 || next_sprite >= 64 { return; }

        // Mirror the 2C02's diagonal overflow walk: a hit advances m with
        // carry into n, while a miss increments both counters without carry.
        let mut n = next_sprite;
        let mut m = 0usize;
        while n < 64 {
            if in_range(self.oam[n * 4 + m]) {
                self.status |= 0x20;
                m = (m + 1) & 3;
                if m == 0 { n += 1; }
            } else {
                n += 1;
                m = (m + 1) & 3;
            }
        }
    }


    /// Renders a complete background snapshot using the current VRAM scroll address.
    ///
    /// The framebuffer contains 6-bit NES palette indices (not host RGB pixels), so the
    /// frontend can apply its chosen NTSC/PAL palette without changing emulation state.
    /// Background rendering is intentionally frame-based; per-dot fetch timing and
    /// mid-frame scroll changes are not implemented yet.
    pub fn render_background(&mut self, cartridge: Option<&Cartridge>) {
        const WIDTH: usize = 256;
        const HEIGHT: usize = 240;
        let rendering_enabled = self.mask & 0x08 != 0;
        let show_left = self.mask & 0x02 != 0;
        let pattern_base = if self.ctrl & 0x10 != 0 { 0x1000 } else { 0x0000 };
        // Direct/manual snapshots before the first pre-render latch use live registers;
        // normal frame rendering uses the captured start scroll rather than end-of-frame v.
        let scroll_v = if self.frame_scroll_valid { self.frame_scroll_v } else { self.v };
        let scroll_fine_x = if self.frame_scroll_valid { self.frame_fine_x } else { self.fine_x };
        let base_nt_x = ((scroll_v >> 10) & 1) as usize;
        let base_nt_y = ((scroll_v >> 11) & 1) as usize;
        let base_coarse_x = (scroll_v & 0x1F) as usize;
        let base_coarse_y = ((scroll_v >> 5) & 0x1F) as usize;
        let fine_y = ((scroll_v >> 12) & 7) as usize;

        for y in 0..HEIGHT {
            // Vertical scroll is constant across a scanline; compute its wrapped
            // coarse-Y/nametable address once instead of repeating it for every pixel.
            let scroll_y = base_coarse_y * 8 + fine_y + y;
            let tile_y = scroll_y / 8;
            let (coarse_y, nt_y) = Self::scroll_coarse_y(base_coarse_y, base_nt_y, tile_y - base_coarse_y);
            // Snapshot rendering follows the same tile-latch rule as the beam
            // renderer: decode each tile's nametable, pattern and attribute bytes
            // once, then reuse them for its eight output pixels.
            let mut cached_tile_addr = None;
            let mut cached_low = 0u8;
            let mut cached_high = 0u8;
            let mut cached_palette_id = 0u8;
            for x in 0..WIDTH {
                let output = y * WIDTH + x;
                if !rendering_enabled || (x < 8 && !show_left) {
                    self.framebuffer[output] = self.output_color(self.palette[0]);
                    self.background_opaque[output] = false;
                    continue;
                }
                let scroll_x = base_coarse_x * 8 + (scroll_fine_x as usize) + x;
                let tile_x = scroll_x / 8;
                let nt_x = base_nt_x ^ ((tile_x / 32) & 1);
                let nametable = 0x2000u16 + ((nt_y * 2 + nt_x) as u16) * 0x400;
                let coarse_x = tile_x % 32;
                let tile_addr = nametable + (coarse_y * 32 + coarse_x) as u16;
                let row = (scroll_y % 8) as u16;
                let col = (scroll_x % 8) as u16;
                if cached_tile_addr != Some(tile_addr) {
                    let tile = self.mem_read(tile_addr, cartridge) as u16;
                    let pattern_addr = pattern_base + tile * 16 + row;
                    cached_low = self.mem_read(pattern_addr, cartridge);
                    cached_high = self.mem_read(pattern_addr + 8, cartridge);
                    let attr_addr = nametable + 0x3C0
                        + ((coarse_y / 4) * 8 + coarse_x / 4) as u16;
                    let attr = self.mem_read(attr_addr, cartridge);
                    let shift = (((coarse_y % 4) / 2) * 4 + ((coarse_x % 4) / 2) * 2) as u8;
                    cached_palette_id = (attr >> shift) & 3;
                    cached_tile_addr = Some(tile_addr);
                }
                let bit = 7 - col;
                let pixel = ((cached_low >> bit) & 1) | (((cached_high >> bit) & 1) << 1);
                self.background_opaque[output] = pixel != 0;
                if pixel == 0 {
                    self.framebuffer[output] = self.output_color(self.palette[0]);
                } else {
                    self.framebuffer[output] = self.output_color(
                        self.palette[(cached_palette_id * 4 + pixel) as usize]
                    );
                }
            }
        }
    }

    /// Renders a background snapshot and composites sprites in OAM priority order.
    /// Sprite 0 hit and first-eight-per-scanline overflow are approximated; this is not
    /// a dot-accurate sprite evaluator and does not model fetch contention.
    pub fn render_frame(&mut self, cartridge: Option<&Cartridge>) {
        self.render_background(cartridge);
        // Sprite 0 hit and overflow are derived from this snapshot, not persistent events.
        // Recompute both so changing OAM or masks cannot leave stale status behind.
        self.status &= !0x60;
        if self.mask & 0x18 == 0 { return; }
        let sprite_height: usize = if self.ctrl & 0x20 != 0 { 16 } else { 8 };

        // Sprite evaluation still runs when background rendering is enabled but
        // sprite pixels are masked off. Preserve overflow status in snapshot mode too.
        if self.mask & 0x10 == 0 {
            let mut rows_per_scanline = [0u8; 240];
            for sprite in 0..64usize {
                let top = sprite_top(self.oam[sprite * 4]);
                for sy in 0..sprite_height {
                    let y = top + sy;
                    if y >= 240 { continue; }
                    rows_per_scanline[y] = rows_per_scanline[y].saturating_add(1);
                    if rows_per_scanline[y] > 8 { self.status |= 0x20; }
                }
            }
            return;
        }

        let mut rows_per_scanline = [0u8; 240];
        // The first opaque sprite in OAM owns each pixel, even if hidden behind BG.
        let mut sprite_claimed = vec![false; 256 * 240];
        for sprite in 0..64usize {
            let base = sprite * 4;
            let top = sprite_top(self.oam[base]);
            let tile = self.oam[base + 1] as usize;
            let attributes = self.oam[base + 2];
            let left = self.oam[base + 3] as usize;
            let behind_background = attributes & 0x20 != 0;
            for sy in 0..sprite_height {
                let y = top + sy;
                if y >= 240 { continue; }
                rows_per_scanline[y] = rows_per_scanline[y].saturating_add(1);
                if rows_per_scanline[y] > 8 { self.status |= 0x20; continue; }
                for sx in 0..8usize {
                    let x = left + sx;
                    if x >= 256 || (x < 8 && self.mask & 0x04 == 0) { continue; }
                    let pixel = self.sprite_pixel(tile, attributes, sy, sx, cartridge);
                    if pixel == 0 { continue; }
                    let index = y * 256 + x;
                    // Background and sprite left-edge clipping are independent PPUMASK bits.
                    // The background clip must not hide a sprite whose own left-edge bit is set.
                    if sprite == 0 && self.background_opaque[index] && x < 255 {
                        self.status |= 0x40;
                    }
                    // Lower OAM indices have priority. A sprite hidden by the background
                    // still claims the pixel and must not let a later sprite show through.
                    if sprite_claimed[index] { continue; }
                    sprite_claimed[index] = true;
                    if !behind_background || !self.background_opaque[index] {
                        let palette_index = 0x10 + ((attributes as usize & 3) * 4) + pixel as usize;
                        self.framebuffer[index] = self.output_color(self.palette[Self::palette_index(0x3F00 + palette_index as u16)]);
                    }
                }
            }
        }
    }

    /// Keeps the approximate pixel sampler aligned when CPU PPUDATA accesses
    /// advance the live VRAM address during a visible scanline.
    fn sync_visible_scroll_after_vram_access(&mut self) {
        if self.scanline < 240 && (1..=256).contains(&self.dot) && self.mask & 0x18 != 0 {
            self.line_scroll_v = self.v;
            self.line_scroll_start_x = self.dot as usize;
        }
    }

    /// Advances the coarse X scroll field, wrapping into the horizontal nametable bit.
    fn increment_coarse_x(&mut self) {
        if self.v & 0x001F == 31 {
            self.v &= !0x001F;
            self.v ^= 0x0400;
        } else {
            self.v = self.v.wrapping_add(1);
        }
    }

    /// Advances fine Y and then coarse Y, toggling the vertical nametable when needed.
    fn increment_y(&mut self) {
        if self.v & 0x7000 != 0x7000 {
            self.v = self.v.wrapping_add(0x1000);
            return;
        }
        self.v &= !0x7000;
        let coarse_y = (self.v & 0x03E0) >> 5;
        match coarse_y {
            29 => {
                self.v &= !0x03E0;
                self.v ^= 0x0800;
            }
            31 => self.v &= !0x03E0,
            _ => self.v = (self.v & !0x03E0) | ((coarse_y + 1) << 5),
        }
    }

    /// Applies the PPU grayscale output mask while retaining a 6-bit palette index.
    fn output_color(&self, color: u8) -> u8 {
        if self.mask & 0x01 != 0 { color & 0x30 } else { color & 0x3F }
    }

    /// Returns PPUMASK's NTSC color-emphasis bits (red, green, blue).
    /// The indexed framebuffer intentionally remains a six-bit palette image;
    /// frontends can apply these output-stage channel attenuations when converting it.
    pub(crate) fn color_emphasis(&self) -> u8 { (self.mask >> 5) & 0x07 }

    /// Returns the most recently rendered 256x240 image as NES palette indices.
    pub fn framebuffer(&self) -> &[u8] { &self.framebuffer }

    /// Returns whether either background or sprite rendering is enabled in PPUMASK.
    /// MMC3 scanline IRQ approximation must not advance while the PPU is idle.
    pub fn rendering_enabled(&self) -> bool { self.mask & 0x18 != 0 }

    /// Returns the monotonic PPU-dot counter used to rebase mapper sampling after reset.
    pub(crate) fn cycle_count(&self) -> u64 { self.ppu_cycle }

    /// Returns the current scanline and dot for diagnostics and tests.
    pub fn position(&self) -> (u16, u16) { (self.scanline, self.dot) }

    /// Returns a read-only view of the primary OAM bytes.
    pub fn oam(&self) -> &[u8; 256] { &self.oam }

    /// Records the current PPU beam and interrupt state in the bounded timing history.
    #[cfg(feature = "ppu-timing-diagnostics")]
    fn record_timing_event(&mut self, kind: &'static str) {
        // PPUSTATUS polling can generate hundreds of thousands of read events
        // during interrupt ROMs. Those transactions are already preserved by
        // CpuBusTraceEntry; keeping them here would evict the rarer PPUCTRL and
        // NMI edge transitions needed to diagnose CPU/PPU synchronization.
        if matches!(kind, "STATUS_READ" | "STATUS_READ_COMPLETE") {
            return;
        }
        if self.timing_events.len() == TIMING_EVENT_CAPACITY {
            self.timing_events.pop_front();
        }
        self.timing_events.push_back(PpuTimingEvent {
            cycle: self.ppu_cycle,
            scanline: self.scanline,
            dot: self.dot,
            kind,
            status: self.status,
            ctrl: self.ctrl,
            nmi_line: self.nmi_line,
            nmi_pending: self.nmi_pending,
            nmi_vblank_delay: self.nmi_vblank_delay,
            suppress_vblank: self.suppress_vblank,
        });
    }

    /// Diagnostic call sites compile to a no-op in ordinary builds.
    #[cfg(not(feature = "ppu-timing-diagnostics"))]
    #[inline(always)]
    fn record_timing_event(&mut self, _kind: &'static str) {}

    /// Returns the bounded PPU timing-event history, oldest first.
    #[cfg(feature = "ppu-timing-diagnostics")]
    pub fn timing_events(&self) -> Vec<PpuTimingEvent> {
        self.timing_events.iter().copied().collect()
    }

    /// Updates the NMI output line and latches only low-to-high transitions.
    fn update_nmi_line(&mut self) {
        let line = self.ctrl & 0x80 != 0
            && self.status & 0x80 != 0
            && !self.nmi_vblank_delay;
        if line && !self.nmi_line {
            self.nmi_pending = true;
            self.nmi_line = line;
            self.record_timing_event("NMI_RISE");
        } else if !line && self.nmi_line {
            self.nmi_line = line;
            self.record_timing_event("NMI_FALL");
        } else {
            self.nmi_line = line;
        }
    }

    /// Returns the current PPU NMI output level for CPU-cycle sampling.
    pub(crate) fn nmi_line(&self) -> bool { self.nmi_line }

    /// Records CPU-side NMI sampling only around the VBlank race window.
    /// Compiled only for diagnostic builds, never into public release builds.
    #[cfg(feature = "ppu-timing-diagnostics")]
    pub(crate) fn record_cpu_nmi_sample(&mut self, captured_edge: bool) {
        if (self.scanline == 241 && self.dot <= 30)
            || (self.scanline == 261 && self.dot <= 3)
        {
            self.record_timing_event(if captured_edge {
                "CPU_NMI_CAPTURE"
            } else {
                "CPU_NMI_SAMPLE"
            });
        }
    }

    /// Takes a pending rising-edge NMI request generated by vblank.
    pub fn take_nmi_request(&mut self) -> bool { core::mem::replace(&mut self.nmi_pending, false) }

    fn increment_vram_address(&mut self) {
        // During active rendering, PPUDATA accesses collide with the background
        // fetch pipeline: the 2C02 increments coarse X and then fine/coarse Y,
        // rather than applying PPUCTRL's linear +1/+32 increment. This matters
        // for raster effects and for code that touches $2007 while the beam is
        // fetching visible or prefetch tiles.
        let rendering_scanline = self.scanline < 240 || self.scanline == 261;
        let rendering_fetch_window = (1..=256).contains(&self.dot)
            || (321..=336).contains(&self.dot);
        if self.mask & 0x18 != 0 && rendering_scanline && rendering_fetch_window {
            self.increment_coarse_x();
            self.increment_y();
        } else {
            self.v = self.v.wrapping_add(if self.ctrl & 4 != 0 { 32 } else { 1 }) & 0x7FFF;
        }
        self.v &= 0x7FFF;
    }

    fn mem_read(&self, address: u16, cartridge: Option<&Cartridge>) -> u8 {
        let address = address & 0x3FFF;
        match address {
            0x0000..=0x1FFF => cartridge.and_then(|c| c.ppu_read(address)).unwrap_or(0),
            0x2000..=0x3EFF => self.nametables[Self::nametable_index(address, cartridge.map(Cartridge::mirroring).unwrap_or(Mirroring::Horizontal))],
            _ => self.palette[Self::palette_index(address)],
        }
    }

    fn mem_write(&mut self, address: u16, value: u8, cartridge: Option<&mut Cartridge>) {
        let address = address & 0x3FFF;
        match address {
            0x0000..=0x1FFF => { if let Some(c) = cartridge { c.ppu_write(address, value); } }
            0x2000..=0x3EFF => {
                let mirroring = cartridge.as_ref().map(|c| c.mirroring()).unwrap_or(Mirroring::Horizontal);
                let index = Self::nametable_index(address, mirroring);
                self.nametables[index] = value;
            }
            _ => { self.palette[Self::palette_index(address)] = value & 0x3F; }
        }
    }

    /// Advances coarse Y using the two special PPU rollover rows.
    fn scroll_coarse_y(mut coarse_y: usize, mut nt_y: usize, rows: usize) -> (usize, usize) {
        for _ in 0..rows {
            match coarse_y {
                29 => { coarse_y = 0; nt_y ^= 1; }
                31 => coarse_y = 0,
                _ => coarse_y += 1,
            }
        }
        (coarse_y, nt_y)
    }

    fn nametable_index(address: u16, mirroring: Mirroring) -> usize {
        let relative = (address as usize - 0x2000) % 0x1000;
        let table = relative / 0x400;
        let offset = relative % 0x400;
        let physical = match mirroring {
            Mirroring::Vertical => table & 1,
            Mirroring::Horizontal => table >> 1,
            Mirroring::FourScreen => table,
            Mirroring::OneScreenLower => 0,
            Mirroring::OneScreenUpper => 1,
        };
        physical * 0x400 + offset
    }

    fn palette_index(address: u16) -> usize {
        let mut index = (address as usize - 0x3F00) & 0x1F;
        if index == 0x10 || index == 0x14 || index == 0x18 || index == 0x1C { index -= 0x10; }
        index
    }
}

#[cfg(test)]
mod mid_scanline_scroll_regressions {
    use super::*;

    #[test]
    fn second_ppu_address_write_rebases_only_the_unrendered_scanline() {
        let mut ppu = Ppu::new();
        ppu.scanline = 40;
        ppu.dot = 80;
        ppu.mask = 0x08;

        // Set VRAM address to $2100 with the two-write $2006 protocol.
        ppu.cpu_write_register(6, 0x21, None);
        ppu.cpu_write_register(6, 0x00, None);

        assert_eq!(ppu.v, 0x2100);
        assert_eq!(ppu.line_scroll_v, 0x2100,
            "the next background pixel must use the newly written VRAM address");
        assert_eq!(ppu.line_scroll_start_x, 80,
            "the new address must start at the next unrendered pixel, not pixel zero");
    }

    #[test]
    fn ppudata_increment_rebases_visible_scroll_for_future_pixels() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 100;
        ppu.mask = 0x08;
        ppu.v = 0x2000;

        ppu.cpu_write_register(7, 0x55, None);

        assert_eq!(ppu.v, 0x3001,
            "a rendering-time PPUDATA access advances coarse X and fine Y");
        assert_eq!(ppu.line_scroll_v, 0x3001,
            "the updated rendering address affects the subsequent visible fetch address");
        assert_eq!(ppu.line_scroll_start_x, 100,
            "the updated address applies from the next unrendered pixel");
    }

    #[test]
    fn ppudata_does_not_rebase_scroll_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 100;
        ppu.mask = 0;
        ppu.v = 0x2000;
        ppu.line_scroll_v = 0x2123;
        ppu.line_scroll_start_x = 24;

        ppu.cpu_write_register(7, 0x55, None);

        assert_eq!(ppu.v, 0x2001);
        assert_eq!(ppu.line_scroll_v, 0x2123);
        assert_eq!(ppu.line_scroll_start_x, 24);
    }

    #[test]
    fn ppudata_does_not_rebase_scroll_during_vblank() {
        let mut ppu = Ppu::new();
        ppu.scanline = 250;
        ppu.dot = 100;
        ppu.mask = 0x08;
        ppu.v = 0x2000;
        ppu.line_scroll_v = 0x2123;
        ppu.line_scroll_start_x = 24;

        ppu.cpu_write_register(7, 0x55, None);

        assert_eq!(ppu.v, 0x2001);
        assert_eq!(ppu.line_scroll_v, 0x2123);
        assert_eq!(ppu.line_scroll_start_x, 24);
    }

    #[test]
    fn new_scanline_resets_the_scroll_sampling_origin() {
        let mut ppu = Ppu::new();
        ppu.scanline = 40;
        ppu.dot = 80;
        ppu.mask = 0x08;
        ppu.line_scroll_start_x = 80;
        ppu.tick(1);

        assert_eq!(ppu.position(), (40, 81));
        assert_eq!(ppu.line_scroll_start_x, 80,
            "the origin stays fixed until the next scanline starts");
        ppu.tick(261);

        assert_eq!(ppu.position(), (41, 1));
        assert_eq!(ppu.line_scroll_start_x, 0,
            "each visible scanline begins with a fresh scroll origin");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_screen_mirroring_maps_all_nametables_to_selected_physical_page() {
        for (mirroring, physical) in [
            (Mirroring::OneScreenLower, 0usize),
            (Mirroring::OneScreenUpper, 1usize),
        ] {
            for table in 0..4u16 {
                assert_eq!(
                    Ppu::nametable_index(0x2000 + table * 0x400 + 0x123, mirroring),
                    physical * 0x400 + 0x123
                );
            }
        }
    }

    #[test]
    fn status_read_clears_vblank_and_write_toggle() {
        let mut ppu = Ppu::new();
        ppu.tick(243 * 341 + 1);
        assert_ne!(ppu.cpu_read_register(2, None) & 0x80, 0);
        assert_eq!(ppu.cpu_read_register(2, None) & 0x80, 0);
        ppu.cpu_write_register(5, 0x12, None);
        ppu.cpu_write_register(5, 0x34, None);
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        assert_eq!(ppu.v, 0x2000);
    }

    #[test]
    fn ppu_io_latch_decays_high_bits_after_about_600ms() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0xFF, None);
        ppu.ppu_cycle = PPU_IO_LATCH_DECAY_DOTS - 1;

        assert_eq!(ppu.cpu_read_register(1, None), 0xFF,
            "write-only register reads must preserve the still-charged I/O latch");
        ppu.ppu_cycle += 1;
        assert_eq!(ppu.cpu_read_register(1, None), 0,
            "an unrefreshed high bit must decay after the hardware interval");
    }

    #[test]
    fn status_reads_refresh_only_the_three_driven_high_bits() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0xFF, None);
        ppu.status = 0;
        ppu.ppu_cycle = PPU_IO_LATCH_DECAY_DOTS - 1;

        assert_eq!(ppu.cpu_read_register(2, None) & 0xE0, 0);
        assert_eq!(ppu.open_bus & 0x1F, 0x1F,
            "the five undriven low bits retain their prior charge");
        ppu.ppu_cycle += 1;
        assert_eq!(ppu.cpu_read_register(1, None), 0,
            "the undriven low bits must decay independently");
    }

    #[test]
    fn status_read_returns_open_bus_low_bits_and_resets_scroll_latch() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0x1B, None);
        ppu.cpu_write_register(5, 0x03, None); // First $2005 write.
        let _ = ppu.cpu_read_register(2, None); // Reading status resets the shared write toggle.
        ppu.cpu_write_register(5, 0x28, None); // Must be interpreted as the first write again.
        assert_eq!(ppu.fine_x, 0);
        assert_eq!(ppu.t & 0x001F, 5);
        assert_eq!(ppu.cpu_read_register(2, None) & 0x1F, 0x08);
    }

    #[test]
    fn vblank_flag_clears_at_pre_render_start() {
        let mut ppu = Ppu::new();
        ppu.status |= 0xE0;
        ppu.scanline = 261;
        ppu.dot = 0;
        ppu.tick(1);
        assert_eq!(ppu.status & 0xE0, 0);
    }

    #[test]
    fn palette_ppudata_reads_preserve_open_bus_high_bits() {
        let mut ppu = Ppu::new();
        ppu.open_bus = 0xC0;
        ppu.v = 0x3F00;
        ppu.palette[0] = 0x2A;

        assert_eq!(ppu.cpu_read_register(7, None), 0xEA);
        assert_eq!(ppu.open_bus, 0xEA);
        assert_eq!(ppu.v, 0x3F01, "PPUDATA increments after a palette read");
        assert_eq!(ppu.read_buffer, 0, "palette reads refill the buffer from the nametable mirror");
    }

    #[test]
    fn non_palette_ppudata_reads_refresh_the_io_latch_with_returned_data() {
        let mut ppu = Ppu::new();
        ppu.nametables[0] = 0x5A;
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        assert_eq!(ppu.cpu_read_register(7, None), 0);
        assert_eq!(ppu.cpu_read_register(7, None), 0x5A);
        assert_eq!(ppu.cpu_read_register(0, None), 0x5A,
            "a non-palette PPUDATA read drives and refreshes all eight I/O-latch bits");
    }

    #[test]
    fn ppudata_non_palette_reads_are_buffered_and_increment_by_one() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        ppu.cpu_write_register(7, 0x5A, None);
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        assert_eq!(ppu.cpu_read_register(7, None), 0);
        assert_eq!(ppu.cpu_read_register(7, None), 0x5A);
        assert_eq!(ppu.v & 0x3FFF, 0x2002);
    }

    #[test]
    fn ppudata_during_rendering_increments_coarse_x_and_y_instead_of_linear_stride() {
        let mut ppu = Ppu::new();
        ppu.scanline = 20;
        ppu.dot = 40;
        ppu.mask = 0x08;
        ppu.ctrl = 0x04; // Linear mode would add 32; rendering mode must use X/Y increments.
        ppu.v = (3 << 12) | (4 << 5) | 7;

        ppu.increment_vram_address();

        assert_eq!(ppu.v & 0x001F, 8, "coarse X advances by one tile");
        assert_eq!((ppu.v >> 5) & 0x1F, 4, "coarse Y stays in the same row before fine-Y rollover");
        assert_eq!((ppu.v >> 12) & 7, 4, "fine Y advances by one during the rendering increment");
    }

    #[test]
    fn ppudata_rendering_increment_applies_special_vertical_rollover() {
        let mut ppu = Ppu::new();
        ppu.scanline = 20;
        ppu.dot = 100;
        ppu.mask = 0x18;
        // Fine Y 7 and coarse Y 29 wrap Y to row 0 and toggle vertical nametable.
        ppu.v = (7 << 12) | (29 << 5) | 31;

        ppu.increment_vram_address();

        assert_eq!(ppu.v & 0x001F, 0, "coarse X wraps");
        assert_ne!(ppu.v & 0x0400, 0, "coarse-X rollover toggles horizontal nametable");
        assert_eq!((ppu.v >> 5) & 0x1F, 0, "coarse Y 29 wraps to row zero");
        assert_eq!(ppu.v & 0x0800, 0x0800, "coarse Y 29 toggles vertical nametable");
        assert_eq!(ppu.v & 0x7000, 0, "fine Y wraps from seven to zero");
    }

    #[test]
    fn ppudata_keeps_control_increment_outside_rendering_fetch_windows() {
        let mut ppu = Ppu::new();
        ppu.scanline = 20;
        ppu.dot = 300; // Horizontal blank.
        ppu.mask = 0x08;
        ppu.ctrl = 0x04;
        ppu.v = 0x2100;

        ppu.increment_vram_address();

        assert_eq!(ppu.v, 0x2120, "outside fetch windows PPUCTRL still selects +32");
    }

    #[test]
    fn oamdata_reads_expose_internal_oam_bus_during_rendering() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.oam_addr = 0x20;
        ppu.oam[0x20] = 0x12;

        ppu.dot = 0;
        assert_eq!(ppu.cpu_read_register(4, None), 0x12,
            "before the clear phase OAMDATA reads primary OAM");

        ppu.dot = 65;
        ppu.eval_latch = 0xA7;
        assert_eq!(ppu.cpu_read_register(4, None), 0xA7,
            "sprite evaluation exposes its currently latched primary-OAM byte");

        ppu.dot = 100;
        ppu.eval_latch = 0x5C;
        assert_eq!(ppu.cpu_read_register(4, None), 0x5C);

        ppu.dot = 280;
        assert_eq!(ppu.cpu_read_register(4, None), 0xFF,
            "sprite fetch does not expose the byte at OAMADDR");
    }

    #[test]
    fn oamdata_write_is_ignored_and_oamaddr_advances_by_four_during_rendering() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.dot = 100;
        ppu.oam_addr = 0x20;
        ppu.oam[0x20] = 0xA5;

        ppu.cpu_write_register(4, 0x11, None);

        assert_eq!(ppu.oam[0x20], 0xA5, "rendering owns primary OAM");
        assert_eq!(ppu.oam_addr, 0x24, "blocked writes advance OAMADDR by four");
    }

    #[test]
    fn oamaddr_write_during_sprite_fetch_keeps_address_pinned_to_zero() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.dot = 280;
        ppu.oam_addr = 0x40;

        ppu.cpu_write_register(3, 0xA0, None);

        assert_eq!(ppu.oam_addr, 0, "$2003 cannot escape the sprite-fetch OAMADDR pin");
    }

    #[test]
    fn oamdata_write_during_sprite_fetch_cannot_modify_primary_oam() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.dot = 280;
        ppu.oam_addr = 0;
        ppu.oam[0] = 0x42;

        ppu.cpu_write_register(4, 0x99, None);

        assert_eq!(ppu.oam[0], 0x42,
            "primary OAM is not writable during the sprite-fetch interval");
        assert_eq!(ppu.oam_addr, 0,
            "sprite fetch keeps OAMADDR pinned to zero");
    }

    #[test]
    fn oam_dma_write_reaches_primary_oam_during_renderer_owned_phases() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.dot = 280;
        ppu.oam_addr = 0xFE;

        ppu.dma_write_oam_byte(0xA1);
        ppu.dma_write_oam_byte(0xB2);

        assert_eq!(ppu.oam[0xFE], 0xA1);
        assert_eq!(ppu.oam[0xFF], 0xB2);
        assert_eq!(ppu.oam_addr, 0, "DMA increments OAMADDR with 8-bit wraparound");
    }

    #[test]
    fn oamdata_write_remains_available_outside_rendering() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 20;
        ppu.dot = 321; // Sprite fetch has ended; primary OAM is available again.
        ppu.oam_addr = 0x20;

        ppu.cpu_write_register(4, 0x5A, None);

        assert_eq!(ppu.oam[0x20], 0x5A);
        assert_eq!(ppu.oam_addr, 0x21);
    }

    #[test]
    fn ppudata_increment_by_32_follows_control_register() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0x04, None);
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        ppu.cpu_write_register(7, 0xA7, None);
        assert_eq!(ppu.v & 0x3FFF, 0x2020);
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        assert_eq!(ppu.cpu_read_register(7, None), 0);
        assert_eq!(ppu.cpu_read_register(7, None), 0xA7);
        assert_eq!(ppu.v & 0x3FFF, 0x2040);
    }

    #[test]
    fn frame_renderer_latches_start_scroll_before_live_address_advances() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.t = 0x7BE0 | 0x041F;
        ppu.fine_x = 5;
        // Reach pre-render dot 304, where horizontal and vertical scroll have transferred.
        ppu.tick(304);
        assert!(ppu.frame_scroll_valid);
        assert_eq!(ppu.frame_scroll_v, 0x7FFF);
        assert_eq!(ppu.frame_fine_x, 5);

        // Later scroll changes must not move a frame snapshot back to end-of-frame v.
        ppu.v = 0x0123;
        ppu.fine_x = 1;
        ppu.render_background(None);
        assert_eq!(ppu.frame_scroll_v, 0x7FFF);
        assert_eq!(ppu.frame_fine_x, 5);
    }

    #[test]
    fn frame_snapshot_reads_pixels_from_latched_nametable_scroll() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[6] = 0x08; // Four-screen nametables keep nametable 0 and 1 independent.
        let mut cartridge = Cartridge::parse(&image).unwrap(); // CHR-RAM
        for row in 0..8u16 {
            cartridge.ppu_write(16 + row, 0xFF);
            cartridge.ppu_write(16 + row + 8, 0x00);
        }

        let mut ppu = Ppu::new();
        ppu.mask = 0x0A; // Background enabled, including the leftmost eight pixels.
        ppu.nametables[0x400] = 1; // Nametable 1 points at opaque tile 1.
        ppu.palette[1] = 0x21;
        ppu.frame_scroll_v = 0x0400; // The frame began in horizontal nametable 1.
        ppu.frame_fine_x = 0;
        ppu.frame_scroll_valid = true;
        ppu.v = 0; // Live v later advanced into nametable 0; it must not override the latch.

        ppu.render_background(Some(&cartridge));
        assert_eq!(ppu.framebuffer[0], 0x21);
    }

    #[test]
    fn rendering_pipeline_increments_coarse_x_and_wraps_nametable() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.v = 0x001F;
        ppu.tick(8);
        assert_eq!(ppu.v & 0x041F, 0x0400, "coarse X wraps and toggles horizontal nametable bit");
    }


    #[test]
    fn mapper_a12_events_follow_pattern_fetch_slots_and_use_monotonic_dot_timestamps() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.ctrl = 0x10; // Background pattern table at $1000.
        ppu.mask = 0x08; // Background rendering enabled.
        ppu.tick(10);
        let events = ppu.take_mapper_bus_events();
        assert_eq!(events, vec![(0, 0), (0x1000, 4), (0x0000, 9)]);
        ppu.tick(4);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x1000, 12)]);
    }

    #[test]
    fn mmc3_sprite_pattern_a12_rises_on_dot_260() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.ctrl = 0x08; // Sprite pattern table at $1000.
        ppu.mask = 0x08;
        ppu.tick_with_cartridge(260, None);

        let events = ppu.take_mapper_bus_events();
        assert!(events.contains(&(0x1000, 260)),
            "the first sprite pattern address must be visible to MMC3 on dot 260");
        assert!(!events.contains(&(0x1000, 261)),
            "the A12 rising edge must not be delayed to the data-read dot");
    }

    #[test]
    fn ppu_generated_a12_edges_obey_the_mmc3_ten_dot_filter() {
        let mut image = vec![0; 16 + 2 * 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 2;
        image[6] = 0x40; // MMC3 / mapper 4.
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.cpu_write(0xC000, 0); // IRQ latch = 0.
        cartridge.cpu_write(0xC001, 0); // Reload on the next qualified edge.
        cartridge.cpu_write(0xE001, 0); // Enable IRQs.

        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.ctrl = 0x10; // Background pattern table at $1000.
        ppu.mask = 0x08;
        ppu.tick_with_cartridge(5, Some(&cartridge));
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        assert!(!cartridge.irq_pending(), "the initial high transition has not had ten low PPU dots");

        // Drop A12 at dot 6, then raise it at dot 13: seven low dots.
        ppu.mask = 0;
        ppu.tick_with_cartridge(7, Some(&cartridge));
        ppu.mask = 0x08;
        ppu.tick_with_cartridge(1, Some(&cartridge));
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        assert!(!cartridge.irq_pending(), "the PPU-generated seven-dot low interval must be rejected");

        // The next low transition is dot 14. Keep rendering disabled through dot 21,
        // then the pattern fetch at dot 24 arrives after ten low dots.
        ppu.mask = 0;
        ppu.tick_with_cartridge(10, Some(&cartridge));
        ppu.mask = 0x08;
        ppu.tick_with_cartridge(1, Some(&cartridge));
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        assert!(cartridge.irq_pending(), "the PPU-generated ten-dot low interval must clock MMC3 IRQ");
    }

    #[test]
    fn cpu_ppuaddr_writes_publish_mmc3_a12_edges() {
        let mut image = vec![0; 16 + 2 * 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 2;
        image[6] = 0x40; // MMC3 / mapper 4.
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.cpu_write(0xC000, 0); // IRQ latch = 0.
        cartridge.cpu_write(0xC001, 0); // Reload on the next qualified edge.
        cartridge.cpu_write(0xE001, 0); // Enable IRQs.

        let mut ppu = Ppu::new();

        // A completed $2006 write drives A12 high, even without a $2007 access.
        ppu.cpu_write_register(6, 0x10, None);
        ppu.cpu_write_register(6, 0x00, None);
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        assert!(!cartridge.irq_pending(), "the first high transition has no qualified low interval");

        // Drive A12 low for ten PPU dots, then raise it through $2006 again.
        ppu.cpu_write_register(6, 0x00, None);
        ppu.cpu_write_register(6, 0x00, None);
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        ppu.tick(10);
        ppu.cpu_write_register(6, 0x10, None);
        ppu.cpu_write_register(6, 0x00, None);
        for (address, cycle) in ppu.take_mapper_bus_events() {
            cartridge.observe_ppu_address(address, cycle);
        }
        assert!(cartridge.irq_pending(), "a ten-dot A12-low interval created by $2006 writes must clock MMC3");
    }

    #[test]
    fn mapper_a12_uses_the_actual_pattern_table_address() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x08;
        ppu.ctrl = 0;
        ppu.nametables[0] = 0x80;
        ppu.tick(5);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 0)], "initial low baseline is published once; tile $80 must not raise A12");
        ppu.dot = 8;
        ppu.ppu_cycle = 8;
        ppu.nametables[1] = 0;
        ppu.v = 1;
        ppu.tick(1);
        assert!(ppu.take_mapper_bus_events().is_empty());
    }

    #[test]
    fn mapper_a12_is_forced_low_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.ctrl = 0x10;
        ppu.mask = 0x08;
        ppu.tick(5);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 0), (0x1000, 4)]);

        ppu.mask = 0;
        ppu.tick(1);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x0000, 6)]);
    }

    #[test]
    fn rendering_pipeline_fetches_next_tiles_at_dots_328_and_336() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.v = 0x0000;
        ppu.scanline = 0;
        ppu.dot = 327;
        ppu.tick(1);
        assert_eq!(ppu.v & 0x001F, 1);
        ppu.dot = 335;
        ppu.v = 0x0001;
        ppu.tick(1);
        assert_eq!(ppu.v & 0x001F, 2);
    }

    #[test]
    fn sprite_overflow_is_recomputed_instead_of_sticking_between_snapshots() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x10;
        for sprite in 0..9usize {
            ppu.oam[sprite * 4] = 0;
        }
        ppu.render_frame(None);
        assert_ne!(ppu.status & 0x20, 0);
        for sprite in 0..64usize {
            ppu.oam[sprite * 4] = 239; // starts below visible scanlines
        }
        ppu.render_frame(None);
        assert_eq!(ppu.status & 0x20, 0);
    }

    #[test]
    fn rendering_pipeline_increments_y_at_dot_256() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.v = 0x7000 | (4 << 5);
        ppu.scanline = 0;
        ppu.dot = 255;
        ppu.tick(1);
        assert_eq!(ppu.v & 0x7000, 0);
        assert_eq!((ppu.v >> 5) & 0x1F, 5);
    }

    #[test]
    fn rendering_pipeline_copies_horizontal_and_prerender_vertical_scroll() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.t = 0x7BE0 | 0x041F;
        ppu.v = 0;
        ppu.scanline = 0;
        ppu.dot = 256;
        ppu.tick(1);
        assert_eq!(ppu.v & 0x041F, ppu.t & 0x041F);

        ppu.v = 0;
        ppu.scanline = 261;
        ppu.dot = 279;
        ppu.tick(1);
        assert_eq!(ppu.v & 0x7BE0, ppu.t & 0x7BE0);
    }

    #[test]
    fn palette_mirrors_universal_background_entries() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(6, 0x3F, None);
        ppu.cpu_write_register(6, 0x10, None);
        ppu.cpu_write_register(7, 0x2A, None);
        ppu.cpu_write_register(6, 0x3F, None);
        ppu.cpu_write_register(6, 0x00, None);
        assert_eq!(ppu.cpu_read_register(7, None), 0x2A);
    }

    #[test]
    fn palette_mirroring_covers_all_universal_background_aliases() {
        let mut ppu = Ppu::new();
        for (alias, base) in [(0x3F10, 0x3F00), (0x3F14, 0x3F04), (0x3F18, 0x3F08), (0x3F1C, 0x3F0C)] {
            ppu.mem_write(alias, 0x2A, None);
            assert_eq!(ppu.mem_read(base, None), 0x2A, "alias {alias:#06X} must target {base:#06X}");
            ppu.mem_write(base, 0x15, None);
            assert_eq!(ppu.mem_read(alias, None), 0x15, "base {base:#06X} must be visible at {alias:#06X}");
        }
    }

    #[test]
    fn nametable_mirroring_maps_each_board_layout() {
        // The four logical nametables map to physical CIRAM/extra RAM tables.
        let horizontal = [0x000, 0x000, 0x400, 0x400];
        let vertical = [0x000, 0x400, 0x000, 0x400];
        let four_screen = [0x000, 0x400, 0x800, 0xC00];

        for table in 0..4u16 {
            let address = 0x2000 + table * 0x400 + 0x23;
            assert_eq!(
                Ppu::nametable_index(address, Mirroring::Horizontal),
                horizontal[table as usize] + 0x23
            );
            assert_eq!(
                Ppu::nametable_index(address, Mirroring::Vertical),
                vertical[table as usize] + 0x23
            );
            assert_eq!(
                Ppu::nametable_index(address, Mirroring::FourScreen),
                four_screen[table as usize] + 0x23
            );
        }
        // $3000-$3EFF mirrors $2000-$2EFF regardless of board mirroring.
        assert_eq!(
            Ppu::nametable_index(0x3000 + 0x123, Mirroring::Vertical),
            Ppu::nametable_index(0x2000 + 0x123, Mirroring::Vertical)
        );
    }

    #[test]
    fn vblank_requests_nmi_when_enabled() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0x80, None);
        ppu.tick(243 * 341 + 1);
        assert!(ppu.take_nmi_request());
        assert!(!ppu.take_nmi_request());
    }

    #[test]
    fn enabling_nmi_during_vblank_requests_interrupt() {
        let mut ppu = Ppu::new();
        ppu.tick(243 * 341 + 1);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request());
    }

    #[test]
    fn nmi_is_edge_triggered_and_control_toggles_create_only_new_edges() {
        let mut ppu = Ppu::new();
        ppu.tick(243 * 341 + 1);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request());
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.take_nmi_request(), "writing an already-high NMI line must not retrigger it");
        ppu.cpu_write_register(0, 0x00, None);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request(), "re-enabling NMI during vblank creates a new rising edge");
        let _ = ppu.cpu_read_register(2, None);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.take_nmi_request(), "cleared vblank keeps the NMI line low");
    }

    #[test]
    fn background_renderer_decodes_pattern_bits_and_palette() {
        let mut ppu = Ppu::new();
        // Use CHR-RAM so the test can construct a tiny tile.
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        // Build known video memory directly; register-latch behavior is tested separately.
        ppu.mask = 0x0A;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F00, 0x0F, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x21, Some(&mut cartridge));
        ppu.mem_write(0x2000, 0x00, Some(&mut cartridge));
        ppu.render_background(Some(&cartridge));
        assert_eq!(ppu.framebuffer()[0], 0x21);
        assert_eq!(ppu.framebuffer()[1], 0x0F);
        assert_eq!(ppu.framebuffer().len(), 256 * 240);
    }

    #[test]
    fn background_left_edge_mask_hides_only_the_first_eight_pixels() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.mask = 0x08; // Background on, background's leftmost eight pixels hidden.
        ppu.mem_write(0x0000, 0xFF, Some(&mut cartridge));
        ppu.mem_write(0x3F00, 0x0F, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x21, Some(&mut cartridge));
        ppu.render_background(Some(&cartridge));
        assert_eq!(ppu.framebuffer()[0], 0x0F);
        assert_eq!(ppu.framebuffer()[7], 0x0F);
        assert_eq!(ppu.framebuffer()[8], 0x21);
        assert!(ppu.background_opaque[8]);
        assert!(!ppu.background_opaque[0]);
    }

    #[test]
    fn grayscale_mask_restricts_background_and_sprite_palette_indices() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.mask = 0x1F; // Background, sprites, both left columns and grayscale.
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x2B, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x17, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 16]);
        ppu.render_frame(Some(&cartridge));
        assert_eq!(ppu.framebuffer()[256 + 16], 0x10);
        assert_eq!(ppu.framebuffer()[0], 0x20);
    }

    #[test]
    fn scanline_renderer_uses_scroll_latched_at_line_start() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A; // Background on, leftmost eight pixels visible.
        ppu.v = 0x1000; // Fine Y = 1 at the start of this line.
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x21, Some(&mut cartridge));

        ppu.tick_with_cartridge(256, Some(&cartridge));

        assert_eq!(ppu.framebuffer()[0], 0x21);
        assert!(ppu.background_opaque[0]);
        assert_eq!(ppu.line_scroll_v & 0x7000, 0x1000);
    }

    #[test]
    fn mid_scanline_fine_x_write_only_affects_pixels_not_yet_emitted() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        // Every tile row has an opaque first plane, so fine-X is visible in
        // the transition from the first tile to the second tile.
        cartridge.ppu_write(0, 0x80);
        cartridge.ppu_write(16, 0xFF);
        ppu.palette[1] = 0x21;
        ppu.palette[0] = 0x0F;

        ppu.tick_with_cartridge(4, Some(&cartridge));
        let emitted = ppu.framebuffer()[0..4].to_vec();
        ppu.cpu_write_register(5, 7, Some(&mut cartridge));
        ppu.tick_with_cartridge(4, Some(&cartridge));

        assert_eq!(&ppu.framebuffer()[0..4], emitted.as_slice(),
            "a scroll write must not repaint pixels already emitted");
        assert_eq!(ppu.line_scroll_start_x, 4,
            "the new fine-X origin starts at the current beam");
    }

    #[test]
    fn background_pixels_keep_the_palette_seen_at_their_beam_dot() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        ppu.mem_write(0x0000, 0xFF, Some(&mut cartridge));
        ppu.palette[1] = 0x21;

        ppu.tick_with_cartridge(4, Some(&cartridge));
        ppu.palette[1] = 0x22;
        ppu.tick_with_cartridge(252, Some(&cartridge));

        assert!(ppu.framebuffer()[0..4].iter().all(|&pixel| pixel == 0x21));
        assert_eq!(ppu.framebuffer()[4], 0x22);
    }

    #[test]
    fn sprite_pixels_keep_the_palette_seen_at_each_beam_dot() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(16, 0xFF); // Sprite tile 1: opaque first row.
        let mut ppu = Ppu::new();
        ppu.scanline = 1;
        ppu.dot = 0;
        ppu.mask = 0x14; // Sprites enabled, including the leftmost eight pixels.
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 0]);
        ppu.palette[0x11] = 0x21;

        ppu.tick_with_cartridge(4, Some(&cartridge));
        ppu.palette[0x11] = 0x22;
        ppu.tick_with_cartridge(4, Some(&cartridge));

        assert_eq!(&ppu.framebuffer()[256..260], &[0x21; 4]);
        assert_eq!(&ppu.framebuffer()[260..264], &[0x22; 4]);
    }

    #[test]
    fn first_opaque_sprite_keeps_priority_even_when_behind_background() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(0, 0xFF); // Opaque background tile 0.
        cartridge.ppu_write(1, 0xFF); // Row used at visible scanline one.
        cartridge.ppu_write(16, 0xFF); // Sprite tile 1.
        cartridge.ppu_write(17, 0xFF);
        cartridge.ppu_write(32, 0xFF); // Sprite tile 2.
        let mut ppu = Ppu::new();
        ppu.scanline = 1;
        ppu.dot = 0;
        ppu.mask = 0x1E; // Background/sprites and both left-edge enables.
        ppu.oam[0..8].copy_from_slice(&[0, 1, 0x20, 0, 0, 2, 0, 0]);
        ppu.palette[1] = 0x09; // Visible background color.
        ppu.palette[0x11] = 0x21;
        ppu.palette[0x12] = 0x22;

        ppu.tick_with_cartridge(1, Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256], 0x09, "sprite 1 must not show through the higher-priority sprite 0");
    }

    #[test]
    fn sprite_overflow_models_diagonal_oam_byte_scan() {
        let mut ppu = Ppu::new();
        // First eight sprites overlap target scanline 10 (OAM Y=9).
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 9;
        }
        // Sprite 8 misses. The buggy n/m walk then reads sprite 9's tile byte
        // as a Y coordinate, producing a false-positive overflow flag.
        ppu.oam[8 * 4] = 200;
        ppu.oam[9 * 4 + 1] = 9;
        ppu.update_sprite_overflow(9);
        assert_ne!(ppu.status & 0x20, 0,
            "the 2C02 diagonal scan can raise overflow from a non-Y OAM byte");
    }

    #[test]
    fn sprite_y_ff_counts_for_overflow_on_the_first_visible_scanline() {
        let mut ppu = Ppu::new();
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 0;
        }
        ppu.oam[8 * 4] = 0xFF;
        ppu.update_sprite_overflow(0);
        assert_ne!(
            ppu.status & 0x20,
            0,
            "wrapped OAM Y=$FF must be evaluated on scanline zero/one like sprite rendering"
        );
    }

    #[test]
    fn sprite_overflow_stays_clear_with_eight_or_fewer_matching_sprites() {
        let mut ppu = Ppu::new();
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 9;
        }
        ppu.oam[8 * 4] = 200;
        ppu.oam[9 * 4 + 1] = 200;
        ppu.update_sprite_overflow(9);
        assert_eq!(ppu.status & 0x20, 0);
    }

    #[test]
    fn sprite_zero_hit_tracks_the_emitted_background_pixel_dot_by_dot() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        // Background tile 0 and sprite tile 1 are opaque on their first row.
        cartridge.ppu_write(0, 0xFF);
        cartridge.ppu_write(8, 0x00);
        cartridge.ppu_write(16, 0xFF);
        cartridge.ppu_write(24, 0x00);

        let mut ppu = Ppu::new();
        ppu.scanline = 1;
        ppu.dot = 0;
        ppu.mask = 0x1E; // Background, sprites, and both left-edge enables.
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 8]); // Sprite zero begins at (8, 1).

        ppu.tick_with_cartridge(8, Some(&cartridge));
        assert_eq!(ppu.status & 0x40, 0, "hit must not be raised before sprite/background overlap");
        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0, "hit must be visible on the overlap dot");
    }

    #[test]
    fn fine_x_scroll_write_affects_only_pixels_not_yet_emitted() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        ppu.mem_write(0x0000, 0xC0, Some(&mut cartridge));
        ppu.palette[1] = 0x21;

        ppu.tick_with_cartridge(1, Some(&cartridge));
        ppu.fine_x = 1;
        ppu.tick_with_cartridge(255, Some(&cartridge));

        assert_eq!(ppu.framebuffer()[0], 0x21, "the first pixel keeps the old fine-X alignment");
        assert!(!ppu.background_opaque[1], "later pixels use the updated fine-X alignment");
    }

    #[test]
    fn scanline_renderer_tracks_vertical_scroll_instead_of_reusing_one_tile_row() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge)); // Row 0: pixel at x=0.
        ppu.mem_write(0x0001, 0x40, Some(&mut cartridge)); // Row 1: pixel at x=1.
        ppu.mem_write(0x3F01, 0x21, Some(&mut cartridge));

        ppu.tick_with_cartridge(256, Some(&cartridge));
        assert_eq!(ppu.framebuffer()[0], 0x21);
        ppu.tick_with_cartridge(85, Some(&cartridge)); // Enter visible scanline 1.
        ppu.tick_with_cartridge(256, Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256], 0x00, "row 1 must not reuse row 0's pattern");
        assert_eq!(ppu.framebuffer()[257], 0x21, "row 1 must use the incremented fine-Y address");
    }

    #[test]
    fn sprite_zero_hit_becomes_visible_during_scanline_not_only_at_frame_end() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.mask = 0x1E;
        ppu.scanline = 1;
        ppu.dot = 0;
        ppu.frame_scroll_valid = true;
        ppu.frame_scroll_v = 0;
        ppu.frame_fine_x = 0;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 0]);
        assert_eq!(ppu.status & 0x40, 0);
        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0, "hit must become visible at the overlapping pixel");
        ppu.tick_with_cartridge(255, Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0, "hit remains latched until software clears it");
    }

    #[test]
    fn sprite_renderer_composites_sprite_pixel_and_sets_zero_hit() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        // OAM Y stores the top row minus one; Y=0 starts at visible scanline one.
        ppu.mask = 0x1E;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x22, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x30, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 0]);
        ppu.mem_write(0x2000, 0x00, Some(&mut cartridge));
        ppu.render_frame(Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0);
        assert_eq!(ppu.framebuffer()[256], 0x30);
    }

    #[test]
    fn sprite_zero_hit_is_raised_at_the_overlapping_beam_pixel() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        ppu.mask = 0x1E; // Background/sprites and both left-edge pixels enabled.
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge)); // BG tile 0, pixel x=0.
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge)); // Same pixel on the next tile row.
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge)); // Sprite tile 1, pixel x=0.
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 0]); // Sprite 0 begins at screen (0, 1).

        // Scanline zero is sprite-free; OAM Y=0 starts on scanline one.
        ppu.scanline = 1;
        ppu.dot = 0;
        assert_eq!(ppu.position(), (1, 0));
        assert_eq!(ppu.status & 0x40, 0);
        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0, "sprite-zero hit should occur at dot 1 for x=0");
    }

    #[test]
    fn sprite_zero_hit_requires_visible_background_and_never_occurs_at_x_255() {
        // Sprite 0 hit is a background/sprite opaque-pixel overlap, not merely
        // a sprite pixel being drawn. Keep the test fixture local to our PPU.
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        let mut background_disabled = Ppu::new();
        background_disabled.mask = 0x14; // Sprites enabled, background disabled.
        background_disabled.mem_write(0x0000, 0x80, Some(&mut cartridge));
        background_disabled.mem_write(0x0001, 0x80, Some(&mut cartridge));
        background_disabled.mem_write(0x0010, 0x80, Some(&mut cartridge));
        background_disabled.mem_write(0x0011, 0x80, Some(&mut cartridge));
        background_disabled.oam[0..4].copy_from_slice(&[0, 1, 0, 0]);
        background_disabled.render_frame(Some(&cartridge));
        assert_eq!(background_disabled.status & 0x40, 0);

        let mut rightmost_pixel = Ppu::new();
        rightmost_pixel.mask = 0x1E;
        rightmost_pixel.mem_write(0x0000, 0x01, Some(&mut cartridge));
        rightmost_pixel.mem_write(0x0001, 0x01, Some(&mut cartridge));
        rightmost_pixel.mem_write(0x0010, 0x01, Some(&mut cartridge));
        rightmost_pixel.mem_write(0x0011, 0x01, Some(&mut cartridge));
        rightmost_pixel.mem_write(0x3F01, 0x22, Some(&mut cartridge));
        rightmost_pixel.mem_write(0x3F11, 0x30, Some(&mut cartridge));
        // OAM X=248 puts the pattern's rightmost set bit at screen x=255.
        rightmost_pixel.oam[0..4].copy_from_slice(&[0, 1, 0, 248]);
        rightmost_pixel.render_frame(Some(&cartridge));
        assert_eq!(rightmost_pixel.status & 0x40, 0);
    }

    #[test]
    fn sprite_8x16_mode_uses_tile_bit_for_pattern_table_and_next_tile_for_lower_half() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        ppu.ctrl = 0x20; // 8x16 sprites: tile bit 0 selects the pattern table.
        ppu.mask = 0x14;
        // Tile 3 selects table $1000 and its even partner tile 2 for the upper half.
        ppu.mem_write(0x1020, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x1030, 0x80, Some(&mut cartridge)); // Lower half uses the next tile.
        ppu.mem_write(0x3F11, 0x2A, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 3, 0, 16]);

        ppu.render_frame(Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256 + 16], 0x2A);
        assert_eq!(ppu.framebuffer()[16 + 9 * 256], 0x2A);
    }

    #[test]
    fn sprite_horizontal_flip_reverses_pattern_bits() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        ppu.mask = 0x14;
        ppu.mem_write(0x0010, 0x01, Some(&mut cartridge)); // Only the source rightmost pixel is opaque.
        ppu.mem_write(0x3F00, 0x0F, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x2C, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0x40, 16]);

        ppu.render_frame(Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256 + 16], 0x2C, "horizontal flip moves the source rightmost pixel to the left");
        assert_eq!(ppu.framebuffer()[256 + 23], 0x0F, "the opposite output edge remains transparent");
    }

    #[test]
    fn sprite_vertical_flip_reads_the_opposite_pattern_row() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        ppu.mask = 0x14;
        ppu.mem_write(0x3F00, 0x0F, Some(&mut cartridge));
        // Only row 7 has an opaque leftmost pixel; vertical flip moves it to output row 0.
        ppu.mem_write(0x0017, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x2B, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0x80, 16]);

        ppu.render_frame(Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256 + 16], 0x2B);
        assert_eq!(ppu.framebuffer()[16 + 2 * 256], 0x0F);
    }

    #[test]
    fn background_left_clip_does_not_hide_sprites_when_sprite_left_clip_is_enabled() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        // Background is enabled but clipped on the left; sprites are enabled and visible there.
        ppu.mask = 0x1C;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F00, 0x0F, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x21, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x30, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0, 0]);

        ppu.render_frame(Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256], 0x30, "sprite pixel must remain visible in the leftmost eight pixels");
        assert_eq!(ppu.framebuffer()[257], 0x0F, "transparent sprite pixels show the clipped background color");
        assert_eq!(ppu.status & 0x40, 0, "sprite-zero hit is suppressed where the background is clipped");
    }

    #[test]
    fn sprite_priority_preserves_lower_oam_index() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();

        // Two opaque sprites overlap at (0, 1), with distinct sprite palettes.
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x0020, 0x80, Some(&mut cartridge));
        ppu.palette[0x11] = 0x30;
        ppu.palette[0x15] = 0x27;
        ppu.mask = 0x14; // Show sprites and the leftmost eight sprite pixels.
        ppu.oam[0..8].copy_from_slice(&[0, 1, 0, 16, 0, 2, 1, 16]);
        assert_eq!(cartridge.ppu_read(0x10), Some(0x80));
        assert_eq!(ppu.palette[0x11], 0x30);

        ppu.render_frame(Some(&cartridge));

        assert_eq!(ppu.framebuffer()[256 + 16], 0x30);
    }

    #[test]
    fn oam_y_values_ef_through_fe_remain_below_the_visible_frame() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x14;
        ppu.palette[0x11] = 0x30;
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0x80; // Tile zero, row zero, leftmost pixel opaque.
        let cart = Cartridge::parse(&image).unwrap();

        for oam_y in 0xEF..=0xFE {
            ppu.framebuffer.fill(0);
            ppu.oam[0] = oam_y;
            ppu.oam[1] = 0;
            ppu.oam[2] = 0;
            ppu.oam[3] = 0;
            ppu.render_sprite_pixel(0, 0, Some(&cart));
            assert_ne!(
                ppu.framebuffer[0], 0x30,
                "OAM Y={oam_y:#04X} must remain below the visible frame"
            );
        }
    }

    #[test]
    fn sprite_overflow_is_not_evaluated_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0;
        for sprite in 0..9usize {
            ppu.oam[sprite * 4] = 0; // All nine sprites cover scanline one.
        }
        ppu.tick(256);
        assert_eq!(ppu.status & 0x20, 0);
    }

    #[test]
    fn ninth_sprite_on_scanline_sets_overflow_flag() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x10;
        for sprite in 0..9usize {
            ppu.oam[sprite * 4] = 0; // Every sprite starts at scanline one.
        }
        ppu.render_frame(None);
        assert_ne!(ppu.status & 0x20, 0);
    }

    #[test]
    fn sprite_behind_background_does_not_replace_opaque_background() {
        let mut ppu = Ppu::new();
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        ppu.mask = 0x1E;
        ppu.mem_write(0x0000, 0x80, Some(&mut cartridge)); // Background tile zero.
        ppu.mem_write(0x0001, 0x80, Some(&mut cartridge)); // Row rendered at scanline one.
        ppu.mem_write(0x0010, 0x80, Some(&mut cartridge)); // Sprite tile one.
        ppu.mem_write(0x0011, 0x80, Some(&mut cartridge));
        ppu.mem_write(0x3F01, 0x22, Some(&mut cartridge));
        ppu.mem_write(0x3F11, 0x30, Some(&mut cartridge));
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0x20, 16]);
        ppu.render_frame(Some(&cartridge));
        assert_eq!(ppu.framebuffer()[256 + 16], 0x22);
    }

    #[test]
    fn odd_ntsc_frame_skips_pre_render_dot_when_rendering_is_enabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 338;
        ppu.odd_frame = true;
        ppu.mask = 0x08;
        ppu.tick(2);
        assert_eq!(ppu.scanline, 0);
        assert_eq!(ppu.dot, 0);
        assert!(!ppu.odd_frame);
    }

    #[test]
    fn even_frame_does_not_skip_pre_render_dot() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 339;
        ppu.odd_frame = false;
        ppu.mask = 0x08;
        ppu.tick(1);
        assert_eq!(ppu.scanline, 261);
        assert_eq!(ppu.dot, 340);
    }

    #[test]
    fn tick_reports_each_scanline_boundary_even_across_frame_wrap() {
        let mut ppu = Ppu::new();
        ppu.scanline = 260;
        ppu.dot = 330;
        assert_eq!(ppu.tick(341 * 3), 3);
        assert_eq!(ppu.position(), (1, 330));
    }

    #[test]
    fn odd_frame_skip_counts_as_a_scanline_boundary() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 338;
        ppu.odd_frame = true;
        ppu.mask = 0x08;
        assert_eq!(ppu.tick(2), 1);
        assert_eq!(ppu.position(), (0, 0));
    }


    
    #[test]
    fn vblank_status_read_on_pre_vblank_dot_suppresses_flag_and_nmi() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.cpu_write_register(0, 0x80, None);
        let _ = ppu.cpu_read_register(2, None);
        ppu.tick(1);
        assert_eq!(ppu.status & 0x80, 0, "reading status at scanline 241 dot 0 suppresses vblank");
        assert!(!ppu.take_nmi_request(), "suppressed vblank must not raise NMI");
    }

    #[test]
    fn vblank_status_read_on_prerender_clear_dot_returns_the_preclear_flag() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 0;
        ppu.status |= 0x80;

        ppu.tick(1);
        assert_eq!(ppu.position(), (261, 1));
        assert_eq!(ppu.status & 0x80, 0, "the internal flag clears on pre-render dot 1");
        assert!(ppu.vblank_clear_race, "the CPU read window retains the previous flag value");

        let status = ppu.cpu_read_register(2, None);
        assert_ne!(status & 0x80, 0, "a read on the clear dot sees the pre-clear value");
        assert_eq!(ppu.status & 0x80, 0, "the read leaves VBlank cleared");
        assert!(!ppu.vblank_clear_race);
    }

    #[test]
    fn vblank_status_read_on_set_dot_returns_old_flag_and_keeps_new_vblank() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.cpu_write_register(0, 0x80, None);
        ppu.tick(1);
        assert_ne!(ppu.status & 0x80, 0, "the PPU has reached its dot-1 VBlank set");
        let status = ppu.cpu_read_register(2, None);
        assert_eq!(status & 0x80, 0, "the CPU sees the pre-set value on the racing dot");
        assert_ne!(ppu.status & 0x80, 0, "the PPU's dot-1 set survives the racing read");
        assert!(!ppu.nmi_line, "NMI propagation remains delayed until dot 2");
        assert!(ppu.nmi_vblank_delay);

        ppu.tick(1);
        assert!(ppu.nmi_line, "the preserved VBlank flag raises NMI on the following dot");
        assert!(ppu.take_nmi_request());
    }

    #[test]
    fn enabling_nmi_during_vblank_raises_one_edge_immediately() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.tick(2);
        assert_ne!(ppu.status & 0x80, 0);
        assert!(!ppu.take_nmi_request(), "vblank with NMI disabled must not raise an edge");

        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request(), "enabling NMI while vblank is active creates a rising edge");
        assert!(!ppu.take_nmi_request(), "the edge is consumed exactly once");
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.take_nmi_request(), "writing the same control value must not retrigger NMI");
    }

    #[test]
    fn odd_frame_skip_decision_is_latched_at_pre_render_dot_338() {
        let mut enabled_at_338 = Ppu::new();
        enabled_at_338.odd_frame = true;
        enabled_at_338.mask = 0x08;
        enabled_at_338.tick(338);
        assert_eq!(enabled_at_338.position(), (261, 338));
        enabled_at_338.tick(1);
        assert_eq!(enabled_at_338.position(), (261, 339));
        enabled_at_338.tick(1);
        assert_eq!(enabled_at_338.position(), (0, 0),
            "a rendering enable present at dot 338 must latch the odd-frame skip");

        let mut enabled_after_338 = Ppu::new();
        enabled_after_338.odd_frame = true;
        enabled_after_338.tick(339);
        assert_eq!(enabled_after_338.position(), (261, 339));
        enabled_after_338.mask = 0x08;
        enabled_after_338.tick(1);
        assert_eq!(enabled_after_338.position(), (261, 340),
            "enabling rendering after dot 338 must not retroactively request the skip");
    }

    #[test]
    fn odd_frame_skips_one_prerender_dot_only_when_rendering_is_enabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 338;
        ppu.odd_frame = true;
        ppu.mask = 0x08;
        ppu.tick(2);
        assert_eq!(ppu.position(), (0, 0));
        assert!(!ppu.odd_frame);

        ppu.scanline = 261;
        ppu.dot = 338;
        ppu.odd_frame = true;
        ppu.mask = 0;
        ppu.tick(2);
        assert_eq!(ppu.position(), (261, 340));
        assert!(ppu.odd_frame);
    }

    #[test]
    fn rendering_disabled_odd_frame_has_no_shortened_prerender_line() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 339;
        ppu.odd_frame = true;
        ppu.mask = 0;
        ppu.tick(1);
        assert_eq!(ppu.position(), (261, 340));
        assert!(ppu.odd_frame, "frame parity changes only when the pre-render line wraps");
    }

    #[test]
    fn ppudata_increment_wraps_only_the_fifteen_bit_internal_address() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x04;
        ppu.v = 0x7FF0;
        ppu.increment_vram_address();
        assert_eq!(ppu.v, 0x0010, "increment-by-32 wraps the internal 15-bit VRAM address");
    }

#[test]
    fn nametable_indices_follow_horizontal_vertical_and_four_screen_mirroring() {
        assert_eq!(Ppu::nametable_index(0x2000, Mirroring::Vertical), 0x000);
        assert_eq!(Ppu::nametable_index(0x2400, Mirroring::Vertical), 0x400);
        assert_eq!(Ppu::nametable_index(0x2800, Mirroring::Vertical), 0x000);
        assert_eq!(Ppu::nametable_index(0x2C00, Mirroring::Vertical), 0x400);
        assert_eq!(Ppu::nametable_index(0x2000, Mirroring::Horizontal), 0x000);
        assert_eq!(Ppu::nametable_index(0x2400, Mirroring::Horizontal), 0x000);
        assert_eq!(Ppu::nametable_index(0x2800, Mirroring::Horizontal), 0x400);
        assert_eq!(Ppu::nametable_index(0x2C00, Mirroring::Horizontal), 0x400);
        assert_eq!(Ppu::nametable_index(0x2C00, Mirroring::FourScreen), 0xC00);
        assert_eq!(Ppu::nametable_index(0x3EFF, Mirroring::FourScreen), 0xEFF);
    }

    #[test]
    fn palette_mirrors_repeat_every_32_bytes_and_alias_sprite_universal_colors() {
        assert_eq!(Ppu::palette_index(0x3F00), 0);
        assert_eq!(Ppu::palette_index(0x3F20), 0);
        assert_eq!(Ppu::palette_index(0x3F30), 0);
        assert_eq!(Ppu::palette_index(0x3F10), Ppu::palette_index(0x3F00));
        assert_eq!(Ppu::palette_index(0x3F14), Ppu::palette_index(0x3F04));
        assert_eq!(Ppu::palette_index(0x3F18), Ppu::palette_index(0x3F08));
        assert_eq!(Ppu::palette_index(0x3F1C), Ppu::palette_index(0x3F0C));
    }

    #[test]
    fn oam_data_auto_increments_address() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(3, 0xFE, None);
        ppu.cpu_write_register(4, 0xAB, None);
        ppu.cpu_write_register(4, 0xCD, None);
        assert_eq!(ppu.oam()[0xFE], 0xAB);
        assert_eq!(ppu.oam()[0xFF], 0xCD);
    }

    #[test]
    fn ppudata_increment_crosses_palette_boundary_without_wrapping_internal_v_early() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(6, 0x3F, None);
        ppu.cpu_write_register(6, 0xFF, None);
        ppu.cpu_write_register(7, 0x2A, None);
        assert_eq!(ppu.v, 0x4000, "v is a 15-bit internal address; CPU memory access masks to 14 bits");
        ppu.cpu_write_register(6, 0x20, None);
        ppu.cpu_write_register(6, 0x00, None);
        ppu.cpu_write_register(7, 0x55, None);
        assert_eq!(ppu.mem_read(0x2000, None), 0x55);
    }

    #[test]
    fn status_read_on_vblank_boundary_suppresses_flag_and_nmi() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.ctrl = 0x80;

        let status = ppu.cpu_read_register(2, None);
        assert_eq!(status & 0x80, 0);
        ppu.tick(1);

        assert_eq!(ppu.position(), (241, 1));
        assert_eq!(ppu.status & 0x80, 0);
        assert!(!ppu.take_nmi_request());
        assert!(!ppu.suppress_vblank);
    }

    #[test]
    fn vblank_flag_precedes_nmi_output_by_one_ppu_dot() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.ctrl = 0x80;

        assert_eq!(ppu.position(), (241, 0));
        assert_eq!(ppu.status & 0x80, 0, "VBlank has not started yet");

        ppu.tick(1);
        assert_eq!(ppu.position(), (241, 1));
        assert_ne!(ppu.status & 0x80, 0, "VBlank flag sets at dot 1");
        assert!(!ppu.nmi_line, "NMI output has not propagated yet");

        ppu.tick(1);
        assert_eq!(ppu.position(), (241, 2));
        assert!(ppu.nmi_line, "NMI output rises one dot after the VBlank flag");
        assert!(ppu.take_nmi_request());
    }

    #[test]
    fn vblank_still_sets_flag_and_nmi_when_status_is_not_read_early() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.ctrl = 0x80;

        ppu.tick(1);
        assert_ne!(ppu.status & 0x80, 0);
        assert!(!ppu.nmi_line, "the NMI output is delayed one PPU dot after the VBlank flag");
        ppu.tick(1);
        assert!(ppu.take_nmi_request());
    }

    #[test]
    fn vblank_flag_clears_at_prerender_start_and_does_not_stick_between_frames() {
        let mut ppu = Ppu::new();
        ppu.tick(242 * 341 + 1);
        assert_eq!(ppu.position(), (241, 1));
        assert_ne!(ppu.status & 0x80, 0, "vblank starts at scanline 241 dot 1");
        // Advance from scanline 241 dot 1 to pre-render scanline 261 dot 1.
        ppu.tick(20 * 341);
        assert_eq!(ppu.position(), (261, 1));
        assert_eq!(ppu.status & 0x80, 0, "pre-render dot 1 clears vblank");
        ppu.tick(340);
        assert_eq!(ppu.position(), (0, 0));
        assert_eq!(ppu.status & 0x80, 0);
    }

    #[test]
    fn frame_scroll_latches_even_when_rendering_is_disabled_during_prerender() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 303;
        ppu.mask = 0;
        ppu.frame_scroll_valid = true;
        ppu.frame_scroll_v = 0x0412;
        ppu.frame_fine_x = 1;
        ppu.v = 0x2C35;
        ppu.fine_x = 6;

        ppu.tick(1);

        assert_eq!(ppu.frame_scroll_v, 0x2C35);
        assert_eq!(ppu.frame_fine_x, 6);
        assert!(ppu.frame_scroll_valid);
    }

    #[test]
    fn palette_ram_writes_apply_six_bit_mask_and_universal_color_aliases() {
        let mut ppu = Ppu::new();
        ppu.mem_write(0x3F10, 0xFF, None);
        assert_eq!(ppu.mem_read(0x3F00, None), 0x3F);
        assert_eq!(ppu.mem_read(0x3F10, None), 0x3F);

        ppu.mem_write(0x3F24, 0x2A, None);
        assert_eq!(ppu.mem_read(0x3F04, None), 0x2A);
        assert_eq!(ppu.mem_read(0x3F24, None), 0x2A);
    }

    #[test]
    fn palette_addresses_mirror_universal_background_entries() {
        for (address, expected) in [
            (0x3F00, 0x00),
            (0x3F10, 0x00),
            (0x3F14, 0x04),
            (0x3F18, 0x08),
            (0x3F1C, 0x0C),
            (0x3F20, 0x00),
        ] {
            assert_eq!(Ppu::palette_index(address), expected);
        }
    }

    #[test]
    fn nametable_address_range_above_3000_mirrors_the_first_three_kib() {
        for mirroring in [Mirroring::Horizontal, Mirroring::Vertical, Mirroring::OneScreenLower, Mirroring::OneScreenUpper] {
            for offset in [0x000u16, 0x123, 0x3FF] {
                assert_eq!(
                    Ppu::nametable_index(0x3000 + offset, mirroring),
                    Ppu::nametable_index(0x2000 + offset, mirroring)
                );
            }
        }
    }

    #[test]
    fn grayscale_mask_limits_palette_output_to_two_high_bits() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x01;
        assert_eq!(ppu.output_color(0x2F), 0x20);
        assert_eq!(ppu.output_color(0x3C), 0x30);
        ppu.mask = 0;
        assert_eq!(ppu.output_color(0x2F), 0x2F);
    }

    #[test]
    fn snapshot_scroll_uses_hardware_coarse_y_rollover_rules() {
        assert_eq!(Ppu::scroll_coarse_y(29, 0, 1), (0, 1));
        assert_eq!(Ppu::scroll_coarse_y(31, 0, 1), (0, 0));
        assert_eq!(Ppu::scroll_coarse_y(30, 0, 1), (31, 0));
        assert_eq!(Ppu::scroll_coarse_y(30, 0, 2), (0, 0));
        assert_eq!(Ppu::scroll_coarse_y(28, 1, 2), (0, 0));
    }

}


#[cfg(test)]
mod sprite_pattern_address_tests {
    use super::*;

    #[test]
    fn eight_by_sixteen_sprite_tile_bit_selects_pattern_table_and_pair() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites; sprite tile bit 0 selects table.
        assert_eq!(ppu.sprite_pattern_address(0x02, 0, 0), 0x0020);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0, 0), 0x1020);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0, 8), 0x1030);
        assert_eq!(ppu.sprite_pattern_address(0x02, 0, 8), 0x0030);
    }

    #[test]
    fn vertical_flip_reverses_the_entire_sixteen_pixel_sprite() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20;
        assert_eq!(ppu.sprite_pattern_address(0x03, 0x80, 0), 0x1037);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0x80, 7), 0x1030);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0x80, 8), 0x1027);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0x80, 15), 0x1020);
    }

    #[test]
    fn eight_by_eight_sprite_table_still_comes_from_control_register() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x08;
        assert_eq!(ppu.sprite_pattern_address(5, 0, 3), 0x1053);
        ppu.ctrl = 0;
        assert_eq!(ppu.sprite_pattern_address(5, 0, 3), 0x0053);
    }

    #[test]
    fn sprite_fetch_a12_uses_tile_table_bit_in_eight_by_sixteen_mode() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.ctrl = 0x20;
        ppu.mask = 0x10;
        ppu.oam[1] = 1; // Odd tile selects $1000 in 8x16 mode.
        ppu.tick(261);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 0), (0x1000, 260)]);

        ppu.oam[1] = 0;
        ppu.dot = 264; // Next sprite's fetch window starts with A12 low.
        ppu.ppu_cycle = 264;
        ppu.tick(1);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x0000, 265)]);
    }
}


#[cfg(test)]
mod sprite_overflow_regression_tests {
    use super::*;

    #[test]
    fn rendering_oam_attribute_reads_clear_unused_bits_two_through_four() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 0;
        ppu.dot = 65;
        ppu.eval_m = 2;
        ppu.eval_latch = 0xFF;

        assert_eq!(ppu.cpu_read_register(4, None) & 0x1C, 0,
            "unused bits 2-4 of an attribute byte on the rendering OAM bus read as zero");
    }

    #[test]
    fn oam_y_ff_does_not_trigger_sprite_overflow_during_cycle_evaluation() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x18;
        ppu.ctrl = 0x20;
        ppu.oam.fill(0xFF);

        ppu.tick(256);

        assert_eq!(ppu.status & 0x20, 0,
            "the hardware OAM evaluator must not count Y=$FF entries as in-range sprites");
    }

    #[test]
    fn ninth_sprite_sets_overflow_on_its_even_dot_comparison() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x18;
        for sprite in 0..9 {
            ppu.oam[sprite * 4] = 0;
        }

        ppu.tick(129); // Dot 129 only reads sprite nine's Y byte.
        assert_eq!(ppu.status & 0x20, 0,
            "overflow cannot be visible before the evaluator consumes the Y byte");
        ppu.tick(1); // Dot 130 compares the latched Y byte.
        assert_ne!(ppu.status & 0x20, 0,
            "the ninth in-range sprite raises overflow on dot 130");
    }

    #[test]
    fn diagonal_overflow_scan_can_match_a_tile_byte_as_a_y_coordinate() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x18;
        ppu.oam.fill(0x40); // All sprites are normally out of range.
        for sprite in 0..8 {
            ppu.oam[sprite * 4] = 0; // Fill the eight secondary-OAM slots.
        }
        ppu.oam[8 * 4] = 0x40; // Ninth sprite Y misses: n advances, m becomes 1.
        ppu.oam[9 * 4 + 1] = 0x00; // Diagonal scan treats this tile byte as Y=0.

        ppu.tick(132);
        assert_ne!(ppu.status & 0x20, 0,
            "the 2C02 diagonal overflow walk can mistake a tile byte for an in-range Y");
    }

    #[test]
    fn disabled_dot_one_still_latches_the_next_scanline_sprite_target() {
        let mut ppu = Ppu::new();
        ppu.scanline = 40;
        ppu.dot = 0;
        ppu.mask = 0;
        ppu.oam[0..4].copy_from_slice(&[40, 0, 0, 12]);

        ppu.tick(1);
        assert_eq!(ppu.eval_target_y, 41,
            "the evaluator target follows the beam even while rendering is disabled");

        ppu.mask = 0x10;
        ppu.tick(65); // Clear secondary OAM, read sprite zero at dot 65, compare at 66.
        assert_eq!(ppu.eval_target_y, 41);
        assert!(ppu.eval_copying,
            "enabling rendering mid-line must evaluate against the current line's successor");
    }

    #[test]
    fn ninth_in_range_sprite_sets_overflow_and_prerender_clears_it() {
        let mut ppu = Ppu::new();
        ppu.scanline = 1;
        ppu.dot = 255;
        ppu.mask = 0x18;
        for sprite in 0..9 {
            ppu.oam[sprite * 4] = 0; // Y=$00 places each 8x8 sprite on scanline 1.
        }

        ppu.tick(1);
        assert_ne!(ppu.status & 0x20, 0, "the ninth in-range sprite must set overflow");

        ppu.scanline = 261;
        ppu.dot = 0;
        ppu.tick(1);
        assert_eq!(ppu.status & 0xE0, 0, "pre-render dot 1 clears vblank, sprite-zero hit and overflow");
    }
}


#[cfg(test)]
mod sprite_pixel_regression_tests {
    use super::*;

    #[test]
    fn sprite_zero_hit_and_composited_pixel_use_the_same_sprite_sample() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        let chr = 16 + 16_384;
        image[chr] = 0b1000_0000;
        let cart = Cartridge::parse(&image).unwrap();

        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0;
        ppu.oam[1] = 0;
        ppu.oam[2] = 0;
        ppu.oam[3] = 16;
        ppu.palette[0x11] = 0x2A;
        ppu.background_opaque[272] = true;

        assert!(ppu.sprite_zero_hit_at(16, 1, Some(&cart)));
        ppu.render_sprite_pixel(16, 1, Some(&cart));
        assert_eq!(ppu.framebuffer[272], ppu.output_color(0x2A));
    }

    #[test]
    fn sprite_pixel_sampler_applies_horizontal_flip_consistently() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        let chr = 16 + 16_384;
        image[chr] = 0b1000_0000;
        let cart = Cartridge::parse(&image).unwrap();
        let ppu = Ppu::new();

        assert_eq!(ppu.sprite_pixel(0, 0, 0, 0, Some(&cart)), 1);
        assert_eq!(ppu.sprite_pixel(0, 0, 0, 7, Some(&cart)), 0);
        assert_eq!(ppu.sprite_pixel(0, 0x40, 0, 0, Some(&cart)), 0);
        assert_eq!(ppu.sprite_pixel(0, 0x40, 0, 7, Some(&cart)), 1);
    }

    #[test]
    fn sprite_pixel_sampler_flips_entire_8x16_sprite_before_selecting_tile() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        let chr = 16 + 16_384;
        image[chr + 0x1000] = 0b1000_0000; // Odd tile selects pattern table $1000.
        image[chr + 0x17] = 0b0000_0001; // Tile 0 pair's final row (tile 1, row 7).
        let cart = Cartridge::parse(&image).unwrap();
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites.
        assert_eq!(ppu.sprite_pixel(0, 0, 0, 0, Some(&cart)), 0);
        assert_eq!(ppu.sprite_pixel(0, 0x80, 0, 7, Some(&cart)), 1);
        assert_eq!(ppu.sprite_pixel(1, 0, 0, 0, Some(&cart)), 1);
    }


    #[test]
    fn sprite_overflow_is_clear_with_exactly_eight_sprites_on_target_scanline() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.oam.fill(0x80); // Out-of-range Y and data bytes for the remaining sprites.
        for sprite in 0..8 {
            ppu.oam[sprite * 4] = 0; // Y=0 covers target scanline 1.
        }

        ppu.update_sprite_overflow(0);
        assert_eq!(ppu.status & 0x20, 0);
    }

    #[test]
    fn sprite_overflow_sets_when_ninth_sprite_is_in_range() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.oam.fill(0x80);
        for sprite in 0..9 {
            ppu.oam[sprite * 4] = 0;
        }

        ppu.update_sprite_overflow(0);
        assert_ne!(ppu.status & 0x20, 0);
    }

    #[test]
    fn sprite_zero_hit_requires_an_opaque_background_pixel() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0;
        ppu.oam[1] = 0;
        ppu.oam[3] = 16;
        ppu.background_opaque[16] = false;
        assert!(!ppu.sprite_zero_hit_at(16, 0, None));
    }

    #[test]
    fn sprite_zero_hit_obeys_both_left_edge_enable_bits() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18; // Both layers enabled, but leftmost pixels are masked.
        ppu.oam[0] = 0;
        ppu.oam[1] = 0;
        ppu.oam[3] = 0;
        ppu.background_opaque[0] = true;
        assert!(!ppu.sprite_zero_hit_at(0, 0, None));
        ppu.mask |= 0x06;
        assert!(!ppu.sprite_zero_hit_at(0, 0, None), "an empty sprite pattern must not hit");
    }

    #[test]
    fn oam_y_ff_places_sprite_on_visible_scanline_zero() {
        assert_eq!(sprite_top(0xFF), 0);
        let mut ppu = Ppu::new();
        ppu.mask = 0x10;
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[3] = 12;
        ppu.palette[0x11] = 0x2A;
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0b1000_0000;
        let cart = Cartridge::parse(&image).unwrap();
        ppu.render_sprite_pixel(12, 0, Some(&cart));
        assert_eq!(ppu.framebuffer[12], ppu.output_color(0x2A));
    }

    #[test]
    fn opaque_high_priority_sprite_blocks_lower_priority_sprite_even_behind_background() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        let chr = 16 + 16_384;
        image[chr] = 0b1000_0000; // Tile 0: opaque at left edge.
        image[chr + 16] = 0b1000_0000; // Tile 1: opaque at left edge too.
        let cart = Cartridge::parse(&image).unwrap();
        let mut ppu = Ppu::new();
        ppu.mask = 0x14; // Sprites enabled.
        ppu.oam[0..4].copy_from_slice(&[0, 0, 0x20, 24]); // First sprite behind BG.
        ppu.oam[4..8].copy_from_slice(&[0, 1, 0, 24]); // Second sprite would otherwise show.
        ppu.background_opaque[24] = true;
        ppu.palette[0x15] = 0x12;
        ppu.palette[0x11] = 0x2A;
        ppu.framebuffer[24] = ppu.output_color(0x0F);
        ppu.render_sprite_pixel(24, 0, Some(&cart));
        assert_eq!(ppu.framebuffer[24], ppu.output_color(0x0F));
    }

    #[test]
    fn sprite_zero_hit_is_suppressed_at_x_255() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0;
        ppu.oam[1] = 0;
        ppu.oam[2] = 0;
        ppu.oam[3] = 248;
        ppu.background_opaque[255] = true;
        ppu.nametables[0] = 1;
        ppu.palette[1] = 1;
        assert!(!ppu.sprite_zero_hit_at(255, 0, None), "the NES never sets sprite-zero hit at x=255");
    }

    #[test]
    fn left_edge_mask_hides_background_and_marks_it_transparent_for_sprite_hit() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08; // Background enabled, leftmost eight pixels disabled.
        ppu.palette[0] = 0x2A;
        ppu.render_background_pixel(0, 0, None);
        assert_eq!(ppu.framebuffer[0], ppu.output_color(0x2A));
        assert!(!ppu.background_opaque[0]);
    }
    #[test]
    fn disabled_rendering_clears_background_opacity_for_reused_pixels() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.background_opaque[17] = true;
        ppu.mask = 0;
        ppu.render_background_pixel(17, 0, None);
        assert!(!ppu.background_opaque[17], "disabled background must not leave stale opaque pixels");
    }

}


#[cfg(test)]
mod ppu_nametable_bus_regression_tests {
    use super::*;

    fn vertical_mirroring_cartridge() -> Cartridge {
        let mut image = vec![0; 16 + 16 * 1024];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[6] = 0x01; // Vertical nametable mirroring.
        Cartridge::parse(&image).unwrap()
    }

    #[test]
    fn nametable_reads_and_writes_follow_cartridge_vertical_mirroring() {
        let mut ppu = Ppu::new();
        let mut cartridge = vertical_mirroring_cartridge();

        ppu.mem_write(0x2000, 0x5A, Some(&mut cartridge));
        assert_eq!(ppu.mem_read(0x2800, Some(&cartridge)), 0x5A);
        assert_eq!(ppu.mem_read(0x2400, Some(&cartridge)), 0);
        ppu.mem_write(0x2C00, 0xA5, Some(&mut cartridge));
        assert_eq!(ppu.mem_read(0x2400, Some(&cartridge)), 0xA5);
        assert_eq!(ppu.mem_read(0x2000, Some(&cartridge)), 0x5A);
    }

    #[test]
    fn palette_data_register_masks_written_values_and_wraps_vram_address() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(6, 0x3F, None);
        ppu.cpu_write_register(6, 0x1F, None);
        ppu.cpu_write_register(7, 0xFF, None);

        assert_eq!(ppu.mem_read(0x3F1F, None), 0x3F);
        assert_eq!(ppu.v, 0x3F20);
        assert_eq!(ppu.mem_read(0x3F00, None), 0);
    }
}


#[cfg(test)]
mod sprite_priority_regression_tests {
    use super::*;

    #[test]
    fn first_opaque_sprite_claims_pixel_even_when_hidden_behind_background() {
        let mut image = vec![0; 16 + 16 * 1024];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        // Sprite tile 0, row 0 has its leftmost pixel set.
        assert!(cartridge.ppu_write(0, 0x80));
        // Sprite tile 1 also has a visible leftmost pixel; it must not show through
        // the higher-priority sprite 0 when sprite 0 is behind opaque background.
        assert!(cartridge.ppu_write(16, 0x80));

        let mut ppu = Ppu::new();
        ppu.mask = 0x14; // Sprites enabled; show sprites in the leftmost eight pixels.
        ppu.palette[0] = 0x01;
        ppu.palette[0x11] = 0x16;
        ppu.palette[0x12] = 0x27;
        ppu.oam[0..8].copy_from_slice(&[
            0, 0, 0x20, 0, // Sprite 0: behind opaque background.
            0, 1, 0x00, 0, // Sprite 1: foreground, lower priority.
        ]);
        ppu.background_opaque[256] = true;
        ppu.framebuffer[256] = ppu.output_color(0x01);

        ppu.render_sprite_pixel(0, 1, Some(&cartridge));

        assert_eq!(ppu.framebuffer[256], ppu.output_color(0x01),
            "the lower-priority foreground sprite must not leak through sprite 0");
    }
}


#[cfg(test)]
mod cpu_data_port_regressions {
    use super::*;

    #[test]
    fn non_palette_data_reads_are_buffered_and_advance_vram() {
        let mut ppu = Ppu::new();
        ppu.mem_write(0x2000, 0xAB, None);
        ppu.mem_write(0x2001, 0xCD, None);
        ppu.v = 0x2000;

        assert_eq!(ppu.cpu_read_register(7, None), 0x00);
        assert_eq!(ppu.v, 0x2001);
        assert_eq!(ppu.cpu_read_register(7, None), 0xAB);
        assert_eq!(ppu.v, 0x2002);
        assert_eq!(ppu.cpu_read_register(7, None), 0xCD);
    }

    #[test]
    fn palette_data_reads_are_immediate_and_preserve_open_bus_high_bits() {
        let mut ppu = Ppu::new();
        ppu.mem_write(0x3F00, 0x2B, None);
        ppu.cpu_write_register(0, 0xC0, None);
        ppu.v = 0x3F00;

        assert_eq!(ppu.cpu_read_register(7, None), 0xEB);
        assert_eq!(ppu.v, 0x3F01);
    }
}

#[cfg(test)]
mod scroll_boundary_regressions {
    use super::*;

    #[test]
    fn coarse_x_wrap_toggles_horizontal_nametable_and_clears_fine_coarse_x() {
        let mut ppu = Ppu::new();
        ppu.v = 0x041F;
        ppu.increment_coarse_x();
        assert_eq!(ppu.v & 0x001F, 0);
        assert_eq!(ppu.v & 0x0400, 0, "horizontal nametable bit toggles from one to zero");
        assert_eq!(ppu.v & !0x041F, 0, "coarse-X increment must preserve unrelated scroll fields");
        ppu.increment_coarse_x();
        assert_eq!(ppu.v & 0x001F, 1);
        assert_eq!(ppu.v & 0x0400, 0);
    }

    #[test]
    fn coarse_y_rollover_distinguishes_row_29_and_attribute_row_31() {
        let mut ppu = Ppu::new();
        ppu.v = (7 << 12) | (29 << 5) | 0x0800;
        ppu.increment_y();
        assert_eq!(ppu.v & 0x7000, 0);
        assert_eq!(ppu.v & 0x03E0, 0);
        assert_eq!(ppu.v & 0x0800, 0, "row 29 wraps and toggles vertical nametable");

        ppu.v = (7 << 12) | (31 << 5);
        ppu.increment_y();
        assert_eq!(ppu.v & 0x7000, 0);
        assert_eq!(ppu.v & 0x03E0, 0, "coarse row 31 wraps without toggling nametable");
        assert_eq!(ppu.v & 0x0800, 0);
    }

    
    #[test]
    fn ppudata_increment_by_32_and_wraps_at_vram_boundary() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(0, 0x04, None); // PPUCTRL: increment by 32.
        ppu.v = 0x2100;
        ppu.cpu_write_register(7, 0x5A, None);
        assert_eq!(ppu.v, 0x2120);
        ppu.cpu_write_register(7, 0xA5, None);
        assert_eq!(ppu.v, 0x2140);

        // v is a 15-bit internal register; each memory access is masked to 14 bits.
        ppu.v = 0x3FFF;
        ppu.cpu_write_register(7, 0x77, None);
        assert_eq!(ppu.v, 0x401F, "increment-by-32 must preserve the 15-bit v-register behavior");
    }

    #[test]
    fn ppustatus_read_resets_the_two_write_latch() {
        let mut ppu = Ppu::new();
        ppu.cpu_write_register(5, 0x2D, None);
        assert!(ppu.write_latch);
        let _ = ppu.cpu_read_register(2, None);
        assert!(!ppu.write_latch, "reading PPUSTATUS resets the shared scroll/address write toggle");
        ppu.cpu_write_register(5, 0x13, None);
        assert!(ppu.write_latch, "the next scroll write must be treated as the first write");
    }
}

#[cfg(test)]
mod mapper_a12_bus_regressions {
    use super::*;

    #[test]
    fn background_pattern_fetches_emit_timestamped_a12_edges() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x10; // Background pattern table at $1000.
        ppu.mask = 0x08; // Enable background rendering.
        ppu.tick_with_cartridge(9, None);

        assert_eq!(
            ppu.take_mapper_bus_events(),
            vec![(0, 0), (0x1000, 4), (0, 9)],
            "A12 must rise on the pattern-fetch slot and fall when the next nametable slot begins"
        );
    }

    #[test]
    fn sprite_fetch_a12_edges_follow_secondary_oam_and_exact_slot_cycles() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites: tile bit zero selects CHR A12.
        ppu.mask = 0x10;
        ppu.scanline = 0;
        ppu.dot = 260;
        ppu.ppu_cycle = 260;
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        // The selected sprite was copied from primary OAM entry 37.
        ppu.sprite_line_oam[0] = [0, 0x03, 0, 0];

        ppu.dot = 261; // Slot 0 pattern fetch, phase 4.
        ppu.ppu_cycle = 261;
        ppu.update_mapper_a12_bus(None);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x1000, 261)],
            "an odd 8x16 tile must raise A12 on the sprite pattern-fetch slot");

        ppu.dot = 265; // Slot 1 begins; its dummy/name-table portion drives A12 low.
        ppu.ppu_cycle = 265;
        ppu.update_mapper_a12_bus(None);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 265)],
            "A12 must fall at the next slot's low-address fetch phase");
    }

    #[test]
    fn sprite_fetch_a12_uses_sprite_pattern_table_control_in_8x8_mode() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x18; // Background and sprite pattern tables both at $1000.
        ppu.mask = 0x18;
        ppu.scanline = 261;
        ppu.dot = 261;
        ppu.ppu_cycle = 261;
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.sprite_line_oam[0] = [0xFF, 0x00, 0x00, 0x00];

        ppu.update_mapper_a12_bus(None);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x1000, 261)],
            "8x8 sprite fetches must use PPUCTRL bit 3, independently of background bit 4");
    }

    #[test]
    fn sprite_fetch_a12_uses_the_selected_secondary_oam_slot_not_primary_index() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20;
        ppu.mask = 0x10;
        ppu.scanline = 12;
        ppu.dot = 261;
        ppu.ppu_cycle = 900;
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.sprite_line_indices[0] = 37;
        ppu.sprite_line_oam[0] = [12, 0x02, 0, 0];

        ppu.update_mapper_a12_bus(None);
        assert!(ppu.take_mapper_bus_events().is_empty(),
            "even tile 2 in secondary OAM selects the low CHR bank, regardless of primary OAM index");
    }

    #[test]
    fn disabling_rendering_emits_a_low_edge_for_mapper_irq_filters() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x10;
        ppu.mask = 0x08;
        ppu.tick_with_cartridge(5, None);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 0), (0x1000, 4)]);

        ppu.mask = 0;
        ppu.tick_with_cartridge(1, None);
        assert_eq!(
            ppu.take_mapper_bus_events(),
            vec![(0, 6)],
            "turning rendering off must release A12 low rather than leave MMC3 filters high"
        );
    }
}


#[cfg(test)]
mod sprite_pattern_address_regressions {
    use super::*;

    #[test]
    fn eight_by_sixteen_sprite_tile_bit_selects_pattern_table() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites.
        assert_eq!(ppu.sprite_pattern_address(0x02, 0, 0), 0x0020);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0, 0), 0x1020);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0, 8), 0x1030);
    }

    #[test]
    fn vertical_flip_reverses_the_full_sixteen_pixel_sprite() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20;
        let normal_top = ppu.sprite_pattern_address(0x03, 0, 0);
        let flipped_top = ppu.sprite_pattern_address(0x03, 0x80, 0);
        let normal_bottom = ppu.sprite_pattern_address(0x03, 0, 15);
        assert_eq!(flipped_top, normal_bottom);
        assert_eq!(normal_top, 0x1020);
        assert_eq!(normal_bottom, 0x1037);
        assert_eq!(ppu.sprite_pattern_address(0x03, 0x80, 15), normal_top);
    }
    #[test]
    fn enabling_nmi_during_vblank_generates_an_nmi_edge() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 2;
        ppu.status |= 0x80; // Vblank already active before NMI output is enabled.
        ppu.ctrl = 0;
        ppu.update_nmi_line();
        assert!(!ppu.nmi_pending);

        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.nmi_pending, "raising PPUCTRL bit 7 during vblank must create an NMI edge");
        assert!(ppu.take_nmi_request());
        assert!(!ppu.nmi_pending);

        // Rewriting the same enabled value must not retrigger while the line stays high.
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.nmi_pending);
    }

    #[test]
    fn disabling_nmi_output_during_vblank_drops_the_line_without_a_new_edge() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 2;
        ppu.status |= 0x80;
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request());

        ppu.cpu_write_register(0, 0x00, None);
        assert!(!ppu.nmi_line);
        assert!(!ppu.nmi_pending);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.nmi_pending, "re-enabling output while vblank remains set creates a fresh rising edge");
    }

    #[test]
    fn odd_frame_skip_only_occurs_when_rendering_is_enabled() {
        let mut rendered = Ppu::new();
        rendered.scanline = 261;
        rendered.dot = 338;
        rendered.odd_frame = true;
        rendered.mask = 0x08;
        rendered.tick(2);
        assert_eq!(rendered.position(), (0, 0));
        assert!(!rendered.odd_frame);

        let mut blanked = Ppu::new();
        blanked.scanline = 261;
        blanked.dot = 338;
        blanked.odd_frame = true;
        blanked.mask = 0;
        blanked.tick(2);
        assert_eq!(blanked.position(), (261, 340));
        assert!(blanked.odd_frame);
    }

}


#[cfg(test)]
mod palette_address_regressions {
    use super::*;

    #[test]
    fn sprite_universal_palette_entries_mirror_background_universal_entries() {
        let mut ppu = Ppu::new();
        ppu.mem_write(0x3F00, 0x09, None);
        assert_eq!(ppu.mem_read(0x3F10, None), 0x09);
        ppu.mem_write(0x3F14, 0x16, None);
        assert_eq!(ppu.mem_read(0x3F04, None), 0x16);
        ppu.mem_write(0x3F08, 0x27, None);
        assert_eq!(ppu.mem_read(0x3F18, None), 0x27);
        ppu.mem_write(0x3F0C, 0x31, None);
        assert_eq!(ppu.mem_read(0x3F1C, None), 0x31);
    }

    #[test]
    fn palette_ram_mirrors_every_thirty_two_bytes_and_masks_to_six_bits() {
        let mut ppu = Ppu::new();
        ppu.mem_write(0x3F21, 0xFF, None);
        assert_eq!(ppu.mem_read(0x3F01, None), 0x3F);
        ppu.mem_write(0x3F41, 0x12, None);
        assert_eq!(ppu.mem_read(0x3F01, None), 0x12);
        assert_eq!(ppu.mem_read(0x3F21, None), 0x12);
    }
}


#[cfg(test)]
mod sprite_y_wrap_regression_tests {
    use super::*;

    fn nrom_with_sprite_pixel() -> Cartridge {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        // Tile 0, row 0: leftmost pixel is opaque.
        image[16 + 16_384] = 0x80;
        Cartridge::parse(&image).unwrap()
    }

    #[test]
    fn oam_y_ff_places_sprite_on_scanline_zero_for_rendering() {
        let cart = nrom_with_sprite_pixel();
        let mut ppu = Ppu::new();
        ppu.mask = 0x14; // Sprites enabled, including the leftmost eight pixels.
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[2] = 0;
        ppu.oam[3] = 0;
        ppu.palette[0x11] = 0x21;

        ppu.render_sprite_pixel(0, 0, Some(&cart));

        assert_eq!(ppu.framebuffer[0], 0x21,
            "OAM Y=$FF must wrap to the top scanline instead of placing the sprite off-screen");
    }

    #[test]
    fn oam_y_ff_sprite_zero_hit_uses_the_same_wrapped_top_row() {
        let cart = nrom_with_sprite_pixel();
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E; // Background/sprites and both left-edge enables.
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[2] = 0;
        ppu.oam[3] = 0;
        ppu.background_opaque[0] = true;

        assert!(ppu.sprite_zero_hit_at(0, 0, Some(&cart)),
            "sprite-zero hit testing must use the same wrapped Y coordinate as rendering");
    }
}


#[cfg(test)]
mod sprite_composition_regressions {
    use super::*;

    fn cart_with_opaque_tile_zero() -> Cartridge {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0x80;
        Cartridge::parse(&image).unwrap()
    }

    #[test]
    fn behind_background_sprite_zero_blocks_lower_priority_sprite() {
        let cart = cart_with_opaque_tile_zero();
        let mut ppu = Ppu::new();
        ppu.mask = 0x14;
        ppu.background_opaque[0] = true;
        ppu.framebuffer[0] = 0x05;
        ppu.palette[0x11] = 0x21;
        // Sprite 0 is opaque but behind the background; sprite 1 is in front.
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0x20, 0]);
        ppu.oam[4..8].copy_from_slice(&[0xFF, 0, 0, 0]);

        ppu.render_sprite_pixel(0, 0, Some(&cart));

        assert_eq!(ppu.framebuffer[0], 0x05,
            "a hidden opaque sprite still claims the pixel and blocks lower-priority sprites");
    }

    #[test]
    fn ninth_in_range_sprite_is_not_rendered_even_if_first_eight_are_transparent() {
        let cart = cart_with_opaque_tile_zero();
        let mut ppu = Ppu::new();
        ppu.mask = 0x14;
        ppu.framebuffer[0] = 0x06;
        // Eight transparent sprites occupy the scanline before the opaque ninth.
        for sprite in 0..8 {
            ppu.oam[sprite * 4..sprite * 4 + 4].copy_from_slice(&[0xFF, 1, 0, 0]);
        }
        ppu.oam[32..36].copy_from_slice(&[0xFF, 0, 0, 0]);
        ppu.palette[0x11] = 0x21;

        ppu.render_sprite_pixel(0, 0, Some(&cart));

        assert_eq!(ppu.framebuffer[0], 0x06,
            "the scanline sprite limit counts transparent sprites too");
    }
}


#[cfg(test)]
mod sprite_8x16_top_wrap_regressions {
    use super::*;

    #[test]
    fn wrapped_y_sprite_uses_8x16_tile_selection_on_scanline_zero() {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        rom[16 + 16_384] = 0x80; // CHR tile 0 has an opaque top-left pixel.
        let cart = Cartridge::parse(&rom).unwrap();
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20;
        ppu.mask = 0x14;
        ppu.palette[0x11] = 0x2A;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 0]);

        ppu.render_sprite_pixel(0, 0, Some(&cart));
        assert_eq!(ppu.framebuffer[0], ppu.output_color(0x2A));
    }
}


#[cfg(test)]
mod beam_timed_sprite_zero_regressions {
    use super::*;

    fn opaque_test_cartridge() -> Cartridge {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        // Tile zero has opaque pixels across its first row for both background and sprite.
        rom[16 + 16_384] = 0xFF;
        Cartridge::parse(&rom).unwrap()
    }

    #[test]
    fn sprite_zero_hit_is_visible_at_the_overlap_dot_not_after_the_scanline() {
        let cartridge = opaque_test_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x1E; // Background, sprites, and both left-edge enables.
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 0]);

        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_ne!(ppu.status & 0x40, 0,
            "sprite-zero hit must become visible as soon as the first overlapping pixel is emitted");
        assert_eq!(ppu.position(), (0, 1));
    }

    #[test]
    fn sprite_zero_hit_is_never_set_on_the_last_screen_pixel() {
        let cartridge = opaque_test_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 255;
        ppu.mask = 0x1E;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 255]);

        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_eq!(ppu.status & 0x40, 0,
            "the 2C02 suppresses sprite-zero hit at screen X=255");
    }
}


#[cfg(test)]
mod sprite_priority_pipeline_regressions {
    use super::*;

    fn prepared_ppu() -> Ppu {
        let mut ppu = Ppu::new();
        ppu.mask = 0x14;
        ppu.dot = 1; // Preserve the explicitly prepared secondary-OAM line.
        ppu.sprite_line = 0;
        ppu.sprite_line_count = 2;
        ppu.sprite_line_oam[0] = [0xFF, 0, 0, 0];
        ppu.sprite_line_oam[1] = [0xFF, 1, 1, 0]; // Use sprite palette 1 for the lower slot.
        ppu.sprite_pattern_valid = [true; 8];
        ppu.sprite_x_counter = [0; 8];
        ppu.palette[0x11] = 0x12;
        ppu.palette[0x15] = 0x23;
        ppu
    }

    #[test]
    fn transparent_higher_priority_sprite_does_not_hide_lower_slot() {
        let mut ppu = prepared_ppu();
        ppu.sprite_shift_low[0] = 0;
        ppu.sprite_shift_high[0] = 0;
        ppu.sprite_shift_low[1] = 0x80;
        ppu.sprite_shift_high[1] = 0;

        ppu.render_sprite_pixel(0, 0, None);

        assert_eq!(ppu.framebuffer[0], ppu.output_color(0x23));
    }

    #[test]
    fn opaque_behind_background_sprite_blocks_lower_priority_sprite() {
        let mut ppu = prepared_ppu();
        ppu.mask |= 0x08;
        ppu.sprite_line_oam[0][2] = 0x20; // Behind background.
        ppu.sprite_shift_low[0] = 0x80;
        ppu.sprite_shift_high[0] = 0;
        ppu.sprite_shift_low[1] = 0x80;
        ppu.sprite_shift_high[1] = 0;
        ppu.background_opaque[0] = true;
        ppu.framebuffer[0] = ppu.output_color(0x2A);

        ppu.render_sprite_pixel(0, 0, None);

        assert_eq!(ppu.framebuffer[0], ppu.output_color(0x2A),
            "the first opaque sprite owns priority even when hidden behind the background");
    }

    #[test]
    fn first_opaque_oam_slot_wins_when_sprites_overlap() {
        let mut ppu = prepared_ppu();
        ppu.sprite_shift_low[0] = 0x80; // Pixel value 1, palette 0.
        ppu.sprite_shift_high[0] = 0;
        ppu.sprite_shift_low[1] = 0;
        ppu.sprite_shift_high[1] = 0x80; // Pixel value 2, palette 1.
        ppu.palette[0x12] = 0x31;

        ppu.render_sprite_pixel(0, 0, None);

        assert_eq!(ppu.framebuffer[0], ppu.output_color(0x12));
    }
}

#[cfg(test)]
mod cycle_sprite_evaluation_regressions {
    use super::*;

    fn run_evaluation_line(ppu: &mut Ppu, scanline: u16) {
        ppu.scanline = scanline;
        ppu.mask = 0x18;
        for dot in 1..=256 {
            ppu.dot = dot;
            ppu.clock_sprite_evaluator();
        }
    }

    #[test]
    fn cycle_evaluator_copies_exactly_eight_in_range_sprites_without_overflow() {
        let mut ppu = Ppu::new();
        for sprite in 0..64usize {
            let y = if sprite < 8 { 0 } else { 20 };
            ppu.oam[sprite * 4..sprite * 4 + 4]
                .copy_from_slice(&[y, sprite as u8, 20, (sprite * 3) as u8]);
        }

        run_evaluation_line(&mut ppu, 0);

        assert_eq!(ppu.sprite_line_count, 8);
        assert_eq!(ppu.sprite_line_indices, [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(ppu.sprite_line_oam[7], [0, 7, 20, 21]);
        assert_eq!(ppu.status & 0x20, 0);
    }

    #[test]
    fn diagonal_overflow_scan_can_match_a_tile_byte_after_a_y_miss() {
        let mut ppu = Ppu::new();
        for sprite in 0..64usize {
            ppu.oam[sprite * 4..sprite * 4 + 4]
                .copy_from_slice(&[20, 20, 20, 200]);
        }
        // The first eight sprites qualify. Sprite 8's Y misses; the broken
        // n/m walk then examines sprite 9's tile byte as a candidate Y.
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 0;
        }
        ppu.oam[9 * 4 + 1] = 0;

        run_evaluation_line(&mut ppu, 0);

        assert_eq!(ppu.sprite_line_count, 8);
        assert_ne!(ppu.status & 0x20, 0,
            "diagonal n/m scanning must allow a false-positive overflow from a tile byte");
    }

    #[test]
    fn diagonal_overflow_scan_does_not_flag_when_all_diagonal_bytes_miss() {
        let mut ppu = Ppu::new();
        for sprite in 0..64usize {
            ppu.oam[sprite * 4..sprite * 4 + 4]
                .copy_from_slice(&[20, 20, 20, 200]);
        }
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 0;
        }

        run_evaluation_line(&mut ppu, 0);

        assert_eq!(ppu.sprite_line_count, 8);
        assert_eq!(ppu.status & 0x20, 0);
    }
}

#[cfg(test)]
mod prerender_sprite_overflow_regressions {
    use super::*;

    #[test]
    fn prerender_scanline_does_not_evaluate_sprites_or_raise_overflow() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 255;
        ppu.mask = 0x18;
        for sprite in 0..9usize {
            ppu.oam[sprite * 4..sprite * 4 + 4]
                .copy_from_slice(&[0xFF, 0, 0, (sprite * 8) as u8]);
        }

        ppu.tick(1);

        assert_eq!(ppu.sprite_line_count, 8,
            "pre-render fetch consumes retained secondary OAM when rendering is enabled");
        assert_eq!(ppu.eval_count, 0,
            "the pre-render line must not evaluate primary OAM");
        assert_eq!(ppu.status & 0x20, 0,
            "sprite overflow cannot be generated by pre-render evaluation");
    }
}


#[cfg(test)]
mod background_only_sprite_evaluation_regressions {
    use super::*;

    #[test]
    fn background_only_snapshot_still_reports_sprite_overflow() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08; // Background on, sprite pixels off.
        for sprite in 0..9usize {
            // All nine sprites overlap scanline zero; X positions do not affect
            // scanline evaluation, but keeping them distinct avoids pixel overlap.
            ppu.oam[sprite * 4..sprite * 4 + 4]
                .copy_from_slice(&[0, 0, 0, (sprite * 16) as u8]);
        }

        ppu.render_frame(None);

        assert_ne!(ppu.status & 0x20, 0,
            "sprite evaluation continues while background rendering alone is enabled");
    }
}


#[cfg(test)]
mod vblank_nmi_race_regressions {
    use super::*;

    #[test]
    fn status_read_on_vblank_set_dot_observes_old_value_then_allows_nmi() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x80;
        ppu.scanline = 241;
        ppu.dot = 1;
        ppu.status = 0x80;
        ppu.nmi_line = false;
        ppu.nmi_pending = false;
        ppu.nmi_vblank_delay = true;

        let status = ppu.cpu_read_register(2, None);

        assert_eq!(status & 0x80, 0, "the racing status read observes the old clear value");
        assert_ne!(ppu.status & 0x80, 0, "the PPU keeps the VBlank set that races after the read");
        assert!(!ppu.nmi_line, "the one-dot NMI propagation delay is still active");
        assert!(ppu.nmi_vblank_delay);

        ppu.tick(1);
        assert!(ppu.nmi_line);
        assert!(ppu.take_nmi_request(), "the NMI edge reaches the CPU after the racing read");
    }

    #[test]
    fn status_read_on_dot_zero_suppresses_vblank_and_its_nmi_edge() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x80; // Enable NMI on vblank.
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.status = 0x20; // Keep sprite overflow to check unrelated status bits.
        ppu.suppress_vblank = false;

        let status = ppu.cpu_read_register(2, None);
        assert_eq!(status & 0x80, 0);
        assert_eq!(ppu.status & 0x20, 0x20);
        assert!(ppu.suppress_vblank);

        ppu.tick(1); // Advance to the vblank-set dot.
        assert_eq!(ppu.status & 0x80, 0);
        assert!(!ppu.take_nmi_request());
        assert!(!ppu.suppress_vblank, "the suppression latch is consumed at dot 1");
    }
}

#[cfg(test)]
mod nmi_control_edge_regressions {
    use super::*;

    #[test]
    fn enabling_nmi_during_vblank_raises_one_edge_until_the_line_drops() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 10;
        ppu.status |= 0x80;
        ppu.ctrl = 0;
        ppu.nmi_line = false;
        ppu.nmi_pending = false;

        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request(), "enabling NMI while vblank is active raises an edge");
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.take_nmi_request(), "keeping the NMI output high must not create duplicate edges");

        let _ = ppu.cpu_read_register(2, None);
        assert!(!ppu.nmi_line, "reading PPUSTATUS lowers the vblank NMI output");
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.nmi_line, "NMI cannot rise again after status read cleared vblank");
        assert!(!ppu.take_nmi_request());
    }
}


#[cfg(test)]
mod nmi_enable_during_vblank_regressions {
    use super::*;

    #[test]
    fn enabling_nmi_during_active_vblank_latches_one_rising_edge() {
        let mut ppu = Ppu::new();
        ppu.status |= 0x80;
        assert!(!ppu.nmi_line);
        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request(), "raising NMI enable while VBlank is active must raise an NMI edge");
        assert!(!ppu.take_nmi_request(), "the same high line must not create duplicate NMI edges");

        ppu.cpu_read_register(2, None);
        assert!(!ppu.nmi_line, "reading PPUSTATUS clears VBlank and lowers the NMI line");
        assert!(!ppu.take_nmi_request(), "lowering the line must not create another edge");
    }
}


#[cfg(test)]
mod vblank_suppression_recovery_regressions {
    use super::*;

    #[test]
    fn suppressing_one_vblank_does_not_disable_the_next_vblank_nmi() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x80;
        ppu.scanline = 241;
        ppu.dot = 0;

        let _ = ppu.cpu_read_register(2, None);
        ppu.tick(1);
        assert_eq!(ppu.status & 0x80, 0);
        assert!(!ppu.take_nmi_request());

        // Model the following frame's VBlank entry.
        ppu.scanline = 241;
        ppu.dot = 0;
        ppu.tick(2);
        assert_ne!(ppu.status & 0x80, 0);
        assert!(ppu.take_nmi_request(), "the suppression latch must not leak into a later frame");
        assert!(!ppu.take_nmi_request(), "one VBlank entry must generate only one NMI edge");
    }
}


#[cfg(test)]
mod coarse_y_rollover_regressions {
    use super::*;

    #[test]
    fn coarse_y_29_wraps_and_toggles_vertical_nametable() {
        assert_eq!(Ppu::scroll_coarse_y(29, 0, 1), (0, 1));
        assert_eq!(Ppu::scroll_coarse_y(29, 1, 1), (0, 0));
    }

    #[test]
    fn coarse_y_31_wraps_without_toggling_vertical_nametable() {
        assert_eq!(Ppu::scroll_coarse_y(31, 0, 1), (0, 0));
        assert_eq!(Ppu::scroll_coarse_y(31, 1, 1), (0, 1));
    }

    #[test]
    fn coarse_y_rollover_applies_each_row_in_a_multi_row_advance() {
        assert_eq!(Ppu::scroll_coarse_y(28, 0, 3), (1, 1));
        assert_eq!(Ppu::scroll_coarse_y(30, 1, 2), (0, 1));
    }
}


#[cfg(test)]
mod increment_y_register_regressions {
    use super::*;

    #[test]
    fn fine_y_rollover_from_coarse_y_29_toggles_vertical_nametable() {
        let mut ppu = Ppu::new();
        ppu.v = 0x7000 | (29 << 5) | (1 << 10) | 3;

        ppu.increment_y();

        assert_eq!(ppu.v & 0x7000, 0, "fine Y wraps from seven to zero");
        assert_eq!(ppu.v & 0x03E0, 0, "coarse Y 29 wraps to row zero");
        assert_ne!(ppu.v & 0x0800, 0, "coarse Y 29 toggles the vertical nametable");
        assert_ne!(ppu.v & 0x0400, 0, "horizontal nametable bit is preserved");
        assert_eq!(ppu.v & 0x001F, 3, "coarse X is preserved");
    }

    #[test]
    fn fine_y_rollover_from_coarse_y_31_wraps_without_toggling_nametable() {
        let mut ppu = Ppu::new();
        ppu.v = 0x7000 | (31 << 5) | (1 << 11) | 7;

        ppu.increment_y();

        assert_eq!(ppu.v & 0x7000, 0);
        assert_eq!(ppu.v & 0x03E0, 0);
        assert_ne!(ppu.v & 0x0800, 0, "vertical nametable remains unchanged at coarse Y 31");
        assert_eq!(ppu.v & 0x001F, 7);
    }

    #[test]
    fn fine_y_increment_does_not_touch_coarse_y_before_fine_y_rollover() {
        let mut ppu = Ppu::new();
        ppu.v = (3 << 12) | (12 << 5) | (1 << 11) | 9;

        ppu.increment_y();

        assert_eq!((ppu.v >> 12) & 7, 4);
        assert_eq!((ppu.v >> 5) & 31, 12);
        assert_ne!(ppu.v & 0x0800, 0);
        assert_eq!(ppu.v & 0x001F, 9);
    }
}


#[cfg(test)]
mod nmi_enable_and_coarse_y_regressions {
    use super::*;

    #[test]
    fn enabling_nmi_during_vblank_generates_only_one_rising_edge() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 20;
        ppu.status |= 0x80; // VBlank is already active.
        ppu.ctrl = 0;
        ppu.update_nmi_line();

        ppu.cpu_write_register(0, 0x80, None);
        assert!(ppu.take_nmi_request(), "raising PPUCTRL.NMI during VBlank must assert NMI");
        ppu.cpu_write_register(0, 0x80, None);
        assert!(!ppu.take_nmi_request(), "keeping the NMI line high must not create a second edge");
    }

    #[test]
    fn fine_y_rollover_from_coarse_y_30_advances_to_row_31_without_toggling_nametable() {
        let mut ppu = Ppu::new();
        ppu.v = 0x7000 | (30 << 5) | (1 << 10) | 5;

        ppu.increment_y();

        assert_eq!(ppu.v & 0x7000, 0);
        assert_eq!((ppu.v & 0x03E0) >> 5, 31);
        assert_ne!(ppu.v & 0x0400, 0, "horizontal nametable bit is preserved");
        assert_eq!(ppu.v & 0x0800, 0, "coarse Y 30 does not toggle vertical nametable");
        assert_eq!(ppu.v & 0x001F, 5, "coarse X is preserved");
    }
}


#[cfg(test)]
mod sprite_zero_boundary_regressions {
    use super::*;

    fn opaque_sprite_cartridge() -> Cartridge {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        let chr = 16 + 16_384;
        rom[chr..chr + 16].fill(0xFF);
        Cartridge::parse(&rom).unwrap()
    }

    #[test]
    fn sprite_zero_hit_can_occur_at_x254_but_never_at_x255() {
        let cart = opaque_sprite_cartridge();
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[3] = 248;
        ppu.background_opaque[254] = true;
        ppu.background_opaque[255] = true;

        assert!(ppu.sprite_zero_hit_at(254, 0, Some(&cart)));
        assert!(!ppu.sprite_zero_hit_at(255, 0, Some(&cart)),
            "the hardware suppresses sprite-zero hit on the final visible pixel");
    }

    #[test]
    fn sprite_zero_hit_is_independent_of_sprite_behind_background_priority() {
        let cart = opaque_sprite_cartridge();
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[2] = 0x20; // Sprite priority: behind the background.
        ppu.oam[3] = 16;
        ppu.background_opaque[16] = true;

        assert!(ppu.sprite_zero_hit_at(16, 0, Some(&cart)),
            "sprite-zero hit depends on opaque overlap, not visual priority");
    }
}


#[cfg(test)]
mod sprite_zero_flip_regressions {
    use super::*;

    fn sprite_with_only_leftmost_pattern_bit() -> Cartridge {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        // Tile zero, row zero: only bit 0 is opaque. Horizontal flip moves
        // this pixel from the rightmost sprite column to the leftmost column.
        rom[16 + 16_384] = 0x01;
        Cartridge::parse(&rom).unwrap()
    }

    #[test]
    fn sprite_zero_hit_uses_the_same_horizontal_flip_as_sprite_rendering() {
        let cart = sprite_with_only_leftmost_pattern_bit();
        let mut ppu = Ppu::new();
        ppu.mask = 0x1E;
        ppu.oam[0] = 0xFF;
        ppu.oam[1] = 0;
        ppu.oam[3] = 16;
        ppu.background_opaque[16] = true;

        assert!(!ppu.sprite_zero_hit_at(16, 0, Some(&cart)),
            "without flipping, the sprite's first screen pixel reads pattern bit 7");
        ppu.oam[2] = 0x40; // Horizontal flip.
        assert!(ppu.sprite_zero_hit_at(16, 0, Some(&cart)),
            "horizontal flip must move pattern bit 0 onto screen X=16");
    }
}


#[cfg(test)]
mod sprite_pattern_address_boundary_regressions {
    use super::*;

    #[test]
    fn vertical_flip_in_8x16_sprites_crosses_tile_pair_in_reverse() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites.
        // An odd tile selects pattern table $1000; the even tile starts the pair.
        assert_eq!(ppu.sprite_pattern_address(3, 0, 0), 0x1020);
        assert_eq!(ppu.sprite_pattern_address(3, 0, 7), 0x1027);
        assert_eq!(ppu.sprite_pattern_address(3, 0, 8), 0x1030);

        assert_eq!(ppu.sprite_pattern_address(3, 0x80, 0), 0x1037);
        assert_eq!(ppu.sprite_pattern_address(3, 0x80, 7), 0x1030);
        assert_eq!(ppu.sprite_pattern_address(3, 0x80, 8), 0x1027);
        assert_eq!(ppu.sprite_pattern_address(3, 0x80, 15), 0x1020);
    }

    #[test]
    fn vertical_flip_in_8x8_sprites_reverses_rows_without_changing_table() {
        let mut ppu = Ppu::new();
        ppu.ctrl = 0x08; // Sprite pattern table at $1000.
        assert_eq!(ppu.sprite_pattern_address(5, 0, 0), 0x1050);
        assert_eq!(ppu.sprite_pattern_address(5, 0, 7), 0x1057);
        assert_eq!(ppu.sprite_pattern_address(5, 0x80, 0), 0x1057);
        assert_eq!(ppu.sprite_pattern_address(5, 0x80, 7), 0x1050);
    }
}


#[cfg(test)]
mod sprite_8x16_render_regressions {
    use super::*;

    #[test]
    fn vertical_flip_composes_pixels_from_both_tiles_in_the_reversed_pair() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        let chr_start = 16 + 16_384;
        // Odd tile selects pattern table $1000. With vertical flip, output rows
        // 0 and 8 source rows 15 and 7 respectively, crossing the tile boundary.
        image[chr_start + 0x1017] = 0x80;
        image[chr_start + 0x1007] = 0x80;
        let cartridge = Cartridge::parse(&image).unwrap();

        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20; // 8x16 sprites.
        ppu.mask = 0x14; // Sprites enabled and visible in the left eight pixels.
        ppu.palette[0x11] = 0x2B;
        ppu.oam[0..4].copy_from_slice(&[0, 1, 0x80, 16]);

        ppu.render_frame(Some(&cartridge));

        let sprite_color = ppu.output_color(0x2B);
        // OAM Y=0 places the sprite's first visible row on scanline 1.
        assert_eq!(ppu.framebuffer[256 + 16], sprite_color, "flipped output row 0 must use tile 1 row 7");
        assert_eq!(ppu.framebuffer[9 * 256 + 16], sprite_color, "flipped output row 8 must use tile 0 row 7");
        assert_ne!(ppu.framebuffer[2 * 256 + 16], sprite_color, "other source rows stay transparent");
        assert_ne!(ppu.framebuffer[10 * 256 + 16], sprite_color, "the opposite rows in each tile stay transparent");
    }
}


#[cfg(test)]
mod ppudata_palette_buffer_regressions {
    use super::*;

    #[test]
    fn palette_read_is_immediate_preserves_open_bus_high_bits_and_refills_buffer() {
        let mut ppu = Ppu::new();
        ppu.open_bus = 0xC0;
        ppu.palette[5] = 0x2A;
        // $2F05 mirrors nametable 1 in horizontal mirroring.
        ppu.nametables[0x705] = 0x5A;
        ppu.v = 0x3F05;

        let palette_value = ppu.cpu_read_register(7, None);
        assert_eq!(palette_value, 0xEA, "palette drives bits 0-5 while bits 6-7 retain the I/O latch");
        assert_eq!(ppu.read_buffer, 0x5A, "palette reads refill the delayed buffer from address - $1000");

        ppu.v = 0x2000;
        assert_eq!(ppu.cpu_read_register(7, None), 0x5A, "the next non-palette read returns the refilled buffer");
    }
}


#[cfg(test)]
mod ppudata_palette_mirror_regressions {
    use super::*;

    #[test]
    fn palette_alias_read_refills_buffer_from_corresponding_nametable_address() {
        let mut ppu = Ppu::new();
        ppu.open_bus = 0x80;
        ppu.mem_write(0x2F10, 0x71, None);
        ppu.mem_write(0x3F00, 0x23, None);
        ppu.v = 0x3F10; // Mirrors universal background entry $3F00.

        assert_eq!(ppu.cpu_read_register(7, None), 0xA3);
        assert_eq!(ppu.read_buffer, 0x71, "the hidden buffer fetch must use $2F10, not palette RAM");
        ppu.v = 0x2000;
        assert_eq!(ppu.cpu_read_register(7, None), 0x71);
    }
}


#[cfg(test)]
mod nametable_address_bus_regressions {
    use super::*;

    #[test]
    fn four_screen_cartridge_keeps_all_four_physical_nametables_distinct() {
        let mut image = vec![0; 16 + 2 * 16 * 1024];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 2;
        image[6] = 0x48; // Mapper 4 with hardwired four-screen mirroring.
        let cart = Cartridge::parse(&image).unwrap();
        assert_eq!(cart.mirroring(), Mirroring::FourScreen);

        let mut ppu = Ppu::new();
        let mut cart = cart;
        for (address, value) in [
            (0x2000, 0x11),
            (0x2400, 0x22),
            (0x2800, 0x33),
            (0x2C00, 0x44),
        ] {
            ppu.mem_write(address, value, Some(&mut cart));
        }
        for (address, expected) in [
            (0x2000, 0x11),
            (0x2400, 0x22),
            (0x2800, 0x33),
            (0x2C00, 0x44),
        ] {
            assert_eq!(ppu.mem_read(address, Some(&cart)), expected);
        }
        assert_eq!(ppu.mem_read(0x3000, Some(&cart)), 0x11, "$3000 mirrors $2000 even with four-screen wiring");
    }

    #[test]
    fn horizontal_and_vertical_nametable_mirrors_keep_their_expected_aliases() {
        let mut horizontal = Ppu::new();
        horizontal.mem_write(0x2000, 0x5A, None);
        assert_eq!(horizontal.mem_read(0x2400, None), 0x5A);
        horizontal.mem_write(0x2800, 0xA5, None);
        assert_eq!(horizontal.mem_read(0x2C00, None), 0xA5);

        let mut vertical_image = vec![0; 16 + 2 * 16 * 1024];
        vertical_image[0..4].copy_from_slice(b"NES\x1A");
        vertical_image[4] = 2;
        vertical_image[6] = 0x41; // Mapper 4, vertical mirroring.
        let vertical_cart = Cartridge::parse(&vertical_image).unwrap();
        let mut vertical = Ppu::new();
        let mut vertical_cart = vertical_cart;
        vertical.mem_write(0x2000, 0x3C, Some(&mut vertical_cart));
        assert_eq!(vertical.mem_read(0x2800, Some(&vertical_cart)), 0x3C);
    }
}


#[cfg(test)]
mod mid_scanline_scroll_latch_regressions {
    use super::*;

    #[test]
    fn second_ppuscroll_write_changes_only_pixels_from_the_current_beam_x() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 40;
        ppu.mask = 0x18;
        ppu.line_scroll_v = 0x0123;
        ppu.line_scroll_start_x = 0;
        ppu.write_latch = true;
        ppu.cpu_write_register(5, 0b1011_0110, None);

        assert_eq!(ppu.fine_x, 0, "the second $2005 write must not overwrite fine X");
        assert_eq!(ppu.t, 0x62C0, "the second $2005 write updates the temporary scroll address");
        assert_eq!(ppu.line_scroll_v, 0x0123, "the current line keeps its active scroll address");
        assert_eq!(ppu.line_scroll_start_x, 0,
            "a second $2005 write updates t but does not immediately replace v on the current line");
    }

    #[test]
    fn second_ppuaddr_write_latches_scroll_at_the_current_beam_without_rewriting_prior_pixels() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 41;
        ppu.mask = 0x18;
        ppu.write_latch = true;
        ppu.t = 0x2000;
        ppu.cpu_write_register(6, 0x45, None);

        assert_eq!(ppu.v, 0x2045);
        assert_eq!(ppu.line_scroll_v, 0x2045);
        assert_eq!(ppu.line_scroll_start_x, 41,
            "the new VRAM address takes effect at the current visible beam coordinate");
    }

    #[test]
    fn ppuaddr_write_outside_visible_pixel_dots_does_not_move_line_sampling_origin() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 257;
        ppu.mask = 0x18;
        ppu.write_latch = true;
        ppu.line_scroll_start_x = 17;
        ppu.cpu_write_register(6, 0x00, None);

        assert_eq!(ppu.line_scroll_start_x, 17,
            "writes after visible pixels must not create an out-of-range pixel origin");
    }
}



#[cfg(test)]
mod beam_sprite_composition_regressions {
    use super::*;

    fn sprite_pattern_cartridge() -> Cartridge {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        let chr = 16 + 16_384;
        rom[chr..chr + 16].fill(0xFF);
        Cartridge::parse(&rom).unwrap()
    }

    #[test]
    fn sprite_pixels_are_composited_as_the_beam_reaches_them() {
        let cartridge = sprite_pattern_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 16;
        ppu.mask = 0x14; // Sprites enabled, background disabled, left-edge sprites visible.
        ppu.palette[0x13] = 0x2B;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 16]);

        ppu.tick_with_cartridge(1, Some(&cartridge));

        assert_eq!(ppu.framebuffer[16], ppu.output_color(0x2B),
            "sprite zero's first pixel must be visible immediately at beam X=16");
        assert_eq!(ppu.framebuffer[15], ppu.output_color(0),
            "pixels before the sprite must remain untouched");
    }

    #[test]
    fn behind_background_sprite_claims_pixel_without_overwriting_opaque_background() {
        let cartridge = sprite_pattern_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 16;
        ppu.mask = 0x1E;
        ppu.palette[0] = 0x01;
        ppu.palette[0x11] = 0x2B;
        ppu.background_opaque[16] = true;
        ppu.framebuffer[16] = ppu.output_color(0x01);
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0x20, 16]);

        ppu.render_sprite_pixel(16, 0, Some(&cartridge));

        assert_eq!(ppu.framebuffer[16], ppu.output_color(0x01),
            "behind-background sprites must not overwrite an opaque background pixel");
    }

    #[test]
    fn transparent_sprite_does_not_claim_pixel_before_later_opaque_sprite() {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        let chr = 16 + 16_384;
        rom[chr + 16..chr + 24].fill(0xFF); // Tile 1 low plane is opaque (pixel value 1).
        let cartridge = Cartridge::parse(&rom).unwrap();
        let mut ppu = Ppu::new();
        ppu.mask = 0x14;
        ppu.palette[0x15] = 0x2C;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 16]); // Tile 0 transparent.
        ppu.oam[4..8].copy_from_slice(&[0xFF, 1, 1, 16]); // Tile 1 uses sprite palette 1.

        ppu.render_sprite_pixel(16, 0, Some(&cartridge));

        assert_eq!(ppu.framebuffer[16], ppu.output_color(0x2C),
            "transparent sprite zero must allow sprite one to supply the visible pixel");
    }
}


#[cfg(test)]
mod secondary_oam_latch_regressions {
    use super::*;

    fn solid_sprite_cartridge() -> Cartridge {
        let mut rom = vec![0; 16 + 16_384 + 8_192];
        rom[0..4].copy_from_slice(b"NES\x1A");
        rom[4] = 1;
        rom[5] = 1;
        let chr = 16 + 16_384;
        rom[chr..chr + 16].fill(0xFF);
        Cartridge::parse(&rom).unwrap()
    }

    #[test]
    fn mid_scanline_oam_write_does_not_move_already_evaluated_sprite() {
        let cartridge = solid_sprite_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 16;
        ppu.mask = 0x14;
        ppu.palette[0x13] = 0x2B;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 16]);

        ppu.tick_with_cartridge(1, Some(&cartridge));
        ppu.oam[3] = 40;
        ppu.tick_with_cartridge(1, Some(&cartridge));

        let sprite_color = ppu.output_color(0x2B);
        assert_eq!(ppu.framebuffer[16], sprite_color);
        assert_eq!(ppu.framebuffer[17], sprite_color,
            "changing primary OAM after evaluation must not move this scanline's sprite");
        assert_ne!(ppu.framebuffer[40], sprite_color,
            "the new X coordinate is not visible until a later scanline evaluation");
    }

    #[test]
    fn pre_render_fetch_uses_retained_secondary_oam_without_evaluating_primary_oam() {
        let cartridge = solid_sprite_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 255;
        ppu.mask = 0x14;
        ppu.palette[0x13] = 0x2B;
        // These are the retained secondary-OAM bytes from the prior frame.
        ppu.sprite_line_oam[0] = [0xFF, 0, 0, 16];
        // Primary OAM deliberately disagrees: pre-render must not rescan it.
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 40]);

        ppu.tick_with_cartridge(1, Some(&cartridge));
        assert_eq!(ppu.sprite_line, 0);
        assert_eq!(ppu.sprite_line_count, 8,
            "all eight retained secondary-OAM slots feed the pre-render sprite fetch");
        assert_eq!(ppu.sprite_line_oam[0], [0xFF, 0, 0, 16]);
        assert_eq!(ppu.sprite_line_indices, [0xFF; 8],
            "pre-render sprite fetches must not enable sprite-zero hit detection");
        assert_eq!(ppu.eval_count, 0,
            "the pre-render line must not evaluate primary OAM");

        // Fetch the retained slot's pattern, then advance to visible line zero.
        ppu.tick_with_cartridge(64, Some(&cartridge));
        ppu.tick_with_cartridge(21, Some(&cartridge));
        assert_eq!(ppu.position(), (0, 0));
        ppu.tick_with_cartridge(17, Some(&cartridge));

        let sprite_color = ppu.output_color(0x2B);
        assert_eq!(ppu.framebuffer[16], sprite_color,
            "the retained secondary-OAM sprite is fetched and displayed on line zero");
        assert_ne!(ppu.framebuffer[40], sprite_color,
            "primary OAM changes after the previous evaluation cannot alter the retained sprite");
    }

    #[test]
    fn sprite_line_snapshot_is_refreshed_for_the_next_scanline() {
        let cartridge = solid_sprite_cartridge();
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 16;
        ppu.mask = 0x14;
        ppu.palette[0x13] = 0x2B;
        ppu.oam[0..4].copy_from_slice(&[0xFF, 0, 0, 16]);

        ppu.tick_with_cartridge(1, Some(&cartridge));
        ppu.oam[3] = 40;
        ppu.scanline = 1;
        ppu.dot = 0;
        ppu.tick_with_cartridge(1, Some(&cartridge));
        for _ in 0..40 { ppu.tick_with_cartridge(1, Some(&cartridge)); }

        let sprite_color = ppu.output_color(0x2B);
        assert_ne!(ppu.framebuffer[256 + 16], sprite_color);
        assert_eq!(ppu.framebuffer[256 + 40], sprite_color,
            "a fresh scanline evaluation must observe the updated primary OAM");
    }
}


#[cfg(test)]
mod mapper_secondary_oam_fetch_regressions {
    use super::*;

    #[test]
    fn empty_8x16_sprite_slots_fetch_ff_secondary_oam_and_raise_a12() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 255;
        ppu.ctrl = 0x20;
        ppu.mask = 0x18;
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();
        for sprite in ppu.oam.chunks_exact_mut(4) {
            sprite[0] = 0x40; // None of the primary sprites overlaps scanline one.
        }

        ppu.tick_with_cartridge(6, None);

        assert_eq!(ppu.sprite_line_count, 0);
        assert_eq!(ppu.sprite_line_oam[0], [0xFF; 4]);
        assert!(ppu.mapper_bus_events.iter().any(|(address, _)| *address == 0x1000),
            "unused 8x16 sprite slots still fetch from the $FF tile's high pattern table");
    }
    #[test]
    fn mapper_sprite_fetch_uses_selected_secondary_oam_entry() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 255;
        ppu.ctrl = 0x20; // 8x16 sprites: tile bit zero selects CHR A12.
        ppu.mask = 0x18;
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();

        // Keep every unmentioned sprite out of range, then select only sprite ten.
        // Zero-filled OAM would put sprites 1-9 on line one and correctly fill all slots.
        for sprite in 0..64usize {
            ppu.oam[sprite * 4] = 0x40;
        }
        ppu.oam[0..4].copy_from_slice(&[0x40, 0, 0, 0]);
        ppu.oam[10 * 4..10 * 4 + 4].copy_from_slice(&[0x00, 0x01, 0, 24]);

        // Dot 256 evaluates the next line, then dot 261 fetches its first sprite pattern.
        ppu.tick_with_cartridge(6, None);

        assert_eq!(ppu.sprite_line_count, 1);
        assert_eq!(ppu.sprite_line_indices[0], 10);
        assert!(ppu.mapper_bus_events.iter().any(|(address, _)| *address == 0x1000),
            "the selected 8x16 sprite must drive A12 high even though primary OAM slot zero does not");
    }
}

#[cfg(test)]
mod oam_address_rendering_regressions {
    use super::*;

    #[test]
    fn rendering_resets_oamaddr_at_dot_257() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 40;
        ppu.dot = 256;
        ppu.oam_addr = 0x9C;

        ppu.tick(1);

        assert_eq!(ppu.position(), (40, 257));
        assert_eq!(ppu.oam_addr, 0);
    }

    #[test]
    fn oamaddr_is_not_forced_to_zero_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.mask = 0;
        ppu.scanline = 40;
        ppu.dot = 256;
        ppu.oam_addr = 0x9C;

        ppu.tick(1);

        assert_eq!(ppu.oam_addr, 0x9C);
    }
}

#[cfg(test)]
mod oam_bus_timing_regressions {
    use super::*;

    #[test]
    fn oamdata_reads_ff_during_secondary_oam_clear() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.scanline = 12;
        ppu.dot = 20;
        ppu.oam_addr = 7;
        ppu.oam[7] = 0x42;

        assert_eq!(ppu.cpu_read_register(4, None), 0xFF);
    }

    #[test]
    fn oamdata_reads_primary_oam_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.mask = 0;
        ppu.scanline = 12;
        ppu.dot = 20;
        ppu.oam_addr = 7;
        ppu.oam[7] = 0x42;

        assert_eq!(ppu.cpu_read_register(4, None), 0x42);
    }

    #[test]
    fn oamaddr_is_held_at_zero_through_sprite_fetch_interval() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 12;
        ppu.dot = 299;
        ppu.oam_addr = 0xA4;

        ppu.tick(1);

        assert_eq!(ppu.position(), (12, 300));
        assert_eq!(ppu.oam_addr, 0);
    }
}


#[cfg(test)]
mod cycle_sprite_evaluator_regressions {
    use super::*;

    #[test]
    fn oamaddr_low_bits_seed_a_misaligned_sprite_copy() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        ppu.oam_addr = 1;
        // Evaluation begins at OAM[0][1], which is treated as a Y byte.
        ppu.oam[0..8].copy_from_slice(&[0x20, 0x00, 0xA5, 0x10, 0xFF, 0x33, 0x44, 0x55]);

        ppu.tick(72);

        assert_eq!(ppu.eval_count, 1);
        assert_eq!(ppu.eval_oam[0], [0x00, 0xA5, 0x10, 0xFF]);
        assert_eq!(ppu.eval_indices[0], 0);
    }

    #[test]
    fn sprite_evaluation_wraps_the_six_bit_oam_index_before_finishing() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        ppu.oam_addr = 62 * 4;
        // Keep every unspecified sprite outside target line one.
        for sprite in ppu.oam.chunks_exact_mut(4) {
            sprite[0] = 0x20;
        }
        // The scan starts at entries 62 and 63, then wraps to entry zero.
        ppu.oam[62 * 4] = 0x20;
        ppu.oam[63 * 4] = 0x20;
        ppu.oam[0..4].copy_from_slice(&[0x00, 0x12, 0x34, 0x56]);

        ppu.tick(341);

        assert_eq!(ppu.sprite_line_count, 1,
            "the 6-bit OAM index must wrap and continue scanning from entry zero");
        assert_eq!(ppu.sprite_line_oam[0], [0x00, 0x12, 0x34, 0x56]);
        assert_eq!(ppu.sprite_line_indices[0], 0);
    }

    #[test]
    fn pre_render_dots_skip_primary_oam_evaluation_and_preserve_secondary_oam() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.sprite_line_oam[0] = [0xFF, 0x12, 0x34, 0x56];
        let retained = ppu.sprite_line_oam;
        for sprite in 0..8usize {
            let base = sprite * 4;
            ppu.oam[base..base + 4].copy_from_slice(&[0xFF, sprite as u8, 0, (sprite * 8) as u8]);
        }

        ppu.tick(256);

        assert_eq!(ppu.sprite_line, 0);
        assert_eq!(ppu.sprite_line_count, 8,
            "pre-render fetch consumes the eight retained secondary-OAM slots");
        assert_eq!(ppu.sprite_line_oam, retained,
            "pre-render must preserve secondary OAM instead of evaluating primary OAM");
        assert_eq!(ppu.eval_count, 0,
            "primary-OAM sprite evaluation is disabled on the pre-render line");
    }

    #[test]
    fn overflow_is_raised_on_the_even_dot_that_consumes_the_ninth_sprite_y() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        for sprite in 0..9usize {
            ppu.oam[sprite * 4] = 0x00;
        }

        // Eight sprites finish copying at dot 128. Dot 129 reads sprite nine's
        // Y byte; dot 130 consumes it and raises overflow.
        ppu.tick(129);
        assert_eq!(ppu.position(), (0, 129));
        assert_eq!(ppu.status & 0x20, 0, "the odd-dot OAM read cannot set overflow yet");
        ppu.tick(1);
        assert_ne!(ppu.status & 0x20, 0, "overflow is asserted on the compare dot");
        assert_eq!(ppu.eval_count, 8, "secondary OAM has retained exactly eight sprites");
    }

    #[test]
    fn first_overflow_hit_disables_diagonal_scanning_and_resets_byte_index() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 0;
        }
        // The ninth sprite is in range. Its tile byte also looks like Y=0;
        // after the first hit the evaluator must stop treating it as another Y.
        ppu.oam[8 * 4..8 * 4 + 4].copy_from_slice(&[0, 0, 0, 0]);

        ppu.tick(132);

        assert_ne!(ppu.status & 0x20, 0);
        assert_eq!(ppu.eval_n, 9,
            "after the first overflow hit, the evaluator advances to the next sprite");
        assert_eq!(ppu.eval_m, 0,
            "the post-hit evaluator must restore the normal Y-byte index");
        assert!(!ppu.eval_overflow_detection,
            "the diagonal overflow detector must latch off after its first hit");
    }

    #[test]
    fn overflow_scan_continues_after_an_out_of_range_ninth_sprite() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        for sprite in 0..8usize {
            ppu.oam[sprite * 4] = 0x00;
        }
        ppu.oam[8 * 4] = 20; // Out of range for target scanline one.
        ppu.oam[9 * 4 + 1] = 0x00; // The diagonal walk reads this tile byte as Y.

        ppu.tick(130);
        assert_eq!(ppu.status & 0x20, 0, "the ninth sprite is out of range");
        ppu.tick(2);
        assert_ne!(ppu.status & 0x20, 0, "the diagonal tile-byte comparison must set overflow");
    }

    #[test]
    fn sprites_outside_the_evaluated_range_are_not_copied() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.mask = 0x18;
        for sprite in ppu.oam.chunks_exact_mut(4) {
            sprite[0] = 20; // Keep every unspecified sprite outside target line one.
        }
        ppu.oam[0..4].copy_from_slice(&[20, 3, 0, 16]);
        ppu.oam[4..8].copy_from_slice(&[0x00, 7, 0, 24]);
        ppu.tick(256);
        assert_eq!(ppu.sprite_line_count, 1);
        assert_eq!(ppu.sprite_line_indices[0], 1);
        assert_eq!(ppu.sprite_line_oam[0], [0x00, 7, 0, 24]);
    }
}


#[cfg(test)]
mod palette_write_mapper_bus_regressions {
    use super::*;

    #[test]
    fn palette_writes_do_not_emit_external_mapper_bus_edges() {
        let mut ppu = Ppu::new();
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();
        ppu.v = 0x3F00;

        ppu.cpu_write_register(7, 0x2A, None);

        assert_eq!(ppu.palette[0], 0x2A);
        assert!(ppu.mapper_bus_events.is_empty(),
            "internal palette RAM writes must not masquerade as external $2Fxx bus reads");
    }

    #[test]
    fn pattern_table_writes_still_drive_the_external_mapper_bus() {
        let mut ppu = Ppu::new();
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();
        ppu.v = 0x1000;

        ppu.cpu_write_register(7, 0x5A, None);

        assert_eq!(ppu.mapper_bus_events, vec![(0x1000, 0), (0x1000, 0)],
            "the CHR write and its post-increment address both remain on A12 high");
    }
}



#[cfg(test)]
mod palette_read_mapper_bus_regressions {
    use super::*;

    #[test]
    fn palette_reads_keep_the_hidden_nametable_refill_on_the_external_bus() {
        let mut ppu = Ppu::new();
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = true;
        ppu.mapper_bus_events.clear();
        ppu.v = 0x3F00;
        ppu.palette[0] = 0x2A;
        ppu.nametables[0x700] = 0x55;

        assert_eq!(ppu.cpu_read_register(7, None), 0x2A);
        assert_eq!(ppu.mapper_bus_events, vec![(0, 0)],
            "palette reads must expose the hidden $2F00 refill, unlike palette writes");
        assert_eq!(ppu.read_buffer, 0x55);
    }
}



#[cfg(test)]
mod background_tile_latch_regressions {
    use super::*;

    fn cartridge_with_two_background_tiles() -> Cartridge {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0xFF; // Tile 0: opaque low plane.
        image[16 + 16_384 + 16] = 0x00; // Tile 1: transparent.
        Cartridge::parse(&image).unwrap()
    }

    #[test]
    fn pattern_and_attribute_data_remain_latched_for_the_current_tile() {
        let cartridge = cartridge_with_two_background_tiles();
        let mut ppu = Ppu::new();
        ppu.mask = 0x0A; // Background plus leftmost eight pixels.
        ppu.palette[1] = 0x11;
        ppu.palette[5] = 0x22;
        ppu.nametables[0] = 0; // First tile uses pattern tile 0.
        ppu.nametables[0x3C0] = 0; // First attribute quadrant uses palette 0.

        ppu.render_background_pixel(0, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[0], 0x11);

        // Change both source records after the first pixel. The rest of this
        // eight-pixel tile must continue using the already-fetched tile data.
        ppu.nametables[0] = 1;
        ppu.nametables[1] = 1; // The next tile independently selects transparent tile 1.
        ppu.nametables[0x3C0] = 1;
        ppu.render_background_pixel(1, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[1], 0x11,
            "a mid-tile nametable/attribute write must not rewrite fetched tile latches");

        // The next tile is a new fetch and observes the changed attribute and
        // tile index, so its transparent pixels use the universal background.
        ppu.render_background_pixel(8, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[8], ppu.palette[0]);
        assert_eq!(ppu.bg_tile_cache_palette_id, 1);
    }

    #[test]
    fn current_tile_keeps_fetched_chr_bytes_until_the_next_tile() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1; // One PRG bank.
        // CHR bank count remains zero: the cartridge supplies writable CHR RAM.
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(0, 0xFF);

        let mut ppu = Ppu::new();
        ppu.mask = 0x0A;
        ppu.palette[1] = 0x11;
        ppu.nametables[0] = 0;
        ppu.nametables[1] = 0; // Adjacent tile uses the same CHR tile.
        ppu.render_background_pixel(0, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[0], 0x11);

        // A CHR-RAM write after the first pixel cannot alter the already-latched
        // pattern bytes for pixels 1-7 of this tile.
        cartridge.ppu_write(0, 0x00);
        ppu.render_background_pixel(1, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[1], 0x11);

        // The adjacent tile is fetched separately and sees the updated CHR RAM.
        ppu.render_background_pixel(8, 0, Some(&cartridge));
        assert_eq!(ppu.framebuffer[8], ppu.palette[0]);
    }

    #[test]
    fn horizontal_scroll_bits_reload_from_t_at_dot_257() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.scanline = 20;
        ppu.dot = 256;
        ppu.v = 0x7BE0;
        ppu.t = 0x0415;

        ppu.tick(1);

        assert_eq!(ppu.dot, 257);
        assert_eq!(ppu.v & 0x041F, 0x0415);
        assert_eq!(ppu.v & 0x7BE0, 0x7BE0,
            "dot 257 reloads horizontal scroll without overwriting vertical fields");
    }

    #[test]
    fn vertical_scroll_bits_reload_from_t_during_prerender_dots_280_to_304() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.scanline = 261;
        ppu.dot = 279;
        ppu.v = 0x0415;
        ppu.t = 0x7B20;

        ppu.tick(1);

        assert_eq!(ppu.dot, 280);
        assert_eq!(ppu.v & 0x7BE0, 0x7B20);
        assert_eq!(ppu.v & 0x041F, 0x0415,
            "pre-render vertical reload preserves the horizontal scroll fields");
    }

    #[test]
    fn sprite_fetch_latches_both_pattern_planes_for_the_next_scanline() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0x80;
        image[16 + 16_384 + 8] = 0x40;
        let cartridge = Cartridge::parse(&image).unwrap();

        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 261;
        ppu.sprite_line_oam[0] = [0xFF, 0, 0, 0];
        ppu.dot = 260;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        assert!(!ppu.sprite_pattern_valid[0]);
        ppu.dot = 261;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        assert_eq!(ppu.sprite_pattern_low[0], 0x80);
        assert!(!ppu.sprite_pattern_valid[0]);
        ppu.dot = 263;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        assert_eq!(ppu.sprite_pattern_high[0], 0x40);
        assert!(ppu.sprite_pattern_valid[0]);
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 0), Some(1));
        ppu.sprite_line_count = 1;
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 1), Some(2));
    }

    #[test]
    fn fetched_sprite_planes_ignore_chr_ram_changes_until_next_sprite_fetch() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(0, 0x80);
        cartridge.ppu_write(8, 0x40);

        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 261;
        ppu.sprite_line_oam[0] = [0xFF, 0, 0, 0];
        ppu.dot = 261;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        ppu.dot = 263;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));

        cartridge.ppu_write(0, 0);
        cartridge.ppu_write(8, 0);
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 0), Some(1));
        ppu.sprite_line_count = 1;
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 1), Some(2));
    }

    #[test]
    fn sprite_x_counters_delay_and_gate_live_pattern_shifters() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x10;
        ppu.sprite_line_count = 1;
        ppu.sprite_pattern_valid[0] = true;
        ppu.sprite_x_counter[0] = 2;
        ppu.sprite_shift_low[0] = 0x80;
        ppu.sprite_shift_high[0] = 0x40;

        // Two leading transparent screen positions consume only the X counter.
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.sprite_x_counter[0], 1);
        assert_eq!(ppu.sprite_shift_low[0], 0x80);
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.sprite_x_counter[0], 0);
        assert_eq!(ppu.sprite_shift_low[0], 0x80);

        // The next output position samples pixel 1, then advances to pixel 2.
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 0), Some(1));
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 1), Some(2));
    }

    #[test]
    fn beam_compositor_uses_sprite_x_counter_and_live_shift_registers() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x14; // Sprites enabled, including the leftmost eight pixels.
        ppu.sprite_line_count = 1;
        ppu.sprite_line = 0; // Mark the manually prepared secondary-OAM line as current.
        ppu.sprite_line_oam[0] = [0xFF, 0, 0, 2];
        ppu.sprite_pattern_valid[0] = true;
        ppu.sprite_shift_low[0] = 0x80;
        ppu.sprite_shift_high[0] = 0;
        ppu.palette[0x11] = 0x2A;

        // Dots 1 and 2 consume the sprite's X delay; dot 3 emits its first pixel.
        ppu.tick(3);

        assert_eq!(ppu.sprite_x_counter[0], 0);
        assert_eq!(ppu.framebuffer[0], ppu.output_color(ppu.palette[0]));
        assert_eq!(ppu.framebuffer[1], ppu.output_color(ppu.palette[0]));
        assert_eq!(ppu.framebuffer[2], ppu.output_color(0x2A));
        assert_eq!(ppu.sprite_shift_low[0], 0);
    }

    #[test]
    fn sprite_output_pipeline_stalls_when_rendering_is_disabled() {
        let mut ppu = Ppu::new();
        ppu.sprite_line_count = 1;
        ppu.sprite_pattern_valid[0] = true;
        ppu.sprite_x_counter[0] = 3;
        ppu.sprite_shift_low[0] = 0x80;
        ppu.sprite_shift_high[0] = 0x40;

        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.sprite_x_counter[0], 3);
        assert_eq!(ppu.sprite_shift_low[0], 0x80);
        assert_eq!(ppu.sprite_shift_high[0], 0x40);

        ppu.mask = 0x08; // Background rendering alone still clocks sprite units.
        ppu.clock_sprite_output_pipeline();
        assert_eq!(ppu.sprite_x_counter[0], 2);
        assert_eq!(ppu.sprite_shift_low[0], 0x80);
    }

    #[test]
    fn sprite_fetch_uses_8x16_tile_bank_and_vertical_flip() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        // Sprite tile 3 selects pattern bank $1000 and tile pair 2/3.
        // Vertical flip on row 0 selects the bottom row of the 16-pixel sprite:
        // tile 3, row 7 -> CHR offset $1000 + 3*16 + 7.
        image[16 + 16_384 + 0x1000 + 3 * 16 + 7] = 0x80;
        let cartridge = Cartridge::parse(&image).unwrap();

        let mut ppu = Ppu::new();
        ppu.ctrl = 0x20;
        ppu.mask = 0x10;
        ppu.scanline = 261;
        ppu.sprite_line_oam[0] = [0xFF, 3, 0x80, 0];
        ppu.dot = 261;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        ppu.dot = 263;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));

        assert_eq!(ppu.sprite_pattern_low[0], 0x80);
        assert!(ppu.sprite_pattern_valid[0]);
    }

    #[test]
    fn horizontal_flip_reverses_sprite_planes_before_shifting() {
        let mut image = vec![0; 16 + 16_384 + 8_192];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        image[5] = 1;
        image[16 + 16_384] = 0x80;
        let cartridge = Cartridge::parse(&image).unwrap();

        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 261;
        ppu.sprite_line_oam[0] = [0xFF, 0, 0x40, 0];
        ppu.dot = 261;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));
        ppu.dot = 263;
        ppu.clock_sprite_pattern_fetch(Some(&cartridge));

        ppu.sprite_line_count = 1;
        assert_eq!(ppu.sprite_shift_low[0], 0x01);
        assert_eq!(ppu.fetched_sprite_pixel(0, 0x40, 0), Some(0));
        for _ in 0..7 {
            ppu.clock_sprite_output_pipeline();
        }
        assert_eq!(ppu.fetched_sprite_pixel(0, 0x40, 7), Some(1));
    }

    #[test]
    fn background_shifter_output_uses_fine_x_and_attribute_planes() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x0A;
        ppu.fine_x = 2;
        ppu.palette[0] = 0x01;
        ppu.palette[1] = 0x11;
        ppu.palette[5] = 0x25;
        // Pixel value 1 at shifter bit 13, with attribute palette 1 at that bit.
        ppu.bg_pattern_shift_low = 1 << 13;
        ppu.bg_attribute_shift_low = 1 << 13;
        ppu.render_background_pixel_from_shifters(0, 0);
        assert_eq!(ppu.framebuffer[0], 0x25);
        assert!(ppu.background_opaque[0]);

        // Fine-X selects the next bit, which is transparent and therefore uses universal color.
        ppu.fine_x = 1;
        ppu.render_background_pixel_from_shifters(1, 0);
        assert_eq!(ppu.framebuffer[1], 0x01);
        assert!(!ppu.background_opaque[1]);
    }

    #[test]
    fn background_fetch_pipeline_latches_tile_attribute_and_pattern_in_phase_order() {
        let image = {
            let mut bytes = vec![0; 16 + 16_384];
            bytes[0..4].copy_from_slice(b"NES\x1A");
            bytes[4] = 1;
            bytes
        };
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(0, 0xA5);
        cartridge.ppu_write(8, 0x5A);

        let mut ppu = Ppu::new();
        ppu.mask = 0x08;
        ppu.scanline = 0;
        ppu.v = 0;
        ppu.nametables[0] = 0;
        ppu.nametables[0x3C0] = 2; // Palette 2 in the top-left attribute quadrant.

        for dot in 1..=8 {
            ppu.dot = dot;
            ppu.clock_background_fetch_pipeline(Some(&cartridge));
            match dot {
                1 => assert_eq!(ppu.bg_next_tile_id, 0),
                3 => assert_eq!(ppu.bg_next_attribute, 2),
                5 => assert_eq!(ppu.bg_next_pattern_low, 0xA5),
                7 => assert_eq!(ppu.bg_next_pattern_high, 0x5A),
                _ => {}
            }
        }

        assert_eq!(ppu.bg_pattern_shift_low & 0x00FF, 0xA5);
        assert_eq!(ppu.bg_pattern_shift_high & 0x00FF, 0x5A);
        assert_eq!(ppu.bg_attribute_shift_low & 0x00FF, 0x00);
        assert_eq!(ppu.bg_attribute_shift_high & 0x00FF, 0xFF);
    }

}

#[cfg(test)]
mod oam_rendering_boundary_regressions {
    use super::*;

    #[test]
    fn oamdata_write_changes_behavior_at_the_evaluation_to_fetch_boundary() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 32;
        ppu.oam_addr = 0x20;
        ppu.oam[0x20] = 0xA5;

        // Dot 256 is still owned by sprite evaluation: writes are discarded
        // and OAMADDR advances by four.
        ppu.dot = 256;
        ppu.cpu_write_register(4, 0x11, None);
        assert_eq!(ppu.oam[0x20], 0xA5);
        assert_eq!(ppu.oam_addr, 0x24);

        // The first sprite-fetch dot pins OAMADDR to zero and rejects writes.
        ppu.dot = 257;
        ppu.cpu_write_register(3, 0x80, None);
        ppu.cpu_write_register(4, 0x22, None);
        assert_eq!(ppu.oam[0], 0);
        assert_eq!(ppu.oam_addr, 0);
    }

    #[test]
    fn oamdata_write_becomes_available_immediately_after_sprite_fetch() {
        let mut ppu = Ppu::new();
        ppu.mask = 0x18;
        ppu.scanline = 32;
        ppu.oam_addr = 0x40;
        ppu.oam[0] = 0xA5;

        ppu.dot = 319;
        ppu.tick(1);
        assert_eq!(ppu.position(), (32, 320));
        assert_eq!(ppu.oam_addr, 0, "the PPU pins OAMADDR through dot 320");

        ppu.cpu_write_register(4, 0x33, None);
        assert_eq!(ppu.oam[0], 0xA5, "dot 320 remains inside sprite fetch");
        assert_eq!(ppu.oam_addr, 0);

        ppu.tick(1);
        assert_eq!(ppu.position(), (32, 321));
        ppu.cpu_write_register(3, 0x40, None);
        ppu.cpu_write_register(4, 0x44, None);
        assert_eq!(ppu.oam[0x40], 0x44, "primary OAM is writable again at dot 321");
        assert_eq!(ppu.oam_addr, 0x41);
    }
}


#[cfg(test)]
mod sprite_fetch_window_invalidation_regressions {
    use super::*;

    #[test]
    fn disabled_rendering_still_invalidates_previous_scanline_sprite_patterns() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 256;
        ppu.mask = 0;
        ppu.sprite_pattern_valid = [true; 8];
        ppu.sprite_shift_low = [0xFF; 8];
        ppu.sprite_shift_high = [0xFF; 8];

        ppu.tick(1);

        assert_eq!(ppu.position(), (12, 257));
        assert_eq!(ppu.sprite_pattern_valid, [false; 8],
            "a disabled fetch window must not leave the preceding line's fetched bytes eligible for output");
    }

    #[test]
    fn pre_render_fetch_window_invalidates_stale_sprite_patterns_even_when_disabled() {
        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 256;
        ppu.mask = 0;
        ppu.sprite_pattern_valid = [true; 8];

        ppu.tick(1);

        assert_eq!(ppu.position(), (261, 257));
        assert_eq!(ppu.sprite_pattern_valid, [false; 8],
            "line-zero sprite output must never inherit stale fetch validity from an earlier frame");
    }

    #[test]
    fn enabling_rendering_after_low_plane_fetch_does_not_publish_a_stale_sprite_pair() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 256;
        ppu.mask = 0;
        ppu.sprite_pattern_low[0] = 0xFF;
        ppu.sprite_pattern_high[0] = 0x00;
        ppu.sprite_pattern_valid[0] = true;

        // Dot 257 starts a new fetch window while rendering is disabled.
        ppu.tick(1);
        assert!(!ppu.sprite_pattern_valid[0]);
        assert!(!ppu.sprite_pattern_low_valid[0]);

        // Enabling at dot 263 performs only the high-plane read for slot zero.
        ppu.mask = 0x10;
        ppu.dot = 262;
        ppu.tick(1);

        assert_eq!(ppu.position(), (12, 263));
        assert!(!ppu.sprite_pattern_valid[0],
            "a high-plane byte must not validate a slot whose low-plane fetch was skipped");
        assert_eq!(ppu.fetched_sprite_pixel(0, 0, 0), None);
    }

    #[test]
    fn sprite_slot_becomes_valid_only_after_both_plane_fetches_in_the_same_window() {
        let mut image = vec![0; 16 + 16_384];
        image[0..4].copy_from_slice(b"NES\x1A");
        image[4] = 1;
        let mut cartridge = Cartridge::parse(&image).unwrap();
        cartridge.ppu_write(0, 0x80);
        cartridge.ppu_write(8, 0x40);

        let mut ppu = Ppu::new();
        ppu.scanline = 261;
        ppu.dot = 256;
        ppu.mask = 0x10;
        ppu.tick(1); // Reset per-window plane validity at dot 257.

        ppu.dot = 260;
        ppu.tick(1); // Dot 261: low plane.
        assert!(ppu.sprite_pattern_low_valid[0]);
        assert!(!ppu.sprite_pattern_valid[0]);

        ppu.mask = 0;
        ppu.dot = 262;
        ppu.tick(1); // Dot 263: high plane is not fetched.
        assert!(!ppu.sprite_pattern_valid[0]);

        ppu.mask = 0x10;
        ppu.dot = 263;
        ppu.tick(1); // Dot 264 is not another high-plane fetch.
        assert!(!ppu.sprite_pattern_valid[0]);
    }

    #[test]
    fn complete_sprite_fetch_window_validates_all_eight_slots_after_both_planes() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 256;
        ppu.mask = 0x10;
        for (slot, sprite) in ppu.sprite_line_oam.iter_mut().enumerate() {
            // Y=0 places each sprite on scanline zero; tile and X are unique
            // so every slot follows its own pair of fetch phases.
            *sprite = [0, slot as u8, 0, (slot * 8) as u8];
        }

        ppu.tick(64); // Dots 257-320, including both pattern reads per slot.

        assert_eq!(ppu.position(), (0, 320));
        assert_eq!(ppu.sprite_pattern_low_valid, [true; 8],
            "each slot must complete its low-plane fetch");
        assert_eq!(ppu.sprite_pattern_valid, [true; 8],
            "a complete fetch window must publish every slot only after its high-plane read");
    }

    #[test]
    fn sprite_fetch_can_begin_after_rendering_is_enabled_mid_window() {
        let mut ppu = Ppu::new();
        ppu.scanline = 24;
        ppu.dot = 256;
        ppu.mask = 0;
        ppu.tick(4); // Dots 257-260: slot zero's early fetch phases were missed.

        ppu.mask = 0x10;
        ppu.tick(4); // Dots 261-264: both pattern reads for slot zero still occur.

        assert_eq!(ppu.position(), (24, 264));
        assert!(ppu.sprite_pattern_low_valid[0]);
        assert!(ppu.sprite_pattern_valid[0],
            "the slot is usable when both pattern-plane fetch phases actually occurred after enable");
    }

    #[test]
    fn enabled_sprite_fetch_window_still_invalidates_before_fetching_each_slot() {
        let mut ppu = Ppu::new();
        ppu.scanline = 12;
        ppu.dot = 256;
        ppu.mask = 0x18;
        ppu.sprite_pattern_valid = [true; 8];

        ppu.tick(1);

        assert_eq!(ppu.sprite_pattern_valid, [false; 8],
            "the new line starts with no valid pattern slots; each becomes valid only after its high-plane fetch");
    }
}


#[cfg(test)]
mod background_beam_shifter_order_regressions {
    use super::*;

    #[test]
    fn first_pixel_samples_the_shifter_msb_before_the_dot_clock_shift() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        ppu.bg_pipeline_primed = true;
        ppu.bg_pattern_shift_low = 0x8000;
        ppu.palette[1] = 0x2A;

        ppu.tick(1);

        assert_eq!(ppu.position(), (0, 1));
        assert_eq!(ppu.framebuffer[0], 0x2A,
            "screen pixel zero must consume bit 7 before the background shifter advances");
        assert!(ppu.background_opaque[0]);
        assert_eq!(ppu.bg_pattern_shift_low & 0x8000, 0,
            "the fetched pattern shifter advances after the beam has sampled its current MSB");
    }

    #[test]
    fn eight_pixels_consume_a_tile_from_msb_to_lsb_before_the_next_fetch_load() {
        let mut ppu = Ppu::new();
        ppu.scanline = 0;
        ppu.dot = 0;
        ppu.mask = 0x0A;
        ppu.bg_pipeline_primed = true;
        ppu.bg_pattern_shift_low = 0x8100;
        ppu.palette[0] = 0x01;
        ppu.palette[1] = 0x11;

        for _ in 0..8 {
            ppu.tick(1);
        }

        assert_eq!(&ppu.framebuffer[..8], &[0x11, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x11],
            "the first and last pattern bits belong to the same eight-pixel tile");
    }
}


#[cfg(test)]
mod background_pipeline_late_enable_regressions {
    use super::*;

    #[test]
    fn visible_line_prefetch_primes_background_shifters_after_late_render_enable() {
        let mut ppu = Ppu::new();
        ppu.scanline = 17;
        ppu.dot = 335;
        ppu.mask = 0x08;
        assert!(!ppu.bg_pipeline_primed);

        ppu.tick(1);

        assert_eq!(ppu.position(), (17, 336));
        assert!(ppu.bg_pipeline_primed,
            "the first completed visible-line prefetch must activate live shifter output");
    }

    #[test]
    fn vblank_dots_never_prime_the_background_pipeline() {
        let mut ppu = Ppu::new();
        ppu.scanline = 241;
        ppu.dot = 335;
        ppu.mask = 0x08;

        ppu.tick(1);

        assert!(!ppu.bg_pipeline_primed,
            "non-rendering scanlines do not perform background prefetches");
    }

    #[test]
    fn disabled_rendering_does_not_prime_shifters_at_visible_prefetch_boundary() {
        let mut ppu = Ppu::new();
        ppu.scanline = 17;
        ppu.dot = 335;
        ppu.mask = 0;

        ppu.tick(1);

        assert!(!ppu.bg_pipeline_primed,
            "dot 336 only primes after actual rendering fetch activity");
    }
}


#[cfg(test)]
mod mapper_bus_access_regressions {
    use super::*;

    #[test]
    fn ppudata_access_publishes_unchanged_low_a12_to_initialize_mapper_filter() {
        let mut ppu = Ppu::new();
        ppu.ppu_cycle = 12;

        // The cached PPU line starts low, so this access is not a level
        // transition. It must nevertheless reach the mapper as a baseline.
        ppu.record_mapper_bus_address(0x0FFF);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0, 12)]);

        // A subsequent high access is still published as the rising edge.
        ppu.ppu_cycle = 20;
        ppu.record_mapper_bus_address(0x1000);
        assert_eq!(ppu.take_mapper_bus_events(), vec![(0x1000, 20)]);
    }

    #[test]
    fn ppudata_read_exposes_a12_rising_on_vram_address_increment() {
        let mut ppu = Ppu::new();
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();
        ppu.v = 0x0FFF;

        let _ = ppu.cpu_read_register(7, None);

        assert_eq!(ppu.v, 0x1000);
        assert_eq!(ppu.mapper_bus_events.last(), Some(&(0x1000, 0)),
            "reading $0FFF increments V to $1000 and must expose A12 high");
    }

    #[test]
    fn ppudata_write_exposes_a12_rising_on_vram_address_increment() {
        let mut ppu = Ppu::new();
        ppu.mapper_bus_initialized = true;
        ppu.mapper_a12_high = false;
        ppu.mapper_bus_events.clear();
        ppu.v = 0x0FFF;

        ppu.cpu_write_register(7, 0x5A, None);

        assert_eq!(ppu.v, 0x1000);
        assert_eq!(ppu.mapper_bus_events.last(), Some(&(0x1000, 0)),
            "writing $0FFF increments V to $1000 and must expose A12 high");
    }
}
