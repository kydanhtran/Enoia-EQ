pub mod biquad;
#[cfg(test)]
mod counting_alloc;
pub mod fft;
#[cfg(all(test, not(debug_assertions)))]
mod perf;
pub mod resampler;
pub mod night;
pub mod spatial;
pub mod voice;

use crate::dsp::biquad::{process_chunk, BiquadCoeffs, StereoBiquadState};
pub use crate::dsp::biquad::BLK;
use crate::dsp::fft::{SpscAudioRing, SPECTRUM_BINS};
use crate::dsp::resampler::TapResamplerBridge;
use crate::dsp::night::{NightEngine, NightParams};
use crate::dsp::spatial::{SpatialEngine, SpatialParams};
use crate::dsp::voice::{VoiceEngine, VoiceParams};
use crate::models::{
    AppState, EqMode, FilterType, ADVANCED_FREQUENCIES, BASIC_BASS_FREQ, BASIC_MID_FREQ,
    BASIC_TREBLE_FREQ,
};
use parking_lot::Mutex;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

pub const MAX_BIQUADS: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct CompiledDspChain {
    pub enabled: bool,
    pub num_stages: usize,
    pub stages: [BiquadCoeffs; MAX_BIQUADS],
    /// Which state belongs to stage `k`: the band index. A flat band is left out of `stages`, and the bands after it
    /// must not slide into its state.
    pub slots: [u8; MAX_BIQUADS],
    /// Preamp + mode gain + auto gain, applied before the EQ.
    pub pre_gain: f64,
    /// Digital volume x balance, applied after the EQ (and later after the room).
    pub post_gain_l: f64,
    pub post_gain_r: f64,
    /// Room and crossfeed, applied after the EQ and before volume, balance and limiter.
    pub spatial: SpatialParams,
    /// Clear voice, between the EQ and the room.
    pub voice: VoiceParams,
    /// Night mode, before gain and EQ.
    pub night: NightParams,
    pub peak_limiter: bool,
    pub sample_rate: f64,
    pub reset_generation: u64,
}

fn identity_slots() -> [u8; MAX_BIQUADS] {
    std::array::from_fn(|i| i as u8)
}

impl Default for CompiledDspChain {
    fn default() -> Self {
        Self {
            enabled: true,
            num_stages: 0,
            stages: [BiquadCoeffs::unity(); MAX_BIQUADS],
            slots: identity_slots(),
            pre_gain: 1.0,
            post_gain_l: 1.0,
            post_gain_r: 1.0,
            spatial: spatial::compile(false, false, 0, 50.0, 48000.0),
            voice: voice::compile("off", 48000.0),
            night: night::compile("off", 48000.0),
            peak_limiter: true,
            sample_rate: 48000.0,
            reset_generation: 0,
        }
    }
}

/// Wait-free single-reader / mutex-serialized-writer triple buffer for DSP parameters.
pub struct TripleBuffer<T: Copy> {
    slots: [UnsafeCell<T>; 3],
    /// Bit 2 (0x04) = NEW_DATA_BIT; bits 0..2 = ready_idx (0, 1, or 2).
    state: AtomicU8,
    writer_state: Mutex<u8>,
    read_idx: UnsafeCell<u8>,
}

unsafe impl<T: Copy + Send> Send for TripleBuffer<T> {}
unsafe impl<T: Copy + Send> Sync for TripleBuffer<T> {}

impl<T: Copy> TripleBuffer<T> {
    pub fn new(initial: T) -> Self {
        Self {
            slots: [
                UnsafeCell::new(initial),
                UnsafeCell::new(initial),
                UnsafeCell::new(initial),
            ],
            state: AtomicU8::new(1),
            writer_state: Mutex::new(0),
            read_idx: UnsafeCell::new(2),
        }
    }

    pub fn publish(&self, value: T) {
        let mut write_idx = self.writer_state.lock();
        let wi = *write_idx as usize;
        unsafe {
            *self.slots[wi].get() = value;
        }
        let prev = self.state.swap(0x04 | (*write_idx & 0x03), Ordering::AcqRel);
        *write_idx = prev & 0x03;
    }

    /// Wait-free read for the single real-time audio consumer thread.
    #[inline(always)]
    pub unsafe fn read_rt(&self) -> T {
        let cur = self.state.load(Ordering::Acquire);
        if (cur & 0x04) != 0 {
            let ri = *self.read_idx.get();
            let prev = self.state.swap(ri & 0x03, Ordering::AcqRel);
            *self.read_idx.get() = prev & 0x03;
        }
        let active = *self.read_idx.get() as usize;
        *self.slots[active].get()
    }
}

/// Real-time mutable state owned exclusively by the CoreAudio IOProc thread.
struct RtWorkerState {
    /// One state per band index (see `CompiledDspChain::slots`).
    biquads: [StereoBiquadState; MAX_BIQUADS],
    pre_gain: f64,
    post_gain_l: f64,
    post_gain_r: f64,
    /// All EQ states are zero and the input was silent: the EQ is skipped until sound comes.
    eq_idle: bool,
    /// Bit k set = slot k was in use in the previous chunk.
    used_slots: u32,
    spatial: SpatialEngine,
    voice: VoiceEngine,
    night: NightEngine,
    limiter_env: f64,
    last_reset_gen: u64,
    fade_samples_left: usize,
    fade_total_samples: usize,
    scratch_in_l: [f32; 8192],
    scratch_in_r: [f32; 8192],
}

impl Default for RtWorkerState {
    fn default() -> Self {
        Self {
            biquads: [StereoBiquadState::default(); MAX_BIQUADS],
            pre_gain: 1.0,
            post_gain_l: 1.0,
            post_gain_r: 1.0,
            eq_idle: false,
            used_slots: 0,
            spatial: SpatialEngine::new(),
            voice: VoiceEngine::new(),
            night: NightEngine::new(),
            limiter_env: 0.0,
            last_reset_gen: 0,
            fade_samples_left: 0,
            fade_total_samples: 960,
            scratch_in_l: [0.0; 8192],
            scratch_in_r: [0.0; 8192],
        }
    }
}

