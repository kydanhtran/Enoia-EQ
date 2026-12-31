// Spatial Audio: headphone crossfeed, early reflections and a room tail.
// Early reflections and tail are a Rust rewrite, with changes, of Opcodes/hrtfearly.c and Opcodes/hrtfreverb.c from Csound,
// Copyright (c) 2010 Brian Carty, LGPL-2.1-or-later, used here under GPL-3.0 as section 3 of that licence allows.
// The 16-line Hadamard network follows core/src/core/reverb_effect.cpp from Steam Audio,
// Copyright 2017-2023 Valve Corporation, Apache-2.0. See THIRD-PARTY.txt for the list of changes.

//! Places a stereo recording in a room in front of the listener.
//!
//! Three parts, all driven by one parameter set (`SpatialParams`):
//! 1. direct sound: the music itself with a light headphone crossfeed, no delay, a centred voice passes unchanged;
//! 2. early reflections: the 10 strongest wall, floor and ceiling echoes of each loudspeaker of a virtual stereo pair,
//!    reaching the two ears at different times;
//! 3. room tail: 16 feedback lines with a Hadamard matrix and separate decay for low and high notes.
//!
//! The space "surround" adds a fourth part on headphones: what differs between left and right (never the centred voice)
//! also plays from six virtual loudspeakers beside, behind and above the listener. The head is a model, not a
//! measurement: arrival times after Woodworth, head shadow after Brown and Duda (1998), and for behind and above the
//! frequency bands of Blauert.
//!
//! Real-time rules: no allocation, lock, system call or logging in `process`; work per frame is constant; all buffers are
//! made and touched in `SpatialEngine::new`. Room values are in `ROOMS`; they are changed only together with the
//! expected figures in the tests.

use crate::dsp::biquad::BiquadCoeffs;
use crate::models::FilterType;
use std::f64::consts::PI;

pub use super::BLK;

pub const SPACES: [&str; 5] = ["studio", "livingRoom", "concertHall", "cathedral", "surround"];
const SURROUND: usize = 4;

/// Index of a space name; an unknown name gives 0 (Studio).
pub fn space_index(name: &str) -> usize {
    SPACES.iter().position(|s| *s == name).unwrap_or(0)
}

/// What a `setSpatial` command stores: a known space id (unknown -> Studio) and Amount limited to 0..=100.
pub fn normalise(space: &str, amount: f64) -> (&'static str, f64) {
    let amount = if amount.is_finite() { amount.clamp(0.0, 100.0) } else { 50.0 };
    (SPACES[space_index(space)], amount)
}

const LINES: usize = 16;
const ECHOES: usize = 10;
/// Ring lengths (powers of two). Every ring has `BLK` extra samples behind its end holding a copy of its first
/// `BLK` samples, so a block is always read as one straight slice.
const LINE_RING: usize = 16384;
const ECHO_RING: usize = 16384;
const ALLPASS_RING: usize = 2048;
const SPEED_OF_SOUND: f64 = 343.0;
const HEAD_RADIUS: f64 = 0.0875;
/// Listener position inside the room, as a fraction of width and length. Off centre on purpose: in a symmetric room a
/// centred voice would reach both ears alike.
const LISTENER_X: f64 = 0.40;
const LISTENER_Y: f64 = 0.38;
const WALL_REFLECTION: f64 = 0.75;
/// Echoes straight from the side keep this much of their level at the centre (side = 0).
const ECHO_SIDE_FLOOR: f64 = 0.35;
const ECHO_HIGHPASS_HZ: f64 = 220.0;
/// Weights of the echoes and of the tail in the loudness compensation.
const ECHO_ENERGY_WEIGHT: f64 = 0.42;
const TAIL_ENERGY_WEIGHT: f64 = 0.52;
const SILENT_FEED: f32 = 1e-7;
const SILENT_TAIL: f32 = 1e-6;
/// Filter states and ring blocks below this are set to zero, so no subnormal number ever appears.
const FLUSH: f32 = 1e-15;
const FLUSH_DIRECT: f64 = 1e-20;

struct Room {
    /// Width, length, height in metres.
    size: [f64; 3],
    /// Distance of each loudspeaker from the listener.
    distance: f64,
    /// Decay time (60 dB) of low and of high notes, seconds.
    decay: (f64, f64),
    echoes_db: f64,
    tail_db: f64,
    high_cut_hz: f64,
}

const ROOMS: [Room; 5] = [
    Room { size: [4.6, 5.8, 2.7], distance: 2.2, decay: (0.35, 0.20), echoes_db: -3.0, tail_db: -10.0, high_cut_hz: 7000.0 },
    Room { size: [6.2, 8.4, 2.9], distance: 2.8, decay: (0.65, 0.30), echoes_db: -3.0, tail_db: -8.0, high_cut_hz: 6500.0 },
    Room { size: [22.0, 34.0, 13.0], distance: 8.0, decay: (2.0, 0.70), echoes_db: -5.5, tail_db: -8.0, high_cut_hz: 6000.0 },
    Room { size: [28.0, 60.0, 22.0], distance: 10.0, decay: (5.0, 1.30), echoes_db: -7.5, tail_db: -8.5, high_cut_hz: 5000.0 },
    // Surround: a small, quiet cinema, so that the virtual loudspeakers carry the effect
    Room { size: [9.0, 13.0, 4.5], distance: 3.2, decay: (0.45, 0.28), echoes_db: -8.0, tail_db: -14.0, high_cut_hz: 6500.0 },
];

/// Virtual loudspeakers of "surround": the left one of each pair; the right one is its mirror image.
struct Speaker {
    /// Degrees from straight ahead towards the left, and up.
    azimuth: f64,
    elevation: f64,
    /// Delay behind the direct sound in milliseconds, left and right. The two differ and the sound in front comes first,
    /// so the music stays in front and the pair does not cancel.
    delay_ms: [f64; 2],
    gain_db: f64,
    /// Two filter stages (frequency, gain in dB, width in octaves; the second one of the rear pair is a shelf).
    colour: [(FilterType, f64, f64, f64); 2],
}

const PAIRS: usize = 3;
const VOICES: usize = PAIRS * 2;
const PATHS: usize = VOICES * 2;
const SPEAKERS: [Speaker; PAIRS] = [
    Speaker {
        azimuth: 100.0, elevation: 0.0, delay_ms: [11.0, 12.7], gain_db: 0.0,
        colour: [(FilterType::Peaking, 1000.0, 0.0, 1.0), (FilterType::Peaking, 1000.0, 0.0, 1.0)],
    },
    Speaker {
        azimuth: 145.0, elevation: 0.0, delay_ms: [17.3, 19.1], gain_db: -2.0,
        colour: [(FilterType::Peaking, 1000.0, 3.0, 1.2), (FilterType::HighShelf, 5000.0, -6.0, 1.0)],
    },
    Speaker {
        azimuth: 50.0, elevation: 50.0, delay_ms: [7.9, 9.2], gain_db: -4.0,
        colour: [(FilterType::Peaking, 8000.0, 6.0, 1.0), (FilterType::LowShelf, 500.0, -6.0, 1.0)],
    },
];
const SURROUND_LEVEL: f64 = 0.5;
const SURROUND_ENERGY_WEIGHT: f64 = 0.24;
const SURROUND_HIGHPASS_HZ: f64 = 150.0;
const VOICE_RING: usize = 8192;
const SPREAD_RING: usize = 2048;

/// How one ear hears a virtual loudspeaker: arrival time in seconds (0 = the earliest possible) and the one-pole
/// one-zero head shadow `(b0, b1, a1)`. `ear` is 0 for the left ear.
fn ear_path(azimuth: f64, elevation: f64, ear: usize, sr: f64) -> (f64, [f32; 3]) {
    let towards_left = elevation.to_radians().cos() * azimuth.to_radians().sin();
    let cos = if ear == 0 { towards_left } else { -towards_left };
    let angle = cos.clamp(-1.0, 1.0).acos(); // between the loudspeaker and the axis of this ear
    let time = HEAD_RADIUS / SPEED_OF_SOUND * if angle < PI / 2.0 { 1.0 - cos } else { 1.0 + angle - PI / 2.0 };
    // Bass gain 1; treble gain from 2 (facing the ear) to 0.1 (150 degrees away)
    let alpha = 1.05 + 0.95 * (angle.to_degrees() * 180.0 / 150.0).to_radians().cos();
    let (beta, k) = (2.0 * SPEED_OF_SOUND / HEAD_RADIUS, 2.0 * sr);
    let a0 = beta + k;
    (time, [((beta + alpha * k) / a0) as f32, ((beta - alpha * k) / a0) as f32, ((beta - k) / a0) as f32])
}

/// Signs that spread the two feeds (mid, side) over the 16 lines.
const FEED_MID: [f32; LINES] = [1., -1., -1., 1., 1., 1., -1., 1., -1., -1., 1., -1., 1., 1., 1., -1.];
const FEED_SIDE: [f32; LINES] = [1., 1., 1., -1., -1., 1., 1., 1., -1., 1., -1., -1., 1., -1., 1., -1.];
/// Lines whose output is tapped for the two output signals.
const TAP_A: usize = 6;
const TAP_B: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Off,
    Headphones,
    Speakers,
}

