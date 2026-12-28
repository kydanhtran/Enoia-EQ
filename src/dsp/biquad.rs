use crate::models::{FilterType, ParametricBand};
use std::f64::consts::PI;

#[derive(Debug, Clone, Copy)]
pub struct BiquadCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::unity()
    }
}

impl BiquadCoeffs {
    pub const fn unity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    pub fn design(
        filter_type: FilterType,
        freq_hz: f64,
        gain_db: f64,
        bandwidth_oct: f64,
        sample_rate: f64,
    ) -> Self {
        let sr = sample_rate.max(8000.0);
        let max_freq = 0.485 * sr;
        let freq = freq_hz.clamp(10.0, max_freq);
        let q = ParametricBand::q_from_bw(bandwidth_oct);
        let w0 = 2.0 * PI * freq / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();

        let (b0, b1, b2, a0, a1, a2) = match filter_type {
            FilterType::Peaking => {
                if gain_db.abs() < 1e-4 {
                    return Self::unity();
                }
                let a = 10.0_f64.powf(gain_db / 40.0);
                let alpha = sin_w0 / (2.0 * q);
                (
                    1.0 + alpha * a,
                    -2.0 * cos_w0,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    -2.0 * cos_w0,
                    1.0 - alpha / a,
                )
            }
            FilterType::LowPass | FilterType::ResonantLowPass => {
                let eff_q = if filter_type == FilterType::LowPass {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    q
                };
                let alpha = sin_w0 / (2.0 * eff_q);
                (
                    (1.0 - cos_w0) * 0.5,
                    1.0 - cos_w0,
                    (1.0 - cos_w0) * 0.5,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
            FilterType::HighPass | FilterType::ResonantHighPass => {
                let eff_q = if filter_type == FilterType::HighPass {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    q
                };
                let alpha = sin_w0 / (2.0 * eff_q);
                (
                    (1.0 + cos_w0) * 0.5,
                    -(1.0 + cos_w0),
                    (1.0 + cos_w0) * 0.5,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
            FilterType::BandPass => {
                let alpha = sin_w0 / (2.0 * q);
                (
                    alpha,
                    0.0,
                    -alpha,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
            FilterType::Notch => {
                let alpha = sin_w0 / (2.0 * q);
                (
                    1.0,
                    -2.0 * cos_w0,
                    1.0,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
            FilterType::LowShelf | FilterType::ResonantLowShelf => {
                if gain_db.abs() < 1e-4 && filter_type == FilterType::LowShelf {
                    return Self::unity();
                }
                let a = 10.0_f64.powf(gain_db / 40.0);
                let eff_q = if filter_type == FilterType::LowShelf {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    q.clamp(0.25, 6.0)
                };
                let alpha = sin_w0 / (2.0 * eff_q);
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            FilterType::HighShelf | FilterType::ResonantHighShelf => {
                if gain_db.abs() < 1e-4 && filter_type == FilterType::HighShelf {
                    return Self::unity();
                }
                let a = 10.0_f64.powf(gain_db / 40.0);
                let eff_q = if filter_type == FilterType::HighShelf {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    q.clamp(0.25, 6.0)
                };
                let alpha = sin_w0 / (2.0 * eff_q);
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
        };

        if !a0.is_finite() || a0.abs() < 1e-18 {
            return Self::unity();
        }
        let inv_a0 = 1.0 / a0;
        let out = Self {
            b0: b0 * inv_a0,
            b1: b1 * inv_a0,
            b2: b2 * inv_a0,
            a1: a1 * inv_a0,
            a2: a2 * inv_a0,
        };
        if out.b0.is_finite()
            && out.b1.is_finite()
            && out.b2.is_finite()
            && out.a1.is_finite()
            && out.a2.is_finite()
        {
            out
        } else {
            Self::unity()
        }
    }

    /// Exact magnitude response |H(e^{jw})| in dB at `freq_hz`.
    pub fn magnitude_db(&self, freq_hz: f64, sample_rate: f64) -> f64 {
        let w = 2.0 * PI * freq_hz.clamp(1.0, sample_rate * 0.499) / sample_rate.max(8000.0);
        let cos1 = w.cos();
        let sin1 = w.sin();
        let cos2 = (2.0 * w).cos();
        let sin2 = (2.0 * w).sin();

        let num_re = self.b0 + self.b1 * cos1 + self.b2 * cos2;
        let num_im = -self.b1 * sin1 - self.b2 * sin2;
        let den_re = 1.0 + self.a1 * cos1 + self.a2 * cos2;
        let den_im = -self.a1 * sin1 - self.a2 * sin2;

        let num_sq = num_re * num_re + num_im * num_im;
        let den_sq = (den_re * den_re + den_im * den_im).max(1e-24);
        let mag = (num_sq / den_sq).sqrt().max(1e-12);
        20.0 * mag.log10()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StereoBiquadState {
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl StereoBiquadState {
    #[inline]
    pub fn reset(&mut self) {
        self.z1_l = 0.0;
        self.z2_l = 0.0;
        self.z1_r = 0.0;
        self.z2_r = 0.0;
    }

    /// One stage, one frame. The chain uses `process_chunk`; this is the reference the tests compare it with.
    #[allow(dead_code)]
    #[inline(always)]
    pub fn process_stereo(&mut self, c: &BiquadCoeffs, l: f64, r: f64) -> (f64, f64) {
        let yl = c.b0 * l + self.z1_l;
        let mut z1l = c.b1 * l - c.a1 * yl + self.z2_l;
        let mut z2l = c.b2 * l - c.a2 * yl;

        let yr = c.b0 * r + self.z1_r;
        let mut z1r = c.b1 * r - c.a1 * yr + self.z2_r;
        let mut z2r = c.b2 * r - c.a2 * yr;

        if !yl.is_finite() || !yr.is_finite() {
            self.reset();
            return (l, r);
        }

        if z1l.abs() < 1e-20 {
            z1l = 0.0;
        }
        if z2l.abs() < 1e-20 {
            z2l = 0.0;
        }
        if z1r.abs() < 1e-20 {
            z1r = 0.0;
        }
        if z2r.abs() < 1e-20 {
            z2r = 0.0;
        }

        self.z1_l = z1l;
        self.z2_l = z2l;
        self.z1_r = z1r;
        self.z2_r = z2r;
        (yl, yr)
    }
}

impl StereoBiquadState {
    /// True when all four states are below `limit` in magnitude.
    #[inline]
    pub fn is_quiet(&self, limit: f64) -> bool {
        self.z1_l.abs().max(self.z2_l.abs()).max(self.z1_r.abs()).max(self.z2_r.abs()) < limit
    }
}

/// Largest chunk the chain works on; no feedback path in the room engine is shorter.
pub const BLK: usize = 128;

/// One transposed direct form II stage for both channels at once: left in lane 0, right in lane 1.
/// The same arithmetic as `StereoBiquadState::process_stereo` (no `mul_add`), so the results are identical.
#[inline(always)]
fn step(z: &mut [[f64; 2]; 2], c: &BiquadCoeffs, x: [f64; 2]) -> [f64; 2] {
    let mut y = [0.0; 2];
    for k in 0..2 {
        y[k] = c.b0 * x[k] + z[0][k];
    }
    for k in 0..2 {
        z[0][k] = c.b1 * x[k] - c.a1 * y[k] + z[1][k];
        z[1][k] = c.b2 * x[k] - c.a2 * y[k];
    }
    y
}

/// Runs a chunk of at most `BLK` frames through `coeffs.len()` stages in series. `states[k]` belongs to
/// `coeffs[k]`. Four stages go through the chunk together, one frame at a time: one stage after another over a
/// whole chunk is twice as slow, because every stage then waits for its own feedback.
/// States below 1e-20 are set to 0 once per chunk. If the chunk ends non-finite, all states are reset and the
/// input passes through unchanged.
pub fn process_chunk(coeffs: &[BiquadCoeffs], states: &mut [StereoBiquadState], l: &mut [f64], r: &mut [f64]) {
    let n = l.len().min(r.len()).min(BLK);
    debug_assert_eq!(coeffs.len(), states.len());
    let mut buf = [[0.0f64; 2]; BLK];
    for i in 0..n {
        buf[i] = [l[i], r[i]];
    }
    for (pc, ps) in coeffs.chunks(4).zip(states.chunks_mut(4)) {
        let mut z = [[[0.0f64; 2]; 2]; 4];
        for (q, s) in z.iter_mut().zip(ps.iter()) {
            *q = [[s.z1_l, s.z1_r], [s.z2_l, s.z2_r]];
        }
        if let [c0, c1, c2, c3] = pc {
            let [z0, z1, z2, z3] = &mut z;
            let (mut a0, mut a1, mut a2, mut a3) = (*z0, *z1, *z2, *z3);
            for v in buf[..n].iter_mut() {
                *v = step(&mut a3, c3, step(&mut a2, c2, step(&mut a1, c1, step(&mut a0, c0, *v))));
            }
            z = [a0, a1, a2, a3];
        } else {
            for (c, q) in pc.iter().zip(z.iter_mut()) {
                let mut a = *q;
                for v in buf[..n].iter_mut() {
                    *v = step(&mut a, c, *v);
                }
                *q = a;
            }
        }
        for (q, s) in z.iter().zip(ps.iter_mut()) {
            let clean = |v: f64| if v.abs() < 1e-20 { 0.0 } else { v };
            s.z1_l = clean(q[0][0]);
            s.z1_r = clean(q[0][1]);
            s.z2_l = clean(q[1][0]);
            s.z2_r = clean(q[1][1]);
        }
    }
    if buf[..n].iter().all(|v| v[0].is_finite() && v[1].is_finite()) {
        for i in 0..n {
            l[i] = buf[i][0];
            r[i] = buf[i][1];
        }
    } else {
        for s in states.iter_mut() {
            s.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_passthrough_precision() {
        let c = BiquadCoeffs::design(FilterType::Peaking, 1000.0, 0.0, 1.0, 48000.0);
        let mut st = StereoBiquadState::default();
        for i in 0..512 {
            let x = (i as f64 * 0.13).sin() * 0.7;
            let (yl, yr) = st.process_stereo(&c, x, -x);
            assert!((yl - x).abs() < 1e-6);
            assert!((yr + x).abs() < 1e-6);
        }
    }

    #[test]
    fn peaking_6db_at_1khz_accuracy() {
        let sr = 48000.0;
        let c = BiquadCoeffs::design(FilterType::Peaking, 1000.0, 6.0, 1.0, sr);
        assert!((c.magnitude_db(1000.0, sr) - 6.0).abs() < 0.05);

        // Measure steady-state sine RMS gain
        let mut st = StereoBiquadState::default();
        let mut out_sq = 0.0;
        let mut in_sq = 0.0;
        for n in 0..4800 {
            let x = (2.0 * PI * 1000.0 * n as f64 / sr).sin();
            let (y, _) = st.process_stereo(&c, x, x);
            if n >= 2400 {
                in_sq += x * x;
                out_sq += y * y;
            }
        }
        let measured_db = 10.0 * (out_sq / in_sq).log10();
        assert!(
            (measured_db - 6.0).abs() < 0.05,
            "measured={measured_db}"
        );
    }

    #[test]
    fn all_11_filter_types_finite_across_sample_rates() {
        for sr in [44100.0, 48000.0, 96000.0] {
            for ft in [
                FilterType::Peaking,
                FilterType::LowPass,
                FilterType::HighPass,
                FilterType::ResonantLowPass,
                FilterType::ResonantHighPass,
                FilterType::BandPass,
                FilterType::Notch,
                FilterType::LowShelf,
                FilterType::HighShelf,
                FilterType::ResonantLowShelf,
                FilterType::ResonantHighShelf,
            ] {
                let c = BiquadCoeffs::design(ft, 18000.0, 8.0, 0.85, sr);
                let mut st = StereoBiquadState::default();
                for i in 0..256 {
                    let x = (i as f64 * 0.25).sin() * 0.5;
                    let (yl, yr) = st.process_stereo(&c, x, x);
                    assert!(yl.is_finite() && yr.is_finite());
                }
                let db = c.magnitude_db(1000.0, sr);
                assert!(db.is_finite());
            }
        }
    }

    fn design_set(n: usize) -> Vec<BiquadCoeffs> {
        (0..n)
            .map(|i| BiquadCoeffs::design(FilterType::Peaking, 60.0 * 1.35f64.powi(i as i32), 4.0 - (i % 5) as f64 * 2.0, 1.0, 48000.0))
            .collect()
    }

    #[test]
    fn chunk_kernel_equals_stage_by_stage_bit_for_bit() {
        for n in [1usize, 2, 3, 4, 5, 7, 8, 13, 24, 31, 32] {
            let c = design_set(n);
            let mut st = vec![StereoBiquadState::default(); n];
            let mut refst = st.clone();
            let mut seed = 12345u64;
            let mut noise = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
            };
            for chunk in 0..40 {
                let len = [128usize, 100, 1, 77][chunk % 4];
                let mut l: Vec<f64> = (0..len).map(|_| noise() * 0.5).collect();
                let mut r: Vec<f64> = (0..len).map(|_| noise() * 0.5).collect();
                let (mut rl, mut rr) = (l.clone(), r.clone());
                process_chunk(&c, &mut st, &mut l, &mut r);
                for i in 0..len {
                    for k in 0..n {
                        (rl[i], rr[i]) = refst[k].process_stereo(&c[k], rl[i], rr[i]);
                    }
                }
                assert_eq!(l, rl, "left differs with {n} stages");
                assert_eq!(r, rr, "right differs with {n} stages");
            }
        }
    }

    #[test]
    fn chunk_kernel_resets_and_passes_through_on_non_finite() {
        let c = design_set(6);
        let mut st = vec![StereoBiquadState::default(); 6];
        let mut l = vec![0.1; 64];
        let mut r = vec![0.1; 64];
        process_chunk(&c, &mut st, &mut l, &mut r);
        let mut l = vec![f64::NAN; 64];
        let mut r = vec![0.5; 64];
        process_chunk(&c, &mut st, &mut l, &mut r);
        assert!(l.iter().all(|v| v.is_nan()), "input must pass through unchanged");
        assert!(st.iter().all(|s| s.is_quiet(1e-300)), "states must be reset");
    }
}