pub struct DspEngine {
    triple: TripleBuffer<CompiledDspChain>,
    rt_state: UnsafeCell<RtWorkerState>,
    reset_gen_counter: AtomicU64,
    io_callback_count: AtomicU64,
    raw_input_peak_bits: AtomicU32,
    ever_received_audio: AtomicBool,
    spectrum_active: AtomicBool,
    input_peak_bits: AtomicU32,
    output_peak_bits: AtomicU32,
    limiter_reduction_bits: AtomicU32,
    pub bridge: TapResamplerBridge,
    pub pre_ring: SpscAudioRing,
    pub post_ring: SpscAudioRing,
}

unsafe impl Send for DspEngine {}
unsafe impl Sync for DspEngine {}

impl DspEngine {
    pub fn new() -> Self {
        Self {
            triple: TripleBuffer::new(CompiledDspChain::default()),
            rt_state: UnsafeCell::new(RtWorkerState::default()),
            reset_gen_counter: AtomicU64::new(0),
            io_callback_count: AtomicU64::new(0),
            raw_input_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            ever_received_audio: AtomicBool::new(false),
            spectrum_active: AtomicBool::new(false),
            input_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            output_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            limiter_reduction_bits: AtomicU32::new(0.0f32.to_bits()),
            bridge: TapResamplerBridge::new(),
            pre_ring: SpscAudioRing::new(),
            post_ring: SpscAudioRing::new(),
        }
    }

    /// Subnormal numbers in the room engine (test only).
    #[cfg(test)]
    fn spatial_subnormals(&self) -> usize {
        unsafe { (*self.rt_state.get()).spatial.subnormals() }
    }

    #[cfg(test)]
    fn spatial_asleep(&self) -> bool {
        unsafe { (*self.rt_state.get()).spatial.is_asleep() }
    }

    pub fn set_spectrum_active(&self, active: bool) {
        self.spectrum_active.store(active, Ordering::Relaxed);
    }

    /// Sample rate the process tap delivers, as last pushed (for the log line once per connect).
    pub fn tap_sample_rate(&self) -> f64 {
        self.bridge.tap_sample_rate()
    }

    pub fn reset_bridge(&self, tap_sr: f64) {
        self.bridge.reset(tap_sr);
    }

    pub fn compile_and_publish(&self, state: &AppState, sample_rate: f64, digital_gain: f32, headphones: bool, reset_audio: bool) {
        let reset_generation = if reset_audio {
            self.reset_gen_counter.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.reset_gen_counter.load(Ordering::Relaxed)
        };
        let chain = compile_chain(state, sample_rate, digital_gain, headphones, reset_generation);
        self.triple.publish(chain);
    }

