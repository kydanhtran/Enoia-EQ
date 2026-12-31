//! Clear voice: brings speech in a film or podcast forward, on loudspeakers and headphones alike.
//!
//! Speech is nearly always mixed to the centre. In the band that carries consonants (about 0.8 to 4 kHz) the part common
//! to left and right is raised, and the part that differs (music, effects, ambience) is lowered. Bass and treble keep
//! their balance. A trim keeps the loudness of a normal mix, so "louder" is not mistaken for "clearer".
//!
//! Real-time rules as in `spatial`: no allocation, lock or system call in `process`. Off is bit-exact.

use std::f64::consts::PI;

pub const LEVELS: [&str; 3] = ["off", "low", "high"];

/// A known level id; an unknown one gives "off".
pub fn normalise(level: &str) -> &'static str {
    LEVELS.iter().find(|l| **l == level).copied().unwrap_or(LEVELS[0])
}

const CENTRE_HZ: f64 = 1800.0;
const Q: f64 = 0.55;
/// Per level: centre and sides in the voice band, and the trim of everything, in dB.
const SETTINGS: [(f64, f64, f64); 3] = [(0.0, 0.0, 0.0), (3.0, -2.0, -1.1), (6.0, -5.0, -2.4)];
/// Below this step the ramp jumps to its target (-140 dB).
const SETTLED: f64 = 1e-7;

#[derive(Debug, Clone, Copy)]
pub struct VoiceParams {
    /// Band-pass with gain 1 at its centre: `b * (x - x[-2]) - a1 * y[-1] - a2 * y[-2]`.
    b: f64,
    a1: f64,
    a2: f64,
    /// What is added of the band to the centre and to the sides, and the trim.
    target: [f64; 3],
}

pub fn compile(level: &str, sample_rate: f64) -> VoiceParams {
    let level = LEVELS.iter().position(|l| *l == level).unwrap_or(0);
    let w = 2.0 * PI * CENTRE_HZ / sample_rate.max(8000.0);
    let alpha = w.sin() / (2.0 * Q);
    let a0 = 1.0 + alpha;
    let lin = |db: f64| 10f64.powf(db / 20.0);
    let (centre, sides, trim) = SETTINGS[level];
    VoiceParams {
        b: alpha / a0,
        a1: -2.0 * w.cos() / a0,
        a2: (1.0 - alpha) / a0,
        target: [lin(centre) - 1.0, lin(sides) - 1.0, lin(trim)],
    }
}

const REST: [f64; 3] = [0.0, 0.0, 1.0];

#[derive(Debug, Clone, Copy)]
pub struct VoiceEngine {
    now: [f64; 3],
    /// Two states (transposed form) for the centre and for the sides.
    z: [[f64; 2]; 2],
}

