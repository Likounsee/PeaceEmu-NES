//! Initial APU register, length-counter, and frame-sequencer model for the NES 2A03.
//!
//! CPU-cycle APU model with pulse, triangle, noise, DMC, frame IRQ and queued PCM output.
//!
//! Frame-counter writes include the delayed 3/4-cycle reset window. Envelope and sweep
//! dividers, DMC DMA stalls, regional timing, and nonlinear mixing remain approximate.

use std::collections::VecDeque;

const CPU_CLOCK_HZ: u64 = 1_789_773;
const AUDIO_QUEUE_LIMIT: usize = 8_192;

const LENGTH_TABLE: [u8; 32] = [
    10, 254, 20,  2, 40,  4, 80,  6, 160,  8, 60, 10, 14, 12, 26, 14,
    12, 16, 24, 18, 48, 20, 96, 22, 192, 24, 72, 26, 16, 28, 32, 30,
];

/// Computes the pulse sweep unit's 11-bit target, including pulse 1's extra
/// subtraction in negate mode. This combinational target also feeds the channel
/// mute comparator when sweep updates are disabled or the shift count is zero.
#[inline]
fn pulse_sweep_target(period: u16, sweep: u8, channel: usize) -> u16 {
    let change = period >> (sweep & 7);
    if sweep & 0x08 != 0 {
        // The hardware adder clamps a negative result to zero. Wrapping
        // subtraction would turn -1 into 0xFFFF and incorrectly mute a
        // pulse when negate mode is selected with a zero shift count.
        period.saturating_sub(change).saturating_sub(u16::from(channel == 0))
    } else {
        period.saturating_add(change)
    }
}

/// Clocks one NES envelope divider/decay unit from a quarter-frame event.
///
/// The pulse and noise channels share this exact state machine. Constant-volume
/// mode only changes the mixer input; it must not stop the envelope itself.
#[inline]
fn clock_envelope(start: &mut bool, divider: &mut u8, decay: &mut u8, control: u8) {
    if *start {
        *start = false;
        *decay = 15;
        *divider = control & 0x0F;
    } else if *divider == 0 {
        *divider = control & 0x0F;
        if *decay > 0 {
            *decay -= 1;
        } else if control & 0x20 != 0 {
            *decay = 15;
        }
    } else {
        *divider -= 1;
    }
}

/// A slot in the currently approximated DMC sample-fetch sequence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) enum DmcDmaPhase {
    /// The CPU is halted while its current read address remains on the bus.
    Halt,
    /// A repeated read of the held CPU address.
    Dummy,
    /// The additional alignment read used by the modeled reload sequence.
    Align,
    /// The DMC reads the sample byte from its programmed memory address.
    Get,
}

/// CPU-visible register state for the NES audio processing unit.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Apu {
    registers: [u8; 0x18],
    enabled_channels: u8,
    length_counters: [u8; 4],
    frame_cycles: u32,
    half_frame_cycles: u32,
    frame_irq: bool,
    frame_irq_inhibit: bool,
    five_step_mode: bool,
    pending_five_step_mode: bool,
    // $4017 resets the frame sequencer after a hardware-delayed 3/4 CPU cycles.
    frame_reset_delay: u8,
    frame_reset_pending: bool,
    pulse_timer_counter: [u16; 2],
    pulse_sequence: [u8; 2],
    triangle_timer_counter: u16,
    triangle_sequence: u8,
    triangle_has_clocked: bool,
    noise_timer_counter: u16,
    noise_shift: u16,
    cpu_cycle_odd: bool,
    quarter_frame_cycles: u32,
    pulse_envelope_start: [bool; 2],
    pulse_envelope_divider: [u8; 2],
    pulse_envelope_decay: [u8; 2],
    noise_envelope_start: bool,
    noise_envelope_divider: u8,
    noise_envelope_decay: u8,
    pulse_sweep_divider: [u8; 2],
    pulse_sweep_reload: [bool; 2],
    triangle_linear_counter: u8,
    triangle_reload_flag: bool,
    dmc_irq: bool,
    dmc_enabled: bool,
    dmc_bytes_remaining: u16,
    // The first fetch after $4015/restart uses the shorter DMC load sequence.
    dmc_initial_fetch: bool,
    /// CPU cycles remaining before a newly scheduled DMC request may attempt HALT.
    dmc_request_delay: u8,
    dmc_current_address: u16,
    dmc_sample_buffer: Option<u8>,
    dmc_shift_register: u8,
    dmc_bits_remaining: u8,
    dmc_silence: bool,
    dmc_timer_counter: u16,
    dmc_output_level: u8,
    sample_rate: u32,
    sample_phase: u64,
    // One-pole reconstruction filter applied at the host PCM rate to soften aliasing.
    pcm_low_pass: f32,
    audio_samples: VecDeque<f32>,
}

impl Default for Apu {
    fn default() -> Self {
        Self {
            registers: [0; 0x18],
            enabled_channels: 0,
            length_counters: [0; 4],
            frame_cycles: 0,
            half_frame_cycles: 0,
            frame_irq: false,
            frame_irq_inhibit: false,
            five_step_mode: false,
            pending_five_step_mode: false,
            frame_reset_delay: 0,
            frame_reset_pending: false,
            pulse_timer_counter: [0; 2],
            pulse_sequence: [0; 2],
            triangle_timer_counter: 0,
            triangle_sequence: 0,
            triangle_has_clocked: false,
            noise_timer_counter: 0,
            noise_shift: 0,
            cpu_cycle_odd: false,
            quarter_frame_cycles: 0,
            pulse_envelope_start: [false; 2],
            pulse_envelope_divider: [0; 2],
            pulse_envelope_decay: [0; 2],
            noise_envelope_start: false,
            noise_envelope_divider: 0,
            noise_envelope_decay: 0,
            pulse_sweep_divider: [0; 2],
            pulse_sweep_reload: [false; 2],
            triangle_linear_counter: 0,
            triangle_reload_flag: false,
            dmc_irq: false,
            dmc_enabled: false,
            dmc_bytes_remaining: 0,
            dmc_initial_fetch: false,
            dmc_request_delay: 0,
            dmc_current_address: 0,
            dmc_sample_buffer: None,
            dmc_shift_register: 0,
            dmc_bits_remaining: 8,
            dmc_silence: true,
            dmc_timer_counter: 0,
            dmc_output_level: 0,
            sample_rate: 44_100,
            sample_phase: 0,
            pcm_low_pass: 0.0,
            audio_samples: VecDeque::with_capacity(AUDIO_QUEUE_LIMIT),
        }
    }
}

impl Apu {
    /// Creates an APU register model with all channels disabled.
    pub fn new() -> Self { Self::default() }

    /// Creates the APU in the state observed when the CPU begins executing after power-on.
    ///
    /// The 2A03 behaves as though $00 was written to $4017 roughly ten CPU clocks
    /// before the first instruction. The four-cycle sequencer-reset delay has
    /// therefore elapsed, leaving approximately six clocks in the four-step mode.
    /// The CPU/APU half-cycle phase is not fixed by this approximation; keep the
    /// neutral even baseline until the CPU reset sequencer supplies an exact phase.
    pub fn power_on() -> Self {
        let mut apu = Self::default();
        apu.registers[0x17] = 0x00;
        apu.frame_cycles = 6;
        apu
    }

    /// Applies the APU portion of a console reset while retaining the last $4017 mode.
    ///
    /// Reset silences the channels and clears pending IRQ/DMC state. The frame
    /// sequencer restarts as though the last $4017 value had been written during
    /// the reset interval, with its startup delay already elapsed at CPU entry.
    pub fn reset(&mut self) {
        let sample_rate = self.sample_rate;
        let frame_counter = self.registers[0x17];
        // The triangle linear-counter control register is not cleared by the
        // 2A03 reset sequence. In particular, its control/halt bit continues
        // to inhibit triangle length-counter clocks across a console reset.
        let triangle_control = self.registers[0x08];
        // The triangle length counter is not cleared by reset, unlike the
        // pulse and noise counters. Keep its live count as well as $4008.
        let triangle_length_counter = self.length_counters[2];
        *self = Self::default();
        let _ = self.set_sample_rate(sample_rate);
        self.registers[0x08] = triangle_control;
        self.length_counters[2] = triangle_length_counter;
        self.registers[0x17] = frame_counter;
        self.five_step_mode = frame_counter & 0x80 != 0;
        self.frame_irq_inhibit = frame_counter & 0x40 != 0;
        self.frame_cycles = 6;
    }


    /// Configures the PCM output rate; accepted rates are 8 kHz through 192 kHz.
    ///
    /// Changing the rate resets the fractional resampling phase and discards queued
    /// samples so the next batch has one consistent rate.
    pub fn set_sample_rate(&mut self, sample_rate: u32) -> bool {
        if !(8_000..=192_000).contains(&sample_rate) {
            return false;
        }
        // Reapplying the active rate must not discard samples already queued for
        // playback; only an actual rate change invalidates the resampling phase.
        if sample_rate == self.sample_rate {
            return true;
        }
        self.sample_rate = sample_rate;
        self.sample_phase = 0;
        self.pcm_low_pass = 0.0;
        self.audio_samples.clear();
        true
    }

    /// Returns the configured PCM output sample rate in samples per second.
    pub fn sample_rate(&self) -> u32 { self.sample_rate }

    /// Removes and returns all queued mono PCM samples in playback order.
    pub fn drain_audio_samples(&mut self) -> Vec<f32> {
        self.audio_samples.drain(..).collect()
    }

    /// Writes a register in the $4000-$4017 range.
    ///
    /// $4014 and $4016 are owned by DMA and controllers. DMC sample fetches are
    /// exposed to the bus as requests; the timing model is approximate.
    pub fn write(&mut self, address: u16, value: u8) {
        if !(0x4000..=0x4017).contains(&address) { return; }
        if address == 0x4015 {
            self.enabled_channels = value & 0x0F;
            self.dmc_irq = false;
            self.dmc_enabled = value & 0x10 != 0;
            if !self.dmc_enabled {
                self.dmc_bytes_remaining = 0;
                self.dmc_request_delay = 0;
            } else if self.dmc_bytes_remaining == 0 {
                self.restart_dmc_sample();
            }
            for (channel, counter) in self.length_counters.iter_mut().enumerate() {
                if self.enabled_channels & (1 << channel) == 0 {
                    *counter = 0;
                }
            }
            self.registers[(address - 0x4000) as usize] = value;
        } else if address == 0x4010 {
            self.registers[(address - 0x4000) as usize] = value;
            if value & 0x80 == 0 { self.dmc_irq = false; }
        } else if address == 0x4011 {
            self.registers[(address - 0x4000) as usize] = value;
            self.dmc_output_level = value & 0x7F;
        } else if address == 0x4017 {
            self.registers[(address - 0x4000) as usize] = value;
            self.frame_irq_inhibit = value & 0x40 != 0;
            self.pending_five_step_mode = value & 0x80 != 0;
            if self.frame_irq_inhibit { self.frame_irq = false; }
            // IRQ inhibition is immediate; the frame-sequencer reset is delayed.
            self.frame_reset_delay = if self.cpu_cycle_odd { 3 } else { 4 };
            self.frame_reset_pending = true;
        } else if address != 0x4014 && address != 0x4016 {
            self.registers[(address - 0x4000) as usize] = value;
            let channel = match address {
                0x4003 => Some(0),
                0x4007 => Some(1),
                0x400B => Some(2),
                0x400F => Some(3),
                _ => None,
            };
            if address == 0x4001 { self.pulse_sweep_reload[0] = true; }
            if address == 0x4005 { self.pulse_sweep_reload[1] = true; }
            if address == 0x400F { self.noise_envelope_start = true; }
            if let Some(channel) = channel {
                if self.enabled_channels & (1 << channel) != 0 {
                    self.length_counters[channel] = LENGTH_TABLE[(value >> 3) as usize];
                }
                match channel {
                    0 | 1 => {
                        // Writing the high timer register restarts the pulse duty
                        // sequencer at its first step, as on the 2A03.
                        self.pulse_sequence[channel] = 0;
                        self.pulse_envelope_start[channel] = true;
                    }
                    2 => self.triangle_reload_flag = true,
                    _ => {},
                }
            }
        }
    }

    /// Returns whether DMC needs per-cycle CPU-bus sample-fetch servicing.
    pub(crate) fn needs_dmc_bus_service(&self) -> bool {
        self.dmc_enabled && self.dmc_bytes_remaining > 0
    }

