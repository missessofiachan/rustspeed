use std::fs;

/// Linux / Steam Pressure Vessel / Wine background daemons and shell utilities that must
/// NEVER be speed-hacked, otherwise IPC timeouts, audio pipelines, or container launches can break.
const BLACKLIST_BASENAMES: &[&str] = &[
    // Shells & common wrapper utilities
    "sh",
    "bash",
    "dash",
    "zsh",
    "fish",
    "python",
    "python3",
    "perl",
    "awk",
    "gawk",
    "mawk",
    "sed",
    "grep",
    "env",
    "dirname",
    "basename",
    "readlink",
    "realpath",
    "uname",
    "cat",
    "ls",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "chmod",
    "chown",
    "ln",
    "touch",
    "find",
    "xargs",
    "tr",
    "cut",
    "head",
    "tail",
    "sort",
    "uniq",
    "wc",
    "ps",
    "pgrep",
    "pkill",
    "kill",
    "sleep",
    "true",
    "false",
    "test",
    "[",
    "expr",
    "id",
    "whoami",
    "which",
    "ldconfig",
    "ldd",
    "file",
    "patchelf",
    "gdb",
    "strace",
    // Steam / Pressure Vessel / UMU / desktop launchers & overlays
    "bwrap",
    "srt-bwrap",
    "pv-adverb",
    "pressure-vessel-wrap",
    "pressure-vessel-adverb",
    "pressure-vessel-launcher",
    "pressure-vessel-launch",
    "steam-launch-wrapper",
    "steam-runtime-launch-client",
    "steam-runtime-supervisor",
    "steam-runtime-launcher-service",
    "steam-runtime-check-requirements",
    "umu-run",
    "umu-shim",
    "proton",
    "steam-proton",
    "protonfixes",
    "winetricks",
    "lutris-wrapper",
    "reaper",
    "fossilize_replay",
    "gamemoderun",
    "mangohud",
    "gamescope",
    "xdg-open",
    "xdg-mime",
    "xdg-settings",
    "zenity",
    "kdialog",
    "notify-send",
    "dbus-launch",
    "dbus-daemon",
    "pulseaudio",
    "pipewire",
    "wireplumber",
    // Wine / Proton background daemons & Windows system helpers
    "wineserver",
    "wineserver64",
    "wineserver32",
    "wineboot.exe",
    "winepath.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "explorer.exe",
    "rpcss.exe",
    "tabtip.exe",
    "conhost.exe",
    "rundll32.exe",
    "reg.exe",
    "regedit.exe",
    "cmd.exe",
    "powershell.exe",
    "net.exe",
    "attrib.exe",
    "schtasks.exe",
    "wevtutil.exe",
    "mscorsvw.exe",
    "start.exe",
    "winedbg.exe",
    "winemenubuilder.exe",
    "lsass.exe",
    "xalia.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "steamerrorreporter.exe",
    "battle.net.exe",
    "battle.net launcher.exe",
    "battle.net helper.exe",
    "agent.exe",
    "eadesktop.exe",
    "ealauncher.exe",
    "eabackgroundservice.exe",
    "easteamproxy.exe",
    "origin.exe",
    "originwebhelperservice.exe",
    "ubisoftconnect.exe",
    "upc.exe",
    "ubisoftgamelauncher.exe",
    "ubisoftgamelauncher64.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "galaxyclient.exe",
    "galaxyclientservice.exe",
    "rockstargameslauncher.exe",
    "rockstarservice.exe",
    "crashhandler.exe",
    "crashreporter.exe",
    "bugsplatmonitor.exe",
    "bugsplathd.exe",
    "bsndrpt.exe",
    "crs-handler.exe",
    "unitycrashhandler64.exe",
    "unitycrashhandler32.exe",
    "ue4prereqsetup_x64.exe",
    "ueprereqsetup_x64.exe",
    "vc_redist.x64.exe",
    "vc_redist.x86.exe",
    "dxsetup.exe",
    "dotnet.exe",
    "eac_launcher.exe",
    // rustspeed itself
    "rustspeed-gui",
    "rustspeed-cli",
    "rustspeed-launch",
];

