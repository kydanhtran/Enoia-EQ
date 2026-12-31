//! CPU cost of the whole chain: tap push, resampler, EQ, limiter, spectrum taps.
//! Release builds only (`cargo test --release perf -- --test-threads=1`), because a debug build says nothing
//! about speed. Run them alone, not beside another build. Figures are milliseconds of CPU thread time per second
//! of audio ("ms/s", 10 ms/s = 1 % of one core): the best of 7 runs of 10 s.

use super::*;
use crate::models::ParametricBand;

const SR: f64 = 48000.0;
const CALLBACK: usize = 512;
const RUNS: usize = 7;
const SECONDS: usize = 10;

fn thread_cpu_seconds() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
}

struct Noise(u64);

impl Noise {
    fn uniform(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
    }

    /// Triangular noise, about -14 dB RMS: with the +9 dB preamp the limiter has work all the time.
    fn music(&mut self) -> f32 {
        (self.uniform() + self.uniform()) * 0.489
    }
}

/// `count` expert bands spread over the spectrum, all with gain, so every stage does real work.
pub fn state_with_bands(count: usize) -> AppState {
    let mut st = AppState::default();
    st.auto_gain_compensate = false; // the +9 dB preamp must reach the limiter
    st.spatial_enabled = true;
    st.spatial_space = "cathedral".to_string();
    st.spatial_amount = 100.0;
    st.active_mode = EqMode::Expert;
    st.master_preamp_db = 9.0;
    let mut bands = Vec::new();
    for i in 0..count {
        bands.push(ParametricBand {
            id: format!("band-{}", i + 1),
            frequency: 40.0 * (16000.0f64 / 40.0).powf(i as f64 / (count.max(2) - 1) as f64),
            gain: if i % 2 == 0 { 3.0 } else { -2.0 },
            bandwidth_oct: 1.0,
            filter_type: FilterType::Peaking,
            bypass: false,
        });
    }
    st.working_expert_bands = bands;
    st
}

pub struct Bench {
    pub dsp: DspEngine,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
}

impl Bench {
    pub fn new(state: &AppState) -> Self {
        let dsp = DspEngine::new();
        dsp.compile_and_publish(state, SR, 1.0, true, true);
        dsp.reset_bridge(SR);
        let n = SECONDS * SR as usize;
        let mut noise = Noise(0x9E3779B97F4A7C15);
        Self {
            dsp,
            in_l: (0..n).map(|_| noise.music()).collect(),
            in_r: (0..n).map(|_| noise.music()).collect(),
            out_l: vec![0.0; CALLBACK],
            out_r: vec![0.0; CALLBACK],
        }
    }

    pub fn in_len(&self) -> usize {
        self.in_l.len()
    }

    /// The tap thread's part of one callback.
    pub fn push(&mut self, from: usize) {
        unsafe { self.dsp.push_tap_input(self.in_l[from..].as_ptr(), self.in_r[from..].as_ptr(), 1, CALLBACK, SR) };
    }

    /// The audio thread's part of one callback.
    pub fn render(&mut self) {
        unsafe { self.dsp.render_output_planar(self.out_l.as_mut_ptr(), self.out_r.as_mut_ptr(), CALLBACK, SR) };
    }

    /// Pushes and renders `frames` frames (a multiple of `CALLBACK`) of the noise, or of silence.
    pub fn run(&mut self, frames: usize, silent: bool) {
        let zeros = [0.0f32; CALLBACK];
        for at in (0..frames).step_by(CALLBACK) {
            let at = at % (self.in_l.len() - CALLBACK + 1) / CALLBACK * CALLBACK;
            let (l, r) = if silent {
                (zeros.as_ptr(), zeros.as_ptr())
            } else {
                (self.in_l[at..].as_ptr(), self.in_r[at..].as_ptr())
            };
            unsafe {
                self.dsp.push_tap_input(l, r, 1, CALLBACK, SR);
                self.dsp
                    .render_output_planar(self.out_l.as_mut_ptr(), self.out_r.as_mut_ptr(), CALLBACK, SR);
            }
        }
    }