impl VoiceEngine {
    pub fn new() -> Self {
        Self { now: REST, z: [[0.0; 2]; 2] }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn process(&mut self, p: &VoiceParams, l: &mut [f64], r: &mut [f64]) {
        if self.now == REST && p.target == REST {
            return;
        }
        for (l, r) in l.iter_mut().zip(r.iter_mut()) {
            let x = [0.5 * (*l + *r), 0.5 * (*l - *r)];
            let mut add = [0.0; 2];
            for c in 0..2 {
                let y = p.b * x[c] + self.z[c][0];
                self.z[c][0] = self.z[c][1] - p.a1 * y;
                self.z[c][1] = -p.b * x[c] - p.a2 * y;
                self.now[c] += (p.target[c] - self.now[c]) * 0.002;
                add[c] = self.now[c] * y;
            }
            self.now[2] += (p.target[2] - self.now[2]) * 0.002;
            *l = (*l + add[0] + add[1]) * self.now[2];
            *r = (*r + add[0] - add[1]) * self.now[2];
        }
        if (0..3).all(|k| (self.now[k] - p.target[k]).abs() < SETTLED) {
            self.now = p.target;
        }
        if self.now == REST {
            self.reset(); // the next start must not hear old states
        }
        for v in self.z.iter_mut().flatten() {
            if v.abs() < 1e-20 {
                *v = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48000.0;

    fn run(e: &mut VoiceEngine, level: &str, l: &mut [f64], r: &mut [f64], size: usize) {
        let p = compile(level, SR);
        for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
            e.process(&p, a, b);
        }
    }

    fn tone(f: f64, n: usize) -> Vec<f64> {
        (0..n).map(|i| 0.3 * (2.0 * PI * f * i as f64 / SR).sin()).collect()
    }

    /// Settled gain in dB for a tone, centred (`side` 1) or only in the difference (`side` -1).
    fn gain(level: &str, f: f64, side: f64) -> f64 {
        let x = tone(f, 48000);
        let (mut l, mut r) = (x.clone(), x.iter().map(|v| v * side).collect::<Vec<_>>());
        run(&mut VoiceEngine::new(), level, &mut l, &mut r, 512);
        let e = |v: &[f64]| v[24000..].iter().map(|v| v * v).sum::<f64>();
        10.0 * (e(&l) / e(&x)).log10()
    }

    #[test]
    fn the_centre_rises_and_the_sides_fall_only_in_the_voice_band() {
        for (k, level) in LEVELS.iter().enumerate() {
            let (centre, sides, trim) = SETTINGS[k];
            assert!((gain(level, CENTRE_HZ, 1.0) - centre - trim).abs() < 0.05, "{level}: centre");
            assert!((gain(level, CENTRE_HZ, -1.0) - sides - trim).abs() < 0.05, "{level}: sides");
            for f in [60.0, 15000.0] {
                assert!((gain(level, f, 1.0) - trim).abs() < 0.5, "{level}: {f} Hz changes by {}", gain(level, f, 1.0));
            }
        }
    }

    #[test]
    fn loudness_of_a_normal_mix_is_kept() {
        // Pink noise, centre 6 dB above the sides, weighted as in BS.1770.
        let mut seed = 7u64;
        let mut pink = |n: usize| -> Vec<f64> {
            let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
            (0..n)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let w = (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
                    a = 0.99765 * a + w * 0.0990460;
                    b = 0.96300 * b + w * 0.2965164;
                    c = 0.57000 * c + w * 1.0526913;
                    (a + b + c + w * 0.1848) * 0.05
                })
                .collect()
        };
        let weighted = |x: &[f64]| {
            let mut y = x.to_vec();
            for (b, a) in [
                ([1.53512485958697, -2.69169618940638, 1.19839281085285], [-1.69065929318241, 0.73248077421585]),
                ([1.0, -2.0, 1.0], [-1.99004745483398, 0.99007225036621]),
            ] {
                let mut z = [0.0; 2];
                for v in y.iter_mut() {
                    let o = b[0] * *v + z[0];
                    z[0] = b[1] * *v - a[0] * o + z[1];
                    z[1] = b[2] * *v - a[1] * o;
                    *v = o;
                }
            }
            y[24000..].iter().map(|v| v * v).sum::<f64>()
        };
        let (m, s) = (pink(48000 * 4), pink(48000 * 4));
        for level in ["low", "high"] {
            let mut l: Vec<f64> = m.iter().zip(&s).map(|(m, s)| m + 0.5 * s).collect();
            let mut r: Vec<f64> = m.iter().zip(&s).map(|(m, s)| m - 0.5 * s).collect();
            let before = weighted(&l) + weighted(&r);
            run(&mut VoiceEngine::new(), level, &mut l, &mut r, 512);
            let lu = 10.0 * ((weighted(&l) + weighted(&r)) / before).log10();
            println!("VOICE loudness {level}: {lu:+.2} LU");
            assert!(lu.abs() < 0.3, "{level}: {lu:+.2} LU");
        }
    }

    #[test]
    fn off_is_bit_exact_switching_has_no_click_and_block_size_does_not_matter() {
        let n = 48000 * 2;
        let x = tone(300.0, n);
        let go = |size: usize| {
            let mut e = VoiceEngine::new();
            let (mut l, mut r) = (x.clone(), x.iter().map(|v| v * 0.3).collect::<Vec<_>>());
            for (k, level) in ["off", "high", "low", "off"].iter().enumerate() {
                let part = k * n / 4..(k + 1) * n / 4;
                run(&mut e, level, &mut l[part.clone()], &mut r[part], size);
            }
            l
        };
        let l = go(500);
        assert!(l[..n / 4] == x[..n / 4], "off changes the samples");
        assert!(l[n - 6000..] == x[n - 6000..], "not bit-exact after switching off");
        let bend = |v: &[f64]| v.windows(3).map(|w| (w[2] - 2.0 * w[1] + w[0]).abs()).fold(0.0, f64::max);
        assert!(bend(&l) < 1.5 * bend(&x), "click: {:.2}x", bend(&l) / bend(&x));
        let small = go(100);
        assert!(l.iter().zip(&small).all(|(a, b)| (a - b).abs() < 1e-6), "block size changes the sound");
    }

    #[test]
    fn unknown_levels_are_off_and_silence_ends_in_exact_silence() {
        assert_eq!((normalise("high"), normalise("LOUD"), normalise("")), ("high", "off", "off"));
        let mut e = VoiceEngine::new();
        let (mut l, mut r) = (tone(1000.0, 4800), vec![0.0; 4800]);
        run(&mut e, "high", &mut l, &mut r, 512);
        let (mut l, mut r) = (vec![0.0; 48000], vec![0.0; 48000]);
        run(&mut e, "high", &mut l, &mut r, 512);
        assert!(l[24000..].iter().chain(&r[24000..]).all(|v| *v == 0.0));
        for sr in [8000.0, 44100.0, 192000.0] {
            let (mut l, mut r) = (tone(1000.0, 48000), tone(700.0, 48000));
            VoiceEngine::new().process(&compile("high", sr), &mut l, &mut r);
            assert!(l.iter().chain(&r).all(|v| v.abs() < 1.5), "{sr} Hz");
        }
    }
}
