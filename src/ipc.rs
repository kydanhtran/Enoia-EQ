use crate::audio::supervisor::{
    AudioBackend, ConnectionSupervisor, CoreAudioBackend, SupervisorMsg, UiNotifier,
};
use crate::audio::{
    list_output_devices, open_audio_capture_settings, register_global_listeners, set_device_mute,
    set_device_volume,
};
use crate::dsp::fft::{ParkingAnalyzer, QUIET_PEAK_DB};
use crate::dsp::{spatial, spectrum_bin_frequencies, voice, DspEngine};
use crate::models::{
    default_expert_bands, limited_bands, AdvancedGains, AppState, BandwidthUnit, BasicGains, ConnectionStatus,
    DeviceInfo, DevicePolicy, EqMode, ParametricBand, Preset, SelectedPresets, TelemetrySnapshot,
};
use crate::storage::{apply_preset_to_working, save_state};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

static INDEX_HTML: &[u8] = include_bytes!("../assets/index.html");
static TOKENS_CSS: &[u8] = include_bytes!("../assets/tokens.css");
static PARTS_CSS: &[u8] = include_bytes!("../assets/parts.css");
static STYLES_CSS: &[u8] = include_bytes!("../assets/styles.css");
static APP_JS: &[u8] = include_bytes!("../assets/app.js");
static GEIST_WOFF2: &[u8] = include_bytes!("../assets/fonts/Geist.woff2");

extern "C" {
    fn enoia_ui_run(app_title_utf8: *const c_char);
    fn enoia_ui_eval_js(js_utf8: *const c_char);
    fn enoia_ui_set_window_size(width: f64, height: f64, min_width: f64, min_height: f64);
    fn enoia_ui_update_tray(tray_json_utf8: *const c_char);
    fn enoia_ui_set_theme(theme: i32);
    fn enoia_ui_set_always_on_top(on: bool);
    fn enoia_ui_set_popover_mode(on: bool);
    fn enoia_ui_hide_popover();
    fn enoia_login_item_refresh();
    fn enoia_login_item_set(enabled: bool);
}

static RUNTIME: OnceLock<Arc<AppRuntime>> = OnceLock::new();

pub struct AppRuntime {
    pub state: Arc<RwLock<AppState>>,
    pub dsp: Arc<DspEngine>,
    pub sup_tx: Sender<SupervisorMsg>,
    pub last_status: RwLock<ConnectionStatus>,
    pub last_devices: RwLock<Vec<DeviceInfo>>,
    pub ui_ready: RwLock<bool>,
    pub window_visible: AtomicBool,
    /// Mode the window was last sized for (None until the first snapshot).
    sized_mode: Mutex<Option<EqMode>>,
    persist_tx: Sender<()>,
}

struct RuntimeUiNotifier;

