use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use evdev::Key;
use serde::{Deserialize, Serialize};

fn default_hold_turbo_code() -> u16 {
    Key::BTN_EXTRA.code()
}
fn default_hold_turbo_speed() -> f64 {
    3.0
}
fn default_hold_slowmo_code() -> u16 {
    Key::BTN_SIDE.code()
}
fn default_hold_slowmo_speed() -> f64 {
    0.35
}
fn default_enable_numpad() -> bool {
    true
}
fn default_speed_step() -> f64 {
    0.25
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HotkeyBindings {
    pub toggle_code: u16,
    pub speed_down_code: u16,
    pub speed_up_code: u16,
    #[serde(default = "default_hold_turbo_code")]
    pub hold_turbo_code: u16,
    #[serde(default = "default_hold_turbo_speed")]
    pub hold_turbo_speed: f64,
    #[serde(default = "default_hold_slowmo_code")]
    pub hold_slowmo_code: u16,
    #[serde(default = "default_hold_slowmo_speed")]
    pub hold_slowmo_speed: f64,
    #[serde(default = "default_enable_numpad")]
    pub enable_numpad: bool,
    #[serde(default = "default_speed_step")]
    pub speed_step: f64,
}

impl Default for HotkeyBindings {
    fn default() -> Self {
        Self {
            toggle_code: Key::KEY_F5.code(),
            speed_down_code: Key::KEY_F6.code(),
            speed_up_code: Key::KEY_F7.code(),
            hold_turbo_code: default_hold_turbo_code(),
            hold_turbo_speed: default_hold_turbo_speed(),
            hold_slowmo_code: default_hold_slowmo_code(),
            hold_slowmo_speed: default_hold_slowmo_speed(),
            enable_numpad: default_enable_numpad(),
            speed_step: default_speed_step(),
        }
    }
}

impl HotkeyBindings {
    /// Clear duplicate non-zero keycodes so higher-priority hold bindings never silently
    /// shadow toggle / speed-step bindings when loading an older or hand-edited config.
    pub fn deduplicate(&mut self) {
        let mut seen = [0u16; 5];
        let mut count = 0usize;
        let fields = [
            &mut self.hold_turbo_code,
            &mut self.hold_slowmo_code,
            &mut self.toggle_code,
            &mut self.speed_up_code,
            &mut self.speed_down_code,
        ];
        for code in fields {
            if *code == 0 {
                continue;
            }
            if seen[..count].contains(code) {
                *code = 0;
            } else {
                seen[count] = *code;
                count += 1;
            }
        }
    }

    /// Bind Hold-to-Slow-Mo to `F13` and Hold-to-Turbo to `F14` for Steam Controller / Steam Deck
    /// back paddles mapped via Steam Input (leaving all game face buttons, bumpers, and triggers untouched).
    pub fn apply_steam_paddle_preset(&mut self) {
        self.hold_slowmo_code = Key::KEY_F13.code();
        self.hold_turbo_code = Key::KEY_F14.code();
        self.deduplicate();
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GameProfile {
    pub default_speed: f64,
    pub scale_sleep: bool,
    pub hook_realtime: bool,
    pub smooth_ramp: bool,
    pub smart_audio_bypass: bool,
    #[serde(default)]
    pub trap_rdtsc: bool,
}

impl Default for GameProfile {
    fn default() -> Self {
        Self {
            default_speed: 2.0,
            scale_sleep: false,
            hook_realtime: false,
            smooth_ramp: true,
            smart_audio_bypass: true,
            trap_rdtsc: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub always_on_top: bool,
    #[serde(default)]
    pub hotkeys: HotkeyBindings,
    #[serde(default)]
    pub defaults: GameProfile,
    #[serde(default)]
    pub profiles: HashMap<String, GameProfile>,
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("rustspeed/config.json");
            }
        }
        let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home).join(".config/rustspeed/config.json")
    }

    pub fn load_from(path: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("cannot read {}: {error}", path.display()),
                ));
            }
        };
        let mut cfg = serde_json::from_str::<Self>(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid configuration in {}: {error}", path.display()),
            )
        })?;
        cfg.hotkeys.deduplicate();
        Ok(cfg)
    }

    pub fn load() -> io::Result<Self> {
        Self::load_from(&Self::config_path())
    }

    /// Crash-atomic save via write-to-temp + `rename`.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
        if let Err(write_error) = fs::write(&tmp_path, &json) {
            let _ = fs::remove_file(&tmp_path);
            return Err(write_error);
        }
        if let Err(rename_error) = fs::rename(&tmp_path, path) {
            // A direct fallback write is not atomic, but preserves usability on filesystems
            // that do not permit renaming over an existing regular file.
            match fs::write(path, &json) {
                Ok(()) => Ok(()),
                Err(fallback_error) => {
                    let _ = fs::remove_file(&tmp_path);
                    Err(io::Error::new(
                        fallback_error.kind(),
                        format!(
                            "{fallback_error}; temporary-file rename also failed: {rename_error}"
                        ),
                    ))
                }
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&Self::config_path())
    }
}

