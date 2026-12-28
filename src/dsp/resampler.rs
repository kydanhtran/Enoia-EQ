use std::cell::UnsafeCell;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

const CAPACITY: usize = 32768; // frames (power of 2)
const MASK: usize = CAPACITY - 1;

/// Taps of the interpolation filter. The output point lies between taps `CENTER` and `CENTER + 1`.
const TAPS: usize = 32;
const CENTER: usize = TAPS / 2 - 1;
/// Positions between two input samples that have their own set of weights; in between, the weights are
/// interpolated linearly (error about -98 dB).
const PHASES: usize = 256;
/// Window shape. Beta 8 leaves a passband ripple of -84 dB at worst (-79 dB for 48 -> 44.1 kHz); 9.5 gives -89 dB or better.
/// At equal rates it is flat to 18 kHz within 0.01 dB; for 48 -> 44.1 kHz the cutoff is lower and 18 kHz drops by about 0.5 dB.
const KAISER_BETA: f64 = 9.5;
/// Cutoff (-6 dB) as a fraction of the lower of the two sample rates.
const CUTOFF: f64 = 0.46;

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..40 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-17 * sum {
            break;
        }
    }
    sum
}

/// Windowed-sinc weights for 256 + 1 positions, each normalised to a sum of 1 (no level error at DC), stored as
/// the weights themselves and their step to the next position.
pub struct SincTable {
    base: Box<[f32]>,
    delta: Box<[f32]>,
    /// Cutoff as a fraction of the input rate that the weights were built for.
    cutoff: f64,
}

impl SincTable {
    pub fn new(cutoff: f64) -> Self {
        let mut t = Self {
            base: vec![0.0; (PHASES + 1) * TAPS].into_boxed_slice(),
            delta: vec![0.0; PHASES * TAPS].into_boxed_slice(),
            cutoff: 0.0,
        };
        t.rebuild(cutoff);
        t
    }

    pub fn cutoff(&self) -> f64 {
        self.cutoff
    }

    /// Fills the table in place; no allocation. Costs a few hundred microseconds.
    pub fn rebuild(&mut self, cutoff: f64) {
        self.cutoff = cutoff;
        let i0_beta = bessel_i0(KAISER_BETA);
        let half = (TAPS / 2) as f64;
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut self.base[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            let mut w = [0.0f64; TAPS];
            for (j, v) in w.iter_mut().enumerate() {
                let d = j as f64 - CENTER as f64 - frac;
                let x = 2.0 * cutoff * d;
                let sinc = if x.abs() < 1e-12 { 1.0 } else { (PI * x).sin() / (PI * x) };
                let r = (d / half).clamp(-1.0, 1.0);
                let kaiser = bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / i0_beta;
                *v = sinc * kaiser;
                sum += *v;
            }
            for (o, v) in row.iter_mut().zip(w.iter()) {
                *o = (v / sum) as f32;
            }
        }
        for p in 0..PHASES {
            for j in 0..TAPS {
                self.delta[p * TAPS + j] = self.base[(p + 1) * TAPS + j] - self.base[p * TAPS + j];
            }
        }
    }

    /// One output value for a window of `TAPS` input samples; `frac` in [0, 1) is the distance behind
    /// the sample at index `CENTER`. Eight partial sums per dot product, so the compiler can use vector lanes.
    #[inline(always)]
    pub fn interpolate(&self, win_l: &[f32], win_r: &[f32], frac: f64) -> (f64, f64) {
        let pos = (frac * PHASES as f64).clamp(0.0, PHASES as f64 - 1e-6);
        let p = pos as usize;
        let a = (pos - p as f64) as f32;
        let h = &self.base[p * TAPS..(p + 1) * TAPS];
        let d = &self.delta[p * TAPS..(p + 1) * TAPS];
        let (win_l, win_r) = (&win_l[..TAPS], &win_r[..TAPS]);
        let mut acc = [[0.0f32; 8]; 4];
        for c in 0..TAPS / 8 {
            for k in 0..8 {
                let i = c * 8 + k;
                acc[0][k] += win_l[i] * h[i];
                acc[1][k] += win_l[i] * d[i];
                acc[2][k] += win_r[i] * h[i];
                acc[3][k] += win_r[i] * d[i];
            }
        }
        let sum = |v: &[f32; 8]| ((v[0] + v[4]) + (v[1] + v[5])) + ((v[2] + v[6]) + (v[3] + v[7]));
        let (bl, dl, br, dr) = (sum(&acc[0]), sum(&acc[1]), sum(&acc[2]), sum(&acc[3]));
        ((bl + a * dl) as f64, (br + a * dr) as f64)
    }
}

