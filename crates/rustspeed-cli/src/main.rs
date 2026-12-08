use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use rustspeed_core::config::{key_name, AppConfig, GameProfile};
use rustspeed_core::controller::ControllerEngine;
use rustspeed_core::hotkeys::{HotkeyEvent, HotkeyListener};
use rustspeed_core::{
    arm_next_launch, armed_sentinel_path, disarm, is_armed, ProcessSlotInfo, ShmHandle,
    MAX_PROCESS_SLOTS, MAX_SPEED, MIN_SPEED,
};
use serde::Serialize;

mod flatpak;
mod process_probe;

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_sigint(_sig: libc::c_int) {
    RUNNING.store(false, Ordering::Release);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_sigint as *const () as usize);
        libc::signal(libc::SIGTERM, handle_sigint as *const () as usize);
    }
}

#[derive(Parser)]
#[command(
    name = "rustspeed-cli",
    version,
    about = "Control, monitor, or run headless hotkeys for rustspeed shared-memory speedhack"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Print current speedhack state and all attached game processes
    Status {
        /// Output machine-readable JSON (ideal for Waybar, Polybar, MangoHud, or scripts)
        #[arg(long)]
        json: bool,
    },
    /// Live terminal telemetry dashboard (calls/sec, ramped speed, drift, active bypassed threads)
    Watch {
        /// Refresh interval in milliseconds
        #[arg(long, default_value_t = 250)]
        interval_ms: u64,
    },
    /// Run a headless global hotkey & per-game profile daemon (no GUI window needed)
    Daemon {
        /// Process hotkeys even if `rustspeed-gui` is concurrently open
        #[arg(long)]
        force_hotkeys: bool,
    },
    /// Set speed multiplier (e.g. 2.0, 0.5) and optionally enable immediately
    Set {
        /// Speed multiplier (0.05 to 50.0)
        speed: f64,
        /// Also enable speedhack if currently disabled
        #[arg(short, long)]
        enable: bool,
    },
    /// Increment or decrement speed by a signed delta (e.g. `step 0.25` or `step -0.25`)
    Step {
        /// Signed delta to add to current speed multiplier
        #[arg(allow_hyphen_values = true)]
        delta: f64,
        /// Also enable speedhack if currently disabled
        #[arg(short, long)]
        enable: bool,
    },
    /// Enable speedhack
    On,
    /// Disable speedhack (returns cleanly to 1.0x)
    Off,
    /// Toggle speedhack on/off
    Toggle,
    /// Safely detach all currently hooked games to 1.0x passthrough
    Unhook,
    /// Re-attach all previously unhooked game processes
    Rehook,
    /// Set optional target .exe substring filter (empty clears filter)
    Filter {
        #[arg(default_value = "")]
        target: String,
    },
    /// Configure advanced timer options
    Options {
        #[arg(long)]
        scale_sleep: Option<bool>,
        #[arg(long)]
        hook_realtime: Option<bool>,
        #[arg(long)]
        smooth_ramp: Option<bool>,
        #[arg(long)]
        smart_audio_bypass: Option<bool>,
        #[arg(long)]
        trap_rdtsc: Option<bool>,
    },
    /// Inspect or manage saved per-game profiles
    Profile {
        #[command(subcommand)]
        action: ProfileCommands,
    },
    /// Create the one-shot armed sentinel for `rustspeed-launch --armed-only`
    Arm,
    /// Remove the one-shot armed sentinel
    Disarm,
    /// Run a self-check of preload libraries, shared memory, and global hotkey permissions
    Doctor {
        /// Probe file and shared-memory access inside an installed Flatpak application
        #[arg(long)]
        flatpak_app: Option<String>,
        /// Probe the filesystem view of a live game/UMU process using its host PID
        #[arg(long)]
        process_pid: Option<u32>,
    },
}

#[derive(Subcommand)]
enum ProfileCommands {
    /// List all saved per-game profiles and default profile settings
    List,
    /// Show the saved profile for a specific game executable
    Show { exe: String },
    /// Delete a saved per-game profile
    Delete { exe: String },
    /// Reset a saved per-game profile (or `defaults`) back to factory defaults
    Reset {
        #[arg(default_value = "defaults")]
        exe: String,
    },
}