/// Human-readable label for a Linux `evdev` key, mouse side button, or gamepad button (`0` = unbound).
pub fn key_name(code: u16) -> String {
    if code == 0 {
        return "None".to_string();
    }
    let k = Key::new(code);
    match k {
        Key::BTN_SIDE => "Mouse4".to_string(),
        Key::BTN_EXTRA => "Mouse5".to_string(),
        Key::BTN_MIDDLE => "MouseMid".to_string(),
        Key::BTN_SOUTH => "PadA".to_string(),
        Key::BTN_EAST => "PadB".to_string(),
        Key::BTN_NORTH => "PadY".to_string(),
        Key::BTN_WEST => "PadX".to_string(),
        Key::BTN_TL => "PadL1".to_string(),
        Key::BTN_TR => "PadR1".to_string(),
        Key::BTN_TL2 => "PadL2".to_string(),
        Key::BTN_TR2 => "PadR2".to_string(),
        Key::BTN_SELECT => "PadSelect".to_string(),
        Key::BTN_START => "PadStart".to_string(),
        Key::BTN_MODE => "PadGuide".to_string(),
        Key::BTN_THUMBL => "PadL3".to_string(),
        Key::BTN_THUMBR => "PadR3".to_string(),
        Key::BTN_GEAR_DOWN => "Left Grip (Paddle)".to_string(),
        Key::BTN_GEAR_UP => "Right Grip (Paddle)".to_string(),
        Key::BTN_TRIGGER_HAPPY1 => "Back Paddle 1".to_string(),
        Key::BTN_TRIGGER_HAPPY2 => "Back Paddle 2".to_string(),
        Key::BTN_TRIGGER_HAPPY3 => "Back Paddle 3".to_string(),
        Key::BTN_TRIGGER_HAPPY4 => "Back Paddle 4".to_string(),
        _ => {
            let raw = format!("{k:?}");
            raw.strip_prefix("KEY_")
                .or_else(|| raw.strip_prefix("BTN_"))
                .unwrap_or(&raw)
                .to_string()
        }
    }
}