/// The last `TAPS` input samples of both channels, oldest first, readable as one straight slice.
struct History {
    l: [f32; TAPS * 2],
    r: [f32; TAPS * 2],
    pos: usize,
}

impl History {
    const fn new() -> Self {
        Self { l: [0.0; TAPS * 2], r: [0.0; TAPS * 2], pos: 0 }
    }

    #[inline(always)]
    fn push(&mut self, l: f32, r: f32) {
        self.l[self.pos] = l;
        self.l[self.pos + TAPS] = l;
        self.r[self.pos] = r;
        self.r[self.pos + TAPS] = r;
        self.pos = (self.pos + 1) % TAPS;
    }

    #[inline(always)]
    fn window(&self) -> (&[f32], &[f32]) {
        (&self.l[self.pos..self.pos + TAPS], &self.r[self.pos..self.pos + TAPS])
    }
}

struct ResamplerConsumerState {
    prefilling: bool,
    empty_streak: u32,
    frac: f64,
    smooth_fill_err: f64,
    hist: History,
    /// Consecutive all-zero input frames, counted up to `TAPS`. At `TAPS` the whole window is zero and so is the output.
    zero_run: usize,
    table: SincTable,
    last_out_l: f64,
    last_out_r: f64,
    fade_left: usize,
    fade_total: usize,
}

impl ResamplerConsumerState {
    /// Back to the start of a stream. The weight table stays: it depends on the rates only.
    fn restart(&mut self) {
        self.prefilling = true;
        self.empty_streak = 0;
        self.frac = 0.0;
        self.smooth_fill_err = 0.0;
        self.hist = History::new();
        self.zero_run = 0;
        self.last_out_l = 0.0;
        self.last_out_r = 0.0;
        self.fade_left = 0;
        self.fade_total = 512;
    }
}

impl Default for ResamplerConsumerState {
    fn default() -> Self {
        Self {
            prefilling: true,
            empty_streak: 0,
            frac: 0.0,
            smooth_fill_err: 0.0,
            hist: History::new(),
            zero_run: 0,
            table: SincTable::new(CUTOFF),
            last_out_l: 0.0,
            last_out_r: 0.0,
            fade_left: 0,
            fade_total: 512,
        }
    }
}

/// Lock-free SPSC stereo ring buffer + adaptive PI windowed-sinc resampler decoupling
/// Stage 1 (CoreAudio Process Tap IOProc) from Stage 2 (AUHAL Output Render Callback).
pub struct TapResamplerBridge {
    buf: Box<[AtomicU32]>,
    write_frames: AtomicUsize,
    read_frames: AtomicUsize,
    tap_sr_bits: AtomicU64,
    max_tap_chunk: AtomicUsize,
    tap_callbacks: AtomicU64,
    consumer: UnsafeCell<ResamplerConsumerState>,
}

unsafe impl Send for TapResamplerBridge {}
unsafe impl Sync for TapResamplerBridge {}

impl TapResamplerBridge {
    pub fn new() -> Self {
        let vec: Vec<AtomicU32> = (0..CAPACITY * 2).map(|_| AtomicU32::new(0)).collect();
        Self {
            buf: vec.into_boxed_slice(),
            write_frames: AtomicUsize::new(0),
            read_frames: AtomicUsize::new(0),
            tap_sr_bits: AtomicU64::new(48000.0f64.to_bits()),
            max_tap_chunk: AtomicUsize::new(512),
            tap_callbacks: AtomicU64::new(0),
            consumer: UnsafeCell::new(ResamplerConsumerState::default()),
        }
    }

    pub fn reset(&self, initial_tap_sr: f64) {
        self.write_frames.store(0, Ordering::Release);
        self.read_frames.store(0, Ordering::Release);
        self.max_tap_chunk.store(512, Ordering::Relaxed);
        self.tap_sr_bits.store(
            initial_tap_sr.max(8000.0).to_bits(),
            Ordering::Relaxed,
        );
        unsafe {
            (*self.consumer.get()).restart();
        }
    }