    /// Best of `RUNS` runs of `SECONDS` s, in ms/s.
    pub fn measure(&mut self, silent: bool) -> f64 {
        let frames = SECONDS * SR as usize / CALLBACK * CALLBACK;
        self.run(SR as usize * 2, silent); // warm up: prefill, ramps, pages
        let mut best = f64::MAX;
        for _ in 0..RUNS {
            let t = thread_cpu_seconds();
            self.run(frames, silent);
            best = best.min(thread_cpu_seconds() - t);
        }
        best * 1000.0 / SECONDS as f64
    }
}

/// Plays the noise for a second, then silence for `tail_s` seconds, so the filters (and later the room) have ended.
pub fn play_then_rest(b: &mut Bench, tail_s: usize) {
    b.run(SR as usize, false);
    b.run(SR as usize * tail_s / CALLBACK * CALLBACK, true);
}

/// Line A: the whole chain, 31 bands, Cathedral, Amount 100.
#[test]
fn perf_a_whole_chain_31_bands() {
    let mut b = Bench::new(&state_with_bands(31));
    let ms = b.measure(false);
    println!("PERF A whole chain, 31 bands, Cathedral, Amount 100: {ms:.2} ms/s (limit 8; without Spatial 4.2, today 5.06)");
    assert!(ms < 8.0, "{ms:.2} ms/s");
}

/// Line B: the same with 24 bands (the Expert limit).
#[test]
fn perf_b_whole_chain_24_bands() {
    let mut b = Bench::new(&state_with_bands(24));
    let ms = b.measure(false);
    println!("PERF B whole chain, 24 bands, Cathedral, Amount 100: {ms:.2} ms/s (limit 7; without Spatial 3.4, today 4.03)");
    assert!(ms < 7.0, "{ms:.2} ms/s");
}

/// Line F: silence, 24 bands, Spatial on, after the tail (the room asleep).
#[test]
fn perf_f_silence_24_bands() {
    let mut b = Bench::new(&state_with_bands(24));
    play_then_rest(&mut b, 16);
    let ms = b.measure(true);
    println!("PERF F whole chain in silence, 24 bands, Spatial on and asleep: {ms:.2} ms/s (limit 1.2; today 3.77)");
    assert!(ms < 1.2, "{ms:.2} ms/s");
}

/// Line G: one 512-frame callback with everything on, 500 callbacks with a change of space, Amount or switch every
/// 40 callbacks. For each callback the smallest of 15 runs (it removes preemption), then the largest of the 500.
/// 10,667 us are available.
#[test]
fn perf_g_one_callback() {
    let state = |space: &str, amount: f64, on: bool| {
        let mut st = state_with_bands(24);
        st.spatial_space = space.to_string();
        st.spatial_amount = amount;
        st.spatial_enabled = on;
        st
    };
    let script = [
        state("cathedral", 100.0, true),
        state("studio", 100.0, true),
        state("concertHall", 60.0, true),
        state("concertHall", 20.0, true),
        state("livingRoom", 100.0, true),
        state("livingRoom", 100.0, false),
        state("cathedral", 50.0, true),
        state("studio", 50.0, true),
        state("cathedral", 100.0, true),
        state("studio", 0.0, true),
        state("cathedral", 100.0, true),
        state("cathedral", 100.0, true),
        state("concertHall", 100.0, true),
    ];
    let mut best = vec![f64::MAX; 500];
    for _ in 0..15 {
        let mut b = Bench::new(&script[0]);
        b.run(SR as usize, false); // fill the bridge and settle the ramps
        for (k, slot) in best.iter_mut().enumerate() {
            if k % 40 == 0 {
                b.dsp.compile_and_publish(&script[k / 40 % script.len()], SR, 1.0, true, false);
            }
            let from = k * CALLBACK % (b.in_len() - CALLBACK);
            b.push(from);
            let t = std::time::Instant::now();
            b.render();
            *slot = slot.min(t.elapsed().as_secs_f64() * 1e6);
        }
    }
    let mean = best.iter().sum::<f64>() / best.len() as f64;
    let worst = best.iter().cloned().fold(0.0, f64::max);
    println!("PERF G one 512-frame callback: mean {mean:.0} us, worst {worst:.0} us (limit 130; 10667 available)");
    assert!(worst < 130.0, "{worst:.0} us");
}

