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

/// Decide whether the current process should be hooked, and return its display name if so.
pub fn should_hook_process(
    args: &[String],
    target_filter: &str,
    force_hook: Option<&str>,
) -> Option<String> {
    if args.is_empty() {
        return None;
    }

    let first_base = basename_lower(&args[0]);

    // Explicit test/native override
    if let Some(force) = force_hook {
        if force == "all" {
            return Some(first_base);
        }
        if force == "1" || force.eq_ignore_ascii_case("true") {
            if !is_blacklisted(&first_base) {
                return Some(first_base);
            }
            return None;
        }
    }

    // Never hook known shell / container / wineserver / runtime helper binaries
    if is_blacklisted(&first_base) {
        return None;
    }

    // Look for a Windows `.exe` argument (Proton launches `wine64-preloader /path/to/Game.exe`
    // or `C:\...\Game.exe` directly as argv[0] after Wine replaces argv).
    let exe_name = args
        .iter()
        .map(|a| basename_lower(a))
        .find(|base| base.ends_with(".exe"));

    // Fail closed: require an explicit target filter when RUSTSPEED_FORCE_HOOK is not set.
    let filter_trimmed = target_filter.trim().to_ascii_lowercase();
    if filter_trimmed.is_empty() {
        return None;
    }

    let joined = args.join(" ").to_ascii_lowercase();
    if joined.contains(&filter_trimmed) {
        // Still protect critical Wine daemons even with a broad filter
        if let Some(ref exe) = exe_name {
            if is_blacklisted(exe) {
                return None;
            }
            return Some(exe.clone());
        }
        if WINE_LOADERS.contains(&first_base.as_str()) {
            return None;
        }
        return Some(first_base);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn fails_closed_when_target_filter_empty() {
        let proton_args = vec![
            "/home/user/.steam/proton/files/bin/wine64-preloader".to_string(),
            "Z:\\home\\user\\Games\\EldenRing\\eldenring.exe".to_string(),
        ];
        assert_eq!(should_hook_process(&proton_args, "", None), None);
        assert_eq!(should_hook_process(&proton_args, "   ", None), None);

        let native_args = vec![
            "/home/user/.local/share/Steam/steamapps/common/Hollow Knight/hollow_knight.x86_64"
                .to_string(),
        ];
        assert_eq!(should_hook_process(&native_args, "", None), None);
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
}