/// Everything the engine needs, made on the control thread by `compile`. Plain data, `Copy`, so it travels through the
/// triple buffer with the rest of the chain.
#[derive(Clone, Copy, Debug)]
pub struct SpatialParams {
    route: Route,
    /// Space, device type and sample rate: a change of this fades the room out, clears it and loads the new one.
    key: (u8, Route, u32),
    /// Amount as a gain of the room signal, and the loudness compensation for it.
    level: f32,
    gain: f64,
    /// Crossfeed strength, its low-pass pole and delay in samples.
    crossfeed: f64,
    crossfeed_pole: f64,
    crossfeed_delay: usize,
    /// `[loudspeaker][near ear = 0, far ear = 1][echo]`: delay in samples and gain.
    echo_delay: [[[u16; ECHOES]; 2]; 2],
    echo_gain: [[[f32; ECHOES]; 2]; 2],
    /// Echo comes from the left half of the room: the left ear is the near ear.
    echo_from_left: [[bool; ECHOES]; 2],
    echo_highpass: f32,
    far_ear_mix: f32,
    far_ear_pole: f32,
    feed_highpass: f32,
    feed_lowpass: f32,
    allpass_len: [u16; 2],
    line_len: [u16; LINES],
    line_gain: [f32; LINES],
    line_damp: [f32; LINES],
    tone: f32,
    tail_level: f32,
    echo_level: f32,
    likeness_pole: f32,
    likeness_on: bool,
    /// Virtual loudspeakers. Voice `2 * pair + side`, path `voice * 2 + ear`.
    surround: bool,
    surround_highpass: f32,
    spread_len: [usize; 2],
    /// `[stage][b0, b1, b2, a1, a2][voice]`
    voice_colour: [[[f32; VOICES]; 5]; 2],
    path_delay: [usize; PATHS],
    /// `[b0, b1, a1][path]`
    path_filter: [[f32; PATHS]; 3],
    path_gain: [f32; PATHS],
    ring: usize,
    echo_ring: usize,
    /// Step per sample of a 50 ms ramp.
    ramp: f64,
}

fn next_prime(mut n: usize) -> usize {
    loop {
        let mut odd_prime = n % 2 == 1;
        let mut k = 3;
        while odd_prime && k * k <= n {
            if n % k == 0 {
                odd_prime = false;
            }
            k += 2;
        }
        if odd_prime {
            return n;
        }
        n += 1;
    }
}

/// Position of the image of a source at `s` after `k` reflections in two walls `room` apart.
fn image(k: i32, s: f64, room: f64) -> f64 {
    if k % 2 == 0 {
        s + k as f64 * room
    } else {
        -s + (k + 1) as f64 * room
    }
}

/// One echo of one loudspeaker: extra path length over the direct sound, level, and side (+1 = from the left).
struct Echo {
    extra: f64,
    amp: f64,
    side: f64,
}

/// The `ECHOES` strongest echoes of order 1 and 2 of one loudspeaker, between 4 and 80 ms after the direct sound
/// (earlier ones colour the tone). Image-source geometry after Csound's hrtfearly.c.
fn strongest_echoes(room: &Room, speaker: f64) -> Vec<Echo> {
    let [w, l, h] = room.size;
    let (lx, ly, lz) = (w * LISTENER_X, l * LISTENER_Y, 1.2_f64.min(h * 0.45));
    let (sx, sy, sz) = (lx + speaker * room.distance * 0.5, ly + room.distance * 0.866, lz);
    let mut found = Vec::new();
    for xc in -2i32..=2 {
        for yc in -2i32..=2 {
            for zc in -2i32..=2 {
                let order = xc.abs() + yc.abs() + zc.abs();
                if order == 0 || order > 2 {
                    continue;
                }
                let (x, y, z) = (image(xc, sx, w) - lx, image(yc, sy, l) - ly, image(zc, sz, h) - lz);
                let dd = (x * x + y * y + z * z).sqrt();
                let side = (-x / dd).clamp(-1.0, 1.0);
                let amp = room.distance / dd * WALL_REFLECTION.powi(order) * (ECHO_SIDE_FLOOR + (1.0 - ECHO_SIDE_FLOOR) * side.abs());
                let extra = dd - room.distance;
                if extra >= 0.004 * SPEED_OF_SOUND && extra <= 0.080 * SPEED_OF_SOUND {
                    found.push(Echo { extra, amp, side });
                }
            }
        }
    }
    // Stable: equal levels keep the order of the loops above.
    found.sort_by(|a, b| b.amp.partial_cmp(&a.amp).unwrap_or(std::cmp::Ordering::Equal));
    found.truncate(ECHOES);
    found
}

/// Builds the parameters. Control thread only (a few microseconds, but it allocates).
pub fn compile(on: bool, headphones: bool, space: usize, amount: f64, sr: f64) -> SpatialParams {
    let space = space.min(SPACES.len() - 1);
    let room = &ROOMS[space];
    let route = match (on, headphones) {
        (false, _) => Route::Off,
        (true, true) => Route::Headphones,
        (true, false) => Route::Speakers,
    };
    let hp = route == Route::Headphones;
    let sr = sr.clamp(8000.0, 192000.0);
    let pole = |f: f64| (-2.0 * PI * f / sr).exp();
    let amount = amount.clamp(0.0, 100.0);
    let c = SPEED_OF_SOUND;
    let a = HEAD_RADIUS;

    let mut p = SpatialParams {
        route,
        key: (space as u8, route, sr as u32),
        level: 0.0,
        gain: 1.0,
        crossfeed: if hp { 0.5 } else { 0.0 },
        crossfeed_pole: pole(900.0),
        crossfeed_delay: ((208e-6 * sr).round() as usize).max(1),
        echo_delay: [[[0; ECHOES]; 2]; 2],
        echo_gain: [[[0.0; ECHOES]; 2]; 2],
        echo_from_left: [[true; ECHOES]; 2],
        echo_highpass: pole(ECHO_HIGHPASS_HZ) as f32,
        far_ear_mix: if hp { 0.42 } else { 1.0 },
        far_ear_pole: pole(1200.0) as f32,
        feed_highpass: pole(90.0) as f32,
        feed_lowpass: pole(room.high_cut_hz.min(sr * 0.45)) as f32,
        allpass_len: [
            next_prime(((0.0047 * sr) as usize).max(BLK + 3)) as u16,
            next_prime(((0.0071 * sr) as usize).max(BLK + 9)) as u16,
        ],
        line_len: [0; LINES],
        line_gain: [0.0; LINES],
        line_damp: [0.0; LINES],
        tone: 0.0,
        tail_level: 0.0,
        echo_level: 0.0,
        likeness_pole: pole(360.0) as f32,
        likeness_on: hp,
        surround: hp && space == SURROUND,
        surround_highpass: pole(SURROUND_HIGHPASS_HZ) as f32,
        spread_len: [next_prime((0.0031 * sr) as usize), next_prime((0.0043 * sr) as usize)],
        voice_colour: [[[0.0; VOICES]; 5]; 2],
        path_delay: [0; PATHS],
        path_filter: [[0.0; PATHS]; 3],
        path_gain: [0.0; PATHS],
        ring: 0,
        echo_ring: 0,
        ramp: 1.0 / (0.05 * sr),
    };

    // Early reflections. Headphones: near and far ear see the echo at different times (head shadow in the delay and
    // a low-pass for the far ear). Speakers: both ears alike, the far channel is quieter.
    let mut energy = 0.0;
    let mut longest_echo = 0usize;
    for (speaker, sign) in [-1.0, 1.0].into_iter().enumerate() {
        for (i, e) in strongest_echoes(room, sign).iter().enumerate() {
            let shade = e.side.abs();
            let base = (e.extra + a) / c;
            let (near, far) = if hp {
                (base - a / c * shade, base + a / c * shade.asin())
            } else {
                (base, base)
            };
            let far_gain = if hp { 1.0 } else { 1.0 - 0.7 * shade };
            let delay = |t: f64| ((t * sr).round() as usize).clamp(BLK + 1, ECHO_RING - BLK);
            let (near, far) = (delay(near), delay(far));
            longest_echo = longest_echo.max(far);
            p.echo_from_left[speaker][i] = e.side >= 0.0;
            p.echo_delay[speaker][0][i] = near as u16;
            p.echo_delay[speaker][1][i] = far as u16;
            p.echo_gain[speaker][0][i] = e.amp as f32;
            p.echo_gain[speaker][1][i] = (e.amp * far_gain) as f32;
            energy += e.amp * e.amp * (1.0 + far_gain * far_gain * if hp { 0.55 } else { 1.0 }) * 0.5;
        }
    }
    p.echo_level = (10f64.powf(room.echoes_db / 20.0) / energy.sqrt()) as f32;

    // Room tail. The mean free path sets the delays; one-pole filters in the lines set the decay of low and high notes.
    let [w, l, h] = room.size;
    let volume = w * l * h;
    let surface = 2.0 * (w * l + w * h + l * h);
    let mean_delay = (4.0 * volume / surface / c).clamp(0.034, 0.050);
    let mut delay_sum = 0.0;
    for i in 0..LINES {
        let spread = 2f64.powf(1.2 * (i as f64 / (LINES - 1) as f64 - 0.5));
        let n = next_prime(((mean_delay * spread * sr) as usize).clamp(BLK + 1, LINE_RING - 2 * BLK));
        p.line_len[(i * 7) % LINES] = n as u16;
        delay_sum += n as f64 / LINES as f64;
    }
    let (low, high) = room.decay;
    let ratio = high / low;
    let damp = (10f64.ln() / 4.0) * (1.0 - 1.0 / (ratio * ratio));
    for i in 0..LINES {
        let ex = -3.0 * p.line_len[i] as f64 / sr / low;
        p.line_gain[i] = 10f64.powf(ex) as f32;
        p.line_damp[i] = (ex * damp).min(0.95) as f32;
    }
    p.tone = ((1.0 - ratio) / (1.0 + ratio)) as f32;
    let settled = 10f64.powf(-6.0 * delay_sum / sr / low);
    p.tail_level = (10f64.powf(room.tail_db / 20.0) * (1.0 - settled).sqrt()) as f32;
    let longest_line = *p.line_len.iter().max().unwrap_or(&0) as usize;
    p.ring = (longest_line + BLK).next_power_of_two().min(LINE_RING);
    p.echo_ring = (longest_echo + BLK).next_power_of_two().min(ECHO_RING);

    if p.surround {
        for (pair, s) in SPEAKERS.iter().enumerate() {
            for side in 0..2 {
                let voice = pair * 2 + side;
                for (stage, (kind, f, db, width)) in s.colour.iter().enumerate() {
                    let b = BiquadCoeffs::design(*kind, *f, *db, *width, sr);
                    for (c, v) in [b.b0, b.b1, b.b2, b.a1, b.a2].into_iter().enumerate() {
                        p.voice_colour[stage][c][voice] = v as f32;
                    }
                }
                for ear in 0..2 {
                    let azimuth = if side == 0 { s.azimuth } else { -s.azimuth };
                    let (time, filter) = ear_path(azimuth, s.elevation, ear, sr);
                    let path = voice * 2 + ear;
                    p.path_delay[path] = (((s.delay_ms[side] / 1000.0 + time) * sr).round() as usize).min(VOICE_RING - BLK);
                    for (c, v) in filter.into_iter().enumerate() {
                        p.path_filter[c][path] = v;
                    }
                    // the right loudspeakers play R - L
                    let sign = if side == 0 { 1.0 } else { -1.0 };
                    p.path_gain[path] = (sign * SURROUND_LEVEL * 10f64.powf(s.gain_db / 20.0)) as f32;
                }
            }
        }
    }

    // Amount and loudness: each 10 points are 1.6 dB of room; the gain keeps the total level.
    let level = 10f64.powf((amount - 50.0) * 0.16 / 20.0) * (amount / 10.0).min(1.0);
    p.level = level as f32;
    let room_energy = level * level * (ECHO_ENERGY_WEIGHT * 10f64.powf(room.echoes_db / 10.0) + TAIL_ENERGY_WEIGHT * 10f64.powf(room.tail_db / 10.0)
        + if p.surround { SURROUND_ENERGY_WEIGHT } else { 0.0 });
    p.gain = 1.0 / (1.0 + room_energy).sqrt();
    p
}

