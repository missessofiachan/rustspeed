use std::env;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use rustspeed_core::ShmHandle;

fn print_help() {
    println!(
        "rustspeed-launch {} — Launch Steam Proton or Linux native games with rustspeed LD_PRELOAD",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("USAGE:");
    println!("  rustspeed-launch [OPTIONS] [--] <command> [args...]");
    println!();
    println!("OPTIONS:");
    println!("  --target <substring>   Only hook processes matching <substring> (e.g. dow2.exe)");
    println!("  --force                Force hooking non-blacklisted native binaries");
    println!("  --wine-dll             Export optional PE hook DLL paths (RUSTSPEED_WINE_DLL)");
    println!("  -h, --help             Print this help message");
    println!("  -V, --version          Print version");
    println!();
    println!("STEAM LAUNCH OPTIONS:");
    println!("  rustspeed-launch %command%");
}

fn find_preload_lib() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RUSTSPEED_PRELOAD_SO") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }

    // Search next to the `rustspeed-launch` binary first (works for both `target/release`,
    // `target/debug`, and installed `/usr/local/bin` + `../lib` layouts)
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("librustspeed_preload.so"),
                dir.join("../lib/librustspeed_preload.so"),
                dir.join("../lib64/librustspeed_preload.so"),
            ];
            for c in candidates {
                if c.exists() {
                    return c.canonicalize().ok().or(Some(c));
                }
            }
        }
    }

    let fallbacks = [
        PathBuf::from("/usr/local/lib/librustspeed_preload.so"),
        PathBuf::from("/usr/lib64/librustspeed_preload.so"),
        PathBuf::from("/usr/lib/librustspeed_preload.so"),
    ];
    fallbacks.into_iter().find(|p| p.exists())
}

fn find_preload_lib_32() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RUSTSPEED_PRELOAD_SO_32") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("librustspeed_preload_32.so"),
                dir.join("../lib32/librustspeed_preload.so"),
                dir.join("../lib/librustspeed_preload_32.so"),
            ];
            for c in candidates {
                if c.exists() {
                    return c.canonicalize().ok().or(Some(c));
                }
            }
        }
    }

    let fallbacks = [
        PathBuf::from("/usr/local/lib32/librustspeed_preload.so"),
        PathBuf::from("/usr/lib32/librustspeed_preload.so"),
    ];
    fallbacks.into_iter().find(|p| p.exists())
}