/// Parse a human-readable key/paddle name (e.g. `"F13"`..`"F24"`, `"Left Grip (Paddle)"`,
/// `"BTN_GEAR_DOWN"`, `"Back Paddle 1"`..`"4"`, `"BTN_TRIGGER_HAPPY1"`..`"4"`) into its Linux
/// `evdev` keycode.
pub fn parse_key_code(name: &str) -> Option<u16> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Some(0);
    }
    let upper = trimmed.to_ascii_uppercase();
    match upper.as_str() {
        "BTN_GEAR_DOWN" | "GEAR_DOWN" | "LEFT GRIP" | "LEFT GRIP (PADDLE)" => {
            Some(Key::BTN_GEAR_DOWN.code())
        }
        "BTN_GEAR_UP" | "GEAR_UP" | "RIGHT GRIP" | "RIGHT GRIP (PADDLE)" => {
            Some(Key::BTN_GEAR_UP.code())
        }
        "BTN_TRIGGER_HAPPY1" | "TRIGGER_HAPPY1" | "BACK PADDLE 1" => {
            Some(Key::BTN_TRIGGER_HAPPY1.code())
        }
        "BTN_TRIGGER_HAPPY2" | "TRIGGER_HAPPY2" | "BACK PADDLE 2" => {
            Some(Key::BTN_TRIGGER_HAPPY2.code())
        }
        "BTN_TRIGGER_HAPPY3" | "TRIGGER_HAPPY3" | "BACK PADDLE 3" => {
            Some(Key::BTN_TRIGGER_HAPPY3.code())
        }
        "BTN_TRIGGER_HAPPY4" | "TRIGGER_HAPPY4" | "BACK PADDLE 4" => {
            Some(Key::BTN_TRIGGER_HAPPY4.code())
        }
        "F13" | "KEY_F13" => Some(Key::KEY_F13.code()),
        "F14" | "KEY_F14" => Some(Key::KEY_F14.code()),
        "F15" | "KEY_F15" => Some(Key::KEY_F15.code()),
        "F16" | "KEY_F16" => Some(Key::KEY_F16.code()),
        "F17" | "KEY_F17" => Some(Key::KEY_F17.code()),
        "F18" | "KEY_F18" => Some(Key::KEY_F18.code()),
        "F19" | "KEY_F19" => Some(Key::KEY_F19.code()),
        "F20" | "KEY_F20" => Some(Key::KEY_F20.code()),
        "F21" | "KEY_F21" => Some(Key::KEY_F21.code()),
        "F22" | "KEY_F22" => Some(Key::KEY_F22.code()),
        "F23" | "KEY_F23" => Some(Key::KEY_F23.code()),
        "F24" | "KEY_F24" => Some(Key::KEY_F24.code()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_roundtrips_configuration_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "rustspeed_config_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut cfg = AppConfig {
            always_on_top: true,
            ..AppConfig::default()
        };
        cfg.defaults.default_speed = 4.25;
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        assert!(loaded.always_on_top);
        assert!((loaded.defaults.default_speed - 4.25).abs() < 1e-9);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_configuration_is_reported_without_overwriting_it() {
        let dir = std::env::temp_dir().join(format!(
            "rustspeed_bad_config_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, "{ invalid").unwrap();
        let error = AppConfig::load_from(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ invalid");
        assert!(AppConfig::load_from(&dir.join("missing.json")).is_ok());
        std::os::unix::fs::symlink(dir.join("missing.json"), dir.join("dangling.json")).unwrap();
        assert!(AppConfig::load_from(&dir.join("dangling.json")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn formats_and_parses_back_paddles_and_f13_to_f24() {
        let paddles = [
            (Key::BTN_GEAR_DOWN, "Left Grip (Paddle)"),
            (Key::BTN_GEAR_UP, "Right Grip (Paddle)"),
            (Key::BTN_TRIGGER_HAPPY1, "Back Paddle 1"),
            (Key::BTN_TRIGGER_HAPPY2, "Back Paddle 2"),
            (Key::BTN_TRIGGER_HAPPY3, "Back Paddle 3"),
            (Key::BTN_TRIGGER_HAPPY4, "Back Paddle 4"),
        ];
        for (key, expected_label) in paddles {
            assert_eq!(key_name(key.code()), expected_label);
            assert_eq!(parse_key_code(expected_label), Some(key.code()));
        }

        let ext_fkeys = [
            (Key::KEY_F13, "F13"),
            (Key::KEY_F14, "F14"),
            (Key::KEY_F15, "F15"),
            (Key::KEY_F16, "F16"),
            (Key::KEY_F17, "F17"),
            (Key::KEY_F18, "F18"),
            (Key::KEY_F19, "F19"),
            (Key::KEY_F20, "F20"),
            (Key::KEY_F21, "F21"),
            (Key::KEY_F22, "F22"),
            (Key::KEY_F23, "F23"),
            (Key::KEY_F24, "F24"),
        ];
        for (key, expected_label) in ext_fkeys {
            assert_eq!(key_name(key.code()), expected_label);
            assert_eq!(parse_key_code(expected_label), Some(key.code()));
            assert_eq!(
                parse_key_code(&format!("KEY_{expected_label}")),
                Some(key.code())
            );
        }
    }

    #[test]
    fn steam_paddle_preset_binds_f13_and_f14_and_roundtrips_json() {
        let mut hk = HotkeyBindings::default();
        hk.apply_steam_paddle_preset();
        assert_eq!(hk.hold_slowmo_code, Key::KEY_F13.code());
        assert_eq!(hk.hold_turbo_code, Key::KEY_F14.code());

        let json = serde_json::to_string(&hk).expect("serialize hotkeys");
        let parsed: HotkeyBindings = serde_json::from_str(&json).expect("deserialize hotkeys");
        assert_eq!(parsed, hk);
    }
}