impl UiNotifier for RuntimeUiNotifier {
    fn on_status_and_devices(
        &self,
        status: &ConnectionStatus,
        devices: &[DeviceInfo],
        state_changed: bool,
    ) {
        let Some(rt) = RUNTIME.get() else {
            return;
        };
        *rt.last_status.write() = status.clone();
        *rt.last_devices.write() = devices.to_vec();
        rt.push_tray_update();
        if *rt.ui_ready.read() {
            if state_changed {
                rt.push_full_snapshot_to_ui();
            } else {
                rt.push_connection_snapshot_to_ui();
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum IpcCmd {
    Init,
    SetEnabled { enabled: bool },
    SetMode { mode: EqMode },
    SetTwoColumns { enabled: bool },
    SetPeakLimiter { enabled: bool },
    SetAutoGain { enabled: bool },
    SetBefore { enabled: bool },
    SetSpatial { enabled: bool, space: String, amount: f64 },
    SetClearVoice { level: String },
    SetNightMode { level: String },
    SetPreamp { db: f64 },
    SetBalance { balance: f64 },
    SetSpectrumEnabled { enabled: bool },
    SetSpectrumDiff { enabled: bool },
    SetBandwidthUnit { unit: BandwidthUnit },
    SetTheme { theme: String },
    SetAlwaysOnTop { enabled: bool },
    SetPopoverMode { enabled: bool },
    HidePopover,
    GetLoginItem,
    SetOpenAtLogin { enabled: bool },
    SetBasicGains { basic: BasicGains },
    SetAdvancedGains { advanced: AdvancedGains },
    SetExpert {
        global: f64,
        bands: Vec<ParametricBand>,
    },
    /// Undo and redo: the values of all three modes and the presets they came from, as the page recorded them.
    #[serde(rename_all = "camelCase")]
    RestoreEq {
        mode: EqMode,
        basic: BasicGains,
        advanced: AdvancedGains,
        expert_global: f64,
        expert_bands: Vec<ParametricBand>,
        selected_preset_ids: SelectedPresets,
    },
    SelectPreset { id: String },
    SaveNewPreset { name: String },
    RenameSelectedPreset { name: String },
    UpdateSelectedPreset,
    DeletePreset { id: String },
    ImportPresetsJson { json: String },
    SelectDevice { uid: String },
    SetDeviceVolume { uid: String, volume: f32 },
    SetDeviceMute { uid: String, muted: bool },
    UpdateDevicePolicy {
        uid: String,
        #[serde(rename = "autoSelect")]
        auto_select: bool,
        #[serde(rename = "linkedPresetId")]
        linked_preset_id: Option<String>,
        #[serde(rename = "digitalGain")]
        digital_gain: f32,
    },
    Reconnect,
    OpenAudioCaptureSettings,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiSnapshot<'a> {
    state: &'a AppState,
    devices: &'a [DeviceInfo],
    connection: &'a ConnectionStatus,
    sample_rate: f64,
    spectrum_freqs: Vec<f64>,
}

impl AppRuntime {
    pub fn start(initial_state: AppState) {
        let state = Arc::new(RwLock::new(initial_state));
        let dsp = Arc::new(DspEngine::new());
        let (sup_tx, sup_rx) = unbounded::<SupervisorMsg>();
        let (persist_tx, persist_rx) = unbounded::<()>();
        let initial_devices = list_output_devices();

        let rt = Arc::new(AppRuntime {
            state: Arc::clone(&state),
            dsp: Arc::clone(&dsp),
            sup_tx: sup_tx.clone(),
            last_status: RwLock::new(ConnectionStatus::default()),
            last_devices: RwLock::new(initial_devices),
            ui_ready: RwLock::new(false),
            window_visible: AtomicBool::new(true),
            sized_mode: Mutex::new(None),
            persist_tx,
        });
        let _ = RUNTIME.set(Arc::clone(&rt));
        rt.sync_spectrum_flag();

        register_global_listeners();

        let backend: Arc<dyn AudioBackend> = Arc::new(CoreAudioBackend);
        let notifier: Arc<dyn UiNotifier> = Arc::new(RuntimeUiNotifier);
        let _sup_handle = ConnectionSupervisor::spawn(
            Arc::clone(&state),
            Arc::clone(&dsp),
            sup_rx,
            sup_tx,
            backend,
            notifier,
        );

        rt.spawn_telemetry_thread();
        rt.spawn_persist_thread(persist_rx);

        let title = CString::new("Enoia EQ").unwrap();
        unsafe { enoia_ui_run(title.as_ptr()) };
    }

    fn current_sample_rate(&self) -> f64 {
        match &*self.last_status.read() {
            ConnectionStatus::Connected { sample_rate, .. } => *sample_rate,
            _ => self
                .last_devices
                .read()
                .iter()
                .find(|d| d.is_default)
                .map(|d| d.sample_rate)
                .unwrap_or(48000.0),
        }
    }

    fn sync_spectrum_flag(&self) {
        let visible = self.window_visible.load(Ordering::Relaxed);
        let st = self.state.read();
        let active = visible && st.enabled && st.spectrum_enabled;
        self.dsp.set_spectrum_active(active);
    }

    fn apply_window_size(&self, mode: EqMode, wide: bool) {
        let (w, h, min_w, min_h) = window_spec(mode, wide);
        unsafe { enoia_ui_set_window_size(w, h, min_w, min_h) };
    }

    /// Sizes the window for the current mode unless it already is. Called from `push_full_snapshot_to_ui` only,
    /// so every path that can change the mode (UI, tray, device-linked preset, import) resizes the window.
    /// The mode is read while `sized_mode` is held, so two simultaneous snapshots cannot leave the window sized for
    /// a stale mode; the shim call only queues work on the main thread. Callers must hold no `state` guard.
    fn sync_window_size_for_mode(&self) {
        let mut sized = self.sized_mode.lock();
        let mode = self.state.read().active_mode;
        if *sized == Some(mode) {
            return;
        }
        *sized = Some(mode);
        self.apply_window_size(mode, mode == EqMode::Expert);
    }

    /// Saves settings and refreshes the tray once the edits have been quiet for 300 ms (slider drags).
    fn spawn_persist_thread(&self, rx: Receiver<()>) {
        let rt = Arc::clone(RUNTIME.get().unwrap());
        std::thread::Builder::new()
            .name("enoia-persist".to_string())
            .spawn(move || {
                while rx.recv().is_ok() {
                    while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
                    {
                        // Held across the save so an older copy can never replace a newer one.
                        let st = rt.state.read();
                        let _ = save_state(&st);
                    }
                    rt.push_tray_update();
                }
            })
            .expect("spawn persist thread");
    }

    fn spawn_telemetry_thread(&self) {
        let rt = Arc::clone(RUNTIME.get().unwrap());
        std::thread::Builder::new()
            .name("enoia-telemetry".to_string())
            .spawn(move || {
                let mut analyzer = ParkingAnalyzer::new();
                let mut last_tick = Instant::now();
                let mut last_cb = 0u64;
                let mut wait = 500;
                let mut quiet_sent = false;
                loop {
                    // 25 fps while the spectrum is being sent, 10 for the peaks alone, slow polling otherwise
                    std::thread::sleep(Duration::from_millis(wait));
                    wait = 500;
                    if !*rt.ui_ready.read() || !rt.window_visible.load(Ordering::Relaxed) {
                        analyzer.wake();
                        continue;
                    }
                    let (enabled, spectrum) = {
                        let st = rt.state.read();
                        (st.enabled, st.spectrum_enabled)
                    };
                    if !enabled {
                        analyzer.wake();
                        continue;
                    }
                    // The short tick stays in silence: it is what notices the sound coming back.
                    wait = if spectrum { 40 } else { 100 };
                    let sr = rt.current_sample_rate();
                    let (mut in_db, mut out_db, mut gr_db) = rt.dsp.peak_telemetry();
                    // Nothing visible (silence, curves on the floor): one last frame, then no FFT, no JSON, no message.
                    let bins = if spectrum {
                        analyzer.tick(&rt.dsp.pre_ring, &rt.dsp.post_ring, sr, in_db, out_db)
                    } else {
                        analyzer.wake();
                        let quiet = in_db <= QUIET_PEAK_DB && out_db <= QUIET_PEAK_DB;
                        let send = !(quiet && quiet_sent);
                        quiet_sent = quiet;
                        send.then(Default::default)
                    };
                    let Some((pre_bins, post_bins)) = bins else {
                        continue;
                    };
                    if analyzer.is_parked() {
                        // The last frame: peaks at the floor, no reduction left on the meter.
                        (in_db, out_db, gr_db) = (-96.0, -96.0, 0.0);
                    }
                    let now = Instant::now();
                    let cb = rt.dsp.io_callback_count();
                    let dt = now.saturating_duration_since(last_tick).as_secs_f64().max(0.01);
                    let cb_hz = cb.saturating_sub(last_cb) as f64 / dt;
                    last_cb = cb;
                    last_tick = now;

                    let snap = TelemetrySnapshot {
                        pre_bins,
                        post_bins,
                        input_peak_db: in_db,
                        output_peak_db: out_db,
                        limiter_reduction_db: gr_db,
                        callback_hz: cb_hz,
                        sample_rate: sr,
                    };
                    if let Ok(json) = serde_json::to_string(&snap) {
                        eval_js(&format!("window.__enoiaOnTelemetry && window.__enoiaOnTelemetry({json});"));
                    }
                }
            })
            .expect("spawn telemetry thread");
    }

    fn push_full_snapshot_to_ui(&self) {
        self.sync_window_size_for_mode();
        let st = self.state.read().clone();
        let devs = self.last_devices.read().clone();
        let conn = self.last_status.read().clone();
        let sr = self.current_sample_rate();
        let snap = UiSnapshot {
            state: &st,
            devices: &devs,
            connection: &conn,
            sample_rate: sr,
            spectrum_freqs: spectrum_bin_frequencies(),
        };
        if let Ok(json) = serde_json::to_string(&snap) {
            eval_js(&format!("window.__enoiaOnState && window.__enoiaOnState({json});"));
        }
    }

    fn push_connection_snapshot_to_ui(&self) {
        let devs = self.last_devices.read().clone();
        let conn = self.last_status.read().clone();
        let payload = serde_json::json!({
            "devices": devs,
            "connection": conn,
        });
        eval_js(&format!(
            "window.__enoiaOnConnection && window.__enoiaOnConnection({});",
            payload
        ));
    }

    fn push_tray_update(&self) {
        let st = self.state.read();
        // Same lock order as current_sample_rate: status before devices
        let conn = self.last_status.read();
        let devs = self.last_devices.read();

        let status_line = match &*conn {
            ConnectionStatus::Connected {
                device_name,
                sample_rate,
                ..
            } => format!("● Active: {} ({:.1} kHz)", device_name, sample_rate / 1000.0),
            ConnectionStatus::Reconnecting {
                target_name,
                attempt,
                ..
            } => format!("◌ Reconnecting to {} (attempt {})", target_name, attempt),
            ConnectionStatus::Bypassed => "○ Equalizer is off".to_string(),
            ConnectionStatus::PermissionRequired { .. } => "⚠ Needs System Audio Recording permission".to_string(),
            ConnectionStatus::NoOutputDevice => "○ No output device found".to_string(),
            ConnectionStatus::Error { detail } => format!("⚠ Error: {detail}"),
        };

        let dev_items: Vec<_> = devs
            .iter()
            .filter(|d| d.is_alive)
            .map(|d| {
                serde_json::json!({
                    "uid": d.uid,
                    "name": d.name,
                    "isDefault": d.is_default,
                })
            })
            .collect();

        let selected_id = match st.active_mode {
            EqMode::Basic => st.selected_preset_ids.basic.as_deref(),
            EqMode::Advanced => st.selected_preset_ids.advanced.as_deref(),
            EqMode::Expert => st.selected_preset_ids.expert.as_deref(),
        };
        let preset_items: Vec<_> = st
            .presets
            .iter()
            .filter(|p| p.mode == st.active_mode)
            .take(15)
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "name": p.name,
                    "selected": selected_id == Some(p.id.as_str()),
                })
            })
            .collect();

        let tray_json = serde_json::json!({
            "statusLine": status_line,
            "enabled": st.enabled,
            "devices": dev_items,
            "presets": preset_items,
            "effects": tray_effects(&st),
        });
        if let Ok(c) = CString::new(tray_json.to_string()) {
            unsafe { enoia_ui_update_tray(c.as_ptr()) };
        }
    }

