use std::collections::VecDeque;
use std::env;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, DragValue, Key as EguiKey, Pos2, ProgressBar, Rect, RichText, Slider, Stroke,
    Vec2, ViewportCommand, WindowLevel,
};
use rustspeed_core::config::{key_name, AppConfig, HotkeyBindings};
use rustspeed_core::controller::{ControllerEngine, HoldMode, RebindTarget};
use rustspeed_core::hotkeys::{HotkeyListener, SPEED_PRESETS};
use rustspeed_core::{
    arm_next_launch, armed_sentinel_path, disarm, is_armed, ShmHandle, MAX_PROCESS_SLOTS,
    MAX_SPEED, MIN_SPEED,
};

const SPARKLINE_CAPACITY: usize = 80;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::shell_quote;
    use std::process::Command;

    #[test]
    fn shell_quote_preserves_paths_and_metacharacters_as_one_argument() {
        for value in [
            "/path with spaces/rustspeed-launch",
            "game 'name' \"$(printf unexpected)\"; $HOME \\ end",
            "",
        ] {
            let output = Command::new("sh")
                .args(["-c", &format!("printf %s {}", shell_quote(value))])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, value.as_bytes());
        }
    }
}

#[derive(Clone, Copy)]
struct PreloadHealth {
    has_64bit: bool,
    has_32bit: bool,
}

impl PreloadHealth {
    fn check() -> Self {
        let mut has_64bit = false;
        let mut has_32bit = false;

        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                has_64bit = [
                    dir.join("librustspeed_preload.so"),
                    dir.join("../lib/librustspeed_preload.so"),
                    dir.join("../lib64/librustspeed_preload.so"),
                    PathBuf::from("/usr/local/lib/librustspeed_preload.so"),
                    PathBuf::from("/usr/lib64/librustspeed_preload.so"),
                ]
                .iter()
                .any(|p| p.exists());

                has_32bit = [
                    dir.join("librustspeed_preload_32.so"),
                    dir.join("../lib32/librustspeed_preload.so"),
                    dir.join("../lib/librustspeed_preload_32.so"),
                    PathBuf::from("/usr/local/lib32/librustspeed_preload.so"),
                    PathBuf::from("/usr/lib32/librustspeed_preload.so"),
                ]
                .iter()
                .any(|p| p.exists());
            }
        }

        Self {
            has_64bit,
            has_32bit,
        }
    }
}

pub struct RustSpeedApp {
    my_pid: u32,
    ctrl: Arc<Mutex<ControllerEngine>>,
    hotkeys: HotkeyListener,
    health: PreloadHealth,
    base_launch_bin: String,
    wrap_armed_only: bool,
    wrap_gamescope: bool,
    wrap_mangohud: bool,
    copied_until: Option<Instant>,
    last_calls: u64,
    last_slot_calls: [u64; MAX_PROCESS_SLOTS],
    slot_calls_per_sec: [u64; MAX_PROCESS_SLOTS],
    last_rate_tick: Instant,
    calls_per_sec: u64,
    speed_history: VecDeque<(f32, f32)>,
    last_spark_tick: Instant,
}

impl Drop for RustSpeedApp {
    fn drop(&mut self) {
        if let Ok(st) = self.ctrl.lock() {
            st.shm.release_controller(self.my_pid);
        }
    }
}