/// Basename prefixes for Steam Runtime / Pressure Vessel / dynamic linker helpers.
const BLACKLIST_PREFIXES: &[&str] = &[
    "pressure-vessel-",
    "steam-runtime-",
    "srt-",
    "pv-",
    "ld-linux",
    "python3.",
];

/// Wine loader binaries that should only be hooked when launching a non-blacklisted `.exe`.
const WINE_LOADERS: &[&str] = &[
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloader",
    "wine-staging",
    "wine64-staging",
    "wine-tkg",
    "wine64-tkg",
];

fn is_blacklisted(base: &str) -> bool {
    BLACKLIST_BASENAMES.contains(&base) || BLACKLIST_PREFIXES.iter().any(|p| base.starts_with(p))
}

/// Read `/proc/self/cmdline` as a list of NUL-separated arguments.
pub fn read_self_cmdline() -> Vec<String> {
    let Ok(bytes) = fs::read("/proc/self/cmdline") else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Extract the lowercase basename from a Linux or Windows path (handling both `/` and `\`).
pub fn basename_lower(arg: &str) -> String {
    arg.rsplit(['/', '\\'])
        .next()
        .unwrap_or(arg)
        .to_ascii_lowercase()
}

/// Runtime environment hints used for auto-detection and Steam AppID / install-path matching.
#[derive(Debug, Default, Clone)]
pub struct ProcessEnv {
    /// True when running inside a Wine/Proton child process (e.g. `WINESERVERSOCKET` or
    /// `WINEPRELOADRESERVE` is set), which also catches games that overwrite `argv[0]`.
    pub is_wine_child: bool,
    /// `STEAM_COMPAT_APP_ID` or `SteamAppId`, if present.
    pub steam_app_id: Option<String>,
    /// `STEAM_COMPAT_INSTALL_PATH`, if present.
    pub steam_install_path: Option<String>,
}

impl ProcessEnv {
    pub fn from_current_env() -> Self {
        let is_wine_child = std::env::var_os("WINESERVERSOCKET").is_some()
            || std::env::var_os("WINEPRELOADRESERVE").is_some();
        let steam_app_id = std::env::var("STEAM_COMPAT_APP_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("SteamAppId")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let steam_install_path = std::env::var("STEAM_COMPAT_INSTALL_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self {
            is_wine_child,
            steam_app_id,
            steam_install_path,
        }
    }
}

fn matches_steam_app_id(filter_lower: &str, app_id: &str) -> bool {
    let id = app_id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return false;
    }
    filter_lower == id
        || filter_lower == format!("app{id}")
        || filter_lower == format!("steam_app_{id}")
}

/// Decide whether the current process should be hooked, and return its display name if so.
#[cfg(test)]
pub fn should_hook_process(
    args: &[String],
    target_filter: &str,
    force_hook: Option<&str>,
) -> Option<String> {
    should_hook_process_with_env(
        args,
        target_filter,
        None,
        force_hook,
        &ProcessEnv::default(),
    )
}

/// Decide whether the current process should be hooked using explicit environment hints.
#[cfg(test)]
pub fn should_hook_process_with_env(
    args: &[String],
    target_filter: &str,
    exact_exe: Option<&str>,
    force_hook: Option<&str>,
    env: &ProcessEnv,
) -> Option<String> {
    decide_process(args, target_filter, exact_exe, force_hook, env).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum BypassReason {
    MissingCommand,
    ProtectedProcess,
    InvalidExactTarget,
    ExactTargetMismatch,
    WineExecutableMissing,
    NativeNeedsTarget,
    FilterMismatch,
}

impl BypassReason {
    pub fn message(&self) -> &'static str {
        match self {
            Self::MissingCommand => "process command line is unavailable",
            Self::ProtectedProcess => "protected launcher, helper, or system process",
            Self::InvalidExactTarget => "invalid exact executable target",
            Self::ExactTargetMismatch => "executable does not match the exact target",
            Self::WineExecutableMissing => "Wine loader has no executable argument",
            Self::NativeNeedsTarget => "native process needs a target filter or explicit force",
            Self::FilterMismatch => "process does not match the target filter",
        }
    }
}

pub fn decide_process(
    args: &[String],
    target_filter: &str,
    exact_exe: Option<&str>,
    force_hook: Option<&str>,
    env: &ProcessEnv,
) -> Result<String, BypassReason> {
    if args.is_empty() {
        return Err(BypassReason::MissingCommand);
    }

    let first_base = basename_lower(&args[0]);

    if let Some(target) = exact_exe {
        let target = target.trim().to_ascii_lowercase();
        if target.is_empty() || target.contains(['/', '\\']) {
            return Err(BypassReason::InvalidExactTarget);
        }
        if is_blacklisted(&first_base) {
            return Err(BypassReason::ProtectedProcess);
        }
        let executable = if WINE_LOADERS.contains(&first_base.as_str()) {
            args.iter()
                .skip(1)
                .map(|arg| basename_lower(arg))
                .find(|base| base.ends_with(".exe"))
        } else {
            Some(first_base)
        };
        return match executable {
            Some(base) if is_blacklisted(&base) => Err(BypassReason::ProtectedProcess),
            Some(base) if base == target => Ok(base),
            Some(_) => Err(BypassReason::ExactTargetMismatch),
            None => Err(BypassReason::WineExecutableMissing),
        };
    }

    // Explicit test/native override
    if let Some(force) = force_hook {
        if force == "all" {
            return Ok(first_base);
        }
        if force == "1" || force.eq_ignore_ascii_case("true") {
            if !is_blacklisted(&first_base) {
                return Ok(first_base);
            }
            return Err(BypassReason::ProtectedProcess);
        }
    }

    // Never hook known shell / container / wineserver / runtime helper binaries
    if is_blacklisted(&first_base) {
        return Err(BypassReason::ProtectedProcess);
    }

    // Look for a Windows `.exe` argument (Proton launches `wine64-preloader /path/to/Game.exe`
    // or `C:\...\Game.exe` directly as argv[0] after Wine replaces argv).
    let exe_name = args
        .iter()
        .map(|a| basename_lower(a))
        .find(|base| base.ends_with(".exe"));

    // Always protect critical Wine daemons even if matched by auto-detect or a broad filter.
    if let Some(ref exe) = exe_name {
        if is_blacklisted(exe) {
            return Err(BypassReason::ProtectedProcess);
        }
    } else if WINE_LOADERS.contains(&first_base.as_str()) {
        return Err(BypassReason::WineExecutableMissing);
    }

    let filter_trimmed = target_filter.trim().to_ascii_lowercase();

    // Auto-detect mode when Target Filter is empty: hook any non-blacklisted Windows `.exe`
    // or Wine child process (catching games that overwrite `argv[0]`, e.g. `game=prophecy`).
    if filter_trimmed.is_empty() {
        if let Some(exe) = exe_name {
            return Ok(exe);
        }
        if env.is_wine_child {
            return Ok(first_base);
        }
        return Err(BypassReason::NativeNeedsTarget);
    }

    let joined = args.join(" ").to_ascii_lowercase();
    let matched = joined.contains(&filter_trimmed)
        || env
            .steam_app_id
            .as_deref()
            .is_some_and(|id| matches_steam_app_id(&filter_trimmed, id))
        || env
            .steam_install_path
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().contains(&filter_trimmed));

    if matched {
        return Ok(exe_name.unwrap_or(first_base));
    }

    Err(BypassReason::FilterMismatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_reasons_identify_protection_and_target_failures() {
        let env = ProcessEnv::default();
        let decide = |args: &[&str], filter: &str, exact: Option<&str>| {
            decide_process(
                &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
                filter,
                exact,
                None,
                &env,
            )
        };
        assert_eq!(decide(&[], "", None), Err(BypassReason::MissingCommand));
        assert_eq!(
            decide(&["Battle.net.exe"], "", None),
            Err(BypassReason::ProtectedProcess)
        );
        assert_eq!(
            decide(&["other.exe"], "", Some("game.exe")),
            Err(BypassReason::ExactTargetMismatch)
        );
        assert_eq!(
            decide(&["wine64-preloader"], "", Some("game.exe")),
            Err(BypassReason::WineExecutableMissing)
        );
        assert_eq!(
            decide(&["native-game"], "", None),
            Err(BypassReason::NativeNeedsTarget)
        );
        assert_eq!(
            decide(&["game.exe"], "other", None),
            Err(BypassReason::FilterMismatch)
        );
    }

    #[test]
    fn skips_wineserver_and_helpers() {
        assert_eq!(
            should_hook_process(&["/proton/bin/wineserver".into()], "", None),
            None
        );
        assert_eq!(
            should_hook_process(
                &[
                    "/proton/bin/wine64-preloader".into(),
                    "C:\\windows\\system32\\services.exe".into()
                ],
                "",
                None
            ),
            None
        );
        assert_eq!(
            should_hook_process(
                &["pv-adverb".into(), "--".into(), "game.exe".into()],
                "",
                None
            ),
            None
        );
        assert_eq!(
            should_hook_process(&["/usr/bin/bash".into(), "launch.sh".into()], "", None),
            None
        );
        assert_eq!(
            should_hook_process(&["steam-runtime-supervisor".into()], "", None),
            None
        );
        assert_eq!(
            should_hook_process(&["/proton/bin/wine64-preloader".into()], "", None),
            None
        );
    }

    #[test]
    fn skips_store_clients_and_helpers() {
        for name in [
            "Battle.net.exe",
            "Battle.net Launcher.exe",
            "Agent.exe",
            "EADesktop.exe",
            "EALauncher.exe",
            "Origin.exe",
            "UbisoftConnect.exe",
            "upc.exe",
            "EpicGamesLauncher.exe",
            "EpicWebHelper.exe",
            "GalaxyClient.exe",
            "RockstarGamesLauncher.exe",
        ] {
            assert_eq!(
                should_hook_process(&[name.into()], "", None),
                None,
                "{name}"
            );
            assert_eq!(
                should_hook_process(&["wine64-preloader".into(), name.into()], "exe", None),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn auto_detects_proton_and_wine_games_when_target_filter_empty() {
        let proton_args = vec![
            "/home/user/.steam/proton/files/bin/wine64-preloader".to_string(),
            "Z:\\home\\user\\Games\\EldenRing\\eldenring.exe".to_string(),
        ];
        assert_eq!(
            should_hook_process(&proton_args, "", None),
            Some("eldenring.exe".to_string())
        );
        assert_eq!(
            should_hook_process(&proton_args, "   ", None),
            Some("eldenring.exe".to_string())
        );

        // Wine child process that overwrote argv[0] (e.g. Inquisitor - Martyr: `game=prophecy`)
        let wine_env = ProcessEnv {
            is_wine_child: true,
            ..Default::default()
        };
        let renamed_args = vec!["game=prophecy".to_string(), "offline=1".to_string()];
        assert_eq!(
            should_hook_process_with_env(&renamed_args, "", None, None, &wine_env),
            Some("game=prophecy".to_string())
        );

        // Native Linux binaries still require a filter or force_hook when not a Wine child
        let native_args = vec![
            "/home/user/.local/share/Steam/steamapps/common/Hollow Knight/hollow_knight.x86_64"
                .to_string(),
        ];
        assert_eq!(should_hook_process(&native_args, "", None), None);
    }

    #[test]
    fn matches_steam_app_id_and_install_path() {
        let env = ProcessEnv {
            is_wine_child: true,
            steam_app_id: Some("1042800".to_string()),
            steam_install_path: Some(
                "/mnt/games/SteamLibrary/steamapps/common/Warhammer 40,000 Inquisitor - Martyr"
                    .to_string(),
            ),
        };
        let args = vec!["game=prophecy".to_string(), "offline=1".to_string()];

        assert_eq!(
            should_hook_process_with_env(&args, "app1042800", None, None, &env),
            Some("game=prophecy".to_string())
        );
        assert_eq!(
            should_hook_process_with_env(&args, "1042800", None, None, &env),
            Some("game=prophecy".to_string())
        );
        assert_eq!(
            should_hook_process_with_env(&args, "steam_app_1042800", None, None, &env),
            Some("game=prophecy".to_string())
        );
        assert_eq!(
            should_hook_process_with_env(&args, "inquisitor", None, None, &env),
            Some("game=prophecy".to_string())
        );
        assert_eq!(
            should_hook_process_with_env(&args, "app999999", None, None, &env),
            None
        );

        // Blacklisted Wine helpers are still never hooked even with a matching AppID
        assert_eq!(
            should_hook_process_with_env(
                &["C:\\windows\\system32\\winedevice.exe".into()],
                "app1042800",
                None,
                None,
                &env
            ),
            None
        );
    }

    #[test]
    fn hooks_proton_game_exe_with_target_filter() {
        let args = vec![
            "/home/user/.steam/proton/files/bin/wine64-preloader".to_string(),
            "Z:\\home\\user\\Games\\EldenRing\\eldenring.exe".to_string(),
        ];
        assert_eq!(
            should_hook_process(&args, "eldenring", None),
            Some("eldenring.exe".to_string())
        );
    }

    #[test]
    fn respects_target_filter() {
        let args = vec!["Z:\\Games\\Hades\\Hades.exe".to_string()];
        assert_eq!(should_hook_process(&args, "eldenring", None), None);
        assert_eq!(
            should_hook_process(&args, "hades", None),
            Some("hades.exe".to_string())
        );

        let native_args = vec!["/opt/celeste/Celeste.bin.x86_64".to_string()];
        assert_eq!(should_hook_process(&native_args, "hollow", None), None);
        assert_eq!(
            should_hook_process(&native_args, "celeste", None),
            Some("celeste.bin.x86_64".to_string())
        );
    }

    #[test]
    fn respects_force_hook_for_native_tests() {
        let args = vec!["/tmp/fake_game_bench".to_string()];
        assert_eq!(should_hook_process(&args, "", None), None);
        assert_eq!(
            should_hook_process(&args, "", Some("1")),
            Some("fake_game_bench".to_string())
        );
        assert_eq!(
            should_hook_process(&["/bin/sh".into()], "", Some("1")),
            None
        );
        assert_eq!(
            should_hook_process(&["/bin/sh".into()], "", Some("all")),
            Some("sh".to_string())
        );
    }

    #[test]
    fn exact_target_matches_only_the_executable_not_arguments_or_environment() {
        let env = ProcessEnv {
            is_wine_child: true,
            steam_app_id: Some("game.exe".into()),
            steam_install_path: Some("/games/game.exe".into()),
        };
        let decide = |args: &[&str], target: &str, force: Option<&str>| {
            should_hook_process_with_env(
                &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
                "",
                Some(target),
                force,
                &env,
            )
        };
        assert_eq!(
            decide(&["C:\\Games\\GAME.EXE"], "game.exe", None),
            Some("game.exe".into())
        );
        assert_eq!(
            decide(
                &["wine64-preloader", "Z:\\Games\\Game.exe"],
                "game.exe",
                None
            ),
            Some("game.exe".into())
        );
        assert_eq!(
            decide(&["other.exe", "game.exe"], "game.exe", Some("all")),
            None
        );
        assert_eq!(
            decide(
                &["wine64-preloader", "other.exe", "game.exe"],
                "game.exe",
                None
            ),
            None
        );
        assert_eq!(decide(&["game.exe"], "", Some("all")), None);
        assert_eq!(decide(&["game.exe"], "/games/game.exe", None), None);
        assert_eq!(
            decide(&["Battle.net.exe", "game.exe"], "game.exe", None),
            None
        );
        assert_eq!(decide(&["agent.exe"], "agent.exe", Some("all")), None);
    }
}
