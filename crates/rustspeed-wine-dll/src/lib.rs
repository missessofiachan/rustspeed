//! Windows PE timing hook DLL (`rustspeed_wine.dll`) for Proton/Wine games (64-bit & 32-bit).
//!
//! Cross-compile with:
//!   `cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml --target x86_64-pc-windows-gnu --release`
//!   `cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml --target i686-pc-windows-gnu --release`
//!
//! Reads the exact same lock-free `SharedSpeedState` (`rustspeed_core`) mapped at
//! `Z:\dev\shm\rustspeed_<uid>.shm` (configured via `RUSTSPEED_WIN_SHM_PATH`) and scales
//! Windows PE timing & frame-sleep APIs across the main executable and loaded engine DLLs:
//! - `QueryPerformanceCounter` (wait-free SeqLock + optional 120ms smooth ramp)
//! - `GetTickCount64`
//! - `GetTickCount`
//! - `timeGetTime`
//! - `Sleep` (short 1..=50ms frame-limiter waits when `scale_sleep` is enabled)
//! - `LoadLibraryA` / `LoadLibraryW` (auto-patches dynamically loaded engine DLLs)

#![cfg(target_os = "windows")]

mod iat;

use std::ffi::{c_void, CStr, CString};
use std::hint::spin_loop;
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use rustspeed_core::{
    integrate_exponential_ramp, SharedSpeedState, MAX_PROCESS_SLOTS, RAMP_TAU_SECS,
};
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, INVALID_HANDLE_VALUE, TRUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32First, Module32Next, MODULEENTRY32, TH32CS_SNAPMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleA};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingA, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

/// Wine/Windows core system & audio/media DLLs whose internal IATs must NOT be patched.
const SKIP_MODULES: &[&str] = &[
    "ntdll.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "winmm.dll",
    "dsound.dll",
    "mmdevapi.dll",
    "audioses.dll",
    "avrt.dll",
    "faudio.dll",
    "openal32.dll",
    "soft_oal.dll",
    "mss32.dll",
    "mss64.dll",
    "winepulse.drv",
    "winealsa.drv",
    "winepipewire.drv",
    "winegstreamer.dll",
    "rustspeed_wine.dll",
    "rustspeed_wine32.dll",
];

/// Wait-free SeqLock counter scaler supporting smooth 120ms exponential speed transitions.
#[repr(align(64))]
struct WinCounterTracker {
    seq: AtomicU64,
    lock: AtomicBool,
    ramping: AtomicBool,
    anchor_real: AtomicU64,
    anchor_virt: AtomicU64,
    frac_bits: AtomicU64,
    current_speed_bits: AtomicU64,
}

