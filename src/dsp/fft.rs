use std::f64::consts::PI;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const FFT_SIZE: usize = 4096;
pub const SPECTRUM_BINS: usize = 96;
const RING_CAPACITY: usize = 16384; // power of two
const RING_MASK: usize = RING_CAPACITY - 1;

/// Lock-free Single-Producer Single-Consumer audio ring buffer for RT -> UI FFT telemetry.
pub struct SpscAudioRing {
    buf: Box<[AtomicU32; RING_CAPACITY]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
}

impl SpscAudioRing {
    pub fn new() -> Self {
        let vec: Vec<AtomicU32> = (0..RING_CAPACITY).map(|_| AtomicU32::new(0)).collect();
        let buf: Box<[AtomicU32; RING_CAPACITY]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            buf,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    pub fn push_sample(&self, sample: f32) {
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= RING_CAPACITY {
            // Drop oldest by advancing read_pos only? No, SPSC rule: producer must not mutate read_pos.
            // Simply overwrite silently? No, better skip write if full so consumer reads contiguous frames.
            return;
        }
        self.buf[w & RING_MASK].store(sample.to_bits(), Ordering::Relaxed);
        self.write_pos.store(w.wrapping_add(1), Ordering::Release);
    }

    /// Drain all currently available samples into `history` rolling buffer (newest at end).
    pub fn drain_into(&self, history: &mut [f32; FFT_SIZE]) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        let available = w.wrapping_sub(r);
        if available == 0 {
            return 0;
        }
        let to_read = available.min(RING_CAPACITY);
        if to_read >= FFT_SIZE {
            let skip = to_read - FFT_SIZE;
            for i in 0..FFT_SIZE {
                let idx = (r.wrapping_add(skip + i)) & RING_MASK;
                history[i] = f32::from_bits(self.buf[idx].load(Ordering::Relaxed));
            }
        } else {
            history.copy_within(to_read..FFT_SIZE, 0);
            let start = FFT_SIZE - to_read;
            for i in 0..to_read {
                let idx = (r.wrapping_add(i)) & RING_MASK;
                history[start + i] = f32::from_bits(self.buf[idx].load(Ordering::Relaxed));
            }
        }
        self.read_pos.store(w, Ordering::Release);
        to_read
    }

    /// Drops everything that is waiting. Reader thread only (the same thread that calls `drain_into`),
    /// so the single-reader rule holds. Keeps a parked ring from filling up and refusing new samples.
    pub fn discard(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }
}

/// Peaks at or below this show as "-inf" on the meters.
pub const QUIET_PEAK_DB: f32 = -85.0;
/// The graph ends at -65 dB; a curve at or below this is not visible.
const FLOOR_BIN_DB: f32 = -66.0;

/// Decides, once per telemetry tick, whether the spectrum is computed and sent. When nothing is visible
/// (both peaks quiet and both curves on the floor) it sends one last frame at the floor and then stays
/// silent until a peak rises above `QUIET_PEAK_DB`. No window and no timer: the caller supplies the tick.
pub struct ParkingAnalyzer {
    analyzer: SpectrumAnalyzer,
    parked: bool,
}

impl ParkingAnalyzer {
    pub fn new() -> Self {
        Self {
            analyzer: SpectrumAnalyzer::new(),
            parked: false,
        }
    }

    /// True after the last frame at the floor was handed out and until sound returns.
    pub fn is_parked(&self) -> bool {
        self.parked
    }

    /// Call on every tick that sends nothing for another reason (hidden window, EQ or spectrum off).
    pub fn wake(&mut self) {
        self.parked = false;
    }

