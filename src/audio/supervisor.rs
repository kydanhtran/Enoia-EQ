use crate::audio::{
    any_other_process_active, get_default_output_uid, list_output_devices, set_default_output_uid,
    start_tap_session, stop_tap_session, HAL_DEFAULT_OUTPUT_CHANGED, HAL_DEVICES_CHANGED,
    HAL_DEVICE_DIED, HAL_DID_WAKE, HAL_OVERLOAD, HAL_SAMPLE_RATE_CHANGED, HAL_STREAMS_CHANGED,
    HAL_VOLUME_CHANGED, HAL_WILL_SLEEP,
};
use crate::dsp::DspEngine;
use crate::models::{AppState, ConnectionStatus, DeviceInfo, DevicePolicy, DeviceTransport};
use crate::storage::{apply_preset_to_working, save_state};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum SupervisorMsg {
    HalEvent { kind: u32, device_id: u32 },
    UserSelectDevice { uid: String },
    ReconnectNow,
    StateUpdated,
    Shutdown,
}

pub trait AudioBackend: Send + Sync + 'static {
    fn list_devices(&self) -> Vec<DeviceInfo>;
    fn get_default_uid(&self) -> String;
    fn set_default_uid(&self, uid: &str) -> Result<(), i32>;
    fn start_session(&self, uid: &str, dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32>;
    fn stop_session(&self);
    fn any_other_process_active(&self) -> bool;
}

pub struct CoreAudioBackend;

impl AudioBackend for CoreAudioBackend {
    fn list_devices(&self) -> Vec<DeviceInfo> {
        list_output_devices()
    }
    fn get_default_uid(&self) -> String {
        get_default_output_uid()
    }
    fn set_default_uid(&self, uid: &str) -> Result<(), i32> {
        set_default_output_uid(uid)
    }
    fn start_session(&self, uid: &str, dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32> {
        start_tap_session(uid, dsp)
    }
    fn stop_session(&self) {
        stop_tap_session();
    }
    fn any_other_process_active(&self) -> bool {
        any_other_process_active()
    }
}

pub trait UiNotifier: Send + Sync + 'static {
    fn on_status_and_devices(&self, status: &ConnectionStatus, devices: &[DeviceInfo], state_changed: bool);
}

#[derive(Debug)]
struct ActiveSession {
    device_uid: String,
    device_name: String,
    device_id: u32,
    sample_rate: f64,
    /// Headphones or earphones: the room engine then models the two ears.
    headphones: bool,
    started_at: Instant,
    start_cb_count: u64,
    watchdog_checked: bool,
    last_cb_count: u64,
    last_cb_check: Instant,
    silent_checks: u32,
    last_tap_count: u64,
    /// Health checks in a row in which another app played and the tap delivered nothing.
    tap_stalled_checks: u32,
}

pub struct ConnectionSupervisor;

impl ConnectionSupervisor {
    pub fn spawn(
        state: Arc<RwLock<AppState>>,
        dsp: Arc<DspEngine>,
        rx: Receiver<SupervisorMsg>,
        tx_self: Sender<SupervisorMsg>,
        backend: Arc<dyn AudioBackend>,
        notifier: Arc<dyn UiNotifier>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::Builder::new()
            .name("enoia-conn-supervisor".to_string())
            .spawn(move || {
                run_supervisor_loop(state, dsp, rx, tx_self, backend, notifier);
            })
            .expect("spawn connection supervisor")
    }
}

/// Delay between connect attempts once the fast backoff is used up. The status stays `Error`, but a
/// device that is slow to come back (Bluetooth after wake, say) still gets connected without a new event.
#[cfg(not(test))]
const ERROR_RETRY_DELAY: Duration = Duration::from_secs(10);
#[cfg(test)]
const ERROR_RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long a device chosen in the app is used although macOS still reports the old default output.
const SWITCH_GRACE: Duration = Duration::from_secs(2);
/// Quiet time after the last volume event before the new level is read.
const VOLUME_SETTLE: Duration = Duration::from_millis(200);
/// Restarts in a row for a silent tap; the count starts again once the tap delivers.
const MAX_TAP_RESTARTS: u32 = 3;

#[cfg(test)]
thread_local! {
    static LOOP_ITERATIONS: std::cell::Cell<usize> = std::cell::Cell::new(0);
}

/// What the supervisor last saw of the hardware. HAL device notifications also fire for our own
/// private aggregate device, so only a change in this snapshot counts as a real hardware change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceWorld {
    devices: Vec<(String, u32)>,
    default_uid: String,
}

impl DeviceWorld {
    fn capture(devices: &[DeviceInfo], default_uid: String) -> Self {
        let mut devices: Vec<(String, u32)> = devices
            .iter()
            .filter(|d| d.is_alive)
            .map(|d| (d.uid.clone(), d.id))
            .collect();
        devices.sort();
        Self { devices, default_uid }
    }

    fn has_device(&self, uid: Option<&str>) -> bool {
        uid.is_some_and(|u| self.devices.iter().any(|(d, _)| d == u))
    }
}

fn pick_preferred_device<'a>(
    devices: &'a [DeviceInfo],
    policies: &std::collections::HashMap<String, DevicePolicy>,
) -> Option<&'a DeviceInfo> {
    let alive: Vec<&DeviceInfo> = devices.iter().filter(|d| d.is_alive).collect();
    if alive.is_empty() {
        return None;
    }

    let is_auto = |d: &DeviceInfo| -> bool {
        policies
            .get(&d.uid)
            .map(|p| p.auto_select)
            .unwrap_or_else(|| !matches!(d.transport, DeviceTransport::DisplayPort | DeviceTransport::Hdmi))
    };

    // Priority: Bluetooth(auto) -> Usb(auto) -> BuiltIn(auto) -> any(auto) -> BuiltIn -> first alive
    for t in [
        DeviceTransport::Bluetooth,
        DeviceTransport::Usb,
        DeviceTransport::BuiltIn,
    ] {
        if let Some(d) = alive.iter().copied().find(|d| d.transport == t && is_auto(d)) {
            return Some(d);
        }
    }
    if let Some(d) = alive.iter().copied().find(|d| is_auto(d)) {
        return Some(d);
    }
    if let Some(d) = alive
        .iter()
        .copied()
        .find(|d| d.transport == DeviceTransport::BuiltIn)
    {
        return Some(d);
    }
    alive.into_iter().next()
}

fn ensure_device_policies(state: &mut AppState, devices: &[DeviceInfo]) -> bool {
    let mut changed = false;
    for d in devices {
        if !state.device_policies.contains_key(&d.uid) {
            let default_auto = !matches!(d.transport, DeviceTransport::DisplayPort | DeviceTransport::Hdmi);
            state.device_policies.insert(
                d.uid.clone(),
                DevicePolicy {
                    uid: d.uid.clone(),
                    name: d.name.clone(),
                    auto_select: default_auto,
                    linked_preset_id: None,
                    digital_gain: 1.0,
                    effects: None,
                },
            );
            changed = true;
        }
    }
    changed
}

/// Boost (digital gain above 1) belongs to a hardware volume at its maximum: the volume slider goes on from 100 % to
/// 150 %. Once the hardware volume is lower the boost ends, or it would stay on unseen. True if it was removed.
fn drop_stale_boost(state: &mut AppState, dev: &DeviceInfo) -> bool {
    let below_max = dev.hardware_volume.is_some_and(|v| v < 0.99);
    match state.device_policies.get_mut(&dev.uid) {
        Some(p) if below_max && p.digital_gain > 1.0 => {
            p.digital_gain = 1.0;
            true
        }
        _ => false,
    }
}

fn run_supervisor_loop(
    state: Arc<RwLock<AppState>>,
    dsp: Arc<DspEngine>,
    rx: Receiver<SupervisorMsg>,
    tx_self: Sender<SupervisorMsg>,
    backend: Arc<dyn AudioBackend>,
    notifier: Arc<dyn UiNotifier>,
) {
    run_supervisor_loop_with_interval(
        state,
        dsp,
        rx,
        tx_self,
        backend,
        notifier,
        Duration::from_secs(2),
    );
}