impl WinCounterTracker {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            lock: AtomicBool::new(false),
            ramping: AtomicBool::new(false),
            anchor_real: AtomicU64::new(0),
            anchor_virt: AtomicU64::new(0),
            frac_bits: AtomicU64::new(0),
            current_speed_bits: AtomicU64::new(0x3ff0_0000_0000_0000), // 1.0_f64.to_bits()
        }
    }

    #[inline]
    fn try_fast_read(&self, real_now: u64, target_speed: f64) -> Option<u64> {
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 < 2 || (s1 & 1) != 0 {
            return None;
        }
        let ramping = self.ramping.load(Ordering::Relaxed);
        let cur_speed = f64::from_bits(self.current_speed_bits.load(Ordering::Relaxed));
        let a_real = self.anchor_real.load(Ordering::Relaxed);
        let a_virt = self.anchor_virt.load(Ordering::Relaxed);
        let frac = f64::from_bits(self.frac_bits.load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);

        if s1 == s2 && !ramping && (cur_speed - target_speed).abs() <= 1e-6 {
            let delta = real_now.saturating_sub(a_real);
            let scaled = (delta as f64) * cur_speed + frac;
            let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
            return Some(a_virt.saturating_add(inc));
        }
        None
    }

    #[inline]
    fn advance(
        &self,
        real_now: u64,
        ns_per_unit: f64,
        target_speed: f64,
        smooth_ramp: bool,
    ) -> u64 {
        if let Some(v) = self.try_fast_read(real_now, target_speed) {
            return v;
        }

        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if let Some(v) = self.try_fast_read(real_now, target_speed) {
                return v;
            }
            spin_loop();
        }

        let res = self.update_locked(real_now, ns_per_unit, target_speed, smooth_ramp);
        self.lock.store(false, Ordering::Release);
        res
    }

    fn update_locked(
        &self,
        real_now: u64,
        ns_per_unit: f64,
        target_speed: f64,
        smooth_ramp: bool,
    ) -> u64 {
        let s0 = self.seq.load(Ordering::Relaxed);
        if s0 == 0 {
            self.seq.store(1, Ordering::Release);
            fence(Ordering::Release);
            self.anchor_real.store(real_now, Ordering::Relaxed);
            self.anchor_virt.store(real_now, Ordering::Relaxed);
            self.frac_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
            self.current_speed_bits
                .store(target_speed.to_bits(), Ordering::Relaxed);
            self.ramping.store(false, Ordering::Relaxed);
            fence(Ordering::Release);
            self.seq.store(2, Ordering::Release);
            return real_now;
        }

        let was_ramping = self.ramping.load(Ordering::Relaxed);
        let a_real = self.anchor_real.load(Ordering::Relaxed);
        let mut virt = self.anchor_virt.load(Ordering::Relaxed);
        let mut frac = f64::from_bits(self.frac_bits.load(Ordering::Relaxed));
        let prev_speed = f64::from_bits(self.current_speed_bits.load(Ordering::Relaxed));
        let mut next_speed = prev_speed;

        let new_real = real_now.max(a_real);
        let delta_units = new_real - a_real;

        let still_ramping = if !smooth_ramp || !was_ramping {
            if delta_units > 0 {
                let scaled = (delta_units as f64) * prev_speed + frac;
                let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
                frac = (scaled - (inc as f64)).clamp(0.0, 0.999_999);
                virt = virt.saturating_add(inc);
            }
            if smooth_ramp && (target_speed - prev_speed).abs() > 1e-4 {
                true
            } else {
                next_speed = target_speed;
                false
            }
        } else if delta_units > 0 {
            let dt_ns = ((delta_units as f64) * ns_per_unit).max(1.0) as u64;
            let (ns_spd, scaled_ns, cont) =
                integrate_exponential_ramp(prev_speed, target_speed, dt_ns, RAMP_TAU_SECS);
            next_speed = ns_spd;
            let scaled_units = (scaled_ns / ns_per_unit.max(1e-6)) + frac;
            let inc = if scaled_units > 0.0 {
                scaled_units as u64
            } else {
                0
            };
            frac = (scaled_units - (inc as f64)).clamp(0.0, 0.999_999);
            virt = virt.saturating_add(inc);
            cont
        } else {
            (target_speed - prev_speed).abs() > 1e-4
        };

        let odd = (s0 & !1).wrapping_add(1);
        self.seq.store(odd, Ordering::Release);
        fence(Ordering::Release);
        self.anchor_real.store(new_real, Ordering::Relaxed);
        self.anchor_virt.store(virt, Ordering::Relaxed);
        self.frac_bits.store(frac.to_bits(), Ordering::Relaxed);
        self.current_speed_bits
            .store(next_speed.to_bits(), Ordering::Relaxed);
        self.ramping.store(still_ramping, Ordering::Relaxed);
        fence(Ordering::Release);
        self.seq.store(odd.wrapping_add(1), Ordering::Release);

        virt
    }
}

type QpcFn = unsafe extern "system" fn(*mut i64) -> BOOL;
type Tick64Fn = unsafe extern "system" fn() -> u64;
type Tick32Fn = unsafe extern "system" fn() -> u32;
type SleepFn = unsafe extern "system" fn(u32);
type LoadLibAFn = unsafe extern "system" fn(*const u8) -> *mut c_void;
type LoadLibWFn = unsafe extern "system" fn(*const u16) -> *mut c_void;

static SHM_PTR: AtomicPtr<SharedSpeedState> = AtomicPtr::new(ptr::null_mut());
static SELF_PID: AtomicU32 = AtomicU32::new(0);
static SELF_EXE_BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static MODULES_SCANNED: AtomicBool = AtomicBool::new(false);
static QPC_NS_PER_TICK_BITS: AtomicU64 = AtomicU64::new(0x4059_0000_0000_0000); // 100.0 ns default