    /// Advances oscillator timers and the frame sequencer in CPU-cycle-sized steps.
    /// The $4017 reset delay is modelled; individual oscillator and regional timings remain approximate.
    pub fn tick_cpu_cycles(&mut self, cycles: u32) {
        // A zero-length tick must be a true no-op: even power-on initialization
        // belongs to the first elapsed CPU cycle, not to an empty call.
        if cycles == 0 { return; }
        const FOUR_STEP_PERIOD: u32 = 29_830;
        const FIVE_STEP_PERIOD: u32 = 37_282;
        const HALF_FRAME_PERIOD: u32 = 14_913;
        const NOISE_PERIODS: [u16; 16] = [4, 8, 16, 32, 64, 96, 128, 160, 202, 254, 380, 508, 762, 1016, 2034, 4068];
        const DMC_PERIODS: [u16; 16] = [428, 380, 340, 320, 286, 254, 226, 214, 190, 160, 142, 128, 106,  84,  72,  54];
        if self.noise_shift == 0 { self.noise_shift = 1; }
        for _ in 0..cycles {
            self.dmc_request_delay = self.dmc_request_delay.saturating_sub(1);
            // Pulse/noise timers are clocked on alternating CPU cycles; triangle runs each cycle.
            if !self.cpu_cycle_odd {
                for channel in 0..2 {
                    let register = channel * 4;
                    let period = u16::from(self.registers[register + 2])
                        | (u16::from(self.registers[register + 3] & 7) << 8);
                    if self.pulse_timer_counter[channel] == 0 {
                        self.pulse_timer_counter[channel] = period;
                        self.pulse_sequence[channel] = (self.pulse_sequence[channel] + 1) & 7;
                    } else { self.pulse_timer_counter[channel] -= 1; }
                }
            }
            // Unlike the pulse timers, the noise timer is clocked every CPU cycle.
            // Its period table is already expressed in CPU cycles, so keeping this
            // inside the alternating-cycle pulse block would halve the noise pitch.
            let noise_period = NOISE_PERIODS[(self.registers[0x0E] & 0x0F) as usize];
            if self.noise_timer_counter == 0 {
                self.noise_timer_counter = noise_period.saturating_sub(1);
                let tap = if self.registers[0x0E] & 0x80 != 0 { 6 } else { 1 };
                let feedback = (self.noise_shift ^ (self.noise_shift >> tap)) & 1;
                self.noise_shift = (self.noise_shift >> 1) | (feedback << 14);
            } else { self.noise_timer_counter -= 1; }
            let triangle_period = u16::from(self.registers[0x0A])
                | (u16::from(self.registers[0x0B] & 7) << 8);
            if self.triangle_timer_counter == 0 {
                self.triangle_timer_counter = triangle_period;
                if self.length_counters[2] > 0 && self.triangle_linear_counter > 0 {
                    self.triangle_sequence = (self.triangle_sequence + 1) & 31;
                    self.triangle_has_clocked = true;
                }
            } else { self.triangle_timer_counter -= 1; }
            if self.dmc_timer_counter == 0 {
                self.dmc_timer_counter = DMC_PERIODS[(self.registers[0x10] & 0x0F) as usize].saturating_sub(1);
                if !self.dmc_silence {
                    if self.dmc_shift_register & 1 != 0 {
                        if self.dmc_output_level <= 125 { self.dmc_output_level += 2; }
                    } else if self.dmc_output_level >= 2 { self.dmc_output_level -= 2; }
                }
                self.dmc_shift_register >>= 1;
                self.dmc_bits_remaining = self.dmc_bits_remaining.saturating_sub(1);
                if self.dmc_bits_remaining == 0 {
                    self.dmc_bits_remaining = 8;
                    if let Some(sample) = self.dmc_sample_buffer.take() {
                        self.dmc_shift_register = sample;
                        self.dmc_silence = false;
                        // A refill is scheduled for the next PUT phase, not the
                        // same cycle that the output unit consumes this byte.
                        if self.dmc_bytes_remaining > 0 {
                            self.dmc_request_delay = 1;
                        }
                    } else { self.dmc_silence = true; }
                }
            } else { self.dmc_timer_counter -= 1; }
            self.cpu_cycle_odd = !self.cpu_cycle_odd;
            let mut frame_counter_restarted = false;
            if self.frame_reset_pending {
                self.frame_reset_delay = self.frame_reset_delay.saturating_sub(1);
                if self.frame_reset_delay == 0 {
                    self.frame_reset_pending = false;
                    self.five_step_mode = self.pending_five_step_mode;
                    self.frame_cycles = 0;
                    self.half_frame_cycles = 0;
                    self.quarter_frame_cycles = 0;
                    frame_counter_restarted = true;
                    // The reset cycle is the sequence origin, not its first counted cycle.
                    if self.five_step_mode {
                        self.clock_quarter_units_once();
                        self.clock_half_units_once();
                    }
                }
            }
            if !frame_counter_restarted {
                // NTSC landmarks are CPU-cycle positions. The frame IRQ is asserted
                // at 29,828 and 29,829, then the sequence wraps at 29,830.
                // Keeping these events separate preserves the $4017 3/4-cycle jitter.
                self.frame_cycles = self.frame_cycles.saturating_add(1);
                if self.five_step_mode {
                    match self.frame_cycles {
                        7_457 | 22_371 => self.clock_quarter_units_once(),
                        14_913 | 37_281 => {
                            self.clock_quarter_units_once();
                            self.clock_half_units_once();
                        }
                        _ => {}
                    }
                    if self.frame_cycles >= FIVE_STEP_PERIOD {
                        self.frame_cycles = 0;
                    }
                } else {
                    match self.frame_cycles {
                        7_457 | 22_371 => self.clock_quarter_units_once(),
                        14_913 => {
                            self.clock_quarter_units_once();
                            self.clock_half_units_once();
                        }
                        29_828 => {
                            if !self.frame_irq_inhibit { self.frame_irq = true; }
                        }
                        29_829 => {
                            self.clock_quarter_units_once();
                            self.clock_half_units_once();
                            if !self.frame_irq_inhibit { self.frame_irq = true; }
                        }
                        _ => {}
                    }
                    if self.frame_cycles >= FOUR_STEP_PERIOD {
                        if !self.frame_irq_inhibit { self.frame_irq = true; }
                        self.frame_cycles = 0;
                    }
                }
                // Diagnostic phase counters follow the sequencer and pause on reset.
                self.quarter_frame_cycles = self.quarter_frame_cycles.saturating_add(1);
                if self.quarter_frame_cycles >= 7_457 { self.quarter_frame_cycles -= 7_457; }
                self.half_frame_cycles = self.half_frame_cycles.saturating_add(1);
                if self.half_frame_cycles >= HALF_FRAME_PERIOD { self.half_frame_cycles -= HALF_FRAME_PERIOD; }
            }
            // Resample the running hardware mixer against the configured host PCM rate.
            // The bounded queue prevents a frontend that temporarily stops consuming
            // audio from allowing unbounded memory growth.
            self.sample_phase += u64::from(self.sample_rate);
            if self.sample_phase >= CPU_CLOCK_HZ {
                self.sample_phase -= CPU_CLOCK_HZ;
                if self.audio_samples.len() == AUDIO_QUEUE_LIMIT {
                    self.audio_samples.pop_front();
                }
                // A simple output-stage low-pass filter attenuates harsh Nyquist
                // images from the discrete channel sequencers. Keep the public PCM
                // contract unipolar (0..1) while smoothing at the configured host rate.
                let cutoff_hz = 14_000.0_f32.min(self.sample_rate as f32 * 0.45);
                let alpha = 1.0 - (-core::f32::consts::TAU * cutoff_hz / self.sample_rate as f32).exp();
                self.pcm_low_pass += alpha * (self.sample() - self.pcm_low_pass);
                self.audio_samples.push_back(self.pcm_low_pass.clamp(0.0, 1.0));
            }
        }
    }

    /// Applies one quarter-frame clock to envelope and triangle linear-counter units.
    /// Used by the immediate clock accompanying a five-step frame-counter reset.
    fn clock_quarter_units_once(&mut self) {
        for channel in 0..2 {
            let control = self.registers[channel * 4];
            clock_envelope(
                &mut self.pulse_envelope_start[channel],
                &mut self.pulse_envelope_divider[channel],
                &mut self.pulse_envelope_decay[channel],
                control,
            );
        }
        clock_envelope(
            &mut self.noise_envelope_start,
            &mut self.noise_envelope_divider,
            &mut self.noise_envelope_decay,
            self.registers[0x0C],
        );
        let triangle_control = self.registers[0x08];
        if self.triangle_reload_flag {
            self.triangle_linear_counter = triangle_control & 0x7F;
        } else if self.triangle_linear_counter > 0 {
            self.triangle_linear_counter -= 1;
        }
        if triangle_control & 0x80 == 0 { self.triangle_reload_flag = false; }
    }

    /// Applies one half-frame length-counter clock on a five-step reset.
    fn clock_half_units_once(&mut self) {
        for (channel, length_counter) in self.length_counters.iter_mut().enumerate() {
            let halt = match channel {
                0 | 1 => self.registers[if channel == 0 { 0 } else { 4 }] & 0x20 != 0,
                2 => self.registers[0x08] & 0x80 != 0,
                _ => self.registers[0x0C] & 0x20 != 0,
            };
            if !halt && *length_counter > 0 {
                *length_counter -= 1;
            }
        }
        for channel in 0..2 {
            let register = channel * 4;
            let sweep = self.registers[register + 1];
            let shift = sweep & 7;
            let period = u16::from(self.registers[register + 2])
                | (u16::from(self.registers[register + 3] & 7) << 8);
            let target = pulse_sweep_target(period, sweep, channel);
            if sweep & 0x80 != 0 && shift != 0 && self.pulse_sweep_divider[channel] == 0
                && period >= 8 && target <= 0x07FF {
                self.registers[register + 2] = target as u8;
                self.registers[register + 3] = (self.registers[register + 3] & 0xF8) | ((target >> 8) as u8 & 7);
            }
            if self.pulse_sweep_divider[channel] == 0 || self.pulse_sweep_reload[channel] {
                self.pulse_sweep_divider[channel] = (sweep >> 4) & 7;
                self.pulse_sweep_reload[channel] = false;
            } else {
                self.pulse_sweep_divider[channel] -= 1;
            }
        }
    }

    /// Reads APU status at $4015, clearing the frame IRQ flag as a side effect.
    /// Bits 0-3 report nonzero length counters, bit 4 reports DMC bytes remaining,
    /// bit 6 reports and clears frame IRQ, and bit 7 reports DMC IRQ (not cleared by read).
    pub fn read(&mut self, address: u16) -> u8 {
        if address == 0x4015 {
            let mut status = 0;
            for (channel, counter) in self.length_counters.iter().enumerate() {
                if *counter > 0 { status |= 1 << channel; }
            }
            if self.dmc_bytes_remaining > 0 { status |= 0x10; }
            if self.frame_irq { status |= 0x40; }
            if self.dmc_irq { status |= 0x80; }
            self.frame_irq = false;
            status
        } else if (0x4000..=0x4017).contains(&address) {
            self.registers[(address - 0x4000) as usize]
        } else {
            0
        }
    }