    pub fn tap_sample_rate(&self) -> f64 {
        f64::from_bits(self.tap_sr_bits.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    pub fn tap_callbacks(&self) -> u64 {
        self.tap_callbacks.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn current_fill_frames(&self) -> usize {
        let w = self.write_frames.load(Ordering::Acquire);
        let r = self.read_frames.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    #[inline(always)]
    fn read_slot(&self, idx: usize) -> (f64, f64) {
        let base = (idx & MASK) * 2;
        let l = f32::from_bits(self.buf[base].load(Ordering::Relaxed)) as f64;
        let r = f32::from_bits(self.buf[base + 1].load(Ordering::Relaxed)) as f64;
        (l, r)
    }

    /// Producer side (Stage 1 Tap IOProc): lock-free, zero allocations.
    /// Returns max absolute input amplitude for silence/TCC telemetry.
    #[inline]
    pub unsafe fn push_tap_stereo(
        &self,
        in_l: *const f32,
        in_r: *const f32,
        in_stride: usize,
        frames: usize,
        tap_sr: f64,
    ) -> f32 {
        self.tap_callbacks.fetch_add(1, Ordering::Release);
        if tap_sr > 8000.0 && tap_sr.is_finite() {
            self.tap_sr_bits.store(tap_sr.to_bits(), Ordering::Relaxed);
        }
        if frames == 0 || in_l.is_null() || in_r.is_null() {
            return 0.0;
        }

        let prev_max = self.max_tap_chunk.load(Ordering::Relaxed);
        if frames > prev_max && frames <= 8192 {
            self.max_tap_chunk.store(frames, Ordering::Relaxed);
        }

        let w = self.write_frames.load(Ordering::Relaxed);
        let r = self.read_frames.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = CAPACITY.saturating_sub(used);
        let to_write = frames.min(free);

        let mut max_abs = 0.0_f32;
        for i in 0..to_write {
            let l_raw = *in_l.add(i * in_stride);
            let r_raw = *in_r.add(i * in_stride);
            let l = if l_raw.is_finite() { l_raw } else { 0.0 };
            let r = if r_raw.is_finite() { r_raw } else { 0.0 };
            let a = l.abs().max(r.abs());
            if a > max_abs {
                max_abs = a;
            }
            let base = ((w.wrapping_add(i)) & MASK) * 2;
            self.buf[base].store(l.to_bits(), Ordering::Relaxed);
            self.buf[base + 1].store(r.to_bits(), Ordering::Relaxed);
        }

        self.write_frames
            .store(w.wrapping_add(to_write), Ordering::Release);
        max_abs
    }

    /// Loads `TAPS` frames from `r` into an empty history; the first output lies at the centre tap.
    #[inline]
    fn load_history(&self, cs: &mut ResamplerConsumerState, r: usize) {
        cs.hist = History::new();
        cs.zero_run = 0;
        for k in 0..TAPS {
            let (l, rr) = self.read_slot(r.wrapping_add(k));
            cs.hist.push(l as f32, rr as f32);
        }
    }

    /// Consumer side (Stage 2 AUHAL Output Render Callback): lock-free, zero allocations.
    #[inline]
    pub unsafe fn pull_resampled_stereo(
        &self,
        out_l: &mut [f32],
        out_r: &mut [f32],
        frames: usize,
        out_sr: f64,
    ) -> bool {
        let cs = &mut *self.consumer.get();
        let w = self.write_frames.load(Ordering::Acquire);
        let mut r = self.read_frames.load(Ordering::Relaxed);
        let mut avail = w.wrapping_sub(r);

        let max_chunk = self.max_tap_chunk.load(Ordering::Relaxed);
        let target_fill = (2 * max_chunk.max(frames) + 1024).clamp(2048, 6144);
        let sr_out = out_sr.max(8000.0);
        let tap_sr = f64::from_bits(self.tap_sr_bits.load(Ordering::Relaxed)).max(8000.0);

        // The cutoff follows the lower of the two rates. Normally this is settled while the ring is still filling.
        let cutoff = CUTOFF * (sr_out / tap_sr).min(1.0);
        if (cutoff - cs.table.cutoff()).abs() > 1e-9 {
            cs.table.rebuild(cutoff);
        }

        if cs.prefilling {
            if avail < target_fill {
                out_l[..frames].fill(0.0);
                out_r[..frames].fill(0.0);
                return false;
            }
            self.load_history(cs, r);
            r = r.wrapping_add(TAPS);
            self.read_frames.store(r, Ordering::Release);
            cs.frac = 0.0;
            cs.prefilling = false;
            cs.empty_streak = 0;
            cs.smooth_fill_err = 0.0;
            let fade_len = ((sr_out * 0.012) as usize).clamp(64, 1024);
            cs.fade_total = fade_len;
            cs.fade_left = fade_len;
            avail = w.wrapping_sub(r);
        }

        // Massive stall recovery: keep latency bounded without audible clicks
        if avail > target_fill * 3 {
            r = w.wrapping_sub(target_fill);
            self.load_history(cs, r);
            r = r.wrapping_add(TAPS);
            self.read_frames.store(r, Ordering::Release);
            cs.frac = 0.0;
            cs.smooth_fill_err = 0.0;
            let fade_len = ((sr_out * 0.012) as usize).clamp(64, 1024);
            cs.fade_total = fade_len;
            cs.fade_left = fade_len;
            avail = w.wrapping_sub(r);
        }

        if avail == 0 && cs.frac >= 1.0 {
            for i in 0..frames {
                cs.last_out_l *= 0.96;
                cs.last_out_r *= 0.96;
                out_l[i] = cs.last_out_l as f32;
                out_r[i] = cs.last_out_r as f32;
            }
            cs.empty_streak = cs.empty_streak.saturating_add(1);
            if cs.empty_streak >= 6 {
                cs.prefilling = true;
                cs.fade_left = 0;
            }
            return false;
        }
        cs.empty_streak = 0;

        let nominal_ratio = (tap_sr / sr_out).clamp(0.25, 4.0);
        let fill_err = (avail as f64) - (target_fill as f64);
        cs.smooth_fill_err += 0.004 * (fill_err - cs.smooth_fill_err);
        let step = nominal_ratio * (1.0 + (cs.smooth_fill_err * 0.000006).clamp(-0.0025, 0.0025));

        for i in 0..frames {
            while cs.frac >= 1.0 {
                if w.wrapping_sub(r) == 0 {
                    break;
                }
                let (nl, nr) = self.read_slot(r);
                r = r.wrapping_add(1);
                cs.hist.push(nl as f32, nr as f32);
                cs.zero_run = if nl == 0.0 && nr == 0.0 { (cs.zero_run + 1).min(TAPS) } else { 0 };
                cs.frac -= 1.0;
            }

            let (mut yl, mut yr) = if cs.zero_run >= TAPS {
                // Silence in, silence out: nothing to filter.
                (0.0, 0.0)
            } else {
                let (win_l, win_r) = cs.hist.window();
                cs.table.interpolate(win_l, win_r, cs.frac.clamp(0.0, 1.0))
            };

            if cs.fade_left > 0 {
                let done = cs.fade_total - cs.fade_left;
                let ft = done as f64 / cs.fade_total as f64;
                let fade = 0.5 * (1.0 - (std::f64::consts::PI * ft).cos());
                yl *= fade;
                yr *= fade;
                cs.fade_left -= 1;
            }

            cs.last_out_l = yl;
            cs.last_out_r = yr;
            out_l[i] = yl as f32;
            out_r[i] = yr as f32;
            cs.frac += step;
        }

        self.read_frames.store(r, Ordering::Release);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn resampler_48k_to_44k1_bursty_bluetooth_sine_continuity() {
        let bridge = TapResamplerBridge::new();
        let tap_sr = 48000.0;
        let out_sr = 44100.0;
        let freq = 440.0;

        let burst_pattern = [256usize, 512, 0, 1024, 1536, 512, 0, 512];
        let mut pat_idx = 0usize;
        let mut in_phase = 0usize;

        let mut out_l = [0.0f32; 1024];
        let mut out_r = [0.0f32; 1024];

        let mut started = false;
        let mut prev_l = 0.0f32;
        let mut prev_r = 0.0f32;
        let mut max_jump = 0.0f32;
        let mut active_chunks = 0usize;

        // Simulate ~3 seconds (130 output callbacks of 1024 frames @ 44.1 kHz)
        // Average input per 1024 output frames is 1024 * 48000/44100 ≈ 1114.5 frames
        let mut credit = 0.0f64;
        for _tick in 0..135 {
            credit += 1024.0 * (tap_sr / out_sr);
            while credit >= 512.0 {
                let chunk = burst_pattern[pat_idx % burst_pattern.len()];
                pat_idx += 1;
                if chunk == 0 {
                    continue;
                }
                let take = chunk.min(2048);
                let mut buf = vec![0.0f32; take * 2];
                for i in 0..take {
                    let s = (2.0 * PI * freq * (in_phase + i) as f64 / tap_sr).sin() as f32 * 0.6;
                    buf[i * 2] = s;
                    buf[i * 2 + 1] = -s;
                }
                in_phase += take;
                credit -= take as f64;
                unsafe {
                    bridge.push_tap_stereo(buf.as_ptr(), buf.as_ptr().add(1), 2, take, tap_sr);
                }
            }

            let ok = unsafe { bridge.pull_resampled_stereo(&mut out_l, &mut out_r, 1024, out_sr) };
            if ok {
                active_chunks += 1;
                // After initial 12ms fade-in (~530 samples), verify sample-to-sample continuity
                for i in 0..1024 {
                    if started && active_chunks > 2 {
                        let jl = (out_l[i] - prev_l).abs();
                        let jr = (out_r[i] - prev_r).abs();
                        max_jump = max_jump.max(jl).max(jr);
                    }
                    prev_l = out_l[i];
                    prev_r = out_r[i];
                    started = true;
                }
            } else if started {
                panic!("unexpected dropout/underrun after prefill!");
            }
        }

        // Max theoretical step of 0.6 * sin(2*pi*440/44100) ≈ 0.0376
        println!("48k->44.1k bursty sine: active_chunks={active_chunks}, max_jump={max_jump:.5}");
        assert!(active_chunks > 110);
        assert!(max_jump < 0.085, "phase discontinuity detected: max_jump={max_jump}");
    }

    #[test]
    fn resampler_long_run_clock_skew_stability() {
        let bridge = TapResamplerBridge::new();
        let tap_sr = 48000.0;
        let out_sr = 48000.0 * 0.99992; // +80 ppm faster producer
        let mut out_l = [0.0f32; 512];
        let mut out_r = [0.0f32; 512];
        let mut in_buf = [0.0f32; 1024];

        let mut min_fill = usize::MAX;
        let mut max_fill = 0usize;
        for step in 0..800 {
            for i in 0..512 {
                let s = ((step * 512 + i) as f64 * 0.05).sin() as f32 * 0.5;
                in_buf[i * 2] = s;
                in_buf[i * 2 + 1] = s;
            }
            unsafe {
                bridge.push_tap_stereo(in_buf.as_ptr(), in_buf.as_ptr().add(1), 2, 512, tap_sr);
                let ok = bridge.pull_resampled_stereo(&mut out_l, &mut out_r, 512, out_sr);
                if step > 12 {
                    assert!(ok, "underrun at step {step}");
                    let fill = bridge.current_fill_frames();
                    min_fill = min_fill.min(fill);
                    max_fill = max_fill.max(fill);
                }
            }
        }
        println!("+80ppm skew fill range: min={min_fill}, max={max_fill}");
        assert!(min_fill >= 1024 && max_fill <= 6144);
    }

    /// Response of the table to a complex tone of `f` (as a fraction of the input rate), at `frac`.
    /// Returns (gain, complex error against the ideal value, both relative to a tone of amplitude 1).
    fn response(t: &SincTable, f: f64, frac: f64) -> (f64, f64) {
        let w = 2.0 * PI * f;
        let cos: Vec<f32> = (0..TAPS).map(|j| (w * j as f64).cos() as f32).collect();
        let sin: Vec<f32> = (0..TAPS).map(|j| (w * j as f64).sin() as f32).collect();
        let (c, s) = t.interpolate(&cos, &sin, frac);
        let at = w * (CENTER as f64 + frac);
        let err = ((c - at.cos()).powi(2) + (s - at.sin()).powi(2)).sqrt();
        (c.hypot(s), err)
    }

    #[test]
    fn sinc_table_error_against_the_ideal_value() {
        // 48 -> 48, 44.1 -> 48 (cutoff 0.46) and 48 -> 44.1 (cutoff 0.46 x 44.1 / 48)
        for (name, cutoff) in [("48->48 and 44.1->48", 0.46), ("48->44.1", 0.46 * 44100.0 / 48000.0)] {
            let t = SincTable::new(cutoff);
            let mut worst_db = f64::MIN;
            for (hz, rate) in [(100.0, 48000.0), (1000.0, 48000.0), (5000.0, 48000.0), (10000.0, 48000.0), (15000.0, 48000.0)] {
                let mut worst = 0.0f64;
                for k in 0..997 {
                    let frac = (k as f64 * 0.618033988) % 1.0;
                    worst = worst.max(response(&t, hz / rate, frac).1);
                }
                let db = 20.0 * worst.log10();
                println!("RESAMPLER error {name} at {hz:>7.0} Hz: {db:.1} dB");
                worst_db = worst_db.max(db);
            }
            assert!(worst_db < -86.0, "{name}: worst error {worst_db:.1} dB");
        }
    }

    #[test]
    fn sinc_table_is_flat_to_18_khz_at_equal_rates() {
        let t = SincTable::new(0.46);
        let mut worst = 0.0f64;
        for k in 0..=180 {
            let f = k as f64 * 100.0 / 48000.0;
            for q in 0..17 {
                let g = response(&t, f, q as f64 / 17.0).0;
                worst = worst.max((20.0 * g.log10()).abs());
            }
        }
        println!("RESAMPLER flatness 0 to 18 kHz at 48 kHz: within {worst:.3} dB");
        assert!(worst < 0.35, "{worst:.3} dB");
    }

    #[test]
    fn sinc_table_delay_is_sixteen_samples() {
        let t = SincTable::new(0.46);
        let ramp: Vec<f32> = (0..TAPS).map(|j| j as f32).collect();
        for frac in [0.0, 0.25, 0.5, 0.9] {
            // A ramp passes through unchanged but delayed: its value at the output point is CENTER + frac.
            let (v, _) = t.interpolate(&ramp, &ramp, frac);
            assert!((v - (CENTER as f64 + frac)).abs() < 2e-3, "frac {frac}: {v}");
        }
        println!("RESAMPLER delay: {} samples = {:.3} ms at 48 kHz", CENTER + 1, (CENTER + 1) as f64 / 48.0);
        let sum: f32 = t.base[..TAPS].iter().sum();
        assert!((sum - 1.0).abs() < 1e-6);
    }

    #[test]
    fn bridge_passes_a_tone_without_level_error_and_with_stable_delay() {
        for (tap_sr, out_sr) in [(48000.0, 48000.0), (48000.0, 44100.0), (44100.0, 48000.0)] {
            let bridge = TapResamplerBridge::new();
            bridge.reset(tap_sr);
            let f = 12000.0;
            let mut out = Vec::new();
            let mut in_phase = 0usize;
            let mut credit = 0.0f64;
            let (mut ol, mut or) = (vec![0.0f32; 512], vec![0.0f32; 512]);
            for _ in 0..300 {
                credit += 512.0 * tap_sr / out_sr;
                let take = credit as usize;
                credit -= take as f64;
                let buf: Vec<f32> = (0..take * 2)
                    .map(|k| (0.5 * (2.0 * PI * f * (in_phase + k / 2) as f64 / tap_sr).sin()) as f32)
                    .collect();
                in_phase += take;
                unsafe {
                    bridge.push_tap_stereo(buf.as_ptr(), buf.as_ptr().add(1), 2, take, tap_sr);
                    bridge.pull_resampled_stereo(&mut ol, &mut or, 512, out_sr);
                }
                out.extend_from_slice(&ol);
            }
            // level of a 12 kHz tone (0.5) after the start-up fade
            let tail = &out[out.len() - 8192..];
            let rms = (tail.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
            let db = 20.0 * (rms / (0.5 / 2f64.sqrt())).log10();
            println!("RESAMPLER bridge {tap_sr}->{out_sr}: 12 kHz level {db:+.3} dB");
            assert!(db.abs() < 0.1, "{tap_sr}->{out_sr}: {db} dB");
        }
    }

    #[test]
    fn silence_in_gives_exact_silence_out_and_sound_returns() {
        let bridge = TapResamplerBridge::new();
        bridge.reset(48000.0);
        let (mut ol, mut or) = (vec![0.0f32; 512], vec![0.0f32; 512]);
        let mut sound = Vec::new();
        for step in 0..60 {
            let loud = step < 20 || step >= 40;
            let buf: Vec<f32> = (0..1024).map(|k| if loud { 0.3 * ((step * 512 + k / 2) as f32 * 0.07).sin() } else { 0.0 }).collect();
            unsafe {
                bridge.push_tap_stereo(buf.as_ptr(), buf.as_ptr().add(1), 2, 512, 48000.0);
                bridge.pull_resampled_stereo(&mut ol, &mut or, 512, 48000.0);
            }
            if step == 39 {
                sound.push(ol.iter().chain(or.iter()).all(|&v| v == 0.0));
            }
            if step >= 42 {
                sound.push(ol.iter().any(|&v| v.abs() > 0.05));
            }
        }
        assert!(sound[0], "no exact silence after the sound stopped");
        assert!(sound[1..].iter().all(|&b| b), "the sound did not come back");
    }
}