impl RustSpeedApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::configure_visuals(&cc.egui_ctx);

        let my_pid = std::process::id();
        let config = AppConfig::load();
        let shm = ShmHandle::open_or_create(None)?;
        let last_calls = shm.telemetry().total_hook_calls();

        if config.always_on_top {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
        }

        let initial_bindings = config.hotkeys.clone();
        let ctrl = Arc::new(Mutex::new(ControllerEngine::new(shm, config)));

        let bindings_bridge: Arc<Mutex<Option<Arc<RwLock<HotkeyBindings>>>>> =
            Arc::new(Mutex::new(None));
        let bridge_for_cb = Arc::clone(&bindings_bridge);
        let ctrl_for_cb = Arc::clone(&ctrl);
        let egui_ctx = cc.egui_ctx.clone();

        let hotkeys = HotkeyListener::start(initial_bindings, move |ev| {
            let shared_lock = bridge_for_cb.lock().ok().and_then(|g| g.clone());
            if let Ok(mut st) = ctrl_for_cb.lock() {
                st.handle_hotkey_event(ev, shared_lock.as_ref());
            }
            egui_ctx.request_repaint();
        });

        if !hotkeys.permission_denied {
            if let Ok(st) = ctrl.lock() {
                st.shm.refresh_controller_heartbeat(my_pid);
            }
        }

        if let Ok(mut guard) = bindings_bridge.lock() {
            *guard = Some(Arc::clone(&hotkeys.bindings));
        }

        let now = Instant::now();
        Ok(Self {
            my_pid,
            ctrl,
            hotkeys,
            health: PreloadHealth::check(),
            base_launch_bin: Self::resolve_launch_bin(),
            wrap_armed_only: false,
            wrap_gamescope: false,
            wrap_mangohud: false,
            copied_until: None,
            last_calls,
            last_slot_calls: [0; MAX_PROCESS_SLOTS],
            slot_calls_per_sec: [0; MAX_PROCESS_SLOTS],
            last_rate_tick: now,
            calls_per_sec: 0,
            speed_history: VecDeque::with_capacity(SPARKLINE_CAPACITY),
            last_spark_tick: now,
        })
    }

    fn configure_visuals(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(9.0, 5.0);

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(17, 20, 26);
        visuals.faint_bg_color = Color32::from_rgb(24, 29, 38);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 29, 38);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(45, 55, 72));
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 37, 49);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(43, 53, 70);
        visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
        style.visuals = visuals;

        ctx.set_style(style);
    }

    fn resolve_launch_bin() -> String {
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                let sibling = dir.join("rustspeed-launch");
                if sibling.exists() {
                    return sibling.display().to_string();
                }
            }
        }
        "rustspeed-launch".to_string()
    }

    fn build_launch_command(&self, target_filter: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.wrap_gamescope {
            parts.push("gamescope -f --".to_string());
        }
        if self.wrap_mangohud {
            parts.push("mangohud".to_string());
        }
        parts.push(shell_quote(&self.base_launch_bin));
        if self.wrap_armed_only {
            parts.push("--armed-only".to_string());
        }
        let trimmed = target_filter.trim();
        if !trimmed.is_empty() {
            parts.push(format!("--target {}", shell_quote(trimmed)));
        }
        parts.push("%command%".to_string());
        parts.join(" ")
    }

    fn draw_status_dot(ui: &mut egui::Ui, color: Color32, filled: bool) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
        let center = rect.center();
        if filled {
            ui.painter().circle_filled(center, 4.0, color);
        } else {
            ui.painter()
                .circle_stroke(center, 3.5, Stroke::new(1.5, color));
        }
    }

    fn draw_speed_sparkline(&self, ui: &mut egui::Ui, active: bool) {
        if self.speed_history.len() < 2 {
            return;
        }
        let desired = Vec2::new(ui.available_width(), 34.0);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, Color32::from_rgb(13, 16, 22));
        painter.rect_stroke(
            rect,
            3.0,
            Stroke::new(1.0, Color32::from_rgb(35, 43, 56)),
            egui::StrokeKind::Inside,
        );

        let log_min = 0.05_f32.ln();
        let log_max = 20.0_f32.ln();
        let map_y = |spd: f32| -> f32 {
            let norm =
                ((spd.clamp(0.05, 20.0).ln() - log_min) / (log_max - log_min)).clamp(0.0, 1.0);
            rect.bottom() - 3.0 - norm * (rect.height() - 6.0)
        };

        // 1.0x reference baseline
        let y_one = map_y(1.0);
        painter.line_segment(
            [
                Pos2::new(rect.left() + 1.0, y_one),
                Pos2::new(rect.right() - 1.0, y_one),
            ],
            Stroke::new(1.0, Color32::from_rgb(42, 52, 68)),
        );

        let n = self.speed_history.len();
        let dx = (rect.width() - 4.0) / ((SPARKLINE_CAPACITY - 1).max(1) as f32);
        let x_offset = rect.right() - 2.0 - ((n - 1) as f32) * dx;

        let target_pts: Vec<Pos2> = self
            .speed_history
            .iter()
            .enumerate()
            .map(|(i, &(_, tgt))| Pos2::new(x_offset + (i as f32) * dx, map_y(tgt)))
            .collect();
        painter.add(egui::Shape::line(
            target_pts,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(148, 163, 184, 90)),
        ));

        let live_color = if !active {
            Color32::from_rgb(100, 116, 139)
        } else if self
            .speed_history
            .back()
            .map(|&(l, _)| l < 0.99)
            .unwrap_or(false)
        {
            Color32::from_rgb(56, 189, 248)
        } else {
            Color32::from_rgb(34, 197, 94)
        };

        let live_pts: Vec<Pos2> = self
            .speed_history
            .iter()
            .enumerate()
            .map(|(i, &(live, _))| Pos2::new(x_offset + (i as f32) * dx, map_y(live)))
            .collect();
        painter.add(egui::Shape::line(live_pts, Stroke::new(1.6, live_color)));

        painter.text(
            Pos2::new(rect.left() + 5.0, rect.top() + 2.0),
            egui::Align2::LEFT_TOP,
            "1.0x",
            egui::FontId::proportional(9.5),
            Color32::from_rgb(100, 116, 139),
        );
        let _ = Rect::NOTHING;
    }

    fn handle_window_shortcuts(&self, ctx: &egui::Context, st: &mut ControllerEngine) {
        if ctx.wants_keyboard_input() || st.rebinding.is_some() {
            return;
        }

        ctx.input(|i| {
            if i.key_pressed(EguiKey::Space)
                || (self.hotkeys.permission_denied && i.key_pressed(EguiKey::F5))
            {
                st.hold_state = None;
                st.active = !st.active;
                st.sync_to_shm();
            }
            if i.key_pressed(EguiKey::ArrowLeft) || i.key_pressed(EguiKey::ArrowDown) {
                st.apply_speed(st.speed - 0.1, false);
            }
            if i.key_pressed(EguiKey::ArrowRight) || i.key_pressed(EguiKey::ArrowUp) {
                st.apply_speed(st.speed + 0.1, false);
            }
            if self.hotkeys.permission_denied {
                for (idx, k) in [
                    EguiKey::Num1,
                    EguiKey::Num2,
                    EguiKey::Num3,
                    EguiKey::Num4,
                    EguiKey::Num5,
                ]
                .into_iter()
                .enumerate()
                {
                    if i.key_pressed(k) {
                        if let Some(&(_, val, _)) = SPEED_PRESETS.get(idx) {
                            st.hold_state = None;
                            st.apply_speed(val, true);
                        }
                    }
                }
            }
        });
    }
}