    /// Generates one normalized mono sample (0.0..1.0) from current channel states.
    /// The pulse/TND nonlinear mixer is approximate; DMC output is included in the TND path.
    pub fn sample(&self) -> f32 {
        const DUTY: [u8; 4] = [0b0000_0010, 0b0000_0110, 0b0001_1110, 0b1111_1001];
        let mut pulse = 0.0f32;
        for channel in 0..2 {
            let register = channel * 4;
            let period = u16::from(self.registers[register + 2])
                | (u16::from(self.registers[register + 3] & 7) << 8);
            let duty = usize::from(self.registers[register] >> 6);
            let control = self.registers[register];
            let volume = f32::from(if control & 0x10 != 0 { control & 0x0F } else { self.pulse_envelope_decay[channel] });
            let sweep = self.registers[register + 1];
            let target = pulse_sweep_target(period, sweep, channel);
            // The sweep target combinational path mutes a pulse even when the
            // sweep unit is disabled. In particular, shift=0 still computes a
            // target for the mute comparator; gating this check on $4001/$4005
            // enable makes high-period tones audible when the 2A03 mutes them.
            let sweep_muted = period < 8 || target > 0x07FF;
            if self.length_counters[channel] > 0 && period >= 8 && !sweep_muted
                && DUTY[duty] & (1 << self.pulse_sequence[channel]) != 0 {
                pulse += volume;
            }
        }
        let pulse_out = if pulse == 0.0 { 0.0 } else { 95.88 / (8128.0 / pulse + 100.0) };
        let triangle_value = if self.triangle_sequence < 16 { 15 - self.triangle_sequence } else { self.triangle_sequence - 16 };
        // The triangle channel has no volume envelope: when its length or linear
        // counter expires, the sequencer stops but the DAC holds its last level.
        // Keep that held level in the mixer instead of incorrectly forcing silence.
        // The timer period controls how quickly the sequencer advances, not whether
        // the DAC holds a value. Periods 0 and 1 are ultrasonic but still leave
        // the last sequencer value on the triangle output when its counters stop.
        let triangle = if self.triangle_has_clocked { f32::from(triangle_value) } else { 0.0 };
        let noise_control = self.registers[0x0C];
        let noise_volume = if noise_control & 0x10 != 0 {
            noise_control & 0x0F
        } else {
            self.noise_envelope_decay
        };
        let noise = if self.length_counters[3] > 0 && self.noise_shift & 1 == 0 {
            f32::from(noise_volume)
        } else { 0.0 };
        let dmc = f32::from(self.dmc_output_level);
        let tnd_input = triangle / 8227.0 + noise / 12241.0 + dmc / 22638.0;
        let tnd_out = if tnd_input == 0.0 { 0.0 } else { 159.79 / (1.0 / tnd_input + 100.0) };
        (pulse_out + tnd_out).clamp(0.0, 1.0)
    }

    /// Returns whether the approximate frame sequencer currently asserts frame IRQ.
    pub fn frame_irq_pending(&self) -> bool { self.frame_irq }

    /// Returns whether either the frame sequencer or DMC asserts the CPU IRQ line.
    pub fn irq_pending(&self) -> bool { self.frame_irq || self.dmc_irq }

    /// Returns a pending DMC sample-memory read address, if the sample buffer needs data.
    pub fn take_dmc_dma_request(&mut self) -> Option<u16> {
        if self.dmc_sample_buffer.is_none() && self.dmc_bytes_remaining > 0 {
            Some(self.dmc_current_address)
        } else { None }
    }

    /// Host-side register pokes do not represent a clocked CPU write cycle.
    /// Let the next emulated bus slot service the request instead of inventing
    /// two elapsed CPU cycles that the caller did not execute.
    pub(crate) fn bypass_dmc_startup_delay_for_host_write(&mut self) {
        self.dmc_request_delay = 0;
    }

    /// Takes a request only after its hardware scheduling delay has elapsed.
    pub(crate) fn take_dmc_dma_request_for_bus(&mut self) -> Option<u16> {
        if self.dmc_request_delay == 0 {
            self.take_dmc_dma_request()
        } else {
            None
        }
    }

    /// Returns whether the CPU cycle just clocked is a GET phase.
    ///
    /// The APU cycle toggle is reset with the APU and therefore remains aligned
    /// even when the bus keeps its absolute mapper timestamp monotonic on reset.
    pub(crate) const fn dmc_cpu_cycle_is_get(&self) -> bool {
        self.cpu_cycle_odd
    }

    /// Returns whether this request initially targets a GET or PUT cycle.
    /// Initial loads target GET; later buffer refills target PUT. If a write
    /// prevents the halt, the bus retries on every following CPU cycle.
    pub(crate) const fn dmc_dma_halt_target_is_get(&self) -> bool {
        self.dmc_initial_fetch
    }

