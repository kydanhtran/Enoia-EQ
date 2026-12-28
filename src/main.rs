mod audio;
mod dsp;
mod ipc;
mod models;
mod storage;

use crate::audio::{get_default_output_uid, list_output_devices};
use crate::dsp::DspEngine;
use crate::models::EqMode;
use crate::storage::{load_or_init_state, state_file_path};
use std::time::Instant;

fn run_self_test() -> i32 {
    println!("=== Enoia EQ Self-Test ===");

    let state = load_or_init_state();
    let state_path = state_file_path();
    println!(
        "State loaded: {} presets, path={}",
        state.presets.len(),
        state_path.display()
    );
    for p in &state.presets {
        if !p.is_factory {
            println!("  [User] {:?}: {}", p.mode, p.name);
        }
    }

    let devices = list_output_devices();
    let default_uid = get_default_output_uid();
    println!(
        "Discovered physical CoreAudio output devices ({}):",
        devices.len()
    );
    for d in &devices {
        println!(
            "  - {} [{}] uid={} sr={:.0}Hz ch={} alive={} default={} hw_vol={:?}",
            d.name,
            format!("{:?}", d.transport),
            d.uid,
            d.sample_rate,
            d.output_channels,
            d.is_alive,
            d.is_default,
            d.hardware_volume
        );
        assert!(
            !d.uid.starts_with("local.enoia.eq"),
            "our own aggregate device leaked into list"
        );
    }
    println!("Current default output UID: {default_uid}");

    // Benchmark 1 second of 48 kHz stereo audio across 10 bands
    let dsp = DspEngine::new();
    let mut bench_state = state;
    bench_state.enabled = true;
    bench_state.active_mode = EqMode::Advanced;
    bench_state.working_advanced.bands = [3.5, -2.0, 1.5, 4.0, -1.0, 2.5, 3.0, -3.0, 2.0, 1.0];
    dsp.compile_and_publish(&bench_state, 48000.0, 1.0, true, false);

    let frames = 48000usize;
    let mut in_buf = vec![0.0f32; frames * 2];
    let mut out_buf = vec![0.0f32; frames * 2];
    for i in 0..frames {
        let s = (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48000.0).sin() as f32 * 0.4;
        in_buf[i * 2] = s;
        in_buf[i * 2 + 1] = -s;
    }

    let t0 = Instant::now();
    for chunk in 0..(frames / 512) {
        let off = chunk * 512 * 2;
        unsafe {
            dsp.process_frames(
                in_buf.as_ptr().add(off),
                in_buf.as_ptr().add(off + 1),
                2,
                out_buf.as_mut_ptr().add(off),
                out_buf.as_mut_ptr().add(off + 1),
                2,
                512,
            );
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("DSP benchmark (1s stereo 48kHz @ 10 bands): {elapsed_ms:.3} ms");

    if devices.is_empty() {
        eprintln!("WARNING: No physical output devices found");
    }
    0
}

fn main() {
    if std::env::args().any(|a| a == "--self-test") {
        std::process::exit(run_self_test());
    }
    let initial_state = load_or_init_state();
    ipc::AppRuntime::start(initial_state);
}
