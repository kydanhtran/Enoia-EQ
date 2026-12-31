pub mod supervisor;

use crate::dsp::DspEngine;
use crate::models::DeviceInfo;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::Arc;

pub const HAL_DEFAULT_OUTPUT_CHANGED: u32 = 1;
pub const HAL_DEVICES_CHANGED: u32 = 2;
pub const HAL_DEVICE_DIED: u32 = 3;
pub const HAL_SAMPLE_RATE_CHANGED: u32 = 4;
pub const HAL_STREAMS_CHANGED: u32 = 5;
pub const HAL_OVERLOAD: u32 = 6;
pub const HAL_WILL_SLEEP: u32 = 7;
pub const HAL_DID_WAKE: u32 = 8;
pub const HAL_VOLUME_CHANGED: u32 = 9;

extern "C" {
    fn enoia_audio_list_devices_json() -> *mut c_char;
    fn enoia_audio_get_default_output_uid() -> *mut c_char;
    fn enoia_audio_set_default_output_uid(uid_utf8: *const c_char) -> i32;
    fn enoia_audio_set_device_volume(uid_utf8: *const c_char, volume: f32) -> i32;
    fn enoia_audio_set_device_mute(uid_utf8: *const c_char, muted: bool) -> i32;
    fn enoia_audio_any_other_process_active() -> bool;
    fn enoia_audio_register_global_listeners();
    fn enoia_audio_start_session(
        target_uid_utf8: *const c_char,
        dsp_ctx: *mut libc::c_void,
        out_sample_rate: *mut f64,
        out_target_device_id: *mut u32,
    ) -> i32;
    fn enoia_audio_stop_session();
    fn enoia_free_cstr(ptr: *mut c_char);
    fn enoia_open_audio_capture_settings();
}

fn take_cstr(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { enoia_free_cstr(ptr) };
    s
}

pub fn list_output_devices() -> Vec<DeviceInfo> {
    let json = take_cstr(unsafe { enoia_audio_list_devices_json() });
    match serde_json::from_str::<Vec<DeviceInfo>>(&json) {
        Ok(devs) => devs,
        Err(e) => {
            eprintln!("Failed to parse CoreAudio devices JSON: {e}; raw={json}");
            Vec::new()
        }
    }
}

pub fn get_default_output_uid() -> String {
    take_cstr(unsafe { enoia_audio_get_default_output_uid() })
}

pub fn set_default_output_uid(uid: &str) -> Result<(), i32> {
    let c = CString::new(uid).map_err(|_| -50)?;
    let rc = unsafe { enoia_audio_set_default_output_uid(c.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(rc)
    }
}

pub fn set_device_volume(uid: &str, volume: f32) -> Result<(), i32> {
    let c = CString::new(uid).map_err(|_| -50)?;
    let rc = unsafe { enoia_audio_set_device_volume(c.as_ptr(), volume) };
    if rc == 0 {
        Ok(())
    } else {
        Err(rc)
    }
}

pub fn set_device_mute(uid: &str, muted: bool) -> Result<(), i32> {
    let c = CString::new(uid).map_err(|_| -50)?;
    let rc = unsafe { enoia_audio_set_device_mute(c.as_ptr(), muted) };
    if rc == 0 {
        Ok(())
    } else {
        Err(rc)
    }
}

pub fn any_other_process_active() -> bool {
    unsafe { enoia_audio_any_other_process_active() }
}

pub fn register_global_listeners() {
    unsafe { enoia_audio_register_global_listeners() };
}

pub fn start_tap_session(target_uid: &str, dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32> {
    let c = CString::new(target_uid).map_err(|_| -50)?;
    let mut sr = 48000.0_f64;
    let mut dev_id = 0_u32;
    let ptr = Arc::as_ptr(dsp) as *mut libc::c_void;
    let rc = unsafe { enoia_audio_start_session(c.as_ptr(), ptr, &mut sr, &mut dev_id) };
    if rc == 0 {
        Ok((sr, dev_id))
    } else {
        Err(rc)
    }
}

pub fn stop_tap_session() {
    unsafe { enoia_audio_stop_session() };
}

pub fn open_audio_capture_settings() {
    unsafe { enoia_open_audio_capture_settings() };
}

#[no_mangle]
pub extern "C" fn enoia_rust_push_tap_audio(
    dsp_ctx: *mut libc::c_void,
    in_l: *const f32,
    in_r: *const f32,
    in_stride: usize,
    frames: usize,
    tap_sr: f64,
) {
    if dsp_ctx.is_null() || in_l.is_null() || in_r.is_null() {
        return;
    }
    let dsp = unsafe { &*(dsp_ctx as *const DspEngine) };
    unsafe {
        dsp.push_tap_input(in_l, in_r, in_stride, frames, tap_sr);
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_render_output_audio(
    dsp_ctx: *mut libc::c_void,
    out_l: *mut f32,
    out_r: *mut f32,
    frames: usize,
    out_sr: f64,
) {
    if dsp_ctx.is_null() || out_l.is_null() || out_r.is_null() {
        return;
    }
    let dsp = unsafe { &*(dsp_ctx as *const DspEngine) };
    unsafe {
        dsp.render_output_planar(out_l, out_r, frames, out_sr);
    }
}