static ORIG_QPC: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_TICK64: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_TICK32: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_TIMEGETTIME: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_SLEEP: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_LOADLIB_A: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_LOADLIB_W: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

static QPC_TRACKER: WinCounterTracker = WinCounterTracker::new();
static TICK64_TRACKER: WinCounterTracker = WinCounterTracker::new();
static TICK32_TRACKER: WinCounterTracker = WinCounterTracker::new();
static TGT_TRACKER: WinCounterTracker = WinCounterTracker::new();

struct WinParams {
    speed: f64,
    smooth_ramp: bool,
    scale_sleep: bool,
}

#[inline]
fn current_win_params() -> WinParams {
    let ptr = SHM_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return WinParams {
            speed: 1.0,
            smooth_ramp: true,
            scale_sleep: false,
        };
    }
    let state = unsafe { &*ptr };
    if !state.is_valid() {
        return WinParams {
            speed: 1.0,
            smooth_ramp: true,
            scale_sleep: false,
        };
    }
    let my_pid = SELF_PID.load(Ordering::Relaxed);
    let my_base = SELF_EXE_BASE.get().map(|s| s.as_str()).unwrap_or("");
    if my_pid != 0 || !my_base.is_empty() {
        for slot in &state.slots[..MAX_PROCESS_SLOTS] {
            let slot_pid = slot.pid.load(Ordering::Relaxed);
            if slot_pid == 0 || slot_pid == u32::MAX {
                continue;
            }
            let pid_matches = my_pid != 0 && slot_pid == my_pid;
            let name_matches = !my_base.is_empty()
                && SharedSpeedState::read_cstr(&slot.name).eq_ignore_ascii_case(my_base);
            if pid_matches || name_matches {
                let preload_observing = slot.preload_active.load(Ordering::Relaxed)
                    && (slot.hook_calls.load(Ordering::Relaxed) > 0
                        || slot.clock_sources.load(Ordering::Relaxed) != 0);
                if slot.unhooked.load(Ordering::Relaxed) || preload_observing {
                    return WinParams {
                        speed: 1.0,
                        smooth_ramp: true,
                        scale_sleep: false,
                    };
                }
            }
        }
    }
    let snap = state.read_snapshot();
    WinParams {
        speed: snap.effective_speed(),
        smooth_ramp: snap.smooth_ramp,
        scale_sleep: snap.active && snap.scale_sleep,
    }
}

#[inline]
unsafe fn ensure_modules_scanned() {
    if !MODULES_SCANNED.load(Ordering::Acquire)
        && MODULES_SCANNED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        scan_and_patch_loaded_modules();
    }
}

unsafe extern "system" fn hooked_qpc(lp_performance_count: *mut i64) -> BOOL {
    ensure_modules_scanned();
    let orig_ptr = ORIG_QPC.load(Ordering::Acquire);
    if orig_ptr.is_null() || lp_performance_count.is_null() {
        return 0;
    }
    let orig: QpcFn = std::mem::transmute(orig_ptr);
    let ok = orig(lp_performance_count);
    if ok != 0 {
        let real = (*lp_performance_count).max(0) as u64;
        let p = current_win_params();
        let ns_per_tick = f64::from_bits(QPC_NS_PER_TICK_BITS.load(Ordering::Relaxed));
        *lp_performance_count =
            QPC_TRACKER.advance(real, ns_per_tick, p.speed, p.smooth_ramp) as i64;
    }
    ok
}

unsafe extern "system" fn hooked_tick64() -> u64 {
    ensure_modules_scanned();
    let orig_ptr = ORIG_TICK64.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return 0;
    }
    let orig: Tick64Fn = std::mem::transmute(orig_ptr);
    let real = orig();
    let p = current_win_params();
    TICK64_TRACKER.advance(real, 1_000_000.0, p.speed, p.smooth_ramp)
}

unsafe extern "system" fn hooked_tick32() -> u32 {
    ensure_modules_scanned();
    let orig_ptr = ORIG_TICK32.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return 0;
    }
    let orig: Tick32Fn = std::mem::transmute(orig_ptr);
    let real = orig() as u64;
    let p = current_win_params();
    TICK32_TRACKER.advance(real, 1_000_000.0, p.speed, p.smooth_ramp) as u32
}