fn find_wine_dll(name: &str) -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [dir.join(name), dir.join("../lib").join(name)];
            for c in candidates {
                if c.exists() {
                    return c.canonicalize().ok().or(Some(c));
                }
            }
        }
    }
    None
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).peekable();

    let mut target_override: Option<String> = None;
    let mut force_hook = false;
    let mut enable_wine_dll = false;

    while let Some(arg) = args.peek() {
        if arg == "-h" || arg == "--help" {
            print_help();
            return ExitCode::SUCCESS;
        } else if arg == "-V" || arg == "--version" {
            println!("rustspeed-launch {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        } else if arg == "--target" {
            args.next();
            target_override = args.next();
        } else if arg == "--force" {
            args.next();
            force_hook = true;
        } else if arg == "--wine-dll" {
            args.next();
            enable_wine_dll = true;
        } else if arg == "--no-audio-latency" {
            // Kept for backwards compatibility (audio latency env vars are no longer forced)
            args.next();
        } else if arg == "--" {
            args.next();
            break;
        } else {
            break;
        }
    }

    let Some(program) = args.next() else {
        print_help();
        return ExitCode::from(2);
    };
    let rest: Vec<String> = args.collect();

    // Ensure shared memory file exists before launching the container/game
    let shm = match ShmHandle::open_or_create(None) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[rustspeed-launch] Failed to initialize shared memory: {e}");
            return ExitCode::from(1);
        }
    };
    let shm_path = shm.path().to_string_lossy().into_owned();
    let win_shm_path = format!("Z:{}", shm_path.replace('/', "\\"));
    drop(shm);

    let Some(preload_so) = find_preload_lib() else {
        eprintln!("[rustspeed-launch] Could not locate librustspeed_preload.so.");
        eprintln!("  Build the workspace first (`cargo build --release`) or set RUSTSPEED_PRELOAD_SO.");
        return ExitCode::from(1);
    };

    // Prepend our .so (and optional 32-bit multilib .so) to any existing LD_PRELOAD (preserving Steam overlay!)
    let mut preload_entries = vec![preload_so.to_string_lossy().into_owned()];
    let mut pv_ro_dirs: Vec<String> = Vec::new();
    let mut push_parent_dir = |p: &PathBuf| {
        if let Some(dir) = p.parent() {
            let s = dir.to_string_lossy().into_owned();
            if !s.is_empty() && !pv_ro_dirs.contains(&s) {
                pv_ro_dirs.push(s);
            }
        }
    };
    push_parent_dir(&preload_so);

    if let Some(preload_32) = find_preload_lib_32() {
        push_parent_dir(&preload_32);
        preload_entries.push(preload_32.to_string_lossy().into_owned());
    } else {
        eprintln!(
            "[rustspeed-launch] Warning: librustspeed_preload_32.so not found; 32-bit games will not be hooked. Run ./scripts/build-all.sh"
        );
    }
    if let Ok(existing) = env::var("LD_PRELOAD") {
        if !existing.trim().is_empty() {
            preload_entries.push(existing);
        }
    }
    let new_ld_preload = preload_entries.join(":");

    let mut cmd = Command::new(&program);
    cmd.args(&rest)
        .env("LD_PRELOAD", new_ld_preload)
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("RUSTSPEED_WIN_SHM_PATH", &win_shm_path);

    // Ensure Steam Pressure Vessel containers can read our `.so` directory even when installed
    // under `/usr/local/lib`, `/opt`, or custom paths outside `$HOME`.
    if !pv_ro_dirs.is_empty() {
        let mut combined = env::var("PRESSURE_VESSEL_FILESYSTEMS_RO").unwrap_or_default();
        for dir in pv_ro_dirs {
            if !combined.split(':').any(|e| e == dir) {
                if !combined.is_empty() {
                    combined.push(':');
                }
                combined.push_str(&dir);
            }
        }
        cmd.env("PRESSURE_VESSEL_FILESYSTEMS_RO", combined);
    }

    // If SHM lives outside `/dev/shm` (e.g. `$XDG_RUNTIME_DIR` or custom path), expose it RW.
    if !shm_path.starts_with("/dev/shm/") {
        if let Some(shm_dir) = PathBuf::from(&shm_path).parent() {
            let shm_dir_str = shm_dir.to_string_lossy().into_owned();
            if !shm_dir_str.is_empty() {
                let mut combined = env::var("PRESSURE_VESSEL_FILESYSTEMS_RW").unwrap_or_default();
                if !combined.split(':').any(|e| e == shm_dir_str) {
                    if !combined.is_empty() {
                        combined.push(':');
                    }
                    combined.push_str(&shm_dir_str);
                }
                cmd.env("PRESSURE_VESSEL_FILESYSTEMS_RW", combined);
            }
        }
    }

    // Do NOT force `PIPEWIRE_LATENCY` or `PULSE_LATENCY_MSEC`: modern Proton (`winepipewire`)
    // negotiates its exact WASAPI period (e.g. 512/48000 for XAudio2 2.7), and forcing a larger
    // quantum (1024/2048) exceeds the WASAPI ring buffer and causes rhythmic audio popping!

    if let Some(target) = target_override {
        cmd.env("RUSTSPEED_TARGET", target);
    }
    if force_hook {
        cmd.env("RUSTSPEED_FORCE_HOOK", "1");
    }
    if enable_wine_dll {
        let mut found_any = false;
        if let Some(dll) = find_wine_dll("rustspeed_wine.dll") {
            cmd.env("RUSTSPEED_WINE_DLL", dll);
            found_any = true;
        }
        if let Some(dll32) = find_wine_dll("rustspeed_wine32.dll") {
            cmd.env("RUSTSPEED_WINE_DLL_32", dll32);
            found_any = true;
        }
        if !found_any {
            eprintln!(
                "[rustspeed-launch] Warning: --wine-dll requested, but neither rustspeed_wine.dll nor rustspeed_wine32.dll was found. Run ./scripts/build-all.sh with mingw-w64 installed."
            );
        }
    }

    // Replace current process image so Steam's reaper/PID tracking sees the game directly
    let err = cmd.exec();
    eprintln!("[rustspeed-launch] Failed to exec `{program}`: {err}");
    ExitCode::from(127)
}