    fn notify_toast(&self, message: &str, kind: &str) {
        let payload = serde_json::json!({ "message": message, "kind": kind });
        eval_js(&format!(
            "window.__enoiaOnToast && window.__enoiaOnToast({});",
            payload
        ));
    }

    fn handle_ipc(&self, raw_json: &str) {
        let Ok(cmd) = serde_json::from_str::<IpcCmd>(raw_json) else {
            eprintln!("Unknown IPC payload: {raw_json}");
            return;
        };

        let mut push_full = false;
        let mut notify_dsp = false;
        let mut save = false;

        match cmd {
            IpcCmd::Init => {
                *self.ui_ready.write() = true;
                *self.last_devices.write() = list_output_devices();
                self.push_full_snapshot_to_ui();
                self.push_tray_update();
                return;
            }
            IpcCmd::SetEnabled { enabled } => {
                self.state.write().enabled = enabled;
                save = true;
                notify_dsp = true;
                push_full = true;
            }
            IpcCmd::SetMode { mode } => {
                self.state.write().active_mode = mode;
                save = true;
                notify_dsp = true;
                push_full = true;
            }
            IpcCmd::SetTwoColumns { enabled } => {
                // As in `sync_window_size_for_mode`: the mode is read and the size queued while `sized_mode` is held.
                let _sized = self.sized_mode.lock();
                let mode = self.state.read().active_mode;
                self.apply_window_size(mode, enabled);
                return;
            }
            IpcCmd::SetPeakLimiter { enabled } => {
                self.state.write().peak_limiter = enabled;
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetBefore { enabled } => {
                self.state.write().eq_before = enabled;
                notify_dsp = true;
            }
            IpcCmd::SetAutoGain { enabled } => {
                self.state.write().auto_gain_compensate = enabled;
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetSpatial { enabled, space, amount } => {
                {
                    let (space, amount) = spatial::normalise(&space, amount);
                    let mut st = self.state.write();
                    st.spatial_enabled = enabled;
                    st.spatial_space = space.to_string();
                    st.spatial_amount = amount;
                }
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetClearVoice { level } => {
                self.state.write().clear_voice = voice::normalise(&level).to_string();
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetNightMode { level } => {
                self.state.write().night_mode = voice::normalise(&level).to_string();
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetPreamp { db } => {
                self.state.write().master_preamp_db = db.clamp(-24.0, 24.0);
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetBalance { balance } => {
                self.state.write().balance = balance.clamp(-1.0, 1.0);
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetSpectrumEnabled { enabled } => {
                self.state.write().spectrum_enabled = enabled;
                self.sync_spectrum_flag();
                save = true;
            }
            IpcCmd::SetSpectrumDiff { enabled } => {
                self.state.write().spectrum_diff = enabled;
                save = true;
            }
            IpcCmd::SetBandwidthUnit { unit } => {
                self.state.write().bandwidth_unit = unit;
                save = true;
                push_full = true;
            }
            IpcCmd::SetTheme { theme } => {
                if !THEMES.contains(&theme.as_str()) {
                    return;
                }
                let code = theme_code(&theme) as i32;
                self.state.write().theme = theme;
                unsafe { enoia_ui_set_theme(code) };
                save = true;
            }
            IpcCmd::SetAlwaysOnTop { enabled } => {
                self.state.write().always_on_top = enabled;
                unsafe { enoia_ui_set_always_on_top(enabled) };
                save = true;
            }
            IpcCmd::SetPopoverMode { enabled } => {
                self.state.write().popover_mode = enabled;
                unsafe { enoia_ui_set_popover_mode(enabled) };
                save = true;
            }
            IpcCmd::HidePopover => {
                unsafe { enoia_ui_hide_popover() };
                return;
            }
            // Not stored: macOS is the source of truth. The answer comes back through enoia_rust_on_login_item.
            IpcCmd::GetLoginItem => {
                unsafe { enoia_login_item_refresh() };
                return;
            }
            IpcCmd::SetOpenAtLogin { enabled } => {
                unsafe { enoia_login_item_set(enabled) };
                return;
            }
            IpcCmd::SetBasicGains { basic } => {
                let mut st = self.state.write();
                st.working_basic = basic.limited(24.0);
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetAdvancedGains { advanced } => {
                let mut st = self.state.write();
                st.working_advanced = advanced.limited(24.0);
                save = true;
                notify_dsp = true;
            }
            IpcCmd::SetExpert { global, bands } => {
                let mut st = self.state.write();
                st.working_expert_global = global.clamp(-24.0, 24.0);
                st.working_expert_bands = limited_bands(bands);
                save = true;
                notify_dsp = true;
            }
            IpcCmd::RestoreEq { mode, basic, advanced, expert_global, expert_bands, selected_preset_ids } => {
                {
                    let mut st = self.state.write();
                    st.active_mode = mode;
                    st.working_basic = basic.limited(24.0);
                    st.working_advanced = advanced.limited(24.0);
                    st.working_expert_global = expert_global.clamp(-24.0, 24.0);
                    st.working_expert_bands = limited_bands(expert_bands);
                    st.selected_preset_ids = selected_preset_ids;
                    forget_missing_presets(&mut st); // one of them may have been deleted since
                }
                save = true;
                notify_dsp = true;
                push_full = true;
            }
            IpcCmd::SelectPreset { id } => {
                let ok = {
                    let mut st = self.state.write();
                    apply_preset_to_working(&mut st, &id)
                };
                if ok {
                    save = true;
                    notify_dsp = true;
                    push_full = true;
                }
            }
            IpcCmd::SaveNewPreset { name } => {
                let clean = name.trim();
                if clean.is_empty() {
                    return;
                }
                let id = format!(
                    "user-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                );
                {
                    let mut st = self.state.write();
                    let preset = Preset {
                        id: id.clone(),
                        name: clean.to_string(),
                        mode: st.active_mode,
                        is_factory: false,
                        basic: st.working_basic,
                        advanced: st.working_advanced,
                        expert_global: st.working_expert_global,
                        expert_bands: st.working_expert_bands.clone(),
                    };
                    st.presets.push(preset);
                    match st.active_mode {
                        EqMode::Basic => st.selected_preset_ids.basic = Some(id),
                        EqMode::Advanced => st.selected_preset_ids.advanced = Some(id),
                        EqMode::Expert => st.selected_preset_ids.expert = Some(id),
                    }
                }
                save = true;
                push_full = true;
                self.notify_toast(&format!("Saved preset \"{clean}\""), "ok");
            }
            IpcCmd::RenameSelectedPreset { name } => {
                let clean = name.trim();
                if clean.is_empty() {
                    return;
                }
                let mut renamed: Option<String> = None;
                {
                    let mut st = self.state.write();
                    let sel_id = match st.active_mode {
                        EqMode::Basic => st.selected_preset_ids.basic.clone(),
                        EqMode::Advanced => st.selected_preset_ids.advanced.clone(),
                        EqMode::Expert => st.selected_preset_ids.expert.clone(),
                    };
                    if let Some(pid) = sel_id {
                        if let Some(p) = st.presets.iter_mut().find(|p| p.id == pid && !p.is_factory) {
                            p.name = clean.to_string();
                            renamed = Some(p.name.clone());
                        }
                    }
                }
                if let Some(new_name) = renamed {
                    save = true;
                    push_full = true;
                    self.notify_toast(&format!("Renamed preset to \"{new_name}\""), "ok");
                } else {
                    self.notify_toast("Factory presets can't be renamed. Use Save as new first.", "warn");
                }
            }
            IpcCmd::UpdateSelectedPreset => {
                let mut updated_name: Option<String> = None;
                {
                    let mut st = self.state.write();
                    let sel_id = match st.active_mode {
                        EqMode::Basic => st.selected_preset_ids.basic.clone(),
                        EqMode::Advanced => st.selected_preset_ids.advanced.clone(),
                        EqMode::Expert => st.selected_preset_ids.expert.clone(),
                    };
                    if let Some(pid) = sel_id {
                        let basic = st.working_basic;
                        let adv = st.working_advanced;
                        let exp_g = st.working_expert_global;
                        let exp_b = st.working_expert_bands.clone();
                        if let Some(p) = st.presets.iter_mut().find(|p| p.id == pid && !p.is_factory) {
                            p.basic = basic;
                            p.advanced = adv;
                            p.expert_global = exp_g;
                            p.expert_bands = exp_b;
                            updated_name = Some(p.name.clone());
                        }
                    }
                }
                if let Some(name) = updated_name {
                    save = true;
                    push_full = true;
                    self.notify_toast(&format!("Updated \"{name}\""), "ok");
                } else {
                    self.notify_toast("Factory presets can't be changed. Use Save as new instead.", "warn");
                }
            }
            IpcCmd::DeletePreset { id } => {
                let removed = {
                    let mut st = self.state.write();
                    let before = st.presets.len();
                    st.presets.retain(|p| p.id != id || p.is_factory);
                    forget_missing_presets(&mut st);
                    st.presets.len() < before
                };
                if removed {
                    save = true;
                    push_full = true;
                    self.notify_toast("Preset deleted", "ok");
                }
            }
            IpcCmd::ImportPresetsJson { json } => {
                if let Ok(items) = serde_json::from_str::<Vec<Preset>>(&json) {
                    let added = import_presets(&mut self.state.write(), items);
                    match added.as_slice() {
                        [] => self.notify_toast("No new presets found", "warn"),
                        [(id, name)] => {
                            // A single preset is used at once
                            apply_preset_to_working(&mut self.state.write(), id);
                            notify_dsp = true;
                            self.notify_toast(&format!("Imported \"{name}\""), "ok");
                        }
                        more => self.notify_toast(&format!("Imported {} presets", more.len()), "ok"),
                    }
                    save = true;
                    push_full = true;
                } else {
                    self.notify_toast("That text isn't a valid preset", "warn");
                }
            }
            IpcCmd::SelectDevice { uid } => {
                let _ = self.sup_tx.send(SupervisorMsg::UserSelectDevice { uid });
                return;
            }
            IpcCmd::SetDeviceVolume { uid, volume } => {
                let _ = set_device_volume(&uid, volume);
                *self.last_devices.write() = list_output_devices();
                self.push_connection_snapshot_to_ui();
                return;
            }
            IpcCmd::SetDeviceMute { uid, muted } => {
                let _ = set_device_mute(&uid, muted);
                *self.last_devices.write() = list_output_devices();
                self.push_connection_snapshot_to_ui();
                return;
            }
            IpcCmd::UpdateDevicePolicy {
                uid,
                auto_select,
                linked_preset_id,
                digital_gain,
            } => {
                {
                    let mut st = self.state.write();
                    let name = self
                        .last_devices
                        .read()
                        .iter()
                        .find(|d| d.uid == uid)
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| uid.clone());
                    let effects = st.device_policies.get(&uid).and_then(|p| p.effects.clone());
                    st.device_policies.insert(
                        uid.clone(),
                        DevicePolicy {
                            uid,
                            name,
                            auto_select,
                            linked_preset_id,
                            digital_gain: digital_gain.clamp(0.0, 1.5),
                            effects,
                        },
                    );
                }
                save = true;
                notify_dsp = true;
                push_full = true;
            }
            IpcCmd::Reconnect => {
                let _ = self.sup_tx.send(SupervisorMsg::ReconnectNow);
                self.notify_toast("Reconnecting audio…", "info");
                return;
            }
            IpcCmd::OpenAudioCaptureSettings => {
                open_audio_capture_settings();
                return;
            }
        }

        if save || notify_dsp {
            let _ = self.persist_tx.send(());
        }
        if notify_dsp {
            self.sync_spectrum_flag();
            let _ = self.sup_tx.send(SupervisorMsg::StateUpdated);
        }
        if push_full {
            self.sync_spectrum_flag();
            self.push_full_snapshot_to_ui();
        }
    }

    fn handle_tray_action(&self, action: &str) {
        if action == "toggle_enabled" {
            let next = !self.state.read().enabled;
            self.state.write().enabled = next;
            self.sync_spectrum_flag();
            let _ = save_state(&self.state.read());
            let _ = self.sup_tx.send(SupervisorMsg::StateUpdated);
            self.push_tray_update();
            if *self.ui_ready.read() {
                self.push_full_snapshot_to_ui();
            }
        } else if apply_tray_effect(&mut self.state.write(), action) {
            let _ = save_state(&self.state.read());
            let _ = self.sup_tx.send(SupervisorMsg::StateUpdated);
            self.push_tray_update();
            if *self.ui_ready.read() {
                self.push_full_snapshot_to_ui();
            }
        } else if action == "reconnect" {
            let _ = self.sup_tx.send(SupervisorMsg::ReconnectNow);
        } else if let Some(uid) = action.strip_prefix("select_device:") {
            let _ = self
                .sup_tx
                .send(SupervisorMsg::UserSelectDevice { uid: uid.to_string() });
        } else if let Some(pid) = action.strip_prefix("select_preset:") {
            let ok = {
                let mut st = self.state.write();
                let ok = apply_preset_to_working(&mut st, pid);
                if ok {
                    let _ = save_state(&st);
                }
                ok
            };
            if ok {
                self.sync_spectrum_flag();
                let _ = self.sup_tx.send(SupervisorMsg::StateUpdated);
                self.push_tray_update();
                if *self.ui_ready.read() {
                    self.push_full_snapshot_to_ui();
                }
            }
        }
    }
}

/// The Effects menu of the menu bar icon: titles, check marks and the action each entry sends back.
fn tray_effects(st: &AppState) -> serde_json::Value {
    let levels = |key: &str, now: &str| -> Vec<serde_json::Value> {
        [("off", "Off"), ("low", "Low"), ("high", "High")]
            .iter()
            .map(|(id, t)| {
                serde_json::json!({ "title": t, "action": format!("{key}:{id}"), "checked": voice::normalise(now) == *id })
            })
            .collect()
    };
    serde_json::json!([
        { "title": "Spatial Audio", "action": "spatial:toggle", "checked": st.spatial_enabled },
        { "title": "Clear Voice", "items": levels("clear_voice", &st.clear_voice) },
        { "title": "Night Mode", "items": levels("night_mode", &st.night_mode) },
    ])
}

/// Carries out an action of `tray_effects`; false if it is not one.
fn apply_tray_effect(st: &mut AppState, action: &str) -> bool {
    if action == "spatial:toggle" {
        st.spatial_enabled = !st.spatial_enabled;
    } else if let Some(level) = action.strip_prefix("clear_voice:") {
        st.clear_voice = voice::normalise(level).to_string();
    } else if let Some(level) = action.strip_prefix("night_mode:") {
        st.night_mode = voice::normalise(level).to_string();
    } else {
        return false;
    }
    true
}

/// Adds presets that come from outside the app: values limited to what the controls can show, new ids only.
/// Returns id and name of those added.
fn import_presets(st: &mut AppState, items: Vec<Preset>) -> Vec<(String, String)> {
    let mut added = Vec::new();
    for mut p in items {
        if p.id.is_empty() || st.presets.iter().any(|x| x.id == p.id) {
            continue;
        }
        let name: String = p.name.trim().chars().take(60).collect();
        p.name = if name.is_empty() { "Imported EQ".to_string() } else { name };
        p.is_factory = false;
        p.basic = p.basic.limited(12.0);
        p.advanced = p.advanced.limited(12.0);
        p.expert_global = p.expert_global.clamp(-24.0, 24.0);
        p.expert_bands = limited_bands(p.expert_bands);
        p.expert_bands.truncate(24); // as many as the page lets the user add
        if p.expert_bands.is_empty() {
            p.expert_bands = default_expert_bands();
        }
        added.push((p.id.clone(), p.name.clone()));
        st.presets.push(p);
    }
    added
}

/// Drops references to presets that no longer exist (selected in a mode, linked to a device).
fn forget_missing_presets(st: &mut AppState) {
    let presets = &st.presets;
    let sel = &mut st.selected_preset_ids;
    let linked = st.device_policies.values_mut().map(|p| &mut p.linked_preset_id);
    for id in [&mut sel.basic, &mut sel.advanced, &mut sel.expert].into_iter().chain(linked) {
        if id.as_ref().is_some_and(|i| !presets.iter().any(|p| &p.id == i)) {
            *id = None;
        }
    }
}

/// Window content size and minimum content size, in points.
fn window_spec(mode: EqMode, wide: bool) -> (f64, f64, f64, f64) {
    let (h, min_h) = match (mode, wide) {
        (_, true) => (600.0, 560.0), // the size the design system draws it at
        (EqMode::Basic, false) => (396.0, 396.0),
        (EqMode::Advanced, false) => (488.0, 440.0),
        (EqMode::Expert, false) => (624.0, 560.0),
    };
    (if wide { 960.0 } else { 416.0 }, h, 416.0, min_h)
}

const THEMES: [&str; 3] = ["light", "dark", "auto"];

/// Index into THEMES. Unknown values count as light, as in the page.
fn theme_code(theme: &str) -> usize {
    THEMES.iter().position(|t| *t == theme).unwrap_or(0)
}

/// Name the page uses for an SMAppServiceStatus (-1: not running from an .app).
fn login_status_name(status: i32) -> &'static str {
    match status {
        1 => "on",
        0 | 3 => "off",
        2 => "approval",
        _ => "unavailable",
    }
}

fn login_item_payload(status: i32, external: bool, error: Option<&str>) -> serde_json::Value {
    serde_json::json!({ "status": login_status_name(status), "external": external, "error": error })
}

/// index.html with the stored theme written into it. The shim keeps the pointer, so the bytes must be 'static.
fn index_page(theme: &str) -> &'static [u8] {
    static PAGES: OnceLock<[String; 3]> = OnceLock::new();
    let pages = PAGES.get_or_init(|| {
        let src = std::str::from_utf8(INDEX_HTML).expect("index.html is UTF-8");
        THEMES.map(|t| src.replacen(r#"data-pref="light""#, &format!(r#"data-pref="{t}""#), 1))
    });
    pages[theme_code(theme)].as_bytes()
}

/// Same layout as `EnoiaUiPrefs` in macos/shim.h; the fields are read on the C side.
#[repr(C)]
#[allow(dead_code)]
pub struct EnoiaUiPrefs {
    popover: bool,
    always_on_top: bool,
    theme: i32,
}

fn ui_prefs_of(st: &AppState) -> EnoiaUiPrefs {
    EnoiaUiPrefs {
        popover: st.popover_mode,
        always_on_top: st.always_on_top,
        theme: theme_code(&st.theme) as i32,
    }
}

fn eval_js(js: &str) {
    if let Ok(c) = CString::new(js) {
        unsafe { enoia_ui_eval_js(c.as_ptr()) };
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_login_item(status: i32, external: bool, error_utf8: *const c_char) {
    let error = if error_utf8.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(error_utf8) }.to_string_lossy().into_owned())
    };
    let payload = login_item_payload(status, external, error.as_deref());
    eval_js(&format!(
        "window.__enoiaOnLoginItem && window.__enoiaOnLoginItem({});",
        payload
    ));
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_hal_event(kind: u32, device_id: u32) {
    if let Some(rt) = RUNTIME.get() {
        let _ = rt
            .sup_tx
            .send(SupervisorMsg::HalEvent { kind, device_id });
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_ipc_message(json_utf8: *const c_char) {
    if json_utf8.is_null() {
        return;
    }
    let s = unsafe { CStr::from_ptr(json_utf8) }.to_string_lossy();
    if let Some(rt) = RUNTIME.get() {
        rt.handle_ipc(&s);
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_tray_action(action_utf8: *const c_char) {
    if action_utf8.is_null() {
        return;
    }
    let s = unsafe { CStr::from_ptr(action_utf8) }.to_string_lossy();
    if let Some(rt) = RUNTIME.get() {
        rt.handle_tray_action(&s);
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_window_visibility(visible: bool) {
    if let Some(rt) = RUNTIME.get() {
        rt.window_visible.store(visible, Ordering::Relaxed);
        rt.sync_spectrum_flag();
    }
}

#[no_mangle]
pub extern "C" fn enoia_rust_on_app_will_terminate() {
    if let Some(rt) = RUNTIME.get() {
        let _ = save_state(&rt.state.read());
        let _ = rt.sup_tx.send(SupervisorMsg::Shutdown);
    }
}

/// Start-up settings for the shim. Writes nothing when `out` is null or the runtime is not up yet.
#[no_mangle]
pub extern "C" fn enoia_rust_get_ui_prefs(out: *mut EnoiaUiPrefs) {
    if out.is_null() {
        return;
    }
    let Some(rt) = RUNTIME.get() else {
        return;
    };
    let prefs = ui_prefs_of(&rt.state.read());
    unsafe { *out = prefs };
}

#[no_mangle]
pub extern "C" fn enoia_rust_get_asset(
    path_utf8: *const c_char,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
    out_mime: *mut *const c_char,
) -> bool {
    if path_utf8.is_null() || out_ptr.is_null() || out_len.is_null() || out_mime.is_null() {
        return false;
    }
    let path = unsafe { CStr::from_ptr(path_utf8) }.to_string_lossy();
    let (bytes, mime): (&[u8], &'static [u8]) = match path.as_ref() {
        "index.html" | "" => {
            let theme = RUNTIME
                .get()
                .map(|rt| rt.state.read().theme.clone())
                .unwrap_or_else(|| "light".to_string());
            (index_page(&theme), b"text/html; charset=utf-8\0")
        }
        "tokens.css" => (TOKENS_CSS, b"text/css; charset=utf-8\0"),
        "parts.css" => (PARTS_CSS, b"text/css; charset=utf-8\0"),
        "styles.css" => (STYLES_CSS, b"text/css; charset=utf-8\0"),
        "app.js" => (APP_JS, b"application/javascript; charset=utf-8\0"),
        "fonts/Geist.woff2" => (GEIST_WOFF2, b"font/woff2\0"),
        _ => return false,
    };
    unsafe {
        *out_ptr = bytes.as_ptr();
        *out_len = bytes.len();
        *out_mime = mime.as_ptr() as *const c_char;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: serde_json::Value) -> IpcCmd {
        serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{v} does not parse: {e}"))
    }

    fn band() -> serde_json::Value {
        json!({"id": "band-1", "frequency": 1000.0, "gain": 1.5, "bandwidthOct": 1.0, "filterType": "peaking", "bypass": false})
    }

    #[test]
    fn existing_commands_still_parse_with_their_payloads() {
        let bands: Vec<_> = (0..10).map(|_| 0.0).collect();
        let cases = vec![
            json!({"cmd": "init"}),
            json!({"cmd": "restoreEq", "mode": "expert", "basic": {"bass": 1.0, "mid": 0.0, "treble": 0.0},
                   "advanced": {"global": 0.0, "bands": bands}, "expertGlobal": -3.0, "expertBands": [band()],
                   "selectedPresetIds": {"basic": null, "advanced": "x", "expert": null}}),
            json!({"cmd": "setEnabled", "enabled": true}),
            json!({"cmd": "setMode", "mode": "expert"}),
            json!({"cmd": "setTwoColumns", "enabled": true}),
            json!({"cmd": "setPeakLimiter", "enabled": false}),
            json!({"cmd": "setAutoGain", "enabled": true}),
            json!({"cmd": "setBefore", "enabled": true}),
            json!({"cmd": "setPreamp", "db": -3.5}),
            json!({"cmd": "setBalance", "balance": 0.25}),
            json!({"cmd": "setSpectrumEnabled", "enabled": true}),
            json!({"cmd": "setSpectrumDiff", "enabled": true}),
            json!({"cmd": "setBandwidthUnit", "unit": "q"}),
            json!({"cmd": "setTheme", "theme": "dark"}),
            json!({"cmd": "setBasicGains", "basic": {"bass": 1.0, "mid": 0.0, "treble": -1.0}}),
            json!({"cmd": "setAdvancedGains", "advanced": {"global": 0.0, "bands": bands}}),
            json!({"cmd": "setExpert", "global": 0.0, "bands": [band()]}),
            json!({"cmd": "selectPreset", "id": "factory-flat"}),
            json!({"cmd": "saveNewPreset", "name": "Name"}),
            json!({"cmd": "renameSelectedPreset", "name": "Name"}),
            json!({"cmd": "updateSelectedPreset"}),
            json!({"cmd": "deletePreset", "id": "x"}),
            json!({"cmd": "importPresetsJson", "json": "[]"}),
            json!({"cmd": "selectDevice", "uid": "u"}),
            json!({"cmd": "setDeviceVolume", "uid": "u", "volume": 0.5}),
            json!({"cmd": "setDeviceMute", "uid": "u", "muted": true}),
            json!({"cmd": "updateDevicePolicy", "uid": "u", "autoSelect": true, "linkedPresetId": null, "digitalGain": 1.0}),
            json!({"cmd": "setClearVoice", "level": "low"}),
            json!({"cmd": "setNightMode", "level": "high"}),
            json!({"cmd": "reconnect"}),
            json!({"cmd": "openAudioCaptureSettings"}),
        ];
        for c in cases {
            parse(c);
        }
    }

    #[test]
    fn every_effect_in_the_tray_menu_does_something_and_shows_it() {
        let mut st = AppState::default();
        assert!(!apply_tray_effect(&mut st, "reconnect"));
        let entries = |st: &AppState| -> Vec<(String, bool)> {
            let v = tray_effects(st);
            v.as_array()
                .unwrap()
                .iter()
                .flat_map(|e| e["items"].as_array().cloned().unwrap_or_else(|| vec![e.clone()]))
                .map(|e| (e["action"].as_str().unwrap().to_string(), e["checked"].as_bool().unwrap()))
                .collect()
        };
        for (action, _) in entries(&st) {
            assert!(apply_tray_effect(&mut st, &action), "{action}");
            assert!(entries(&st).contains(&(action.clone(), true)), "{action} is not checked");
        }
        assert!(st.spatial_enabled && st.clear_voice == "high" && st.night_mode == "high");
    }

    #[test]
    fn set_spatial_parses_and_is_limited() {
        match parse(json!({"cmd": "setSpatial", "enabled": true, "space": "concertHall", "amount": 500})) {
            IpcCmd::SetSpatial { enabled, space, amount } => {
                assert!(enabled);
                assert_eq!(spatial::normalise(&space, amount), ("concertHall", 100.0));
            }
            _ => panic!("wrong command"),
        }
        assert_eq!(spatial::normalise("nowhere", -3.0), ("studio", 0.0));
        assert_eq!(spatial::normalise("cathedral", f64::NAN), ("cathedral", 50.0));
        for (i, id) in spatial::SPACES.iter().enumerate() {
            assert_eq!(spatial::space_index(id), i);
        }
    }

    #[test]
    fn set_theme_accepts_auto_and_other_strings_parse() {
        for t in ["light", "dark", "auto", "sepia"] {
            match parse(json!({"cmd": "setTheme", "theme": t})) {
                IpcCmd::SetTheme { theme } => assert_eq!(theme, t),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn login_commands_parse() {
        assert!(matches!(parse(json!({"cmd": "getLoginItem"})), IpcCmd::GetLoginItem));
        match parse(json!({"cmd": "setOpenAtLogin", "enabled": true})) {
            IpcCmd::SetOpenAtLogin { enabled } => assert!(enabled),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn login_status_names() {
        assert_eq!(login_status_name(-1), "unavailable");
        assert_eq!(login_status_name(0), "off");
        assert_eq!(login_status_name(1), "on");
        assert_eq!(login_status_name(2), "approval");
        assert_eq!(login_status_name(3), "off");
        assert_eq!(login_status_name(9), "unavailable");
    }

    #[test]
    fn login_payload_shape() {
        assert_eq!(
            login_item_payload(1, true, None),
            json!({"status": "on", "external": true, "error": null})
        );
        assert_eq!(
            login_item_payload(0, false, Some("error \"x\"")),
            json!({"status": "off", "external": false, "error": "error \"x\""})
        );
    }

    #[test]
    fn popover_commands_parse() {
        match parse(json!({"cmd": "setPopoverMode", "enabled": true})) {
            IpcCmd::SetPopoverMode { enabled } => assert!(enabled),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse(json!({"cmd": "hidePopover"})), IpcCmd::HidePopover));
    }

    #[test]
    fn set_always_on_top_parses() {
        match parse(json!({"cmd": "setAlwaysOnTop", "enabled": true})) {
            IpcCmd::SetAlwaysOnTop { enabled } => assert!(enabled),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn index_html_has_exactly_one_pref_marker() {
        let src = std::str::from_utf8(INDEX_HTML).unwrap();
        assert_eq!(src.matches(r#"data-pref="light""#).count(), 1);
        assert_eq!(src.matches("data-pref=").count(), 1);
    }

    #[test]
    fn index_page_has_three_variants_and_unknown_is_light() {
        let src = std::str::from_utf8(INDEX_HTML).unwrap();
        for t in THEMES {
            let page = std::str::from_utf8(index_page(t)).unwrap();
            assert_eq!(page.matches(&format!(r#"data-pref="{t}""#)).count(), 1, "{t}");
            assert_eq!(page.matches("data-pref=").count(), 1, "{t}");
            assert_eq!(page.len() + r#"data-pref="light""#.len(), src.len() + format!(r#"data-pref="{t}""#).len());
            // Nothing else changes.
            assert_eq!(page.replacen(&format!(r#"data-pref="{t}""#), r#"data-pref="light""#, 1), src);
        }
        assert_eq!(index_page("sepia"), index_page("light"));
        assert_eq!(index_page(""), index_page("light"));
        assert_ne!(index_page("dark"), index_page("auto"));
        // Repeated calls give the same static bytes.
        assert_eq!(index_page("dark").as_ptr(), index_page("dark").as_ptr());
    }

    #[test]
    fn theme_code_maps_known_values_and_unknown_is_light() {
        assert_eq!(theme_code("light"), 0);
        assert_eq!(theme_code("dark"), 1);
        assert_eq!(theme_code("auto"), 2);
        assert_eq!(theme_code(""), 0);
        assert_eq!(theme_code("Dark"), 0);
        assert_eq!(theme_code("sepia"), 0);
    }

    #[test]
    fn ui_prefs_follow_the_state() {
        let p = ui_prefs_of(&AppState::default());
        assert!(!p.popover && !p.always_on_top);
        assert_eq!(p.theme, 0);
        let mut st = AppState::default();
        st.popover_mode = true;
        st.always_on_top = true;
        st.theme = "auto".to_string();
        let p = ui_prefs_of(&st);
        assert!(p.popover && p.always_on_top);
        assert_eq!(p.theme, 2);
        // A null pointer must be ignored, before or after the runtime exists.
        enoia_rust_get_ui_prefs(std::ptr::null_mut());
    }

    #[test]
    fn imported_presets_are_limited_and_get_no_known_id() {
        let mut st = AppState { presets: crate::storage::factory_presets(), ..AppState::default() };
        let known = st.presets[0].id.clone();
        let mut loud = band();
        loud["gain"] = json!(900.0);
        loud["frequency"] = json!(1.0);
        let make = |id: &str, name: &str, bands: Vec<serde_json::Value>| -> Preset {
            serde_json::from_value(json!({"id": id, "name": name, "mode": "expert", "isFactory": true,
                "basic": {"bass": 99.0, "mid": 0.0, "treble": 0.0},
                "advanced": {"global": -99.0, "bands": vec![50.0; 10]}, "expertGlobal": 77.0, "expertBands": bands}))
            .unwrap()
        };
        let items = vec![make(&known, "Known", vec![]), make("a", "  ", vec![loud; 40]), make("b", "B", vec![])];
        let added = import_presets(&mut st, items);
        assert_eq!(added, [("a".to_string(), "Imported EQ".to_string()), ("b".to_string(), "B".to_string())]);
        let a = st.presets.iter().find(|p| p.id == "a").unwrap();
        assert!(!a.is_factory);
        assert_eq!((a.basic.bass, a.advanced.global, a.advanced.bands[3], a.expert_global), (12.0, -24.0, 12.0, 24.0));
        assert_eq!((a.expert_bands.len(), a.expert_bands[0].gain, a.expert_bands[0].frequency), (24, 24.0, 20.0));
        assert!(!st.presets.iter().find(|p| p.id == "b").unwrap().expert_bands.is_empty());
    }

    #[test]
    fn missing_presets_are_forgotten_and_existing_ones_kept() {
        let mut st = AppState { presets: crate::storage::factory_presets(), ..AppState::default() };
        let known = st.presets[0].id.clone();
        st.selected_preset_ids.basic = Some("gone".to_string());
        st.selected_preset_ids.expert = Some(known.clone());
        for (uid, id) in [("A", "gone".to_string()), ("B", known.clone())] {
            st.device_policies.insert(uid.to_string(), DevicePolicy { linked_preset_id: Some(id), ..DevicePolicy::default() });
        }
        forget_missing_presets(&mut st);
        assert_eq!(st.selected_preset_ids.basic, None);
        assert_eq!(st.selected_preset_ids.expert, Some(known.clone()));
        assert_eq!(st.device_policies["A"].linked_preset_id, None);
        assert_eq!(st.device_policies["B"].linked_preset_id, Some(known));
    }
}