unsafe extern "system" fn hooked_timegettime() -> u32 {
    ensure_modules_scanned();
    let orig_ptr = ORIG_TIMEGETTIME.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return 0;
    }
    let orig: Tick32Fn = std::mem::transmute(orig_ptr);
    let real = orig() as u64;
    let p = current_win_params();
    TGT_TRACKER.advance(real, 1_000_000.0, p.speed, p.smooth_ramp) as u32
}

unsafe extern "system" fn hooked_sleep(dw_milliseconds: u32) {
    let orig_ptr = ORIG_SLEEP.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return;
    }
    let orig: SleepFn = std::mem::transmute(orig_ptr);
    if dw_milliseconds > 0 && dw_milliseconds <= 50 {
        let p = current_win_params();
        if p.scale_sleep {
            let scaled = ((dw_milliseconds as f64) / p.speed).clamp(1.0, 150.0) as u32;
            orig(scaled);
            return;
        }
    }
    orig(dw_milliseconds);
}

unsafe extern "system" fn hooked_load_library_a(name: *const u8) -> *mut c_void {
    let orig_ptr = ORIG_LOADLIB_A.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return ptr::null_mut();
    }
    let orig: LoadLibAFn = std::mem::transmute(orig_ptr);
    let handle = orig(name);
    if !handle.is_null() {
        if !name.is_null() {
            if let Ok(s) = CStr::from_ptr(name as *const i8).to_str() {
                let base = s.rsplit(['/', '\\']).next().unwrap_or(s).to_ascii_lowercase();
                if !should_skip_module(&base) {
                    patch_module_iat(handle as *mut u8);
                }
            }
        } else {
            patch_module_iat(handle as *mut u8);
        }
    }
    handle
}

unsafe extern "system" fn hooked_load_library_w(name: *const u16) -> *mut c_void {
    let orig_ptr = ORIG_LOADLIB_W.load(Ordering::Acquire);
    if orig_ptr.is_null() {
        return ptr::null_mut();
    }
    let orig: LoadLibWFn = std::mem::transmute(orig_ptr);
    let handle = orig(name);
    if !handle.is_null() {
        scan_and_patch_loaded_modules();
    }
    handle
}

fn should_skip_module(lower_name: &str) -> bool {
    SKIP_MODULES.contains(&lower_name)
        || lower_name.starts_with("api-ms-win-")
        || lower_name.starts_with("ext-ms-win-")
        || lower_name.starts_with("xaudio2_")
        || lower_name.starts_with("x3daudio")
        || lower_name.starts_with("xactengine")
        || lower_name.starts_with("xapofx")
        || lower_name.starts_with("fmod")
        || lower_name.starts_with("bink")
}

unsafe fn map_shared_memory() {
    SELF_PID.store(GetCurrentProcessId(), Ordering::Relaxed);

    let mut freq: i64 = 0;
    if QueryPerformanceFrequency(&mut freq) != 0 && freq > 0 {
        let ns_per_tick = 1_000_000_000.0 / (freq as f64);
        QPC_NS_PER_TICK_BITS.store(ns_per_tick.to_bits(), Ordering::Relaxed);
    }

    let win_path = std::env::var("RUSTSPEED_WIN_SHM_PATH")
        .unwrap_or_else(|_| r"Z:\dev\shm\rustspeed_1000.shm".to_string());
    let Ok(c_path) = CString::new(win_path) else {
        return;
    };

    let h_file: HANDLE = CreateFileA(
        c_path.as_ptr() as *const u8,
        0x8000_0000, // GENERIC_READ
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        ptr::null(),
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        ptr::null_mut(),
    );
    if h_file == INVALID_HANDLE_VALUE || h_file.is_null() {
        return;
    }

    let h_map = CreateFileMappingA(
        h_file,
        ptr::null(),
        PAGE_READONLY,
        0,
        std::mem::size_of::<SharedSpeedState>() as u32,
        ptr::null(),
    );
    if h_map.is_null() {
        let _ = CloseHandle(h_file);
        return;
    }

    let view = MapViewOfFile(
        h_map,
        FILE_MAP_READ,
        0,
        0,
        std::mem::size_of::<SharedSpeedState>(),
    );
    // Mapping view holds its own reference; close both kernel handles cleanly.
    let _ = CloseHandle(h_map);
    let _ = CloseHandle(h_file);

    if !view.Value.is_null() {
        SHM_PTR.store(view.Value as *mut SharedSpeedState, Ordering::Release);
    }
}