    /// Returns the bus phases after a successful halt on the supplied CPU phase.
    /// A halt on GET needs no alignment; a halt on PUT needs one extra cycle.
    pub(crate) const fn dmc_dma_sequence(halt_cycle_is_get: bool) -> &'static [DmcDmaPhase] {
        const INITIAL: &[DmcDmaPhase] = &[
            DmcDmaPhase::Halt,
            DmcDmaPhase::Dummy,
            DmcDmaPhase::Get,
        ];
        const RELOAD: &[DmcDmaPhase] = &[
            DmcDmaPhase::Halt,
            DmcDmaPhase::Dummy,
            DmcDmaPhase::Align,
            DmcDmaPhase::Get,
        ];
        if halt_cycle_is_get { INITIAL } else { RELOAD }
    }


    /// Supplies a byte fetched by the bus for the DMC sample buffer.
    pub fn supply_dmc_byte(&mut self, value: u8) {
        if self.dmc_sample_buffer.is_some() || self.dmc_bytes_remaining == 0 { return; }
        self.dmc_sample_buffer = Some(value);
        self.dmc_initial_fetch = false;
        self.dmc_current_address = if self.dmc_current_address == 0xFFFF { 0x8000 } else { self.dmc_current_address + 1 };
        self.dmc_bytes_remaining -= 1;
        if self.dmc_bytes_remaining == 0 {
            if self.registers[0x10] & 0x40 != 0 && self.dmc_enabled {
                // A loop restart is a subsequent buffer refill, not the initial
                // enable-time load. Keep the four-cycle reload classification.
                self.restart_dmc_loop();
            } else if self.registers[0x10] & 0x80 != 0 {
                self.dmc_irq = true;
            }
        }
    }

    fn restart_dmc_sample(&mut self) {
        self.restart_dmc_loop();
        self.dmc_initial_fetch = true;
        // $4015 schedules the initial load for the GET phase in the second
        // following APU cycle (the third or fourth CPU cycle after the write).
        self.dmc_request_delay = 2;
    }

    /// Restarts the programmed sample address and length without changing DMA
    /// classification. Looping samples use a normal four-cycle buffer refill.
    fn restart_dmc_loop(&mut self) {
        self.dmc_current_address = 0xC000 | (u16::from(self.registers[0x12]) << 6);
        self.dmc_bytes_remaining = u16::from(self.registers[0x13]) * 16 + 1;
    }

    /// Returns the current length counter for pulse 1, pulse 2, triangle, or noise (0..3).
    pub fn length_counter(&self, channel: usize) -> Option<u8> {
        self.length_counters.get(channel).copied()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_and_new_apu_start_with_a_valid_pcm_configuration() {
        for mut apu in [Apu::default(), Apu::new()] {
            assert_eq!(apu.sample_rate(), 44_100);
            apu.tick_cpu_cycles(2_000);
            assert!(!apu.drain_audio_samples().is_empty(), "default construction must produce PCM");
        }
    }

    #[test]
    fn pcm_sample_rate_validation_preserves_state_on_rejection_and_resets_queue_on_change() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(2_000);
        assert!(!apu.audio_samples.is_empty());
        let queued = apu.audio_samples.len();
        let phase = apu.sample_phase;

        assert!(!apu.set_sample_rate(7_999));
        assert!(!apu.set_sample_rate(192_001));
        assert_eq!(apu.sample_rate(), 44_100);
        assert_eq!(apu.audio_samples.len(), queued);
        assert_eq!(apu.sample_phase, phase);

        assert!(apu.set_sample_rate(48_000));
        assert_eq!(apu.sample_rate(), 48_000);
        assert!(apu.audio_samples.is_empty());
        assert_eq!(apu.sample_phase, 0);
        assert_eq!(apu.pcm_low_pass, 0.0);
    }

    #[test]
    fn setting_the_current_sample_rate_preserves_queued_audio() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(2_000);
        let queued = apu.audio_samples.len();
        let phase = apu.sample_phase;
        let filter = apu.pcm_low_pass;

        assert!(queued > 0);
        assert!(apu.set_sample_rate(44_100));
        assert_eq!(apu.audio_samples.len(), queued);
        assert_eq!(apu.sample_phase, phase);
        assert_eq!(apu.pcm_low_pass, filter);
    }

    #[test]
    fn zero_cpu_cycles_do_not_mutate_apu_state_or_emit_audio() {
        let mut apu = Apu::new();
        assert_eq!(apu.noise_shift, 0);
        let initial = apu.clone();
        apu.tick_cpu_cycles(0);
        assert_eq!(apu.noise_shift, 0, "the noise LFSR must not initialize without a clock");
        assert_eq!(apu.audio_samples.len(), 0);
        assert_eq!(apu.frame_cycles, initial.frame_cycles);
        assert_eq!(apu.sample_phase, initial.sample_phase);
        assert_eq!(apu.pulse_timer_counter, initial.pulse_timer_counter);
    }

    #[test]
    fn noise_lfsr_uses_distinct_feedback_taps_for_long_and_short_modes() {
        let mut short_mode = Apu::new();
        short_mode.registers[0x0E] = 0x00; // Tap bit 1.
        short_mode.noise_shift = 0b10;
        short_mode.noise_timer_counter = 0;
        short_mode.tick_cpu_cycles(1);

        let mut long_mode = Apu::new();
        long_mode.registers[0x0E] = 0x80; // Tap bit 6.
        long_mode.noise_shift = 0b10;
        long_mode.noise_timer_counter = 0;
        long_mode.tick_cpu_cycles(1);

        assert_eq!(short_mode.noise_shift, 0x4001,
            "short mode XORs bit 0 with bit 1 before shifting");
        assert_eq!(long_mode.noise_shift, 0x0001,
            "long mode XORs bit 0 with bit 6 before shifting");
    }

    #[test]
    fn noise_timer_honors_every_ntsc_period_table_entry() {
        const PERIODS: [u16; 16] = [
            4, 8, 16, 32, 64, 96, 128, 160,
            202, 254, 380, 508, 762, 1016, 2034, 4068,
        ];
        for (index, period) in PERIODS.into_iter().enumerate() {
            let mut apu = Apu::new();
            apu.registers[0x0E] = index as u8;
            apu.noise_shift = 1;
            // Start one tick before expiry so the first LFSR step is exactly
            // the selected period away, independent of the power-on zero state.
            apu.noise_timer_counter = period - 1;
            apu.tick_cpu_cycles(u32::from(period - 1));
            assert_eq!(apu.noise_shift, 1, "period {period} expired too early");
            apu.tick_cpu_cycles(1);
            assert_ne!(apu.noise_shift, 1, "period {period} failed to clock the LFSR");
        }
    }

    #[test]
    fn noise_timer_clocks_each_cpu_cycle_instead_of_alternating_cycles() {
        let mut apu = Apu::new();
        apu.registers[0x0E] = 0; // Noise period table entry = 4 CPU cycles.
        apu.noise_shift = 1;
        apu.noise_timer_counter = 0;

        apu.tick_cpu_cycles(1);
        let first_shift = apu.noise_shift;
        assert_ne!(first_shift, 1, "the initial timer expiration advances the LFSR");

        apu.tick_cpu_cycles(3);
        assert_eq!(apu.noise_shift, first_shift, "the timer waits three cycles after reload");

        apu.tick_cpu_cycles(1);
        assert_ne!(apu.noise_shift, first_shift, "the next LFSR step occurs after four CPU cycles");
    }

    #[test]
    fn frame_counter_write_resets_sequencer_after_hardware_delay() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(20);
        assert_eq!(apu.frame_cycles, 20);

        apu.write(0x4017, 0x80); // Five-step mode; reset is not immediate.
        assert!(apu.frame_reset_pending);
        assert!(!apu.five_step_mode, "the mode switch waits for the delayed reset");
        assert_eq!(apu.frame_cycles, 20);
        let delay = u32::from(apu.frame_reset_delay);
        apu.tick_cpu_cycles(delay - 1);
        assert!(apu.frame_reset_pending);
        apu.tick_cpu_cycles(1);
        assert!(!apu.frame_reset_pending);
        assert!(apu.five_step_mode, "the pending mode takes effect with the reset");
        assert_eq!(apu.frame_cycles, 0, "the reset cycle is the sequence origin");
        assert_eq!(apu.half_frame_cycles, 0);
        assert_eq!(apu.quarter_frame_cycles, 0);
    }

    #[test]
    fn frame_counter_reset_delay_tracks_cpu_cycle_parity() {
        let mut even = Apu::new();
        even.write(0x4017, 0x80);
        assert_eq!(even.frame_reset_delay, 4);

        let mut odd = Apu::new();
        odd.tick_cpu_cycles(1);
        odd.write(0x4017, 0x80);
        assert_eq!(odd.frame_reset_delay, 3);
    }

    #[test]
    fn frame_irq_timing_preserves_three_vs_four_cycle_reset_jitter() {
        let mut three_cycle = Apu::new();
        three_cycle.cpu_cycle_odd = true;
        three_cycle.write(0x4017, 0x00);
        assert_eq!(three_cycle.frame_reset_delay, 3);
        three_cycle.tick_cpu_cycles(29_831);
        assert!(three_cycle.frame_irq_pending(),
            "the three-cycle reset reaches the 29,828 IRQ landmark on this read");

        let mut four_cycle = Apu::new();
        four_cycle.cpu_cycle_odd = false;
        four_cycle.write(0x4017, 0x00);
        assert_eq!(four_cycle.frame_reset_delay, 4);
        four_cycle.tick_cpu_cycles(29_831);
        assert!(!four_cycle.frame_irq_pending(),
            "the four-cycle reset is still one cycle before the IRQ landmark");
        four_cycle.tick_cpu_cycles(1);
        assert!(four_cycle.frame_irq_pending());
    }

    #[test]
    fn frame_counter_reset_occurs_on_exact_final_delay_cycle() {
        let mut apu = Apu::new();
        apu.frame_cycles = 321;
        apu.write(0x4017, 0x80);
        let delay = u32::from(apu.frame_reset_delay);

        apu.tick_cpu_cycles(delay - 1);
        assert!(apu.frame_reset_pending);
        assert_eq!(apu.frame_cycles, 321 + delay - 1, "phase must not reset early");

        apu.tick_cpu_cycles(1);
        assert!(!apu.frame_reset_pending);
        assert!(apu.five_step_mode);
        assert_eq!(apu.frame_cycles, 0, "the reset cycle is the sequence origin");
    }

    #[test]
    fn frame_irq_inhibit_clears_irq_before_delayed_sequencer_reset() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.frame_cycles = 123;
        apu.write(0x4017, 0x40);

        assert!(!apu.frame_irq, "IRQ inhibit takes effect on the register write");
        assert!(apu.frame_reset_pending, "sequencer reset remains delayed");
        assert_eq!(apu.frame_cycles, 123, "frame phase is preserved until reset");
    }

    #[test]
    fn replacing_frame_counter_write_restarts_the_pending_delay() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x80);
        apu.tick_cpu_cycles(2);
        apu.write(0x4017, 0x00);

        assert!(apu.frame_reset_pending);
        assert!(!apu.pending_five_step_mode);
        assert_eq!(apu.frame_reset_delay, if apu.cpu_cycle_odd { 3 } else { 4 });
        let delay = u32::from(apu.frame_reset_delay);
        apu.tick_cpu_cycles(delay);
        assert!(!apu.five_step_mode, "the most recent write wins");
        assert!(!apu.frame_reset_pending);
    }

    #[test]
    fn five_step_reset_clocks_envelopes_and_length_units_immediately() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x09); // Enable pulse 1 and noise.
        apu.write(0x4000, 0x00); // Pulse envelope, period zero.
        apu.write(0x4001, 0x81); // Enable pulse sweep with shift one.
        apu.write(0x4002, 0x20); // Timer period 32.
        apu.write(0x4003, 0xF8); // Reload pulse length.
        apu.write(0x400C, 0x00); // Noise envelope, period zero.
        apu.write(0x400F, 0xF8); // Reload noise length and restart envelope.
        let pulse_length = apu.length_counters[0];
        let noise_length = apu.length_counters[3];

        apu.write(0x4017, 0x80);
        let reset_delay = u32::from(apu.frame_reset_delay);
        apu.tick_cpu_cycles(reset_delay);

        assert_eq!(apu.pulse_envelope_decay[0], 15);
        assert_eq!(apu.noise_envelope_decay, 15);
        assert_eq!(apu.length_counters[0], pulse_length - 1);
        assert_eq!(apu.length_counters[3], noise_length - 1);
        assert_eq!(apu.read(0x4002), 0x30, "five-step reset also clocks pulse sweep");
    }

    #[test]
    fn reading_status_clears_frame_irq_without_disabling_the_sequencer() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x00); // Four-step mode, frame IRQ enabled.
        apu.tick_cpu_cycles(29_834);

        assert_ne!(apu.read(0x4015) & 0x40, 0, "frame IRQ should be observable in $4015");
        assert_eq!(apu.read(0x4015) & 0x40, 0, "reading $4015 acknowledges frame IRQ");
        assert!(!apu.irq_pending(), "the acknowledged frame IRQ should release the IRQ line");
    }

    #[test]
    fn setting_frame_irq_inhibit_clears_a_pending_frame_irq() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x00);
        apu.tick_cpu_cycles(29_834);
        assert!(apu.irq_pending());

        apu.write(0x4017, 0x40); // Inhibit and acknowledge frame IRQ.
        assert_eq!(apu.read(0x4015) & 0x40, 0);
        assert!(!apu.irq_pending());
    }


    use super::*;

    #[test]
    fn dmc_rate_13_clocks_output_every_84_cpu_cycles() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x0D);
        apu.dmc_silence = false;
        apu.dmc_shift_register = 0xFF;
        apu.dmc_bits_remaining = 8;

        apu.tick_cpu_cycles(1);
        assert_eq!(apu.dmc_bits_remaining, 7);
        apu.tick_cpu_cycles(83);
        assert_eq!(apu.dmc_bits_remaining, 7, "rate 13 must not clock before 84 cycles");
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.dmc_bits_remaining, 6, "rate 13 clocks on the 84th CPU cycle");
    }

    #[test]
    fn dmc_dma_sequences_expose_halt_dummy_alignment_and_sample_get_slots() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0x00);
        apu.write(0x4013, 0x01);
        apu.write(0x4015, 0x10);

        assert!(apu.dmc_dma_halt_target_is_get());
        assert_eq!(Apu::dmc_dma_sequence(true), &[
            DmcDmaPhase::Halt,
            DmcDmaPhase::Dummy,
            DmcDmaPhase::Get,
        ]);
        assert_eq!(Apu::dmc_dma_sequence(false), &[
            DmcDmaPhase::Halt,
            DmcDmaPhase::Dummy,
            DmcDmaPhase::Align,
            DmcDmaPhase::Get,
        ]);

        apu.supply_dmc_byte(0xA5);
        assert!(!apu.dmc_dma_halt_target_is_get());
    }

    #[test]
    fn dmc_initial_load_waits_two_cycles_and_targets_get_while_refills_target_put() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0x00);
        apu.write(0x4013, 0x01);
        apu.write(0x4015, 0x10);

        assert_eq!(apu.take_dmc_dma_request_for_bus(), None,
            "the initial load must not halt immediately after $4015");
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), None);
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), Some(0xC000));
        assert!(apu.dmc_dma_halt_target_is_get());

        apu.supply_dmc_byte(0xA5);
        assert!(!apu.dmc_dma_halt_target_is_get(),
            "subsequent sample-buffer refills target PUT rather than GET");
    }

    #[test]
    fn dmc_registers_control_sample_address_length_and_irq() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x80);
        apu.write(0x4012, 0x03);
        apu.write(0x4013, 0x00); // One byte.
        apu.write(0x4015, 0x10);
        assert_eq!(apu.read(0x4015) & 0x10, 0x10);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC0C0));
        apu.supply_dmc_byte(0xA5);
        assert_eq!(apu.read(0x4015) & 0x10, 0);
        assert_ne!(apu.read(0x4015) & 0x80, 0);
        assert!(apu.irq_pending());
        apu.write(0x4015, 0x00);
        assert!(!apu.irq_pending());
    }

    #[test]
    fn dmc_disable_clears_remaining_bytes_and_write_acknowledges_irq() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x80); // Enable terminal DMC IRQ.
        apu.write(0x4012, 0x01);
        apu.write(0x4013, 0x00); // One byte, then terminal IRQ.
        apu.write(0x4015, 0x10);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC040));
        apu.supply_dmc_byte(0x55);
        assert_eq!(apu.read(0x4015) & 0x10, 0);
        assert!(apu.irq_pending());
        apu.write(0x4015, 0x00);
        assert_eq!(apu.read(0x4015) & 0x10, 0);
        assert_eq!(apu.take_dmc_dma_request(), None);
        assert!(!apu.irq_pending(), "writing $4015 acknowledges DMC IRQ");

        apu.write(0x4010, 0x00); // No IRQ; restart a longer sample.
        apu.write(0x4013, 0x02);
        apu.write(0x4015, 0x10);
        assert_ne!(apu.read(0x4015) & 0x10, 0);
        apu.write(0x4015, 0x00);
        assert_eq!(apu.read(0x4015) & 0x10, 0);
        assert_eq!(apu.take_dmc_dma_request(), None);
    }

    #[test]
    fn dmc_stays_silent_until_a_sample_byte_reaches_the_shift_register() {
        let mut apu = Apu::new();
        apu.write(0x4011, 64);
        apu.write(0x4010, 0x0F);
        apu.write(0x4013, 0);
        apu.write(0x4015, 0x10);
        apu.supply_dmc_byte(0xFF);
        let initial = apu.sample();
        apu.tick_cpu_cycles(8 * 54);
        assert_eq!(apu.sample(), initial, "silent startup must not pull the DAC down");
        apu.tick_cpu_cycles(8 * 54);
        assert!(apu.sample() > initial, "loaded sample bits should now affect the DAC");
    }

    #[test]
    fn dmc_delta_unit_changes_dac_level_from_sample_bits() {
        let mut apu = Apu::new();
        apu.write(0x4011, 64);
        apu.write(0x4010, 0x0F); // Fastest DMC timer.
        apu.write(0x4012, 0);
        apu.write(0x4013, 0);
        apu.write(0x4015, 0x10);
        apu.supply_dmc_byte(0xFF);
        let before = apu.sample();
        // The first eight timer clocks finish the current (silent) shift unit;
        // the following eight clocks consume the newly loaded sample byte.
        apu.tick_cpu_cycles(16 * 54);
        let after = apu.sample();
        assert!(after > before, "eight one-bits should raise the 7-bit DMC DAC");
        assert!(after <= 1.0);
    }

    #[test]
    fn dmc_address_wraps_from_ffff_to_8000() {
        let mut apu = Apu::new();
        apu.dmc_current_address = 0xFFFF;
        apu.dmc_bytes_remaining = 2;
        apu.supply_dmc_byte(0);
        assert_eq!(apu.dmc_current_address, 0x8000);
        assert_eq!(apu.dmc_bytes_remaining, 1);
        assert_eq!(apu.take_dmc_dma_request(), None);
        apu.dmc_sample_buffer = None;
        assert_eq!(apu.take_dmc_dma_request(), Some(0x8000));
    }

    #[test]
    fn dmc_loop_refill_targets_put_and_reenable_schedules_a_new_initial_load() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x40); // Loop, IRQ disabled.
        apu.write(0x4012, 0x02);
        apu.write(0x4013, 0x00); // One-byte sample.
        apu.write(0x4015, 0x10);

        assert_eq!(apu.take_dmc_dma_request_for_bus(), None);
        apu.tick_cpu_cycles(2);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), Some(0xC080));
        assert!(apu.dmc_dma_halt_target_is_get());
        apu.supply_dmc_byte(0x5A);
        assert!(!apu.dmc_dma_halt_target_is_get(),
            "the looped sample's next fetch targets PUT, not the initial GET phase");

        apu.tick_cpu_cycles(4_000);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), Some(0xC080));
        assert!(!apu.dmc_dma_halt_target_is_get(),
            "loop restart must preserve the reload classification");

        apu.write(0x4015, 0x00);
        apu.write(0x4015, 0x10);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), None);
        apu.tick_cpu_cycles(2);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), Some(0xC080));
        assert!(apu.dmc_dma_halt_target_is_get(),
            "disabling and enabling DMC starts a new delayed initial load");
    }

    #[test]
    fn dmc_loop_restarts_sample_and_output_level_is_mixed() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x40); // Loop, IRQ disabled.
        apu.write(0x4011, 64);
        apu.write(0x4012, 0x02);
        apu.write(0x4013, 0x00); // One-byte sample.
        apu.write(0x4015, 0x10);
        assert!(apu.sample() > 0.0);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC080));
        apu.supply_dmc_byte(0x5A);
        assert_eq!(apu.take_dmc_dma_request(), None, "sample buffer is occupied until shifted");
        apu.tick_cpu_cycles(4_000);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC080), "loop mode restarts the one-byte sample");
        assert!(!apu.irq_pending());
    }

    #[test]
    fn triangle_sequencer_holds_phase_when_length_counter_is_zero() {
        let mut apu = Apu::new();
        apu.triangle_sequence = 11;
        apu.triangle_linear_counter = 7;
        apu.triangle_timer_counter = 0;
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.triangle_sequence, 11);
    }

    #[test]
    fn triangle_sequencer_requires_both_length_and_linear_counters() {
        let mut apu = Apu::new();
        apu.triangle_sequence = 11;
        apu.triangle_linear_counter = 7;
        apu.length_counters[2] = 1;
        apu.triangle_timer_counter = 0;
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.triangle_sequence, 12);

        apu.triangle_sequence = 12;
        apu.triangle_linear_counter = 0;
        apu.triangle_timer_counter = 0;
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.triangle_sequence, 12);
    }

    #[test]
    fn stores_channel_registers_and_frame_counter() {
        let mut apu = Apu::new();
        apu.write(0x4000, 0xBF);
        apu.write(0x4003, 0xF8);
        apu.write(0x4017, 0xC0);
        assert_eq!(apu.read(0x4000), 0xBF);
        assert_eq!(apu.read(0x4003), 0xF8);
        assert_eq!(apu.read(0x4017), 0xC0);
    }

    #[test]
    fn status_reports_enabled_length_counters_and_disable_clears_them() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x0F);
        apu.write(0x4003, 0xF8); // length table index 31 -> 30
        apu.write(0x4007, 0x08); // length table index 1 -> 254
        assert_eq!(apu.length_counter(0), Some(30));
        assert_eq!(apu.length_counter(1), Some(254));
        assert_eq!(apu.read(0x4015) & 0x0F, 0x03);
        apu.write(0x4015, 0x02);
        assert_eq!(apu.length_counter(0), Some(0));
        assert_eq!(apu.read(0x4015) & 0x0F, 0x02);
    }

    #[test]
    fn half_frame_clocks_decrement_unhalted_length_counters() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(14_913);
        assert_eq!(apu.length_counter(0), Some(29));
        apu.write(0x4000, 0x20); // length counter halt
        apu.tick_cpu_cycles(14_913);
        assert_eq!(apu.length_counter(0), Some(29));
    }

    #[test]
    fn four_step_frame_irq_is_raised_cleared_and_can_be_inhibited() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(29_827);
        assert!(!apu.frame_irq_pending());
        apu.tick_cpu_cycles(1);
        assert!(apu.frame_irq_pending(), "frame IRQ begins on NTSC cycle 29,828");
        assert_eq!(apu.read(0x4015) & 0x40, 0x40);
        assert!(!apu.frame_irq_pending());
        apu.tick_cpu_cycles(29_830);
        apu.write(0x4017, 0x40);
        assert!(!apu.frame_irq_pending());
        apu.tick_cpu_cycles(29_830);
        assert!(!apu.frame_irq_pending());
    }

    #[test]
    fn frame_irq_status_read_acknowledges_irq_without_disabling_future_events() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(29_830);
        assert_ne!(apu.read(0x4015) & 0x40, 0);
        assert!(!apu.frame_irq_pending());
        apu.tick_cpu_cycles(29_830);
        assert!(apu.frame_irq_pending());
    }

    #[test]
    fn status_read_clears_frame_irq_but_preserves_dmc_irq_and_channel_state() {
        let mut apu = Apu::new();
        apu.length_counters[0] = 1;
        apu.dmc_bytes_remaining = 1;
        apu.frame_irq = true;
        apu.dmc_irq = true;

        assert_eq!(apu.read(0x4015), 0xD1);
        assert!(!apu.frame_irq_pending());
        assert!(apu.irq_pending(), "DMC IRQ must survive a $4015 status read");
        assert_eq!(apu.read(0x4015) & 0xC0, 0x80);
    }

    #[test]
    fn five_step_mode_does_not_raise_frame_irq() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x80);
        apu.tick_cpu_cycles(18_645);
        assert!(!apu.frame_irq_pending());
    }

    #[test]
    fn sample_is_silent_until_a_pulse_is_enabled_and_has_length() {
        let mut apu = Apu::new();
        assert_eq!(apu.sample(), 0.0);
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x9F); // 50% duty, volume 15
        apu.write(0x4002, 0x20);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(40);
        assert!(apu.sample() > 0.0);
        apu.write(0x4015, 0x00);
        assert_eq!(apu.sample(), 0.0);
    }

    #[test]
    fn triangle_and_noise_registers_contribute_to_audio_output() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x0C);
        apu.write(0x400A, 0x40);
        apu.write(0x400B, 0xF8);
        apu.write(0x400C, 0x1F); // Constant volume keeps the noise audible without waiting for envelope clocks.
        apu.write(0x400E, 0x00);
        apu.write(0x400F, 0xF8);
        apu.tick_cpu_cycles(200);
        assert!(apu.sample() > 0.0);
        apu.write(0x4015, 0x00);
        assert_eq!(apu.sample(), 0.0, "the triangle sequencer never started because its linear counter stayed at zero");
    }

    #[test]
    fn pulse_envelope_decays_and_constant_volume_bypasses_envelope() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x00); // Envelope decay, period zero.
        apu.write(0x4002, 0x20);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(7_457);
        let decaying = apu.sample();
        apu.write(0x4000, 0x1F); // Constant volume 15.
        let constant = apu.sample();
        assert!(constant >= decaying);
    }

    #[test]
    fn pulse_and_noise_envelopes_share_exact_start_divider_and_loop_timing() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x09); // Enable pulse 1 and noise.
        apu.write(0x4000, 0x02); // Envelope period 2, no loop.
        apu.write(0x4003, 0xF8); // Restart pulse envelope.
        apu.write(0x400C, 0x02); // Same envelope period for noise.
        apu.write(0x400F, 0xF8); // Restart noise envelope.

        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 15);
        assert_eq!(apu.pulse_envelope_divider[0], 2);
        assert_eq!(apu.noise_envelope_decay, 15);
        assert_eq!(apu.noise_envelope_divider, 2);

        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 15);
        assert_eq!(apu.pulse_envelope_divider[0], 1);
        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 15);
        assert_eq!(apu.pulse_envelope_divider[0], 0);
        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 14);
        assert_eq!(apu.pulse_envelope_divider[0], 2);
        assert_eq!(apu.noise_envelope_decay, 14);

        // Constant-volume selection does not freeze the hidden envelope state.
        apu.write(0x4000, 0x12);
        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 14);
        apu.clock_quarter_units_once();
        apu.clock_quarter_units_once();
        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 13);

        // Looping reloads the decay level only after it has reached zero.
        apu.pulse_envelope_decay[0] = 0;
        apu.pulse_envelope_divider[0] = 0;
        apu.write(0x4000, 0x32); // Loop enabled, period 2.
        apu.clock_quarter_units_once();
        assert_eq!(apu.pulse_envelope_decay[0], 15);
        assert_eq!(apu.pulse_envelope_divider[0], 2);
    }

    #[test]
    fn triangle_linear_counter_must_be_loaded_before_output() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x04);
        apu.write(0x4008, 0x00);
        apu.write(0x400A, 0x40);
        apu.write(0x400B, 0xF8);
        apu.tick_cpu_cycles(100);
        assert_eq!(apu.sample(), 0.0);
        apu.write(0x4008, 0x80 | 0x7F);
        apu.write(0x400B, 0xF8);
        apu.tick_cpu_cycles(7_457);
        assert!(apu.sample() > 0.0);
    }

    #[test]
    fn enabled_pulse_sweep_updates_timer_at_half_frame() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x9F);
        apu.write(0x4001, 0x81); // Enable sweep, shift by one.
        apu.write(0x4002, 0x20);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(14_913);
        assert_eq!(apu.read(0x4002), 0x30); // 32 + (32 >> 1)
    }

    #[test]
    fn sweep_divider_reloads_to_period_plus_one_half_frames() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x9F);
        apu.write(0x4001, 0x91); // Enable, divider period 1, shift by one.
        apu.write(0x4002, 0x20);
        apu.write(0x4003, 0xF8);

        apu.tick_cpu_cycles(14_913);
        assert_eq!(apu.read(0x4002), 0x30,
            "the initial zero divider clocks the first sweep immediately");

        apu.tick_cpu_cycles(29_830);
        assert_eq!(apu.read(0x4002), 0x48,
            "the next divider expiration applies the second sweep update");

        apu.tick_cpu_cycles(29_830);
        assert_eq!(apu.read(0x4002), 0x6C,
            "period 1 reloads after each expiration and applies the third update");
    }

    #[test]
    fn oscillator_state_is_independent_of_cpu_cycle_batching() {
        let mut whole = Apu::new();
        whole.write(0x4015, 0x0F);
        whole.write(0x4000, 0x9A);
        whole.write(0x4002, 0x35);
        whole.write(0x4003, 0xF8);
        whole.write(0x4008, 0xFF);
        whole.write(0x400A, 0x28);
        whole.write(0x400B, 0xF8);
        whole.write(0x400C, 0x0C);
        whole.write(0x400E, 0x04);
        whole.write(0x400F, 0xF8);
        let mut chunked = whole.clone();
        whole.tick_cpu_cycles(15_000);
        for _ in 0..15 { chunked.tick_cpu_cycles(1_000); }
        assert_eq!(whole.sample(), chunked.sample());
        assert_eq!(whole.pulse_timer_counter, chunked.pulse_timer_counter);
        assert_eq!(whole.pulse_sequence, chunked.pulse_sequence);
        assert_eq!(whole.triangle_timer_counter, chunked.triangle_timer_counter);
        assert_eq!(whole.triangle_sequence, chunked.triangle_sequence);
        assert_eq!(whole.noise_timer_counter, chunked.noise_timer_counter);
        assert_eq!(whole.noise_shift, chunked.noise_shift);
        assert_eq!(whole.dmc_timer_counter, chunked.dmc_timer_counter);
        assert_eq!(whole.dmc_bits_remaining, chunked.dmc_bits_remaining);
        assert_eq!(whole.quarter_frame_cycles, chunked.quarter_frame_cycles);
        assert_eq!(whole.half_frame_cycles, chunked.half_frame_cycles);
        for (whole_counter, chunked_counter) in whole.length_counters.iter().zip(chunked.length_counters.iter()) {
            assert_eq!(whole_counter, chunked_counter);
        }
        assert_eq!(whole.frame_irq_pending(), chunked.frame_irq_pending());
    }

    #[test]
    fn does_not_store_dma_or_controller_strobe_writes() {
        let mut apu = Apu::new();
        apu.write(0x4014, 0x22);
        apu.write(0x4016, 0x01);
        assert_eq!(apu.read(0x4014), 0);
        assert_eq!(apu.read(0x4016), 0);
    }
    #[test]
    fn enabling_frame_irq_inhibit_clears_an_already_pending_irq() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x00);
        apu.tick_cpu_cycles(29_834);
        assert!(apu.frame_irq_pending());
        apu.write(0x4017, 0x40);
        assert!(!apu.frame_irq_pending());
        assert_eq!(apu.read(0x4015) & 0x40, 0);
    }

    #[test]
    fn frame_counter_can_switch_between_four_and_five_step_modes() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x80);
        apu.tick_cpu_cycles(37_281);
        assert!(!apu.frame_irq_pending(), "five-step mode must not assert frame IRQ");
        apu.write(0x4017, 0x00);
        apu.tick_cpu_cycles(29_834);
        assert!(apu.frame_irq_pending(), "four-step mode should resume frame IRQ generation");
    }

}