#[derive(Serialize)]
struct JsonStatusReport {
    shm_path: String,
    active: bool,
    armed: bool,
    speed: f64,
    effective_speed: f64,
    scale_sleep: bool,
    hook_realtime: bool,
    smooth_ramp: bool,
    smart_audio_bypass: bool,
    trap_rdtsc: bool,
    target_filter: String,
    controller_pid: Option<u32>,
    primary_slot: Option<usize>,
    total_hook_calls: u64,
    processes: Vec<ProcessSlotInfo>,
}

fn print_status_json(shm: &ShmHandle) -> Result<(), Box<dyn std::error::Error>> {
    let tel = shm.telemetry();
    let s = tel.snapshot;
    let report = JsonStatusReport {
        shm_path: shm.path().display().to_string(),
        active: s.active,
        armed: is_armed(),
        speed: s.speed,
        effective_speed: s.effective_speed(),
        scale_sleep: s.scale_sleep,
        hook_realtime: s.hook_realtime,
        smooth_ramp: s.smooth_ramp,
        smart_audio_bypass: s.smart_audio_bypass,
        trap_rdtsc: s.trap_rdtsc,
        target_filter: tel.target_filter.clone(),
        controller_pid: tel.controller_pid,
        primary_slot: tel.primary_process().map(|p| p.slot_index),
        total_hook_calls: tel.total_hook_calls(),
        processes: tel.processes,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn print_status_block(
    shm: &ShmHandle,
    slot_rates: Option<&[u64; MAX_PROCESS_SLOTS]>,
    total_rate: Option<u64>,
) {
    let tel = shm.telemetry();
    let primary_slot = tel.primary_process().map(|p| p.slot_index);
    let s = tel.snapshot;

    println!("SHM Path           : {}", shm.path().display());
    println!(
        "Active             : {}",
        if s.active { "ON" } else { "OFF" }
    );
    println!(
        "Armed              : {}",
        if is_armed() { "yes" } else { "no" }
    );
    println!(
        "Speed              : {:.2}x (effective: {:.2}x)",
        s.speed,
        s.effective_speed()
    );
    println!("Scale Sleep        : {}", s.scale_sleep);
    println!("Hook Realtime      : {}", s.hook_realtime);
    println!("Smooth Ramp        : {}", s.smooth_ramp);
    println!("Smart Audio Bypass : {}", s.smart_audio_bypass);
    println!("Trap RDTSC         : {}", s.trap_rdtsc);
    println!(
        "Hotkey Controller  : {}",
        match tel.controller_pid {
            Some(pid) => format!("PID {pid}"),
            None => "<none>".to_string(),
        }
    );
    println!(
        "Target Filter      : {}",
        if tel.target_filter.is_empty() {
            "<any Proton .exe or native game>"
        } else {
            &tel.target_filter
        }
    );
    if let Some(r) = total_rate {
        println!(
            "Total Hook Rate    : {} calls/s (total {})",
            r,
            tel.total_hook_calls()
        );
    }
    if tel.processes.is_empty() {
        println!("Attached Games     : <none>");
    } else {
        println!("Attached Games     :");
        for p in &tel.processes {
            let st = if p.unhooked { "UNHOOKED" } else { "HOOKED" };
            let prim_tag = if tel.processes.len() > 1 && primary_slot == Some(p.slot_index) {
                " [PRIMARY]"
            } else {
                ""
            };
            let ns_tag = if p.foreign_pid_ns {
                " [CONTAINER-NS]"
            } else {
                ""
            };
            let drift_sec = (p.virtual_drift_ms as f64) / 1000.0;
            if let Some(rates) = slot_rates {
                let rate = rates.get(p.slot_index).copied().unwrap_or(0);
                println!(
                    "  [slot {}] {}{}{} (PID {}, {}, ramped={:.2}x, drift={:+.2}s, {}/s, {} bypassed threads, {} calls)",
                    p.slot_index,
                    p.name,
                    prim_tag,
                    ns_tag,
                    p.pid,
                    st,
                    p.effective_speed,
                    drift_sec,
                    rate,
                    p.bypassed_threads,
                    p.hook_calls
                );
            } else {
                println!(
                    "  [slot {}] {}{}{} (PID {}, {}, ramped={:.2}x, drift={:+.2}s, clocks=[{}], {} bypassed threads, {} calls)",
                    p.slot_index,
                    p.name,
                    prim_tag,
                    ns_tag,
                    p.pid,
                    st,
                    p.effective_speed,
                    drift_sec,
                    rustspeed_core::format_clock_sources(p.clock_sources),
                    p.bypassed_threads,
                    p.hook_calls
                );
            }
        }
    }
}

fn run_watch(shm: ShmHandle, interval_ms: u64) {
    install_signal_handlers();
    let interval = Duration::from_millis(interval_ms.max(50));
    let mut last_tick = Instant::now();
    let mut last_total = shm.telemetry().total_hook_calls();
    let mut last_slot_calls = [0u64; MAX_PROCESS_SLOTS];
    let mut slot_rates = [0u64; MAX_PROCESS_SLOTS];
    let mut total_rate = 0u64;

    let init_tel = shm.telemetry();
    for p in &init_tel.processes {
        if p.slot_index < MAX_PROCESS_SLOTS {
            last_slot_calls[p.slot_index] = p.hook_calls;
        }
    }

    while RUNNING.load(Ordering::Acquire) {
        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.2 {
            let tel = shm.telemetry();
            let cur_total = tel.total_hook_calls();
            total_rate = ((cur_total.saturating_sub(last_total) as f64) / dt) as u64;
            last_total = cur_total;

            let mut cur_slots = [0u64; MAX_PROCESS_SLOTS];
            for p in &tel.processes {
                if p.slot_index < MAX_PROCESS_SLOTS {
                    cur_slots[p.slot_index] = p.hook_calls;
                }
            }
            for (idx, &cur) in cur_slots.iter().enumerate() {
                slot_rates[idx] = ((cur.saturating_sub(last_slot_calls[idx]) as f64) / dt) as u64;
                last_slot_calls[idx] = cur;
            }
            last_tick = now;
        }

        // Clear screen & home cursor cleanly
        print!("\x1b[2J\x1b[H");
        println!("=== rustspeed live monitor (Ctrl+C to exit) ===");
        print_status_block(&shm, Some(&slot_rates), Some(total_rate));
        let _ = io::stdout().flush();

        thread::sleep(interval);
    }
    println!("\nStopped watch.");
}

fn run_daemon(shm: ShmHandle, force_hotkeys: bool) -> Result<(), Box<dyn std::error::Error>> {
    install_signal_handlers();
    let my_pid = std::process::id();
    let config = AppConfig::load()?;
    let hk = config.hotkeys.clone();

    println!(
        "[rustspeed-daemon] Config: {} | Toggle=[{}] Down=[{}] Up=[{}] HoldTurbo=[{}] HoldSlowMo=[{}] Numpad={}",
        AppConfig::config_path().display(),
        key_name(hk.toggle_code),
        key_name(hk.speed_down_code),
        key_name(hk.speed_up_code),
        key_name(hk.hold_turbo_code),
        key_name(hk.hold_slowmo_code),
        if hk.enable_numpad { "ON" } else { "OFF" },
    );

    let yielded = Arc::new(AtomicBool::new(false));
    let yielded_cb = Arc::clone(&yielded);
    let eng = Arc::new(Mutex::new(ControllerEngine::new(shm, config)));
    let eng_cb = Arc::clone(&eng);

    let listener = HotkeyListener::start(hk, move |ev| {
        if !force_hotkeys && yielded_cb.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut ctrl) = eng_cb.lock() {
            ctrl.handle_hotkey_event(ev, None);
            match ev {
                HotkeyEvent::Toggle => {
                    println!(
                        "[daemon] Speedhack {} ({:.2}x)",
                        if ctrl.active { "ON" } else { "OFF" },
                        if ctrl.active { ctrl.speed } else { 1.0 }
                    );
                }
                HotkeyEvent::SpeedUp | HotkeyEvent::SpeedDown => {
                    println!("[daemon] Speed -> {:.2}x", ctrl.speed);
                }
                HotkeyEvent::Preset(_) => {
                    println!("[daemon] Preset -> {:.2}x (ON)", ctrl.speed);
                }
                _ => {}
            }
        }
    });

    if listener.permission_denied {
        return Err(
            "Cannot read /dev/input/event* — add your user to the `input` group (`sudo usermod -aG input $USER` and re-login).".into(),
        );
    }

    println!(
        "[rustspeed-daemon] Listening on {} evdev device(s) (hotplug enabled). Press Ctrl+C to stop.",
        listener.device_count.load(Ordering::Acquire)
    );

    while RUNNING.load(Ordering::Acquire) {
        if let Ok(mut ctrl) = eng.lock() {
            if !force_hotkeys {
                if let Some(other_pid) = ctrl.shm.other_controller_active(my_pid) {
                    if !yielded.swap(true, Ordering::AcqRel) {
                        println!(
                            "[daemon] Another hotkey controller (PID {other_pid}) is active; yielding global hotkeys to prevent double-toggle."
                        );
                    }
                } else {
                    if yielded.swap(false, Ordering::AcqRel) {
                        println!("[daemon] Resumed global hotkey ownership.");
                    }
                    ctrl.shm.refresh_controller_heartbeat(my_pid);
                }
            } else {
                ctrl.shm.refresh_controller_heartbeat(my_pid);
            }

            let tel = ctrl.shm.telemetry();
            let prim_name = tel.primary_process().map(|p| (p.name.clone(), p.pid));
            if let Some((key, had_saved)) =
                ctrl.on_primary_process(prim_name.as_ref().map(|(n, _)| n.as_str()))
            {
                if had_saved {
                    println!(
                        "[daemon] Loaded profile for `{key}` (speed={:.2}x, scale_sleep={})",
                        ctrl.speed, ctrl.scale_sleep
                    );
                } else if let Some((_, pid)) = prim_name {
                    println!(
                        "[daemon] Attached to `{key}` (PID {pid}, using default profile {:.2}x)",
                        ctrl.speed
                    );
                }
            }

            let fresh_tel = ctrl.shm.telemetry();
            ctrl.sync_from_shm_snapshot(&fresh_tel.snapshot);
        }
        thread::sleep(Duration::from_millis(250));
    }

    if let Ok(ctrl) = eng.lock() {
        ctrl.shm.release_controller(my_pid);
    }
    drop(listener);
    println!("\n[rustspeed-daemon] Stopped cleanly.");
    Ok(())
}

fn handle_profile_cmd(action: ProfileCommands) -> io::Result<()> {
    let mut cfg = AppConfig::load()?;
    match action {
        ProfileCommands::List => {
            println!("Config File : {}", AppConfig::config_path().display());
            println!(
                "Defaults    : {:.2}x | scale_sleep={} | hook_realtime={} | smooth_ramp={} | audio_bypass={} | trap_rdtsc={}",
                cfg.defaults.default_speed,
                cfg.defaults.scale_sleep,
                cfg.defaults.hook_realtime,
                cfg.defaults.smooth_ramp,
                cfg.defaults.smart_audio_bypass,
                cfg.defaults.trap_rdtsc,
            );
            if cfg.profiles.is_empty() {
                println!("Saved Games : <none>");
            } else {
                let mut keys: Vec<&String> = cfg.profiles.keys().collect();
                keys.sort();
                println!("Saved Games ({}):", keys.len());
                for k in keys {
                    if let Some(p) = cfg.profiles.get(k) {
                        println!(
                            "  - {:<26} {:.2}x | sleep={} | realtime={} | ramp={} | audio={} | rdtsc={}",
                            k,
                            p.default_speed,
                            p.scale_sleep,
                            p.hook_realtime,
                            p.smooth_ramp,
                            p.smart_audio_bypass,
                            p.trap_rdtsc,
                        );
                    }
                }
            }
        }
        ProfileCommands::Show { exe } => {
            let key = exe.trim().to_ascii_lowercase();
            if let Some(p) = cfg.profiles.get(&key) {
                println!("Profile `{key}`:");
                println!("  default_speed      : {:.2}x", p.default_speed);
                println!("  scale_sleep        : {}", p.scale_sleep);
                println!("  hook_realtime      : {}", p.hook_realtime);
                println!("  smooth_ramp        : {}", p.smooth_ramp);
                println!("  smart_audio_bypass : {}", p.smart_audio_bypass);
                println!("  trap_rdtsc         : {}", p.trap_rdtsc);
            } else {
                println!("No saved profile for `{key}`.");
            }
        }
        ProfileCommands::Delete { exe } => {
            let key = exe.trim().to_ascii_lowercase();
            if cfg.profiles.remove(&key).is_some() {
                cfg.save()?;
                println!("Deleted profile `{key}`.");
            } else {
                println!("No saved profile found for `{key}`.");
            }
        }
        ProfileCommands::Reset { exe } => {
            let key = exe.trim().to_ascii_lowercase();
            if key == "defaults" || key == "default" {
                cfg.defaults = GameProfile::default();
                cfg.save()?;
                println!("Reset `defaults` profile back to factory settings.");
            } else {
                cfg.profiles.insert(key.clone(), GameProfile::default());
                cfg.save()?;
                println!("Reset profile `{key}` back to factory settings.");
            }
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    if let Commands::Profile { action } = cli.command {
        handle_profile_cmd(action)?;
        return Ok(());
    }

    let shm = ShmHandle::open_or_create(None)?;

    match cli.command {
        Commands::Status { json } => {
            if json {
                print_status_json(&shm)?;
            } else {
                print_status_block(&shm, None, None);
            }
        }
        Commands::Watch { interval_ms } => {
            run_watch(shm, interval_ms);
        }
        Commands::Daemon { force_hotkeys } => {
            run_daemon(shm, force_hotkeys)?;
        }
        Commands::Set { speed, enable } => {
            let clamped = speed.clamp(MIN_SPEED, MAX_SPEED);
            if enable {
                let s = shm.snapshot();
                shm.set_all(
                    true,
                    clamped,
                    s.scale_sleep,
                    s.hook_realtime,
                    s.smooth_ramp,
                    s.smart_audio_bypass,
                    s.trap_rdtsc,
                );
                println!("Speed set to {clamped:.2}x (ON)");
            } else {
                shm.set_speed(clamped);
                let active = shm.snapshot().active;
                println!(
                    "Speed set to {clamped:.2}x ({})",
                    if active { "ON" } else { "OFF" }
                );
            }
        }
        Commands::Step { delta, enable } => {
            let s = shm.snapshot();
            let clamped = (s.speed + delta).clamp(MIN_SPEED, MAX_SPEED);
            let active = if enable { true } else { s.active };
            shm.set_all(
                active,
                clamped,
                s.scale_sleep,
                s.hook_realtime,
                s.smooth_ramp,
                s.smart_audio_bypass,
                s.trap_rdtsc,
            );
            println!(
                "Speed stepped {:+.2}x -> {clamped:.2}x ({})",
                delta,
                if active { "ON" } else { "OFF" }
            );
        }
        Commands::On => {
            shm.set_active(true);
            println!("Speedhack ON ({:.2}x)", shm.snapshot().speed);
        }
        Commands::Off => {
            shm.set_active(false);
            println!("Speedhack OFF (1.00x)");
        }
        Commands::Toggle => {
            let active = shm.toggle();
            println!(
                "Speedhack {} ({:.2}x)",
                if active { "ON" } else { "OFF" },
                shm.snapshot().effective_speed()
            );
        }
        Commands::Unhook => {
            let count = shm.unhook_all();
            println!("Unhooked {count} process(es) (entered 1.0x passthrough)");
        }
        Commands::Rehook => {
            let count = shm.rehook_all();
            println!("Rehooked {count} process(es)");
        }
        Commands::Filter { target } => {
            shm.set_target_filter(&target);
            if target.trim().is_empty() {
                println!(
                    "Target filter cleared (will hook any non-blacklisted Proton .exe or native game)"
                );
            } else {
                println!("Target filter set to: {}", target.trim());
            }
        }
        Commands::Options {
            scale_sleep,
            hook_realtime,
            smooth_ramp,
            smart_audio_bypass,
            trap_rdtsc,
        } => {
            let s = shm.snapshot();
            let ss = scale_sleep.unwrap_or(s.scale_sleep);
            let hr = hook_realtime.unwrap_or(s.hook_realtime);
            let sr = smooth_ramp.unwrap_or(s.smooth_ramp);
            let sab = smart_audio_bypass.unwrap_or(s.smart_audio_bypass);
            let tr = trap_rdtsc.unwrap_or(s.trap_rdtsc);
            shm.set_all(s.active, s.speed, ss, hr, sr, sab, tr);
            println!(
                "Options updated: scale_sleep={ss}, hook_realtime={hr}, smooth_ramp={sr}, smart_audio_bypass={sab}, trap_rdtsc={tr}"
            );
        }
        Commands::Arm => {
            let path = arm_next_launch()?;
            println!(
                "Armed next launch: {} (armed: {})",
                path.display(),
                if is_armed() { "yes" } else { "no" }
            );
        }
        Commands::Disarm => {
            let path = armed_sentinel_path();
            disarm()?;
            println!(
                "Disarmed: {} (armed: {})",
                path.display(),
                if is_armed() { "yes" } else { "no" }
            );
        }
        Commands::Doctor {
            flatpak_app,
            process_pid,
        } => {
            run_doctor(&shm, flatpak_app.as_deref(), process_pid)?;
        }
        Commands::Profile { .. } => unreachable!(),
    }

    Ok(())
}

fn run_doctor(
    shm: &ShmHandle,
    flatpak_app: Option<&str>,
    process_pid: Option<u32>,
) -> io::Result<()> {
    use std::path::PathBuf;
    println!("rustspeed doctor");
    println!("================");

    // 1. Preload libraries (64-bit & 32-bit)
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let find_first = |rel_candidates: &[&str], abs_candidates: &[&str]| -> Option<PathBuf> {
        if let Some(ref dir) = exe_dir {
            for rel in rel_candidates {
                let p = dir.join(rel);
                if p.exists() {
                    return Some(p.canonicalize().unwrap_or(p));
                }
            }
        }
        abs_candidates
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
    };

    let preload = std::env::var_os("RUSTSPEED_PRELOAD_SO")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            find_first(
                &[
                    "librustspeed_preload.so",
                    "../lib/librustspeed_preload.so",
                    "../lib64/librustspeed_preload.so",
                ],
                &[
                    "/usr/local/lib/librustspeed_preload.so",
                    "/usr/lib64/librustspeed_preload.so",
                    "/usr/lib/librustspeed_preload.so",
                ],
            )
        });
    match &preload {
        Some(p) => println!("  [OK] 64-bit preload : {}", p.display()),
        None => println!("  [!!] 64-bit preload : NOT FOUND (run `cargo build --release`)"),
    }

    let preload_32 = std::env::var_os("RUSTSPEED_PRELOAD_SO_32")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            find_first(
                &[
                    "librustspeed_preload_32.so",
                    "../lib32/librustspeed_preload.so",
                    "../lib/librustspeed_preload_32.so",
                ],
                &[
                    "/usr/local/lib32/librustspeed_preload.so",
                    "/usr/lib32/librustspeed_preload.so",
                ],
            )
        });
    match &preload_32 {
        Some(p) => println!("  [OK] 32-bit preload : {}", p.display()),
        None => println!(
            "  [--] 32-bit preload : not found (run `./scripts/build-all.sh` for 32-bit games)"
        ),
    }

    // 2. Shared memory & controller
    let tel = shm.telemetry();
    println!(
        "  [OK] Shared memory  : {} (valid, {} active slot(s))",
        shm.path().display(),
        tel.processes.len()
    );
    match tel.controller_pid {
        Some(pid) => println!("  [OK] Controller     : PID {pid}"),
        None => println!("  [--] Controller     : none running (start `rustspeed-gui` or `rustspeed-cli daemon`)"),
    }

    // 3. Global evdev hotkey access
    let readable_evdev = std::fs::read_dir("/dev/input")
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with("event"))
                        .unwrap_or(false)
                })
                .filter(|e| std::fs::File::open(e.path()).is_ok())
                .count()
        })
        .unwrap_or(0);
    if readable_evdev > 0 {
        println!("  [OK] Input hotkeys  : {readable_evdev} readable /dev/input/event* device(s)");
    } else {
        println!("  [!!] Input hotkeys  : no readable /dev/input/event* devices (run `sudo usermod -aG input $USER` and re-login)");
    }
    if flatpak_app.is_some() || process_pid.is_some() {
        let launcher = exe_dir
            .as_ref()
            .map(|dir| dir.join("rustspeed-launch"))
            .filter(|path| path.is_file())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "rustspeed-launch not found next to rustspeed-cli",
                )
            })?;
        let preload = preload.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "64-bit preload library not found")
        })?;
        if let Some(app) = flatpak_app {
            flatpak::diagnose(app, &launcher, preload, preload_32.as_deref(), shm.path())?;
        }
        if let Some(pid) = process_pid {
            process_probe::diagnose(pid, &launcher, preload, preload_32.as_deref(), shm.path())?;
        }
    }
    Ok(())
}
