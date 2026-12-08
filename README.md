<div align="center">

# ⚡ `rustspeed`

**Speedhack & Bullet-Time any game on Linux** — Steam Proton, Wine, and Linux Native.  
*Made with ❤️ in Rust.*

[![Language: Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform: Linux](https://img.shields.io/badge/Linux-Wayland%20%26%20X11-blue?logo=linux)](https://www.kernel.org/)
[![Proton & Wine](https://img.shields.io/badge/Steam%20Proton%20%7C%20Wine%20%7C%20Native-64--bit%20%26%2032--bit-brightgreen)](https://store.steampowered.com/)
[![License: MIT](https://img.shields.io/badge/License-MIT-lightgrey.svg)](LICENSE)

<br />
<br />

<img src="docs/screenshot.png" alt="rustspeed GUI control panel hooked into Warhammer 40,000: Boltgun 2" width="380" />

</div>

---

Whether you want **cinematic bullet-time (`0.25x`)** to dodge a boss attack, **instant turbo (`3x`–`10x`)** to breeze through grinding and long walk-backs, or **hold-to-slow-mo on a mouse side button**, `rustspeed` gives you Cheat-Engine-style time control built natively for modern Linux gaming — including **Wayland**, **Gamescope**, **Steam Pressure Vessel**, **Flatpak**, **Proton `NTSYNC` & `fsync`**, and both **64-bit & 32-bit** games.

## ✨ Features

- **⚡ Speedhack & Bullet-Time (`0.05x` – `50.0x`)** — Instant toggle, quick presets, fine stepping, and **momentary Hold-to-Turbo / Hold-to-Slow-Mo** (defaults to `Mouse5` / `Mouse4`, rebindable to any keyboard key including `F13`–`F24`, mouse button, gamepad button, or Steam Controller / Steam Deck / pro-controller back paddles).
- **🌊 Butter-Smooth 120 ms Exponential Ramping** — Analytically integrated, sampling-rate-invariant speed transitions prevent physics explosions, ragdoll glitches, and animation snaps when switching speeds mid-frame.
- **🎧 Smart Audio, Media & GPU Thread Bypass** — Automatically detects both named (`prctl` + `pthread_setname_np`) and unnamed (`pthread_create` + `dladdr`) PipeWire, PulseAudio, ALSA, JACK, Wine audio (`winmm`/`wasapi`/`dsound`/`mmcss`), FMOD/FAudio/Wwise/OpenAL/XAudio/Bink, GStreamer cutscene, DXVK/Vulkan, and Unreal `RTHeartBeat` threads so audio stays crisp and cutscenes don't desync.
- **🍷 Deep Steam Proton & Wine Compatibility (64-bit & 32-bit)**
  - **Wait-Free SeqLock Shared Memory** in `/dev/shm` with container/Flatpak PID-namespace + heartbeat liveness tracking, plus automatic `PRESSURE_VESSEL_FILESYSTEMS_RO`/`_RW` export in `rustspeed-launch`.
  - **In-Process `KUSER_SHARED_DATA` (`0x7ffe0000`) Virtualization** — Keeps `GetTickCount`, `GetTickCount64`, and `timeGetTime` in sync with `CLOCK_MONOTONIC`, and clears `QpcBypassEnabled` (`0x3c6`) so modern Proton's `QueryPerformanceCounter` (UE4/UE5 games) routes cleanly through hooked `clock_gettime` without needing `RDTSC` trapping.
  - **Unified Monotonic Clock Coherence** — `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_RAW`, `CLOCK_MONOTONIC_COARSE`, and `CLOCK_BOOTTIME` share a consistent virtual timeline even when queried lazily mid-session.
  - **Proton `NTSYNC` (`ioctl`) & `fsync` (`SYS_futex_waitv` / `SYS_futex`)** — Translates virtual-clock deadlines so timed waits never stall when virtual time drifts ahead of real time.
  - **Full 32-bit `_TIME_BITS=64` Support** (`__clock_gettime64`, `__ioctl_time64`, `__nanosleep64`, `__timerfd_settime64`, etc.) for classic 32-bit Proton and native Linux titles.
  - **Opt-In Hardware `RDTSC` / `RDTSCP` Trapping** — Seamless hardware-anchored `SIGSEGV` (`SA_ONSTACK`) emulation with CPUID leaf `0x15` calibration and `fork()` reset for rare raw-TSC engines.
  - **Optional Windows PE Hook DLLs (`rustspeed_wine.dll` / `rustspeed_wine32.dll`)** — Cross-compiled MinGW PE64/PE32 DLLs with wait-free SeqLock IAT hooks, dynamic `LoadLibrary` patching, audio-DLL exclusions, and automatic double-scaling guard when `librustspeed_preload.so` is active.
- **🛡️ Fail-Closed Single-Player Safety & Isolation**
  - **Smart Target Filtering & Proton Auto-Detect** — When no target filter is set, `rustspeed-preload` automatically hooks non-blacklisted Proton/Wine `.exe` and Wine child processes (including games that overwrite `argv[0]`) while failing closed (`STATE_BYPASS`) for native Linux binaries unless `--target` (`RUSTSPEED_TARGET`), SHM target filter, or `--force` (`RUSTSPEED_FORCE_HOOK`) is set. Substring filters match process command lines, Steam AppIDs (`1042800`, `app1042800`, `steam_app_1042800`), and `STEAM_COMPAT_INSTALL_PATH`; `--target-exe` instead matches the exact executable basename. Common Battle.net, EA, Ubisoft, Epic, GOG and Rockstar clients are excluded. `rustspeed-wine-dll` remains fail-closed unless `RUSTSPEED_TARGET` matches.
  - **Automatic Anti-Cheat Guard** — `rustspeed-launch` scans launch arguments, the game directory (recursively up to depth 3, skipping symlinks), and the parent directory for common anti-cheat markers (`EasyAntiCheat`, `EasyAntiCheat_EOS`, `BattlEye`, `BEService`, `BEDaisy`, `EAAntiCheat`, `GameGuard`, `nProtect`, `XignCode`, `DenuvoAntiCheat`, `PunkBuster`, `AntiCheatExpert`, `ACE-Guard`, `SGuard`, etc.) and launches cleanly without injecting if any are detected. Known shared Proton anti-cheat runtime directories in `steamapps/common` are ignored only when scanning the game's parent, not the game itself.
  - **One-Shot `--armed-only` Mode** — Arm a single upcoming game launch from the GUI (**Arm Next Launch**) or CLI (`rustspeed-cli arm`); `rustspeed-launch --armed-only` consumes the sentinel (`$XDG_RUNTIME_DIR/rustspeed.armed`) immediately and launches cleanly without injection whenever disarmed.
- **🖥️ Sleek `egui` Control Panel + Headless `evdev` Daemon**
  - Live ramped vs. target speed **sparkline graph**, calls/sec rate, virtual clock drift, per-process `Unhook`/`Rehook`, live **`ARMED` / `DISARMED`** status badge + **Arm Next Launch** toggle, and automatic **per-game saved profiles**.
  - Event-driven `poll()` + `inotify` **hotplug global hotkeys** (with `uaccess` ACL rescan & disconnect hold-release safety) that work natively on **Wayland**, fullscreen **Gamescope**, and **X11**.
  - Automatic **dual-controller guard** so `rustspeed-cli daemon` yields hotkeys while `rustspeed-gui` is open and resumes when you close it.
  - Built-in **`rustspeed-cli doctor`** self-check, active clock-source telemetry (`clocks=[mono,mono_raw,kuser,rdtsc,wait,real]`), and machine-readable `rustspeed-cli status --json` (including armed state) for **Waybar / Polybar / EWW / MangoHud** status bars.
  - Crash-atomic configuration saves with explicit GUI/CLI error reporting.
  - Fail-closed SHM process-slot registration: if all process slots are occupied, new hooks bypass instead of entering an invalid state.

---

## 🚀 Quick Start

### 1. Build
```bash
git clone <your-repo-url> rustspeed
cd rustspeed
./build-and-install.sh
```

The interactive builder installs to `~/.local/bin` and `~/.local/lib` by default.
Use `./build-and-install.sh --full` for non-interactive build and install,
`--no-install` to build only, `--test` to run workspace tests, or
`--dest /path/to/prefix` to change the installation prefix. The release builder
uses `scripts/build-all.sh` for the cross-builds below.

The builder uses `sccache` automatically where available (`--no-sccache` disables it).
Additional options include `--quick` for a separate, non-LTO build; `--timings` for
Cargo reports; `--jobs N`; `--instrumented` for frame pointers and debug information;
`--native` for CPU-specific, non-portable binaries; and `--mold` for Linux linking.
Mold is not used for Windows PE DLLs. Combine these options as needed, for example
`./build-and-install.sh --quick --mold --jobs 4 --no-install`.

> **32-bit Games & Optional Windows PE DLLs**:
> - For 32-bit (`i686`) games: `rustup target add i686-unknown-linux-gnu` (plus 32-bit glibc multilib on host, or a Fedora `distrobox` container — `build-all.sh` automatically delegates linking to `distrobox` on immutable Fedora/Bazzite/Silverblue hosts!).
> - For optional Windows PE DLLs (`rustspeed_wine.dll` / `rustspeed_wine32.dll`): `rustup target add x86_64-pc-windows-gnu i686-pc-windows-gnu` with `mingw-w64` installed (also auto-delegated to `distrobox` if available).

### 2. Enable Global Hotkeys (One-Time Setup)
Allow your user to read `/dev/input/event*` so global hotkeys work across Wayland, Gamescope, and X11:
```bash
sudo usermod -aG input $USER
# Log out and back in once for group membership to take effect
```
*(No `input` group? On Wayland compositors like Hyprland, Sway, or KDE, you can also bind compositor shortcuts directly to `rustspeed-cli toggle` and `rustspeed-cli step 0.25`!)*

### 3. Launch Your Game
1. Start the control panel:
   ```bash
   ./target/release/rustspeed-gui
   ```
2. In **Steam** (for both **Proton** and **Linux Native** games), right-click your game → **Properties** → **Launch Options**, and paste (or build & **Copy** inside the GUI):
   ```text
   /path/to/rustspeed/target/release/rustspeed-launch --target game.exe %command%
   ```
   For extra safety, add `--armed-only` so Steam launches cleanly unless you click **Arm Next Launch** (or run `rustspeed-cli arm`) beforehand:
   ```text
   /path/to/rustspeed/target/release/rustspeed-launch --armed-only --target game.exe %command%
   ```
   Or launch any standalone native Linux game from a terminal:
   ```bash
   ./target/release/rustspeed-launch --target game_binary ./path/to/game_binary
   ```
3. Launch the game — the GUI banner turns green and automatically loads/saves a profile for that game!

---

## Battle.net and other game launchers

For stricter isolation, start the store client normally and create a **separate game entry**
in Faugus using the same Wine prefix and runner. Set its executable to the actual game
executable, not the store client or a bootstrap launcher. Add the following as a single
entry under that game's **Launch Arguments**, replacing the paths and executable name:

```text
/path/to/rustspeed/target/release/rustspeed-launch --target-exe "Game-Win64-Shipping.exe" --game-dir "/path/to/game"
```

Faugus appends its UMU command and game executable; do not add `%command%`. Start the
store client separately, then launch this game entry. The game may require store
authentication or reject direct launches; this has not been verified for The Outer Worlds 2.
The GUI's **Game Launch Options** builder can generate this line: select the Faugus
option, enter the exact executable basename and game directory, then copy it into
the separate game entry. For Steam, leave the Faugus option off so `%command%` is included.
Find the actual executable name in the game installation or process list. If the game
changes its command line before the preload initializes, exact matching can fail closed.
With Flatpak Faugus, the wrapper, libraries, game directory, and shared memory must be
accessible inside its sandbox and UMU container.

This keeps an independently launched store client out of the wrapped launch tree, but
does not inject into a game started using the client's Play button. Wrapping the client
instead loads the library into it even when its hooks are bypassed. The client blacklist
is a safeguard, not an exhaustive list or a guarantee against library loading.

`--target-exe` matches a case-insensitive basename, ignores the global substring filter
and force-hook environment variable, and cannot be combined with `--target`, `--force`, or
`--wine-dll`. `--game-dir` cannot be combined with `--force`; it checks that directory
recursively to depth 3 and refuses to launch if a marker is found or the directory cannot be
read. Marker scanning is only a heuristic, not proof that a game is safe or offline. Do not
bypass anti-cheat checks. If the automatic working-directory or parent scan cannot be
completed, the launcher warns and starts without adding rustspeed injection; any
pre-existing `LD_PRELOAD` entries are left unchanged.

---

## ⌨️ Default Hotkeys

All bindings are customizable in the GUI (keyboard keys, mouse side buttons, and gamepad buttons supported; Numpad shortcuts can be toggled off for Numpad-heavy games):

| Default Hotkey | Action |
| :--- | :--- |
| `F5` or `Numpad *` | Toggle Speedhack ON / OFF |
| `F7` or `Numpad +` | Increase Speed |
| `F6` or `Numpad -` | Decrease Speed |
| `Mouse5` *(hold)* | **Hold for Turbo** (`3.0x` by default) |
| `Mouse4` *(hold)* | **Hold for Bullet-Time / Slow-Mo** (`0.35x` by default) |
| `Numpad 1` – `5` | Quick Presets (`0.5x`, `1.0x`, `2.0x`, `3.0x`, `5.0x`) |

> **Steam Controller / Steam Deck / Pro-Controller Back Paddles:** Bind native Linux `evdev` paddles (`Left Grip (Paddle)`, `Right Grip (Paddle)`, `Back Paddle 1`–`4`) directly in the GUI rebinder, or click **Steam Paddles** in **Global Hotkeys & Hold Modes** to bind Hold-to-Slow-Mo = `F13` and Hold-to-Turbo = `F14` (then map L4/R4 or Left/Right Grip to `F13`/`F14` in Steam Input).

---

## 🛠️ CLI, Headless Daemon & Waybar Integration

```bash
# Diagnostics, status & live terminal dashboard
./target/release/rustspeed-cli doctor          # Self-check preload libs, SHM & /dev/input permissions
./target/release/rustspeed-cli doctor --flatpak-app io.github.Faugus.faugus-launcher
                                                # Check launcher, libraries & shared memory inside Faugus
./target/release/rustspeed-cli doctor --process-pid HOST_PID
                                                # Check an already-running game's filesystem view
./target/release/rustspeed-cli status          # Shows active speed, armed state, hooked games & clock sources
./target/release/rustspeed-cli status --json   # JSON telemetry for Waybar / Polybar / scripts
./target/release/rustspeed-cli watch           # Live calls/sec, ramped speed, drift & bypassed threads

# One-shot arm / disarm (for `rustspeed-launch --armed-only`)
./target/release/rustspeed-cli arm
./target/release/rustspeed-cli disarm

# Headless background daemon (global hotkeys + per-game auto-profiles, no GUI needed)
./target/release/rustspeed-cli daemon

# Instant control (great for Hyprland / Sway / KDE / Steam Deck scripts)
./target/release/rustspeed-cli toggle
./target/release/rustspeed-cli set 2.5 --enable
./target/release/rustspeed-cli step 0.25
./target/release/rustspeed-cli step -0.25
./target/release/rustspeed-cli off

# Manage saved per-game profiles
./target/release/rustspeed-cli profile list
./target/release/rustspeed-cli profile show eldenring.exe
./target/release/rustspeed-cli profile delete eldenring.exe
```

For the process-root check, supply the **host PID of a process inside the game/UMU
container**, not the Flatpak launcher PID. It compares the visible files to the host
and checks shared-memory read/write access as the current user without changing the
files or launching a game. It does not prove injection succeeded, impersonate the
game's credentials, or confirm that the selected PID is in UMU. Access may be denied
by `/proc` permissions; this check requires Linux `openat2` (kernel 5.6 or newer).
The Flatpak and process checks can be combined in one `doctor` command.

To investigate a bypass, set `RUSTSPEED_LOG=1` in the game's launch environment and
inspect its stderr or launcher log. Messages now distinguish protected processes,
target mismatches, missing Wine executable arguments, missing native targets, and
shared-memory failures. Logs can contain process names and paths.

If the configuration cannot be read or parsed, the GUI warns and uses temporary
defaults with saving disabled so the original file is not overwritten. Restore or
repair the displayed configuration file and restart the GUI; CLI profile commands
and the daemon report the error rather than saving defaults over it.

---

## 🏗️ Architecture

| Crate | Purpose |
| :--- | :--- |
| `rustspeed-core` | Wait-free SeqLock `SharedSpeedState`, analytical exponential ramp math, container-safe SHM slot liveness, shared one-shot armed sentinel helpers, `evdev` hotplug hotkey listener, atomic JSON config, and shared `ControllerEngine`. |
| `rustspeed-preload` | 64-bit & 32-bit Linux `LD_PRELOAD` shared libraries with Proton/Wine auto-detection and Steam AppID / install-path target filtering, hooking clocks, sleeps, `timerfd`, `poll`/`epoll`/`select`, Proton `NTSYNC` & `fsync` (`futex_waitv`), `dlvsym`, `syscall()`, `KUSER_SHARED_DATA` (with `QpcBypassEnabled` clearing), `pthread_setname_np`/`dladdr` audio bypass, and opt-in `RDTSC` trapping. |
| `rustspeed-wine-dll` | Optional cross-compiled 64-bit & 32-bit Windows PE IAT hook DLLs (`QueryPerformanceCounter`, `GetTickCount*`, `timeGetTime`, `Sleep`, `LoadLibrary*`) with fail-closed `RUSTSPEED_TARGET` matching in `DllMain`, audio-DLL exclusions, and `preload_active` double-scaling guard. |
| `rustspeed-cli` | `rustspeed-launch` Steam/native wrapper (`--armed-only`, recursive anti-cheat guard, auto `PRESSURE_VESSEL_FILESYSTEMS_RO`/`_RW`, `--target`) and `rustspeed-cli` terminal controller (`doctor`, `arm`/`disarm`, `status`, JSON telemetry, profile manager, headless daemon). |
| `rustspeed-gui` | Lightweight `egui` dark-slate control panel with live speed sparkline, multi-process telemetry, `ARMED`/`DISARMED` badge + **Arm Next Launch** toggle, Steam launch-options builder (`--armed-only`, Gamescope, MangoHud), and hotkey rebinder. |

---

## ⚠️ Disclaimer

`rustspeed` is intended strictly for **single-player and offline games**. **Do not** use it with multiplayer games, online leaderboards, or anti-cheat protected titles.

---

<div align="center">
Made with ❤️ in Rust for the Linux gaming community.
</div>
