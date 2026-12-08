use std::env;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use rustspeed_core::{armed_sentinel_path, ShmHandle};

/// Case-insensitive anti-cheat markers checked in launch args and working/parent directories.
const ANTICHEAT_MARKERS: &[&str] = &[
    "EasyAntiCheat",
    "BattlEye",
    "start_protected_game.exe",
    "BEService",
    "EAAntiCheat",
    "eac_launcher.exe",
    "GameGuard",
    "nProtect",
    "XignCode",
    "x3.xem",
    "denuvo-anti-cheat",
    "DenuvoAntiCheat",
    "EasyAntiCheat_EOS",
    "BEDaisy",
    "PunkBuster",
    "pbcl",
    "Wellbia",
    "AntiCheatExpert",
    "ACE-Guard",
    "SGuard",
];

fn match_anticheat_str(s: &str) -> Option<&'static str> {
    let lower = s.to_ascii_lowercase();
    ANTICHEAT_MARKERS
        .iter()
        .copied()
        .find(|marker| lower.contains(&marker.to_ascii_lowercase()))
}

/// Inspect command args and directories (each paired with its maximum recursion depth;
/// `0` checks immediate entries only, `3` walks up to 3 levels of subdirectories).
/// Returns the first matched marker immediately.
fn detect_anticheat_marker(
    args: &[String],
    dirs: &[(PathBuf, usize)],
) -> io::Result<Option<&'static str>> {
    for arg in args {
        if let Some(marker) = match_anticheat_str(arg) {
            return Ok(Some(marker));
        }
    }

    for (dir, max_depth) in dirs {
        if let Some(marker) = check_dir_for_anticheat(dir, *max_depth)? {
            return Ok(Some(marker));
        }
    }

    Ok(None)
}

fn check_dir_for_anticheat(dir: &Path, max_depth: usize) -> io::Result<Option<&'static str>> {
    scan_dir_for_anticheat(dir, max_depth, false)
}

fn check_parent_for_anticheat(dir: &Path) -> io::Result<Option<&'static str>> {
    scan_dir_for_anticheat(dir, 0, true)
}

fn scan_dir_for_anticheat(
    dir: &Path,
    max_depth: usize,
    skip_shared_steam_runtimes: bool,
) -> io::Result<Option<&'static str>> {
    if let Some(marker) = match_anticheat_str(&dir.to_string_lossy()) {
        return Ok(Some(marker));
    }

    let steam_common = skip_shared_steam_runtimes
        && dir.file_name().is_some_and(|name| name == "common")
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "steamapps");
    let with_path =
        |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", dir.display()));
    let entries = fs::read_dir(dir).map_err(with_path)?;
    for entry in entries {
        let entry = entry.map_err(with_path)?;
        let name = entry.file_name();
        if steam_common
            && (name.eq_ignore_ascii_case("Proton EasyAntiCheat Runtime")
                || name.eq_ignore_ascii_case("Proton BattlEye Runtime"))
            && entry.file_type().map_err(with_path)?.is_dir()
        {
            continue;
        }
        if let Some(marker) = match_anticheat_str(&name.to_string_lossy()) {
            return Ok(Some(marker));
        }

        if max_depth > 0 {
            let ft = entry.file_type().map_err(with_path)?;
            if ft.is_dir() {
                if let Some(marker) = scan_dir_for_anticheat(&entry.path(), max_depth - 1, false)? {
                    return Ok(Some(marker));
                }
            }
        }
    }

    Ok(None)
}

fn check_game_dir_for_anticheat(
    dir: &Path,
    max_depth: usize,
) -> std::io::Result<Option<&'static str>> {
    scan_dir_for_anticheat(dir, max_depth, false)
}