/// The resampler alone: tap ring push and pull, 10 s of audio per run.
fn resampler_ms(tap_sr: f64, out_sr: f64) -> f64 {
    use super::resampler::TapResamplerBridge;
    let bridge = TapResamplerBridge::new();
    bridge.reset(tap_sr);
    let mut noise = Noise(77);
    let n = 4096;
    let input: Vec<f32> = (0..n * 2).map(|_| noise.music()).collect();
    let (mut ol, mut or) = (vec![0.0f32; CALLBACK], vec![0.0f32; CALLBACK]);
    let mut credit = 0.0f64;
    let mut run = |seconds: usize| {
        let out_frames = seconds * out_sr as usize / CALLBACK * CALLBACK;
        for _ in (0..out_frames).step_by(CALLBACK) {
            credit += CALLBACK as f64 * tap_sr / out_sr;
            let whole = credit as usize;
            credit -= whole as f64;
            let take = whole.min(n);
            unsafe {
                bridge.push_tap_stereo(input.as_ptr(), input.as_ptr().add(1), 2, take, tap_sr);
                bridge.pull_resampled_stereo(&mut ol, &mut or, CALLBACK, out_sr);
            }
        }
    };
    run(2);
    let mut best = f64::MAX;
    for _ in 0..RUNS {
        let t = thread_cpu_seconds();
        run(SECONDS);
        best = best.min(thread_cpu_seconds() - t);
    }
    best * 1000.0 / SECONDS as f64
}

#[test]
fn perf_resampler_alone() {
    let equal = resampler_ms(48000.0, 48000.0);
    let down = resampler_ms(48000.0, 44100.0);
    let up = resampler_ms(44100.0, 48000.0);
    println!("PERF resampler alone: 48->48 {equal:.2} ms/s, 48->44.1 {down:.2} ms/s, 44.1->48 {up:.2} ms/s");
    // The old resampler cost 0.22; the plan allows +1.4.
    assert!(equal < 1.6 && down < 1.6 && up < 1.6);
}

// ---------------------------------------------------------------------------------------------------------------
// The room engine alone (lines C, D, E, H)

use super::spatial::{compile, SpatialEngine, SpatialParams};

struct EngineBench {
    engine: SpatialEngine,
    noise_l: Vec<f64>,
    noise_r: Vec<f64>,
    work_l: Vec<f64>,
    work_r: Vec<f64>,
}

impl EngineBench {
    fn new() -> Self {
        let mut noise = Noise(0xA5A5_1234_5678_9ABC);
        let n = SECONDS * SR as usize;
        Self {
            engine: SpatialEngine::new(),
            noise_l: (0..n).map(|_| noise.music() as f64).collect(),
            noise_r: (0..n).map(|_| noise.music() as f64).collect(),
            work_l: vec![0.0; CALLBACK],
            work_r: vec![0.0; CALLBACK],
        }
    }

    /// `seconds` of noise (copied into the work buffers first) or of silence, in callbacks of 512 frames.
    fn run(&mut self, p: &SpatialParams, seconds: f64, silent: bool) {
        let frames = (seconds * SR) as usize / CALLBACK * CALLBACK;
        for at in (0..frames).step_by(CALLBACK) {
            if silent {
                self.work_l.fill(0.0);
                self.work_r.fill(0.0);
            } else {
                let from = at % (self.noise_l.len() - CALLBACK + 1) / CALLBACK * CALLBACK;
                self.work_l.copy_from_slice(&self.noise_l[from..from + CALLBACK]);
                self.work_r.copy_from_slice(&self.noise_r[from..from + CALLBACK]);
            }
            self.engine.process(p, &mut self.work_l, &mut self.work_r);
        }
    }