#[cfg(test)]
mod pcm_output_tests {
    use super::*;

    #[test]
    fn noise_lfsr_uses_the_selected_feedback_tap_and_never_stays_zero() {
        let mut apu = Apu::new();
        apu.noise_shift = 0x0002;
        apu.noise_timer_counter = 0;
        apu.cpu_cycle_odd = false;
        apu.write(0x400E, 0x00); // Long mode: tap bit 1.
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.noise_shift, 0x4001, "bit 0 XOR bit 1 is fed into bit 14");

        apu.noise_shift = 0x0002;
        apu.noise_timer_counter = 0;
        apu.cpu_cycle_odd = false;
        apu.write(0x400E, 0x80); // Short mode: tap bit 6.
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.noise_shift, 0x0001, "bit 0 XOR bit 6 is zero for this seed");

        apu.noise_shift = 0;
        apu.noise_timer_counter = 0;
        apu.cpu_cycle_odd = false;
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.noise_shift, 0x4000, "the LFSR must recover from an invalid all-zero state");
    }

    #[test]
    fn noise_channel_uses_its_own_decay_envelope_and_constant_volume_mode() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x08);
        apu.write(0x400C, 0x00); // Envelope mode, divider period zero.
        apu.write(0x400E, 0x00);
        apu.write(0x400F, 0xF8); // Reload length and restart noise envelope.
        apu.tick_cpu_cycles(14_914); // The second quarter-frame clocks the envelope decay.
        let envelope_level = apu.noise_envelope_decay;
        assert!(envelope_level < 15, "quarter-frame clocks should decay noise volume");
        apu.noise_shift = 0; // Force an audible LFSR output for deterministic mixer assertions.
        let envelope_output = apu.sample();

        apu.write(0x400C, 0x1F); // Constant volume 15.
        let constant_output = apu.sample();
        assert!(constant_output > envelope_output, "constant volume should bypass the quieter decay level");
        assert_eq!(apu.noise_envelope_decay, envelope_level, "constant volume must not overwrite envelope state");
    }

    #[test]
    fn pcm_output_filter_smooths_transitions_and_resets_when_rate_changes() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0xDF);
        apu.write(0x4002, 0x08);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(2_000);
        assert!(apu.pcm_low_pass.is_finite());
        assert!((0.0..=1.0).contains(&apu.pcm_low_pass));

        assert!(apu.set_sample_rate(48_000));
        assert_eq!(apu.pcm_low_pass, 0.0, "changing PCM rate resets filter history");
        assert!(apu.drain_audio_samples().is_empty());
    }

    #[test]
    fn pcm_resampling_produces_expected_frame_sized_batches() {
        let mut apu = Apu::new();
        assert_eq!(apu.sample_rate(), 44_100);
        apu.tick_cpu_cycles(29_781);
        let samples = apu.drain_audio_samples();
        assert!((733..=735).contains(&samples.len()), "unexpected sample count: {}", samples.len());
        assert!(samples.iter().all(|sample| sample.is_finite() && (0.0..=1.0).contains(sample)));
        assert!(apu.drain_audio_samples().is_empty());
    }

    #[test]
    fn pcm_resampling_is_independent_of_cycle_batching() {
        let mut whole = Apu::new();
        let mut chunked = Apu::new();
        for apu in [&mut whole, &mut chunked] {
            apu.write(0x4015, 0x01);
            apu.write(0x4000, 0xDF);
            apu.write(0x4002, 0x30);
            apu.write(0x4003, 0xF8);
        }
        whole.tick_cpu_cycles(50_000);
        for _ in 0..50 { chunked.tick_cpu_cycles(1_000); }
        assert_eq!(whole.drain_audio_samples(), chunked.drain_audio_samples());
    }

    #[test]
    fn pcm_rate_validation_and_queue_bound_are_safe() {
        let mut apu = Apu::new();
        assert!(!apu.set_sample_rate(0));
        assert!(!apu.set_sample_rate(500_000));
        assert!(apu.set_sample_rate(48_000));
        apu.tick_cpu_cycles(1_789_773);
        let samples = apu.drain_audio_samples();
        assert_eq!(samples.len(), AUDIO_QUEUE_LIMIT);
    }
    #[test]
    fn dmc_loop_restarts_sample_without_raising_terminal_irq() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x40); // Loop enabled, IRQ disabled.
        apu.write(0x4012, 0x00); // Start at $C000.
        apu.write(0x4013, 0x00); // One-byte sample.
        apu.write(0x4015, 0x10);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC000));
        apu.supply_dmc_byte(0xA5);
        assert_eq!(apu.dmc_bytes_remaining, 1, "loop mode immediately reloads the one-byte sample length");
        assert_eq!(apu.dmc_current_address, 0xC000, "loop mode restarts from the configured sample address");
        assert!(!apu.dmc_irq, "loop mode without IRQ enable must not raise DMC IRQ");
        apu.dmc_sample_buffer = None;
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC000));
    }

    #[test]
    fn dmc_address_wraps_from_ffff_to_8000_after_a_sample_fetch() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x00);
        apu.write(0x4012, 0xFF);
        apu.write(0x4013, 0xFF);
        apu.write(0x4015, 0x10);
        apu.dmc_current_address = 0xFFFF;
        apu.dmc_bytes_remaining = 2;
        assert_eq!(apu.take_dmc_dma_request(), Some(0xFFFF));
        apu.supply_dmc_byte(0x12);
        assert_eq!(apu.dmc_current_address, 0x8000);
        assert_eq!(apu.dmc_bytes_remaining, 1);
    }

    #[test]
    fn invalid_pcm_rate_does_not_change_active_rate_or_queued_samples() {
        let mut apu = Apu::new();
        assert!(apu.set_sample_rate(48_000));
        apu.tick_cpu_cycles(2_000);
        let queued = apu.audio_samples.len();
        assert!(queued > 0);
        assert!(!apu.set_sample_rate(7_999));
        assert_eq!(apu.sample_rate(), 48_000);
        assert_eq!(apu.audio_samples.len(), queued, "rejected rate must not clear queued PCM");
    }

}