fn exec_clean(program: &str, rest: &[String]) -> ExitCode {
    let mut cmd = Command::new(program);
    cmd.args(rest);
    let err = cmd.exec();
    eprintln!("[rustspeed-launch] Failed to exec `{program}`: {err}");
    ExitCode::from(127)
}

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
    println!("  --target-exe <name>    Only hook the exact executable basename (case-insensitive)");
    println!("  --game-dir <path>      Also check this game directory for anti-cheat markers");
    println!(
        "  --armed-only           Only inject if one-shot armed sentinel exists (consumes it)"
    );
    println!("  --force                Force hooking non-blacklisted native binaries (bypasses anti-cheat check)");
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
    let mut exact_exe: Option<String> = None;
    let mut game_dir: Option<PathBuf> = None;
    let mut armed_only = false;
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
        } else if arg == "--target-exe" {
            args.next();
            exact_exe = args.next();
            if exact_exe.as_deref().is_none_or(|name| {
                name.trim().is_empty()
                    || name.trim() != name
                    || name.starts_with('-')
                    || name.contains(['/', '\\'])
            }) {
                eprintln!("[rustspeed-launch] --target-exe requires an executable basename.");
                return ExitCode::from(2);
            }
        } else if arg == "--game-dir" {
            args.next();
            let Some(path) = args
                .next()
                .filter(|path| !path.is_empty() && !path.starts_with('-'))
            else {
                eprintln!("[rustspeed-launch] --game-dir requires a directory path.");
                return ExitCode::from(2);
            };
            game_dir = Some(PathBuf::from(path));
        } else if arg == "--armed-only" {
            args.next();
            armed_only = true;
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

    if exact_exe.is_some() && (target_override.is_some() || force_hook || enable_wine_dll) {
        eprintln!("[rustspeed-launch] --target-exe cannot be combined with --target, --force, or --wine-dll.");
        return ExitCode::from(2);
    }
    if game_dir.is_some() && force_hook {
        eprintln!("[rustspeed-launch] --game-dir cannot be combined with --force.");
        return ExitCode::from(2);
    }

    // Fail-closed anti-cheat check (unless --force is explicitly passed)
    if !force_hook {
        if let Some(dir) = &game_dir {
            match check_game_dir_for_anticheat(dir, 3) {
                Ok(Some(marker)) => {
                    eprintln!("[rustspeed-launch] Anti-cheat marker `{marker}` detected in game directory; refusing to launch.");
                    return ExitCode::from(1);
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!(
                        "[rustspeed-launch] Cannot check game directory {}: {e}",
                        dir.display()
                    );
                    return ExitCode::from(1);
                }
            }
        }
        let mut all_args = Vec::with_capacity(1 + rest.len());
        all_args.push(program.clone());
        all_args.extend(rest.iter().cloned());

        let scan = (|| {
            let cwd = env::current_dir()?;
            if let Some(parent) = cwd.parent() {
                if let Some(marker) = check_parent_for_anticheat(parent)? {
                    return Ok(Some(marker));
                }
            }
            detect_anticheat_marker(&all_args, &[(cwd, 3)])
        })();
        match scan {
            Ok(Some(marker)) => {
                eprintln!(
                    "[rustspeed-launch] Warning: anti-cheat marker `{marker}` detected; launching without adding rustspeed injection."
                );
                return exec_clean(&program, &rest);
            }
            Err(error) => {
                eprintln!(
                    "[rustspeed-launch] Warning: anti-cheat scan incomplete ({error}); launching without adding rustspeed injection."
                );
                return exec_clean(&program, &rest);
            }
            Ok(None) => {}
        }
    }

    // One-shot armed sentinel check
    if armed_only {
        let sentinel = armed_sentinel_path();
        if fs::remove_file(&sentinel).is_err() {
            return exec_clean(&program, &rest);
        }
    }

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
        eprintln!(
            "  Build the workspace first (`cargo build --release`) or set RUSTSPEED_PRELOAD_SO."
        );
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

    // Collect optional Wine PE DLL paths before finalizing Pressure Vessel mounts
    let mut wine_dll_dirs: Vec<String> = Vec::new();
    let wine_dll_64 = if enable_wine_dll {
        find_wine_dll("rustspeed_wine.dll")
    } else {
        None
    };
    let wine_dll_32 = if enable_wine_dll {
        find_wine_dll("rustspeed_wine32.dll")
    } else {
        None
    };
    for dll in wine_dll_64.iter().chain(wine_dll_32.iter()) {
        push_parent_dir(dll);
        if let Some(dir) = dll.parent() {
            let s = dir.to_string_lossy().into_owned();
            if !s.is_empty() && !wine_dll_dirs.contains(&s) {
                wine_dll_dirs.push(s);
            }
        }
    }

    // Ensure Steam Pressure Vessel containers can read our `.so` (and optional `.dll`) directory
    // even when installed under `/usr/local/lib`, `/opt`, or custom paths outside `$HOME`.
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
        cmd.env("RUSTSPEED_TARGET", target)
            .env_remove("RUSTSPEED_TARGET_EXE");
    }
    if let Some(exe) = exact_exe {
        cmd.env("RUSTSPEED_TARGET_EXE", exe)
            .env_remove("RUSTSPEED_FORCE_HOOK")
            .env_remove("RUSTSPEED_TARGET");
    }
    if force_hook {
        cmd.env("RUSTSPEED_FORCE_HOOK", "1");
    }
    if enable_wine_dll {
        let mut found_any = false;
        if let Some(dll) = wine_dll_64 {
            cmd.env("RUSTSPEED_WINE_DLL", dll);
            found_any = true;
        }
        if let Some(dll32) = wine_dll_32 {
            cmd.env("RUSTSPEED_WINE_DLL_32", dll32);
            found_any = true;
        }
        if !wine_dll_dirs.is_empty() {
            let mut combined = env::var("WINEDLLPATH").unwrap_or_default();
            for dir in wine_dll_dirs {
                if !combined.split(':').any(|e| e == dir) {
                    if !combined.is_empty() {
                        combined.push(':');
                    }
                    combined.push_str(&dir);
                }
            }
            cmd.env("WINEDLLPATH", combined);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "rustspeed_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_anticheat_in_command_args() {
        let args = vec![
            "/proton/proton".to_string(),
            "run".to_string(),
            "/games/EldenRing/start_protected_game.exe".to_string(),
        ];
        assert_eq!(
            detect_anticheat_marker(&args, &[]).unwrap(),
            Some("start_protected_game.exe")
        );

        let eac_args = vec!["C:\\Games\\Foo\\EAC_Launcher.exe".to_string()];
        assert_eq!(
            detect_anticheat_marker(&eac_args, &[]).unwrap(),
            Some("eac_launcher.exe")
        );
    }

    #[test]
    fn detects_anticheat_in_directory_entries() {
        let root = unique_temp_dir("ac_dir");
        let sub = root.join("Binaries");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(root.join("EasyAntiCheat")).unwrap();

        let args = vec!["/games/SinglePlayer/game.exe".to_string()];
        // Shallow check of parent dir (root) detects EasyAntiCheat
        assert_eq!(
            detect_anticheat_marker(&args, &[(root.clone(), 0), (sub.clone(), 3)]).unwrap(),
            Some("EasyAntiCheat")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_anticheat_nested_depth_3() {
        let root = unique_temp_dir("ac_depth3");
        let nested = root.join("Binaries").join("Win64").join("AntiCheat");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("EasyAntiCheat_EOS.dll"), b"").unwrap();

        let args = vec!["/games/SinglePlayer/game.exe".to_string()];
        assert!(detect_anticheat_marker(&args, &[(root.clone(), 3)])
            .unwrap()
            .is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignores_anticheat_beyond_depth_3() {
        let root = unique_temp_dir("ac_depth4");
        let too_deep = root.join("a").join("b").join("c").join("d");
        fs::create_dir_all(&too_deep).unwrap();
        fs::write(too_deep.join("EasyAntiCheat_EOS.dll"), b"").unwrap();

        let args = vec!["/games/SinglePlayer/game.exe".to_string()];
        assert_eq!(
            detect_anticheat_marker(&args, &[(root.clone(), 3)]).unwrap(),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_expanded_anticheat_markers() {
        let root = unique_temp_dir("ac_expanded");

        for (idx, (filename, expected)) in [
            ("GameGuard.des", "GameGuard"),
            ("XignCode_x64.xem", "XignCode"),
            ("DenuvoAntiCheat.dll", "DenuvoAntiCheat"),
            ("x3.xem", "x3.xem"),
            ("BEDaisy.sys", "BEDaisy"),
            ("ACE-Guard64.dll", "ACE-Guard"),
        ]
        .iter()
        .enumerate()
        {
            let case_dir = root.join(format!("case_{idx}"));
            fs::create_dir_all(&case_dir).unwrap();
            fs::write(case_dir.join(filename), b"").unwrap();
            assert_eq!(
                detect_anticheat_marker(&[], &[(case_dir.clone(), 0)]).unwrap(),
                Some(*expected)
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn allows_clean_single_player_game() {
        let root = unique_temp_dir("clean_dir");
        fs::write(root.join("game.exe"), b"").unwrap();

        let args = vec!["/games/Hades/Hades.exe".to_string()];
        assert_eq!(
            detect_anticheat_marker(&args, &[(root.clone(), 3)]).unwrap(),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parent_scan_ignores_only_shared_steam_runtimes() {
        let root = unique_temp_dir("steam_runtime");
        let common = root.join("steamapps").join("common");
        let game = common.join("Boltgun2");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(common.join("Proton EasyAntiCheat Runtime")).unwrap();
        fs::create_dir_all(common.join("Proton BattlEye Runtime")).unwrap();

        assert_eq!(check_parent_for_anticheat(&common).unwrap(), None);
        assert_eq!(check_dir_for_anticheat(&game, 3).unwrap(), None);

        fs::create_dir_all(game.join("EasyAntiCheat")).unwrap();
        assert_eq!(
            check_dir_for_anticheat(&game, 3).unwrap(),
            Some("EasyAntiCheat")
        );
        fs::create_dir_all(common.join("EasyAntiCheat")).unwrap();
        assert_eq!(
            check_parent_for_anticheat(&common).unwrap(),
            Some("EasyAntiCheat")
        );

        let other = root.join("other");
        fs::create_dir_all(other.join("Proton EasyAntiCheat Runtime")).unwrap();
        assert_eq!(
            check_parent_for_anticheat(&other).unwrap(),
            Some("EasyAntiCheat")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn game_directory_check_detects_nested_markers_and_reports_missing_directory() {
        let root = unique_temp_dir("game_dir");
        let nested = root.join("Binaries").join("Win64");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("EasyAntiCheat.dll"), b"").unwrap();
        assert_eq!(
            check_game_dir_for_anticheat(&root, 3).unwrap(),
            Some("EasyAntiCheat")
        );
        assert!(check_game_dir_for_anticheat(&root.join("missing"), 3).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn automatic_scan_reports_inaccessible_directories() {
        let root = unique_temp_dir("scan_error");
        let missing = root.join("missing");
        let error = detect_anticheat_marker(&[], &[(missing.clone(), 3)]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains(&missing.display().to_string()));
        fs::remove_dir_all(&root).unwrap();
    }
}