/// Hadamard transform of 16 values (not scaled): butterflies at distance 8, 4, 2, 1.
#[inline(always)]
fn hadamard16(v: &[f32; LINES]) -> [f32; LINES] {
    let mut x = *v;
    let mut dist = 8;
    while dist >= 1 {
        let mut y = x;
        for start in (0..LINES).step_by(dist * 2) {
            for i in start..start + dist {
                y[i] = x[i] + x[i + dist];
                y[i + dist] = x[i] - x[i + dist];
            }
        }
        x = y;
        dist /= 2;
    }
    x
}

/// Writes `x` into a ring of length `len` (plus `BLK` mirror samples) at `pos`.
#[inline]
fn ring_write(buf: &mut [f32], len: usize, pos: usize, x: &[f32]) {
    buf[pos..pos + x.len()].copy_from_slice(x);
    if pos < BLK {
        let m = x.len().min(BLK - pos);
        buf[len + pos..len + pos + m].copy_from_slice(&x[..m]);
    }
}

/// Writes a block that may wrap around the end of the ring.
#[inline]
fn ring_write_wrapping(buf: &mut [f32], len: usize, pos: usize, x: &[f32]) {
    let first = x.len().min(len - pos);
    ring_write(buf, len, pos, &x[..first]);
    if first < x.len() {
        ring_write(buf, len, 0, &x[first..]);
    }
}

fn zeroed(len: usize) -> Vec<f32> {
    // Written once so that every page is mapped now and the audio thread never meets a page fault.
    let mut v = vec![1.0f32; len];
    std::hint::black_box(&mut v);
    v.fill(0.0);
    v
}

/// Buffers and filter states of the virtual loudspeakers.
struct Surround {
    /// Two all-pass rings, one per side: the sides must not be mirror images of each other.
    spread: Vec<f32>,
    /// One ring per voice.
    voices: Vec<f32>,
    pos: usize,
    high: f32,
    high_prev: f32,
    colour: [[[f32; VOICES]; 2]; 2],
    path_x: [f32; PATHS],
    path_y: [f32; PATHS],
}

impl Surround {
    fn new() -> Self {
        Self {
            spread: zeroed(2 * SPREAD_RING),
            voices: zeroed(VOICES * VOICE_RING),
            pos: 0,
            high: 0.0,
            high_prev: 0.0,
            colour: [[[0.0; VOICES]; 2]; 2],
            path_x: [0.0; PATHS],
            path_y: [0.0; PATHS],
        }
    }

    fn clear(&mut self) {
        self.spread.fill(0.0);
        self.voices.fill(0.0);
        self.pos = 0;
        self.high = 0.0;
        self.high_prev = 0.0;
        self.colour = [[[0.0; VOICES]; 2]; 2];
        self.path_x = [0.0; PATHS];
        self.path_y = [0.0; PATHS];
    }

    #[cfg(test)]
    fn subnormals(&self) -> usize {
        let states = self.colour.iter().flatten().flatten().chain(&self.path_x).chain(&self.path_y);
        self.spread.iter().chain(&self.voices).chain(states).chain([&self.high, &self.high_prev]).filter(|v| v.is_subnormal()).count()
    }

    /// Adds the loudspeakers to the room signal. `side` is half the difference of left and right, already faded in.
    fn add(&mut self, q: &SpatialParams, side: &[f32], room_l: &mut [f32], room_r: &mut [f32]) {
        const RING: usize = VOICE_RING - 1;
        let n = side.len();
        let flush = |v: f32| if v.abs() < FLUSH { 0.0 } else { v };
        // The filters run over all voices (then all paths) at once, one frame at a time, so that they fill vector lanes.
        // As in the rest of the engine, states below FLUSH are cleared once per block.
        let mut voices = [[0f32; VOICES]; BLK];
        let (mut high, mut prev) = (self.high, self.high_prev);
        let mut colour = self.colour;
        for i in 0..n {
            high = q.surround_highpass * (high + side[i] - prev);
            prev = side[i];
            let mut x = [0f32; VOICES];
            for c in 0..2 {
                let ring = &mut self.spread[c * SPREAD_RING..(c + 1) * SPREAD_RING];
                let z = ring[(self.pos + i + SPREAD_RING - q.spread_len[c]) & (SPREAD_RING - 1)];
                let v = flush(high + 0.5 * z);
                ring[(self.pos + i) & (SPREAD_RING - 1)] = v;
                for pair in 0..PAIRS {
                    x[pair * 2 + c] = z - 0.5 * v;
                }
            }
            for (z, [b0, b1, b2, a1, a2]) in colour.iter_mut().zip(&q.voice_colour) {
                for k in 0..VOICES {
                    let y = b0[k] * x[k] + z[0][k];
                    z[0][k] = b1[k] * x[k] - a1[k] * y + z[1][k];
                    z[1][k] = b2[k] * x[k] - a2[k] * y;
                    x[k] = y;
                }
            }
            voices[i] = x;
        }
        self.high = flush(high);
        self.high_prev = prev;
        colour.iter_mut().flatten().flatten().for_each(|v| *v = flush(*v));
        self.colour = colour;

        let mut heard = [[0f32; PATHS]; BLK];
        for k in 0..VOICES {
            let ring = &mut self.voices[k * VOICE_RING..(k + 1) * VOICE_RING];
            for i in 0..n {
                ring[(self.pos + i) & RING] = flush(voices[i][k]);
            }
            for path in [k * 2, k * 2 + 1] {
                let start = self.pos + VOICE_RING - q.path_delay[path];
                for i in 0..n {
                    heard[i][path] = ring[(start + i) & RING];
                }
            }
        }
        let [b0, b1, a1] = &q.path_filter;
        let (mut px, mut py) = (self.path_x, self.path_y);
        for i in 0..n {
            let v = &heard[i];
            for k in 0..PATHS {
                py[k] = b0[k] * v[k] + b1[k] * px[k] - a1[k] * py[k];
            }
            px = *v;
            let mut out = [0f32; 2];
            for k in 0..VOICES {
                out[0] += q.path_gain[k * 2] * py[k * 2];
                out[1] += q.path_gain[k * 2 + 1] * py[k * 2 + 1];
            }
            room_l[i] += out[0];
            room_r[i] += out[1];
        }
        self.path_x = px;
        self.path_y = py.map(flush);
        self.pos = (self.pos + n) & RING;
    }
}

pub struct SpatialEngine {
    /// The room that is loaded (not necessarily the one being asked for).
    run: SpatialParams,
    loaded: bool,
    /// Where the three smooth values are now.
    level: f64,
    crossfeed: f64,
    gain: f64,
    // direct sound
    cross_ring: [f64; 256],
    cross_pos: usize,
    cross_low: f64,
    // buffers
    lines: Vec<f32>,
    echoes: Vec<f32>,
    allpasses: Vec<f32>,
    line_pos: usize,
    echo_pos: usize,
    allpass_pos: usize,
    // filter states
    feed_high: [f32; 2],
    feed_high_prev: [f32; 2],
    feed_low: [f32; 2],
    far_ear: [f32; 2],
    echo_high: [f32; 2],
    damp: [f32; LINES],
    tone_prev: [f32; 2],
    likeness_low: [f32; 2],
    likeness_prev: f32,
    surround: Surround,
    quiet_samples: usize,
    asleep: bool,
    /// The room has run since it was last cleared: its rings may hold a tail.
    dirty: bool,
    /// 0 to 1: fades the feed into a room that was loaded while music plays.
    send: f32,
}

impl SpatialEngine {
    pub fn new() -> Self {
        Self {
            run: compile(false, false, 0, 0.0, 48000.0),
            loaded: false,
            level: 0.0,
            crossfeed: 0.0,
            gain: 1.0,
            cross_ring: [0.0; 256],
            cross_pos: 0,
            cross_low: 0.0,
            lines: zeroed(LINES * (LINE_RING + BLK)),
            echoes: zeroed(2 * (ECHO_RING + BLK)),
            allpasses: zeroed(4 * (ALLPASS_RING + BLK)),
            line_pos: 0,
            echo_pos: 0,
            allpass_pos: 0,
            feed_high: [0.0; 2],
            feed_high_prev: [0.0; 2],
            feed_low: [0.0; 2],
            far_ear: [0.0; 2],
            echo_high: [0.0; 2],
            damp: [0.0; LINES],
            tone_prev: [0.0; 2],
            likeness_low: [0.0; 2],
            likeness_prev: 0.0,
            surround: Surround::new(),
            quiet_samples: 0,
            asleep: true,
            dirty: false,
            send: 0.0,
        }
    }