#[cfg(test)]
mod status_irq_regression_tests {
    use super::*;

    #[test]
    fn reading_status_acknowledges_frame_irq_without_clearing_dmc_irq() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.dmc_irq = true;

        assert_eq!(apu.read(0x4015) & 0xC0, 0xC0);
        assert!(!apu.frame_irq, "$4015 read acknowledges the frame IRQ");
        assert!(apu.dmc_irq, "$4015 read must not acknowledge the DMC IRQ");
        assert_eq!(apu.read(0x4015) & 0xC0, 0x80);
    }
}


#[cfg(test)]
mod channel_enable_regression_tests {
    use super::*;

    #[test]
    fn disabling_a_channel_clears_its_length_counter_and_status_bit() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4003, 0xF8); // Load pulse 1 length while enabled.
        assert!(apu.length_counter(0).unwrap() > 0);
        assert_ne!(apu.read(0x4015) & 1, 0);

        apu.write(0x4015, 0x00);
        assert_eq!(apu.length_counter(0), Some(0));
        assert_eq!(apu.read(0x4015) & 1, 0);
    }

    #[test]
    fn dmc_restart_uses_register_encoded_address_and_length() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0x23);
        apu.write(0x4013, 0x04);
        apu.write(0x4015, 0x10);
        assert_eq!(apu.dmc_current_address, 0xC8C0);
        assert_eq!(apu.dmc_bytes_remaining, 65);
    }
}


#[cfg(test)]
mod dmc_address_regression_tests {
    use super::*;

    #[test]
    fn dmc_sample_address_wraps_from_ffff_to_8000() {
        let mut apu = Apu::new();
        apu.dmc_current_address = 0xFFFF;
        apu.dmc_bytes_remaining = 2;
        apu.dmc_sample_buffer = None;

        apu.supply_dmc_byte(0xA5);

        assert_eq!(apu.dmc_sample_buffer, Some(0xA5));
        assert_eq!(apu.dmc_current_address, 0x8000);
        assert_eq!(apu.dmc_bytes_remaining, 1);
    }

    #[test]
    fn looping_dmc_restarts_the_sample_after_the_last_byte() {
        let mut apu = Apu::new();
        apu.registers[0x10] = 0x40; // Loop enabled, IRQ disabled.
        apu.registers[0x12] = 0x04; // $C100.
        apu.registers[0x13] = 0x01; // 17-byte sample.
        apu.dmc_enabled = true;
        apu.dmc_current_address = 0xC110;
        apu.dmc_bytes_remaining = 1;
        apu.dmc_sample_buffer = None;

        apu.supply_dmc_byte(0x7E);

        assert_eq!(apu.dmc_sample_buffer, Some(0x7E));
        assert_eq!(apu.dmc_current_address, 0xC100);
        assert_eq!(apu.dmc_bytes_remaining, 17);
        assert!(!apu.dmc_irq);
    }
}


#[cfg(test)]
mod pulse_output_regression_tests {
    use super::*;

    #[test]
    fn pulse_mute_comparator_uses_target_even_when_sweep_is_disabled() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x5F); // Duty 1, constant volume 15.
        apu.write(0x4001, 0x00); // Sweep disabled, shift count zero.
        apu.write(0x4002, 0x00);
        apu.write(0x4003, 0xFF); // Timer period 0x700: target 0xE00, out of range.
        assert_eq!(apu.sample(), 0.0,
            "pulse channel must be muted when the combinational sweep target exceeds 11 bits, even with sweep disabled");

        apu.write(0x4002, 0xFF);
        apu.write(0x4003, 0x03); // Period 0x3FF; target 0x7FE is valid.
        apu.pulse_sequence[0] = 1; // Duty 1 is low at phase 0 and high at phase 1.
        assert!(apu.sample() > 0.0,
            "a period whose shift-zero target remains in range should still produce pulse output");
    }

    #[test]
    fn negate_sweep_target_clamps_underflow_to_zero_for_mute_comparator() {
        // With shift=0, negate mode is disabled for period updates, but the
        // combinational target still feeds the pulse mute comparator. Pulse 1
        // computes period - period - 1, which the hardware clamps to zero.
        assert_eq!(pulse_sweep_target(0x0400, 0x08, 0), 0);
        assert_eq!(pulse_sweep_target(0x0400, 0x08, 1), 0);

        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x5F); // Duty 1, constant volume 15.
        apu.write(0x4001, 0x08); // Negate set, shift count zero.
        apu.write(0x4002, 0x00);
        apu.write(0x4003, 0xFC); // Period 0x400.
        apu.pulse_sequence[0] = 1;
        assert!(apu.sample() > 0.0,
            "pulse 1 must not be muted by a wrapped negative target");
    }

    #[test]
    fn pulse_output_requires_enabled_nonzero_length_and_valid_period() {
        let mut apu = Apu::new();
        apu.write(0x4000, 0x5F); // Duty 1, constant volume 15.
        apu.write(0x4002, 8);
        apu.write(0x4003, 0xF8); // Length table entry 31.
        assert_eq!(apu.sample(), 0.0, "a pulse with a zero length counter is silent");

        apu.write(0x4015, 0x01);
        apu.write(0x4003, 0xF8);
        apu.pulse_sequence[0] = 1; // Duty 1's first active phase.
        assert!(apu.sample() > 0.0, "an enabled pulse with a valid timer and active duty bit is audible");

        apu.write(0x4015, 0x00);
        assert_eq!(apu.length_counter(0), Some(0));
        assert_eq!(apu.sample(), 0.0, "disabling the pulse channel silences its output");
    }

    #[test]
    fn changing_sample_rate_discards_old_batch_and_resets_filter_phase() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(2_000);
        assert!(!apu.drain_audio_samples().is_empty());
        apu.tick_cpu_cycles(200);
        assert!(!apu.audio_samples.is_empty());

        assert!(apu.set_sample_rate(48_000));
        assert_eq!(apu.sample_rate(), 48_000);
        assert!(apu.audio_samples.is_empty());
        assert_eq!(apu.sample_phase, 0);
        assert_eq!(apu.pcm_low_pass, 0.0);
    }
}


#[cfg(test)]
mod pcm_queue_regressions {
    use super::*;

    #[test]
    fn pcm_queue_drops_oldest_sample_when_capacity_is_reached() {
        let mut apu = Apu::new();
        apu.audio_samples.extend((0..AUDIO_QUEUE_LIMIT).map(|n| n as f32 / AUDIO_QUEUE_LIMIT as f32));
        let first = apu.audio_samples[1];
        apu.sample_phase = CPU_CLOCK_HZ - u64::from(apu.sample_rate);
        apu.tick_cpu_cycles(1);
        assert_eq!(apu.audio_samples.len(), AUDIO_QUEUE_LIMIT);
        assert_eq!(apu.audio_samples.front().copied(), Some(first),
            "overrun should discard the oldest sample, not block or grow the queue");
    }

