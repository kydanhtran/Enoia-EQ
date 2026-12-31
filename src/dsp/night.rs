//! Night mode: raises quiet passages and lowers loud ones, so a film can be followed at a low volume.
//!
//! A slow level control on the sound as it arrives, before gain and EQ: the EQ settings do not change how it works.
//! It measures the level without the deep bass (which would make everything else pump), falls fast and rises slowly.
//! Below `GATE_DB` the gain is held, so pauses and hiss are not pulled up.
//!
//! Real-time rules as in `spatial`: no allocation, lock or system call in `process`. Off is bit-exact.

use super::voice::LEVELS;
use std::f64::consts::PI;

/// Level that stays as it is, in dBFS (mean square of both channels).
const REFERENCE_DB: f64 = -20.0;
const GATE_DB: f64 = -60.0;
/// Per level: dB of correction for each dB away from the reference, and the most it may raise.
const SETTINGS: [(f64, f64); 3] = [(0.0, 0.0), (0.35, 6.0), (0.6, 12.0)];
const MOST_DOWN_DB: f64 = -18.0;
/// The gain is worked out once per `STEP` samples and moves in a straight line between.
const STEP: usize = 16;

#[derive(Debug, Clone, Copy)]
pub struct NightParams {
    on: bool,
    slope: f64,
    most_up_db: f64,
    highpass: f64,
    /// One-pole factors: level per sample; gain per step when falling, rising and switching off.
    level: f64,
    down: f64,
    up: f64,
    off: f64,
}