    #[allow(dead_code)]
    pub fn bump_reset_generation(&self) {
        self.reset_gen_counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn io_callback_count(&self) -> u64 {
        self.io_callback_count.load(Ordering::Acquire)
    }

    /// Callbacks of the process tap. `io_callback_count` counts the output side only.
    pub fn tap_callback_count(&self) -> u64 {
        self.bridge.tap_callbacks()
    }

    pub fn raw_input_peak(&self) -> f32 {
        f32::from_bits(self.raw_input_peak_bits.load(Ordering::Relaxed))
    }

    pub fn reset_raw_input_peak(&self) {
        self.raw_input_peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    pub fn ever_received_audio(&self) -> bool {
        self.ever_received_audio.load(Ordering::Relaxed)
    }

    pub fn peak_telemetry(&self) -> (f32, f32, f32) {
        let in_lin = f32::from_bits(self.input_peak_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let out_lin = f32::from_bits(self.output_peak_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let red_db = f32::from_bits(self.limiter_reduction_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let to_db = |x: f32| -> f32 {
            if x > 1e-5 {
                (20.0 * x.log10()).clamp(-96.0, 12.0)
            } else {
                -96.0
            }
        };
        (to_db(in_lin), to_db(out_lin), red_db)
    }

    /// Stage 1 Tap Input IOProc: lock-free push into jitter ring buffer.
    #[inline]
    pub unsafe fn push_tap_input(
        &self,
        in_l: *const f32,
        in_r: *const f32,
        in_stride: usize,
        frames: usize,
        tap_sr: f64,
    ) {
        let max_in = self
            .bridge
            .push_tap_stereo(in_l, in_r, in_stride, frames, tap_sr);
        if max_in > 1e-7 {
            self.ever_received_audio.store(true, Ordering::Relaxed);
        }
        let prev_raw = f32::from_bits(self.raw_input_peak_bits.load(Ordering::Relaxed));
        if max_in > prev_raw {
            self.raw_input_peak_bits
                .store(max_in.to_bits(), Ordering::Relaxed);
        }
    }

    /// Stage 2 AUHAL Output Render Callback: pulls resampled stereo from jitter ring
    /// and processes lock-free EQ + Limiter directly into planar output buffers.
    #[inline]
    pub unsafe fn render_output_planar(
        &self,
        out_l: *mut f32,
        out_r: *mut f32,
        frames: usize,
        out_sr: f64,
    ) {
        if out_l.is_null() || out_r.is_null() || frames == 0 {
            return;
        }
        let n = frames.min(8192);
        let rt = &mut *self.rt_state.get();
        let active = self.bridge.pull_resampled_stereo(
            &mut rt.scratch_in_l[..n],
            &mut rt.scratch_in_r[..n],
            n,
            out_sr,
        );
        if !active {
            // Still increment io_callback_count inside process_frames so watchdog sees AUHAL alive,
            // and decay tail smoothly through EQ
        }
        let in_l_ptr = rt.scratch_in_l.as_ptr();
        let in_r_ptr = rt.scratch_in_r.as_ptr();
        self.process_frames(in_l_ptr, in_r_ptr, 1, out_l, out_r, 1, n);
    }

    /// Real-time stereo frame processing called from Stage 2 render callback (or unit tests).
    /// Zero allocations, zero locks.
    #[inline]
    pub unsafe fn process_frames(
        &self,
        in_l: *const f32,
        in_r: *const f32,
        in_stride: usize,
        out_l: *mut f32,
        out_r: *mut f32,
        out_stride: usize,
        frames: usize,
    ) {
        self.io_callback_count.fetch_add(1, Ordering::Release);
        let chain = self.triple.read_rt();
        let rt = &mut *self.rt_state.get();
        let push_spec = self.spectrum_active.load(Ordering::Relaxed);

        if chain.reset_generation != rt.last_reset_gen {
            rt.last_reset_gen = chain.reset_generation;
            for b in rt.biquads.iter_mut() {
                b.reset();
            }
            rt.eq_idle = false;
            rt.spatial.reset();
            rt.voice.reset();
            rt.night.reset();
            rt.limiter_env = 0.0;
            let fade_len = ((chain.sample_rate.max(8000.0) * 0.020) as usize).clamp(64, 4096);
            rt.fade_total_samples = fade_len;
            rt.fade_samples_left = fade_len;
            rt.pre_gain = chain.pre_gain;
            rt.post_gain_l = chain.post_gain_l;
            rt.post_gain_r = chain.post_gain_r;
        }

        let sr = chain.sample_rate.max(8000.0);
        let attack_coeff = (-1.0 / (0.0002 * sr)).exp();
        let release_coeff = (-1.0 / (0.060 * sr)).exp();
        let ceiling = 0.97723722_f64; // -0.2 dBFS

        let mut max_in = 0.0_f32;
        let mut max_out = 0.0_f32;
        let mut min_limiter_gain = 1.0_f64;

        // A band that comes back into use starts from zero, not from whatever it held when it was left out.
        let stages = chain.num_stages.min(MAX_BIQUADS);
        let used = chain.slots[..stages].iter().fold(0u32, |m, &s| m | 1 << (s as usize % MAX_BIQUADS));
        let newly_used = used & !rt.used_slots;
        for k in 0..MAX_BIQUADS {
            if newly_used >> k & 1 == 1 {
                rt.biquads[k].reset();
            }
        }
        rt.used_slots = used;

        let mut at = 0;
        while at < frames {
            let n = (frames - at).min(BLK);
            let mut buf_l = [0.0f64; BLK];
            let mut buf_r = [0.0f64; BLK];

            // 1. Read, clean, clamp. One absurd sample would otherwise ring in the room for a minute.
            let mut chunk_peak = 0.0_f32;
            for i in 0..n {
                let xl = *in_l.add((at + i) * in_stride);
                let xr = *in_r.add((at + i) * in_stride);
                let l = if xl.is_finite() { xl.clamp(-32.0, 32.0) } else { 0.0 };
                let r = if xr.is_finite() { xr.clamp(-32.0, 32.0) } else { 0.0 };
                chunk_peak = chunk_peak.max(l.abs()).max(r.abs());
                if push_spec {
                    self.pre_ring.push_sample(0.5 * (l + r));
                }
                buf_l[i] = l as f64;
                buf_r[i] = r as f64;
            }
            max_in = max_in.max(chunk_peak);
            let (bl, br) = (&mut buf_l[..n], &mut buf_r[..n]);

            // 2. Gain and EQ.
            if chain.enabled {
                if chunk_peak == 0.0 && rt.eq_idle {
                    // Silent input, nothing in the filters: a gain step cannot be heard.
                    rt.pre_gain = chain.pre_gain;
                } else {
                    rt.night.process(&chain.night, bl, br);
                    for i in 0..n {
                        rt.pre_gain += (chain.pre_gain - rt.pre_gain) * 0.002;
                        bl[i] *= rt.pre_gain;
                        br[i] *= rt.pre_gain;
                    }
                    let mut local = [StereoBiquadState::default(); MAX_BIQUADS];
                    for k in 0..stages {
                        local[k] = rt.biquads[chain.slots[k] as usize % MAX_BIQUADS];
                    }
                    process_chunk(&chain.stages[..stages], &mut local[..stages], bl, br);
                    for k in 0..stages {
                        rt.biquads[chain.slots[k] as usize % MAX_BIQUADS] = local[k];
                    }
                    rt.eq_idle = false;
                    if chunk_peak == 0.0
                        && (0..MAX_BIQUADS).all(|k| used >> k & 1 == 0 || rt.biquads[k].is_quiet(1e-12))
                    {
                        for b in rt.biquads.iter_mut() {
                            b.reset();
                        }
                        rt.eq_idle = true;
                    }
                }
                rt.voice.process(&chain.voice, bl, br);
                // 2b. The room, also while the EQ sleeps: the tail goes on after the sound has stopped.
                rt.spatial.process(&chain.spatial, bl, br);
            } else {
                // The ramp keeps running while the EQ is off, as it always did.
                for _ in 0..n {
                    rt.pre_gain += (chain.pre_gain - rt.pre_gain) * 0.002;
                }
            }

            // 3. Volume and balance, limiter, fade, output.
            for i in 0..n {
                rt.post_gain_l += (chain.post_gain_l - rt.post_gain_l) * 0.002;
                rt.post_gain_r += (chain.post_gain_r - rt.post_gain_r) * 0.002;
                let (mut yl, mut yr) = (bl[i], br[i]);
                if chain.enabled {
                    yl *= rt.post_gain_l;
                    yr *= rt.post_gain_r;
                }

                if chain.enabled && chain.peak_limiter {
                    let peak = yl.abs().max(yr.abs());
                    let coeff = if peak > rt.limiter_env {
                        attack_coeff
                    } else {
                        release_coeff
                    };
                    rt.limiter_env = coeff * rt.limiter_env + (1.0 - coeff) * peak;

                    if rt.limiter_env > ceiling {
                        let gain = ceiling / rt.limiter_env;
                        min_limiter_gain = min_limiter_gain.min(gain);
                        yl *= gain;
                        yr *= gain;
                    }
                    yl = soft_clip(yl, ceiling);
                    yr = soft_clip(yr, ceiling);
                }

                if rt.fade_samples_left > 0 {
                    let done = rt.fade_total_samples - rt.fade_samples_left;
                    let t = done as f64 / rt.fade_total_samples as f64;
                    let fade = 0.5 * (1.0 - (std::f64::consts::PI * t).cos());
                    yl *= fade;
                    yr *= fade;
                    rt.fade_samples_left -= 1;
                }

                let fl = yl as f32;
                let fr = yr as f32;
                *out_l.add((at + i) * out_stride) = fl;
                *out_r.add((at + i) * out_stride) = fr;

                max_out = max_out.max(fl.abs()).max(fr.abs());
                if push_spec {
                    self.post_ring.push_sample(0.5 * (fl + fr));
                }
            }
            at += n;
        }
        // One log10 per callback; the smallest limiter gain is the largest reduction.
        let max_gr_db = if min_limiter_gain < 1.0 {
            (-20.0 * min_limiter_gain.log10()) as f32
        } else {
            0.0
        };

        // Update atomic peaks using relaxed max exchange
        if max_in > 1e-7 {
            self.ever_received_audio.store(true, Ordering::Relaxed);
        }
        let prev_raw = f32::from_bits(self.raw_input_peak_bits.load(Ordering::Relaxed));
        if max_in > prev_raw {
            self.raw_input_peak_bits
                .store(max_in.to_bits(), Ordering::Relaxed);
        }
        let prev_in = f32::from_bits(self.input_peak_bits.load(Ordering::Relaxed));
        if max_in > prev_in {
            self.input_peak_bits
                .store(max_in.to_bits(), Ordering::Relaxed);
        }
        let prev_out = f32::from_bits(self.output_peak_bits.load(Ordering::Relaxed));
        if max_out > prev_out {
            self.output_peak_bits
                .store(max_out.to_bits(), Ordering::Relaxed);
        }
        let prev_gr = f32::from_bits(self.limiter_reduction_bits.load(Ordering::Relaxed));
        if max_gr_db > prev_gr {
            self.limiter_reduction_bits
                .store(max_gr_db.to_bits(), Ordering::Relaxed);
        }
    }
}

#[inline(always)]
fn soft_clip(x: f64, ceiling: f64) -> f64 {
    let knee = ceiling * 0.96;
    let abs_x = x.abs();
    if abs_x <= knee {
        x
    } else {
        let excess = (abs_x - knee) / (ceiling - knee).max(1e-6);
        let compressed = knee + (ceiling - knee) * excess.tanh();
        x.signum() * compressed.min(0.999)
    }
}

pub fn compile_chain(
    state: &AppState,
    sample_rate: f64,
    digital_gain: f32,
    headphones: bool,
    reset_generation: u64,
) -> CompiledDspChain {
    let mut chain = CompiledDspChain {
        enabled: state.enabled,
        num_stages: 0,
        stages: [BiquadCoeffs::unity(); MAX_BIQUADS],
        slots: identity_slots(),
        pre_gain: 1.0,
        post_gain_l: 1.0,
        post_gain_r: 1.0,
        spatial: spatial::compile(
            state.spatial_enabled,
            headphones,
            spatial::space_index(&state.spatial_space),
            state.spatial_amount,
            sample_rate,
        ),
        voice: voice::compile(&state.clear_voice, sample_rate),
        night: night::compile(&state.night_mode, sample_rate),
        peak_limiter: state.peak_limiter,
        sample_rate: sample_rate.max(8000.0),
        reset_generation,
    };

    let mut stage_idx = 0usize;
    let mut slots = [0u8; MAX_BIQUADS];
    let mut mode_global_db = 0.0;

    match state.active_mode {
        _ if state.eq_before => {} // no band, no mode gain, and so no automatic gain
        EqMode::Basic => {
            if state.working_basic.bass.abs() >= 0.01 {
                slots[stage_idx] = 0;
                chain.stages[stage_idx] = BiquadCoeffs::design(
                    FilterType::LowShelf,
                    BASIC_BASS_FREQ,
                    state.working_basic.bass,
                    1.0,
                    chain.sample_rate,
                );
                stage_idx += 1;
            }
            if state.working_basic.mid.abs() >= 0.01 {
                slots[stage_idx] = 1;
                chain.stages[stage_idx] = BiquadCoeffs::design(
                    FilterType::Peaking,
                    BASIC_MID_FREQ,
                    state.working_basic.mid,
                    1.414,
                    chain.sample_rate,
                );
                stage_idx += 1;
            }
            if state.working_basic.treble.abs() >= 0.01 {
                slots[stage_idx] = 2;
                chain.stages[stage_idx] = BiquadCoeffs::design(
                    FilterType::HighShelf,
                    BASIC_TREBLE_FREQ,
                    state.working_basic.treble,
                    1.0,
                    chain.sample_rate,
                );
                stage_idx += 1;
            }
        }
        EqMode::Advanced => {
            mode_global_db = state.working_advanced.global;
            for (i, &freq) in ADVANCED_FREQUENCIES.iter().enumerate() {
                let gain = state.working_advanced.bands[i];
                if gain.abs() < 0.01 {
                    continue;
                }
                if stage_idx < MAX_BIQUADS {
                    slots[stage_idx] = i as u8;
                    chain.stages[stage_idx] = BiquadCoeffs::design(
                        FilterType::Peaking,
                        freq,
                        gain,
                        1.0,
                        chain.sample_rate,
                    );
                    stage_idx += 1;
                }
            }
        }
        EqMode::Expert => {
            mode_global_db = state.working_expert_global;
            for (i, band) in state.working_expert_bands.iter().enumerate() {
                if band.bypass || stage_idx >= MAX_BIQUADS || i >= MAX_BIQUADS {
                    continue;
                }
                if band.filter_type.uses_gain()
                    && matches!(
                        band.filter_type,
                        FilterType::Peaking | FilterType::LowShelf | FilterType::HighShelf
                    )
                    && band.gain.abs() < 0.01
                {
                    continue;
                }
                slots[stage_idx] = i as u8;
                chain.stages[stage_idx] = BiquadCoeffs::design(
                    band.filter_type,
                    band.frequency,
                    band.gain,
                    band.bandwidth_oct,
                    chain.sample_rate,
                );
                stage_idx += 1;
            }
        }
    }

    chain.num_stages = stage_idx;
    chain.slots = slots;

    let mut auto_comp_db = 0.0;
    if state.auto_gain_compensate && stage_idx > 0 {
        let mut max_boost_db = 0.0_f64;
        for k in 0..96 {
            let f = 20.0 * (1000.0_f64).powf(k as f64 / 95.0);
            let mut sum_db = 0.0;
            for s in 0..stage_idx {
                sum_db += chain.stages[s].magnitude_db(f, chain.sample_rate);
            }
            if sum_db > max_boost_db {
                max_boost_db = sum_db;
            }
        }
        if max_boost_db > 0.5 {
            auto_comp_db = -(max_boost_db * 0.7).min(12.0);
        }
    }

    let total_db = (state.master_preamp_db + mode_global_db + auto_comp_db).clamp(-30.0, 24.0);
    chain.pre_gain = 10.0_f64.powf(total_db / 20.0);
    let digital = (digital_gain as f64).clamp(0.0, 1.5);

    let bal = state.balance.clamp(-1.0, 1.0);
    let pan_l = if bal > 0.0 { 1.0 - bal } else { 1.0 };
    let pan_r = if bal < 0.0 { 1.0 + bal } else { 1.0 };

    chain.post_gain_l = digital * pan_l;
    chain.post_gain_r = digital * pan_r;
    chain
}

pub fn spectrum_bin_frequencies() -> Vec<f64> {
    (0..SPECTRUM_BINS)
        .map(|i| 20.0 * (1000.0_f64).powf(i as f64 / (SPECTRUM_BINS - 1) as f64))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn triple_buffer_concurrent_stress() {
        let tb = Arc::new(TripleBuffer::new(0u64));
        let tb_w = Arc::clone(&tb);
        let writer = thread::spawn(move || {
            for i in 1..=50_000u64 {
                tb_w.publish(i);
            }
        });
        let mut last = 0u64;
        while last < 50_000 {
            let v = unsafe { tb.read_rt() };
            assert!(v >= last, "monotonicity violated: {v} < {last}");
            last = v;
            if writer.is_finished() {
                let final_v = unsafe { tb.read_rt() };
                assert!(final_v >= last);
                last = final_v;
                if last == 50_000 {
                    break;
                }
            }
        }
        writer.join().unwrap();
        assert_eq!(unsafe { tb.read_rt() }, 50_000);
    }

    #[test]
    fn before_leaves_the_eq_out_in_every_mode() {
        for mode in [EqMode::Basic, EqMode::Advanced, EqMode::Expert] {
            let mut st = AppState { active_mode: mode, ..AppState::default() };
            st.working_basic.bass = 6.0;
            st.working_advanced.bands[2] = 6.0;
            st.working_advanced.global = -3.0;
            st.working_expert_global = -3.0;
            let after = compile_chain(&st, 48000.0, 1.0, false, 0);
            assert!(after.pre_gain < 0.99);
            st.eq_before = true;
            let before = compile_chain(&st, 48000.0, 1.0, false, 0);
            assert_eq!((before.num_stages, before.pre_gain), (0, 1.0));
        }
        let old: AppState = serde_json::from_str(r#"{"eqBefore": true}"#).unwrap();
        assert!(!old.eq_before, "the app always starts with the EQ heard");
    }

    #[test]
    fn peak_limiter_clamps_plus_12db_sine() {
        let dsp = DspEngine::new();
        let mut state = AppState::default();
        state.enabled = true;
        state.peak_limiter = true;
        state.active_mode = EqMode::Basic;
        state.working_basic.bass = 12.0;
        state.master_preamp_db = 12.0; // massive +12 dB drive
        dsp.compile_and_publish(&state, 48000.0, 1.0, true, false);

        let frames = 4096;
        let mut in_buf = vec![0.0f32; frames * 2];
        let mut out_buf = vec![0.0f32; frames * 2];
        for i in 0..frames {
            let s = (2.0 * std::f64::consts::PI * 100.0 * i as f64 / 48000.0).sin() as f32 * 0.8;
            in_buf[i * 2] = s;
            in_buf[i * 2 + 1] = s;
        }
        unsafe {
            dsp.process_frames(
                in_buf.as_ptr(),
                in_buf.as_ptr().add(1),
                2,
                out_buf.as_mut_ptr(),
                out_buf.as_mut_ptr().add(1),
                2,
                frames,
            );
        }
        let peak = out_buf.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        println!("Limiter output peak under +12 dB drive: {peak}");
        assert!(peak < 1.0, "peak {peak} exceeded 0 dBFS");
        assert!(peak > 0.5, "output unexpectedly silent: {peak}");
    }

    // ---- Reference: today's per-sample chain, copied before it was changed ----

    struct OldChain {
        biquads: [StereoBiquadState; MAX_BIQUADS],
        gain_l: f64,
        gain_r: f64,
        env: f64,
    }

    impl OldChain {
        fn new() -> Self {
            Self { biquads: [StereoBiquadState::default(); MAX_BIQUADS], gain_l: 1.0, gain_r: 1.0, env: 0.0 }
        }

        /// `chain.stages` in list order, one state per list position (the old behaviour).
        fn render(&mut self, chain: &CompiledDspChain, xl: &[f32], xr: &[f32]) -> (Vec<f32>, Vec<f32>) {
            let sr = chain.sample_rate.max(8000.0);
            let attack = (-1.0 / (0.0002 * sr)).exp();
            let release = (-1.0 / (0.060 * sr)).exp();
            let ceiling = 0.97723722_f64;
            let (tl, tr) = (chain.pre_gain * chain.post_gain_l, chain.pre_gain * chain.post_gain_r);
            let (mut ol, mut or) = (Vec::new(), Vec::new());
            for i in 0..xl.len() {
                let cl = if xl[i].is_finite() { xl[i] } else { 0.0 };
                let cr = if xr[i].is_finite() { xr[i] } else { 0.0 };
                self.gain_l += (tl - self.gain_l) * 0.002;
                self.gain_r += (tr - self.gain_r) * 0.002;
                let mut sl = cl as f64 * self.gain_l;
                let mut sr_val = cr as f64 * self.gain_r;
                for s in 0..chain.num_stages {
                    (sl, sr_val) = self.biquads[s].process_stereo(&chain.stages[s], sl, sr_val);
                }
                let (mut yl, mut yr) = (sl, sr_val);
                if chain.peak_limiter {
                    let peak = yl.abs().max(yr.abs());
                    let coeff = if peak > self.env { attack } else { release };
                    self.env = coeff * self.env + (1.0 - coeff) * peak;
                    if self.env > ceiling {
                        let g = ceiling / self.env;
                        yl *= g;
                        yr *= g;
                    }
                    yl = soft_clip(yl, ceiling);
                    yr = soft_clip(yr, ceiling);
                }
                ol.push(yl as f32);
                or.push(yr as f32);
            }
            (ol, or)
        }
    }

    fn render_new(dsp: &DspEngine, xl: &[f32], xr: &[f32], callback: usize) -> (Vec<f32>, Vec<f32>) {
        let (mut ol, mut or) = (vec![0.0f32; xl.len()], vec![0.0f32; xl.len()]);
        let mut at = 0;
        while at < xl.len() {
            let n = callback.min(xl.len() - at);
            unsafe { dsp.process_frames(xl[at..].as_ptr(), xr[at..].as_ptr(), 1, ol[at..].as_mut_ptr(), or[at..].as_mut_ptr(), 1, n) };
            at += n;
        }
        (ol, or)
    }

    fn music(n: usize, seed: u64) -> (Vec<f32>, Vec<f32>) {
        let mut s = seed;
        let mut noise = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
        };
        let tone = |i: usize, f: f64, a: f64| (a * (2.0 * std::f64::consts::PI * f * i as f64 / 48000.0).sin()) as f32;
        let l = (0..n).map(|i| tone(i, 110.0, 0.4) + tone(i, 1700.0, 0.2) + noise() * 0.15).collect();
        let r = (0..n).map(|i| tone(i, 140.0, 0.4) + tone(i, 3100.0, 0.2) + noise() * 0.15).collect();
        (l, r)
    }

    fn expert_state(count: usize, preamp: f64) -> AppState {
        let mut st = AppState::default();
        st.auto_gain_compensate = false; // these tests want a fixed gain
        st.active_mode = EqMode::Expert;
        st.master_preamp_db = preamp;
        st.working_expert_bands.clear();
        for i in 0..count {
            let ft = [FilterType::Peaking, FilterType::LowShelf, FilterType::HighShelf, FilterType::Notch][i % 4];
            st.working_expert_bands.push(crate::models::ParametricBand {
                id: format!("b{i}"),
                frequency: 50.0 * 1.3f64.powi(i as i32),
                gain: 6.0 - (i % 5) as f64 * 3.0,
                bandwidth_oct: 1.0,
                filter_type: ft,
                bypass: i % 7 == 3,
            });
        }
        st
    }

    #[test]
    fn new_chain_equals_the_old_chain() {
        let (xl, xr) = music(48000, 11);
        for (count, preamp) in [(24usize, 9.0), (31, 6.0), (3, 0.0)] {
            let st = expert_state(count, preamp);
            // gain 1, balance 0: equal bits
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
            let chain = compile_chain(&st, 48000.0, 1.0, true, 0);
            let (nl, nr) = render_new(&dsp, &xl, &xr, 512);
            let (ol, or) = OldChain::new().render(&chain, &xl, &xr);
            assert!(nl == ol && nr == or, "{count} bands: bits differ");
            assert!(preamp == 0.0 || nl.iter().any(|v| v.abs() > 0.9), "the limiter was never reached; the test is too weak");

            // volume and balance: below 1e-6
            let mut st2 = st.clone();
            st2.balance = 0.35;
            let chain2 = compile_chain(&st2, 48000.0, 0.7, true, 1);
            let dsp2 = DspEngine::new();
            dsp2.compile_and_publish(&st2, 48000.0, 0.7, true, false);
            let (nl, nr) = render_new(&dsp2, &xl, &xr, 333);
            let (ol, or) = OldChain::new().render(&chain2, &xl, &xr);
            // The first second differs by design: two gain ramps (before and after the EQ) against one.
            let from = 24000;
            let worst = nl[from..].iter().zip(&ol[from..]).chain(nr[from..].iter().zip(&or[from..])).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(worst < 1e-6, "{count} bands, gain 0.7, balance 0.35: worst difference {worst}");
        }
    }

    /// Largest second difference of `x` in `range`.
    fn second_diff(x: &[f32], range: std::ops::Range<usize>) -> f64 {
        range.map(|i| (x[i + 1] as f64 - 2.0 * x[i] as f64 + x[i - 1] as f64).abs()).fold(0.0, f64::max)
    }

    #[test]
    fn a_band_leaving_zero_db_does_not_click() {
        let n = 24000;
        let tone: Vec<f32> = (0..n).map(|i| (0.5 * (2.0 * std::f64::consts::PI * 64.0 * i as f64 / 48000.0).sin()) as f32).collect();
        let mut base = AppState::default();
        base.auto_gain_compensate = false;
        base.working_advanced.bands = [0.0, 0.0, 3.0, -2.0, 4.0, 2.0, -3.0, 5.0, 2.0, -4.0];
        let mut changed = base.clone();
        changed.working_advanced.bands[1] = 0.1;
        let half = 12000;

        let run = |second: &AppState| -> Vec<f32> {
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&base, 48000.0, 1.0, true, false);
            let (a, _) = render_new(&dsp, &tone[..half], &tone[..half], 512);
            dsp.compile_and_publish(second, 48000.0, 1.0, true, false);
            let (b, _) = render_new(&dsp, &tone[half..], &tone[half..], 512);
            [a, b].concat()
        };
        let plain = second_diff(&run(&base), half - 200..half + 2000);
        let with = second_diff(&run(&changed), half - 200..half + 2000);
        println!("band leaves 0 dB: second difference {:.2}x the plain tone", with / plain);
        assert!(with < 2.0 * plain, "{}x", with / plain);

        // The same through today's chain clicks hard; this shows the test can see it.
        let mut old = OldChain::new();
        let c1 = compile_chain(&base, 48000.0, 1.0, true, 0);
        let c2 = compile_chain(&changed, 48000.0, 1.0, true, 0);
        let (a, _) = old.render(&c1, &tone[..half], &tone[..half]);
        let (b, _) = old.render(&c2, &tone[half..], &tone[half..]);
        let old_ratio = second_diff(&[a, b].concat(), half - 200..half + 2000) / plain;
        println!("same, today's chain: {old_ratio:.0}x");
        assert!(old_ratio > 100.0);
    }

    #[test]
    fn callback_size_does_not_change_the_samples() {
        let (xl, xr) = music(16384, 5);
        let st = expert_state(24, 9.0);
        let reference = {
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
            render_new(&dsp, &xl, &xr, 512)
        };
        for size in [1usize, 7, 64, 100, 441, 1024, 4096] {
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
            let got = render_new(&dsp, &xl, &xr, size);
            assert!(got == reference, "callback size {size} changes the samples");
        }
    }

    #[test]
    fn bad_input_is_cleaned_and_clamped() {
        let st = expert_state(8, 0.0);
        let dsp = DspEngine::new();
        dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
        let mut xl = vec![0.1f32; 2000];
        xl[10] = f32::NAN;
        xl[11] = f32::INFINITY;
        xl[12] = 1e30;
        xl[13] = -1e30;
        let (ol, or) = render_new(&dsp, &xl, &xl, 256);
        assert!(ol.iter().chain(or.iter()).all(|v| v.is_finite() && v.abs() < 1.0));
    }

    #[test]
    fn silence_skips_the_eq_and_wakes_cleanly() {
        let st = expert_state(24, 0.0);
        let dsp = DspEngine::new();
        dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
        let (xl, xr) = music(4800, 3);
        render_new(&dsp, &xl, &xr, 512);
        let z = vec![0.0f32; 48000 * 8];
        let (ol, or) = render_new(&dsp, &z, &z, 512);
        assert!(unsafe { (*dsp.rt_state.get()).eq_idle }, "never went idle");
        assert!(ol[48000 * 7..].iter().chain(or[48000 * 7..].iter()).all(|&v| v == 0.0));
        // sound after rest equals sound from a fresh engine
        let fresh = DspEngine::new();
        fresh.compile_and_publish(&st, 48000.0, 1.0, true, false);
        let (a, _) = render_new(&dsp, &xl, &xr, 512);
        let (b, _) = render_new(&fresh, &xl, &xr, 512);
        let worst = a.iter().zip(&b).map(|(p, q)| (p - q).abs()).fold(0.0f32, f32::max);
        assert!(worst < 1e-9, "{worst}");
    }

    // ---- Spatial Audio in the chain ----

    fn spatial_state(space: &str, amount: f64) -> AppState {
        let mut st = expert_state(8, 3.0);
        st.spatial_enabled = true;
        st.spatial_space = space.to_string();
        st.spatial_amount = amount;
        st
    }

    #[test]
    fn the_device_type_reaches_the_room_engine() {
        let st = spatial_state("studio", 50.0);
        let hp = compile_chain(&st, 48000.0, 1.0, true, 0);
        let sp = compile_chain(&st, 48000.0, 1.0, false, 0);
        assert_ne!(format!("{:?}", hp.spatial), format!("{:?}", sp.spatial));
        let mut off = st.clone();
        off.spatial_enabled = false;
        assert_ne!(format!("{:?}", compile_chain(&off, 48000.0, 1.0, true, 0).spatial), format!("{:?}", hp.spatial));
    }

    #[test]
    fn clear_voice_reaches_the_output_and_stops_with_the_app_switch() {
        let run = |level: &str, enabled: bool| {
            let mut st = AppState { clear_voice: level.to_string(), enabled, auto_gain_compensate: false, ..AppState::default() };
            st.peak_limiter = false;
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&st, 48000.0, 1.0, false, true);
            let x: Vec<f32> = (0..48000).map(|i| 0.1 * (2.0 * std::f32::consts::PI * 1800.0 * i as f32 / 48000.0).sin()).collect();
            let (mut l, mut r) = (vec![0f32; 48000], vec![0f32; 48000]);
            unsafe { dsp.process_frames(x.as_ptr(), x.as_ptr(), 1, l.as_mut_ptr(), r.as_mut_ptr(), 1, 48000) };
            l[24000..].iter().fold(0f32, |m, v| m.max(v.abs())) / 0.1
        };
        assert!((run("off", true) - 1.0).abs() < 0.01 && (run("high", false) - 1.0).abs() < 0.01);
        assert!(run("high", true) > 1.3 && run("low", true) > 1.1);
    }

    #[test]
    fn night_mode_reaches_the_output() {
        let run = |level: &str| {
            let st = AppState { night_mode: level.to_string(), auto_gain_compensate: false, ..AppState::default() };
            let dsp = DspEngine::new();
            dsp.compile_and_publish(&st, 48000.0, 1.0, false, true);
            let n = 48000 * 4;
            let x: Vec<f32> = (0..n).map(|i| 0.01 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48000.0).sin()).collect();
            let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
            unsafe { dsp.process_frames(x.as_ptr(), x.as_ptr(), 1, l.as_mut_ptr(), r.as_mut_ptr(), 1, n) };
            l[n - 4800..].iter().fold(0f32, |m, v| m.max(v.abs())) / 0.01
        };
        assert!((run("off") - 1.0).abs() < 0.01 && run("low") > 1.8 && run("high") > 3.5);
    }

    #[test]
    fn bad_input_with_the_room_on_stays_finite_and_below_one() {
        let dsp = DspEngine::new();
        dsp.compile_and_publish(&spatial_state("cathedral", 100.0), 48000.0, 1.0, true, false);
        let (mut xl, xr) = music(48000, 21);
        for (k, bad) in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30].into_iter().enumerate() {
            xl[1000 + k * 7] = bad;
        }
        let (ol, or) = render_new(&dsp, &xl, &xr, 512);
        assert!(ol.iter().chain(or.iter()).all(|v| v.is_finite() && v.abs() < 1.0));
        // One absurd sample is clamped to 32 and decays like any loud sound: gone (the room asleep) well within 20 s.
        let z = vec![0.0f32; 48000 * 20];
        let (ol, or) = render_new(&dsp, &z, &z, 512);
        let late = ol[48000 * 18..].iter().chain(or[48000 * 18..].iter()).fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(late == 0.0 && dsp.spatial_asleep(), "tail still {late} 18 seconds after the input ended");
    }

    #[test]
    fn the_tail_goes_on_after_the_input_stops_and_follows_the_volume() {
        let (xl, xr) = music(24000, 31);
        let rms = |dgain: f32| {
            let dsp = DspEngine::new();
            let mut st = spatial_state("livingRoom", 100.0);
            st.peak_limiter = false;
            dsp.compile_and_publish(&st, 48000.0, dgain, true, false);
            // settle the ramps on a quiet stretch first
            render_new(&dsp, &vec![0.0; 24000], &vec![0.0; 24000], 512);
            render_new(&dsp, &xl, &xr, 512);
            let z = vec![0.0f32; 48000];
            let (ol, _) = render_new(&dsp, &z, &z, 512);
            let tail = &ol[4800..14400];
            (tail.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt()
        };
        let (full, half) = (rms(1.0), rms(0.5));
        assert!(full > 1e-4, "no tail: {full}");
        assert!((half / full - 0.5).abs() < 0.02, "volume does not scale the tail: {}", half / full);
    }

    #[test]
    fn a_new_reset_generation_leaves_no_old_tail() {
        let dsp = DspEngine::new();
        let st = spatial_state("cathedral", 100.0);
        dsp.compile_and_publish(&st, 48000.0, 1.0, true, false);
        let (xl, xr) = music(24000, 41);
        render_new(&dsp, &xl, &xr, 512);
        dsp.compile_and_publish(&st, 48000.0, 1.0, true, true);
        let z = vec![0.0f32; 24000];
        let (ol, or) = render_new(&dsp, &z, &z, 512);
        assert!(ol.iter().chain(or.iter()).all(|v| *v == 0.0), "old tail on the new device");
    }

    /// Line I for the whole chain: no allocation in push or render across space changes, sleep and reset, and no
    /// subnormal number in the room every 8th callback until it sleeps.
    #[test]
    fn no_allocation_and_no_subnormals_in_the_whole_chain() {
        use crate::dsp::counting_alloc::allocations;
        let dsp = DspEngine::new();
        dsp.reset_bridge(48000.0);
        let (xl, xr) = music(512, 51);
        let zeros = vec![0.0f32; 512];
        let (mut ol, mut or) = (vec![0.0f32; 512], vec![0.0f32; 512]);
        let (mut spent, mut subnormals, mut callbacks) = (0usize, 0usize, 0usize);
        let mut step = |dsp: &DspEngine, silent: bool, spent: &mut usize, subnormals: &mut usize, callbacks: &mut usize| {
            let (l, r) = if silent { (&zeros, &zeros) } else { (&xl, &xr) };
            let before = allocations();
            unsafe {
                dsp.push_tap_input(l.as_ptr(), r.as_ptr(), 1, 512, 48000.0);
                dsp.render_output_planar(ol.as_mut_ptr(), or.as_mut_ptr(), 512, 48000.0);
            }
            *spent += allocations() - before;
            if *callbacks % 8 == 0 {
                *subnormals += dsp.spatial_subnormals();
            }
            *callbacks += 1;
        };
        for (space, amount) in [("studio", 50.0), ("cathedral", 100.0), ("livingRoom", 20.0), ("concertHall", 80.0), ("cathedral", 100.0)] {
            dsp.compile_and_publish(&spatial_state(space, amount), 48000.0, 1.0, true, false);
            for _ in 0..120 {
                step(&dsp, false, &mut spent, &mut subnormals, &mut callbacks);
            }
        }
        let mut quiet_callbacks = 0;
        while !dsp.spatial_asleep() && quiet_callbacks < 48000 * 14 / 512 {
            step(&dsp, true, &mut spent, &mut subnormals, &mut callbacks);
            quiet_callbacks += 1;
        }
        assert!(dsp.spatial_asleep(), "the room did not go to sleep");
        dsp.compile_and_publish(&spatial_state("cathedral", 100.0), 48000.0, 1.0, false, true);
        for _ in 0..50 {
            step(&dsp, false, &mut spent, &mut subnormals, &mut callbacks);
        }
        println!("CHAIN allocations {spent}, subnormals {subnormals}");
        assert_eq!(spent, 0, "allocations in push or render");
        assert_eq!(subnormals, 0, "subnormal numbers in the room");
    }

    /// Through the real chain (callbacks cut into chunks of at most `BLK` frames): music in Cathedral, the room faded out,
    /// back on later with silence in: no old reverb.
    #[test]
    fn the_old_room_does_not_come_back_through_the_chain() {
        let (xl, xr) = music(48000, 61);
        let z = vec![0.0f32; 48000];
        // Silence while the room is faded out: a step would ring in the EQ, and that is new sound for the room.
        for callback in [512usize, 128, 100] {
            for (name, faded) in [("switched off", {
                let mut s = spatial_state("cathedral", 100.0);
                s.spatial_enabled = false;
                s
            }), ("amount 0", spatial_state("cathedral", 0.0))] {
                let dsp = DspEngine::new();
                dsp.compile_and_publish(&spatial_state("cathedral", 100.0), 48000.0, 1.0, true, false);
                render_new(&dsp, &xl, &xr, callback);
                dsp.compile_and_publish(&faded, 48000.0, 1.0, true, false);
                render_new(&dsp, &z, &z, callback);
                dsp.compile_and_publish(&spatial_state("cathedral", 100.0), 48000.0, 1.0, true, false);
                let (ol, or) = render_new(&dsp, &z, &z, callback);
                assert!(ol.iter().chain(or.iter()).all(|v| *v == 0.0), "old reverb after {name}, callback {callback}");
            }
        }
    }
}
