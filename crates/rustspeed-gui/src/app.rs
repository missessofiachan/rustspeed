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
    arm_next_launch, armed_sentinel_path, disarm, is_armed, ProcessSlotInfo, ShmHandle,
    MAX_PROCESS_SLOTS, MAX_SPEED, MIN_SPEED,
};

const SPARKLINE_CAPACITY: usize = 80;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Default)]
struct LaunchOptions {
    binary: String,
    armed_only: bool,
    gamescope: bool,
    mangohud: bool,
    faugus: bool,
    exact_exe: String,
    game_dir: String,
}

impl LaunchOptions {
    fn command(&self, target_filter: &str) -> Result<String, &'static str> {
        let exe = self.exact_exe.as_str();
        if !exe.is_empty()
            && (exe.trim() != exe || exe.starts_with('-') || exe.contains(['/', '\\']))
        {
            return Err("Exact executable must be a basename without leading or trailing spaces.");
        }
        if self.game_dir.starts_with('-') {
            return Err("Game directory must be a path, not an option.");
        }
        let mut parts = Vec::new();
        if self.gamescope {
            parts.push("gamescope -f --".to_string());
        }
        if self.mangohud {
            parts.push("mangohud".to_string());
        }
        parts.push(shell_quote(&self.binary));
        if self.armed_only {
            parts.push("--armed-only".to_string());
        }
        if !exe.is_empty() {
            parts.push(format!("--target-exe {}", shell_quote(exe)));
        } else if !target_filter.trim().is_empty() {
            parts.push(format!("--target {}", shell_quote(target_filter.trim())));
        }
        if !self.game_dir.is_empty() {
            parts.push(format!("--game-dir {}", shell_quote(&self.game_dir)));
        }
        if !self.faugus {
            parts.push("%command%".to_string());
        }
        Ok(parts.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::{egui, shell_quote, LaunchOptions, ProcessSlotInfo, RustSpeedApp};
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

    #[test]
    fn launch_builder_quotes_paths_and_selects_exact_target() {
        let mut options = LaunchOptions {
            binary: "/path with spaces/rustspeed-launch".into(),
            exact_exe: "Game's.exe".into(),
            game_dir: "/games/My Game".into(),
            ..Default::default()
        };
        let command = options.command("other").unwrap();
        let output = Command::new("sh")
            .args(["-c", &format!("set -- {command}; printf '%s\\n' \"$@\"")])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "/path with spaces/rustspeed-launch",
                "--target-exe",
                "Game's.exe",
                "--game-dir",
                "/games/My Game",
                "%command%"
            ]
        );
        options.faugus = true;
        assert!(!options.command("other").unwrap().contains("%command%"));
        options.exact_exe = "dir/game.exe".into();
        assert!(options.command("").is_err());
        options.exact_exe.clear();
        options.game_dir = "-bad".into();
        assert!(options.command("").is_err());
    }

    #[test]
    fn long_process_names_leave_the_action_visible() {
        for width in [260.0, 410.0] {
            for unhooked in [false, true] {
                let ctx = egui::Context::default();
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 300.0),
                    )),
                    ..Default::default()
                };
                let process = ProcessSlotInfo {
                    slot_index: 0,
                    pid: 123,
                    foreign_pid_ns: true,
                    name: "a_very_long_game_executable_name".repeat(10),
                    unhooked,
                    clock_sources: 0,
                    hook_calls: 0,
                    effective_speed: 1.0,
                    virtual_drift_ms: 0,
                    bypassed_threads: 0,
                };
                let mut bounds = None;
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let right = ui.available_rect_before_wrap().right();
                        let action = RustSpeedApp::draw_process_row(ui, &process, true);
                        bounds = Some((action.rect, right));
                    });
                });
                let (action, right) = bounds.unwrap();
                assert!(action.right() <= right + 0.1, "{action:?} exceeds {right}");
                assert!(action.width() >= 76.0);
            }
        }
    }

    #[test]
    fn presets_show_the_selected_target_and_wrap_when_narrow() {
        for (speed, expect_selected) in [(1.0, true), (1.25, false)] {
            let ctx = egui::Context::default();
            RustSpeedApp::configure_visuals(&ctx);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(260.0, 300.0),
                )),
                ..Default::default()
            };
            let mut bounds = None;
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let right = ui.available_rect_before_wrap().right();
                    assert_eq!(RustSpeedApp::draw_quick_presets(ui, speed, true), None);
                    bounds = Some((ui.min_rect().right(), right));
                });
            });
            let (used_right, right) = bounds.unwrap();
            assert!(used_right <= right + 0.1, "{used_right} exceeds {right}");
            let selection = ctx.style().visuals.selection.bg_fill;
            let selected = output.shapes.iter().any(
                |shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == selection),
            );
            assert_eq!(selected, expect_selected);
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
    config_load_error: Option<String>,
    launch: LaunchOptions,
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
        let (config, config_load_error) = match AppConfig::load() {
            Ok(config) => (config, None),
            Err(error) => (AppConfig::default(), Some(error.to_string())),
        };
        let shm = ShmHandle::open_or_create(None)?;
        let last_calls = shm.telemetry().total_hook_calls();

        if config.always_on_top {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
        }

        let initial_bindings = config.hotkeys.clone();
        let ctrl = Arc::new(Mutex::new(ControllerEngine::with_persistence(
            shm,
            config,
            config_load_error.is_none(),
        )));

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
            config_load_error,
            launch: LaunchOptions {
                binary: Self::resolve_launch_bin(),
                ..Default::default()
            },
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
        visuals.panel_fill = Color32::from_rgb(40, 42, 54);
        visuals.window_fill = Color32::from_rgb(52, 55, 70);
        visuals.faint_bg_color = Color32::from_rgb(52, 55, 70);
        visuals.extreme_bg_color = Color32::from_rgb(33, 34, 44);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(52, 55, 70);
        visuals.widgets.noninteractive.bg_stroke =
            Stroke::new(1.0, Color32::from_rgb(98, 114, 164));
        visuals.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(226, 232, 240);
        visuals.widgets.inactive.fg_stroke.color = Color32::from_rgb(203, 213, 225);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(68, 71, 90);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(82, 87, 108);
        visuals.selection.bg_fill = Color32::from_rgb(50, 105, 160);
        visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(245, 169, 184));
        visuals.hyperlink_color = Color32::from_rgb(91, 206, 250);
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

    fn draw_pride_stripe(ui: &mut egui::Ui) {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 10.0), egui::Sense::hover());
        let colors = [
            Color32::from_rgb(91, 206, 250),
            Color32::from_rgb(245, 169, 184),
            Color32::WHITE,
            Color32::from_rgb(245, 169, 184),
            Color32::from_rgb(91, 206, 250),
        ];
        let height = rect.height() / colors.len() as f32;
        for (i, color) in colors.into_iter().enumerate() {
            let top = rect.top() + i as f32 * height;
            let bottom = if i == colors.len() - 1 {
                rect.bottom()
            } else {
                top + height
            };
            ui.painter().rect_filled(
                Rect::from_min_max(Pos2::new(rect.left(), top), Pos2::new(rect.right(), bottom)),
                0.0,
                color,
            );
        }
    }

    fn draw_process_row(
        ui: &mut egui::Ui,
        proc: &ProcessSlotInfo,
        primary: bool,
    ) -> egui::Response {
        let response = ui
            .horizontal(|ui| {
                let color = if proc.unhooked {
                    Color32::from_rgb(251, 191, 36)
                } else {
                    Color32::from_rgb(34, 197, 94)
                };
                Self::draw_status_dot(ui, color, true);
                let action_width = 76.0;
                let name_width =
                    (ui.available_width() - action_width - ui.spacing().item_spacing.x).max(0.0);
                ui.add_sized(
                    [name_width, 22.0],
                    egui::Label::new(RichText::new(&proc.name).strong()).truncate(),
                )
                .on_hover_text(&proc.name);
                let (action, action_color) = if proc.unhooked {
                    ("Rehook", Color32::from_rgb(34, 197, 94))
                } else {
                    ("Unhook", Color32::from_rgb(248, 113, 113))
                };
                ui.add_sized(
                    [action_width, 24.0],
                    egui::Button::new(RichText::new(action).small().color(action_color)),
                )
            })
            .inner;
        let mut details = format!("PID {}", proc.pid);
        if primary {
            details.push_str("  ·  PRIMARY");
        }
        if proc.foreign_pid_ns {
            details.push_str("  ·  CONTAINER");
        }
        if proc.unhooked {
            details.push_str("  ·  UNHOOKED");
        }
        ui.label(
            RichText::new(details)
                .small()
                .color(Color32::from_rgb(148, 163, 184)),
        )
        .on_hover_text("Container processes are tracked via their shared-memory heartbeat.");
        response
    }

    fn draw_quick_presets(ui: &mut egui::Ui, speed: f64, numpad_on: bool) -> Option<f64> {
        let count = SPEED_PRESETS.len() as f32;
        let spacing = ui.spacing().item_spacing.x * (count - 1.0);
        let btn_w = ((ui.available_width() - spacing) / count).max(58.0);
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            for &(label, val, key_hint) in SPEED_PRESETS {
                let selected = (speed - val).abs() < 0.01;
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
                    .on_hover_text("Set this target and enable speed control")
                    .clicked()
                {
                    clicked = Some(val);
                }
            }
        });
        clicked
    }

    fn draw_speed_sparkline(&self, ui: &mut egui::Ui, active: bool) {
        if self.speed_history.len() < 2 {
            return;
        }
        let desired = Vec2::new(ui.available_width(), 34.0);
        let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::hover());
        response.on_hover_text(
            "Live speed and effective target over time. The effective target is 1.00x while paused or unhooked.",
        );
        if !ui.is_rect_visible(rect) {
            return;
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, Color32::from_rgb(33, 34, 44));
        painter.rect_stroke(
            rect,
            3.0,
            Stroke::new(1.0, Color32::from_rgb(80, 85, 106)),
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
                Self::draw_pride_stripe(ui);
                ui.add_space(4.0);
                // Header row
                ui.horizontal(|ui| {
                    ui.heading(
                        RichText::new("rustspeed")
                            .strong()
                            .color(Color32::from_rgb(245, 169, 184)),
                    );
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
                let (badge_filled, badge_text, badge_color) = match st.hold_state {
                    Some((HoldMode::Turbo, _, _)) => {
                        (true, "TURBO HOLD", Color32::from_rgb(192, 132, 252))
                    }
                    Some((HoldMode::SlowMo, _, _)) => {
                        (true, "SLOW-MO HOLD", Color32::from_rgb(56, 189, 248))
                    }
                    None if st.active => (true, "ACTIVE", Color32::from_rgb(34, 197, 94)),
                    None => (false, "PAUSED", Color32::from_rgb(148, 163, 184)),
                };
                ui.horizontal_wrapped(|ui| {
                    Self::draw_status_dot(ui, badge_color, badge_filled);
                    ui.label(RichText::new(badge_text).strong().color(badge_color));
                    ui.label(
                        RichText::new(format!("Target {:.2}x", st.speed))
                            .strong()
                            .color(Color32::from_rgb(226, 232, 240)),
                    );
                });

                // Preload library health warning banner (catches missing 32-bit or 64-bit .so)
                if !self.health.has_64bit || !self.health.has_32bit {
                    ui.add_space(4.0);
                    egui::Frame::group(ui.style())
                        .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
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
                            if ui.small_button("Recheck").clicked() {
                                self.health = PreloadHealth::check();
                            }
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
                if let Some(error) = &self.config_load_error {
                    ui.add_space(4.0);
                    egui::Frame::group(ui.style())
                        .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(format!(
                                    "Configuration could not be loaded: {error}\nUsing temporary defaults; saving is disabled to protect the file. Repair or restore it, then restart rustspeed."
                                ))
                                .small()
                                .color(Color32::from_rgb(251, 191, 36)),
                            );
                        });
                }

                ui.separator();

                // Multi-process telemetry card
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if tel.processes.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            Self::draw_status_dot(ui, Color32::from_rgb(148, 163, 184), false);
                            ui.label("Waiting for a Proton or native Linux game...");
                        });
                    } else {
                        ui.label(
                            RichText::new(format!("{} process(es) attached", tel.processes.len()))
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        for proc in &tel.processes {
                            if Self::draw_process_row(
                                ui,
                                proc,
                                primary_slot == Some(proc.slot_index),
                            )
                            .clicked()
                            {
                                if proc.unhooked {
                                    st.shm.set_slot_unhooked(proc.slot_index, false);
                                } else {
                                    st.shm.set_slot_unhooked(proc.slot_index, true);
                                }
                            }
                        }

                        // Live visual speed gauge + sparkline for the primary game process
                        if let Some(ref prim) = primary_proc {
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
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("Live {live_spd:.2}x")).strong());
                                let target_label = if st.active && !prim.unhooked {
                                    "Target"
                                } else {
                                    "Selected target"
                                };
                                ui.label(
                                    RichText::new(format!("{target_label} {:.2}x", st.speed))
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            });
                            ui.add(
                                ProgressBar::new(norm.clamp(0.02, 1.0))
                                    .fill(bar_color)
                                    .desired_height(8.0),
                            );
                            ui.add_space(2.0);
                            self.draw_speed_sparkline(ui, st.active && !prim.unhooked);
                        }
                        egui::CollapsingHeader::new("Process details")
                            .id_salt("process_details")
                            .show(ui, |ui| {
                                if tel.processes.len() > 1 {
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.small_button("Unhook All").clicked() {
                                            st.shm.unhook_all();
                                            st.active = false;
                                        }
                                        if ui.small_button("Rehook All").clicked() {
                                            st.shm.rehook_all();
                                        }
                                    });
                                }
                                ui.label(
                                    RichText::new(format!("Total: {} calls/s", self.calls_per_sec))
                                        .small()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                                for proc in &tel.processes {
                                    let rate = self
                                        .slot_calls_per_sec
                                        .get(proc.slot_index)
                                        .copied()
                                        .unwrap_or(0);
                                    ui.label(RichText::new(format!("{} (PID {})", proc.name, proc.pid)).small().strong());
                                    ui.label(
                                        RichText::new(format!(
                                            "Live: {:.2}x  ·  Drift: {:+.1}s  ·  {}/s  ·  {} bypassed thread(s)",
                                            proc.effective_speed,
                                            (proc.virtual_drift_ms as f64) / 1000.0,
                                            rate,
                                            proc.bypassed_threads
                                        ))
                                        .small()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                    );
                                }
                            });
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
                .wrap();
                if ui
                    .add_sized([ui.available_width(), 40.0], btn)
                    .on_hover_text("Shortcut: global toggle hotkey or Spacebar when window focused")
                    .clicked()
                {
                    st.hold_state = None;
                    st.active = !st.active;
                    st.sync_to_shm();
                }

                ui.add_space(10.0);

                // Full-width Speed Slider & Fine Adjustment
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Speed Multiplier").strong());
                    ui.label(
                        RichText::new("Range: 0.05x – 50.0x")
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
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

                ui.horizontal_wrapped(|ui| {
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
                if let Some(val) =
                    Self::draw_quick_presets(ui, st.speed, st.config.hotkeys.enable_numpad)
                {
                    st.hold_state = None;
                    st.apply_speed(val, true);
                }

                ui.add_space(10.0);

                let filter_id = egui::Id::new("target_filter_edit");
                if !ctx.memory(|m| m.has_focus(filter_id))
                    && st.target_filter != tel.target_filter
                {
                    st.target_filter = tel.target_filter.clone();
                }

                // Options & Per-Game Profile Card
                egui::CollapsingHeader::new(RichText::new("Advanced Options").strong())
                    .id_salt("advanced_options")
                    .show(ui, |ui| {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        if let Some(ref exe) = st.active_profile_exe {
                            ui.label(
                                RichText::new(format!("(profile: {exe})"))
                                    .small()
                                    .color(Color32::from_rgb(96, 165, 250)),
                            );
                        } else {
                            ui.label(RichText::new("(default profile)").small().weak());
                        }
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

                    ui.label("Target process filter:");
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut st.target_filter)
                                .id(filter_id)
                                .hint_text("optional, e.g. dow2.exe or boltgun")
                                .desired_width((ui.available_width() - 35.0).max(0.0)),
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
                });
                if st.hook_realtime
                    && st
                        .active_profile_exe
                        .as_deref()
                        .map(|e| e.ends_with(".exe"))
                        .unwrap_or(false)
                {
                    ui.label(
                        RichText::new(
                            "Wall-clock hooking is enabled. Most Proton/UE4 games don't need it; turn it off if audio or online auth acts up.",
                        )
                        .small()
                        .color(Color32::from_rgb(251, 191, 36)),
                    );
                }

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
                                ui.horizontal_wrapped(|ui| {
                                    let title = if is_current {
                                        RichText::new(&k)
                                            .strong()
                                            .color(Color32::from_rgb(96, 165, 250))
                                    } else {
                                        RichText::new(&k)
                                    };
                                    ui.add(egui::Label::new(title).wrap());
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

                                    if ui
                                        .small_button("Load")
                                        .on_hover_text("Apply this profile's settings now")
                                        .clicked()
                                    {
                                        to_load = Some(k.clone());
                                    }
                                    if ui
                                        .small_button("x")
                                        .on_hover_text("Delete saved profile")
                                        .clicked()
                                    {
                                        to_delete = Some(k.clone());
                                    }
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
                            ui.label(
                                RichText::new(format!(
                                    "Active on {dev_count} evdev device(s) (keyboard, mouse & gamepad hotplug)."
                                ))
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.horizontal_wrapped(|ui| {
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
                            });

                            ui.horizontal_wrapped(|ui| {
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
                                ui.label("Step:");
                                if ui
                                    .add(
                                        DragValue::new(&mut st.config.hotkeys.speed_step)
                                            .range(0.05..=5.0)
                                            .speed(0.05)
                                            .suffix("x"),
                                    )
                                    .changed()
                                {
                                    self.hotkeys.update_bindings(st.config.hotkeys.clone());
                                    st.save_config();
                                }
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
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(label);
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
                                });
                            }

                            ui.separator();

                            // Hold-to-Turbo row
                            let turbo_code = st.config.hotkeys.hold_turbo_code;
                            ui.horizontal_wrapped(|ui| {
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
                                let is_waiting = st.rebinding == Some(RebindTarget::HoldTurbo);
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
                            });

                            // Hold-to-SlowMo row
                            let slowmo_code = st.config.hotkeys.hold_slowmo_code;
                            ui.horizontal_wrapped(|ui| {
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
                                let is_waiting = st.rebinding == Some(RebindTarget::HoldSlowMo);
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

                // Launch Options Builder
                let sentinel_path = armed_sentinel_path();
                let armed = is_armed();
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("Game Launch Options").strong());
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut self.launch.armed_only, "+ Armed-Only")
                            .on_hover_text(
                                "Require clicking Arm Next Launch before injecting into the next game",
                            );
                        ui.checkbox(&mut self.launch.gamescope, "+ Gamescope");
                        ui.checkbox(&mut self.launch.mangohud, "+ MangoHud");
                    });
                    ui.checkbox(&mut self.launch.faugus, "Faugus game entry (omit %command%)");
                    ui.label("Exact executable name (optional):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.launch.exact_exe)
                            .hint_text("e.g. Game-Win64-Shipping.exe")
                            .desired_width(ui.available_width()),
                    )
                    .on_hover_text("Matches only this executable and overrides the substring filter.");
                    ui.label("Game directory to check (optional):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.launch.game_dir)
                            .hint_text("/path/to/game")
                            .desired_width(ui.available_width()),
                    )
                    .on_hover_text("The launcher refuses to inject if this directory contains an anti-cheat marker or cannot be checked.");
                    if self.launch.faugus {
                        ui.label(
                            RichText::new("Use a separate game entry, not the store client's Play button. Direct launch may require authentication.")
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }
                    let command = self.launch.command(&st.target_filter);
                    if let Err(error) = &command {
                        ui.label(RichText::new(*error).small().color(Color32::from_rgb(251, 191, 36)));
                    }
                    ui.horizontal(|ui| {
                        let mut display_cmd = command.as_deref().unwrap_or("").to_string();
                        ui.add(
                            egui::TextEdit::singleline(&mut display_cmd)
                                .interactive(false)
                                .desired_width((ui.available_width() - 78.0).max(0.0)),
                        );
                        let copied = self
                            .copied_until
                            .map(|t| Instant::now() < t)
                            .unwrap_or(false);
                        if ui.add_enabled(command.is_ok(), egui::Button::new(if copied { "Copied!" } else { "Copy" })).clicked() {
                            if let Ok(full_cmd) = &command {
                                ctx.copy_text(full_cmd.clone());
                            }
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