pub fn compile(level: &str, sample_rate: f64) -> NightParams {
    let sr = sample_rate.max(8000.0);
    let k = LEVELS.iter().position(|l| *l == level).unwrap_or(0);
    let (slope, most_up_db) = SETTINGS[k];
    let per = |seconds: f64, samples: usize| 1.0 - (-(samples as f64) / (seconds * sr)).exp();
    NightParams {
        on: k > 0,
        slope,
        most_up_db,
        highpass: (-2.0 * PI * 100.0 / sr).exp(),
        level: per(0.03, 1),
        down: per(0.02, STEP),
        up: per(0.8, STEP),
        off: per(0.05, STEP),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NightEngine {
    gain_db: f64,
    gain: f64,
    slope: f64,
    count: usize,
    power: f64,
    high: [f64; 2],
    prev: [f64; 2],
}

impl NightEngine {
    pub fn new() -> Self {
        Self { gain_db: 0.0, gain: 1.0, slope: 0.0, count: 0, power: 0.0, high: [0.0; 2], prev: [0.0; 2] }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    fn at_rest(&self) -> bool {
        self.gain_db == 0.0 && self.gain == 1.0 && self.slope == 0.0
    }

    fn next_step(&mut self, p: &NightParams) {
        let db = 10.0 * (self.power + 1e-15).log10();
        let (target, factor) = if !p.on {
            (0.0, p.off)
        } else if db < GATE_DB {
            (self.gain_db, 0.0)
        } else {
            let t = (p.slope * (REFERENCE_DB - db)).clamp(MOST_DOWN_DB, p.most_up_db);
            (t, if t < self.gain_db { p.down } else { p.up })
        };
        // What is left of rounding in the straight line goes away here
        self.gain = 10f64.powf(self.gain_db / 20.0);
        self.gain_db += (target - self.gain_db) * factor;
        if !p.on && self.gain_db.abs() < 1e-5 {
            self.gain_db = 0.0;
        }
        self.slope = (10f64.powf(self.gain_db / 20.0) - self.gain) / STEP as f64;
    }

    pub fn process(&mut self, p: &NightParams, l: &mut [f64], r: &mut [f64]) {
        if !p.on && self.at_rest() {
            if self.power != 0.0 {
                self.reset();
            }
            return;
        }
        for (l, r) in l.iter_mut().zip(r.iter_mut()) {
            if self.count == 0 {
                self.next_step(p);
            }
            self.count = (self.count + 1) % STEP;
            for (c, x) in [*l, *r].into_iter().enumerate() {
                self.high[c] = p.highpass * (self.high[c] + x - self.prev[c]);
                self.prev[c] = x;
            }
            let now = 0.5 * (self.high[0] * self.high[0] + self.high[1] * self.high[1]);
            self.power += (now - self.power) * p.level;
            self.gain += self.slope;
            *l *= self.gain;
            *r *= self.gain;
        }
        for v in self.high.iter_mut().chain([&mut self.power]) {
            if v.abs() < 1e-30 {
                *v = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48000.0;

    fn tone(level_db: f64, n: usize) -> Vec<f64> {
        let a = 10f64.powf(level_db / 20.0) * 2f64.sqrt();
        (0..n).map(|i| a * (2.0 * PI * 1000.0 * i as f64 / SR).sin()).collect()
    }

    fn run(e: &mut NightEngine, level: &str, x: &[f64], size: usize) -> Vec<f64> {
        let p = compile(level, SR);
        let (mut l, mut r) = (x.to_vec(), x.to_vec());
        for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
            e.process(&p, a, b);
        }
        assert_eq!(l, r, "both sides get the same gain");
        l
    }

    fn rms_db(x: &[f64]) -> f64 {
        10.0 * (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).log10()
    }

    #[test]
    fn quiet_rises_loud_falls_and_the_reference_stays() {
        // input level, output level for low and high
        for (level, low, high) in [(-20.0, -20.0, -20.0), (-6.0, -10.9, -14.4), (-30.0, -26.5, -24.0), (-50.0, -44.0, -38.0)] {
            for (id, want) in [("low", low), ("high", high)] {
                let y = run(&mut NightEngine::new(), id, &tone(level, 48000 * 6), 512);
                let got = rms_db(&y[48000 * 5..]);
                assert!((got - want).abs() < 0.2, "{id}: {level} dB in, {got:.2} dB out, expected {want}");
            }
        }
    }

    #[test]
    fn a_sudden_loud_passage_is_caught_quickly_and_quiet_comes_back_slowly() {
        let mut e = NightEngine::new();
        run(&mut e, "high", &tone(-40.0, 48000 * 4), 512);
        let y = run(&mut e, "high", &tone(-10.0, 48000), 512);
        let settled = rms_db(&y[24000..]);
        assert!(rms_db(&y[7200..9600]) < settled + 1.0, "still loud after 150 ms: {:.1} / {settled:.1}", rms_db(&y[7200..9600]));
        let y = run(&mut e, "high", &tone(-40.0, 48000 * 5), 512);
        assert!(rms_db(&y[9600..14400]) < rms_db(&y[48000 * 4..]) - 6.0, "the gain jumps up after a loud passage");
    }

    #[test]
    fn silence_and_hiss_are_not_pulled_up() {
        let mut e = NightEngine::new();
        let y = run(&mut e, "high", &tone(-75.0, 48000 * 3), 512);
        assert!((rms_db(&y[96000..]) + 75.0).abs() < 0.1);
        assert!(run(&mut e, "high", &vec![0.0; 48000], 512).iter().all(|v| *v == 0.0));
    }

    #[test]
    fn off_is_bit_exact_switching_has_no_click_and_block_size_does_not_matter() {
        let x = tone(-35.0, 48000);
        let go = |size: usize| {
            let mut e = NightEngine::new();
            ["off", "high", "high", "low", "off", "off"].map(|id| run(&mut e, id, &x, size)).concat()
        };
        let y = go(512);
        assert!(y[..48000] == x[..] && y[48000 * 5..] == x[..], "off is not bit-exact");
        let bend = |v: &[f64]| v.windows(3).map(|w| (w[2] - 2.0 * w[1] + w[0]).abs()).fold(0.0, f64::max);
        // the loudest it can get is the high setting's +9 dB on this level
        assert!(bend(&y) < 1.1 * bend(&x) * 10f64.powf(9.0 / 20.0), "click: {:.2}x", bend(&y) / bend(&x));
        let small = go(100);
        assert!(y.iter().zip(&small).all(|(a, b)| (a - b).abs() < 1e-6), "block size changes the sound");
    }
}