    /// Clears the room (only the part that is in use) and all filter states.
    fn clear_room(&mut self) {
        for i in 0..LINES {
            let start = i * (LINE_RING + BLK);
            self.lines[start..start + self.run.ring + BLK].fill(0.0);
        }
        for i in 0..2 {
            let start = i * (ECHO_RING + BLK);
            self.echoes[start..start + self.run.echo_ring + BLK].fill(0.0);
        }
        self.allpasses.fill(0.0);
        self.line_pos = 0;
        self.echo_pos = 0;
        self.allpass_pos = 0;
        self.feed_high = [0.0; 2];
        self.feed_high_prev = [0.0; 2];
        self.feed_low = [0.0; 2];
        self.far_ear = [0.0; 2];
        self.echo_high = [0.0; 2];
        self.damp = [0.0; LINES];
        self.tone_prev = [0.0; 2];
        self.likeness_low = [0.0; 2];
        self.likeness_prev = 0.0;
        if self.run.surround {
            self.surround.clear();
        }
        self.quiet_samples = 0;
        self.send = 0.0;
        self.dirty = false;
    }

    /// New device, reconnect: nothing of the old tail may appear on the new one.
    pub fn reset(&mut self) {
        self.clear_room();
        self.cross_ring = [0.0; 256];
        self.cross_low = 0.0;
        self.loaded = false;
        self.level = 0.0;
        self.crossfeed = 0.0;
        self.gain = 1.0;
        self.asleep = true;
    }

    #[cfg(test)]
    pub(crate) fn is_asleep(&self) -> bool {
        self.asleep
    }

    /// Subnormal numbers in all rings and states (test only).
    #[cfg(test)]
    pub fn subnormals(&self) -> usize {
        let f32s = self
            .lines
            .iter()
            .chain(&self.echoes)
            .chain(&self.allpasses)
            .chain(&self.damp)
            .chain(&self.feed_high)
            .chain(&self.feed_high_prev)
            .chain(&self.feed_low)
            .chain(&self.far_ear)
            .chain(&self.echo_high)
            .chain(&self.tone_prev)
            .chain(&self.likeness_low)
            .filter(|v| v.is_subnormal())
            .count();
        f32s + self.cross_ring.iter().filter(|v| v.is_subnormal()).count()
            + self.cross_low.is_subnormal() as usize
            + self.likeness_prev.is_subnormal() as usize
            + self.surround.subnormals()
    }

    /// Processes any number of frames, in chunks of `BLK`. When off and settled, returns at once: bit-exact.
    pub fn process(&mut self, p: &SpatialParams, l: &mut [f64], r: &mut [f64]) {
        if p.route == Route::Off && self.level == 0.0 && self.crossfeed == 0.0 && self.gain == 1.0 && !self.loaded {
            return;
        }
        for (a, b) in l.chunks_mut(BLK).zip(r.chunks_mut(BLK)) {
            self.block(p, a, b);
        }
    }

    fn block(&mut self, p: &SpatialParams, l: &mut [f64], r: &mut [f64]) {
        let n = l.len();
        let on = p.route != Route::Off;
        // Faded out and switched off: forget the room, so the old tail cannot come back when it is switched on again.
        if !on && self.loaded && self.level == 0.0 {
            self.clear_room();
            self.loaded = false;
            self.asleep = true;
        }
        // A new space, device type or sample rate: load it once the old room has faded out.
        if !(self.loaded && self.run.key == p.key) && on && self.level == 0.0 {
            self.clear_room();
            self.run = *p;
            self.loaded = true;
            self.clear_room();
            self.asleep = true;
        }
        let wanted = on && self.loaded && self.run.key == p.key;
        let target_level = if wanted { p.level as f64 } else { 0.0 };
        let target_cross = if on { p.crossfeed } else { 0.0 };
        let target_gain = if on { p.gain } else { 1.0 };
        // The room has faded out (switched off, or Amount 0) while it still holds sound: forget it once, so the old tail
        // cannot come back when it is wanted again. The cost is one clearing of the rings in this block.
        if self.dirty && self.level == 0.0 && target_level == 0.0 {
            self.clear_room();
            self.asleep = true;
        }
        let q = self.run;

        let (mut mid, mut side) = ([0f32; BLK], [0f32; BLK]);
        let mut peak = 0f32;
        for i in 0..n {
            mid[i] = ((l[i] + r[i]) * 0.5) as f32;
            side[i] = ((l[i] - r[i]) * 0.5) as f32;
            peak = peak.max(mid[i].abs()).max(side[i].abs());
        }
        if self.asleep
            && peak == 0.0
            && self.cross_low == 0.0
            && self.level == target_level
            && self.crossfeed == target_cross
            && self.gain == target_gain
            && self.cross_ring.iter().all(|v| *v == 0.0)
        {
            return;
        }

        self.crossfeed_block(&q, target_cross, p.ramp, l, r);

        if self.asleep {
            if peak > SILENT_FEED {
                self.asleep = false;
                self.quiet_samples = 0;
            } else {
                // Silence while a room is loaded: the first sound needs no fade.
                self.send = 1.0;
            }
        }
        let (mut room_l, mut room_r) = ([0f32; BLK], [0f32; BLK]);
        let run = !self.asleep && self.loaded && (self.level > 0.0 || target_level > 0.0);
        if run {
            self.dirty = true;
            self.room_block(&q, &mid[..n], &side[..n], &mut room_l[..n], &mut room_r[..n], peak);
        }

        let level_step = p.ramp * (q.level.max(p.level) as f64).max(0.05);
        if self.level == target_level && self.gain == target_gain {
            let (w, g) = (self.level, self.gain);
            if run {
                for i in 0..n {
                    l[i] = (l[i] + w * room_l[i] as f64) * g;
                    r[i] = (r[i] + w * room_r[i] as f64) * g;
                }
            } else if g != 1.0 {
                for i in 0..n {
                    l[i] *= g;
                    r[i] *= g;
                }
            }
        } else {
            for i in 0..n {
                self.level += (target_level - self.level).clamp(-level_step, level_step);
                self.gain += (target_gain - self.gain).clamp(-p.ramp, p.ramp);
                l[i] = (l[i] + self.level * room_l[i] as f64) * self.gain;
                r[i] = (r[i] + self.level * room_r[i] as f64) * self.gain;
            }
        }
    }

    /// Headphone crossfeed that leaves a centred voice untouched and keeps L + R: only the difference signal is
    /// delayed, low-passed and moved to the other ear.
    fn crossfeed_block(&mut self, q: &SpatialParams, target: f64, step: f64, l: &mut [f64], r: &mut [f64]) {
        if self.crossfeed == 0.0 && target == 0.0 {
            self.cross_low = 0.0;
            self.cross_ring = [0.0; 256];
            return;
        }
        let settled = self.crossfeed == target;
        for i in 0..l.len() {
            if !settled {
                self.crossfeed += (target - self.crossfeed).clamp(-step, step);
            }
            let delayed = self.cross_ring[(self.cross_pos + 256 - q.crossfeed_delay) & 255];
            self.cross_low = delayed + (self.cross_low - delayed) * q.crossfeed_pole;
            let c = self.crossfeed * self.cross_low;
            self.cross_ring[self.cross_pos] = (l[i] - r[i]) * 0.5 - c;
            self.cross_pos = (self.cross_pos + 1) & 255;
            l[i] -= 2.0 * c;
            r[i] += 2.0 * c;
        }
        if self.cross_low.abs() < FLUSH_DIRECT {
            self.cross_low = 0.0;
        }
        for k in 1..=q.crossfeed_delay {
            let v = &mut self.cross_ring[(self.cross_pos + 256 - k) & 255];
            if v.abs() < FLUSH_DIRECT {
                *v = 0.0;
            }
        }
    }