    /// Best of `RUNS` runs of 10 s, in ms/s. The copying of the input is measured separately and taken off.
    fn measure(&mut self, p: &SpatialParams, silent: bool) -> f64 {
        self.run(p, 2.0, silent);
        let mut best = f64::MAX;
        for _ in 0..RUNS {
            let t = thread_cpu_seconds();
            self.run(p, SECONDS as f64, silent);
            best = best.min(thread_cpu_seconds() - t);
        }
        best * 1000.0 / SECONDS as f64
    }

    /// Cost of the copying alone, in ms/s.
    fn copying(&mut self, silent: bool) -> f64 {
        let off = compile(false, true, 0, 50.0, SR);
        let mut fresh = Self::new();
        let mut best = f64::MAX;
        for _ in 0..RUNS {
            let t = thread_cpu_seconds();
            fresh.run(&off, SECONDS as f64, silent);
            best = best.min(thread_cpu_seconds() - t);
        }
        best * 1000.0 / SECONDS as f64
    }
}

/// Line C: the room alone, every space, headphones and speakers.
#[test]
fn perf_c_spatial_alone() {
    let mut b = EngineBench::new();
    let copy = b.copying(false);
    let mut worst = 0.0f64;
    for space in 0..super::spatial::SPACES.len() {
        for headphones in [true, false] {
            let p = compile(true, headphones, space, 100.0, SR);
            let ms = (b.measure(&p, false) - copy).max(0.0);
            println!("PERF C Spatial alone, space {space}, headphones {headphones}: {ms:.2} ms/s");
            worst = worst.max(ms);
        }
    }
    println!("PERF C worst: {worst:.2} ms/s (limit 3.5)");
    assert!(worst < 3.5, "{worst:.2} ms/s");
}

/// Line D: switched off. Measured on the input itself (an off engine does not touch it), so no copying is needed.
#[test]
fn perf_d_spatial_off() {
    let mut b = EngineBench::new();
    let p = compile(false, true, 0, 50.0, SR);
    let mut best = f64::MAX;
    for _ in 0..RUNS {
        let t = thread_cpu_seconds();
        for at in (0..SECONDS * SR as usize / CALLBACK * CALLBACK).step_by(CALLBACK) {
            b.engine.process(&p, &mut b.noise_l[at..at + CALLBACK], &mut b.noise_r[at..at + CALLBACK]);
        }
        best = best.min(thread_cpu_seconds() - t);
    }
    let ms = best * 1000.0 / SECONDS as f64;
    println!("PERF D Spatial off: {ms:.4} ms/s (limit 0.05)");
    assert!(ms < 0.05, "{ms:.4} ms/s");
}

/// Line E: asleep in silence, after the tail has ended.
#[test]
fn perf_e_spatial_asleep() {
    let mut b = EngineBench::new();
    let p = compile(true, true, 3, 100.0, SR);
    b.run(&p, 1.0, false);
    b.run(&p, 14.0, true);
    assert!(b.engine.is_asleep(), "the room did not go to sleep");
    let ms = b.measure(&p, true) - b.copying(true);
    println!("PERF E Spatial asleep: {:.4} ms/s (limit 0.1)", ms.max(0.0));
    assert!(ms < 0.1, "{ms:.4} ms/s");
}

/// Line H: the tail costs no more than playing (limit 1.3 times). Cathedral, both directly after the sound stops.
#[test]
fn perf_h_tail_against_playing() {
    let mut b = EngineBench::new();
    let p = compile(true, true, 3, 100.0, SR);
    let playing = b.measure(&p, false);
    let mut tail = f64::MAX;
    for _ in 0..RUNS {
        b.run(&p, 1.0, false);
        let t = thread_cpu_seconds();
        b.run(&p, 3.0, true);
        tail = tail.min((thread_cpu_seconds() - t) / 3.0 * 1000.0);
    }
    let copy_play = EngineBench::new().copying(false);
    let copy_tail = EngineBench::new().copying(true);
    let (playing, tail) = (playing - copy_play, tail - copy_tail);
    println!("PERF H tail {tail:.2} ms/s against playing {playing:.2} ms/s: {:.2}x (limit 1.3)", tail / playing);
    assert!(tail < 1.3 * playing);
}