fn run_supervisor_loop_with_interval(
    state: Arc<RwLock<AppState>>,
    dsp: Arc<DspEngine>,
    rx: Receiver<SupervisorMsg>,
    _tx_self: Sender<SupervisorMsg>,
    backend: Arc<dyn AudioBackend>,
    notifier: Arc<dyn UiNotifier>,
    health_interval: Duration,
) {
    let backoff_ms = [150u64, 300, 600, 1200, 2000, 2000];
    let mut active: Option<ActiveSession> = None;
    let mut pending_connect_at: Option<Instant> = Some(Instant::now());
    // Device chosen in the app. It stays valid over reconnects, sleep and EQ off/on, until another device becomes the
    // default output while this one is still there.
    let mut user_choice: Option<String> = None;
    let mut switch_until: Option<Instant> = None;
    // Device whose linked preset was applied. Cleared when it goes away, so reconnects keep the user's edits.
    let mut preset_applied_for: Option<String> = None;
    let mut volume_check_at: Option<Instant> = None;
    let mut tap_restarts: u32 = 0;
    let mut sleeping = false;
    let mut bt_hfp_waited = false;
    let mut retry_attempt: u32 = 0;
    let mut last_health_check = Instant::now();
    let mut last_status = ConnectionStatus::default();
    let mut cached_devices: Vec<DeviceInfo> = backend.list_devices();
    let mut seen = DeviceWorld::capture(&cached_devices, backend.get_default_uid());
    let mut suppress_hal_until = Instant::now();
    // Events that arrive while suppressed are not lost: the hardware is looked at once when that time is over.
    let mut recheck_at: Option<Instant> = None;
    let mut default_before_switch = String::new();

    loop {
        #[cfg(test)]
        LOOP_ITERATIONS.with(|c| c.set(c.get() + 1));
        let now = Instant::now();
        let next_health = last_health_check + health_interval;
        let next_watchdog = active
            .as_ref()
            .filter(|s| !s.watchdog_checked)
            .map(|s| s.started_at + Duration::from_millis(400));

        let mut next_wake = next_health;
        // While asleep a pending connect cannot run; counting it would make the wait zero and spin
        if let Some(pc) = pending_connect_at.filter(|_| !sleeping) {
            if pc < next_wake {
                next_wake = pc;
            }
        }
        if let Some(wd) = next_watchdog {
            if wd < next_wake {
                next_wake = wd;
            }
        }

        for t in [recheck_at, volume_check_at].into_iter().flatten().filter(|_| !sleeping) {
            next_wake = next_wake.min(t);
        }

        let timeout = next_wake.saturating_duration_since(now);
        match rx.recv_timeout(timeout) {
            Ok(msg) => match msg {
                SupervisorMsg::Shutdown => {
                    backend.stop_session();
                    break;
                }
                SupervisorMsg::HalEvent { kind, device_id } => {
                    if kind == HAL_WILL_SLEEP {
                        sleeping = true;
                        pending_connect_at = None;
                        recheck_at = None;
                        volume_check_at = None;
                        if active.is_some() {
                            backend.stop_session();
                            active = None;
                        }
                        last_status = ConnectionStatus::Reconnecting {
                            target_name: "Sleeping".to_string(),
                            attempt: 0,
                            reason: "The Mac is going to sleep".to_string(),
                        };
                        let devs = backend.list_devices();
                        cached_devices = devs.clone();
                        notifier.on_status_and_devices(&last_status, &devs, false);
                        continue;
                    }
                    if kind == HAL_DID_WAKE {
                        sleeping = false;
                        bt_hfp_waited = false;
                        retry_attempt = 0;
                        pending_connect_at = Some(Instant::now() + Duration::from_millis(650));
                        continue;
                    }
                    if sleeping {
                        continue;
                    }
                    if kind == HAL_VOLUME_CHANGED {
                        if active.as_ref().is_some_and(|a| a.device_id == device_id) {
                            volume_check_at = Some(Instant::now() + VOLUME_SETTLE);
                        }
                        continue;
                    }
                    if Instant::now() < suppress_hal_until
                        && matches!(kind, HAL_DEFAULT_OUTPUT_CHANGED | HAL_DEVICES_CHANGED)
                    {
                        continue;
                    }

                    // Ignore overload spam unless persistent; reconnect on structural changes
                    if kind == HAL_OVERLOAD {
                        continue;
                    }
                    if matches!(kind, HAL_SAMPLE_RATE_CHANGED | HAL_STREAMS_CHANGED | HAL_DEVICE_DIED) {
                        if let Some(ref act) = active {
                            if device_id != 0 && device_id != act.device_id && kind == HAL_DEVICE_DIED {
                                continue;
                            }
                        }
                    }

                    // Device-list and default-output events also fire for our own aggregate device.
                    // Re-query here (supervisor thread, not the HAL listener); no change means no reconnect.
                    let mut hardware_changed = true;
                    if matches!(kind, HAL_DEVICES_CHANGED | HAL_DEFAULT_OUTPUT_CHANGED) {
                        let devs = backend.list_devices();
                        let world = DeviceWorld::capture(&devs, backend.get_default_uid());
                        if world == seen {
                            hardware_changed = false;
                        } else {
                            if !world.has_device(preset_applied_for.as_deref()) {
                                preset_applied_for = None;
                            }
                            seen = world;
                            cached_devices = devs;
                        }
                    }

                    if hardware_changed {
                        // Immediately release Tap during transition so CATapMutedWhenTapped restores dry audio
                        if active.is_some() {
                            backend.stop_session();
                            active = None;
                        }
                        bt_hfp_waited = false;
                        retry_attempt = 0;
                        pending_connect_at = Some(Instant::now() + Duration::from_millis(200));
                    }
                }
                SupervisorMsg::UserSelectDevice { uid } => {
                    if active.is_some() {
                        backend.stop_session();
                        active = None;
                    }
                    suppress_hal_until = Instant::now() + Duration::from_millis(350);
                    recheck_at = Some(suppress_hal_until);
                    default_before_switch = backend.get_default_uid();
                    // macOS may report the old default for a while after a successful change
                    switch_until = backend.set_default_uid(&uid).ok().map(|_| Instant::now() + SWITCH_GRACE);
                    user_choice = Some(uid);
                    bt_hfp_waited = false;
                    retry_attempt = 0;
                    pending_connect_at = Some(Instant::now() + Duration::from_millis(120));
                }
                SupervisorMsg::ReconnectNow => {
                    if active.is_some() {
                        backend.stop_session();
                        active = None;
                    }
                    bt_hfp_waited = false;
                    retry_attempt = 0;
                    pending_connect_at = Some(Instant::now() + Duration::from_millis(50));
                }
                SupervisorMsg::StateUpdated => {
                    let st = state.read();
                    let sr = active.as_ref().map(|a| a.sample_rate).unwrap_or(48000.0);
                    let headphones = active.as_ref().map(|a| a.headphones).unwrap_or(false);
                    let dgain = active
                        .as_ref()
                        .and_then(|a| st.device_policies.get(&a.device_uid))
                        .map(|p| p.digital_gain)
                        .unwrap_or(1.0);
                    if !st.enabled {
                        // Release the lock first: the notifier reads `state` too
                        drop(st);
                        // A slow Error retry may be pending; switching back on must connect at once
                        pending_connect_at = None;
                        if active.is_some() {
                            backend.stop_session();
                            active = None;
                        }
                        last_status = ConnectionStatus::Bypassed;
                        let devs = backend.list_devices();
                        cached_devices = devs.clone();
                        notifier.on_status_and_devices(&last_status, &devs, false);
                    } else if active.is_none() && pending_connect_at.is_none() && !sleeping {
                        pending_connect_at = Some(Instant::now());
                    } else {
                        dsp.compile_and_publish(&st, sr, dgain, headphones, false);
                    }
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                backend.stop_session();
                break;
            }
        }

        let now = Instant::now();

        // 0a. The time in which events were ignored is over: look at the hardware once
        if !sleeping && recheck_at.is_some_and(|t| now >= t) {
            recheck_at = None;
            let devs = backend.list_devices();
            let world = DeviceWorld::capture(&devs, backend.get_default_uid());
            let default_of = |l: &[DeviceInfo]| l.iter().find(|d| d.is_default).map(|d| d.uid.clone());
            let default_moved = default_of(&devs) != default_of(&cached_devices);
            // Our own change of the default has not arrived (yet): keep the session, a later event reports it.
            let not_switched_yet = world.devices == seen.devices && world.default_uid == default_before_switch;
            let changed = world != seen && !not_switched_yet;
            if !world.has_device(preset_applied_for.as_deref()) {
                preset_applied_for = None;
            }
            seen = world;
            cached_devices = devs;
            if changed {
                if active.is_some() {
                    backend.stop_session();
                    active = None;
                }
                bt_hfp_waited = false;
                retry_attempt = 0;
                pending_connect_at = Some(now + Duration::from_millis(200));
            } else if default_moved {
                notifier.on_status_and_devices(&last_status, &cached_devices, false);
            }
        }

        // 0b. The volume was changed (volume keys, Control Center, our own slider)
        if !sleeping && volume_check_at.is_some_and(|t| now >= t) {
            volume_check_at = None;
            if let Some(ref act) = active {
                cached_devices = backend.list_devices();
                let mut boost_ended = false;
                if let Some(dev) = cached_devices.iter().find(|d| d.uid == act.device_uid) {
                    let mut st = state.write();
                    boost_ended = drop_stale_boost(&mut st, dev);
                    if boost_ended {
                        dsp.compile_and_publish(&st, act.sample_rate, 1.0, act.headphones, false);
                        let _ = save_state(&st);
                    }
                }
                notifier.on_status_and_devices(&last_status, &cached_devices, boost_ended);
            }
        }

        // 1. Check pending connect debounce deadline
        if let Some(deadline) = pending_connect_at {
            if now >= deadline && !sleeping {
                pending_connect_at = None;
                let enabled = state.read().enabled;
                if !enabled {
                    if active.is_some() {
                        backend.stop_session();
                        active = None;
                    }
                    last_status = ConnectionStatus::Bypassed;
                    let devs = backend.list_devices();
                    cached_devices = devs.clone();
                    notifier.on_status_and_devices(&last_status, &devs, false);
                    continue;
                }

                let mut devices = backend.list_devices();
                cached_devices = devices.clone();
                let policy_changed;
                {
                    let mut st = state.write();
                    policy_changed = ensure_device_policies(&mut st, &devices);
                    if policy_changed {
                        let _ = save_state(&st);
                    }
                }

                let raw_default_uid = backend.get_default_uid();
                seen = DeviceWorld::capture(&devices, raw_default_uid.clone());
                if !seen.has_device(preset_applied_for.as_deref()) {
                    preset_applied_for = None;
                }

                let alive_devices: Vec<DeviceInfo> =
                    devices.iter().filter(|d| d.is_alive).cloned().collect();
                if alive_devices.is_empty() {
                    last_status = ConnectionStatus::NoOutputDevice;
                    notifier.on_status_and_devices(&last_status, &devices, policy_changed);
                    continue;
                }

                // Resolve target device
                let mut target = alive_devices
                    .iter()
                    .find(|d| d.uid == raw_default_uid)
                    .cloned();

                // Guard: if default is empty/excluded (a virtual device that is left out of the list) or auto_select==false and the device was not chosen in the app
                let mut chosen = false;
                if let Some(dev) = user_choice.as_ref().and_then(|u| alive_devices.iter().find(|d| &d.uid == u)) {
                    if dev.uid == raw_default_uid || switch_until.is_some_and(|t| now < t) {
                        chosen = true;
                        seen.default_uid = dev.uid.clone();
                        target = Some(dev.clone());
                    } else {
                        // Another device was made the default elsewhere: the choice made here is over
                        user_choice = None;
                    }
                }
                let should_override = match &target {
                    None => true,
                    Some(_) if chosen => false,
                    Some(dev) => {
                        let st = state.read();
                        let auto = st
                            .device_policies
                            .get(&dev.uid)
                            .map(|p| p.auto_select)
                            .unwrap_or(true);
                        !auto
                    }
                };

                if should_override {
                    let st = state.read();
                    if let Some(pref) = pick_preferred_device(&alive_devices, &st.device_policies) {
                        if target.as_ref().map(|t| t.uid.as_str()) != Some(pref.uid.as_str()) {
                            suppress_hal_until = Instant::now() + Duration::from_millis(450);
                            recheck_at = Some(suppress_hal_until);
                            default_before_switch = raw_default_uid.clone();
                            let switched = backend.set_default_uid(&pref.uid).is_ok();
                            target = Some(pref.clone());
                            devices = backend.list_devices();
                            cached_devices = devices.clone();
                            // The set may have failed; record the default as it really is. After a success macOS may
                            // still report the old one, and the event for the new one must not reconnect.
                            let default_uid = if switched { pref.uid.clone() } else { backend.get_default_uid() };
                            seen = DeviceWorld::capture(&devices, default_uid);
                        }
                    }
                }

                let Some(mut target_dev) = target else {
                    last_status = ConnectionStatus::NoOutputDevice;
                    notifier.on_status_and_devices(&last_status, &devices, policy_changed);
                    continue;
                };

                // Bluetooth HFP -> A2DP stabilization: wait once if Bluetooth is still at <= 24 kHz
                if target_dev.transport == DeviceTransport::Bluetooth && target_dev.sample_rate <= 24000.0 {
                    if !bt_hfp_waited && retry_attempt == 0 {
                        bt_hfp_waited = true;
                        last_status = ConnectionStatus::Reconnecting {
                            target_name: target_dev.name.clone(),
                            attempt: 1,
                            reason: "Waiting for the Bluetooth connection to settle".to_string(),
                        };
                        notifier.on_status_and_devices(&last_status, &devices, policy_changed);
                        pending_connect_at = Some(Instant::now() + Duration::from_millis(250));
                        continue;
                    }
                }

                // Per-device linked preset auto-switch
                let mut preset_switched = false;
                {
                    let mut st = state.write();
                    if drop_stale_boost(&mut st, &target_dev) {
                        preset_switched = true;
                        let _ = save_state(&st);
                    }
                    if st.switch_effects_to(&target_dev.uid) {
                        preset_switched = true;
                        let _ = save_state(&st);
                    }
                    // Only when the device has just been connected or changed: a reconnect must not undo the user's edits
                    let newly_connected = preset_applied_for.as_deref() != Some(target_dev.uid.as_str());
                    preset_applied_for = Some(target_dev.uid.clone());
                    if let Some(linked_pid) = st
                        .device_policies
                        .get(&target_dev.uid)
                        .and_then(|p| p.linked_preset_id.clone())
                        .filter(|_| newly_connected)
                    {
                        if apply_preset_to_working(&mut st, &linked_pid) {
                            preset_switched = true;
                            let _ = save_state(&st);
                        }
                    }
                    let dgain = st
                        .device_policies
                        .get(&target_dev.uid)
                        .map(|p| p.digital_gain)
                        .unwrap_or(1.0);
                    dsp.compile_and_publish(&st, target_dev.sample_rate, dgain, target_dev.is_headphones, true);
                }

                dsp.reset_raw_input_peak();
                dsp.reset_bridge(target_dev.sample_rate);
                let start_cb = dsp.io_callback_count();
                match backend.start_session(&target_dev.uid, &dsp) {
                    Ok((actual_sr, dev_id)) => {
                        target_dev.sample_rate = actual_sr;
                        {
                            let st = state.read();
                            let dgain = st
                                .device_policies
                                .get(&target_dev.uid)
                                .map(|p| p.digital_gain)
                                .unwrap_or(1.0);
                            dsp.compile_and_publish(&st, actual_sr, dgain, target_dev.is_headphones, false);
                        }
                        active = Some(ActiveSession {
                            device_uid: target_dev.uid.clone(),
                            device_name: target_dev.name.clone(),
                            device_id: dev_id,
                            sample_rate: actual_sr,
                            headphones: target_dev.is_headphones,
                            started_at: Instant::now(),
                            start_cb_count: start_cb,
                            watchdog_checked: false,
                            last_cb_count: start_cb,
                            last_cb_check: Instant::now(),
                            silent_checks: 0,
                            last_tap_count: dsp.tap_callback_count(),
                            tap_stalled_checks: 0,
                        });
                        last_status = ConnectionStatus::Connected {
                            device_uid: target_dev.uid,
                            device_name: target_dev.name,
                            sample_rate: actual_sr,
                            callback_hz: 0.0,
                        };
                        notifier.on_status_and_devices(
                            &last_status,
                            &devices,
                            policy_changed || preset_switched,
                        );
                    }
                    Err(code) => {
                        retry_attempt += 1;
                        if retry_attempt <= backoff_ms.len() as u32 {
                            let delay = backoff_ms[(retry_attempt as usize - 1).min(backoff_ms.len() - 1)];
                            last_status = ConnectionStatus::Reconnecting {
                                target_name: target_dev.name,
                                attempt: retry_attempt,
                                reason: format!("CoreAudio error {code}, trying again"),
                            };
                            pending_connect_at = Some(Instant::now() + Duration::from_millis(delay));
                        } else {
                            last_status = ConnectionStatus::Error {
                                detail: format!(
                                    "Couldn't connect to {} (CoreAudio error {code}). Choose Reconnect to try again.",
                                    target_dev.name
                                ),
                            };
                            pending_connect_at = Some(Instant::now() + ERROR_RETRY_DELAY);
                        }
                        notifier.on_status_and_devices(
                            &last_status,
                            &devices,
                            policy_changed || preset_switched,
                        );
                    }
                }
            }
        }

        // 2. Check 400ms Hung-IO Watchdog
        if let Some(ref mut act) = active {
            if !act.watchdog_checked && now >= act.started_at + Duration::from_millis(400) {
                act.watchdog_checked = true;
                // Once per connect: the device type decides how Spatial Audio is built; the tap rate is not known earlier.
                eprintln!(
                    "Output connected: {} as {}, device {:.0} Hz, tap {:.0} Hz",
                    act.device_name,
                    if act.headphones { "headphones" } else { "speakers" },
                    act.sample_rate,
                    dsp.tap_sample_rate()
                );
                let cb_now = dsp.io_callback_count();
                let delta = cb_now.saturating_sub(act.start_cb_count);
                if delta < 2 {
                    let target_name = act.device_name.clone();
                    backend.stop_session();
                    active = None;
                    retry_attempt += 1;
                    if retry_attempt <= backoff_ms.len() as u32 {
                        let delay = backoff_ms[(retry_attempt as usize - 1).min(backoff_ms.len() - 1)];
                        last_status = ConnectionStatus::Reconnecting {
                            target_name,
                            attempt: retry_attempt,
                            reason: "The audio stream stalled, restarting".to_string(),
                        };
                        pending_connect_at = Some(Instant::now() + Duration::from_millis(delay));
                    } else {
                        last_status = ConnectionStatus::Error {
                            detail: format!("{target_name} stopped responding. Choose Reconnect to try again."),
                        };
                        pending_connect_at = Some(Instant::now() + ERROR_RETRY_DELAY);
                    }
                    let devs = backend.list_devices();
                    cached_devices = devs.clone();
                    notifier.on_status_and_devices(&last_status, &devs, false);
                } else {
                    retry_attempt = 0;
                    let elapsed = now.saturating_duration_since(act.started_at).as_secs_f64().max(0.1);
                    let hz = delta as f64 / elapsed;
                    act.last_cb_count = cb_now;
                    act.last_cb_check = now;
                    last_health_check = now;
                    last_status = ConnectionStatus::Connected {
                        device_uid: act.device_uid.clone(),
                        device_name: act.device_name.clone(),
                        sample_rate: act.sample_rate,
                        callback_hz: hz,
                    };
                    notifier.on_status_and_devices(&last_status, &cached_devices, false);
                }
            }
        }

        // 3. Periodic health & non-destructive TCC silence check (ZERO HAL polling!)
        if now >= last_health_check + health_interval {
            last_health_check = now;
            if let Some(ref mut act) = active {
                let cb_now = dsp.io_callback_count();
                let delta = cb_now.saturating_sub(act.last_cb_count);
                let dt = now.saturating_duration_since(act.last_cb_check).as_secs_f64().max(0.05);
                let hz = delta as f64 / dt;
                act.last_cb_count = cb_now;
                act.last_cb_check = now;

                if act.watchdog_checked && delta == 0 {
                    let target_name = act.device_name.clone();
                    backend.stop_session();
                    active = None;
                    retry_attempt = 1;
                    last_status = ConnectionStatus::Reconnecting {
                        target_name,
                        attempt: 1,
                        reason: "The audio stream stopped, reconnecting".to_string(),
                    };
                    pending_connect_at = Some(Instant::now() + Duration::from_millis(200));
                    notifier.on_status_and_devices(&last_status, &cached_devices, false);
                    continue;
                }

                // The tap can stop while the output goes on. It may also rest while nothing plays, so it counts as
                // stalled only when another app plays. If it never delivered at all, that is the permission check below.
                let tap_now = dsp.tap_callback_count();
                if tap_now != act.last_tap_count {
                    act.last_tap_count = tap_now;
                    act.tap_stalled_checks = 0;
                    tap_restarts = 0;
                } else if tap_now > 0 && tap_restarts < MAX_TAP_RESTARTS && backend.any_other_process_active() {
                    act.tap_stalled_checks += 1;
                } else {
                    act.tap_stalled_checks = 0;
                }
                if act.tap_stalled_checks >= 2 {
                    let target_name = act.device_name.clone();
                    backend.stop_session();
                    active = None;
                    tap_restarts += 1;
                    last_status = ConnectionStatus::Reconnecting {
                        target_name,
                        attempt: tap_restarts,
                        reason: "No sound arrives from macOS, reconnecting".to_string(),
                    };
                    pending_connect_at = Some(Instant::now() + Duration::from_millis(200));
                    notifier.on_status_and_devices(&last_status, &cached_devices, false);
                    continue;
                }

                // Non-destructive TCC Audio Capture check:
                // Only emit status update if ConnectionStatus kind actually transitioned.
                let peak = dsp.raw_input_peak();
                dsp.reset_raw_input_peak();
                if dsp.ever_received_audio() {
                    act.silent_checks = 0;
                } else if backend.any_other_process_active() && peak < 1e-7 {
                    act.silent_checks = act.silent_checks.saturating_add(1);
                } else {
                    act.silent_checks = 0;
                }

                let next_status = if !dsp.ever_received_audio() && act.silent_checks >= 4 {
                    ConnectionStatus::PermissionRequired {
                        detail: "Enoia EQ doesn't have System Audio Recording permission yet. Click to open Privacy & Security settings.".to_string(),
                    }
                } else {
                    ConnectionStatus::Connected {
                        device_uid: act.device_uid.clone(),
                        device_name: act.device_name.clone(),
                        sample_rate: act.sample_rate,
                        callback_hz: hz,
                    }
                };

                let transitioned = std::mem::discriminant(&last_status) != std::mem::discriminant(&next_status);
                last_status = next_status;
                if transitioned {
                    notifier.on_status_and_devices(&last_status, &cached_devices, false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StatusLog {
        statuses: parking_lot::Mutex<Vec<ConnectionStatus>>,
    }
    impl UiNotifier for StatusLog {
        fn on_status_and_devices(&self, s: &ConnectionStatus, _d: &[DeviceInfo], _sc: bool) {
            self.statuses.lock().push(s.clone());
        }
    }

    fn mock_device(id: u32, uid: &str, transport: DeviceTransport) -> DeviceInfo {
        DeviceInfo {
            id,
            uid: uid.to_string(),
            name: uid.to_string(),
            transport,
            sample_rate: 48000.0,
            output_channels: 2,
            is_alive: true,
            is_default: false,
            hardware_volume: Some(0.5),
            is_muted: false,
            can_mute: true,
            is_headphones: false,
        }
    }

    /// Like macOS, reports a device-list change to the supervisor on every start and every real stop.
    struct EchoBackend {
        tx: Sender<SupervisorMsg>,
        echo: bool,
        fail_start: bool,
        fail_first: AtomicUsize,
        fail_set_default: AtomicBool,
        devices: parking_lot::Mutex<Vec<DeviceInfo>>,
        default_uid: parking_lot::Mutex<String>,
        session_up: AtomicBool,
        starts: AtomicUsize,
        stops: AtomicUsize,
        started_uids: parking_lot::Mutex<Vec<String>>,
    }

    impl EchoBackend {
        fn new(tx: Sender<SupervisorMsg>, echo: bool, fail_start: bool) -> Arc<Self> {
            Arc::new(Self {
                tx,
                echo,
                fail_start,
                fail_first: AtomicUsize::new(0),
                fail_set_default: AtomicBool::new(false),
                devices: parking_lot::Mutex::new(vec![
                    mock_device(100, "DeviceA", DeviceTransport::BuiltIn),
                    mock_device(101, "DeviceB", DeviceTransport::Usb),
                ]),
                default_uid: parking_lot::Mutex::new("DeviceA".to_string()),
                session_up: AtomicBool::new(false),
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
                started_uids: parking_lot::Mutex::new(Vec::new()),
            })
        }
        fn set_world(&self, devices: Vec<DeviceInfo>, default_uid: &str) {
            *self.devices.lock() = devices;
            *self.default_uid.lock() = default_uid.to_string();
        }
        fn echo_event(&self) {
            if self.echo {
                let _ = self.tx.send(SupervisorMsg::HalEvent {
                    kind: HAL_DEVICES_CHANGED,
                    device_id: 0,
                });
            }
        }
        fn starts(&self) -> usize {
            self.starts.load(Ordering::SeqCst)
        }
        fn stops(&self) -> usize {
            self.stops.load(Ordering::SeqCst)
        }
    }

    impl AudioBackend for EchoBackend {
        fn list_devices(&self) -> Vec<DeviceInfo> {
            self.devices.lock().clone()
        }
        fn get_default_uid(&self) -> String {
            self.default_uid.lock().clone()
        }
        fn set_default_uid(&self, uid: &str) -> Result<(), i32> {
            if self.fail_set_default.load(Ordering::SeqCst) {
                return Err(-1);
            }
            *self.default_uid.lock() = uid.to_string();
            Ok(())
        }
        fn start_session(&self, uid: &str, _dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32> {
            let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            self.started_uids.lock().push(uid.to_string());
            self.echo_event();
            if self.fail_start || n <= self.fail_first.load(Ordering::SeqCst) {
                return Err(-1);
            }
            self.session_up.store(true, Ordering::SeqCst);
            Ok((48000.0, 100))
        }
        fn stop_session(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            if self.session_up.swap(false, Ordering::SeqCst) {
                self.echo_event();
            }
        }
        fn any_other_process_active(&self) -> bool {
            false
        }
    }

    /// Keeps `io_callback_count` rising so the 400 ms watchdog leaves the session alone.
    fn start_pump(dsp: Arc<DspEngine>) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let in_buf = [0.1f32; 512];
            let mut out_l = [0.0f32; 256];
            let mut out_r = [0.0f32; 256];
            while !stop_c.load(Ordering::Relaxed) {
                unsafe {
                    dsp.push_tap_input(in_buf.as_ptr(), in_buf.as_ptr().add(1), 2, 256, 48000.0);
                    dsp.render_output_planar(out_l.as_mut_ptr(), out_r.as_mut_ptr(), 256, 48000.0);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        (stop, handle)
    }

    struct Harness {
        backend: Arc<EchoBackend>,
        tx: Sender<SupervisorMsg>,
        log: Arc<StatusLog>,
        pump_stop: Arc<AtomicBool>,
        pump: std::thread::JoinHandle<()>,
        sup: std::thread::JoinHandle<()>,
    }

    impl Harness {
        fn start(echo: bool, fail_start: bool) -> Self {
            Self::start_with(echo, fail_start, |_| {})
        }
        fn start_with(echo: bool, fail_start: bool, configure: impl FnOnce(&EchoBackend)) -> Self {
            Self::start_full(echo, fail_start, true, configure)
        }
        fn start_full(
            echo: bool,
            fail_start: bool,
            pump_on: bool,
            configure: impl FnOnce(&EchoBackend),
        ) -> Self {
            let (tx, rx) = unbounded();
            let backend = EchoBackend::new(tx.clone(), echo, fail_start);
            configure(&backend);
            let dsp = Arc::new(DspEngine::new());
            let (pump_stop, pump) = start_pump(Arc::clone(&dsp));
            if !pump_on {
                // No callbacks reach the supervisor: the pump thread exits at once
                pump_stop.store(true, Ordering::Relaxed);
            }
            let log = Arc::new(StatusLog {
                statuses: parking_lot::Mutex::new(Vec::new()),
            });
            let sup = ConnectionSupervisor::spawn(
                Arc::new(RwLock::new(AppState::default())),
                dsp,
                rx,
                tx.clone(),
                backend.clone(),
                log.clone(),
            );
            Self { backend, tx, log, pump_stop, pump, sup }
        }
        fn hal(&self, kind: u32) {
            let _ = self.tx.send(SupervisorMsg::HalEvent { kind, device_id: 0 });
        }
        fn finish(self) {
            let _ = self.tx.send(SupervisorMsg::Shutdown);
            self.sup.join().unwrap();
            self.pump_stop.store(true, Ordering::Relaxed);
            self.pump.join().unwrap();
        }
    }

    fn sleep_ms(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    #[test]
    fn debounce_coalesces_10_rapid_hal_events_into_1_connect() {
        let h = Harness::start(false, false);
        sleep_ms(80);
        let before = h.backend.starts();

        // The default device really changes in the middle of the burst
        for i in 0..10 {
            if i == 2 {
                *h.backend.default_uid.lock() = "DeviceB".to_string();
            }
            if i == 7 {
                *h.backend.default_uid.lock() = "DeviceA".to_string();
            }
            h.hal(if i % 2 == 0 { HAL_DEFAULT_OUTPUT_CHANGED } else { HAL_DEVICES_CHANGED });
            sleep_ms(8);
        }

        sleep_ms(320);
        let after = h.backend.starts();
        let uids = h.backend.started_uids.lock().clone();
        h.finish();
        assert_eq!(after - before, 1, "expected the burst to coalesce into 1 connect");
        assert_eq!(uids.last().map(String::as_str), Some("DeviceA"));
    }

    #[test]
    fn unchanged_hal_burst_causes_no_reconnect() {
        let h = Harness::start(false, false);
        sleep_ms(80);
        for i in 0..10 {
            h.hal(if i % 2 == 0 { HAL_DEFAULT_OUTPUT_CHANGED } else { HAL_DEVICES_CHANGED });
            sleep_ms(8);
        }
        sleep_ms(320);
        let (starts, stops) = (h.backend.starts(), h.backend.stops());
        h.finish();
        assert_eq!((starts, stops), (1, 0), "an unchanged device world must not reconnect");
    }

    #[test]
    fn own_device_echo_does_not_reconnect_loop() {
        let h = Harness::start(true, false);
        sleep_ms(1500);
        let (starts, stops) = (h.backend.starts(), h.backend.stops());
        h.finish();
        assert_eq!(starts, 1, "echoed device events must not trigger reconnects");
        assert_eq!(stops, 0, "echoed device events must not stop the session");
    }

    #[test]
    fn own_device_echo_does_not_prevent_error_state_after_failed_starts() {
        let h = Harness::start(true, true);
        let backoff_len = 6; // length of `backoff_ms` in the supervisor
        let mut reached_error = false;
        for _ in 0..200 {
            if matches!(h.log.statuses.lock().last(), Some(ConnectionStatus::Error { .. })) {
                reached_error = true;
                break;
            }
            sleep_ms(50);
        }
        sleep_ms(400);
        let starts = h.backend.starts();
        h.finish();
        assert!(reached_error, "failing starts must end in Error");
        assert_eq!(starts, 1 + backoff_len, "echoes must not reset the retry counter");
    }

    #[test]
    fn failed_default_override_does_not_reconnect_loop() {
        let h = Harness::start_with(true, false, |b| {
            *b.default_uid.lock() = "Ghost".to_string();
            b.fail_set_default.store(true, Ordering::SeqCst);
        });
        // The override suppresses HAL events for 450 ms; send one echo after that has expired
        sleep_ms(700);
        h.hal(HAL_DEVICES_CHANGED);
        sleep_ms(800);
        let (starts, stops) = (h.backend.starts(), h.backend.stops());
        h.finish();
        assert_eq!(starts, 1, "a failed set_default_uid must not cause reconnects");
        assert_eq!(stops, 0);
    }

    #[test]
    fn session_without_callbacks_ends_in_error_after_bounded_starts() {
        let h = Harness::start_full(false, false, false, |_| {});
        let backoff_len = 6; // length of `backoff_ms` in the supervisor
        let mut reached_error = false;
        // Each attempt costs 400 ms of watchdog plus its backoff delay (about 9 s in total)
        for _ in 0..400 {
            if matches!(h.log.statuses.lock().last(), Some(ConnectionStatus::Error { .. })) {
                reached_error = true;
                break;
            }
            sleep_ms(50);
        }
        sleep_ms(600);
        let starts = h.backend.starts();
        h.finish();
        assert!(reached_error, "a session that never delivers callbacks must end in Error");
        assert_eq!(starts, 1 + backoff_len, "retries must be bounded, not endless");
    }

    #[test]
    fn error_state_keeps_retrying_slowly_until_the_device_works() {
        // Starts 1 to 8 fail (7 end in Error, the 8th is the first slow retry), the 9th succeeds
        let h = Harness::start_with(false, false, |b| b.fail_first.store(8, Ordering::SeqCst));
        let mut reached_error = false;
        for _ in 0..200 {
            if matches!(h.log.statuses.lock().last(), Some(ConnectionStatus::Error { .. })) {
                reached_error = true;
                break;
            }
            sleep_ms(50);
        }
        assert!(reached_error, "backoff must end in Error first");
        // A fast loop would have started again long ago
        sleep_ms(700);
        assert_eq!(h.backend.starts(), 7, "retries after Error must be slow");

        let mut connected = false;
        for _ in 0..300 {
            if matches!(h.log.statuses.lock().last(), Some(ConnectionStatus::Connected { .. })) {
                connected = true;
                break;
            }
            sleep_ms(50);
        }
        let starts = h.backend.starts();
        h.finish();
        assert!(connected, "slow retries must eventually connect");
        assert_eq!(starts, 9);
    }

    #[test]
    fn overdue_connect_while_asleep_does_not_spin_and_wake_reconnects() {
        let (tx, rx) = unbounded();
        let backend = EchoBackend::new(tx.clone(), false, false);
        let dsp = Arc::new(DspEngine::new());
        let (pump_stop, pump) = start_pump(Arc::clone(&dsp));
        let backend_c: Arc<dyn AudioBackend> = backend.clone();
        let notifier: Arc<dyn UiNotifier> = Arc::new(StatusLog {
            statuses: parking_lot::Mutex::new(Vec::new()),
        });
        let state = Arc::new(RwLock::new(AppState::default()));
        let tx_c = tx.clone();
        // The loop runs on this thread, so its iteration counter can be read when it returns
        let sup = std::thread::spawn(move || {
            run_supervisor_loop_with_interval(state, dsp, rx, tx_c, backend_c, notifier, Duration::from_secs(2));
            LOOP_ITERATIONS.with(|c| c.get())
        });

        sleep_ms(300);
        let _ = tx.send(SupervisorMsg::HalEvent { kind: HAL_WILL_SLEEP, device_id: 0 });
        sleep_ms(50);
        let _ = tx.send(SupervisorMsg::ReconnectNow);
        // The connect is overdue after 50 ms but may not run while asleep
        sleep_ms(500);
        assert_eq!(backend.starts(), 1, "no connect while asleep");

        let _ = tx.send(SupervisorMsg::HalEvent { kind: HAL_DID_WAKE, device_id: 0 });
        sleep_ms(1000);
        let starts = backend.starts();
        let _ = tx.send(SupervisorMsg::Shutdown);
        let iterations = sup.join().unwrap();
        pump_stop.store(true, Ordering::Relaxed);
        pump.join().unwrap();
        assert_eq!(starts, 2, "wake must reconnect");
        assert!(iterations < 100, "supervisor loop spun {iterations} times");
    }

    #[test]
    fn devices_returning_with_same_ids_after_empty_list_reconnect() {
        let h = Harness::start(false, false);
        sleep_ms(300);
        // A real change schedules a connect; the list then goes empty before that connect runs
        *h.backend.default_uid.lock() = "DeviceB".to_string();
        h.hal(HAL_DEFAULT_OUTPUT_CHANGED);
        sleep_ms(50);
        let both = h.backend.devices.lock().clone();
        h.backend.set_world(Vec::new(), "");
        sleep_ms(350);
        assert_eq!(h.backend.starts(), 1, "no device is available, so no start");
        h.backend.set_world(both, "DeviceB");
        h.hal(HAL_DEVICES_CHANGED);
        sleep_ms(500);
        let starts = h.backend.starts();
        let uids = h.backend.started_uids.lock().clone();
        h.finish();
        assert_eq!(starts, 2, "devices coming back must reconnect");
        assert_eq!(uids.last().map(String::as_str), Some("DeviceB"));
    }

    #[test]
    fn notifier_may_lock_state_while_eq_is_switched_off() {
        struct LockingNotifier {
            state: Arc<RwLock<AppState>>,
            saw_bypassed: AtomicBool,
        }
        impl UiNotifier for LockingNotifier {
            fn on_status_and_devices(&self, s: &ConnectionStatus, _d: &[DeviceInfo], _sc: bool) {
                // The real notifier reads `state`; a write lock would deadlock if the caller held a read guard
                let _w = self.state.write();
                if matches!(s, ConnectionStatus::Bypassed) {
                    self.saw_bypassed.store(true, Ordering::SeqCst);
                }
            }
        }

        let (tx, rx) = unbounded();
        let backend = EchoBackend::new(tx.clone(), false, false);
        let state = Arc::new(RwLock::new(AppState::default()));
        let dsp = Arc::new(DspEngine::new());
        let (pump_stop, pump) = start_pump(Arc::clone(&dsp));
        let notifier = Arc::new(LockingNotifier {
            state: Arc::clone(&state),
            saw_bypassed: AtomicBool::new(false),
        });
        let sup = ConnectionSupervisor::spawn(
            Arc::clone(&state),
            dsp,
            rx,
            tx.clone(),
            backend.clone(),
            notifier.clone(),
        );

        sleep_ms(300);
        state.write().enabled = false;
        let _ = tx.send(SupervisorMsg::StateUpdated);
        let mut done = false;
        for _ in 0..40 {
            if notifier.saw_bypassed.load(Ordering::SeqCst) {
                done = true;
                break;
            }
            sleep_ms(50);
        }
        // On failure the supervisor thread is stuck, so do not join it
        assert!(done, "supervisor hung while switching EQ off");
        // Read before Shutdown, which always calls stop_session too
        let stops = backend.stops();
        let _ = tx.send(SupervisorMsg::Shutdown);
        sup.join().unwrap();
        pump_stop.store(true, Ordering::Relaxed);
        pump.join().unwrap();
        assert_eq!(stops, 1, "EQ off must release the session");
    }

    #[test]
    fn active_device_disappearing_reconnects_once_to_new_default() {
        let h = Harness::start(true, false);
        sleep_ms(300);
        h.backend
            .set_world(vec![mock_device(101, "DeviceB", DeviceTransport::Usb)], "DeviceB");
        h.hal(HAL_DEVICES_CHANGED);
        h.hal(HAL_DEFAULT_OUTPUT_CHANGED);
        sleep_ms(700);
        let (starts, stops) = (h.backend.starts(), h.backend.stops());
        let uids = h.backend.started_uids.lock().clone();
        h.finish();
        assert_eq!((starts, stops), (2, 1), "exactly one reconnect expected");
        assert_eq!(uids, vec!["DeviceA".to_string(), "DeviceB".to_string()]);
    }

    #[test]
    fn same_uid_with_new_id_reconnects_once() {
        let h = Harness::start(true, false);
        sleep_ms(300);
        h.backend.set_world(
            vec![
                mock_device(200, "DeviceA", DeviceTransport::BuiltIn),
                mock_device(101, "DeviceB", DeviceTransport::Usb),
            ],
            "DeviceA",
        );
        h.hal(HAL_DEVICES_CHANGED);
        sleep_ms(700);
        let (starts, stops) = (h.backend.starts(), h.backend.stops());
        h.finish();
        assert_eq!((starts, stops), (2, 1), "a new device id for the same uid is a real change");
    }

    #[test]
    fn paused_audio_never_disconnects_active_session() {
        struct PausedMockBackend {
            stop_calls: AtomicUsize,
            devices: Vec<DeviceInfo>,
        }
        impl AudioBackend for PausedMockBackend {
            fn list_devices(&self) -> Vec<DeviceInfo> {
                self.devices.clone()
            }
            fn get_default_uid(&self) -> String {
                self.devices[0].uid.clone()
            }
            fn set_default_uid(&self, _uid: &str) -> Result<(), i32> {
                Ok(())
            }
            fn start_session(&self, _uid: &str, _dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32> {
                Ok((48000.0, 100))
            }
            fn stop_session(&self) {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
            }
            fn any_other_process_active(&self) -> bool {
                true
            }
        }

        struct RecordingNotifier {
            statuses: parking_lot::Mutex<Vec<ConnectionStatus>>,
        }
        impl UiNotifier for RecordingNotifier {
            fn on_status_and_devices(&self, s: &ConnectionStatus, _d: &[DeviceInfo], _sc: bool) {
                self.statuses.lock().push(s.clone());
            }
        }

        let state = Arc::new(RwLock::new(AppState::default()));
        let dsp = Arc::new(DspEngine::new());
        let backend = Arc::new(PausedMockBackend {
            stop_calls: AtomicUsize::new(0),
            devices: vec![DeviceInfo {
                id: 100,
                uid: "BuiltInSpeakerDevice".to_string(),
                name: "Test Speakers".to_string(),
                transport: DeviceTransport::BuiltIn,
                sample_rate: 48000.0,
                output_channels: 2,
                is_alive: true,
                is_default: true,
                hardware_volume: Some(0.5),
                is_muted: false,
                can_mute: true,
                is_headphones: false,
            }],
        });
        let notifier = Arc::new(RecordingNotifier {
            statuses: parking_lot::Mutex::new(Vec::new()),
        });
        let (tx, rx) = unbounded();

        let dsp_pump = Arc::clone(&dsp);
        let pump_stop = Arc::new(AtomicBool::new(false));
        let pump_stop_clone = Arc::clone(&pump_stop);
        let emit_non_zero = Arc::new(AtomicBool::new(false));
        let emit_non_zero_clone = Arc::clone(&emit_non_zero);

        let pump = std::thread::spawn(move || {
            let mut in_buf = [0.0f32; 512];
            let mut out_l = [0.0f32; 256];
            let mut out_r = [0.0f32; 256];
            while !pump_stop_clone.load(Ordering::Relaxed) {
                let amp = if emit_non_zero_clone.load(Ordering::Relaxed) {
                    0.25f32
                } else {
                    0.0f32
                };
                in_buf.fill(amp);
                unsafe {
                    dsp_pump.push_tap_input(in_buf.as_ptr(), in_buf.as_ptr().add(1), 2, 256, 48000.0);
                    dsp_pump.render_output_planar(out_l.as_mut_ptr(), out_r.as_mut_ptr(), 256, 48000.0);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let state_c = Arc::clone(&state);
        let dsp_c = Arc::clone(&dsp);
        let rx_c = rx;
        let tx_c = tx.clone();
        let backend_c: Arc<dyn AudioBackend> = backend.clone();
        let notifier_c: Arc<dyn UiNotifier> = notifier.clone();
        let handle = std::thread::spawn(move || {
            run_supervisor_loop_with_interval(
                state_c,
                dsp_c,
                rx_c,
                tx_c,
                backend_c,
                notifier_c,
                Duration::from_millis(80),
            );
        });

        // 1. Wait through >4 silent checks while never having seen non-zero audio. A busy machine runs them late, so
        // this waits for the banner itself and not for a fixed time.
        let saw_banner = || {
            notifier
                .statuses
                .lock()
                .iter()
                .any(|s| matches!(s, ConnectionStatus::PermissionRequired { .. }))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !saw_banner() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            backend.stop_calls.load(Ordering::SeqCst),
            0,
            "silent audio must never stop the active tap session"
        );
        assert!(saw_banner(), "expected non-destructive PermissionRequired banner before any non-zero audio");

        // 2. Now emit non-zero audio briefly so permission is confirmed, then pause back to silence
        emit_non_zero.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(120));
        emit_non_zero.store(false, Ordering::Relaxed);
        notifier.statuses.lock().clear();
        std::thread::sleep(Duration::from_millis(320));

        assert_eq!(
            backend.stop_calls.load(Ordering::SeqCst),
            0,
            "paused audio after active playback must not stop tap"
        );
        let statuses = notifier.statuses.lock();
        assert!(
            statuses
                .iter()
                .all(|s| matches!(s, ConnectionStatus::Connected { .. })),
            "paused playback must remain Connected, got: {:?}",
            *statuses
        );
        drop(statuses);

        pump_stop.store(true, Ordering::Relaxed);
        pump.join().unwrap();
        let _ = tx.send(SupervisorMsg::Shutdown);
        handle.join().unwrap();
    }

    /// Two devices, the second one (HDMI) without auto-select. The default output changes `lag_ms` after it was set.
    struct SwitchBackend {
        devices: parking_lot::Mutex<Vec<DeviceInfo>>,
        default_uid: parking_lot::Mutex<String>,
        pending: parking_lot::Mutex<Option<(String, Instant)>>,
        lag_ms: u64,
        started: parking_lot::Mutex<Vec<String>>,
        fail_starts: AtomicUsize,
        others_play: AtomicBool,
    }
    impl AudioBackend for SwitchBackend {
        fn list_devices(&self) -> Vec<DeviceInfo> {
            self.devices.lock().clone()
        }
        fn get_default_uid(&self) -> String {
            let mut pending = self.pending.lock();
            if let Some((uid, _)) = pending.take_if(|(_, at)| Instant::now() >= *at) {
                *self.default_uid.lock() = uid;
            }
            self.default_uid.lock().clone()
        }
        fn set_default_uid(&self, uid: &str) -> Result<(), i32> {
            *self.pending.lock() = Some((uid.to_string(), Instant::now() + Duration::from_millis(self.lag_ms)));
            Ok(())
        }
        fn start_session(&self, uid: &str, _dsp: &Arc<DspEngine>) -> Result<(f64, u32), i32> {
            self.started.lock().push(uid.to_string());
            if self.fail_starts.load(Ordering::SeqCst) > 0 {
                self.fail_starts.fetch_sub(1, Ordering::SeqCst);
                return Err(-1);
            }
            Ok((48000.0, 100))
        }
        fn stop_session(&self) {}
        fn any_other_process_active(&self) -> bool {
            self.others_play.load(Ordering::SeqCst)
        }
    }

    struct SwitchRig {
        backend: Arc<SwitchBackend>,
        state: Arc<RwLock<AppState>>,
        tx: Sender<SupervisorMsg>,
        tap_on: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }
    impl SwitchRig {
        fn start(lag_ms: u64, health: Duration) -> Self {
            let backend = Arc::new(SwitchBackend {
                devices: parking_lot::Mutex::new(vec![
                    mock_device(100, "Speakers", DeviceTransport::BuiltIn),
                    mock_device(101, "TV", DeviceTransport::Hdmi),
                ]),
                default_uid: parking_lot::Mutex::new("Speakers".to_string()),
                pending: parking_lot::Mutex::new(None),
                lag_ms,
                started: parking_lot::Mutex::new(Vec::new()),
                fail_starts: AtomicUsize::new(0),
                others_play: AtomicBool::new(false),
            });
            let state = Arc::new(RwLock::new(AppState {
                presets: crate::storage::factory_presets(),
                ..AppState::default()
            }));
            let dsp = Arc::new(DspEngine::new());
            let (tx, rx) = unbounded();
            let tap_on = Arc::new(AtomicBool::new(true));
            let stop = Arc::new(AtomicBool::new(false));
            let (d, t, s) = (Arc::clone(&dsp), Arc::clone(&tap_on), Arc::clone(&stop));
            let pump = std::thread::spawn(move || {
                let input = [0.1f32; 256];
                let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
                while !s.load(Ordering::Relaxed) {
                    unsafe {
                        if t.load(Ordering::Relaxed) {
                            d.push_tap_input(input.as_ptr(), input.as_ptr(), 1, 256, 48000.0);
                        }
                        d.render_output_planar(l.as_mut_ptr(), r.as_mut_ptr(), 256, 48000.0);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let (st, b, tx2) = (Arc::clone(&state), backend.clone(), tx.clone());
            let sup = std::thread::spawn(move || {
                let log = Arc::new(StatusLog { statuses: parking_lot::Mutex::new(Vec::new()) });
                run_supervisor_loop_with_interval(st, dsp, rx, tx2, b, log, health);
            });
            sleep_ms(200);
            Self { backend, state, tx, tap_on, stop, threads: vec![pump, sup] }
        }
        fn send(&self, msg: SupervisorMsg) {
            self.tx.send(msg).unwrap();
        }
        fn hal(&self, kind: u32, device_id: u32) {
            self.send(SupervisorMsg::HalEvent { kind, device_id });
        }
        fn select(&self, uid: &str) {
            self.send(SupervisorMsg::UserSelectDevice { uid: uid.to_string() });
        }
        fn off_and_on(&self) {
            for on in [false, true] {
                self.state.write().enabled = on;
                self.send(SupervisorMsg::StateUpdated);
                sleep_ms(100);
            }
        }
        fn started(&self) -> Vec<String> {
            self.backend.started.lock().clone()
        }
        fn finish(self) {
            self.send(SupervisorMsg::Shutdown);
            self.stop.store(true, Ordering::Relaxed);
            for t in self.threads {
                t.join().unwrap();
            }
        }
    }
    const HEALTH: Duration = Duration::from_secs(2);

    #[test]
    fn chosen_device_without_auto_select_survives_sleep_and_off_on() {
        let r = SwitchRig::start(0, HEALTH);
        r.select("TV");
        sleep_ms(500);
        r.off_and_on();
        r.hal(HAL_WILL_SLEEP, 0);
        r.hal(HAL_DID_WAKE, 0);
        sleep_ms(900);
        let started = r.started();
        r.finish();
        assert_eq!(started, ["Speakers", "TV", "TV", "TV"]);
    }

    #[test]
    fn chosen_device_survives_a_failed_start() {
        let r = SwitchRig::start(0, HEALTH);
        r.backend.fail_starts.store(1, Ordering::SeqCst);
        r.select("TV");
        sleep_ms(600);
        let started = r.started();
        r.finish();
        assert_eq!(started, ["Speakers", "TV", "TV"]);
    }

    #[test]
    fn choice_ends_when_another_default_is_set_in_macos() {
        let r = SwitchRig::start(0, HEALTH);
        r.select("TV");
        sleep_ms(2200); // past SWITCH_GRACE
        *r.backend.default_uid.lock() = "Speakers".to_string();
        r.hal(HAL_DEFAULT_OUTPUT_CHANGED, 0);
        sleep_ms(400);
        // No longer chosen, so the rule for devices without auto-select applies again
        *r.backend.default_uid.lock() = "TV".to_string();
        r.hal(HAL_DEFAULT_OUTPUT_CHANGED, 0);
        sleep_ms(400);
        let started = r.started();
        r.finish();
        assert_eq!(started, ["Speakers", "TV", "Speakers", "Speakers"]);
    }

    #[test]
    fn slow_default_change_connects_the_chosen_device_once() {
        for lag in [200, 700] {
            let r = SwitchRig::start(lag, HEALTH);
            r.select("TV");
            sleep_ms(lag + 10);
            r.hal(HAL_DEFAULT_OUTPUT_CHANGED, 0);
            sleep_ms(700);
            let started = r.started();
            r.finish();
            assert_eq!(started[..2], ["Speakers", "TV"], "lag {lag}");
            assert!(started[2..].iter().all(|u| u == "TV") && started.len() <= 3, "lag {lag}: {started:?}");
        }
    }

    #[test]
    fn a_device_change_in_the_suppressed_time_is_not_lost() {
        let r = SwitchRig::start(0, HEALTH);
        r.select("TV");
        sleep_ms(200); // connected, HAL events still ignored
        r.backend.devices.lock().pop();
        *r.backend.default_uid.lock() = "Speakers".to_string();
        r.hal(HAL_DEVICES_CHANGED, 0);
        sleep_ms(600);
        let started = r.started();
        r.finish();
        assert_eq!(started, ["Speakers", "TV", "Speakers"]);
    }

    #[test]
    fn linked_preset_applies_per_connection_and_keeps_edits_on_reconnect() {
        let r = SwitchRig::start(0, HEALTH);
        r.state.write().device_policies.get_mut("TV").unwrap().linked_preset_id = Some("factory-rock".to_string());
        r.select("TV");
        sleep_ms(500);
        assert_eq!(r.state.read().working_advanced.bands[0], 4.0, "applied when the device is connected");
        r.state.write().working_advanced.bands[0] = 9.0;
        r.off_and_on();
        r.send(SupervisorMsg::ReconnectNow);
        sleep_ms(200);
        assert_eq!(r.state.read().working_advanced.bands[0], 9.0, "a reconnect keeps the edits");
        // Unplugged and plugged in again
        let tv = r.backend.devices.lock().pop().unwrap();
        r.hal(HAL_DEVICES_CHANGED, 0);
        sleep_ms(30);
        r.backend.devices.lock().push(tv);
        r.hal(HAL_DEVICES_CHANGED, 0);
        sleep_ms(400);
        let band = r.state.read().working_advanced.bands[0];
        r.finish();
        assert_eq!(band, 4.0, "applied again after the device came back");
    }

    #[test]
    fn each_device_keeps_its_own_effects() {
        let r = SwitchRig::start(0, HEALTH);
        let set = |space: &str, night: &str| {
            let mut st = r.state.write();
            st.spatial_enabled = true;
            st.spatial_space = space.to_string();
            st.night_mode = night.to_string();
        };
        let get = || {
            let st = r.state.read();
            (st.spatial_enabled, st.spatial_space.clone(), st.night_mode.clone())
        };
        let on = |space: &str, night: &str| (true, space.to_string(), night.to_string());
        set("surround", "off");
        r.select("TV");
        sleep_ms(500);
        assert_eq!(get(), on("surround", "off"), "a device without its own effects starts with the current ones");
        set("studio", "high");
        r.off_and_on();
        r.send(SupervisorMsg::ReconnectNow);
        sleep_ms(200);
        assert_eq!(get(), on("studio", "high"), "a reconnect changes nothing");
        r.select("Speakers");
        sleep_ms(500);
        let back = get();
        r.select("TV");
        sleep_ms(500);
        let again = get();
        r.finish();
        assert_eq!(back, on("surround", "off"));
        assert_eq!(again, on("studio", "high"));
    }

    #[test]
    fn lowering_the_hardware_volume_ends_the_boost() {
        let r = SwitchRig::start(0, HEALTH);
        r.backend.devices.lock()[0].hardware_volume = Some(1.0);
        let gain = |r: &SwitchRig| r.state.read().device_policies["Speakers"].digital_gain;
        r.state.write().device_policies.get_mut("Speakers").unwrap().digital_gain = 1.5;
        r.hal(HAL_VOLUME_CHANGED, 100);
        sleep_ms(300);
        assert_eq!(gain(&r), 1.5, "at full volume the boost stays");
        r.backend.devices.lock()[0].hardware_volume = Some(0.5);
        r.hal(HAL_VOLUME_CHANGED, 100);
        // a busy machine can be late: wait for the result, not for a fixed time
        let deadline = Instant::now() + Duration::from_secs(5);
        while gain(&r) != 1.0 && Instant::now() < deadline {
            sleep_ms(20);
        }
        let (g, started) = (gain(&r), r.started());
        r.finish();
        assert_eq!(g, 1.0);
        assert_eq!(started.len(), 1, "a volume change must not reconnect");
    }

    #[test]
    fn stalled_tap_restarts_a_limited_number_of_times_and_only_while_others_play() {
        let r = SwitchRig::start(0, Duration::from_millis(80));
        sleep_ms(400);
        r.tap_on.store(false, Ordering::Relaxed);
        sleep_ms(600);
        assert_eq!(r.started().len(), 1, "a resting tap is normal while nothing plays");
        r.backend.others_play.store(true, Ordering::SeqCst);
        sleep_ms(4500);
        let stalled = r.started().len();
        r.finish();
        assert_eq!(stalled, 1 + MAX_TAP_RESTARTS as usize);
    }
}