    /// Early reflections plus tail for one block: `room_l`, `room_r` get the room signal (not yet scaled by Amount).
    fn room_block(&mut self, q: &SpatialParams, mid: &[f32], side: &[f32], room_l: &mut [f32], room_r: &mut [f32], peak: f32) {
        let n = mid.len();

        // Feed: fade in if needed, 90 Hz high-pass, high cut.
        let mut fade = [1f32; BLK];
        if self.send < 1.0 {
            let step = (q.ramp * 2.5) as f32;
            for f in fade[..n].iter_mut() {
                self.send = (self.send + step).min(1.0);
                *f = self.send * self.send * (3.0 - 2.0 * self.send);
            }
        }
        let mut feed = [[0f32; BLK]; 2];
        for (c, src) in [mid, side].iter().enumerate() {
            let (mut high, mut prev, mut low) = (self.feed_high[c], self.feed_high_prev[c], self.feed_low[c]);
            for i in 0..n {
                let v = src[i] * fade[i];
                high = q.feed_highpass * (high + v - prev);
                prev = v;
                low = high + (low - high) * q.feed_lowpass;
                feed[c][i] = low;
            }
            self.feed_high[c] = high;
            self.feed_high_prev[c] = prev;
            self.feed_low[c] = low;
        }

        // Early reflections: left and right feed go through a 220 Hz high-pass into their own ring.
        let echo_len = q.echo_ring;
        let echo_mask = echo_len - 1;
        for c in 0..2 {
            let sign = if c == 0 { 1.0 } else { -1.0 };
            let mut block = [0f32; BLK];
            let mut z = self.echo_high[c];
            for i in 0..n {
                let v = feed[0][i] + sign * feed[1][i];
                z = v + (z - v) * q.echo_highpass;
                block[i] = v - z;
            }
            if block[..n].iter().all(|v| v.abs() < FLUSH) {
                block = [0f32; BLK];
            }
            self.echo_high[c] = z;
            let ring = &mut self.echoes[c * (ECHO_RING + BLK)..(c + 1) * (ECHO_RING + BLK)];
            ring_write_wrapping(ring, echo_len, self.echo_pos, &block[..n]);
        }
        let mut near = [[0f32; BLK]; 2];
        let mut far = [[0f32; BLK]; 2];
        for speaker in 0..2 {
            let ring = &self.echoes[speaker * (ECHO_RING + BLK)..(speaker + 1) * (ECHO_RING + BLK)];
            for t in 0..ECHOES {
                // The ear on the side the echo comes from is the near ear.
                let near_out = if q.echo_from_left[speaker][t] { 0 } else { 1 };
                for ear in 0..2 {
                    let g = q.echo_gain[speaker][ear][t];
                    if g == 0.0 {
                        continue;
                    }
                    let start = (self.echo_pos + echo_len - q.echo_delay[speaker][ear][t] as usize) & echo_mask;
                    let out = if ear == 0 { &mut near[near_out][..n] } else { &mut far[1 - near_out][..n] };
                    for (o, z) in out.iter_mut().zip(&ring[start..start + n]) {
                        *o += g * z;
                    }
                }
            }
        }
        for c in 0..2 {
            let mut z = self.far_ear[c];
            for i in 0..n {
                let v = far[c][i];
                z = v + (z - v) * q.far_ear_pole;
                far[c][i] = z + (v - z) * q.far_ear_mix;
            }
            self.far_ear[c] = z;
        }
        self.echo_pos = (self.echo_pos + n) & echo_mask;

        // Two all-passes per feed thicken the echoes that go into the tail.
        for c in 0..2 {
            for k in 0..2 {
                let len = q.allpass_len[k] as usize;
                let ring = &mut self.allpasses[(c * 2 + k) * (ALLPASS_RING + BLK)..(c * 2 + k + 1) * (ALLPASS_RING + BLK)];
                let start = (self.allpass_pos + ALLPASS_RING - len) & (ALLPASS_RING - 1);
                let mut written = [0f32; BLK];
                for i in 0..n {
                    let z = ring[start + i];
                    let v = feed[c][i] + 0.5 * z;
                    written[i] = v;
                    feed[c][i] = z - 0.5 * v;
                }
                if written[..n].iter().all(|v| v.abs() < FLUSH) {
                    written = [0f32; BLK];
                }
                ring_write_wrapping(ring, ALLPASS_RING, self.allpass_pos, &written[..n]);
            }
        }
        self.allpass_pos = (self.allpass_pos + n) & (ALLPASS_RING - 1);

        // Tail: 16 lines, damping, Hadamard matrix.
        let line_len = q.ring;
        let line_mask = line_len - 1;
        let mut state = [[0f32; LINES]; BLK];
        for j in 0..LINES {
            let start = (self.line_pos + line_len - q.line_len[j] as usize) & line_mask;
            let ring = &self.lines[j * (LINE_RING + BLK) + start..j * (LINE_RING + BLK) + start + n];
            for (s, z) in state.iter_mut().zip(ring) {
                s[j] = *z;
            }
        }
        let mut loudest = 0f32;
        let out_scale = q.tail_level * 0.25;
        let tone_a = 1.0 / (1.0 - q.tone);
        let tone_b = q.tone * tone_a;
        let half_sqrt = 0.707_106_78_f32;
        let mut damp = self.damp;
        let mut line_gain = [0f32; LINES];
        for j in 0..LINES {
            line_gain[j] = q.line_gain[j] * (1.0 - q.line_damp[j]);
        }
        let [mut prev_a, mut prev_b] = self.tone_prev;
        let [mut low_a, mut low_b] = self.likeness_low;
        let mut prev_likeness = self.likeness_prev;
        for i in 0..n {
            let y = &mut state[i];
            for j in 0..LINES {
                damp[j] = line_gain[j] * y[j] + q.line_damp[j] * damp[j];
            }
            let w = hadamard16(&damp);
            let (out_a, out_b) = (w[TAP_A], w[TAP_B]);
            let (fm, fs) = (feed[0][i], feed[1][i]);
            for j in 0..LINES {
                y[j] = 0.25 * w[j] + FEED_MID[j] * fm + FEED_SIDE[j] * fs;
            }
            loudest = loudest.max(out_a.abs()).max(out_b.abs());
            // First-order tone correction (high notes decay faster).
            let a = tone_a * out_a - tone_b * prev_a;
            prev_a = out_a;
            let b = tone_a * out_b - tone_b * prev_b;
            prev_b = out_b;
            // Likeness of the ears: 1 in the bass, falling as 1 / (1 + (f / 360)^2) on headphones.
            let (u, v) = if q.likeness_on {
                low_a = a + (low_a - a) * q.likeness_pole;
                low_b = q.likeness_pole * (low_b + b - prev_likeness);
                prev_likeness = b;
                (low_a + (a - low_a) * half_sqrt, low_b * half_sqrt)
            } else {
                (a * half_sqrt, b * half_sqrt)
            };
            room_l[i] = q.echo_level * (near[0][i] + far[0][i]) + out_scale * (u + v);
            room_r[i] = q.echo_level * (near[1][i] + far[1][i]) + out_scale * (u - v);
        }
        if q.surround {
            let mut faded = [0f32; BLK];
            for i in 0..n {
                faded[i] = side[i] * fade[i];
            }
            self.surround.add(q, &faded[..n], room_l, room_r);
        }
        let flush = |v: &mut f32| {
            if v.abs() < FLUSH {
                *v = 0.0;
            }
        };
        for v in damp
            .iter_mut()
            .chain([&mut prev_a, &mut prev_b, &mut low_a, &mut low_b, &mut prev_likeness])
            .chain(self.feed_high.iter_mut())
            .chain(self.feed_low.iter_mut())
            .chain(self.far_ear.iter_mut())
            .chain(self.echo_high.iter_mut())
        {
            flush(v);
        }
        self.damp = damp;
        self.tone_prev = [prev_a, prev_b];
        self.likeness_low = [low_a, low_b];
        self.likeness_prev = prev_likeness;
        for j in 0..LINES {
            let mut column = [0f32; BLK];
            for (c, s) in column[..n].iter_mut().zip(&state) {
                *c = s[j];
            }
            let ring = &mut self.lines[j * (LINE_RING + BLK)..(j + 1) * (LINE_RING + BLK)];
            ring_write_wrapping(ring, line_len, self.line_pos, &column[..n]);
        }
        self.line_pos = (self.line_pos + n) & line_mask;

        // Sleep: feed and tail both gone for longer than all rings.
        if peak < SILENT_FEED && loudest < SILENT_TAIL {
            self.quiet_samples += n;
            if self.quiet_samples > q.ring + q.echo_ring + ALLPASS_RING {
                self.clear_room();
                self.asleep = true;
            }
        } else {
            self.quiet_samples = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48000.0;

    // ---------------------------------------------------------------- helpers

    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
        }
    }

    fn hp(space: usize, amount: f64, sr: f64) -> SpatialParams {
        compile(true, true, space, amount, sr)
    }

    fn off() -> SpatialParams {
        compile(false, true, 0, 50.0, SR)
    }

