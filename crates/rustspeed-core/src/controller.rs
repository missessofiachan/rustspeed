use std::sync::{Arc, RwLock};

use crate::config::{AppConfig, GameProfile, HotkeyBindings};
use crate::hotkeys::{HotkeyEvent, SPEED_PRESETS};
use crate::math::{TimeSnapshot, MAX_SPEED, MIN_SPEED};
use crate::shm::ShmHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindTarget {
    Toggle,
    SpeedDown,
    SpeedUp,
    HoldTurbo,
    HoldSlowMo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldMode {
    Turbo,
    SlowMo,
}

/// Shared state machine powering both `rustspeed-gui` and `rustspeed-cli daemon`.
pub struct ControllerEngine {
    pub shm: ShmHandle,
    pub config: AppConfig,
    pub active: bool,
    pub speed: f64,
    pub scale_sleep: bool,
    pub hook_realtime: bool,
    pub smooth_ramp: bool,
    pub smart_audio_bypass: bool,
    pub trap_rdtsc: bool,
    pub target_filter: String,
    pub active_profile_exe: Option<String>,
    pub rebinding: Option<RebindTarget>,
    pub hold_state: Option<(HoldMode, bool, f64)>,
    pub last_save_error: Option<String>,
    persist_to_disk: bool,
}

impl ControllerEngine {
    pub fn new(shm: ShmHandle, config: AppConfig) -> Self {
        Self::with_persistence(shm, config, true)
    }

    pub fn with_persistence(shm: ShmHandle, config: AppConfig, persist_to_disk: bool) -> Self {
        let tel = shm.telemetry();
        let (speed, scale_sleep, hook_realtime, smooth_ramp, smart_audio_bypass, trap_rdtsc) =
            if !tel.processes.is_empty() || tel.snapshot.active {
                let s = tel.snapshot;
                (
                    s.speed,
                    s.scale_sleep,
                    s.hook_realtime,
                    s.smooth_ramp,
                    s.smart_audio_bypass,
                    s.trap_rdtsc,
                )
            } else {
                let d = &config.defaults;
                shm.set_all(
                    false,
                    d.default_speed,
                    d.scale_sleep,
                    d.hook_realtime,
                    d.smooth_ramp,
                    d.smart_audio_bypass,
                    d.trap_rdtsc,
                );
                (
                    d.default_speed,
                    d.scale_sleep,
                    d.hook_realtime,
                    d.smooth_ramp,
                    d.smart_audio_bypass,
                    d.trap_rdtsc,
                )
            };

        Self {
            shm,
            config,
            active: tel.snapshot.active,
            speed,
            scale_sleep,
            hook_realtime,
            smooth_ramp,
            smart_audio_bypass,
            trap_rdtsc,
            target_filter: tel.target_filter,
            active_profile_exe: None,
            rebinding: None,
            hold_state: None,
            last_save_error: None,
            persist_to_disk,
        }
    }

    pub fn current_profile(&self) -> GameProfile {
        GameProfile {
            default_speed: self.speed,
            scale_sleep: self.scale_sleep,
            hook_realtime: self.hook_realtime,
            smooth_ramp: self.smooth_ramp,
            smart_audio_bypass: self.smart_audio_bypass,
            trap_rdtsc: self.trap_rdtsc,
        }
    }

    pub fn apply_profile_fields(&mut self, prof: &GameProfile) {
        self.speed = prof.default_speed.clamp(MIN_SPEED, MAX_SPEED);
        self.scale_sleep = prof.scale_sleep;
        self.hook_realtime = prof.hook_realtime;
        self.smooth_ramp = prof.smooth_ramp;
        self.smart_audio_bypass = prof.smart_audio_bypass;
        self.trap_rdtsc = prof.trap_rdtsc;
    }

    pub fn sync_to_shm(&self) {
        self.shm.set_all(
            self.active,
            self.speed,
            self.scale_sleep,
            self.hook_realtime,
            self.smooth_ramp,
            self.smart_audio_bypass,
            self.trap_rdtsc,
        );
    }

    pub fn save_config(&mut self) {
        if self.persist_to_disk {
            self.last_save_error = self.config.save().err().map(|error| error.to_string());
        } else {
            self.last_save_error = None;
        }
    }

    pub fn persist_current_profile(&mut self) {
        if self.hold_state.is_some() {
            return;
        }
        let prof = self.current_profile();
        if let Some(ref exe) = self.active_profile_exe {
            self.config.profiles.insert(exe.clone(), prof);
        } else {
            self.config.defaults = prof;
        }
        self.save_config();
    }

    pub fn reset_current_profile_to_defaults(&mut self) {
        self.hold_state = None;
        let def = GameProfile::default();
        self.apply_profile_fields(&def);
        self.sync_to_shm();
        self.persist_current_profile();
    }

    /// Update active game profile when the primary attached process changes.
    ///
    /// If the newly attached executable has no saved profile, cleanly falls back to
    /// `config.defaults` so settings from a previously played game never leak across titles.
    /// Returns `Some((exe_key, had_saved_profile))` when a new game became primary.
    pub fn on_primary_process(&mut self, primary_exe: Option<&str>) -> Option<(String, bool)> {
        match primary_exe {
            Some(exe_name) => {
                let key = exe_name.to_ascii_lowercase();
                if self.active_profile_exe.as_deref() == Some(key.as_str()) {
                    return None;
                }
                self.active_profile_exe = Some(key.clone());
                let (prof, had_saved) = match self.config.profiles.get(&key).cloned() {
                    Some(p) => (p, true),
                    None => (self.config.defaults.clone(), false),
                };
                if self.hold_state.is_none() {
                    self.apply_profile_fields(&prof);
                    self.sync_to_shm();
                }
                Some((key, had_saved))
            }
            None => {
                if self.active_profile_exe.take().is_some() && self.hold_state.is_none() {
                    let def = self.config.defaults.clone();
                    self.apply_profile_fields(&def);
                    self.sync_to_shm();
                }
                None
            }
        }
    }

    /// Synchronize local state with external changes written to SHM (e.g. via `rustspeed-cli`).
    pub fn sync_from_shm_snapshot(&mut self, snap: &TimeSnapshot) {
        if self.hold_state.is_some() {
            return;
        }
        if (snap.speed - self.speed).abs() > 1e-6
            || snap.active != self.active
            || snap.scale_sleep != self.scale_sleep
            || snap.hook_realtime != self.hook_realtime
            || snap.smooth_ramp != self.smooth_ramp
            || snap.smart_audio_bypass != self.smart_audio_bypass
            || snap.trap_rdtsc != self.trap_rdtsc
        {
            self.speed = snap.speed;
            self.active = snap.active;
            self.scale_sleep = snap.scale_sleep;
            self.hook_realtime = snap.hook_realtime;
            self.smooth_ramp = snap.smooth_ramp;
            self.smart_audio_bypass = snap.smart_audio_bypass;
            self.trap_rdtsc = snap.trap_rdtsc;
        }
    }

    pub fn apply_speed(&mut self, new_speed: f64, force_enable: bool) {
        self.speed = new_speed.clamp(MIN_SPEED, MAX_SPEED);
        if force_enable {
            self.active = true;
        }
        self.sync_to_shm();
        self.persist_current_profile();
    }

    pub fn step_speed(&mut self, increase: bool) {
        let base_step = self.config.hotkeys.speed_step.clamp(0.05, 10.0);
        let adaptive = (base_step - 0.25).abs() < 1e-6;
        let step = if increase {
            if adaptive && self.speed >= 2.0 {
                0.5
            } else {
                base_step
            }
        } else if adaptive && self.speed > 2.0 {
            -0.5
        } else {
            -base_step
        };
        self.apply_speed(self.speed + step, false);
    }

    pub fn begin_hold(&mut self, mode: HoldMode, target_speed: f64) {
        if self.hold_state.is_none() {
            self.hold_state = Some((mode, self.active, self.speed));
        } else if let Some((ref mut cur_mode, _, _)) = self.hold_state {
            *cur_mode = mode;
        }
        self.active = true;
        self.speed = target_speed.clamp(MIN_SPEED, MAX_SPEED);
        self.sync_to_shm();
    }

    pub fn end_hold(&mut self, mode: HoldMode) {
        if let Some((cur_mode, prev_active, prev_speed)) = self.hold_state {
            if cur_mode == mode {
                self.hold_state = None;
                self.active = prev_active;
                self.speed = prev_speed;
                self.sync_to_shm();
            }
        }
    }

    pub fn assign_binding(&mut self, target: RebindTarget, code: u16) {
        let hk = &mut self.config.hotkeys;
        if code != 0 {
            if hk.toggle_code == code {
                hk.toggle_code = 0;
            }
            if hk.speed_down_code == code {
                hk.speed_down_code = 0;
            }
            if hk.speed_up_code == code {
                hk.speed_up_code = 0;
            }
            if hk.hold_turbo_code == code {
                hk.hold_turbo_code = 0;
            }
            if hk.hold_slowmo_code == code {
                hk.hold_slowmo_code = 0;
            }
        }
        match target {
            RebindTarget::Toggle => hk.toggle_code = code,
            RebindTarget::SpeedDown => hk.speed_down_code = code,
            RebindTarget::SpeedUp => hk.speed_up_code = code,
            RebindTarget::HoldTurbo => hk.hold_turbo_code = code,
            RebindTarget::HoldSlowMo => hk.hold_slowmo_code = code,
        }
        self.save_config();
    }

    pub fn handle_hotkey_event(
        &mut self,
        ev: HotkeyEvent,
        shared_bindings: Option<&Arc<RwLock<HotkeyBindings>>>,
    ) {
        match ev {
            HotkeyEvent::Toggle => {
                self.hold_state = None;
                self.active = !self.active;
                self.sync_to_shm();
            }
            HotkeyEvent::SpeedUp => {
                self.step_speed(true);
            }
            HotkeyEvent::SpeedDown => {
                self.step_speed(false);
            }
            HotkeyEvent::Preset(idx) => {
                self.hold_state = None;
                if let Some(&(_, val, _)) = SPEED_PRESETS.get(idx) {
                    self.apply_speed(val, true);
                }
            }
            HotkeyEvent::HoldTurboDown => {
                let spd = self.config.hotkeys.hold_turbo_speed;
                self.begin_hold(HoldMode::Turbo, spd);
            }
            HotkeyEvent::HoldTurboUp => {
                self.end_hold(HoldMode::Turbo);
            }
            HotkeyEvent::HoldSlowMoDown => {
                let spd = self.config.hotkeys.hold_slowmo_speed;
                self.begin_hold(HoldMode::SlowMo, spd);
            }
            HotkeyEvent::HoldSlowMoUp => {
                self.end_hold(HoldMode::SlowMo);
            }
            HotkeyEvent::CapturedKey(code) => {
                if let Some(target) = self.rebinding.take() {
                    self.assign_binding(target, code);
                    if let Some(lock) = shared_bindings {
                        if let Ok(mut b) = lock.write() {
                            *b = self.config.hotkeys.clone();
                        }
                    }
                }
            }
            HotkeyEvent::CancelCapture => {
                self.rebinding = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn profile_isolation_prevents_settings_leaking_between_games() {
        let shm_path = PathBuf::from(format!(
            "/dev/shm/rustspeed_ctrl_test_{}.shm",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&shm_path);
        let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("open test shm");

        let mut cfg = AppConfig::default();
        cfg.defaults.default_speed = 2.0;
        cfg.defaults.trap_rdtsc = false;
        cfg.profiles.insert(
            "game_a.exe".to_string(),
            GameProfile {
                default_speed: 6.0,
                scale_sleep: true,
                hook_realtime: true,
                smooth_ramp: false,
                smart_audio_bypass: false,
                trap_rdtsc: true,
            },
        );

        let mut eng = ControllerEngine::with_persistence(shm, cfg, false);

        // Attach Game A -> loads saved profile
        assert_eq!(
            eng.on_primary_process(Some("Game_A.exe")),
            Some(("game_a.exe".to_string(), true))
        );
        assert!((eng.speed - 6.0).abs() < 1e-9);
        assert!(eng.trap_rdtsc);
        assert!(eng.hook_realtime);

        // Switch to unprofiled Game B -> must reset to defaults instead of leaking Game A's trap_rdtsc!
        assert_eq!(
            eng.on_primary_process(Some("Game_B.exe")),
            Some(("game_b.exe".to_string(), false))
        );
        assert!((eng.speed - 2.0).abs() < 1e-9);
        assert!(!eng.trap_rdtsc);
        assert!(!eng.hook_realtime);

        // Hold-to-Turbo temporarily boosts speed and cleanly restores on release without mutating profile
        eng.handle_hotkey_event(HotkeyEvent::HoldTurboDown, None);
        assert!(eng.active);
        assert!((eng.speed - 3.0).abs() < 1e-9);
        assert!(!eng.config.profiles.contains_key("game_b.exe"));

        eng.handle_hotkey_event(HotkeyEvent::HoldTurboUp, None);
        assert!(!eng.active);
        assert!((eng.speed - 2.0).abs() < 1e-9);

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn overlapping_holds_restore_the_previous_active_state() {
        let shm_path = PathBuf::from(format!(
            "/dev/shm/rustspeed_hold_test_{}.shm",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&shm_path);
        let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("open test shm");
        let mut eng = ControllerEngine::with_persistence(shm, AppConfig::default(), false);

        eng.begin_hold(HoldMode::Turbo, 3.0);
        eng.begin_hold(HoldMode::SlowMo, 0.35);
        assert!((eng.speed - 0.35).abs() < 1e-9);

        eng.end_hold(HoldMode::Turbo);
        assert!((eng.speed - 0.35).abs() < 1e-9);
        assert!(eng.hold_state.is_some());

        eng.end_hold(HoldMode::SlowMo);
        assert!(eng.hold_state.is_none());
        assert!(!eng.active);
        assert!((eng.speed - 2.0).abs() < 1e-9);

        let _ = std::fs::remove_file(&shm_path);
    }
}
