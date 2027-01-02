use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const ADVANCED_FREQUENCIES: [f64; 10] = [
    32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

pub const BASIC_BASS_FREQ: f64 = 80.0;
pub const BASIC_MID_FREQ: f64 = 1000.0;
pub const BASIC_TREBLE_FREQ: f64 = 10000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EqMode {
    Basic,
    Advanced,
    Expert,
}

impl Default for EqMode {
    fn default() -> Self {
        Self::Advanced
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BandwidthUnit {
    Octaves,
    Q,
}

impl Default for BandwidthUnit {
    fn default() -> Self {
        Self::Octaves
    }
}

/// Filter types matching AVAudioUnitEQFilterType (0..=10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FilterType {
    Peaking = 0,
    LowPass = 1,
    HighPass = 2,
    ResonantLowPass = 3,
    ResonantHighPass = 4,
    BandPass = 5,
    Notch = 6,
    LowShelf = 7,
    HighShelf = 8,
    ResonantLowShelf = 9,
    ResonantHighShelf = 10,
}

impl FilterType {
    pub fn uses_gain(self) -> bool {
        matches!(
            self,
            Self::Peaking
                | Self::LowShelf
                | Self::HighShelf
                | Self::ResonantLowShelf
                | Self::ResonantHighShelf
        )
    }

    #[allow(dead_code)]
    pub fn uses_bandwidth(self) -> bool {
        !matches!(self, Self::LowPass | Self::HighPass | Self::LowShelf | Self::HighShelf)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BasicGains {
    pub bass: f64,
    pub mid: f64,
    pub treble: f64,
}

impl BasicGains {
    pub fn limited(self, max: f64) -> Self {
        let f = |v: f64| v.clamp(-max, max);
        Self { bass: f(self.bass), mid: f(self.mid), treble: f(self.treble) }
    }
}

impl Default for BasicGains {
    fn default() -> Self {
        Self {
            bass: 0.0,
            mid: 0.0,
            treble: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvancedGains {
    pub global: f64,
    pub bands: [f64; 10],
}

impl AdvancedGains {
    /// Limits the bands to `max`; the total gain always reaches 24 dB.
    pub fn limited(self, max: f64) -> Self {
        Self { global: self.global.clamp(-24.0, 24.0), bands: self.bands.map(|v| v.clamp(-max, max)) }
    }
}

impl Default for AdvancedGains {
    fn default() -> Self {
        Self {
            global: 0.0,
            bands: [0.0; 10],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParametricBand {
    pub id: String,
    pub frequency: f64,
    pub gain: f64,
    pub bandwidth_oct: f64,
    pub filter_type: FilterType,
    pub bypass: bool,
}

/// At most 32 bands, every value inside its range.
pub fn limited_bands(bands: Vec<ParametricBand>) -> Vec<ParametricBand> {
    bands
        .into_iter()
        .take(32)
        .map(|mut b| {
            b.frequency = b.frequency.clamp(20.0, 20000.0);
            b.gain = b.gain.clamp(-24.0, 24.0);
            b.bandwidth_oct = b.bandwidth_oct.clamp(0.05, 5.0);
            b
        })
        .collect()
}

impl ParametricBand {
    pub fn q_from_bw(bw_oct: f64) -> f64 {
        let bw = bw_oct.clamp(0.05, 5.0);
        let half = (std::f64::consts::LN_2 / 2.0) * bw;
        let q = 1.0 / (2.0 * half.sinh());
        q.clamp(0.05, 24.0)
    }

    #[allow(dead_code)]
    pub fn bw_from_q(q: f64) -> f64 {
        let q_clamped = q.clamp(0.05, 24.0);
        let bw = (2.0 / std::f64::consts::LN_2) * (1.0 / (2.0 * q_clamped)).asinh();
        bw.clamp(0.05, 5.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub mode: EqMode,
    pub is_factory: bool,
    pub basic: BasicGains,
    pub advanced: AdvancedGains,
    pub expert_global: f64,
    pub expert_bands: Vec<ParametricBand>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceTransport {
    BuiltIn,
    Bluetooth,
    DisplayPort,
    Hdmi,
    Usb,
    AirPlay,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub id: u32,
    pub uid: String,
    pub name: String,
    pub transport: DeviceTransport,
    pub sample_rate: f64,
    pub output_channels: u32,
    pub is_alive: bool,
    pub is_default: bool,
    pub hardware_volume: Option<f32>,
    pub is_muted: bool,
    /// The device has a mute switch that apps can set. Many HDMI and Bluetooth outputs have none.
    #[serde(default)]
    pub can_mute: bool,
    /// Headphones or earphones (stream terminal type, data source, or Bluetooth); everything else counts as speakers.
    #[serde(default)]
    pub is_headphones: bool,
}

/// The effects that are remembered for each output device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Effects {
    pub spatial_enabled: bool,
    pub spatial_space: String,
    pub spatial_amount: f64,
    pub clear_voice: String,
    pub night_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePolicy {
    pub uid: String,
    pub name: String,
    pub auto_select: bool,
    pub linked_preset_id: Option<String>,
    pub digital_gain: f32,
    /// Effects as they were when this device was last in use; none for a device that never had its turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<Effects>,
}

impl Default for DevicePolicy {
    fn default() -> Self {
        Self {
            uid: String::new(),
            name: String::new(),
            auto_select: true,
            linked_preset_id: None,
            digital_gain: 1.0,
            effects: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ConnectionStatus {
    Connected {
        #[serde(rename = "deviceUid")]
        device_uid: String,
        #[serde(rename = "deviceName")]
        device_name: String,
        #[serde(rename = "sampleRate")]
        sample_rate: f64,
        #[serde(rename = "callbackHz")]
        callback_hz: f64,
    },
    Reconnecting {
        #[serde(rename = "targetName")]
        target_name: String,
        attempt: u32,
        reason: String,
    },
    Bypassed,
    PermissionRequired {
        detail: String,
    },
    NoOutputDevice,
    Error {
        detail: String,
    },
}

impl Default for ConnectionStatus {
    fn default() -> Self {
        Self::Reconnecting {
            target_name: "Starting up".to_string(),
            attempt: 0,
            reason: "Looking for audio devices".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedPresets {
    pub basic: Option<String>,
    pub advanced: Option<String>,
    pub expert: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppState {
    pub enabled: bool,
    /// "Before": the sound without the EQ, to compare. Sent to the page, never read back from the file.
    #[serde(skip_deserializing)]
    pub eq_before: bool,
    pub peak_limiter: bool,
    pub auto_gain_compensate: bool,
    pub master_preamp_db: f64,
    pub balance: f64,
    pub spectrum_enabled: bool,
    pub spectrum_diff: bool,
    pub bandwidth_unit: BandwidthUnit,
    pub theme: String,
    pub active_mode: EqMode,
    pub selected_preset_ids: SelectedPresets,
    pub working_basic: BasicGains,
    pub working_advanced: AdvancedGains,
    pub working_expert_global: f64,
    pub working_expert_bands: Vec<ParametricBand>,
    pub presets: Vec<Preset>,
    pub device_policies: HashMap<String, DevicePolicy>,
    /// Drop-down window under the menu bar icon instead of the normal window.
    pub popover_mode: bool,
    /// Keep the normal window above other windows.
    pub always_on_top: bool,
    /// Spatial Audio: one switch, one space (a tolerant string like `theme`), one Amount 0..=100. Global, not per preset.
    pub spatial_enabled: bool,
    pub spatial_space: String,
    pub spatial_amount: f64,
    /// Clear voice: "off", "low" or "high" (a tolerant string like `theme`).
    pub clear_voice: String,
    /// Night mode, same levels.
    pub night_mode: String,
    /// The device that the effects above belong to (see `switch_effects_to`).
    pub effects_device: Option<String>,
}

impl AppState {
    fn effects(&self) -> Effects {
        Effects {
            spatial_enabled: self.spatial_enabled,
            spatial_space: self.spatial_space.clone(),
            spatial_amount: self.spatial_amount,
            clear_voice: self.clear_voice.clone(),
            night_mode: self.night_mode.clone(),
        }
    }

    /// Another output device takes over: keeps the effects of the one before and brings back those of `uid`. A device
    /// without any starts with the current ones. True if something changed.
    pub fn switch_effects_to(&mut self, uid: &str) -> bool {
        if self.effects_device.as_deref() == Some(uid) {
            return false;
        }
        let current = self.effects();
        if let Some(p) = self.effects_device.as_ref().and_then(|d| self.device_policies.get_mut(d)) {
            p.effects = Some(current);
        }
        if let Some(e) = self.device_policies.get(uid).and_then(|p| p.effects.clone()) {
            self.spatial_enabled = e.spatial_enabled;
            self.spatial_space = e.spatial_space;
            self.spatial_amount = if e.spatial_amount.is_finite() { e.spatial_amount.clamp(0.0, 100.0) } else { 50.0 };
            self.clear_voice = e.clear_voice;
            self.night_mode = e.night_mode;
        }
        self.effects_device = Some(uid.to_string());
        true
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            enabled: true,
            eq_before: false,
            peak_limiter: true,
            auto_gain_compensate: true,
            master_preamp_db: 0.0,
            balance: 0.0,
            spectrum_enabled: true,
            spectrum_diff: true,
            bandwidth_unit: BandwidthUnit::Octaves,
            theme: "light".to_string(),
            active_mode: EqMode::Advanced,
            selected_preset_ids: SelectedPresets::default(),
            working_basic: BasicGains::default(),
            working_advanced: AdvancedGains::default(),
            working_expert_global: 0.0,
            working_expert_bands: default_expert_bands(),
            presets: Vec::new(),
            device_policies: HashMap::new(),
            popover_mode: false,
            always_on_top: false,
            spatial_enabled: false,
            spatial_space: "studio".to_string(),
            spatial_amount: 50.0,
            clear_voice: "off".to_string(),
            night_mode: "off".to_string(),
            effects_device: None,
        }
    }
}

pub fn default_expert_bands() -> Vec<ParametricBand> {
    ADVANCED_FREQUENCIES
        .iter()
        .enumerate()
        .map(|(i, &freq)| ParametricBand {
            id: format!("band-{}", i + 1),
            frequency: freq,
            gain: 0.0,
            bandwidth_oct: 1.0,
            filter_type: FilterType::Peaking,
            bypass: false,
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    pub pre_bins: Vec<f32>,
    pub post_bins: Vec<f32>,
    pub input_peak_db: f32,
    pub output_peak_db: f32,
    pub limiter_reduction_db: f32,
    pub callback_hz: f64,
    pub sample_rate: f64,
}