unsafe fn hook_one(
    mod_base: *mut u8,
    func_name: &str,
    replacement: *const c_void,
    orig_slot: &AtomicPtr<c_void>,
) {
    if let Some(orig) = iat::hook_iat_entry(mod_base, func_name, replacement) {
        if orig != replacement {
            let _ = orig_slot.compare_exchange(
                ptr::null_mut(),
                orig as *mut c_void,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
    }
}

unsafe fn patch_module_iat(mod_base: *mut u8) {
    hook_one(
        mod_base,
        "QueryPerformanceCounter",
        hooked_qpc as *const c_void,
        &ORIG_QPC,
    );
    hook_one(
        mod_base,
        "GetTickCount64",
        hooked_tick64 as *const c_void,
        &ORIG_TICK64,
    );
    hook_one(
        mod_base,
        "GetTickCount",
        hooked_tick32 as *const c_void,
        &ORIG_TICK32,
    );
    hook_one(
        mod_base,
        "timeGetTime",
        hooked_timegettime as *const c_void,
        &ORIG_TIMEGETTIME,
    );
    hook_one(mod_base, "Sleep", hooked_sleep as *const c_void, &ORIG_SLEEP);
    hook_one(
        mod_base,
        "LoadLibraryA",
        hooked_load_library_a as *const c_void,
        &ORIG_LOADLIB_A,
    );
    hook_one(
        mod_base,
        "LoadLibraryW",
        hooked_load_library_w as *const c_void,
        &ORIG_LOADLIB_W,
    );
}

unsafe fn scan_and_patch_loaded_modules() {
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0);
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return;
    }

    let mut entry: MODULEENTRY32 = std::mem::zeroed();
    entry.dwSize = std::mem::size_of::<MODULEENTRY32>() as u32;

    if Module32First(snap, &mut entry) != 0 {
        loop {
            let name_ptr = entry.szModule.as_ptr();
            if let Ok(mod_name) = CStr::from_ptr(name_ptr).to_str() {
                let lower = mod_name.to_ascii_lowercase();
                if !should_skip_module(&lower) && !entry.modBaseAddr.is_null() {
                    patch_module_iat(entry.modBaseAddr);
                }
            }
            if Module32Next(snap, &mut entry) == 0 {
                break;
            }
        }
    }

    let _ = CloseHandle(snap);
}

/// Patch only the main `.exe` module inside `DllMain` to avoid calling `CreateToolhelp32Snapshot`
/// while holding the Windows/Wine loader lock; sibling DLLs are scanned lazily on first hook call.
unsafe fn install_hooks() {
    let main_mod = GetModuleHandleA(ptr::null()) as *mut u8;
    if !main_mod.is_null() {
        patch_module_iat(main_mod);
    }
}

/// Fail-closed target check: only attach when `RUSTSPEED_TARGET` is non-empty and matches
/// the current executable path or basename (case-insensitive).
unsafe fn matches_target_env() -> bool {
    let Ok(target) = std::env::var("RUSTSPEED_TARGET") else {
        return false;
    };
    let target_lower = target.trim().to_ascii_lowercase();
    if target_lower.is_empty() {
        return false;
    }

    let mut buf = [0u16; 1024];
    let len = GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) as usize;
    if len == 0 || len >= buf.len() {
        return false;
    }

    let exe_path = String::from_utf16_lossy(&buf[..len]).to_ascii_lowercase();
    let exe_base = exe_path.rsplit(['/', '\\']).next().unwrap_or(&exe_path);
    let _ = SELF_EXE_BASE.set(exe_base.to_string());
    exe_base == target_lower || exe_base.contains(&target_lower) || exe_path.contains(&target_lower)
}

/// Standard Windows PE DLL entry point invoked by the loader.
///
/// # Safety
/// Must only be called by the Windows/Wine loader with valid `DLL_*` reason codes.
#[no_mangle]
pub unsafe extern "system" fn DllMain(
    _hinst: *mut c_void,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    if fdw_reason == DLL_PROCESS_ATTACH {
        if !matches_target_env() {
            return TRUE;
        }
        map_shared_memory();
        install_hooks();
    }
    TRUE
}