    #[test]
    fn pcm_sample_phase_is_stable_across_single_cycle_boundaries() {
        let mut apu = Apu::new();
        assert!(apu.set_sample_rate(48_000));
        apu.tick_cpu_cycles(37_311);
        let phase_after_batch = apu.sample_phase;
        let batch_samples = apu.drain_audio_samples();
        let mut split = Apu::new();
        assert!(split.set_sample_rate(48_000));
        for _ in 0..37_311 { split.tick_cpu_cycles(1); }
        assert_eq!(split.sample_phase, phase_after_batch);
        assert_eq!(split.drain_audio_samples(), batch_samples);
    }
    #[test]
    fn changing_sample_rate_clears_stale_pcm_and_invalid_rate_is_atomic() {
        let mut apu = Apu::new();
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0x9F);
        apu.write(0x4002, 0x20);
        apu.write(0x4003, 0xF8);
        apu.tick_cpu_cycles(2_000);
        assert!(!apu.audio_samples.is_empty(), "fixture should produce queued PCM");

        let old_rate = apu.sample_rate();
        let old_len = apu.audio_samples.len();
        assert!(!apu.set_sample_rate(7_999));
        assert_eq!(apu.sample_rate(), old_rate);
        assert_eq!(apu.audio_samples.len(), old_len, "invalid rate must not discard queued PCM");

        assert!(apu.set_sample_rate(48_000));
        assert_eq!(apu.sample_rate(), 48_000);
        assert!(apu.audio_samples.is_empty(), "valid rate changes must clear samples produced at the previous rate");
    }

}


#[cfg(test)]
mod frame_and_dmc_irq_regressions {
    use super::*;

    #[test]
    fn frame_irq_inhibit_clears_pending_irq_immediately() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(29_830);
        assert!(apu.irq_pending(), "four-step frame sequence should raise frame IRQ");

        apu.write(0x4017, 0x40); // Inhibit frame IRQ.
        assert!(!apu.irq_pending(), "setting inhibit must clear an already-pending frame IRQ immediately");
        apu.tick_cpu_cycles(29_830);
        assert!(!apu.irq_pending(), "frame IRQ must stay suppressed while inhibit is set");
    }

    #[test]
    fn dmc_terminal_irq_is_raised_only_after_final_sample_byte() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x80); // IRQ enabled, loop disabled.
        apu.write(0x4012, 0x00);
        apu.write(0x4013, 0x00); // One-byte sample.
        apu.write(0x4015, 0x10);

        assert_eq!(apu.take_dmc_dma_request(), Some(0xC000));
        assert!(!apu.irq_pending(), "requesting the final byte is not itself terminal completion");
        apu.supply_dmc_byte(0xA5);
        assert!(apu.irq_pending(), "the last byte raises DMC IRQ when IRQ is enabled");
        assert_eq!(apu.read(0x4015) & 0x80, 0x80);
        assert!(apu.irq_pending(), "reading status must not acknowledge DMC IRQ");
        apu.write(0x4010, 0x00);
        assert!(!apu.irq_pending(), "clearing DMC IRQ enable also clears the pending DMC IRQ");
    }
}


#[cfg(test)]
mod frame_irq_status_ack_regressions {
    use super::*;

    #[test]
    fn status_read_acknowledges_frame_irq_without_clearing_dmc_irq() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.dmc_irq = true;

        let status = apu.read(0x4015);
        assert_ne!(status & 0x40, 0, "status reports pending frame IRQ");
        assert_ne!(status & 0x80, 0, "status reports pending DMC IRQ");
        assert!(!apu.frame_irq, "reading $4015 acknowledges frame IRQ");
        assert!(apu.dmc_irq, "reading $4015 must not acknowledge DMC IRQ");
    }
}

#[cfg(test)]
mod pulse_sequencer_restart_regressions {
    use super::*;

    #[test]
    fn writing_pulse_high_timer_restarts_each_duty_sequencer() {
        let mut apu = Apu::new();
        apu.pulse_sequence = [5, 7];

        apu.write(0x4003, 0xF8);
        assert_eq!(apu.pulse_sequence[0], 0, "pulse 1 high timer write restarts its duty sequence");
        assert_eq!(apu.pulse_sequence[1], 7, "pulse 1 must not disturb pulse 2");

        apu.write(0x4007, 0xF8);
        assert_eq!(apu.pulse_sequence[1], 0, "pulse 2 high timer write restarts its duty sequence");
    }

    #[test]
    fn pulse_high_timer_write_restarts_sequence_even_when_channel_is_disabled() {
        let mut apu = Apu::new();
        apu.pulse_sequence[0] = 6;
        apu.write(0x4003, 0xF8);
        assert_eq!(apu.pulse_sequence[0], 0);
        assert_eq!(apu.length_counter(0), Some(0), "disabled channel must not load its length counter");
    }
}


#[cfg(test)]
mod triangle_dac_hold_regressions {
    use super::*;

    #[test]
    fn triangle_dac_holds_last_level_when_length_and_linear_counters_stop() {
        let mut low = Apu::new();
        low.registers[0x0A] = 2; // Valid timer period; no timer sequence advance required.
        low.triangle_sequence = 0; // DAC level 15.
        low.triangle_has_clocked = true; // Sequencer previously drove this DAC level.
        low.length_counters[2] = 0;
        low.triangle_linear_counter = 0;

        let mut high = low.clone();
        high.triangle_sequence = 15; // DAC level 0.

        assert!(low.sample() > high.sample(),
            "stopping the triangle sequencer must hold its DAC level rather than mute it");
    }

    #[test]
    fn disabling_triangle_through_status_register_preserves_held_dac_level() {
        let mut apu = Apu::new();
        apu.registers[0x0A] = 2;
        apu.triangle_sequence = 0; // Held DAC level 15.
        apu.triangle_has_clocked = true;
        apu.length_counters[2] = 10;
        apu.enabled_channels = 0x04;
        let before = apu.sample();

        apu.write(0x4015, 0x00);

        assert_eq!(apu.length_counter(2), Some(0));
        assert_eq!(apu.sample(), before,
            "disabling the triangle clears its length counter but does not reset its DAC latch");
    }

    #[test]
    fn triangle_dac_still_outputs_zero_when_sequence_is_at_zero_level() {
        let mut apu = Apu::new();
        apu.registers[0x0A] = 2;
        apu.triangle_sequence = 15;
        apu.length_counters[2] = 0;
        apu.triangle_linear_counter = 0;
        assert_eq!(apu.sample(), 0.0);
    }
}


#[cfg(test)]
mod triangle_dac_period_regressions {
    use super::*;

    #[test]
    fn triangle_dac_keeps_held_value_for_zero_and_one_timer_periods() {
        for period in [0u8, 1u8] {
            let mut apu = Apu::new();
            apu.registers[0x0A] = period;
            apu.triangle_sequence = 0; // Held DAC level 15.
            apu.triangle_has_clocked = true;
            apu.length_counters[2] = 0;
            apu.triangle_linear_counter = 0;
            assert!(apu.sample() > 0.0, "timer period {period} must not mute a previously clocked triangle DAC");
        }
    }

    #[test]
    fn triangle_dac_is_silent_until_the_sequencer_has_started() {
        for period in [0u8, 1u8, 2u8] {
            let mut apu = Apu::new();
            apu.registers[0x0A] = period;
            apu.triangle_sequence = 0;
            apu.triangle_has_clocked = false;
            assert_eq!(apu.sample(), 0.0, "unstarted triangle must be silent at timer period {period}");
        }
    }
}

#[cfg(test)]
mod added_apu_regression_tests {
    use super::*;

    #[test]
    fn zero_cycle_tick_preserves_all_clocked_apu_state() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(19);
        let before = (
            apu.frame_cycles,
            apu.half_frame_cycles,
            apu.cpu_cycle_odd,
            apu.noise_shift,
            apu.sample_phase,
            apu.audio_samples.len(),
        );
        apu.tick_cpu_cycles(0);
        assert_eq!(
            (
                apu.frame_cycles,
                apu.half_frame_cycles,
                apu.cpu_cycle_odd,
                apu.noise_shift,
                apu.sample_phase,
                apu.audio_samples.len(),
            ),
            before,
            "a zero-cycle tick must not clock oscillators, sequencers, or PCM",
        );
    }

    #[test]
    fn sample_rate_bounds_are_inclusive_and_invalid_rates_are_non_mutating() {
        let mut apu = Apu::new();
        assert!(!apu.set_sample_rate(7_999));
        assert_eq!(apu.sample_rate(), 44_100);
        assert!(apu.set_sample_rate(8_000));
        assert_eq!(apu.sample_rate(), 8_000);
        assert!(apu.set_sample_rate(192_000));
        assert_eq!(apu.sample_rate(), 192_000);
        assert!(!apu.set_sample_rate(192_001));
        assert_eq!(apu.sample_rate(), 192_000);
    }

    #[test]
    fn disabling_dmc_clears_remaining_bytes_and_irq() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x80);
        apu.write(0x4013, 0x01);
        apu.write(0x4015, 0x10);
        assert!(apu.needs_dmc_bus_service());
        apu.dmc_irq = true;
        apu.write(0x4015, 0x00);
        assert!(!apu.needs_dmc_bus_service());
        assert!(!apu.irq_pending());
    }
}


#[cfg(test)]
mod pcm_queue_bound_regressions {
    use super::*;

    #[test]
    fn pcm_queue_stays_bounded_when_frontend_stops_consuming_audio() {
        let mut apu = Apu::new();
        let cycles = ((CPU_CLOCK_HZ * (AUDIO_QUEUE_LIMIT as u64 + 128))
            .div_ceil(u64::from(apu.sample_rate()))) as u32;

        apu.tick_cpu_cycles(cycles);

        assert_eq!(apu.audio_samples.len(), AUDIO_QUEUE_LIMIT,
            "the oldest samples should be dropped rather than growing memory without bound");
        assert!(apu.audio_samples.iter().all(|sample| sample.is_finite()));
    }
}


#[cfg(test)]
mod zero_cycle_tick_regressions {
    use super::*;

    #[test]
    fn zero_cycle_tick_does_not_initialize_or_advance_audio_hardware() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x8F);
        apu.write(0x4011, 0x35);
        apu.write(0x4017, 0x80);

        let reset_delay = apu.frame_reset_delay;
        let sample_phase = apu.sample_phase;
        apu.tick_cpu_cycles(0);

        assert_eq!(apu.noise_shift, 0);
        assert_eq!(apu.frame_cycles, 0);
        assert_eq!(apu.frame_reset_delay, reset_delay);
        assert_eq!(apu.sample_phase, sample_phase);
        assert!(apu.audio_samples.is_empty());
        assert!(!apu.cpu_cycle_odd);
    }
}


#[cfg(test)]
mod dmc_buffer_ownership_regressions {
    use super::*;

    #[test]
    fn duplicate_dma_supply_cannot_overwrite_a_byte_waiting_in_the_sample_buffer() {
        let mut apu = Apu::new();
        apu.write(0x4013, 1);
        apu.write(0x4015, 0x10);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xC000));

        apu.supply_dmc_byte(0xA5);
        let remaining = apu.dmc_bytes_remaining;
        let address = apu.dmc_current_address;

        // The DMA bus must not consume or replace a second byte while the
        // one-byte sample buffer is occupied.
        apu.supply_dmc_byte(0x5A);

        assert_eq!(apu.dmc_sample_buffer, Some(0xA5));
        assert_eq!(apu.dmc_bytes_remaining, remaining);
        assert_eq!(apu.dmc_current_address, address);
        assert_eq!(apu.take_dmc_dma_request(), None);
    }
}

#[cfg(test)]
mod dmc_irq_status_regressions {
    use super::*;

    #[test]
    fn reading_status_clears_frame_irq_but_preserves_dmc_irq() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.dmc_irq = true;

        let status = apu.read(0x4015);
        assert_ne!(status & 0x40, 0, "status must report the frame IRQ before clearing it");
        assert_ne!(status & 0x80, 0, "status must report the DMC IRQ");
        assert!(!apu.frame_irq, "reading $4015 acknowledges frame IRQ");
        assert!(apu.dmc_irq, "reading $4015 must not acknowledge DMC IRQ");
        assert!(apu.irq_pending());
    }

    #[test]
    fn disabling_dmc_irq_in_its_control_register_clears_pending_dmc_irq() {
        let mut apu = Apu::new();
        apu.dmc_irq = true;
        apu.write(0x4010, 0x0F); // IRQ enable clear.
        assert!(!apu.dmc_irq);
        assert!(!apu.irq_pending());
    }
}


#[cfg(test)]
mod frame_counter_delay_regressions {
    use super::*;