    /// One tick. `None` = send nothing; `Some((pre, post))` = send this frame.
    pub fn tick(
        &mut self,
        pre_ring: &SpscAudioRing,
        post_ring: &SpscAudioRing,
        sample_rate: f64,
        in_db: f32,
        out_db: f32,
    ) -> Option<(Vec<f32>, Vec<f32>)> {
        let quiet = in_db <= QUIET_PEAK_DB && out_db <= QUIET_PEAK_DB;
        if self.parked && quiet {
            // A full ring refuses new samples: keep it fresh for the restart.
            pre_ring.discard();
            post_ring.discard();
            return None;
        }
        self.parked = false;
        let (mut pre, mut post) = self.analyzer.update(pre_ring, post_ring, sample_rate);
        if quiet && self.analyzer.at_floor() {
            self.analyzer.park();
            pre.fill(-96.0);
            post.fill(-96.0);
            self.parked = true;
        }
        Some((pre, post))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Complex {
    re: f64,
    im: f64,
}

/// Pure-Rust 4096-point Hann-windowed Radix-2 FFT mapping to 96 log-spaced frequency bins (20 Hz..20 kHz).
pub struct SpectrumAnalyzer {
    window: Vec<f64>,
    hann_sum: f64,
    work: Vec<Complex>,
    history_pre: [f32; FFT_SIZE],
    history_post: [f32; FFT_SIZE],
    smoothed_pre: [f32; SPECTRUM_BINS],
    smoothed_post: [f32; SPECTRUM_BINS],
    bin_edges_hz: Vec<f64>,
}

impl SpectrumAnalyzer {
    pub fn new() -> Self {
        let mut window = Vec::with_capacity(FFT_SIZE);
        let mut hann_sum = 0.0;
        for i in 0..FFT_SIZE {
            let w = 0.5 * (1.0 - (2.0 * PI * i as f64 / (FFT_SIZE - 1) as f64).cos());
            hann_sum += w;
            window.push(w);
        }

        let mut bin_edges_hz = Vec::with_capacity(SPECTRUM_BINS + 1);
        let f_min = 20.0_f64;
        let f_max = 20000.0_f64;
        for i in 0..=SPECTRUM_BINS {
            let t = i as f64 / SPECTRUM_BINS as f64;
            bin_edges_hz.push(f_min * (f_max / f_min).powf(t));
        }

        Self {
            window,
            hann_sum,
            work: vec![Complex::default(); FFT_SIZE],
            history_pre: [0.0; FFT_SIZE],
            history_post: [0.0; FFT_SIZE],
            smoothed_pre: [-96.0; SPECTRUM_BINS],
            smoothed_post: [-96.0; SPECTRUM_BINS],
            bin_edges_hz,
        }
    }

    pub fn update(
        &mut self,
        pre_ring: &SpscAudioRing,
        post_ring: &SpscAudioRing,
        sample_rate: f64,
    ) -> (Vec<f32>, Vec<f32>) {
        let got_pre = pre_ring.drain_into(&mut self.history_pre);
        let got_post = post_ring.drain_into(&mut self.history_post);

        if got_pre == 0 && got_post == 0 {
            // Gently decay toward floor if no new samples arrived
            for v in self.smoothed_pre.iter_mut() {
                *v = (*v * 0.85 + (-96.0) * 0.15).max(-96.0);
            }
            for v in self.smoothed_post.iter_mut() {
                *v = (*v * 0.85 + (-96.0) * 0.15).max(-96.0);
            }
            return (self.smoothed_pre.to_vec(), self.smoothed_post.to_vec());
        }

        let sr = sample_rate.max(8000.0);
        let raw_pre = self.compute_bins(&self.history_pre.clone(), sr);
        let raw_post = self.compute_bins(&self.history_post.clone(), sr);

        for i in 0..SPECTRUM_BINS {
            let alpha_pre = if raw_pre[i] > self.smoothed_pre[i] {
                0.55
            } else {
                0.18
            };
            self.smoothed_pre[i] += (raw_pre[i] - self.smoothed_pre[i]) * alpha_pre;

            let alpha_post = if raw_post[i] > self.smoothed_post[i] {
                0.55
            } else {
                0.18
            };
            self.smoothed_post[i] += (raw_post[i] - self.smoothed_post[i]) * alpha_post;
        }

        (self.smoothed_pre.to_vec(), self.smoothed_post.to_vec())
    }

    /// True when every smoothed value of both curves is at or below the bottom of the graph (-65 dB).
    pub fn at_floor(&self) -> bool {
        self.smoothed_pre
            .iter()
            .chain(self.smoothed_post.iter())
            .all(|&v| v <= FLOOR_BIN_DB)
    }

    /// Puts both curves on the floor and forgets the sample history.
    pub fn park(&mut self) {
        self.smoothed_pre = [-96.0; SPECTRUM_BINS];
        self.smoothed_post = [-96.0; SPECTRUM_BINS];
        self.history_pre = [0.0; FFT_SIZE];
        self.history_post = [0.0; FFT_SIZE];
    }

    pub fn compute_bins(&mut self, samples: &[f32; FFT_SIZE], sample_rate: f64) -> [f32; SPECTRUM_BINS] {
        for i in 0..FFT_SIZE {
            self.work[i] = Complex {
                re: samples[i] as f64 * self.window[i],
                im: 0.0,
            };
        }
        fft_in_place(&mut self.work);

        let nyquist_bins = FFT_SIZE / 2;
        let hz_per_bin = sample_rate / FFT_SIZE as f64;
        let norm = 2.0 / self.hann_sum.max(1.0);

        let mut out = [-96.0f32; SPECTRUM_BINS];
        for b in 0..SPECTRUM_BINS {
            let f_lo = self.bin_edges_hz[b];
            let f_hi = self.bin_edges_hz[b + 1];
            let k_lo = ((f_lo / hz_per_bin).floor() as usize).clamp(1, nyquist_bins - 1);
            let k_hi = ((f_hi / hz_per_bin).ceil() as usize).clamp(k_lo, nyquist_bins - 1);

            let mut peak_mag = 0.0_f64;
            for k in k_lo..=k_hi {
                let c = self.work[k];
                let mag = (c.re * c.re + c.im * c.im).sqrt() * norm;
                if mag > peak_mag {
                    peak_mag = mag;
                }
            }
            let db = if peak_mag > 1e-6 {
                (20.0 * peak_mag.log10()).clamp(-96.0, 6.0)
            } else {
                -96.0
            };
            out[b] = db as f32;
        }
        out
    }
}

fn fft_in_place(buf: &mut [Complex]) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());

    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    // Cooley-Tukey butterfly stages
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * PI / len as f64;
        let wlen = Complex {
            re: ang.cos(),
            im: ang.sin(),
        };
        let half = len / 2;
        for start in (0..n).step_by(len) {
            let mut w = Complex { re: 1.0, im: 0.0 };
            for k in 0..half {
                let u = buf[start + k];
                let t_raw = buf[start + k + half];
                let v = Complex {
                    re: t_raw.re * w.re - t_raw.im * w.im,
                    im: t_raw.re * w.im + t_raw.im * w.re,
                };
                buf[start + k] = Complex {
                    re: u.re + v.re,
                    im: u.im + v.im,
                };
                buf[start + k + half] = Complex {
                    re: u.re - v.re,
                    im: u.im - v.im,
                };
                w = Complex {
                    re: w.re * wlen.re - w.im * wlen.im,
                    im: w.re * wlen.im + w.im * wlen.re,
                };
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_detects_1khz_sine_peak_and_low_sidebins() {
        let sr = 48000.0;
        let pre = SpscAudioRing::new();
        let post = SpscAudioRing::new();
        let mut analyzer = SpectrumAnalyzer::new();

        // Feed multiple chunks just like steady-state 35fps telemetry
        let mut bins = Vec::new();
        for chunk in 0..10 {
            for i in 0..FFT_SIZE {
                let n = chunk * FFT_SIZE + i;
                let s = (2.0 * PI * 1000.0 * n as f64 / sr).sin() as f32;
                pre.push_sample(s);
                post.push_sample(s);
            }
            let (b, _) = analyzer.update(&pre, &post, sr);
            bins = b;
        }
        assert_eq!(bins.len(), SPECTRUM_BINS);

        let (peak_idx, &peak_val) = bins
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap();
        // Bin index for 1000 Hz in 20..20000 log scale is ~54
        println!("1kHz peak bin={peak_idx}, value={peak_val} dBFS");
        assert!((51..=57).contains(&peak_idx), "unexpected peak bin {peak_idx}");
        assert!(peak_val > -6.0, "expected > -6 dBFS, got {peak_val}");

        // Check sidebins far from 1 kHz are very low
        assert!(bins[10] < -55.0, "low sidebin too high: {}", bins[10]);
        assert!(bins[85] < -55.0, "high sidebin too high: {}", bins[85]);
    }

    /// Mirrors `DspEngine::peak_telemetry` for one tick.
    fn peak_db(x: f32) -> f32 {
        if x > 1e-5 {
            (20.0 * x.log10()).clamp(-96.0, 12.0)
        } else {
            -96.0
        }
    }

    /// One 40 ms tick at 48 kHz: the audio thread pushes `amp`-sized noise (0 = silence), then the gate decides.
    fn tick(gate: &mut ParkingAnalyzer, pre: &SpscAudioRing, post: &SpscAudioRing, amp: f32, seed: &mut u32) -> Option<(Vec<f32>, Vec<f32>)> {
        let mut peak = 0.0f32;
        for _ in 0..1920 {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let x = ((*seed >> 8) as f32 / 8388608.0 - 1.0) * amp;
            peak = peak.max(x.abs());
            pre.push_sample(x);
            post.push_sample(x);
        }
        let db = peak_db(peak);
        gate.tick(pre, post, 48000.0, db, db)
    }

    #[test]
    fn parks_after_the_sound_ends_and_wakes_in_the_same_tick() {
        let (pre, post) = (SpscAudioRing::new(), SpscAudioRing::new());
        let mut gate = ParkingAnalyzer::new();
        let mut seed = 1u32;
        for _ in 0..50 {
            assert!(tick(&mut gate, &pre, &post, 0.2, &mut seed).is_some(), "playing must always send");
        }
        let mut frames = 0;
        let mut last = None;
        for _ in 0..40 {
            if let Some(f) = tick(&mut gate, &pre, &post, 0.0, &mut seed) {
                frames += 1;
                last = Some(f);
            }
        }
        assert!(frames <= 15, "{frames} frames after the sound ended");
        let (a, b) = last.expect("a last frame");
        assert!(a.iter().chain(b.iter()).all(|&v| v == -96.0), "last frame is not at the floor");
        assert!(gate.is_parked());
        for _ in 0..1000 {
            assert!(tick(&mut gate, &pre, &post, 0.0, &mut seed).is_none(), "message while parked");
        }
        let f = tick(&mut gate, &pre, &post, 0.3, &mut seed);
        let (a, _) = f.expect("a frame in the tick of the first loud sound");
        assert!(a.iter().any(|&v| v > FLOOR_BIN_DB), "the frame does not show the sound");
        assert!(tick(&mut gate, &pre, &post, 0.3, &mut seed).is_some());
    }

    #[test]
    fn very_quiet_noise_parks_at_once() {
        let (pre, post) = (SpscAudioRing::new(), SpscAudioRing::new());
        let mut gate = ParkingAnalyzer::new();
        let mut seed = 7u32;
        let amp = 10f32.powf(-90.0 / 20.0);
        let mut frames = 0;
        for _ in 0..200 {
            if tick(&mut gate, &pre, &post, amp, &mut seed).is_some() {
                frames += 1;
            }
        }
        assert!(frames <= 2, "-90 dB noise sent {frames} frames");
    }

    #[test]
    fn hidden_window_wakes_the_gate() {
        let (pre, post) = (SpscAudioRing::new(), SpscAudioRing::new());
        let mut gate = ParkingAnalyzer::new();
        let mut seed = 3u32;
        for _ in 0..5 {
            tick(&mut gate, &pre, &post, 0.0, &mut seed);
        }
        assert!(tick(&mut gate, &pre, &post, 0.0, &mut seed).is_none());
        gate.wake();
        assert!(tick(&mut gate, &pre, &post, 0.0, &mut seed).is_some(), "one frame after wake so the page is not stale");
    }

    /// Cost of one tick, playing against parked. Release builds only.
    #[cfg(not(debug_assertions))]
    #[test]
    fn perf_tick_cost() {
        let (pre, post) = (SpscAudioRing::new(), SpscAudioRing::new());
        let mut gate = ParkingAnalyzer::new();
        let mut seed = 5u32;
        let time = |gate: &mut ParkingAnalyzer, amp: f32, seed: &mut u32, n: u32| {
            let mut best = f64::MAX;
            for _ in 0..7 {
                let mut total = 0.0;
                for _ in 0..n {
                    // the audio thread's push is not part of the cost
                    let mut peak = 0.0f32;
                    for _ in 0..1920 {
                        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        let x = ((*seed >> 8) as f32 / 8388608.0 - 1.0) * amp;
                        peak = peak.max(x.abs());
                        pre.push_sample(x);
                        post.push_sample(x);
                    }
                    let db = peak_db(peak);
                    let t = std::time::Instant::now();
                    std::hint::black_box(gate.tick(&pre, &post, 48000.0, db, db));
                    total += t.elapsed().as_secs_f64();
                }
                best = best.min(total / n as f64);
            }
            best * 1e6
        };
        let playing = time(&mut gate, 0.2, &mut seed, 100);
        let _ = time(&mut gate, 0.0, &mut seed, 30);
        let parked = time(&mut gate, 0.0, &mut seed, 100);
        println!("PERF telemetry tick: playing {playing:.1} us, parked {parked:.2} us");
        assert!(parked < 5.0, "a parked tick costs {parked} us");
        assert!(parked * 20.0 < playing);
    }
}