    /// Runs `l`, `r` through the engine in callbacks of `size` frames.
    fn run(e: &mut SpatialEngine, p: &SpatialParams, l: &mut [f64], r: &mut [f64], size: usize) {
        for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
            e.process(p, a, b);
        }
    }

    /// Impulse response (fresh engine, ramps settled): input `il` left and `ir` right at sample 0.
    fn impulse(p: &SpatialParams, seconds: f64, il: f64, ir: f64) -> (Vec<f64>, Vec<f64>) {
        let mut e = SpatialEngine::new();
        let settle = 9600;
        run(&mut e, p, &mut vec![1e-9; settle], &mut vec![1e-9; settle], 512);
        let n = (seconds * p.key.2 as f64) as usize;
        let (mut l, mut r) = (vec![0.0; n], vec![0.0; n]);
        l[0] = il;
        r[0] = ir;
        run(&mut e, p, &mut l, &mut r, 512);
        (l, r)
    }

    fn goertzel(x: &[f64], f: f64, sr: f64) -> (f64, f64) {
        let w = 2.0 * PI * f / sr;
        let (c, s) = (w.cos(), w.sin());
        let (mut re, mut im, mut a, mut b) = (0.0, 0.0, 1.0, 0.0);
        for v in x {
            re += v * a;
            im -= v * b;
            let t = a * c - b * s;
            b = a * s + b * c;
            a = t;
        }
        (re, im)
    }

    /// Two second-order band-pass sections in series (Q 1.4).
    fn bandpass(x: &[f64], f: f64, sr: f64) -> Vec<f64> {
        let w = 2.0 * PI * f / sr;
        let alpha = w.sin() / 2.8;
        let a0 = 1.0 + alpha;
        let (b0, a1, a2) = (alpha / a0, -2.0 * w.cos() / a0, (1.0 - alpha) / a0);
        let mut y = x.to_vec();
        for _ in 0..2 {
            let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
            for v in y.iter_mut() {
                let o = b0 * (*v - x2) - a1 * y1 - a2 * y2;
                x2 = x1;
                x1 = *v;
                y2 = y1;
                y1 = o;
                *v = o;
            }
        }
        y
    }

    /// Time for the energy to fall from -5 dB to -35 dB, doubled (RT60 from a T30 reading).
    fn decay_time(x: &[f64], sr: f64) -> f64 {
        let total: f64 = x.iter().map(|v| v * v).sum();
        let (mut acc, mut a, mut b) = (0.0, 0usize, 0usize);
        for (i, v) in x.iter().enumerate() {
            acc += v * v;
            let left = 10.0 * ((total - acc) / total + 1e-30).log10();
            if a == 0 && left < -5.0 {
                a = i;
            }
            if b == 0 && left < -35.0 {
                b = i;
                break;
            }
        }
        (b as f64 - a as f64) / sr * 2.0
    }

    /// Likeness of the two ears: largest normalised cross-correlation within +-1 ms over the first 80 ms, mean of the
    /// octaves 500 Hz, 1 kHz and 2 kHz.
    fn likeness(l: &[f64], r: &[f64], sr: f64) -> f64 {
        let n = (0.08 * sr) as usize;
        let pad = vec![0.0; 500];
        let a: Vec<f64> = pad.iter().chain(&l[..n]).copied().collect();
        let b: Vec<f64> = pad.iter().chain(&r[..n]).copied().collect();
        let mut sum = 0.0;
        for f in [500.0, 1000.0, 2000.0] {
            let (x, y) = (bandpass(&a, f, sr), bandpass(&b, f, sr));
            let e = (x.iter().map(|v| v * v).sum::<f64>() * y.iter().map(|v| v * v).sum::<f64>()).sqrt();
            let k = (0.001 * sr) as i64;
            let mut best = 0.0f64;
            for lag in -k..=k {
                let mut c = 0.0;
                for i in 0..x.len() as i64 {
                    let j = i + lag;
                    if j >= 0 && j < x.len() as i64 {
                        c += x[i as usize] * y[j as usize];
                    }
                }
                best = best.max((c / e).abs());
            }
            sum += best / 3.0;
        }
        sum
    }

    /// Highest and lowest third-octave level (dB, both ears, relative to the direct sound `g`), 125 Hz to 10 kHz.
    fn tone_spread(l: &[f64], r: &[f64], g: f64, sr: f64) -> (f64, f64) {
        let (mut hi, mut lo) = (f64::MIN, f64::MAX);
        for k in 0..20 {
            let f0 = 125.0 * 2f64.powf(k as f64 / 3.0);
            let mut power = 0.0;
            for q in 0..24 {
                let f = f0 * 2f64.powf((q as f64 / 24.0 - 0.5) / 3.0);
                let (a, b) = (goertzel(l, f, sr), goertzel(r, f, sr));
                power += (a.0 * a.0 + a.1 * a.1 + b.0 * b.0 + b.1 * b.1) / 48.0 / g / g;
            }
            let d = 10.0 * power.log10();
            hi = hi.max(d);
            lo = lo.min(d);
        }
        (hi, lo)
    }

    /// Mean square after K-weighting (BS.1770, 48 kHz).
    fn k_weighted(x: &[f64]) -> f64 {
        let mut y = x.to_vec();
        for (b, a) in [
            ([1.53512485958697, -2.69169618940638, 1.19839281085285], [-1.69065929318241, 0.73248077421585]),
            ([1.0, -2.0, 1.0], [-1.99004745483398, 0.99007225036621]),
        ] {
            let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
            for v in y.iter_mut() {
                let o = b[0] * *v + b[1] * x1 + b[2] * x2 - a[0] * y1 - a[1] * y2;
                x2 = x1;
                x1 = *v;
                y2 = y1;
                y1 = o;
                *v = o;
            }
        }
        y.iter().map(|v| v * v).sum::<f64>() / y.len() as f64
    }

    fn pink(n: usize, seed: u64) -> Vec<f64> {
        let mut rng = Noise(seed);
        let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
        (0..n)
            .map(|_| {
                let w = rng.next();
                a = 0.99765 * a + w * 0.0990460;
                b = 0.96300 * b + w * 0.2965164;
                c = 0.57000 * c + w * 1.0526913;
                (a + b + c + w * 0.1848) * 0.05
            })
            .collect()
    }

    // ---------------------------------------------------------------- appendix A

    #[test]
    fn appendix_a_parameters() {
        let close = |a: f64, b: f64, what: &str| assert!((a - b).abs() < 1e-5, "{what}: {a} against {b}");
        let g = [0.639577, 0.786105, 0.916155, 0.955460];
        let f = [0.230458, 0.222280, 0.156822, 0.157109];
        let tb = [0.272727, 0.368421, 0.481481, 0.587302];
        let late = [0.274113, 0.289107, 0.195066, 0.137165];
        let er = [0.897662, 0.814348, 0.809805, 0.764446];
        let gain = [0.889989, 0.879458, 0.912572, 0.933260];
        let lowpass = [0.399997, 0.427053, 0.455938, 0.519703];
        let rings = [(4096, 2048), (4096, 2048), (4096, 4096), (4096, 4096)];
        let lines: [[u16; 16]; 4] = [
            [1087, 1597, 2341, 1423, 2099, 1277, 1877, 1151, 1693, 2473, 1511, 2213, 1361, 1987, 1213, 1777],
            [1087, 1597, 2341, 1423, 2099, 1277, 1877, 1151, 1693, 2473, 1511, 2213, 1361, 1987, 1213, 1777],
            [1217, 1801, 2647, 1607, 2371, 1439, 2129, 1289, 1901, 2797, 1697, 2503, 1523, 2239, 1361, 2003],
            [1583, 2339, 3449, 2089, 3083, 1871, 2767, 1693, 2467, 3637, 2213, 3257, 1979, 2917, 1777, 2609],
        ];
        for s in 0..4 {
            let p = hp(s, 50.0, SR);
            close(p.line_gain[0] as f64, g[s], "g");
            close(p.line_damp[0] as f64, f[s], "f");
            close(p.tone as f64, tb[s], "tb");
            close(p.tail_level as f64, late[s], "late");
            close(p.echo_level as f64, er[s], "er");
            close(p.gain, gain[s], "gain");
            close(p.feed_lowpass as f64, lowpass[s], "low-pass pole");
            assert_eq!((p.ring, p.echo_ring), rings[s], "rings, space {s}");
            assert_eq!(p.allpass_len, [227, 347]);
            assert_eq!(p.crossfeed_delay, 10);
            close(p.crossfeed_pole, 0.888865, "crossfeed pole");
            close(p.feed_highpass as f64, 0.988288, "90 Hz");
            close(p.echo_highpass as f64, 0.971613, "220 Hz");
            close(p.likeness_pole as f64, 0.953969, "360 Hz");
            close(p.far_ear_pole as f64, 0.854636, "1200 Hz");
            assert_eq!(p.line_len, lines[s], "line lengths, space {s}");
        }
        // Studio echoes: (near, far, gain, from the left), in order of level
        let left = [
            (221, 229, 0.240, true), (257, 274, 0.237, true), (657, 684, 0.233, false), (312, 327, 0.206, true), (714, 739, 0.159, false),
            (745, 769, 0.152, false), (458, 463, 0.147, true), (857, 885, 0.146, false), (522, 533, 0.134, true), (880, 901, 0.125, false),
        ];
        let right = [
            (367, 392, 0.325, false), (413, 439, 0.306, true), (221, 229, 0.240, false), (447, 469, 0.203, false), (489, 511, 0.196, true),
            (489, 509, 0.187, false), (528, 549, 0.181, true), (458, 463, 0.147, false), (857, 885, 0.146, true), (661, 677, 0.138, false),
        ];
        let p = hp(0, 50.0, SR);
        for (speaker, list) in [(0, left), (1, right)] {
            for (i, (near, far, g, from_left)) in list.iter().enumerate() {
                assert_eq!(p.echo_delay[speaker][0][i], *near, "near delay {speaker}/{i}");
                assert_eq!(p.echo_delay[speaker][1][i], *far, "far delay {speaker}/{i}");
                assert!((p.echo_gain[speaker][0][i] as f64 - g).abs() < 6e-4, "echo gain {speaker}/{i}: {}", p.echo_gain[speaker][0][i]);
                assert_eq!(p.echo_from_left[speaker][i], *from_left, "side {speaker}/{i}");
            }
        }
        let c = hp(3, 50.0, SR);
        let used = |s: usize| c.echo_gain[s][0].iter().filter(|g| **g != 0.0).count();
        assert_eq!((used(0), used(1)), (2, 4), "Cathedral echoes inside 80 ms");
    }

    /// Level of the room response (both ears separately) in windows after a centred click, in dB.
    #[test]
    fn appendix_a_centred_click_levels() {
        // Energy in the window, against a click of amplitude 1 (the compensation gain is part of the figure).
        let level = |l: &[f64], a: f64, b: f64| {
            let (i, j) = ((a * SR) as usize, (b * SR) as usize);
            10.0 * l[i..j].iter().map(|v| v * v).sum::<f64>().log10()
        };
        let cases = [
            (0, [(0.001, 0.010, -10.88, -11.27), (0.010, 0.050, -13.37, -12.30), (0.050, 0.200, -25.39, -25.77)]),
            (3, [(0.010, 0.050, -15.00, -19.18), (0.050, 0.200, -13.96, -14.50), (0.2, 1.0, -18.77, -19.92)]),
        ];
        for (space, windows) in cases {
            let p = hp(space, 50.0, SR);
            let (l, r) = impulse(&p, 1.2, 1.0, 1.0);
            for (a, b, want_l, want_r) in windows {
                let (got_l, got_r) = (level(&l, a, b), level(&r, a, b));
                println!("SPATIAL click {space} {a}-{b}: {got_l:.2} / {got_r:.2} (appendix {want_l} / {want_r})");
                assert!((got_l - want_l).abs() < 0.1 && (got_r - want_r).abs() < 0.1, "space {space} {a}-{b}: {got_l:.2} / {got_r:.2}");
            }
        }
    }

    // ---------------------------------------------------------------- behaviour

    fn music(n: usize, seed: u64) -> (Vec<f64>, Vec<f64>) {
        let mut rng = Noise(seed);
        let l: Vec<f64> = (0..n).map(|i| 0.3 * (2.0 * PI * 220.0 * i as f64 / SR).sin() + 0.2 * rng.next()).collect();
        let r: Vec<f64> = (0..n).map(|i| 0.3 * (2.0 * PI * 330.0 * i as f64 / SR).sin() + 0.2 * rng.next()).collect();
        (l, r)
    }

    #[test]
    fn silence_in_gives_exact_silence_for_every_space_and_device() {
        for space in 0..SPACES.len() {
            for headphones in [true, false] {
                let p = compile(true, headphones, space, 100.0, SR);
                let mut e = SpatialEngine::new();
                let (mut l, mut r) = (vec![0.0; 480000], vec![0.0; 480000]);
                run(&mut e, &p, &mut l, &mut r, 512);
                assert!(l.iter().chain(&r).all(|v| *v == 0.0), "space {space}, headphones {headphones}");
            }
        }
    }

    #[test]
    fn off_is_bit_exact_and_comes_back_after_on_and_off() {
        let (xl, xr) = music(48000 * 4, 1);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = (xl[..48000].to_vec(), xr[..48000].to_vec());
        run(&mut e, &off(), &mut l, &mut r, 512);
        assert!(l == xl[..48000] && r == xr[..48000], "off changes the samples");
        // on for a second, off for two: bit-exact again within one second of switching off
        let on = hp(3, 100.0, SR);
        let (mut l, mut r) = (xl[48000..96000].to_vec(), xr[48000..96000].to_vec());
        run(&mut e, &on, &mut l, &mut r, 512);
        let (mut l, mut r) = (xl[96000..].to_vec(), xr[96000..].to_vec());
        run(&mut e, &off(), &mut l, &mut r, 512);
        assert!(l[48000..] == xl[96000 + 48000..] && r[48000..] == xr[96000 + 48000..], "not bit-exact one second after switching off");
    }

    #[test]
    fn no_delay_first_sample_is_the_input_times_the_gain() {
        for space in 0..SPACES.len() {
            let p = hp(space, 50.0, SR);
            let (l, r) = impulse(&p, 0.05, 1.0, 1.0);
            assert!((l[0] - p.gain).abs() < 1e-9 && (r[0] - p.gain).abs() < 1e-9, "space {space}: {} {}", l[0], p.gain);
        }
        let p = hp(0, 0.0, SR);
        let (l, r) = impulse(&p, 0.1, 1.0, 1.0);
        assert!(l[0] == 1.0 && l[1..].iter().chain(&r[1..]).all(|v| *v == 0.0), "amount 0, centred click");
    }

    #[test]
    fn centred_voice_direct_path_is_untouched_and_the_sum_is_kept() {
        let (xl, _) = music(48000, 4);
        let p = hp(2, 0.0, SR);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = (xl.clone(), xl.clone());
        run(&mut e, &p, &mut l, &mut r, 512);
        assert!(l == xl && r == xl, "centred voice changed at amount 0");
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = (xl.clone(), vec![0.0; xl.len()]);
        run(&mut e, &p, &mut l, &mut r, 512);
        let worst = (0..xl.len()).map(|i| (l[i] + r[i] - xl[i]).abs()).fold(0.0, f64::max);
        assert!(worst < 1e-12, "L+R changes by {worst}");
        assert!(r.iter().any(|v| v.abs() > 0.01), "nothing reaches the far ear");
    }

    #[test]
    fn out_of_the_head_likeness_of_the_ears() {
        let limits50 = [0.75, 0.78, 0.86, 0.89];
        for space in 0..4 {
            let (l, r) = impulse(&hp(space, 50.0, SR), 0.2, 1.0, 1.0);
            let v50 = likeness(&l, &r, SR);
            let (l, r) = impulse(&hp(space, 100.0, SR), 0.2, 1.0, 1.0);
            let v100 = likeness(&l, &r, SR);
            println!("SPATIAL likeness space {space}: amount 50 {v50:.2}, amount 100 {v100:.2}");
            assert!(v50 <= limits50[space], "space {space} at 50: {v50:.2}");
            assert!(v100 <= 0.50, "space {space} at 100: {v100:.2}");
        }
    }

    #[test]
    fn tone_of_a_centred_voice() {
        for space in 0..4 {
            let p = hp(space, 50.0, SR);
            let (l, r) = impulse(&p, (ROOMS[space].decay.0 * 1.8).max(1.0), 1.0, 1.0);
            let (hi, lo) = tone_spread(&l, &r, l[0], SR);
            println!("SPATIAL tone space {space}: {hi:+.1} / {lo:+.1} dB");
            assert!(hi <= 3.6 && lo >= -2.0, "space {space}: {hi:+.1} / {lo:+.1}");
        }
    }

    #[test]
    fn loudness_on_against_off() {
        let n = 48000 * 6;
        let (m, s) = (pink(n, 7), pink(n, 99));
        for space in 0..SPACES.len() {
            for amount in [25.0, 50.0, 75.0, 100.0] {
                let mut e = SpatialEngine::new();
                let mut l: Vec<f64> = (0..n).map(|k| m[k] + 0.5 * s[k]).collect();
                let mut r: Vec<f64> = (0..n).map(|k| m[k] - 0.5 * s[k]).collect();
                let before = k_weighted(&l[96000..]) + k_weighted(&r[96000..]);
                run(&mut e, &hp(space, amount, SR), &mut l, &mut r, 512);
                let after = k_weighted(&l[96000..]) + k_weighted(&r[96000..]);
                let lu = 10.0 * (after / before).log10();
                println!("SPATIAL loudness space {space} amount {amount}: {lu:+.2} LU");
                assert!(lu.abs() < 0.5, "space {space} amount {amount}: {lu:+.2} LU");
            }
        }
    }

    #[test]
    fn decay_time_at_1_khz_at_three_sample_rates() {
        let want = [0.31, 0.62, 1.92, 4.69, 0.40];
        for sr in [44100.0, 48000.0, 96000.0] {
            for space in 0..SPACES.len() {
                let p = hp(space, 50.0, sr);
                let (l, _) = impulse(&p, (ROOMS[space].decay.0 * 1.8).max(1.0), 1.0, 1.0);
                let t = decay_time(&bandpass(&l[1..], 1000.0, sr), sr);
                println!("SPATIAL decay {sr} space {space}: {t:.2} s (want {})", want[space]);
                assert!((t / want[space] - 1.0).abs() < 0.15, "{sr} Hz, space {space}: {t:.2} s");
            }
        }
    }

    #[test]
    fn the_tail_ends_and_the_room_goes_to_sleep() {
        let p = hp(3, 100.0, SR);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = music(48000, 9);
        run(&mut e, &p, &mut l, &mut r, 512);
        let mut blocks = 0;
        while !e.is_asleep() && blocks < 48000 * 14 / 512 {
            let (mut a, mut b) = ([0.0; 512], [0.0; 512]);
            e.process(&p, &mut a, &mut b);
            blocks += 1;
        }
        let seconds = blocks as f64 * 512.0 / SR;
        println!("SPATIAL Cathedral sleeps {seconds:.1} s after the sound stops");
        assert!(e.is_asleep() && seconds < 12.0, "{seconds:.1} s");
        let (mut a, mut b) = (vec![0.0; 48000 * 5], vec![0.0; 48000 * 5]);
        run(&mut e, &p, &mut a, &mut b, 512);
        assert!(a.iter().chain(&b).all(|v| *v == 0.0), "not exactly silent when asleep");
    }

    #[test]
    fn no_clicks_when_switching_everything() {
        let n = 48000 * 7;
        let amp = 0.4;
        let tone = |i: usize| amp * (2.0 * PI * 300.0 * i as f64 / SR).sin();
        let phases = [
            off(),
            hp(0, 50.0, SR),
            hp(0, 100.0, SR),
            hp(3, 100.0, SR),
            hp(1, 20.0, SR),
            compile(true, false, 2, 30.0, SR),
            off(),
        ];
        let mut e = SpatialEngine::new();
        let mut out = Vec::new();
        for i in (0..n).step_by(512) {
            let p = &phases[(i * phases.len() / n).min(phases.len() - 1)];
            let mut a: Vec<f64> = (i..i + 512).map(tone).collect();
            let mut b: Vec<f64> = a.iter().map(|v| v * 0.3).collect();
            e.process(p, &mut a, &mut b);
            out.extend(a);
        }
        let plain = amp * (2.0 * PI * 300.0 / SR).powi(2);
        let worst = (1..out.len() - 1).map(|i| (out[i + 1] - 2.0 * out[i] + out[i - 1]).abs()).fold(0.0, f64::max);
        println!("SPATIAL switching: second difference {:.2}x the plain tone", worst / plain);
        assert!(worst < 1.5 * plain, "{:.2}x", worst / plain);
        let from = out.len() - 20000;
        assert!(out[from..].iter().enumerate().all(|(k, v)| *v == tone(from + k)), "not bit-exact after off");
    }

    #[test]
    fn full_scale_noise_stays_finite_and_bounded() {
        for space in 0..SPACES.len() {
            let mut e = SpatialEngine::new();
            let mut rng = Noise(11 + space as u64);
            let (mut l, mut r): (Vec<f64>, Vec<f64>) = ((0..48000 * 3).map(|_| rng.next()).collect(), (0..48000 * 3).map(|_| rng.next()).collect());
            run(&mut e, &hp(space, 100.0, SR), &mut l, &mut r, 333);
            let peak = l.iter().chain(&r).fold(0.0f64, |m, v| if v.is_finite() { m.max(v.abs()) } else { f64::INFINITY });
            assert!(peak < 4.0, "space {space}: peak {peak}");
        }
    }

    #[test]
    fn every_sample_rate_is_finite_and_inside_the_rings() {
        for sr in [8000.0, 16000.0, 44100.0, 48000.0, 88200.0, 96000.0, 176400.0, 192000.0] {
            for space in 0..SPACES.len() {
                for headphones in [true, false] {
                    let p = compile(true, headphones, space, 100.0, sr);
                    let ok = |d: u16, ring: usize| (BLK + 1..=ring).contains(&(d as usize));
                    for s in 0..2 {
                        for ear in 0..2 {
                            for t in 0..ECHOES {
                                // places that no echo fills (a big room at a low rate) have gain 0 and delay 0
                                if p.echo_gain[s][ear][t] != 0.0 {
                                    assert!(ok(p.echo_delay[s][ear][t], p.echo_ring - BLK), "echo delay at {sr} Hz");
                                }
                            }
                        }
                    }
                    assert!(p.line_len.iter().all(|d| ok(*d, p.ring)), "line length at {sr} Hz, space {space}");
                    assert!(p.allpass_len.iter().all(|d| ok(*d, ALLPASS_RING)));
                    let mut e = SpatialEngine::new();
                    let mut rng = Noise(3);
                    let n = (sr * 0.6) as usize;
                    let (mut l, mut r): (Vec<f64>, Vec<f64>) = ((0..n).map(|_| rng.next()).collect(), (0..n).map(|_| rng.next()).collect());
                    run(&mut e, &p, &mut l, &mut r, 200);
                    assert!(l.iter().chain(&r).all(|v| v.is_finite()), "{sr} Hz, space {space}");
                }
            }
        }
    }

    #[test]
    fn callback_size_does_not_change_the_samples() {
        let (xl, xr) = music(16384, 5);
        let p = hp(2, 80.0, SR);
        let reference = {
            let (mut l, mut r) = (xl.clone(), xr.clone());
            run(&mut SpatialEngine::new(), &p, &mut l, &mut r, 512);
            (l, r)
        };
        for size in [1usize, 7, 64, 100, 441, 1024, 4096] {
            let (mut l, mut r) = (xl.clone(), xr.clone());
            run(&mut SpatialEngine::new(), &p, &mut l, &mut r, size);
            assert!((l, r) == reference, "callback size {size} changes the samples");
        }
    }

    #[test]
    fn switching_off_forgets_the_tail() {
        let p = hp(3, 100.0, SR);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = music(48000, 6);
        run(&mut e, &p, &mut l, &mut r, 512);
        let (mut a, mut b) = (vec![0.1; 48000], vec![0.1; 48000]);
        run(&mut e, &off(), &mut a, &mut b, 512);
        let (mut a, mut b) = (vec![0.0; 48000], vec![0.0; 48000]);
        run(&mut e, &p, &mut a, &mut b, 512);
        assert!(a.iter().chain(&b).all(|v| *v == 0.0), "the old tail came back");
    }

    /// The real chain calls `process` with at most `BLK` frames. Music in the room, the room faded out (switched off, or
    /// Amount 0), then back on with silence: nothing of the old tail may play.
    fn old_tail_never_returns(size: usize, back_on: SpatialParams, faded_out: SpatialParams) {
        let p = hp(3, 100.0, SR);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = music(48000, 6);
        run(&mut e, &p, &mut l, &mut r, size);
        let (mut a, mut b) = (vec![0.1; 48000], vec![0.1; 48000]);
        run(&mut e, &faded_out, &mut a, &mut b, size);
        let (mut a, mut b) = (vec![0.0; 48000], vec![0.0; 48000]);
        run(&mut e, &back_on, &mut a, &mut b, size);
        assert!(a.iter().chain(&b).all(|v| *v == 0.0), "the old tail came back (calls of {size} frames)");
    }

    #[test]
    fn the_old_tail_does_not_come_back_with_calls_of_128_frames() {
        for size in [128, 100, 64, 7] {
            // switched off, later on again
            old_tail_never_returns(size, hp(3, 100.0, SR), off());
            // Amount 100 -> 0 -> 100 with the switch on
            old_tail_never_returns(size, hp(3, 100.0, SR), hp(3, 0.0, SR));
        }
    }

    #[test]
    fn reset_removes_the_old_tail() {
        let p = hp(3, 100.0, SR);
        let mut e = SpatialEngine::new();
        let (mut l, mut r) = music(48000, 2);
        run(&mut e, &p, &mut l, &mut r, 512);
        e.reset();
        let (mut a, mut b) = (vec![0.0; 48000], vec![0.0; 48000]);
        run(&mut e, &p, &mut a, &mut b, 512);
        assert!(a.iter().chain(&b).all(|v| *v == 0.0), "old tail after reset");
    }

    #[test]
    fn a_new_space_while_music_plays_has_no_click_and_loads() {
        let n = 48000 * 3;
        let tone = |i: usize| 0.4 * (2.0 * PI * 300.0 * i as f64 / SR).sin();
        let mut e = SpatialEngine::new();
        let mut out = Vec::new();
        for i in (0..n).step_by(256) {
            let p = hp(if i < n / 2 { 0 } else { 3 }, 50.0, SR);
            let mut a: Vec<f64> = (i..i + 256).map(tone).collect();
            let mut b = a.clone();
            e.process(&p, &mut a, &mut b);
            out.extend(a);
        }
        let plain = 0.4 * (2.0 * PI * 300.0 / SR).powi(2);
        let worst = (1..out.len() - 1).map(|i| (out[i + 1] - 2.0 * out[i] + out[i - 1]).abs()).fold(0.0, f64::max);
        assert!(worst < 1.5 * plain, "{:.2}x", worst / plain);
        assert_eq!(e.run.key.0, 3, "the new space was not loaded");
    }

    #[test]
    fn no_allocation_and_no_subnormal_numbers() {
        use crate::dsp::counting_alloc::allocations;
        let mut e = SpatialEngine::new();
        let (xl, xr) = music(24000, 8);
        let plan = [hp(0, 50.0, SR), hp(3, 100.0, SR), compile(true, false, 2, 70.0, SR), off(), hp(3, 100.0, SR)];
        // everything the test itself needs is made before the count starts
        let mut bufs: Vec<(Vec<f64>, Vec<f64>)> = plan.iter().map(|_| (xl.clone(), xr.clone())).collect();
        let (mut zl, mut zr) = ([0.0f64; 512], [0.0f64; 512]);
        let before = allocations();
        let mut subnormals = 0;
        for (p, (l, r)) in plan.iter().zip(bufs.iter_mut()) {
            for (k, (a, b)) in l.chunks_mut(512).zip(r.chunks_mut(512)).enumerate() {
                e.process(p, a, b);
                if k % 8 == 0 {
                    subnormals += e.subnormals();
                }
            }
        }
        // then silence until the room sleeps, counting every 8th block
        let mut blocks = 0;
        while !e.is_asleep() && blocks < 48000 * 14 / 512 {
            zl.fill(0.0);
            zr.fill(0.0);
            e.process(&plan[4], &mut zl, &mut zr);
            if blocks % 8 == 0 {
                subnormals += e.subnormals();
            }
            blocks += 1;
        }
        e.reset();
        let spent = allocations() - before;
        println!("SPATIAL subnormals {subnormals}, allocations {spent}");
        assert_eq!(subnormals, 0, "subnormal numbers in the tail");
        assert_eq!(spent, 0, "allocations in process or reset");
        assert!(e.is_asleep() && blocks > 0);
    }

    // ---------------------------------------------------------------- virtual loudspeakers

    #[test]
    fn a_loudspeaker_reaches_the_near_ear_first_and_louder() {
        let treble = |f: [f32; 3]| 20.0 * ((f[0] - f[1]) / (1.0 - f[2])).abs().log10(); // at half the sample rate
        let bass = |f: [f32; 3]| (f[0] + f[1]) / (1.0 + f[2]);
        let (near, near_f) = ear_path(90.0, 0.0, 0, SR);
        let (far, far_f) = ear_path(90.0, 0.0, 1, SR);
        assert!((0.0006..0.0007).contains(&(far - near)), "time between the ears {}", far - near);
        assert!(treble(near_f) - treble(far_f) > 12.0, "{} / {}", treble(near_f), treble(far_f));
        assert!((bass(near_f) - 1.0).abs() < 1e-3 && (bass(far_f) - 1.0).abs() < 1e-3);
        assert_eq!(ear_path(-90.0, 0.0, 1, SR), (near, near_f), "the right side is the mirror image");
        let (up_l, up_r) = (ear_path(50.0, 80.0, 0, SR).0, ear_path(50.0, 80.0, 1, SR).0);
        assert!((up_r - up_l).abs() < 0.0002, "almost overhead both ears hear it at about the same time");
    }

    #[test]
    fn surround_leaves_a_centred_voice_alone_and_spreads_the_sides() {
        let with = hp(SURROUND, 50.0, SR);
        let without = SpatialParams { surround: false, ..with };
        assert!(with.surround && !compile(true, false, SURROUND, 50.0, SR).surround && !hp(0, 50.0, SR).surround);
        let (a, b) = (impulse(&with, 0.2, 1.0, 1.0), impulse(&without, 0.2, 1.0, 1.0));
        assert!(a == b, "the loudspeakers play a centred voice");
        let (a, b) = (impulse(&with, 0.2, 1.0, -1.0), impulse(&without, 0.2, 1.0, -1.0));
        let diff = |x: &[f64], y: &[f64]| x.iter().zip(y).map(|(p, q)| p - q).collect::<Vec<_>>();
        for (ear, d) in [diff(&a.0, &b.0), diff(&a.1, &b.1)].iter().enumerate() {
            let first = d.iter().position(|v| v.abs() > 1e-6).unwrap() as f64 / SR;
            let energy = |x: &[f64]| x.iter().map(|v| v * v).sum::<f64>();
            let ends = energy(&d[(0.06 * SR) as usize..]) / energy(d);
            assert!((0.007..0.012).contains(&first), "ear {ear}: first arrival {first}");
            assert!(ends < 0.001, "ear {ear}: {ends} of the energy after 60 ms");
        }
    }
}