    #[test]
    fn frame_counter_reset_uses_three_cycles_on_odd_phase_and_four_on_even_phase() {
        let mut odd = Apu::new();
        odd.cpu_cycle_odd = true;
        odd.frame_cycles = 10;
        odd.write(0x4017, 0x80);
        odd.tick_cpu_cycles(2);
        assert!(odd.frame_reset_pending, "odd-phase reset must still be pending after two cycles");
        odd.tick_cpu_cycles(1);
        assert!(!odd.frame_reset_pending);
        assert!(odd.five_step_mode);
        assert_eq!(odd.frame_cycles, 0, "the reset cycle is the sequence origin");

        let mut even = Apu::new();
        even.cpu_cycle_odd = false;
        even.frame_cycles = 10;
        even.write(0x4017, 0x80);
        even.tick_cpu_cycles(3);
        assert!(even.frame_reset_pending, "even-phase reset must still be pending after three cycles");
        even.tick_cpu_cycles(1);
        assert!(!even.frame_reset_pending);
        assert!(even.five_step_mode);
        assert_eq!(even.frame_cycles, 0, "the reset cycle is the sequence origin");
    }

    #[test]
    fn frame_irq_inhibit_takes_effect_immediately_before_delayed_reset() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.cpu_cycle_odd = false;
        apu.write(0x4017, 0x40);
        assert!(!apu.frame_irq_pending(), "writing IRQ inhibit clears an already-pending frame IRQ immediately");
        assert!(apu.frame_reset_pending, "sequencer reset itself remains delayed");
        apu.tick_cpu_cycles(3);
        assert!(apu.frame_reset_pending);
        assert!(!apu.frame_irq_pending());
    }
}


#[cfg(test)]
mod independent_irq_status_regressions {
    use super::*;

    #[test]
    fn reading_status_acknowledges_frame_irq_but_preserves_dmc_irq() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.dmc_irq = true;

        let status = apu.read(0x4015);
        assert_ne!(status & 0x40, 0, "the read reports the frame IRQ before acknowledging it");
        assert_ne!(status & 0x80, 0, "the read reports the DMC IRQ");
        assert!(!apu.frame_irq, "reading $4015 acknowledges only the frame IRQ");
        assert!(apu.dmc_irq, "the DMC IRQ remains asserted until its own acknowledge condition");
        assert!(apu.irq_pending());
    }
}


#[cfg(test)]
mod frame_irq_dmc_irq_independence_regressions {
    use super::*;

    #[test]
    fn frame_irq_inhibit_does_not_acknowledge_a_pending_dmc_irq() {
        let mut apu = Apu::new();
        apu.frame_irq = true;
        apu.dmc_irq = true;

        apu.write(0x4017, 0x40); // Inhibit frame IRQ and schedule sequencer reset.
        assert!(!apu.frame_irq, "frame IRQ inhibition clears only the frame IRQ");
        assert!(apu.dmc_irq, "the independent DMC IRQ remains asserted");
        assert!(apu.irq_pending(), "the combined APU IRQ line stays high while DMC IRQ is pending");

        let status = apu.read(0x4015);
        assert_ne!(status & 0x80, 0);
        assert_eq!(status & 0x40, 0);
        assert!(apu.irq_pending());
    }
}


#[cfg(test)]
mod dmc_address_and_loop_regressions {
    use super::*;

    #[test]
    fn dmc_address_wraps_from_ffff_to_8000_after_each_consumed_byte() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0xFF); // Sample starts at $FFC0.
        apu.write(0x4013, 0xFF);
        apu.write(0x4015, 0x10);
        assert_eq!(apu.take_dmc_dma_request(), Some(0xFFC0));

        for _ in 0..64 {
            apu.supply_dmc_byte(0x55);
            // Model the output unit consuming the byte so the next DMA is eligible.
            apu.dmc_sample_buffer = None;
        }

        assert_eq!(apu.dmc_current_address, 0x8000);
        assert_eq!(apu.dmc_bytes_remaining, 4081 - 64);
        assert_eq!(apu.take_dmc_dma_request(), Some(0x8000));
    }

    #[test]
    fn final_dmc_byte_restarts_looping_sample_without_losing_the_buffered_byte() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0x12);
        apu.write(0x4013, 0);
        apu.write(0x4010, 0x40); // Loop enabled; IRQ disabled.
        apu.write(0x4015, 0x10);

        assert_eq!(apu.take_dmc_dma_request(), Some(0xC480));
        apu.supply_dmc_byte(0xA7);

        assert_eq!(apu.dmc_sample_buffer, Some(0xA7));
        assert_eq!(apu.dmc_current_address, 0xC480);
        assert_eq!(apu.dmc_bytes_remaining, 1);
        assert!(!apu.dmc_irq);
        assert_eq!(apu.take_dmc_dma_request(), None);
    }
}


#[cfg(test)]
mod dmc_irq_end_of_sample_regressions {
    use super::*;

    #[test]
    fn final_dmc_byte_asserts_irq_and_only_irq_disable_acknowledges_it() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x80); // Enable DMC IRQ, with looping disabled.
        apu.write(0x4012, 0x12);
        apu.write(0x4013, 0); // One-byte sample.
        apu.write(0x4015, 0x10);

        assert_eq!(apu.take_dmc_dma_request(), Some(0xC480));
        apu.supply_dmc_byte(0x42);
        assert!(apu.irq_pending(), "the final byte raises the DMC IRQ");

        let status = apu.read(0x4015);
        assert_ne!(status & 0x80, 0, "$4015 reports the DMC IRQ");
        assert!(apu.irq_pending(), "reading $4015 does not acknowledge DMC IRQ");

        apu.write(0x4010, 0x00); // Clearing IRQ-enable also acknowledges DMC IRQ.
        assert!(!apu.irq_pending());
    }
}



#[cfg(test)]
mod exact_frame_sequence_timing_regressions {
    use super::*;

    #[test]
    fn four_step_frame_irq_is_asserted_at_the_end_of_the_ntsc_sequence() {
        let mut apu = Apu::new();
        apu.tick_cpu_cycles(29_827);
        assert!(!apu.irq_pending(), "four-step frame IRQ must not fire before cycle 29,828");
        assert_eq!(apu.frame_cycles, 29_827);
        apu.tick_cpu_cycles(1);
        assert!(apu.irq_pending(), "frame IRQ remains asserted at cycle 29,828");

        apu.tick_cpu_cycles(1);
        assert!(apu.irq_pending(), "frame IRQ remains asserted at cycle 29,829");
        assert_eq!(apu.frame_cycles, 29_829);

        apu.tick_cpu_cycles(1);
        assert!(apu.irq_pending(), "frame IRQ remains asserted through the terminal cycle");
        assert_eq!(apu.frame_cycles, 0, "the four-step sequence resets at cycle 29,830");
    }

    #[test]
    fn five_step_sequence_resets_at_cycle_37282_without_frame_irq() {
        let mut apu = Apu::new();
        apu.write(0x4017, 0x80);
        // Reset delay is 3 or 4 cycles depending on APU parity.
        apu.tick_cpu_cycles(4);
        assert!(apu.five_step_mode);

        apu.tick_cpu_cycles(37_281);
        assert!(!apu.irq_pending(), "five-step mode must not assert frame IRQ");
        assert_eq!(apu.frame_cycles, 37_281, "the sequence must be one cycle short of its terminal event");

        apu.tick_cpu_cycles(1);
        assert_eq!(apu.frame_cycles, 0, "five-step sequence terminal event is cycle 37282");
        assert!(!apu.irq_pending());
    }
    #[test]
    fn pulse_duty_sequencer_matches_all_eight_hardware_phases() {
        // The pulse sequencer is indexed from phase zero toward phase seven.
        // These masks encode the 2A03 duty patterns in that same order.
        const EXPECTED: [[bool; 8]; 4] = [
            [false, true, false, false, false, false, false, false],
            [false, true, true, false, false, false, false, false],
            [false, true, true, true, true, false, false, false],
            [true, false, false, true, true, true, true, true],
        ];

        for channel in 0..2 {
            for (duty, phases) in EXPECTED.into_iter().enumerate() {
                for (phase, audible) in phases.into_iter().enumerate() {
                    let mut apu = Apu::new();
                    let register = channel * 4;
                    apu.registers[register] = ((duty as u8) << 6) | 0x1F; // Constant volume.
                    apu.registers[register + 2] = 8; // Valid, unmuted timer period.
                    apu.length_counters[channel] = 1;
                    apu.pulse_sequence[channel] = phase as u8;

                    assert_eq!(
                        apu.sample() > 0.0,
                        audible,
                        "pulse channel {channel}, duty {duty}, phase {phase} has the wrong DAC state"
                    );
                }
            }
        }
    }

}


#[cfg(test)]
mod dmc_disable_output_regressions {
    use super::*;

    #[test]
    fn disabling_dmc_does_not_discard_a_byte_already_owned_by_the_output_unit() {
        let mut apu = Apu::new();
        apu.write(0x4010, 0x0F); // Fastest DMC rate.
        apu.write(0x4011, 64);
        apu.write(0x4013, 0x00);
        apu.write(0x4015, 0x10);
        apu.dmc_sample_buffer = Some(0xFF);
        apu.dmc_shift_register = 0;
        apu.dmc_bits_remaining = 1;
        apu.dmc_silence = false;

        apu.write(0x4015, 0x00);
        assert_eq!(apu.dmc_bytes_remaining, 0);
        assert_eq!(apu.dmc_sample_buffer, Some(0xFF),
            "channel disable must not erase a byte already fetched into the sample buffer");
        assert_eq!(apu.take_dmc_dma_request(), None,
            "no further memory reads may be requested after disable");

        apu.tick_cpu_cycles(54);
        assert_eq!(apu.dmc_sample_buffer, None,
            "the output unit must still consume its already-buffered byte");
        assert_eq!(apu.dmc_shift_register, 0xFF);
        assert!(!apu.dmc_silence);
        assert_eq!(apu.dmc_output_level, 62,
            "the final zero from the previous shift register is clocked before the buffered byte loads");
        apu.tick_cpu_cycles(54);
        assert_eq!(apu.dmc_output_level, 64,
            "the output unit continues clocking a buffered sample after $4015 disables new fetches");
    }

    #[test]
    fn disabling_dmc_before_a_fetch_leaves_the_sample_buffer_empty() {
        let mut apu = Apu::new();
        apu.write(0x4012, 0x03);
        apu.write(0x4013, 0x02);
        apu.write(0x4015, 0x10);
        apu.write(0x4015, 0x00);

        assert_eq!(apu.dmc_bytes_remaining, 0);
        assert_eq!(apu.dmc_sample_buffer, None);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), None);
        apu.tick_cpu_cycles(8);
        assert_eq!(apu.take_dmc_dma_request_for_bus(), None,
            "a cancelled startup request must not reappear after its original delay");
    }
    #[test]
    fn power_on_replays_zero_frame_counter_write_before_first_instruction() {
        let apu = Apu::power_on();
        assert_eq!(apu.registers[0x17], 0x00);
        assert_eq!(apu.frame_cycles, 6,
            "the implicit $4017 write and its four-cycle delay precede CPU execution");
        assert!(!apu.five_step_mode);
        assert!(!apu.frame_irq_inhibit);
        assert_eq!(apu.enabled_channels, 0);
    }

    #[test]
    fn reset_replays_last_frame_counter_mode_and_silences_channels() {
        let mut apu = Apu::new();
        apu.set_sample_rate(48_000);
        apu.write(0x4017, 0x80);
        apu.tick_cpu_cycles(4);
        apu.write(0x4015, 0x0F);
        apu.write(0x4003, 0xF8);
        apu.write(0x4008, 0xFF);
        apu.write(0x400B, 0x18);
        let triangle_length = apu.length_counters[2];
        assert!(triangle_length > 0);
        apu.frame_irq = true;

        apu.reset();

        assert_eq!(apu.sample_rate(), 48_000);
        assert_eq!(apu.registers[0x08], 0xFF,
            "reset must preserve the triangle linear-counter control register");
        assert_eq!(apu.registers[0x17], 0x80);
        assert!(apu.five_step_mode, "reset must replay the last $4017 mode");
        assert_eq!(apu.enabled_channels, 0, "$4015 is cleared on reset");
        assert_eq!(apu.length_counters, [0, 0, triangle_length, 0],
            "reset clears pulse/noise length counters but leaves the triangle counter untouched");
        assert_eq!(apu.read(0x4015) & 0x0F, 0x04);
        assert!(!apu.frame_irq);
        assert_eq!(apu.frame_cycles, 6);
    }

}
