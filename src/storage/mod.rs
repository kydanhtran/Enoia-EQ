use crate::models::{
    default_expert_bands, AdvancedGains, AppState, BasicGains, EqMode, Preset,
};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(not(test))]
pub fn state_file_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("Library/Application Support/local.enoia.eq/state.json")
}

// Tests must never touch the user's real settings file.
#[cfg(test)]
pub fn state_file_path() -> PathBuf {
    std::env::temp_dir()
        .join(format!("enoia-eq-test-{}", std::process::id()))
        .join("state.json")
}

pub fn factory_presets() -> Vec<Preset> {
    let adv = |id: &str, name: &str, global: f64, bands: [f64; 10]| Preset {
        id: id.to_string(),
        name: name.to_string(),
        mode: EqMode::Advanced,
        is_factory: true,
        basic: BasicGains::default(),
        advanced: AdvancedGains { global, bands },
        expert_global: 0.0,
        expert_bands: default_expert_bands(),
    };

    vec![
        adv("factory-flat", "Flat", 0.0, [0.0; 10]),
        adv(
            "factory-bass-boost",
            "Bass Boost",
            -2.0,
            [6.5, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
        ),
        adv(
            "factory-vocal",
            "Vocal & Podcast",
            -1.0,
            [-3.5, -2.0, -0.5, 1.5, 3.0, 4.0, 3.5, 2.0, 0.5, -1.0],
        ),
        adv(
            "factory-acoustic",
            "Acoustic",
            -1.0,
            [2.5, 2.0, 1.0, 0.5, 1.5, 2.0, 2.5, 3.0, 2.5, 1.5],
        ),
        adv(
            "factory-electronic",
            "Electronic",
            -2.0,
            [5.0, 4.0, 1.5, 0.0, -1.5, 1.0, 0.5, 2.0, 4.0, 4.5],
        ),
        adv(
            "factory-rock",
            "Rock",
            -1.5,
            [4.0, 3.0, 1.5, -0.5, -1.5, 0.5, 2.5, 3.5, 3.5, 2.5],
        ),
        adv(
            "factory-classical",
            "Classical",
            -0.5,
            [3.0, 2.0, 1.0, 0.0, -0.5, 0.0, 1.5, 2.5, 3.0, 2.5],
        ),
        adv(
            "factory-loudness",
            "Late Night / Loudness",
            -2.5,
            [5.5, 4.0, 2.0, 0.0, -1.0, 0.0, 1.0, 2.5, 4.0, 4.5],
        ),
        Preset {
            id: "factory-basic-flat".to_string(),
            name: "Flat (3-Band)".to_string(),
            mode: EqMode::Basic,
            is_factory: true,
            basic: BasicGains::default(),
            advanced: AdvancedGains::default(),
            expert_global: 0.0,
            expert_bands: default_expert_bands(),
        },
        Preset {
            id: "factory-expert-ref".to_string(),
            name: "Studio Reference (10-Band Parametric)".to_string(),
            mode: EqMode::Expert,
            is_factory: true,
            basic: BasicGains::default(),
            advanced: AdvancedGains::default(),
            expert_global: 0.0,
            expert_bands: default_expert_bands(),
        },
    ]
}

pub fn apply_preset_to_working(state: &mut AppState, preset_id: &str) -> bool {
    let Some(preset) = state.presets.iter().find(|p| p.id == preset_id).cloned() else {
        return false;
    };
    state.active_mode = preset.mode;
    match preset.mode {
        EqMode::Basic => {
            state.selected_preset_ids.basic = Some(preset.id.clone());
            state.working_basic = preset.basic;
        }
        EqMode::Advanced => {
            state.selected_preset_ids.advanced = Some(preset.id.clone());
            state.working_advanced = preset.advanced;
        }
        EqMode::Expert => {
            state.selected_preset_ids.expert = Some(preset.id.clone());
            state.working_expert_global = preset.expert_global;
            state.working_expert_bands = preset.expert_bands;
        }
    }
    true
}

/// Reads the settings. A file that cannot be read or parsed is moved aside, never overwritten.
fn read_state_file(path: &Path) -> AppState {
    let reason = match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<AppState>(&bytes) {
            Ok(mut state) => {
                state.spatial_amount = state.spatial_amount.clamp(0.0, 100.0);
                return state;
            }
            Err(err) => err.to_string(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return AppState::default(),
        Err(err) => err.to_string(),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let aside = path.with_file_name(format!("state.unreadable-{stamp}.json"));
    eprintln!("Settings not readable ({reason}); kept as {}", aside.display());
    let _ = fs::rename(path, &aside);
    AppState::default()
}

pub fn load_or_init_state() -> AppState {
    let mut state = read_state_file(&state_file_path());

    // Ensure all factory presets are present. A factory preset already in the file keeps its
    // settings and takes the current name, so renamed factory presets reach existing users.
    for fp in factory_presets() {
        match state.presets.iter_mut().find(|p| p.id == fp.id) {
            Some(existing) => {
                if existing.is_factory {
                    existing.name = fp.name;
                }
            }
            None => state.presets.push(fp),
        }
    }

    state
}

// Several threads save through one shared `.json.tmp`. Lock order: state first, then this.
static SAVE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

pub fn save_state(state: &AppState) -> Result<(), String> {
    let _guard = SAVE_LOCK.lock();
    let path = state_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(state).map_err(|e| format!("serialize failed: {e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("write tmp failed: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_path_is_isolated_from_real_settings() {
        let p = state_file_path();
        assert!(p.starts_with(std::env::temp_dir()));
        assert!(!p.to_string_lossy().contains("Library/Application Support"));
    }

    use crate::models::DevicePolicy;
    use serde_json::{json, Value};

    const NEW_KEYS: [&str; 8] = ["popoverMode", "alwaysOnTop", "spatialEnabled", "spatialSpace", "spatialAmount", "clearVoice", "nightMode", "effectsDevice"];

    fn strip_new_keys(v: &mut Value) {
        for k in NEW_KEYS {
            v.as_object_mut().unwrap().remove(k);
        }
    }

    fn user_state() -> AppState {
        let mut st = AppState::default();
        st.theme = "dark".to_string();
        st.presets = factory_presets();
        let mut mine = st.presets[1].clone();
        mine.id = "user-1".to_string();
        mine.name = "Mine".to_string();
        mine.is_factory = false;
        st.presets.push(mine);
        st.device_policies.insert(
            "uid-1".to_string(),
            DevicePolicy {
                uid: "uid-1".to_string(),
                name: "Loa".to_string(),
                auto_select: true,
                linked_preset_id: Some("user-1".to_string()),
                digital_gain: -3.0,
                effects: None,
            },
        );
        st
    }

    #[test]
    fn old_file_without_new_keys_loads_and_round_trips() {
        let mut original = serde_json::to_value(user_state()).unwrap();
        strip_new_keys(&mut original);
        let loaded: AppState = serde_json::from_value(original.clone()).expect("old file loads");
        assert_eq!(loaded.theme, "dark");
        assert!(!loaded.popover_mode && !loaded.always_on_top && loaded.clear_voice == "off" && loaded.night_mode == "off");
        assert!(loaded.presets.iter().any(|p| p.id == "user-1"));
        assert_eq!(loaded.device_policies["uid-1"].digital_gain, -3.0);
        let mut again = serde_json::to_value(&loaded).unwrap();
        strip_new_keys(&mut again);
        assert_eq!(again, original);
    }

    #[test]
    fn spatial_settings_round_trip_and_wrong_values_do_not_break_the_file() {
        let mut st = AppState::default();
        assert!(!st.spatial_enabled && st.spatial_space == "studio" && st.spatial_amount == 50.0);
        st.spatial_enabled = true;
        st.spatial_space = "cathedral".to_string();
        st.spatial_amount = 20.0;
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["spatialEnabled"], json!(true));
        assert_eq!(v["spatialSpace"], json!("cathedral"));
        assert_eq!(v["spatialAmount"], json!(20.0));
        let back: AppState = serde_json::from_value(v.clone()).unwrap();
        assert!(back.spatial_enabled && back.spatial_space == "cathedral" && back.spatial_amount == 20.0);
        // an unknown space is just a string: the file loads, and the engine uses Studio
        let mut odd = v;
        odd["spatialSpace"] = json!("somewhere new");
        odd["spatialAmount"] = json!(500.0);
        let loaded: AppState = serde_json::from_value(odd).expect("a strange space must not move the file aside");
        assert_eq!(crate::dsp::spatial::space_index(&loaded.spatial_space), 0);
        let chain = crate::dsp::compile_chain(&loaded, 48000.0, 1.0, true, 0);
        let studio = crate::dsp::compile_chain(&AppState { spatial_enabled: true, spatial_amount: 100.0, ..AppState::default() }, 48000.0, 1.0, true, 0);
        assert_eq!(format!("{:?}", chain.spatial), format!("{:?}", studio.spatial), "unknown space or Amount 500 differs from Studio at 100");
    }

    #[test]
    fn spatial_amount_in_a_file_is_limited_on_load() {
        let dir = std::env::temp_dir().join(format!("enoia-eq-test-amount-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, br#"{"spatialAmount": 500.0}"#).unwrap();
        assert_eq!(read_state_file(&path).spatial_amount, 100.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_gain_is_on_for_new_users_and_a_saved_choice_stays() {
        assert!(AppState::default().auto_gain_compensate);
        let fresh: AppState = serde_json::from_str("{}").unwrap();
        assert!(fresh.auto_gain_compensate, "no file or no key: on");
        let off: AppState = serde_json::from_str(r#"{"autoGainCompensate": false}"#).unwrap();
        assert!(!off.auto_gain_compensate, "a file that says off stays off");
        let on: AppState = serde_json::from_str(r#"{"autoGainCompensate": true}"#).unwrap();
        assert!(on.auto_gain_compensate);
    }

    /// Keys that no longer exist (or never did) in a settings file are ignored, and are gone after the next save.
    /// The one retired key of an older version cannot be named here without naming the product it came from; serde
    /// treats every unknown key the same way, so a made-up key stands for it.
    #[test]
    fn unknown_keys_in_a_settings_file_are_ignored_and_dropped_on_save() {
        let mut v = serde_json::to_value(AppState::default()).unwrap();
        v["someRetiredFlag"] = json!(true);
        v["anotherOldKey"] = json!({"nested": [1, 2, 3]});
        v["theme"] = json!("dark");
        let loaded: AppState = serde_json::from_value(v).expect("unknown keys must not move the file aside");
        assert_eq!(loaded.theme, "dark");
        let saved = serde_json::to_value(&loaded).unwrap();
        assert!(saved.get("someRetiredFlag").is_none() && saved.get("anotherOldKey").is_none());
    }

    #[test]
    fn empty_object_is_defaults_and_auto_theme_survives() {
        let loaded: AppState = serde_json::from_str("{}").unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(AppState::default()).unwrap()
        );
        assert_eq!(loaded.theme, "light");
        let mut st = AppState::default();
        st.theme = "auto".to_string();
        st.popover_mode = true;
        st.always_on_top = true;
        let back: AppState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back.theme, "auto");
        assert!(back.popover_mode && back.always_on_top);
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["popoverMode"], json!(true));
        assert_eq!(v["alwaysOnTop"], json!(true));
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("enoia-eq-readstate-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn broken_file_is_moved_aside_with_identical_bytes() {
        let dir = scratch_dir("broken");
        let path = dir.join("state.json");
        let bytes = b"{ \"theme\": \"dark\", \"presets\": 12 ".to_vec(); // truncated and wrong
        fs::write(&path, &bytes).unwrap();
        let st = read_state_file(&path);
        assert_eq!(st.theme, "light"); // defaults
        assert!(!path.exists(), "the broken file must not be left to be overwritten");
        let aside: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(aside[0].starts_with("state.unreadable-") && aside[0].ends_with(".json"));
        assert_eq!(fs::read(dir.join(&aside[0])).unwrap(), bytes);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_type_field_is_also_moved_aside() {
        let dir = scratch_dir("wrongtype");
        let path = dir.join("state.json");
        fs::write(&path, br#"{"enabled": "yes"}"#).unwrap();
        let _ = read_state_file(&path);
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_defaults_and_leaves_folder_empty() {
        let dir = scratch_dir("missing");
        let st = read_state_file(&dir.join("state.json"));
        assert_eq!(st.theme, "light");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn good_file_is_read_in_place() {
        let dir = scratch_dir("good");
        let path = dir.join("state.json");
        fs::write(&path, serde_json::to_vec(&user_state()).unwrap()).unwrap();
        let st = read_state_file(&path);
        assert_eq!(st.theme, "dark");
        assert!(path.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