impl eframe::App for RustSpeedApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(90));

        let ctrl_arc = Arc::clone(&self.ctrl);
        let Ok(mut st) = ctrl_arc.lock() else {
            return;
        };

        if !self.hotkeys.permission_denied {
            st.shm.refresh_controller_heartbeat(self.my_pid);
        }

        // Allow Esc inside the focused GUI window to cancel hotkey capture too
        if st.rebinding.is_some() && ctx.input(|i| i.key_pressed(EguiKey::Escape)) {
            st.rebinding = None;
            self.hotkeys.capture_mode.store(false, Ordering::Release);
        }

        self.handle_window_shortcuts(ctx, &mut st);

        let mut tel = st.shm.telemetry();
        let primary_proc = tel.primary_process().cloned();
        let primary_slot = primary_proc.as_ref().map(|p| p.slot_index);

        st.on_primary_process(primary_proc.as_ref().map(|p| p.name.as_str()));
        let fresh_tel = st.shm.telemetry();
        st.sync_from_shm_snapshot(&fresh_tel.snapshot);
        tel = fresh_tel;

        let total_calls = tel.total_hook_calls();
        let now = Instant::now();
        let dt = now.duration_since(self.last_rate_tick).as_secs_f64();
        if dt >= 0.5 {
            let delta = total_calls.saturating_sub(self.last_calls);
            self.calls_per_sec = ((delta as f64) / dt) as u64;
            self.last_calls = total_calls;

            let mut cur_slot_calls = [0u64; MAX_PROCESS_SLOTS];
            for p in &tel.processes {
                if p.slot_index < MAX_PROCESS_SLOTS {
                    cur_slot_calls[p.slot_index] = p.hook_calls;
                }
            }
            for (idx, &cur) in cur_slot_calls.iter().enumerate() {
                let s_delta = cur.saturating_sub(self.last_slot_calls[idx]);
                self.slot_calls_per_sec[idx] = ((s_delta as f64) / dt) as u64;
                self.last_slot_calls[idx] = cur;
            }

            self.last_rate_tick = now;
        }

        if let Some(ref prim) = primary_proc {
            if now.duration_since(self.last_spark_tick) >= Duration::from_millis(90) {
                let live_spd = if prim.unhooked {
                    1.0
                } else {
                    prim.effective_speed as f32
                };
                let target_eff = if st.active && !prim.unhooked {
                    st.speed as f32
                } else {
                    1.0
                };
                if self.speed_history.len() >= SPARKLINE_CAPACITY {
                    self.speed_history.pop_front();
                }
                self.speed_history.push_back((live_spd, target_eff));
                self.last_spark_tick = now;
            }
        } else {
            self.speed_history.clear();
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // Header row
                ui.horizontal(|ui| {
                    ui.heading(RichText::new("rustspeed").strong());
                    ui.add_space(6.0);
                    let (badge_filled, badge_text, badge_color) = match st.hold_state {
                        Some((HoldMode::Turbo, _, _)) => (
                            true,
                            format!("TURBO HOLD  {:.2}x", st.speed),
                            Color32::from_rgb(192, 132, 252),
                        ),
                        Some((HoldMode::SlowMo, _, _)) => (
                            true,
                            format!("SLOW-MO HOLD  {:.2}x", st.speed),
                            Color32::from_rgb(56, 189, 248),
                        ),
                        None if st.active => (
                            true,
                            format!("ACTIVE  {:.2}x", st.speed),
                            Color32::from_rgb(34, 197, 94),
                        ),
                        None => (
                            false,
                            "PAUSED  1.00x".to_string(),
                            Color32::from_rgb(148, 163, 184),
                        ),
                    };
                    Self::draw_status_dot(ui, badge_color, badge_filled);
                    ui.label(RichText::new(badge_text).strong().color(badge_color));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .checkbox(&mut st.config.always_on_top, "Always on Top")
                            .on_hover_text("Keep control window above windowed/borderless games")
                            .changed()
                        {
                            let level = if st.config.always_on_top {
                                WindowLevel::AlwaysOnTop
                            } else {
                                WindowLevel::Normal
                            };
                            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
                            st.save_config();
                        }
                    });
                });

                // Preload library health warning banner (catches missing 32-bit or 64-bit .so)
                if !self.health.has_64bit || !self.health.has_32bit {
                    ui.add_space(4.0);
                    egui::Frame::group(ui.style())
                        .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let msg = if !self.health.has_64bit {
                                    "⚠ 64-bit librustspeed_preload.so missing! Run ./scripts/build-all.sh"
                                } else {
                                    "⚠ 32-bit librustspeed_preload_32.so missing — 32-bit games (e.g. Dawn of War 2) won't hook. Run ./scripts/build-all.sh"
                                };
                                ui.label(
                                    RichText::new(msg)
                                        .small()
                                        .color(Color32::from_rgb(251, 191, 36)),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Recheck").clicked() {
                                            self.health = PreloadHealth::check();
                                        }
                                    },
                                );
                            });
                        });
                }

                if let Some(error) = st.last_save_error.clone() {
                    ui.add_space(4.0);
                    egui::Frame::group(ui.style())
                        .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(format!("Configuration save failed: {error}"))
                                    .small()
                                    .color(Color32::from_rgb(248, 113, 113)),
                            );
                        });
                }

                ui.separator();

                // Multi-process telemetry card
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if tel.processes.is_empty() {
                        ui.horizontal(|ui| {
                            Self::draw_status_dot(ui, Color32::from_rgb(148, 163, 184), false);
                            ui.label("Waiting for game to launch (Proton or Linux native)...");
                        });
                    } else {
                        if tel.processes.len() > 1 {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} processes attached",
                                        tel.processes.len()
                                    ))
                                    .small()
                                    .weak(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Unhook All").clicked() {
                                            st.shm.unhook_all();
                                            st.active = false;
                                        }
                                        if ui.small_button("Rehook All").clicked() {
                                            st.shm.rehook_all();
                                        }
                                    },
                                );
                            });
                            ui.separator();
                        }

                        for proc in &tel.processes {
                            ui.horizontal(|ui| {
                                if proc.unhooked {
                                    Self::draw_status_dot(
                                        ui,
                                        Color32::from_rgb(251, 191, 36),
                                        true,
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "Unhooked: {} (PID {})",
                                            proc.name, proc.pid
                                        ))
                                        .strong(),
                                    );
                                } else {
                                    Self::draw_status_dot(
                                        ui,
                                        Color32::from_rgb(34, 197, 94),
                                        true,
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{} (PID {})",
                                            proc.name, proc.pid
                                        ))
                                        .strong(),
                                    );
                                    if tel.processes.len() > 1
                                        && primary_slot == Some(proc.slot_index)
                                    {
                                        ui.label(
                                            RichText::new("PRIMARY")
                                                .small()
                                                .strong()
                                                .color(Color32::from_rgb(96, 165, 250)),
                                        );
                                    }
                                    if proc.foreign_pid_ns {
                                        ui.label(
                                            RichText::new("CONTAINER")
                                                .small()
                                                .color(Color32::from_rgb(148, 163, 184)),
                                        )
                                        .on_hover_text(
                                            "Running in an isolated container PID namespace (tracked via live SHM heartbeat)",
                                        );
                                    }
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if proc.unhooked {
                                            let btn = egui::Button::new(
                                                RichText::new("Rehook")
                                                    .small()
                                                    .color(Color32::from_rgb(34, 197, 94)),
                                            );
                                            if ui.add(btn).clicked() {
                                                st.shm.set_slot_unhooked(proc.slot_index, false);
                                            }
                                        } else {
                                            let btn = egui::Button::new(
                                                RichText::new("Unhook")
                                                    .small()
                                                    .color(Color32::from_rgb(248, 113, 113)),
                                            );
                                            if ui.add(btn).clicked() {
                                                st.shm.set_slot_unhooked(proc.slot_index, true);
                                            }
                                        }
                                    },
                                );
                            });

                            let drift_sec = (proc.virtual_drift_ms as f64) / 1000.0;
                            let rate = self
                                .slot_calls_per_sec
                                .get(proc.slot_index)
                                .copied()
                                .unwrap_or(0);
                            ui.label(
                                RichText::new(format!(
                                    "  Live: {:.2}x  |  Drift: {:+.1}s  |  {}/s  |  {} bypassed thread(s)",
                                    proc.effective_speed, drift_sec, rate, proc.bypassed_threads
                                ))
                                .small()
                                .weak(),
                            );
                        }

                        // Live visual speed gauge + sparkline for the primary game process
                        if let Some(ref prim) = primary_proc {
                            let target_eff = if st.active && !prim.unhooked {
                                st.speed
                            } else {
                                1.0
                            };
                            let live_spd = if prim.unhooked {
                                1.0
                            } else {
                                prim.effective_speed
                            };
                            let norm = ((live_spd.clamp(0.05, 20.0).ln() - 0.05_f64.ln())
                                / (20.0_f64.ln() - 0.05_f64.ln()))
                                as f32;
                            let bar_color = if !st.active || prim.unhooked {
                                Color32::from_rgb(71, 85, 105)
                            } else if live_spd < 0.99 {
                                Color32::from_rgb(14, 165, 233)
                            } else {
                                Color32::from_rgb(22, 163, 74)
                            };
                            ui.add_space(3.0);
                            ui.add(
                                ProgressBar::new(norm.clamp(0.02, 1.0))
                                    .fill(bar_color)
                                    .desired_height(16.0)
                                    .text(format!(
                                        "Live Ramped: {live_spd:.2}x  /  Target: {target_eff:.2}x   ({} calls/s)",
                                        self.calls_per_sec
                                    )),
                            );
                            ui.add_space(2.0);
                            self.draw_speed_sparkline(ui, st.active && !prim.unhooked);
                        }
                    }
                });

                ui.add_space(8.0);

                // Accent-styled Master Toggle Button
                let toggle_key = key_name(st.config.hotkeys.toggle_code);
                let (toggle_label, btn_fill, btn_stroke) = match st.hold_state {
                    Some((HoldMode::Turbo, _, _)) => (
                        format!("TURBO HOLD ACTIVE ({:.2}x) — Click to Cancel", st.speed),
                        Color32::from_rgb(88, 28, 135),
                        Stroke::new(1.5, Color32::from_rgb(192, 132, 252)),
                    ),
                    Some((HoldMode::SlowMo, _, _)) => (
                        format!("SLOW-MO HOLD ACTIVE ({:.2}x) — Click to Cancel", st.speed),
                        Color32::from_rgb(12, 74, 110),
                        Stroke::new(1.5, Color32::from_rgb(56, 189, 248)),
                    ),
                    None if st.active => (
                        format!(
                            "Disable Speedhack  (Running {:.2}x)  [{}]",
                            st.speed, toggle_key
                        ),
                        Color32::from_rgb(20, 83, 45),
                        Stroke::new(1.5, Color32::from_rgb(34, 197, 94)),
                    ),
                    None => (
                        format!(
                            "Enable Speedhack  (Target {:.2}x)  [{}]",
                            st.speed, toggle_key
                        ),
                        Color32::from_rgb(30, 41, 59),
                        Stroke::new(1.0, Color32::from_rgb(100, 116, 139)),
                    ),
                };
                let btn = egui::Button::new(
                    RichText::new(toggle_label)
                        .strong()
                        .size(15.0)
                        .color(Color32::WHITE),
                )
                .fill(btn_fill)
                .stroke(btn_stroke)
                .min_size(Vec2::new(ui.available_width(), 40.0));
                if ui
                    .add(btn)
                    .on_hover_text("Shortcut: global toggle hotkey or Spacebar when window focused")
                    .clicked()
                {
                    st.hold_state = None;
                    st.active = !st.active;
                    st.sync_to_shm();
                }

                ui.add_space(10.0);

                // Full-width Speed Slider & Fine Adjustment
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Speed Multiplier").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Range: 0.05x – 50.0x").small().weak());
                    });
                });

                let mut changed = false;
                ui.horizontal(|ui| {
                    let avail = ui.available_width();
                    ui.spacing_mut().slider_width = (avail - 85.0).max(120.0);
                    if ui
                        .add(
                            Slider::new(&mut st.speed, MIN_SPEED..=20.0)
                                .clamping(egui::SliderClamping::Never)
                                .logarithmic(true)
                                .fixed_decimals(2)
                                .suffix("x"),
                        )
                        .changed()
                    {
                        st.speed = st.speed.clamp(MIN_SPEED, MAX_SPEED);
                        changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    for (label, delta) in [("-0.5x", -0.5), ("-0.1x", -0.1)] {
                        if ui.button(label).clicked() {
                            st.speed = (st.speed + delta).clamp(MIN_SPEED, MAX_SPEED);
                            changed = true;
                        }
                    }
                    if ui
                        .button(RichText::new("1.00x").strong())
                        .on_hover_text("Reset multiplier to 1.00x without toggling active state")
                        .clicked()
                    {
                        st.speed = 1.0;
                        changed = true;
                    }
                    for (label, delta) in [("+0.1x", 0.1), ("+0.5x", 0.5), ("+1.0x", 1.0)] {
                        if ui.button(label).clicked() {
                            st.speed = (st.speed + delta).clamp(MIN_SPEED, MAX_SPEED);
                            changed = true;
                        }
                    }
                });
                if changed {
                    st.sync_to_shm();
                    st.persist_current_profile();
                }

                ui.add_space(8.0);

                // Quick Presets
                ui.label(RichText::new("Quick Presets").strong());
                ui.horizontal(|ui| {
                    let count = SPEED_PRESETS.len() as f32;
                    let spacing = ui.spacing().item_spacing.x * (count - 1.0);
                    let btn_w = ((ui.available_width() - spacing) / count).max(58.0);
                    let numpad_on = st.config.hotkeys.enable_numpad;
                    for &(label, val, key_hint) in SPEED_PRESETS {
                        let selected = st.active && (st.speed - val).abs() < 0.01;
                        let text = if numpad_on {
                            format!("{label}\n[{key_hint}]")
                        } else {
                            label.to_string()
                        };
                        if ui
                            .add_sized(
                                Vec2::new(btn_w, 40.0),
                                egui::Button::new(text).selected(selected),
                            )
                            .clicked()
                        {
                            st.hold_state = None;
                            st.apply_speed(val, true);
                        }
                    }
                });

                ui.add_space(10.0);

                // Options & Per-Game Profile Card
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Options").strong());
                        if let Some(ref exe) = st.active_profile_exe {
                            ui.label(
                                RichText::new(format!("(profile: {exe})"))
                                    .small()
                                    .color(Color32::from_rgb(96, 165, 250)),
                            );
                        } else {
                            ui.label(RichText::new("(default profile)").small().weak());
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("Reset Profile")
                                .on_hover_text(
                                    "Reset options and speed for the active profile back to safe defaults",
                                )
                                .clicked()
                            {
                                st.reset_current_profile_to_defaults();
                            }
                        });
                    });

                    let mut opt_changed = false;
                    if ui
                        .checkbox(
                            &mut st.smooth_ramp,
                            "Smooth speed transitions (120 ms exact exponential ramp)",
                        )
                        .on_hover_text(
                            "Analytically integrates exponential speed transitions over ~120 ms so physics engines and animations never spike.",
                        )
                        .changed()
                    {
                        opt_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut st.smart_audio_bypass,
                            "Smart audio, media & GPU driver thread bypass (prctl + dladdr)",
                        )
                        .on_hover_text(
                            "Keeps PipeWire, PulseAudio, Wine audio, FMOD/FAudio/OpenAL, GStreamer, DXVK/Vulkan, and Unreal RTHeartBeat threads (named or unnamed) on real hardware time.",
                        )
                        .changed()
                    {
                        opt_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut st.scale_sleep,
                            "Scale sleep, poll, timerfd & futex waits (FPS-capped games)",
                        )
                        .on_hover_text(
                            "Scales nanosleep, clock_nanosleep, usleep, timerfd, Proton fsync/NTSYNC, and short poll/select frame-limiter waits.",
                        )
                        .changed()
                    {
                        opt_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut st.hook_realtime,
                            "Hook wall clock (CLOCK_REALTIME / gettimeofday / timespec_get)",
                        )
                        .on_hover_text(
                            "Enable for older engines that time frames with gettimeofday() or NtQuerySystemTime(). Leave off for modern Proton/UE4 games (can interfere with Steam/TLS or audio clocks).",
                        )
                        .changed()
                    {
                        opt_changed = true;
                    }
                    if st.hook_realtime
                        && st
                            .active_profile_exe
                            .as_deref()
                            .map(|e| e.ends_with(".exe"))
                            .unwrap_or(false)
                    {
                        ui.label(
                            RichText::new(
                                "  Note: Most Proton/UE4 games don't need wall-clock hooking; turn off if audio or online auth acts up.",
                            )
                            .small()
                            .color(Color32::from_rgb(251, 191, 36)),
                        );
                    }
                    if ui
                        .checkbox(
                            &mut st.trap_rdtsc,
                            "Trap hardware RDTSC/RDTSCP (experimental, raw-TSC engines only)",
                        )
                        .on_hover_text(
                            "Emulates raw CPU `rdtsc` instructions via SIGSEGV with seamless hardware-TSC continuity. Leave OFF for normal Proton/Wine games.",
                        )
                        .changed()
                    {
                        opt_changed = true;
                    }
                    if opt_changed {
                        st.sync_to_shm();
                        st.persist_current_profile();
                    }

                    ui.horizontal(|ui| {
                        ui.label("Target process filter:");
                        let filter_id = ui.make_persistent_id("target_filter_edit");
                        if !ctx.memory(|m| m.has_focus(filter_id))
                            && st.target_filter != tel.target_filter
                        {
                            st.target_filter = tel.target_filter.clone();
                        }
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut st.target_filter)
                                .id(filter_id)
                                .hint_text("optional, e.g. dow2.exe or boltgun")
                                .desired_width(ui.available_width() - 52.0),
                        );
                        if resp.changed() {
                            st.shm.set_target_filter(&st.target_filter);
                        }
                        if !st.target_filter.is_empty() && ui.small_button("x").clicked() {
                            st.target_filter.clear();
                            st.shm.set_target_filter("");
                        }
                    });
                });

                ui.add_space(6.0);

                // Saved Per-Game Profiles Manager
                let profile_count = st.config.profiles.len();
                egui::CollapsingHeader::new(
                    RichText::new(format!("Saved Game Profiles ({profile_count})")).strong(),
                )
                .show(ui, |ui| {
                    if profile_count == 0 {
                        ui.label(
                            RichText::new(
                                "Profiles save automatically per game executable when a game attaches.",
                            )
                            .small()
                            .weak(),
                        );
                    } else {
                        let mut keys: Vec<String> = st.config.profiles.keys().cloned().collect();
                        keys.sort();
                        let mut to_load: Option<String> = None;
                        let mut to_delete: Option<String> = None;

                        for k in keys {
                            if let Some(prof) = st.config.profiles.get(&k) {
                                let is_current =
                                    st.active_profile_exe.as_deref() == Some(k.as_str());
                                ui.horizontal(|ui| {
                                    let title = if is_current {
                                        RichText::new(&k)
                                            .strong()
                                            .color(Color32::from_rgb(96, 165, 250))
                                    } else {
                                        RichText::new(&k)
                                    };
                                    ui.label(title);
                                    ui.label(
                                        RichText::new(format!(
                                            "{:.2}x{}{}",
                                            prof.default_speed,
                                            if prof.scale_sleep { " · sleep" } else { "" },
                                            if prof.trap_rdtsc { " · rdtsc" } else { "" }
                                        ))
                                        .small()
                                        .weak(),
                                    );

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button("x")
                                                .on_hover_text("Delete saved profile")
                                                .clicked()
                                            {
                                                to_delete = Some(k.clone());
                                            }
                                            if ui
                                                .small_button("Load")
                                                .on_hover_text("Apply this profile's settings now")
                                                .clicked()
                                            {
                                                to_load = Some(k.clone());
                                            }
                                        },
                                    );
                                });
                            }
                        }

                        if let Some(k) = to_load {
                            if let Some(prof) = st.config.profiles.get(&k).cloned() {
                                st.apply_profile_fields(&prof);
                                st.sync_to_shm();
                            }
                        }
                        if let Some(k) = to_delete {
                            st.config.profiles.remove(&k);
                            if st.active_profile_exe.as_deref() == Some(k.as_str()) {
                                st.active_profile_exe = None;
                            }
                            st.save_config();
                        }
                    }
                });

                ui.add_space(6.0);

                // Custom Hotkeys & Momentary Hold section
                egui::CollapsingHeader::new(RichText::new("Global Hotkeys & Hold Modes").strong())
                    .show(ui, |ui| {
                        if self.hotkeys.permission_denied {
                            ui.label(
                                RichText::new(
                                    "Global evdev hotkeys inactive: run `sudo usermod -aG input $USER` and re-login.\nTip: On Wayland (Hyprland/Sway/KDE), you can also bind global compositor shortcuts to `rustspeed-cli toggle` and `rustspeed-cli step 0.25`!",
                                )
                                .small()
                                .color(Color32::from_rgb(251, 191, 36)),
                            );
                        } else {
                            let dev_count = self.hotkeys.device_count.load(Ordering::Acquire);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Active on {dev_count} evdev device(s) (keyboard, mouse & gamepad hotplug)."
                                    ))
                                    .small()
                                    .weak(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .small_button("Reset Defaults")
                                            .on_hover_text("Restore F5 / F6 / F7 / Mouse5 / Mouse4")
                                            .clicked()
                                        {
                                            st.rebinding = None;
                                            self.hotkeys
                                                .capture_mode
                                                .store(false, Ordering::Release);
                                            st.config.hotkeys = HotkeyBindings::default();
                                            self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                            st.save_config();
                                        }
                                        if ui
                                            .small_button("Steam Paddles")
                                            .on_hover_text(
                                                "Steam Controller / Deck Paddles (Steam Input): bind Hold-to-Slow-Mo = F13 and Hold-to-Turbo = F14",
                                            )
                                            .clicked()
                                        {
                                            st.rebinding = None;
                                            self.hotkeys
                                                .capture_mode
                                                .store(false, Ordering::Release);
                                            st.config.hotkeys.apply_steam_paddle_preset();
                                            self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                            st.save_config();
                                        }
                                    },
                                );
                            });

                            ui.horizontal(|ui| {
                                if ui
                                    .checkbox(
                                        &mut st.config.hotkeys.enable_numpad,
                                        "Numpad shortcuts (Num 1–5, +, -, *)",
                                    )
                                    .on_hover_text(
                                        "Uncheck if your game uses Numpad keys for controls or camera",
                                    )
                                    .changed()
                                {
                                    self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                    st.save_config();
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                DragValue::new(&mut st.config.hotkeys.speed_step)
                                                    .range(0.05..=5.0)
                                                    .speed(0.05)
                                                    .suffix("x"),
                                            )
                                            .changed()
                                        {
                                            self.hotkeys
                                                .update_bindings(st.config.hotkeys.clone());
                                            st.save_config();
                                        }
                                        ui.label("Step:");
                                    },
                                );
                            });

                            let rows = [
                                (
                                    "Toggle ON/OFF",
                                    RebindTarget::Toggle,
                                    st.config.hotkeys.toggle_code,
                                ),
                                (
                                    "Speed Down",
                                    RebindTarget::SpeedDown,
                                    st.config.hotkeys.speed_down_code,
                                ),
                                (
                                    "Speed Up",
                                    RebindTarget::SpeedUp,
                                    st.config.hotkeys.speed_up_code,
                                ),
                            ];
                            for (label, target, code) in rows {
                                ui.horizontal(|ui| {
                                    ui.label(label);
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if code != 0
                                                && ui
                                                    .small_button("x")
                                                    .on_hover_text("Unbind hotkey")
                                                    .clicked()
                                            {
                                                st.rebinding = None;
                                                self.hotkeys
                                                    .capture_mode
                                                    .store(false, Ordering::Release);
                                                st.assign_binding(target, 0);
                                                self.hotkeys
                                                    .update_bindings(st.config.hotkeys.clone());
                                            }

                                            let is_waiting = st.rebinding == Some(target);
                                            let btn_text = if is_waiting {
                                                "Press key (Esc cancels)...".to_string()
                                            } else {
                                                format!("[{}]", key_name(code))
                                            };
                                            if ui.button(btn_text).clicked() {
                                                if is_waiting {
                                                    st.rebinding = None;
                                                    self.hotkeys
                                                        .capture_mode
                                                        .store(false, Ordering::Release);
                                                } else {
                                                    st.rebinding = Some(target);
                                                    self.hotkeys
                                                        .capture_mode
                                                        .store(true, Ordering::Release);
                                                }
                                            }
                                        },
                                    );
                                });
                            }

                            ui.separator();

                            // Hold-to-Turbo row
                            let turbo_code = st.config.hotkeys.hold_turbo_code;
                            ui.horizontal(|ui| {
                                ui.label("Hold for Turbo:");
                                if ui
                                    .add(
                                        DragValue::new(&mut st.config.hotkeys.hold_turbo_speed)
                                            .range(1.1..=20.0)
                                            .speed(0.1)
                                            .suffix("x"),
                                    )
                                    .changed()
                                {
                                    self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                    st.save_config();
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if turbo_code != 0
                                            && ui
                                                .small_button("x")
                                                .on_hover_text("Unbind Hold-for-Turbo")
                                                .clicked()
                                        {
                                            st.rebinding = None;
                                            self.hotkeys
                                                .capture_mode
                                                .store(false, Ordering::Release);
                                            st.assign_binding(RebindTarget::HoldTurbo, 0);
                                            self.hotkeys
                                                .update_bindings(st.config.hotkeys.clone());
                                        }

                                        let is_waiting =
                                            st.rebinding == Some(RebindTarget::HoldTurbo);
                                        let txt = if is_waiting {
                                            "Press key (Esc cancels)...".to_string()
                                        } else {
                                            format!("[{}]", key_name(turbo_code))
                                        };
                                        if ui.button(txt).clicked() {
                                            if is_waiting {
                                                st.rebinding = None;
                                                self.hotkeys
                                                    .capture_mode
                                                    .store(false, Ordering::Release);
                                            } else {
                                                st.rebinding = Some(RebindTarget::HoldTurbo);
                                                self.hotkeys
                                                    .capture_mode
                                                    .store(true, Ordering::Release);
                                            }
                                        }
                                    },
                                );
                            });

                            // Hold-to-SlowMo row
                            let slowmo_code = st.config.hotkeys.hold_slowmo_code;
                            ui.horizontal(|ui| {
                                ui.label("Hold for Slow-Mo:");
                                if ui
                                    .add(
                                        DragValue::new(&mut st.config.hotkeys.hold_slowmo_speed)
                                            .range(0.05..=0.95)
                                            .speed(0.05)
                                            .suffix("x"),
                                    )
                                    .changed()
                                {
                                    self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                    st.save_config();
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if slowmo_code != 0
                                            && ui
                                                .small_button("x")
                                                .on_hover_text("Unbind Hold-for-Slow-Mo")
                                                .clicked()
                                        {
                                            st.rebinding = None;
                                            self.hotkeys
                                                .capture_mode
                                                .store(false, Ordering::Release);
                                            st.assign_binding(RebindTarget::HoldSlowMo, 0);
                                            self.hotkeys
                                                .update_bindings(st.config.hotkeys.clone());
                                        }

                                        let is_waiting =
                                            st.rebinding == Some(RebindTarget::HoldSlowMo);
                                        let txt = if is_waiting {
                                            "Press key (Esc cancels)...".to_string()
                                        } else {
                                            format!("[{}]", key_name(slowmo_code))
                                        };
                                        if ui.button(txt).clicked() {
                                            if is_waiting {
                                                st.rebinding = None;
                                                self.hotkeys
                                                    .capture_mode
                                                    .store(false, Ordering::Release);
                                            } else {
                                                st.rebinding = Some(RebindTarget::HoldSlowMo);
                                                self.hotkeys
                                                    .capture_mode
                                                    .store(true, Ordering::Release);
                                            }
                                        }
                                    },
                                );
                            });

                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(
                                    "Steam Controller / Deck: bind native paddles directly, or map L4/R4 (Left/Right Grip) to F13/F14 in Steam Input.",
                                )
                                .small()
                                .weak(),
                            );
                        }
                    });

                ui.add_space(8.0);

                // Steam Launch Options Builder
                let full_cmd = self.build_launch_command(&st.target_filter);
                let sentinel_path = armed_sentinel_path();
                let armed = is_armed();
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Steam Launch Options").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.checkbox(&mut self.wrap_mangohud, "+ MangoHud");
                            ui.checkbox(&mut self.wrap_gamescope, "+ Gamescope");
                            ui.checkbox(&mut self.wrap_armed_only, "+ Armed-Only")
                                .on_hover_text(
                                    "Require clicking Arm Next Launch before injecting into the next game",
                                );
                        });
                    });
                    ui.horizontal(|ui| {
                        let mut display_cmd = full_cmd.clone();
                        ui.add(
                            egui::TextEdit::singleline(&mut display_cmd)
                                .interactive(false)
                                .desired_width(ui.available_width() - 78.0),
                        );
                        let copied = self
                            .copied_until
                            .map(|t| Instant::now() < t)
                            .unwrap_or(false);
                        if ui.button(if copied { "Copied!" } else { "Copy" }).clicked() {
                            ctx.copy_text(full_cmd);
                            self.copied_until = Some(Instant::now() + Duration::from_secs(2));
                        }
                    });
                    ui.horizontal(|ui| {
                        let (dot_color, badge_text) = if armed {
                            (Color32::from_rgb(251, 191, 36), "ARMED")
                        } else {
                            (Color32::from_rgb(148, 163, 184), "DISARMED")
                        };
                        Self::draw_status_dot(ui, dot_color, armed);
                        ui.label(RichText::new(badge_text).strong().color(dot_color));

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let arm_btn = if armed {
                                egui::Button::new(
                                    RichText::new("Disarm")
                                        .strong()
                                        .color(Color32::from_rgb(251, 191, 36)),
                                )
                                .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                            } else {
                                egui::Button::new("Arm Next Launch")
                            };
                            let tooltip = if armed {
                                format!(
                                    "One-shot sentinel present at {}; consumed automatically by `rustspeed-launch --armed-only`",
                                    sentinel_path.display()
                                )
                            } else {
                                format!(
                                    "Create one-shot sentinel at {} for `rustspeed-launch --armed-only`",
                                    sentinel_path.display()
                                )
                            };
                            if ui.add(arm_btn).on_hover_text(tooltip).clicked() {
                                if armed {
                                    let _ = disarm();
                                } else {
                                    let _ = arm_next_launch();
                                }
                            }
                        });
                    });
                });
            });
        });
    }
}
