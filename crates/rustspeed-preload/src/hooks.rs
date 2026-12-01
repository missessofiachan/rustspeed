use std::cell::RefCell;
use std::ffi::{c_void, CStr};
use std::hint::spin_loop;
use std::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;

use rustspeed_core::{
    integrate_exponential_ramp, ns_to_timespec, timespec_to_ns, SharedSpeedState, CLOCK_SRC_KUSER,
    CLOCK_SRC_MONO, CLOCK_SRC_MONO_RAW, CLOCK_SRC_RDTSC, CLOCK_SRC_REALTIME, CLOCK_SRC_WAIT,
    MAX_PROCESS_SLOTS, RAMP_TAU_SECS,
};

use crate::{hook_mode, HookMode};

/// Thread name prefixes (lowercase) for audio, video, watchdog & GPU driver threads that must
/// always run on real hardware time to prevent audio popping, cutscene desync, and false hang crashes.
const EXCLUDED_THREAD_PREFIXES: &[&str] = &[
    // rustspeed's own internal KUSER_SHARED_DATA ticker thread
    "rustspeed-",
    // PipeWire / PulseAudio / ALSA / JACK
    "data-loop",
    "pw-data",
    "pw-",
    "pipewire",
    "spa-",
    "alsa",
    "jack",
    "module-rt",
    "threaded-ml",
    "pulse",
    // Wine audio drivers & mixers
    "winepipewire",
    "winepulse",
    "winealsa",
    "wine_dsound",
    "wine_mmdevapi",
    "wine_winmm",
    "winmm",
    "waveout",
    "mmcss",
    "avrt",
    // Common game audio engines (FMOD / FAudio / Wwise / OpenAL / XAudio / SDL / Unreal / Bink)
    "fdmixer",
    "fdstreamer",
    "fmod",
    "faudio",
    "alsoft",
    "openal",
    "sdl_audio",
    "sdlaudio",
    "xaudio",
    "xact",
    "wasapi",
    "ak::",
    "wwise",
    "criware",
    "miles",
    "bink",
    "sound",
    "audiomixer",
    "audiothread",
    // Engine hang watchdogs & cutscene media decoders (Unreal Engine / Proton GStreamer)
    "rtheartbeat",
    "fmediaticker",
    "gldisplay",
    "gst-",
    "aqueue",
    "vqueue",
    "multiqueue",
    // DXVK / Vulkan / CUDA / GPU driver / shader-cache worker threads
    "dxvk-",
    "[vk",
    "cuda",
    "vkd3d",
    "fossilize",
];

/// Shared library filename substrings (lowercase) whose spawned worker threads (`pthread_create`
/// `dladdr(start_routine)`) must run on real hardware time even when unnamed.
const EXCLUDED_DSO_SUBSTRINGS: &[&str] = &[
    "libpulse",
    "libpipewire",
    "libspa-",
    "libasound",
    "libjack",
    "libsndio",
    "libportaudio",
    "libfmod",
    "libfaudio",
    "libopenal",
    "libwwise",
    "libxaudio",
    "libbink",
    "winepulse.drv",
    "winepipewire.drv",
    "winealsa.drv",
    "wineoss.drv",
    "winegstreamer",
    "libgst",
    "libavcodec",
    "libswresample",
    "libvulkan_",
    "libglx_",
    "libnvidia-",
    "libgallium",
    "libcuda",
];

/// Kernel `sigset_t` size in bytes on x86 and x86_64 Linux (`_NSIG / 8 = 64 / 8 = 8`).
const KERNEL_SIGSET_BYTES: usize = 8;

// Linux `linux/ntsync.h` constants (Proton NTSYNC)
const NTSYNC_WAIT_REALTIME: u32 = 0x1;
const NTSYNC_IOC_WAIT_ANY: libc::c_ulong = 0xc028_4e82;
const NTSYNC_IOC_WAIT_ALL: libc::c_ulong = 0xc028_4e83;

// Linux `linux/futex.h` constants (Proton `fsync` / `futex_waitv` & `futex`)
const SYS_FUTEX_WAITV: libc::c_long = 449;
const FUTEX_WAIT: libc::c_int = 0;
const FUTEX_WAIT_BITSET: libc::c_int = 9;
const FUTEX_PRIVATE_FLAG: libc::c_int = 128;
const FUTEX_CLOCK_REALTIME: libc::c_int = 256;
const FUTEX_CMD_MASK: libc::c_int = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);

/// Kernel `struct __kernel_timespec` used by `SYS_futex_waitv` across both 64-bit and 32-bit ABIs.
#[repr(C)]
#[derive(Clone, Copy)]
struct KernelTimespec64 {
    tv_sec: i64,
    tv_nsec: i64,
}

const _: () = assert!(std::mem::size_of::<KernelTimespec64>() == 16);

#[repr(C)]
#[derive(Clone, Copy)]
struct NtsyncWaitArgs {
    timeout: u64,
    objs: u64,
    count: u32,
    index: u32,
    flags: u32,
    owner: u32,
    alert: u32,
    pad: u32,
}

/// Substrings (lowercase) that unambiguously identify audio/driver threads regardless of
/// Wine (`wine_`) or engine (`F`, `HR_`, `Async`) prefixes (e.g. UE4 `FAudioDevice`,
/// `wine_pulse_main`, `wine_xaudio2`, `mmdevapi`).
const EXCLUDED_THREAD_SUBSTRINGS: &[&str] = &[
    "audio",
    "soundthread",
    "soundmixer",
    "soundengine",
    "mixer",
    "mmdevapi",
    "dsound",
    "directsound",
    "wasapi",
    "waveout",
    "winmm",
    "mmcss",
    "xaudio",
    "faudio",
    "xact",
    "fmod",
    "wwise",
    "audiokinetic",
    "openal",
    "bink",
    "alsa",
    "jack",
    "pulse",
    "pipewire",
];

#[inline]
fn is_thread_name_excluded(raw_name: &str) -> bool {
    if raw_name.is_empty() {
        return false;
    }
    let name = raw_name.to_ascii_lowercase();
    EXCLUDED_THREAD_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || EXCLUDED_THREAD_SUBSTRINGS
            .iter()
            .any(|sub| name.contains(sub))
}

fn check_current_thread_name_excluded() -> bool {
    let mut buf = [0u8; 16];
    let ret = unsafe { libc::prctl(libc::PR_GET_NAME, buf.as_mut_ptr(), 0, 0, 0) };
    if ret != 0 {
        return false;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    if len == 0 {
        return false;
    }
    let name = String::from_utf8_lossy(&buf[..len]);
    is_thread_name_excluded(&name)
}

/// Check whether `addr` resides inside a known audio, media-decoder, or GPU driver shared object.
unsafe fn is_address_in_excluded_dso(addr: *const c_void) -> bool {
    static EXTRA_DSO: OnceLock<Option<String>> = OnceLock::new();

    if addr.is_null() {
        return false;
    }
    let mut info: libc::Dl_info = std::mem::zeroed();
    if libc::dladdr(addr, &mut info) == 0 || info.dli_fname.is_null() {
        return false;
    }
    let Ok(fname) = CStr::from_ptr(info.dli_fname).to_str() else {
        return false;
    };
    let base = fname
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(fname)
        .to_ascii_lowercase();

    if EXCLUDED_DSO_SUBSTRINGS.iter().any(|pat| base.contains(pat)) {
        return true;
    }

    let extra = EXTRA_DSO.get_or_init(|| {
        std::env::var("RUSTSPEED_EXTRA_AUDIO_DSO")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
    });
    if let Some(ref custom) = extra {
        if base.contains(custom.as_str()) {
            return true;
        }
    }
    false
}

/// Per-thread RAII guard that automatically decrements `bypassed_threads` in shared memory
/// when a temporary audio/shader/driver thread exits, keeping telemetry accurate.
struct ExcludedThreadState {
    calls: u16,
    /// Local batch counter flushed to SHM `hook_calls` every 64 calls to avoid cache-line contention.
    pending_hook_calls: u8,
    excluded: bool,
    dso_excluded: bool,
    counted_in_shm: bool,
    state_ptr: *const SharedSpeedState,
    slot_idx: usize,
}

impl ExcludedThreadState {
    const fn new() -> Self {
        Self {
            calls: 0,
            pending_hook_calls: 0,
            excluded: false,
            dso_excluded: false,
            counted_in_shm: false,
            state_ptr: std::ptr::null(),
            slot_idx: usize::MAX,
        }
    }

    fn ensure_counted(&mut self, state: &'static SharedSpeedState, slot_idx: usize) {
        if !self.counted_in_shm && slot_idx < MAX_PROCESS_SLOTS {
            state.slots[slot_idx]
                .bypassed_threads
                .fetch_add(1, Ordering::Relaxed);
            self.state_ptr = state as *const SharedSpeedState;
            self.slot_idx = slot_idx;
            self.counted_in_shm = true;
        }
    }

    fn uncount(&mut self) {
        if self.counted_in_shm && !self.state_ptr.is_null() && self.slot_idx < MAX_PROCESS_SLOTS {
            let state = unsafe { &*self.state_ptr };
            let _ = state.slots[self.slot_idx].bypassed_threads.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |v| Some(v.saturating_sub(1)),
            );
            self.counted_in_shm = false;
        }
    }
}

impl Drop for ExcludedThreadState {
    fn drop(&mut self) {
        self.uncount();
    }
}

thread_local! {
    static TLS_EX: RefCell<ExcludedThreadState> = const { RefCell::new(ExcludedThreadState::new()) };
}

fn mark_current_thread_dso_excluded() {
    let _ = TLS_EX.try_with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            st.dso_excluded = true;
        }
    });
}

#[inline]
fn is_excluded_thread(
    smart_audio_bypass: bool,
    state: &'static SharedSpeedState,
    slot_idx: usize,
) -> bool {
    let Ok(res) = TLS_EX.try_with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return false;
        };
        if !smart_audio_bypass {
            st.uncount();
            return false;
        }
        if st.excluded || st.dso_excluded {
            st.ensure_counted(state, slot_idx);
            return true;
        }
        let count = st.calls;
        st.calls = count.wrapping_add(1);
        // Check eagerly during thread startup (Wine/Proton names audio threads via
        // `SetThreadDescription` after the first few timer calls) and periodically after.
        if (count < 32 || (count < 512 && (count & 0x1f) == 0) || (count & 0x1ff) == 0)
            && check_current_thread_name_excluded()
        {
            st.excluded = true;
            st.ensure_counted(state, slot_idx);
            return true;
        }
        false
    }) else {
        // TLS is already being torn down during thread exit
        return true;
    };
    res
}

/// Record one hook call in TLS and flush to shared memory every 64 calls to avoid
/// cross-thread atomic cache-line contention on the `clock_gettime` hot path.
/// Returns `true` on flush ticks (every 64 calls) so telemetry/heartbeat updates stay throttled.
#[inline]
fn record_batched_hook_call(state: &'static SharedSpeedState, slot_idx: usize) -> bool {
    if slot_idx >= MAX_PROCESS_SLOTS {
        return false;
    }
    TLS_EX
        .try_with(|cell| {
            let Ok(mut st) = cell.try_borrow_mut() else {
                return false;
            };
            st.pending_hook_calls = st.pending_hook_calls.wrapping_add(1);
            if st.pending_hook_calls >= 64 {
                let batch = st.pending_hook_calls as u64;
                st.pending_hook_calls = 0;
                state.slots[slot_idx]
                    .hook_calls
                    .fetch_add(batch, Ordering::Relaxed);
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
}

struct ActiveParams {
    speed: f64,
    scale_sleep: bool,
    hook_realtime: bool,
    smooth_ramp: bool,
    state_slot: Option<(&'static SharedSpeedState, usize, bool)>,
}

#[inline]
fn current_params(count_call: bool) -> Option<ActiveParams> {
    match hook_mode() {
        HookMode::Bypass => None,
        HookMode::Detached => {
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            crate::rdtsc::sync_thread_tsc_trap(false);
            Some(ActiveParams {
                speed: 1.0,
                scale_sleep: false,
                hook_realtime: false,
                smooth_ramp: true,
                state_slot: None,
            })
        }
        HookMode::Active(state, slot_idx) => {
            let snap = state.read_snapshot();
            if is_excluded_thread(snap.smart_audio_bypass, state, slot_idx) {
                #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
                crate::rdtsc::sync_thread_tsc_trap(false);
                return None;
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            crate::rdtsc::sync_thread_tsc_trap(snap.trap_rdtsc);

            let flushed = if count_call {
                record_batched_hook_call(state, slot_idx)
            } else {
                false
            };

            Some(ActiveParams {
                speed: snap.effective_speed(),
                scale_sleep: snap.active && snap.scale_sleep,
                hook_realtime: snap.hook_realtime,
                smooth_ramp: snap.smooth_ramp,
                state_slot: if slot_idx < MAX_PROCESS_SLOTS {
                    Some((state, slot_idx, flushed))
                } else {
                    None
                },
            })
        }
    }
}

/// Atomic shadow of latest `TRACK_MONO` virtual timestamp for async-signal-safe `RDTSC` fallback.
static LAST_VIRT_MONO_NS: AtomicU64 = AtomicU64::new(0);

/// Wait-free SeqLock monotonic clock scaler with optional 120ms smooth speed ramping.
///
/// In steady state (`!ramping` and `current_speed == target_speed`), readers compute
/// scaled timestamps completely lock-free with zero atomic writes or cache-line contention.
#[repr(align(64))]
struct ClockTracker {
    /// SeqLock counter: 0 = uninitialized, even >= 2 = consistent, odd = writer active.
    seq: AtomicU64,
    lock: AtomicBool,
    ramping: AtomicBool,
    anchor_real_ns: AtomicU64,
    anchor_virt_ns: AtomicU64,
    frac_ns_bits: AtomicU64,
    current_speed_bits: AtomicU64,
}

impl ClockTracker {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            lock: AtomicBool::new(false),
            ramping: AtomicBool::new(false),
            anchor_real_ns: AtomicU64::new(0),
            anchor_virt_ns: AtomicU64::new(0),
            frac_ns_bits: AtomicU64::new(0),
            current_speed_bits: AtomicU64::new(0x3ff0_0000_0000_0000), // 1.0_f64.to_bits()
        }
    }

    /// Wait-free SeqLock read when speed has settled.
    #[inline]
    fn try_fast_read(&self, real_ns: u64, target_speed: f64) -> Option<(u64, f64)> {
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 < 2 || (s1 & 1) != 0 {
            return None;
        }
        let ramping = self.ramping.load(Ordering::Relaxed);
        let cur_speed = f64::from_bits(self.current_speed_bits.load(Ordering::Relaxed));
        let anchor_real = self.anchor_real_ns.load(Ordering::Relaxed);
        let anchor_virt = self.anchor_virt_ns.load(Ordering::Relaxed);
        let frac = f64::from_bits(self.frac_ns_bits.load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);

        if s1 == s2 && !ramping && (cur_speed - target_speed).abs() <= 1e-6 {
            let delta = real_ns.saturating_sub(anchor_real);
            let scaled = (delta as f64) * cur_speed + frac;
            let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
            return Some((anchor_virt.saturating_add(inc), cur_speed));
        }
        None
    }

    #[inline]
    fn update_locked(&self, real_ns: u64, target_speed: f64, smooth_ramp: bool) -> (u64, f64) {
        let s0 = self.seq.load(Ordering::Relaxed);
        if s0 == 0 {
            // Seed secondary monotonic trackers with `TRACK_MONO`'s accumulated virtual drift
            // so `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_RAW`, `CLOCK_MONOTONIC_COARSE`, and
            // `CLOCK_BOOTTIME` share a coherent virtual timeline if queried lazily mid-session.
            let initial_virt = if !std::ptr::eq(self, &TRACK_MONO)
                && !std::ptr::eq(self, &TRACK_REALTIME)
            {
                let mono_s = TRACK_MONO.seq.load(Ordering::Acquire);
                if mono_s >= 2 && (mono_s & 1) == 0 {
                    let m_real = TRACK_MONO.anchor_real_ns.load(Ordering::Relaxed);
                    let m_virt = TRACK_MONO.anchor_virt_ns.load(Ordering::Relaxed);
                    let drift = (m_virt as i128) - (m_real as i128);
                    ((real_ns as i128) + drift).max(0) as u64
                } else {
                    real_ns
                }
            } else {
                real_ns
            };
            self.seq.store(1, Ordering::Release);
            fence(Ordering::Release);
            self.anchor_real_ns.store(real_ns, Ordering::Relaxed);
            self.anchor_virt_ns.store(initial_virt, Ordering::Relaxed);
            self.frac_ns_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
            self.current_speed_bits
                .store(target_speed.to_bits(), Ordering::Relaxed);
            self.ramping.store(false, Ordering::Relaxed);
            fence(Ordering::Release);
            self.seq.store(2, Ordering::Release);
            return (initial_virt, target_speed);
        }

        let was_ramping = self.ramping.load(Ordering::Relaxed);
        let anchor_real = self.anchor_real_ns.load(Ordering::Relaxed);
        let mut virt_ns = self.anchor_virt_ns.load(Ordering::Relaxed);
        let mut frac = f64::from_bits(self.frac_ns_bits.load(Ordering::Relaxed));
        let prev_speed = f64::from_bits(self.current_speed_bits.load(Ordering::Relaxed));
        let mut next_speed = prev_speed;

        let new_real = real_ns.max(anchor_real);
        let delta_real = new_real - anchor_real;

        let still_ramping = if !smooth_ramp {
            if delta_real > 0 {
                let scaled = (delta_real as f64) * prev_speed + frac;
                let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
                frac = (scaled - (inc as f64)).clamp(0.0, 0.999_999);
                virt_ns = virt_ns.saturating_add(inc);
            }
            next_speed = target_speed;
            false
        } else if !was_ramping {
            // Re-anchor at `new_real` using `prev_speed` before starting a new 120ms ramp
            if delta_real > 0 {
                let scaled = (delta_real as f64) * prev_speed + frac;
                let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
                frac = (scaled - (inc as f64)).clamp(0.0, 0.999_999);
                virt_ns = virt_ns.saturating_add(inc);
            }
            if (target_speed - prev_speed).abs() > 1e-4 {
                true
            } else {
                next_speed = target_speed;
                false
            }
        } else {
            // Actively ramping: analytically integrate `v(t)` over `delta_real`
            if delta_real > 0 {
                let (ns_spd, scaled_delta, cont) = integrate_exponential_ramp(
                    prev_speed,
                    target_speed,
                    delta_real,
                    RAMP_TAU_SECS,
                );
                next_speed = ns_spd;
                let scaled = scaled_delta + frac;
                let inc = if scaled > 0.0 { scaled as u64 } else { 0 };
                frac = (scaled - (inc as f64)).clamp(0.0, 0.999_999);
                virt_ns = virt_ns.saturating_add(inc);
                cont
            } else if (target_speed - next_speed).abs() > 1e-4 {
                true
            } else {
                next_speed = target_speed;
                false
            }
        };

        let odd = (s0 & !1).wrapping_add(1);
        self.seq.store(odd, Ordering::Release);
        fence(Ordering::Release);
        self.anchor_real_ns.store(new_real, Ordering::Relaxed);
        self.anchor_virt_ns.store(virt_ns, Ordering::Relaxed);
        self.frac_ns_bits.store(frac.to_bits(), Ordering::Relaxed);
        self.current_speed_bits
            .store(next_speed.to_bits(), Ordering::Relaxed);
        self.ramping.store(still_ramping, Ordering::Relaxed);
        fence(Ordering::Release);
        self.seq.store(odd.wrapping_add(1), Ordering::Release);

        (virt_ns, next_speed)
    }

    #[inline]
    fn advance(&self, real_ns: u64, target_speed: f64, smooth_ramp: bool) -> (u64, f64) {
        if let Some(res) = self.try_fast_read(real_ns, target_speed) {
            return res;
        }

        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if let Some(res) = self.try_fast_read(real_ns, target_speed) {
                return res;
            }
            spin_loop();
        }

        let res = self.update_locked(real_ns, target_speed, smooth_ramp);
        self.lock.store(false, Ordering::Release);
        res
    }

    /// Non-blocking advance for async-signal-safe `SIGSEGV` RDTSC emulation.
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    #[inline]
    fn try_advance(&self, real_ns: u64, target_speed: f64, smooth_ramp: bool) -> Option<u64> {
        if let Some((virt, _)) = self.try_fast_read(real_ns, target_speed) {
            return Some(virt);
        }
        if self
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let (virt, _) = self.update_locked(real_ns, target_speed, smooth_ramp);
        self.lock.store(false, Ordering::Release);
        Some(virt)
    }
}

static TRACK_MONO: ClockTracker = ClockTracker::new();
static TRACK_MONO_RAW: ClockTracker = ClockTracker::new();
static TRACK_MONO_COARSE: ClockTracker = ClockTracker::new();
static TRACK_BOOTTIME: ClockTracker = ClockTracker::new();
static TRACK_REALTIME: ClockTracker = ClockTracker::new();

#[inline]
fn record_clock_source(p: &ActiveParams, bit: u8) {
    if let Some((state, slot_idx, _)) = p.state_slot {
        let cell = &state.slots[slot_idx].clock_sources;
        if (cell.load(Ordering::Relaxed) & bit) == 0 {
            cell.fetch_or(bit, Ordering::Relaxed);
        }
    }
}

#[inline]
fn publish_mono_telemetry(p: &ActiveParams, real_ns: u64, virt_ns: u64, cur_speed: f64) {
    LAST_VIRT_MONO_NS.store(virt_ns, Ordering::Relaxed);
    record_clock_source(p, CLOCK_SRC_MONO);
    if let Some((state, slot_idx, flushed)) = p.state_slot {
        crate::kuser::maybe_sync_kuser(real_ns, virt_ns, || {
            record_clock_source(p, CLOCK_SRC_KUSER);
            if p.hook_realtime {
                if let Some(real_wall) = raw_clock_ns_any(libc::CLOCK_REALTIME) {
                    TRACK_REALTIME.advance(real_wall, p.speed, p.smooth_ramp).0
                } else {
                    0
                }
            } else {
                raw_clock_ns_any(libc::CLOCK_REALTIME).unwrap_or(0)
            }
        });

        if flushed {
            let drift_ms = ((virt_ns as i128) - (real_ns as i128)) / 1_000_000;
            state.slots[slot_idx]
                .effective_speed_bits
                .store(cur_speed.to_bits(), Ordering::Relaxed);
            state.slots[slot_idx]
                .virtual_drift_ms
                .store(drift_ms as i64, Ordering::Relaxed);
            state.slots[slot_idx]
                .last_heartbeat_ns
                .store(real_ns, Ordering::Relaxed);
        }
    }
}

/// Sample `(virtual_mono_ns, virtual_real_ns)` for the background `KUSER_SHARED_DATA` ticker thread.
pub(crate) fn sample_virtual_clocks_for_kuser() -> (u64, u64) {
    let real_mono = raw_clock_ns_any(libc::CLOCK_MONOTONIC).unwrap_or(0);
    let real_wall = raw_clock_ns_any(libc::CLOCK_REALTIME).unwrap_or(0);
    if real_mono == 0 || real_wall == 0 {
        return (0, 0);
    }

    match hook_mode() {
        HookMode::Active(state, slot_idx) => {
            let snap = state.read_snapshot();
            let spd = snap.effective_speed();
            let (virt_mono, cur_speed) = TRACK_MONO.advance(real_mono, spd, snap.smooth_ramp);
            LAST_VIRT_MONO_NS.store(virt_mono, Ordering::Relaxed);
            if slot_idx < MAX_PROCESS_SLOTS {
                let slot = &state.slots[slot_idx];
                if (slot.clock_sources.load(Ordering::Relaxed) & CLOCK_SRC_KUSER) == 0 {
                    slot.clock_sources
                        .fetch_or(CLOCK_SRC_KUSER, Ordering::Relaxed);
                }
                let drift_ms = ((virt_mono as i128) - (real_mono as i128)) / 1_000_000;
                slot.effective_speed_bits
                    .store(cur_speed.to_bits(), Ordering::Relaxed);
                slot.virtual_drift_ms
                    .store(drift_ms as i64, Ordering::Relaxed);
                slot.last_heartbeat_ns.store(real_mono, Ordering::Relaxed);
            }
            let virt_real = if snap.hook_realtime {
                TRACK_REALTIME.advance(real_wall, spd, snap.smooth_ramp).0
            } else {
                real_wall
            };
            (virt_mono, virt_real)
        }
        HookMode::Detached => {
            let (virt_mono, _) = TRACK_MONO.advance(real_mono, 1.0, true);
            (virt_mono, real_wall)
        }
        HookMode::Bypass => (real_mono, real_wall),
    }
}

pub(crate) unsafe fn raw_nanosleep_unhooked(req: *const libc::timespec) {
    let _ = raw_nanosleep(req, std::ptr::null_mut());
}

/// Async-signal-safe virtual monotonic timestamp reader used by `rdtsc::sigsegv_handler`.
#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
#[inline]
pub(crate) fn virtual_mono_ns_signal_safe() -> u64 {
    let real_ns = raw_clock_ns_any(libc::CLOCK_MONOTONIC).unwrap_or(0);

    let (speed, smooth) = match hook_mode() {
        HookMode::Active(state, slot_idx) => {
            if slot_idx < MAX_PROCESS_SLOTS {
                let cell = &state.slots[slot_idx].clock_sources;
                if (cell.load(Ordering::Relaxed) & CLOCK_SRC_RDTSC) == 0 {
                    cell.fetch_or(CLOCK_SRC_RDTSC, Ordering::Relaxed);
                }
            }
            let snap = state.read_snapshot();
            (snap.effective_speed(), snap.smooth_ramp)
        }
        _ => (1.0, true),
    };

    if let Some(virt) = TRACK_MONO.try_advance(real_ns, speed, smooth) {
        LAST_VIRT_MONO_NS.store(virt, Ordering::Relaxed);
        virt
    } else {
        let shadow = LAST_VIRT_MONO_NS.load(Ordering::Relaxed);
        if shadow != 0 { shadow } else { real_ns }
    }
}

#[inline]
fn tracker_for_monotonic(clk_id: libc::clockid_t) -> Option<&'static ClockTracker> {
    match clk_id {
        libc::CLOCK_MONOTONIC => Some(&TRACK_MONO),
        libc::CLOCK_MONOTONIC_RAW => Some(&TRACK_MONO_RAW),
        libc::CLOCK_MONOTONIC_COARSE => Some(&TRACK_MONO_COARSE),
        libc::CLOCK_BOOTTIME => Some(&TRACK_BOOTTIME),
        _ => None,
    }
}

#[inline]
fn is_realtime_clock(clk_id: libc::clockid_t) -> bool {
    matches!(clk_id, libc::CLOCK_REALTIME | libc::CLOCK_REALTIME_COARSE)
}

#[inline]
fn safe_scale_sleep_ns(sleep_ns: u64, speed: f64) -> u64 {
    if speed >= 1.0 {
        ((sleep_ns as f64) / speed) as u64
    } else if sleep_ns <= 50_000_000 {
        let scaled = ((sleep_ns as f64) / speed) as u64;
        scaled.min(150_000_000)
    } else {
        sleep_ns
    }
}

#[inline]
fn raw_clock_ns_any(clk_id: libc::clockid_t) -> Option<u64> {
    #[cfg(target_arch = "x86")]
    {
        let mut ts64 = Timespec64 {
            tv_sec: 0,
            tv_nsec: 0,
            _pad: 0,
        };
        if raw_clock_gettime64(clk_id, &mut ts64) == 0 {
            return Some(timespec64_to_ns(&ts64));
        }
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if raw_clock_gettime(clk_id, &mut ts) == 0 {
        Some(timespec_to_ns(&ts))
    } else {
        None
    }
}

#[inline]
fn translate_abs_deadline_ns(clk_id: libc::clockid_t, target_ns: u64, p: &ActiveParams) -> u64 {
    record_clock_source(p, CLOCK_SRC_WAIT);
    let tracker = if let Some(t) = tracker_for_monotonic(clk_id) {
        t
    } else if is_realtime_clock(clk_id) && p.hook_realtime {
        &TRACK_REALTIME
    } else {
        return target_ns;
    };

    let Some(now_real_ns) = raw_clock_ns_any(clk_id) else {
        return target_ns;
    };
    if clk_id == libc::CLOCK_MONOTONIC {
        if let Some((state, slot_idx, _)) = p.state_slot {
            state.slots[slot_idx]
                .last_heartbeat_ns
                .store(now_real_ns, Ordering::Relaxed);
        }
    }
    let (now_virt_ns, _) = tracker.advance(now_real_ns, p.speed, p.smooth_ramp);

    if now_virt_ns == now_real_ns && (!p.scale_sleep || (p.speed - 1.0).abs() < 1e-6) {
        return target_ns;
    }

    let diff_virt = target_ns.abs_diff(now_virt_ns);
    let diff_real = target_ns.abs_diff(now_real_ns);
    if now_virt_ns.abs_diff(now_real_ns) > 5_000_000 && diff_real < diff_virt {
        return target_ns;
    }

    if target_ns <= now_virt_ns {
        return now_real_ns;
    }

    let rem_virt = target_ns - now_virt_ns;
    let rem_real = if p.scale_sleep {
        safe_scale_sleep_ns(rem_virt, p.speed)
    } else {
        rem_virt
    };
    now_real_ns.saturating_add(rem_real)
}

static REAL_SYSCALL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type RealSyscallFn = unsafe extern "C" fn(
    libc::c_long,
    libc::c_long,
    libc::c_long,
    libc::c_long,
    libc::c_long,
    libc::c_long,
    libc::c_long,
) -> libc::c_long;

/// Invoke glibc's underlying `syscall()` via `RTLD_NEXT` so our own exported `syscall`
/// hook never recurses. Preserves `errno` and returns `-1` on kernel error.
#[inline]
pub(crate) unsafe fn call_real_syscall(
    num: libc::c_long,
    a1: libc::c_long,
    a2: libc::c_long,
    a3: libc::c_long,
    a4: libc::c_long,
    a5: libc::c_long,
    a6: libc::c_long,
) -> libc::c_long {
    let ptr = resolve_next(&REAL_SYSCALL, c"syscall");
    if ptr.is_null() {
        *libc::__errno_location() = libc::ENOSYS;
        return -1;
    }
    let f: RealSyscallFn = std::mem::transmute(ptr);
    f(num, a1, a2, a3, a4, a5, a6)
}

#[inline]
fn raw_clock_gettime(clk_id: libc::clockid_t, tp: *mut libc::timespec) -> libc::c_int {
    unsafe {
        call_real_syscall(
            libc::SYS_clock_gettime,
            clk_id as libc::c_long,
            tp as libc::c_long,
            0,
            0,
            0,
            0,
        ) as libc::c_int
    }
}

#[inline]
fn raw_nanosleep(req: *const libc::timespec, rem: *mut libc::timespec) -> libc::c_int {
    unsafe {
        call_real_syscall(
            libc::SYS_nanosleep,
            req as libc::c_long,
            rem as libc::c_long,
            0,
            0,
            0,
            0,
        ) as libc::c_int
    }
}

#[inline]
fn raw_clock_nanosleep(
    clockid: libc::clockid_t,
    flags: libc::c_int,
    request: *const libc::timespec,
    remain: *mut libc::timespec,
) -> libc::c_int {
    unsafe {
        let prev_errno = *libc::__errno_location();
        let ret = call_real_syscall(
            libc::SYS_clock_nanosleep,
            clockid as libc::c_long,
            flags as libc::c_long,
            request as libc::c_long,
            remain as libc::c_long,
            0,
            0,
        );
        if ret < 0 {
            let err = *libc::__errno_location();
            *libc::__errno_location() = prev_errno;
            err
        } else {
            0
        }
    }
}

#[inline]
fn raw_ioctl(fd: libc::c_int, request: libc::c_ulong, arg: *mut c_void) -> libc::c_int {
    unsafe {
        call_real_syscall(
            libc::SYS_ioctl,
            fd as libc::c_long,
            request as libc::c_long,
            arg as libc::c_long,
            0,
            0,
            0,
        ) as libc::c_int
    }
}

#[inline]
fn raw_poll(fds: *mut libc::pollfd, nfds: libc::nfds_t, timeout: libc::c_int) -> libc::c_int {
    unsafe {
        call_real_syscall(
            libc::SYS_poll,
            fds as libc::c_long,
            nfds as libc::c_long,
            timeout as libc::c_long,
            0,
            0,
            0,
        ) as libc::c_int
    }
}

#[inline]
fn raw_ppoll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    tmo_p: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    unsafe {
        call_real_syscall(
            libc::SYS_ppoll,
            fds as libc::c_long,
            nfds as libc::c_long,
            tmo_p as libc::c_long,
            sigmask as libc::c_long,
            KERNEL_SIGSET_BYTES as libc::c_long,
            0,
        ) as libc::c_int
    }
}

#[inline]
unsafe fn resolve_next(cache: &AtomicPtr<c_void>, sym: &'static CStr) -> *mut c_void {
    let ptr = cache.load(Ordering::Acquire);
    if !ptr.is_null() {
        return ptr;
    }
    let resolved = libc::dlsym(libc::RTLD_NEXT, sym.as_ptr());
    if !resolved.is_null() {
        cache.store(resolved, Ordering::Release);
    }
    resolved
}

#[no_mangle]
pub unsafe extern "C" fn clock_gettime(
    clk_id: libc::clockid_t,
    tp: *mut libc::timespec,
) -> libc::c_int {
    let ret = raw_clock_gettime(clk_id, tp);
    if ret != 0 || tp.is_null() {
        return ret;
    }

    let Some(p) = current_params(true) else {
        return 0;
    };

    let real_ns = timespec_to_ns(&*tp);

    if let Some(tracker) = tracker_for_monotonic(clk_id) {
        let (virt_ns, cur_speed) = tracker.advance(real_ns, p.speed, p.smooth_ramp);
        if clk_id == libc::CLOCK_MONOTONIC {
            publish_mono_telemetry(&p, real_ns, virt_ns, cur_speed);
        } else if clk_id == libc::CLOCK_MONOTONIC_RAW {
            record_clock_source(&p, CLOCK_SRC_MONO_RAW);
            if let Some((state, slot_idx, true)) = p.state_slot {
                let drift_ms = ((virt_ns as i128) - (real_ns as i128)) / 1_000_000;
                state.slots[slot_idx]
                    .effective_speed_bits
                    .store(cur_speed.to_bits(), Ordering::Relaxed);
                state.slots[slot_idx]
                    .virtual_drift_ms
                    .store(drift_ms as i64, Ordering::Relaxed);
                if let Some(now_mono) = raw_clock_ns_any(libc::CLOCK_MONOTONIC) {
                    state.slots[slot_idx]
                        .last_heartbeat_ns
                        .store(now_mono, Ordering::Relaxed);
                }
            }
        }
        *tp = ns_to_timespec(virt_ns);
    } else if is_realtime_clock(clk_id) && p.hook_realtime {
        record_clock_source(&p, CLOCK_SRC_REALTIME);
        let (virt_ns, _) = TRACK_REALTIME.advance(real_ns, p.speed, p.smooth_ramp);
        *tp = ns_to_timespec(virt_ns);
    }

    0
}

/// vDSO symbol alias for runtimes that resolve `__vdso_clock_gettime` dynamically.
#[no_mangle]
pub unsafe extern "C" fn __vdso_clock_gettime(
    clk_id: libc::clockid_t,
    tp: *mut libc::timespec,
) -> libc::c_int {
    clock_gettime(clk_id, tp)
}

#[no_mangle]
pub unsafe extern "C" fn gettimeofday(
    tv: *mut libc::timeval,
    tz: *mut c_void,
) -> libc::c_int {
    if !tz.is_null() {
        std::ptr::write_bytes(tz as *mut u8, 0, std::mem::size_of::<libc::timezone>());
    }
    if tv.is_null() {
        return 0;
    }

    let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
        return -1;
    };

    if let Some(p) = current_params(true) {
        if p.hook_realtime {
            let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
            ns = virt_ns;
        }
    }

    (*tv).tv_sec = (ns / 1_000_000_000) as libc::time_t;
    (*tv).tv_usec = ((ns % 1_000_000_000) / 1_000) as libc::suseconds_t;
    0
}

/// vDSO symbol alias for runtimes that resolve `__vdso_gettimeofday` dynamically.
#[no_mangle]
pub unsafe extern "C" fn __vdso_gettimeofday(
    tv: *mut libc::timeval,
    tz: *mut c_void,
) -> libc::c_int {
    gettimeofday(tv, tz)
}

#[no_mangle]
pub unsafe extern "C" fn time(tloc: *mut libc::time_t) -> libc::time_t {
    let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
        return -1;
    };

    if let Some(p) = current_params(false) {
        if p.hook_realtime {
            let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
            ns = virt_ns;
        }
    }

    let secs = (ns / 1_000_000_000) as libc::time_t;
    if !tloc.is_null() {
        *tloc = secs;
    }
    secs
}

/// vDSO symbol alias for runtimes that resolve `__vdso_time` dynamically.
#[no_mangle]
pub unsafe extern "C" fn __vdso_time(tloc: *mut libc::time_t) -> libc::time_t {
    time(tloc)
}

static REAL_TIMESPEC_GET: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// C11 `timespec_get` hook (`TIME_UTC == 1`).
#[no_mangle]
pub unsafe extern "C" fn timespec_get(
    ts: *mut libc::timespec,
    base: libc::c_int,
) -> libc::c_int {
    const TIME_UTC: libc::c_int = 1;
    if base == TIME_UTC && !ts.is_null() {
        let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
            return 0;
        };
        if let Some(p) = current_params(true) {
            if p.hook_realtime {
                let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
                ns = virt_ns;
            }
        }
        *ts = ns_to_timespec(ns);
        return base;
    }

    type TimespecGetFn = unsafe extern "C" fn(*mut libc::timespec, libc::c_int) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_TIMESPEC_GET, c"timespec_get");
    if orig_ptr.is_null() {
        return 0;
    }
    let orig: TimespecGetFn = std::mem::transmute(orig_ptr);
    orig(ts, base)
}

#[no_mangle]
pub unsafe extern "C" fn nanosleep(
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> libc::c_int {
    if req.is_null() {
        return raw_nanosleep(req, rem);
    }

    let Some(p) = current_params(false) else {
        return raw_nanosleep(req, rem);
    };

    if !p.scale_sleep {
        return raw_nanosleep(req, rem);
    }

    let req_ns = timespec_to_ns(&*req);
    let scaled_ns = safe_scale_sleep_ns(req_ns, p.speed);
    let scaled_req = ns_to_timespec(scaled_ns);
    let mut raw_rem = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rem_ptr = if rem.is_null() {
        std::ptr::null_mut()
    } else {
        &mut raw_rem as *mut libc::timespec
    };
    let ret = raw_nanosleep(&scaled_req, rem_ptr);
    if ret < 0 && !rem.is_null() && *libc::__errno_location() == libc::EINTR {
        let rem_real_ns = timespec_to_ns(&raw_rem);
        let rem_virt_ns = (((rem_real_ns as f64) * p.speed) as u64).min(req_ns);
        *rem = ns_to_timespec(rem_virt_ns);
    }
    ret
}

#[no_mangle]
pub unsafe extern "C" fn usleep(usec: libc::useconds_t) -> libc::c_int {
    let mut ns = (usec as u64).saturating_mul(1_000);
    if let Some(p) = current_params(false) {
        if p.scale_sleep {
            ns = safe_scale_sleep_ns(ns, p.speed);
        }
    }
    let req = ns_to_timespec(ns);
    raw_nanosleep(&req, std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn clock_nanosleep(
    clockid: libc::clockid_t,
    flags: libc::c_int,
    request: *const libc::timespec,
    remain: *mut libc::timespec,
) -> libc::c_int {
    if request.is_null() {
        return raw_clock_nanosleep(clockid, flags, request, remain);
    }

    let Some(p) = current_params(false) else {
        return raw_clock_nanosleep(clockid, flags, request, remain);
    };

    if (flags & libc::TIMER_ABSTIME) == 0 {
        if !p.scale_sleep {
            return raw_clock_nanosleep(clockid, flags, request, remain);
        }
        let req_ns = timespec_to_ns(&*request);
        let scaled_ns = safe_scale_sleep_ns(req_ns, p.speed);
        let scaled_req = ns_to_timespec(scaled_ns);
        let mut raw_rem = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let rem_ptr = if remain.is_null() {
            std::ptr::null_mut()
        } else {
            &mut raw_rem as *mut libc::timespec
        };
        let err = raw_clock_nanosleep(clockid, flags, &scaled_req, rem_ptr);
        if err == libc::EINTR && !remain.is_null() {
            let rem_real_ns = timespec_to_ns(&raw_rem);
            let rem_virt_ns = (((rem_real_ns as f64) * p.speed) as u64).min(req_ns);
            *remain = ns_to_timespec(rem_virt_ns);
        }
        err
    } else {
        let target_ns = timespec_to_ns(&*request);
        let real_deadline = translate_abs_deadline_ns(clockid, target_ns, &p);
        let real_ts = ns_to_timespec(real_deadline);
        raw_clock_nanosleep(clockid, flags, &real_ts, remain)
    }
}

/// Hooked `poll` for non-NTSYNC (`esync`/`fsync`) short frame-pacing timeouts (1..=50 ms).
#[no_mangle]
pub unsafe extern "C" fn poll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: libc::c_int,
) -> libc::c_int {
    if timeout > 0 && timeout <= 50 {
        if let Some(p) = current_params(false) {
            if p.scale_sleep {
                let ns = (timeout as u64) * 1_000_000;
                let scaled_ms = (safe_scale_sleep_ns(ns, p.speed) / 1_000_000).clamp(1, 150);
                return raw_poll(fds, nfds, scaled_ms as libc::c_int);
            }
        }
    }
    raw_poll(fds, nfds, timeout)
}

/// Hooked `ppoll` for non-NTSYNC (`esync`/`fsync`) short frame-pacing timeouts (<= 50 ms).
#[no_mangle]
pub unsafe extern "C" fn ppoll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    tmo_p: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    if !tmo_p.is_null() {
        let req_ns = timespec_to_ns(&*tmo_p);
        if req_ns > 0 && req_ns <= 50_000_000 {
            if let Some(p) = current_params(false) {
                if p.scale_sleep {
                    let scaled_ts = ns_to_timespec(safe_scale_sleep_ns(req_ns, p.speed));
                    return raw_ppoll(fds, nfds, &scaled_ts, sigmask);
                }
            }
        }
    }
    raw_ppoll(fds, nfds, tmo_p, sigmask)
}

#[no_mangle]
pub unsafe extern "C" fn ioctl(
    fd: libc::c_int,
    request: libc::c_ulong,
    arg: *mut c_void,
) -> libc::c_int {
    if (request == NTSYNC_IOC_WAIT_ANY || request == NTSYNC_IOC_WAIT_ALL) && !arg.is_null() {
        if let Some(p) = current_params(false) {
            let user_args = &mut *(arg as *mut NtsyncWaitArgs);
            if user_args.timeout != u64::MAX && user_args.timeout != 0 {
                let clk_id = if (user_args.flags & NTSYNC_WAIT_REALTIME) != 0 {
                    libc::CLOCK_REALTIME
                } else {
                    libc::CLOCK_MONOTONIC
                };

                let mut local = *user_args;
                local.timeout = translate_abs_deadline_ns(clk_id, user_args.timeout, &p);
                let ret = raw_ioctl(fd, request, &mut local as *mut NtsyncWaitArgs as *mut c_void);
                user_args.index = local.index;
                return ret;
            }
        }
    }

    raw_ioctl(fd, request, arg)
}

static REAL_PTHREAD_CREATE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_PTHREAD_SETNAME_NP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_PTHREAD_COND_TIMEDWAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_PTHREAD_COND_CLOCKWAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_SEM_TIMEDWAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_SEM_CLOCKWAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_TIMERFD_CREATE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_TIMERFD_SETTIME: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type PthreadStartFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type PthreadCreateFn = unsafe extern "C" fn(
    *mut libc::pthread_t,
    *const libc::pthread_attr_t,
    PthreadStartFn,
    *mut c_void,
) -> libc::c_int;

struct AudioThreadStart {
    start_routine: PthreadStartFn,
    arg: *mut c_void,
}

unsafe extern "C" fn audio_thread_trampoline(raw: *mut c_void) -> *mut c_void {
    let ctx = Box::from_raw(raw as *mut AudioThreadStart);
    mark_current_thread_dso_excluded();
    (ctx.start_routine)(ctx.arg)
}

/// Intercept `pthread_create` to auto-detect unnamed audio, media-decoder, and GPU driver
/// worker threads via `dladdr(start_routine)` with zero overhead on steady-state timer calls.
#[no_mangle]
pub unsafe extern "C" fn pthread_create(
    thread: *mut libc::pthread_t,
    attr: *const libc::pthread_attr_t,
    start_routine: PthreadStartFn,
    arg: *mut c_void,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_PTHREAD_CREATE, c"pthread_create");
    if orig_ptr.is_null() {
        return libc::EAGAIN;
    }
    let orig: PthreadCreateFn = std::mem::transmute(orig_ptr);

    if matches!(hook_mode(), HookMode::Active(_, _) | HookMode::Detached)
        && is_address_in_excluded_dso(start_routine as usize as *const c_void)
    {
        let boxed = Box::into_raw(Box::new(AudioThreadStart { start_routine, arg }));
        let ret = orig(thread, attr, audio_thread_trampoline, boxed as *mut c_void);
        if ret != 0 {
            drop(Box::from_raw(boxed));
        }
        return ret;
    }

    orig(thread, attr, start_routine, arg)
}

/// Intercept `pthread_setname_np` so Wine/Proton and native game threads that rename themselves
/// to an audio/mixer/driver name after creation are excluded immediately on the very next call.
#[no_mangle]
pub unsafe extern "C" fn pthread_setname_np(
    thread: libc::pthread_t,
    name: *const libc::c_char,
) -> libc::c_int {
    type PthreadSetnameNpFn =
        unsafe extern "C" fn(libc::pthread_t, *const libc::c_char) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_PTHREAD_SETNAME_NP, c"pthread_setname_np");
    if orig_ptr.is_null() {
        return libc::ENOSYS;
    }
    let orig: PthreadSetnameNpFn = std::mem::transmute(orig_ptr);
    let ret = orig(thread, name);
    if ret == 0 && !name.is_null() && libc::pthread_equal(thread, libc::pthread_self()) != 0 {
        if let Ok(s) = CStr::from_ptr(name).to_str() {
            let excluded = is_thread_name_excluded(s);
            let _ = TLS_EX.try_with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if excluded {
                        st.excluded = true;
                    } else {
                        st.calls = 0;
                    }
                }
            });
        }
    }
    ret
}

/// Lock-free 16-entry ring mapping `timerfd` file descriptors to their `clockid_t`.
static TIMERFD_TABLE: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static TIMERFD_CURSOR: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn record_timerfd_clock(fd: libc::c_int, clockid: libc::clockid_t) {
    if fd >= 0 {
        let idx = TIMERFD_CURSOR.fetch_add(1, Ordering::Relaxed) & 0x0f;
        let packed = (1u64 << 63) | ((fd as u32 as u64) << 32) | (clockid as u32 as u64);
        TIMERFD_TABLE[idx].store(packed, Ordering::Relaxed);
    }
}

#[inline]
fn lookup_timerfd_clock(fd: libc::c_int) -> libc::clockid_t {
    let key = (1u64 << 63) | ((fd as u32 as u64) << 32);
    for slot in &TIMERFD_TABLE {
        let v = slot.load(Ordering::Relaxed);
        if (v & 0xFFFF_FFFF_0000_0000) == key {
            return (v & 0xFFFF_FFFF) as libc::clockid_t;
        }
    }
    libc::CLOCK_MONOTONIC
}

#[no_mangle]
pub unsafe extern "C" fn timerfd_create(
    clockid: libc::clockid_t,
    flags: libc::c_int,
) -> libc::c_int {
    type TimerfdCreateFn = unsafe extern "C" fn(libc::clockid_t, libc::c_int) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_TIMERFD_CREATE, c"timerfd_create");
    if orig_ptr.is_null() {
        *libc::__errno_location() = libc::ENOSYS;
        return -1;
    }
    let orig: TimerfdCreateFn = std::mem::transmute(orig_ptr);
    let fd = orig(clockid, flags);
    if fd >= 0 {
        record_timerfd_clock(fd, clockid);
    }
    fd
}

#[no_mangle]
pub unsafe extern "C" fn timerfd_settime(
    fd: libc::c_int,
    flags: libc::c_int,
    new_value: *const libc::itimerspec,
    old_value: *mut libc::itimerspec,
) -> libc::c_int {
    type TimerfdSettimeFn = unsafe extern "C" fn(
        libc::c_int,
        libc::c_int,
        *const libc::itimerspec,
        *mut libc::itimerspec,
    ) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_TIMERFD_SETTIME, c"timerfd_settime");
    if orig_ptr.is_null() {
        *libc::__errno_location() = libc::ENOSYS;
        return -1;
    }
    let orig: TimerfdSettimeFn = std::mem::transmute(orig_ptr);

    if !new_value.is_null() {
        if let Some(p) = current_params(false) {
            let clk_id = lookup_timerfd_clock(fd);
            let nv = &*new_value;
            let val_ns = timespec_to_ns(&nv.it_value);
            let int_ns = timespec_to_ns(&nv.it_interval);

            let new_val_ns = if val_ns == 0 {
                0
            } else if (flags & libc::TFD_TIMER_ABSTIME) != 0 {
                translate_abs_deadline_ns(clk_id, val_ns, &p)
            } else if p.scale_sleep && val_ns <= 250_000_000 {
                safe_scale_sleep_ns(val_ns, p.speed).max(1_000)
            } else {
                val_ns
            };

            let new_int_ns = if int_ns > 0 && p.scale_sleep && int_ns <= 250_000_000 {
                safe_scale_sleep_ns(int_ns, p.speed).max(1_000)
            } else {
                int_ns
            };

            if new_val_ns != val_ns || new_int_ns != int_ns {
                let scaled = libc::itimerspec {
                    it_interval: ns_to_timespec(new_int_ns),
                    it_value: ns_to_timespec(new_val_ns),
                };
                return orig(fd, flags, &scaled, old_value);
            }
        }
    }

    orig(fd, flags, new_value, old_value)
}

type PthreadCondTimedwaitFn = unsafe extern "C" fn(
    *mut libc::pthread_cond_t,
    *mut libc::pthread_mutex_t,
    *const libc::timespec,
) -> libc::c_int;

type PthreadCondClockwaitFn = unsafe extern "C" fn(
    *mut libc::pthread_cond_t,
    *mut libc::pthread_mutex_t,
    libc::clockid_t,
    *const libc::timespec,
) -> libc::c_int;

type SemTimedwaitFn =
    unsafe extern "C" fn(*mut libc::sem_t, *const libc::timespec) -> libc::c_int;

type SemClockwaitFn = unsafe extern "C" fn(
    *mut libc::sem_t,
    libc::clockid_t,
    *const libc::timespec,
) -> libc::c_int;

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_clockwait(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    clock_id: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_PTHREAD_COND_CLOCKWAIT, c"pthread_cond_clockwait");
    if orig_ptr.is_null() {
        return libc::ENOSYS;
    }
    let orig: PthreadCondClockwaitFn = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(cond, mutex, clock_id, abstime);
    }

    if let Some(p) = current_params(false) {
        let real_ns = translate_abs_deadline_ns(clock_id, timespec_to_ns(&*abstime), &p);
        let real_ts = ns_to_timespec(real_ns);
        return orig(cond, mutex, clock_id, &real_ts);
    }

    orig(cond, mutex, clock_id, abstime)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_timedwait(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_PTHREAD_COND_TIMEDWAIT, c"pthread_cond_timedwait");
    if orig_ptr.is_null() {
        return libc::ENOSYS;
    }
    let orig: PthreadCondTimedwaitFn = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(cond, mutex, abstime);
    }

    if let Some(p) = current_params(false) {
        let target_ns = timespec_to_ns(&*abstime);
        let clk_id = if target_ns > 1_500_000_000_000_000_000 {
            libc::CLOCK_REALTIME
        } else {
            libc::CLOCK_MONOTONIC
        };
        let real_ns = translate_abs_deadline_ns(clk_id, target_ns, &p);
        let real_ts = ns_to_timespec(real_ns);
        return orig(cond, mutex, &real_ts);
    }

    orig(cond, mutex, abstime)
}

#[no_mangle]
pub unsafe extern "C" fn sem_clockwait(
    sem: *mut libc::sem_t,
    clock_id: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_SEM_CLOCKWAIT, c"sem_clockwait");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: SemClockwaitFn = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(sem, clock_id, abstime);
    }

    if let Some(p) = current_params(false) {
        let real_ns = translate_abs_deadline_ns(clock_id, timespec_to_ns(&*abstime), &p);
        let real_ts = ns_to_timespec(real_ns);
        return orig(sem, clock_id, &real_ts);
    }

    orig(sem, clock_id, abstime)
}

#[no_mangle]
pub unsafe extern "C" fn sem_timedwait(
    sem: *mut libc::sem_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_SEM_TIMEDWAIT, c"sem_timedwait");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: SemTimedwaitFn = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(sem, abstime);
    }

    if let Some(p) = current_params(false) {
        if p.hook_realtime {
            let real_ns =
                translate_abs_deadline_ns(libc::CLOCK_REALTIME, timespec_to_ns(&*abstime), &p);
            let real_ts = ns_to_timespec(real_ns);
            return orig(sem, &real_ts);
        }
    }

    orig(sem, abstime)
}

static REAL_SELECT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_PSELECT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_EPOLL_WAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static REAL_EPOLL_PWAIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type SelectFn = unsafe extern "C" fn(
    libc::c_int,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::timeval,
) -> libc::c_int;

type PselectFn = unsafe extern "C" fn(
    libc::c_int,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *const libc::timespec,
    *const libc::sigset_t,
) -> libc::c_int;

type EpollWaitFn =
    unsafe extern "C" fn(libc::c_int, *mut libc::epoll_event, libc::c_int, libc::c_int) -> libc::c_int;

type EpollPwaitFn = unsafe extern "C" fn(
    libc::c_int,
    *mut libc::epoll_event,
    libc::c_int,
    libc::c_int,
    *const libc::sigset_t,
) -> libc::c_int;

/// Hooked `select` for native Linux game loops using short frame-pacing timeouts (<= 50 ms).
#[no_mangle]
pub unsafe extern "C" fn select(
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *mut libc::timeval,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_SELECT, c"select");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: SelectFn = std::mem::transmute(orig_ptr);

    if !timeout.is_null() {
        let tv = &*timeout;
        if tv.tv_sec >= 0 && tv.tv_usec >= 0 {
            let req_ns = (tv.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add((tv.tv_usec as u64).saturating_mul(1_000));
            if req_ns > 0 && req_ns <= 50_000_000 {
                if let Some(p) = current_params(false) {
                    if p.scale_sleep {
                        let scaled_ns = safe_scale_sleep_ns(req_ns, p.speed);
                        let mut scaled_tv = libc::timeval {
                            tv_sec: (scaled_ns / 1_000_000_000) as libc::time_t,
                            tv_usec: ((scaled_ns % 1_000_000_000) / 1_000) as libc::suseconds_t,
                        };
                        return orig(nfds, readfds, writefds, exceptfds, &mut scaled_tv);
                    }
                }
            }
        }
    }

    orig(nfds, readfds, writefds, exceptfds, timeout)
}

/// Hooked `pselect` for native Linux game loops using short frame-pacing timeouts (<= 50 ms).
#[no_mangle]
pub unsafe extern "C" fn pselect(
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_PSELECT, c"pselect");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: PselectFn = std::mem::transmute(orig_ptr);

    if !timeout.is_null() {
        let req_ns = timespec_to_ns(&*timeout);
        if req_ns > 0 && req_ns <= 50_000_000 {
            if let Some(p) = current_params(false) {
                if p.scale_sleep {
                    let scaled_ts = ns_to_timespec(safe_scale_sleep_ns(req_ns, p.speed));
                    return orig(nfds, readfds, writefds, exceptfds, &scaled_ts, sigmask);
                }
            }
        }
    }

    orig(nfds, readfds, writefds, exceptfds, timeout, sigmask)
}

/// Hooked `epoll_wait` for native Linux event loops using short frame-pacing timeouts (1..=50 ms).
#[no_mangle]
pub unsafe extern "C" fn epoll_wait(
    epfd: libc::c_int,
    events: *mut libc::epoll_event,
    maxevents: libc::c_int,
    timeout: libc::c_int,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_EPOLL_WAIT, c"epoll_wait");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: EpollWaitFn = std::mem::transmute(orig_ptr);

    if timeout > 0 && timeout <= 50 {
        if let Some(p) = current_params(false) {
            if p.scale_sleep {
                let ns = (timeout as u64) * 1_000_000;
                let scaled_ms = (safe_scale_sleep_ns(ns, p.speed) / 1_000_000).clamp(1, 150);
                return orig(epfd, events, maxevents, scaled_ms as libc::c_int);
            }
        }
    }

    orig(epfd, events, maxevents, timeout)
}

/// Hooked `epoll_pwait` for native Linux event loops using short frame-pacing timeouts (1..=50 ms).
#[no_mangle]
pub unsafe extern "C" fn epoll_pwait(
    epfd: libc::c_int,
    events: *mut libc::epoll_event,
    maxevents: libc::c_int,
    timeout: libc::c_int,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    let orig_ptr = resolve_next(&REAL_EPOLL_PWAIT, c"epoll_pwait");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: EpollPwaitFn = std::mem::transmute(orig_ptr);

    if timeout > 0 && timeout <= 50 {
        if let Some(p) = current_params(false) {
            if p.scale_sleep {
                let ns = (timeout as u64) * 1_000_000;
                let scaled_ms = (safe_scale_sleep_ns(ns, p.speed) / 1_000_000).clamp(1, 150);
                return orig(epfd, events, maxevents, scaled_ms as libc::c_int, sigmask);
            }
        }
    }

    orig(epfd, events, maxevents, timeout, sigmask)
}

// =============================================================================
// 32-bit x86 (`i686`) GLIBC 2.34+ `_TIME_BITS=64` Symbol Hooks
//
// Modern 32-bit Proton (`i386-unix/ntdll.so`, Steam Runtime Sniper, Fedora)
// compiles with `_TIME_BITS=64`, redirecting C calls to `__clock_gettime64`,
// `__gettimeofday64`, `__ioctl_time64` (NTSYNC!), `__nanosleep64`, `__select64`, etc.
// =============================================================================

#[cfg(target_arch = "x86")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec64 {
    pub tv_sec: i64,
    pub tv_nsec: i32,
    /// Padding in user-space `struct __timespec64` on little-endian i386; must be
    /// zeroed when passing to kernel `SYS_*_time64` syscalls (`__kernel_timespec`).
    pub _pad: i32,
}

#[cfg(target_arch = "x86")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timeval64 {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[cfg(target_arch = "x86")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Itimerspec64 {
    pub it_interval: Timespec64,
    pub it_value: Timespec64,
}

#[cfg(target_arch = "x86")]
#[inline]
fn timespec64_to_ns(ts: &Timespec64) -> u64 {
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((ts.tv_nsec.max(0)) as u64)
}

#[cfg(target_arch = "x86")]
#[inline]
fn ns_to_timespec64(ns: u64) -> Timespec64 {
    Timespec64 {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i32,
        _pad: 0,
    }
}

#[cfg(target_arch = "x86")]
#[inline]
fn sanitize_user_ts64(ts: &Timespec64) -> Timespec64 {
    Timespec64 {
        tv_sec: ts.tv_sec,
        tv_nsec: ts.tv_nsec,
        _pad: 0,
    }
}

#[cfg(target_arch = "x86")]
const SYS_CLOCK_GETTIME64: libc::c_long = 403;
#[cfg(target_arch = "x86")]
const SYS_CLOCK_NANOSLEEP_TIME64: libc::c_long = 407;
#[cfg(target_arch = "x86")]
const SYS_PPOLL_TIME64: libc::c_long = 414;
#[cfg(target_arch = "x86")]
const SYS_FUTEX_TIME64: libc::c_long = 422;

#[cfg(target_arch = "x86")]
#[inline]
fn raw_clock_gettime64(clk_id: libc::clockid_t, tp: *mut Timespec64) -> libc::c_int {
    unsafe {
        call_real_syscall(
            SYS_CLOCK_GETTIME64,
            clk_id as libc::c_long,
            tp as libc::c_long,
            0,
            0,
            0,
            0,
        ) as libc::c_int
    }
}

#[cfg(target_arch = "x86")]
#[inline]
fn raw_clock_nanosleep_time64(
    clockid: libc::clockid_t,
    flags: libc::c_int,
    request: *const Timespec64,
    remain: *mut Timespec64,
) -> libc::c_int {
    let clean_req;
    let req_ptr = if request.is_null() {
        std::ptr::null()
    } else {
        clean_req = sanitize_user_ts64(unsafe { &*request });
        &clean_req as *const Timespec64
    };
    unsafe {
        let prev_errno = *libc::__errno_location();
        let ret = call_real_syscall(
            SYS_CLOCK_NANOSLEEP_TIME64,
            clockid as libc::c_long,
            flags as libc::c_long,
            req_ptr as libc::c_long,
            remain as libc::c_long,
            0,
            0,
        );
        if ret < 0 {
            let err = *libc::__errno_location();
            *libc::__errno_location() = prev_errno;
            err
        } else {
            0
        }
    }
}

#[cfg(target_arch = "x86")]
#[inline]
fn raw_nanosleep64(req: *const Timespec64, rem: *mut Timespec64) -> libc::c_int {
    let err = raw_clock_nanosleep_time64(libc::CLOCK_MONOTONIC, 0, req, rem);
    if err != 0 {
        unsafe { *libc::__errno_location() = err };
        -1
    } else {
        0
    }
}

#[cfg(target_arch = "x86")]
#[inline]
fn raw_ppoll_time64(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    tmo_p: *const Timespec64,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    let clean_tmo;
    let tmo_ptr = if tmo_p.is_null() {
        std::ptr::null()
    } else {
        clean_tmo = sanitize_user_ts64(unsafe { &*tmo_p });
        &clean_tmo as *const Timespec64
    };
    unsafe {
        call_real_syscall(
            SYS_PPOLL_TIME64,
            fds as libc::c_long,
            nfds as libc::c_long,
            tmo_ptr as libc::c_long,
            sigmask as libc::c_long,
            KERNEL_SIGSET_BYTES as libc::c_long,
            0,
        ) as libc::c_int
    }
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __clock_gettime64(
    clk_id: libc::clockid_t,
    tp: *mut Timespec64,
) -> libc::c_int {
    let ret = raw_clock_gettime64(clk_id, tp);
    if ret != 0 || tp.is_null() {
        return ret;
    }

    let Some(p) = current_params(true) else {
        return 0;
    };

    let real_ns = timespec64_to_ns(&*tp);

    if let Some(tracker) = tracker_for_monotonic(clk_id) {
        let (virt_ns, cur_speed) = tracker.advance(real_ns, p.speed, p.smooth_ramp);
        if clk_id == libc::CLOCK_MONOTONIC {
            publish_mono_telemetry(&p, real_ns, virt_ns, cur_speed);
        } else if clk_id == libc::CLOCK_MONOTONIC_RAW {
            if let Some((state, slot_idx, true)) = p.state_slot {
                let drift_ms = ((virt_ns as i128) - (real_ns as i128)) / 1_000_000;
                state.slots[slot_idx]
                    .effective_speed_bits
                    .store(cur_speed.to_bits(), Ordering::Relaxed);
                state.slots[slot_idx]
                    .virtual_drift_ms
                    .store(drift_ms as i64, Ordering::Relaxed);
                if let Some(now_mono) = raw_clock_ns_any(libc::CLOCK_MONOTONIC) {
                    state.slots[slot_idx]
                        .last_heartbeat_ns
                        .store(now_mono, Ordering::Relaxed);
                }
            }
        }
        *tp = ns_to_timespec64(virt_ns);
    } else if is_realtime_clock(clk_id) && p.hook_realtime {
        let (virt_ns, _) = TRACK_REALTIME.advance(real_ns, p.speed, p.smooth_ramp);
        *tp = ns_to_timespec64(virt_ns);
    }

    0
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __vdso_clock_gettime64(
    clk_id: libc::clockid_t,
    tp: *mut Timespec64,
) -> libc::c_int {
    __clock_gettime64(clk_id, tp)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __gettimeofday64(
    tv: *mut Timeval64,
    tz: *mut c_void,
) -> libc::c_int {
    if !tz.is_null() {
        std::ptr::write_bytes(tz as *mut u8, 0, std::mem::size_of::<libc::timezone>());
    }
    if tv.is_null() {
        return 0;
    }

    let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
        return -1;
    };

    if let Some(p) = current_params(true) {
        if p.hook_realtime {
            let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
            ns = virt_ns;
        }
    }

    (*tv).tv_sec = (ns / 1_000_000_000) as i64;
    (*tv).tv_usec = ((ns % 1_000_000_000) / 1_000) as i64;
    0
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __time64(tloc: *mut i64) -> i64 {
    let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
        return -1;
    };

    if let Some(p) = current_params(false) {
        if p.hook_realtime {
            let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
            ns = virt_ns;
        }
    }

    let secs = (ns / 1_000_000_000) as i64;
    if !tloc.is_null() {
        *tloc = secs;
    }
    secs
}

#[cfg(target_arch = "x86")]
static REAL_TIMESPEC_GET64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __timespec_get64(
    ts: *mut Timespec64,
    base: libc::c_int,
) -> libc::c_int {
    const TIME_UTC: libc::c_int = 1;
    if base == TIME_UTC && !ts.is_null() {
        let Some(mut ns) = raw_clock_ns_any(libc::CLOCK_REALTIME) else {
            return 0;
        };
        if let Some(p) = current_params(true) {
            if p.hook_realtime {
                let (virt_ns, _) = TRACK_REALTIME.advance(ns, p.speed, p.smooth_ramp);
                ns = virt_ns;
            }
        }
        *ts = ns_to_timespec64(ns);
        return base;
    }

    type Fn64 = unsafe extern "C" fn(*mut Timespec64, libc::c_int) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_TIMESPEC_GET64, c"__timespec_get64");
    if orig_ptr.is_null() {
        return 0;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);
    orig(ts, base)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __nanosleep64(
    req: *const Timespec64,
    rem: *mut Timespec64,
) -> libc::c_int {
    if req.is_null() {
        return raw_nanosleep64(req, rem);
    }

    let Some(p) = current_params(false) else {
        return raw_nanosleep64(req, rem);
    };

    if !p.scale_sleep {
        return raw_nanosleep64(req, rem);
    }

    let req_ns = timespec64_to_ns(&*req);
    let scaled_req = ns_to_timespec64(safe_scale_sleep_ns(req_ns, p.speed));
    let mut raw_rem = Timespec64 {
        tv_sec: 0,
        tv_nsec: 0,
        _pad: 0,
    };
    let rem_ptr = if rem.is_null() {
        std::ptr::null_mut()
    } else {
        &mut raw_rem as *mut Timespec64
    };
    let ret = raw_nanosleep64(&scaled_req, rem_ptr);
    if ret < 0 && !rem.is_null() && *libc::__errno_location() == libc::EINTR {
        let rem_real_ns = timespec64_to_ns(&raw_rem);
        let rem_virt_ns = (((rem_real_ns as f64) * p.speed) as u64).min(req_ns);
        *rem = ns_to_timespec64(rem_virt_ns);
    }
    ret
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __clock_nanosleep_time64(
    clockid: libc::clockid_t,
    flags: libc::c_int,
    request: *const Timespec64,
    remain: *mut Timespec64,
) -> libc::c_int {
    if request.is_null() {
        return raw_clock_nanosleep_time64(clockid, flags, request, remain);
    }

    let Some(p) = current_params(false) else {
        return raw_clock_nanosleep_time64(clockid, flags, request, remain);
    };

    if (flags & libc::TIMER_ABSTIME) == 0 {
        if !p.scale_sleep {
            return raw_clock_nanosleep_time64(clockid, flags, request, remain);
        }
        let req_ns = timespec64_to_ns(&*request);
        let scaled_req = ns_to_timespec64(safe_scale_sleep_ns(req_ns, p.speed));
        let mut raw_rem = Timespec64 {
            tv_sec: 0,
            tv_nsec: 0,
            _pad: 0,
        };
        let rem_ptr = if remain.is_null() {
            std::ptr::null_mut()
        } else {
            &mut raw_rem as *mut Timespec64
        };
        let err = raw_clock_nanosleep_time64(clockid, flags, &scaled_req, rem_ptr);
        if err == libc::EINTR && !remain.is_null() {
            let rem_real_ns = timespec64_to_ns(&raw_rem);
            let rem_virt_ns = (((rem_real_ns as f64) * p.speed) as u64).min(req_ns);
            *remain = ns_to_timespec64(rem_virt_ns);
        }
        err
    } else {
        let target_ns = timespec64_to_ns(&*request);
        let real_deadline = translate_abs_deadline_ns(clockid, target_ns, &p);
        let real_ts = ns_to_timespec64(real_deadline);
        raw_clock_nanosleep_time64(clockid, flags, &real_ts, remain)
    }
}

#[cfg(target_arch = "x86")]
static REAL_TIMERFD_SETTIME64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __timerfd_settime64(
    fd: libc::c_int,
    flags: libc::c_int,
    new_value: *const Itimerspec64,
    old_value: *mut Itimerspec64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        libc::c_int,
        libc::c_int,
        *const Itimerspec64,
        *mut Itimerspec64,
    ) -> libc::c_int;
    let orig_ptr = resolve_next(&REAL_TIMERFD_SETTIME64, c"__timerfd_settime64");
    if orig_ptr.is_null() {
        *libc::__errno_location() = libc::ENOSYS;
        return -1;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if !new_value.is_null() {
        if let Some(p) = current_params(false) {
            let clk_id = lookup_timerfd_clock(fd);
            let nv = &*new_value;
            let val_ns = timespec64_to_ns(&nv.it_value);
            let int_ns = timespec64_to_ns(&nv.it_interval);

            let new_val_ns = if val_ns == 0 {
                0
            } else if (flags & libc::TFD_TIMER_ABSTIME) != 0 {
                translate_abs_deadline_ns(clk_id, val_ns, &p)
            } else if p.scale_sleep && val_ns <= 250_000_000 {
                safe_scale_sleep_ns(val_ns, p.speed).max(1_000)
            } else {
                val_ns
            };

            let new_int_ns = if int_ns > 0 && p.scale_sleep && int_ns <= 250_000_000 {
                safe_scale_sleep_ns(int_ns, p.speed).max(1_000)
            } else {
                int_ns
            };

            if new_val_ns != val_ns || new_int_ns != int_ns {
                let scaled = Itimerspec64 {
                    it_interval: ns_to_timespec64(new_int_ns),
                    it_value: ns_to_timespec64(new_val_ns),
                };
                return orig(fd, flags, &scaled, old_value);
            }
        }
    }

    orig(fd, flags, new_value, old_value)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __ioctl_time64(
    fd: libc::c_int,
    request: libc::c_ulong,
    arg: *mut c_void,
) -> libc::c_int {
    ioctl(fd, request, arg)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __ppoll64(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    tmo_p: *const Timespec64,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    if !tmo_p.is_null() {
        let req_ns = timespec64_to_ns(&*tmo_p);
        if req_ns > 0 && req_ns <= 50_000_000 {
            if let Some(p) = current_params(false) {
                if p.scale_sleep {
                    let scaled_ts = ns_to_timespec64(safe_scale_sleep_ns(req_ns, p.speed));
                    return raw_ppoll_time64(fds, nfds, &scaled_ts, sigmask);
                }
            }
        }
    }
    raw_ppoll_time64(fds, nfds, tmo_p, sigmask)
}

#[cfg(target_arch = "x86")]
static REAL_SELECT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_arch = "x86")]
static REAL_PSELECT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_arch = "x86")]
static REAL_PTHREAD_COND_TIMEDWAIT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_arch = "x86")]
static REAL_PTHREAD_COND_CLOCKWAIT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_arch = "x86")]
static REAL_SEM_TIMEDWAIT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_arch = "x86")]
static REAL_SEM_CLOCKWAIT64: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __select64(
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *mut Timeval64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        libc::c_int,
        *mut libc::fd_set,
        *mut libc::fd_set,
        *mut libc::fd_set,
        *mut Timeval64,
    ) -> libc::c_int;

    let orig_ptr = resolve_next(&REAL_SELECT64, c"__select64");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if !timeout.is_null() {
        let tv = &*timeout;
        if tv.tv_sec >= 0 && tv.tv_usec >= 0 {
            let req_ns = (tv.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add((tv.tv_usec as u64).saturating_mul(1_000));
            if req_ns > 0 && req_ns <= 50_000_000 {
                if let Some(p) = current_params(false) {
                    if p.scale_sleep {
                        let scaled_ns = safe_scale_sleep_ns(req_ns, p.speed);
                        let mut scaled_tv = Timeval64 {
                            tv_sec: (scaled_ns / 1_000_000_000) as i64,
                            tv_usec: ((scaled_ns % 1_000_000_000) / 1_000) as i64,
                        };
                        return orig(nfds, readfds, writefds, exceptfds, &mut scaled_tv);
                    }
                }
            }
        }
    }

    orig(nfds, readfds, writefds, exceptfds, timeout)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __pselect64(
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *const Timespec64,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        libc::c_int,
        *mut libc::fd_set,
        *mut libc::fd_set,
        *mut libc::fd_set,
        *const Timespec64,
        *const libc::sigset_t,
    ) -> libc::c_int;

    let orig_ptr = resolve_next(&REAL_PSELECT64, c"__pselect64");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if !timeout.is_null() {
        let req_ns = timespec64_to_ns(&*timeout);
        if req_ns > 0 && req_ns <= 50_000_000 {
            if let Some(p) = current_params(false) {
                if p.scale_sleep {
                    let scaled_ts = ns_to_timespec64(safe_scale_sleep_ns(req_ns, p.speed));
                    return orig(nfds, readfds, writefds, exceptfds, &scaled_ts, sigmask);
                }
            }
        }
    }

    orig(nfds, readfds, writefds, exceptfds, timeout, sigmask)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __pthread_cond_clockwait64(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    clock_id: libc::clockid_t,
    abstime: *const Timespec64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        *mut libc::pthread_cond_t,
        *mut libc::pthread_mutex_t,
        libc::clockid_t,
        *const Timespec64,
    ) -> libc::c_int;

    let orig_ptr = resolve_next(
        &REAL_PTHREAD_COND_CLOCKWAIT64,
        c"__pthread_cond_clockwait64",
    );
    if orig_ptr.is_null() {
        return libc::ENOSYS;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(cond, mutex, clock_id, abstime);
    }

    if let Some(p) = current_params(false) {
        let real_ns = translate_abs_deadline_ns(clock_id, timespec64_to_ns(&*abstime), &p);
        let real_ts = ns_to_timespec64(real_ns);
        return orig(cond, mutex, clock_id, &real_ts);
    }

    orig(cond, mutex, clock_id, abstime)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __pthread_cond_timedwait64(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    abstime: *const Timespec64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        *mut libc::pthread_cond_t,
        *mut libc::pthread_mutex_t,
        *const Timespec64,
    ) -> libc::c_int;

    let orig_ptr = resolve_next(
        &REAL_PTHREAD_COND_TIMEDWAIT64,
        c"__pthread_cond_timedwait64",
    );
    if orig_ptr.is_null() {
        return libc::ENOSYS;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(cond, mutex, abstime);
    }

    if let Some(p) = current_params(false) {
        let target_ns = timespec64_to_ns(&*abstime);
        let clk_id = if target_ns > 1_500_000_000_000_000_000 {
            libc::CLOCK_REALTIME
        } else {
            libc::CLOCK_MONOTONIC
        };
        let real_ns = translate_abs_deadline_ns(clk_id, target_ns, &p);
        let real_ts = ns_to_timespec64(real_ns);
        return orig(cond, mutex, &real_ts);
    }

    orig(cond, mutex, abstime)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __sem_clockwait64(
    sem: *mut libc::sem_t,
    clock_id: libc::clockid_t,
    abstime: *const Timespec64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(
        *mut libc::sem_t,
        libc::clockid_t,
        *const Timespec64,
    ) -> libc::c_int;

    let orig_ptr = resolve_next(&REAL_SEM_CLOCKWAIT64, c"__sem_clockwait64");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(sem, clock_id, abstime);
    }

    if let Some(p) = current_params(false) {
        let real_ns = translate_abs_deadline_ns(clock_id, timespec64_to_ns(&*abstime), &p);
        let real_ts = ns_to_timespec64(real_ns);
        return orig(sem, clock_id, &real_ts);
    }

    orig(sem, clock_id, abstime)
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn __sem_timedwait64(
    sem: *mut libc::sem_t,
    abstime: *const Timespec64,
) -> libc::c_int {
    type Fn64 = unsafe extern "C" fn(*mut libc::sem_t, *const Timespec64) -> libc::c_int;

    let orig_ptr = resolve_next(&REAL_SEM_TIMEDWAIT64, c"__sem_timedwait64");
    if orig_ptr.is_null() {
        return -1;
    }
    let orig: Fn64 = std::mem::transmute(orig_ptr);

    if abstime.is_null() {
        return orig(sem, abstime);
    }

    if let Some(p) = current_params(false) {
        if p.hook_realtime {
            let real_ns =
                translate_abs_deadline_ns(libc::CLOCK_REALTIME, timespec64_to_ns(&*abstime), &p);
            let real_ts = ns_to_timespec64(real_ns);
            return orig(sem, &real_ts);
        }
    }

    orig(sem, abstime)
}

// =============================================================================
// `dlvsym` vDSO Interception & C `syscall()` Wrapper Hook
// =============================================================================

static REAL_DLVSYM: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type DlvsymFn = unsafe extern "C" fn(
    *mut c_void,
    *const libc::c_char,
    *const libc::c_char,
) -> *mut c_void;

/// Intercept `dlvsym` lookups for kernel vDSO clock symbols (e.g. SDL2/SDL3/custom engines
/// calling `dlvsym(RTLD_DEFAULT, "__vdso_clock_gettime", "LINUX_2.6")`).
#[no_mangle]
pub unsafe extern "C" fn dlvsym(
    handle: *mut c_void,
    symbol: *const libc::c_char,
    version: *const libc::c_char,
) -> *mut c_void {
    if !symbol.is_null() && handle != libc::RTLD_NEXT {
        if let Ok(name) = CStr::from_ptr(symbol).to_str() {
            match name {
                "clock_gettime" | "__vdso_clock_gettime" => {
                    return clock_gettime as *const () as *mut c_void;
                }
                "gettimeofday" | "__vdso_gettimeofday" => {
                    return gettimeofday as *const () as *mut c_void;
                }
                "time" | "__vdso_time" => {
                    return time as *const () as *mut c_void;
                }
                "timespec_get" => {
                    return timespec_get as *const () as *mut c_void;
                }
                #[cfg(target_arch = "x86")]
                "__clock_gettime64" | "__vdso_clock_gettime64" => {
                    return __clock_gettime64 as *const () as *mut c_void;
                }
                #[cfg(target_arch = "x86")]
                "__gettimeofday64" => {
                    return __gettimeofday64 as *const () as *mut c_void;
                }
                #[cfg(target_arch = "x86")]
                "__time64" => {
                    return __time64 as *const () as *mut c_void;
                }
                #[cfg(target_arch = "x86")]
                "__timespec_get64" => {
                    return __timespec_get64 as *const () as *mut c_void;
                }
                _ => {}
            }
        }
    }

    let orig_ptr = resolve_next(&REAL_DLVSYM, c"dlvsym");
    if orig_ptr.is_null() {
        return std::ptr::null_mut();
    }
    let orig: DlvsymFn = std::mem::transmute(orig_ptr);
    orig(handle, symbol, version)
}

/// Proton `fsync` (`SYS_futex_waitv` = 449) timeout translation so virtual-clock deadlines
/// never stall when `CLOCK_MONOTONIC` has drifted ahead of real time.
#[inline]
unsafe fn handle_futex_waitv(
    waiters: libc::c_long,
    nr_futexes: libc::c_long,
    flags: libc::c_long,
    timeout_ptr: *const KernelTimespec64,
    clockid: libc::clockid_t,
) -> libc::c_long {
    if !timeout_ptr.is_null() {
        if let Some(p) = current_params(false) {
            let t = &*timeout_ptr;
            if t.tv_sec >= 0 && t.tv_nsec >= 0 && t.tv_nsec < 1_000_000_000 {
                let target_ns = (t.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(t.tv_nsec as u64);
                let real_deadline = translate_abs_deadline_ns(clockid, target_ns, &p);
                let real_kts = KernelTimespec64 {
                    tv_sec: (real_deadline / 1_000_000_000) as i64,
                    tv_nsec: (real_deadline % 1_000_000_000) as i64,
                };
                return call_real_syscall(
                    SYS_FUTEX_WAITV,
                    waiters,
                    nr_futexes,
                    flags,
                    &real_kts as *const KernelTimespec64 as libc::c_long,
                    clockid as libc::c_long,
                    0,
                );
            }
        }
    }
    call_real_syscall(
        SYS_FUTEX_WAITV,
        waiters,
        nr_futexes,
        flags,
        timeout_ptr as libc::c_long,
        clockid as libc::c_long,
        0,
    )
}

/// `SYS_futex` timeout translation (`FUTEX_WAIT_BITSET` absolute deadlines & `FUTEX_WAIT` relative sleeps).
#[inline]
unsafe fn handle_futex(
    uaddr: libc::c_long,
    futex_op: libc::c_int,
    val: libc::c_long,
    timeout_ptr: *const libc::timespec,
    uaddr2: libc::c_long,
    val3: libc::c_long,
) -> libc::c_long {
    let cmd = futex_op & FUTEX_CMD_MASK;
    if !timeout_ptr.is_null() && (cmd == FUTEX_WAIT_BITSET || cmd == FUTEX_WAIT) {
        if let Some(p) = current_params(false) {
            let t = &*timeout_ptr;
            if t.tv_sec >= 0 && t.tv_nsec >= 0 && t.tv_nsec < 1_000_000_000 {
                let ts_ns = timespec_to_ns(t);
                if cmd == FUTEX_WAIT_BITSET {
                    let clk_id = if (futex_op & FUTEX_CLOCK_REALTIME) != 0 {
                        libc::CLOCK_REALTIME
                    } else {
                        libc::CLOCK_MONOTONIC
                    };
                    let real_ts = ns_to_timespec(translate_abs_deadline_ns(clk_id, ts_ns, &p));
                    return call_real_syscall(
                        libc::SYS_futex,
                        uaddr,
                        futex_op as libc::c_long,
                        val,
                        &real_ts as *const libc::timespec as libc::c_long,
                        uaddr2,
                        val3,
                    );
                } else if p.scale_sleep && ts_ns > 0 && ts_ns <= 250_000_000 {
                    let scaled_ts = ns_to_timespec(safe_scale_sleep_ns(ts_ns, p.speed));
                    return call_real_syscall(
                        libc::SYS_futex,
                        uaddr,
                        futex_op as libc::c_long,
                        val,
                        &scaled_ts as *const libc::timespec as libc::c_long,
                        uaddr2,
                        val3,
                    );
                }
            }
        }
    }
    call_real_syscall(
        libc::SYS_futex,
        uaddr,
        futex_op as libc::c_long,
        val,
        timeout_ptr as libc::c_long,
        uaddr2,
        val3,
    )
}

#[cfg(target_arch = "x86")]
#[inline]
unsafe fn handle_futex_time64(
    uaddr: libc::c_long,
    futex_op: libc::c_int,
    val: libc::c_long,
    timeout_ptr: *const Timespec64,
    uaddr2: libc::c_long,
    val3: libc::c_long,
) -> libc::c_long {
    let cmd = futex_op & FUTEX_CMD_MASK;
    if !timeout_ptr.is_null() && (cmd == FUTEX_WAIT_BITSET || cmd == FUTEX_WAIT) {
        if let Some(p) = current_params(false) {
            let t = &*timeout_ptr;
            if t.tv_sec >= 0 && t.tv_nsec >= 0 && t.tv_nsec < 1_000_000_000 {
                let ts_ns = timespec64_to_ns(t);
                if cmd == FUTEX_WAIT_BITSET {
                    let clk_id = if (futex_op & FUTEX_CLOCK_REALTIME) != 0 {
                        libc::CLOCK_REALTIME
                    } else {
                        libc::CLOCK_MONOTONIC
                    };
                    let real_ts = ns_to_timespec64(translate_abs_deadline_ns(clk_id, ts_ns, &p));
                    return call_real_syscall(
                        SYS_FUTEX_TIME64,
                        uaddr,
                        futex_op as libc::c_long,
                        val,
                        &real_ts as *const Timespec64 as libc::c_long,
                        uaddr2,
                        val3,
                    );
                } else if p.scale_sleep && ts_ns > 0 && ts_ns <= 250_000_000 {
                    let scaled_ts = ns_to_timespec64(safe_scale_sleep_ns(ts_ns, p.speed));
                    return call_real_syscall(
                        SYS_FUTEX_TIME64,
                        uaddr,
                        futex_op as libc::c_long,
                        val,
                        &scaled_ts as *const Timespec64 as libc::c_long,
                        uaddr2,
                        val3,
                    );
                }
            }
        }
    }
    call_real_syscall(
        SYS_FUTEX_TIME64,
        uaddr,
        futex_op as libc::c_long,
        val,
        timeout_ptr as libc::c_long,
        uaddr2,
        val3,
    )
}

/// Intercept libc `syscall(long number, ...)` for runtimes that invoke timer/sleep/NTSYNC/`fsync`
/// syscalls through C `syscall()` rather than higher-level glibc wrappers.
#[no_mangle]
pub unsafe extern "C" fn syscall(
    num: libc::c_long,
    a1: libc::c_long,
    a2: libc::c_long,
    a3: libc::c_long,
    a4: libc::c_long,
    a5: libc::c_long,
    a6: libc::c_long,
) -> libc::c_long {
    if num == libc::SYS_clock_gettime {
        return clock_gettime(a1 as libc::clockid_t, a2 as *mut libc::timespec) as libc::c_long;
    }
    if num == libc::SYS_gettimeofday {
        return gettimeofday(a1 as *mut libc::timeval, a2 as *mut c_void) as libc::c_long;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    if num == libc::SYS_time {
        return time(a1 as *mut libc::time_t) as libc::c_long;
    }
    if num == libc::SYS_nanosleep {
        return nanosleep(a1 as *const libc::timespec, a2 as *mut libc::timespec) as libc::c_long;
    }
    if num == libc::SYS_clock_nanosleep {
        let err = clock_nanosleep(
            a1 as libc::clockid_t,
            a2 as libc::c_int,
            a3 as *const libc::timespec,
            a4 as *mut libc::timespec,
        );
        if err != 0 {
            *libc::__errno_location() = err;
            return -1;
        }
        return 0;
    }
    if num == libc::SYS_ioctl {
        return ioctl(a1 as libc::c_int, a2 as libc::c_ulong, a3 as *mut c_void) as libc::c_long;
    }
    if num == SYS_FUTEX_WAITV {
        return handle_futex_waitv(
            a1,
            a2,
            a3,
            a4 as *const KernelTimespec64,
            a5 as libc::clockid_t,
        );
    }
    if num == libc::SYS_futex {
        return handle_futex(
            a1,
            a2 as libc::c_int,
            a3,
            a4 as *const libc::timespec,
            a5,
            a6,
        );
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    if num == libc::SYS_poll {
        return poll(
            a1 as *mut libc::pollfd,
            a2 as libc::nfds_t,
            a3 as libc::c_int,
        ) as libc::c_long;
    }
    if num == libc::SYS_ppoll && a5 as usize == KERNEL_SIGSET_BYTES {
        return ppoll(
            a1 as *mut libc::pollfd,
            a2 as libc::nfds_t,
            a3 as *const libc::timespec,
            a4 as *const libc::sigset_t,
        ) as libc::c_long;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    if num == libc::SYS_epoll_wait {
        return epoll_wait(
            a1 as libc::c_int,
            a2 as *mut libc::epoll_event,
            a3 as libc::c_int,
            a4 as libc::c_int,
        ) as libc::c_long;
    }
    if num == libc::SYS_epoll_pwait {
        return epoll_pwait(
            a1 as libc::c_int,
            a2 as *mut libc::epoll_event,
            a3 as libc::c_int,
            a4 as libc::c_int,
            a5 as *const libc::sigset_t,
        ) as libc::c_long;
    }

    #[cfg(target_arch = "x86")]
    {
        if num == SYS_CLOCK_GETTIME64 {
            return __clock_gettime64(a1 as libc::clockid_t, a2 as *mut Timespec64)
                as libc::c_long;
        }
        if num == SYS_CLOCK_NANOSLEEP_TIME64 {
            let err = __clock_nanosleep_time64(
                a1 as libc::clockid_t,
                a2 as libc::c_int,
                a3 as *const Timespec64,
                a4 as *mut Timespec64,
            );
            if err != 0 {
                *libc::__errno_location() = err;
                return -1;
            }
            return 0;
        }
        if num == SYS_PPOLL_TIME64 && a5 as usize == KERNEL_SIGSET_BYTES {
            return __ppoll64(
                a1 as *mut libc::pollfd,
                a2 as libc::nfds_t,
                a3 as *const Timespec64,
                a4 as *const libc::sigset_t,
            ) as libc::c_long;
        }
        if num == SYS_FUTEX_TIME64 {
            return handle_futex_time64(
                a1,
                a2 as libc::c_int,
                a3,
                a4 as *const Timespec64,
                a5,
                a6,
            );
        }
    }

    call_real_syscall(num, a1, a2, a3, a4, a5, a6)
}

#[cfg(test)]
mod tests {
    use super::is_thread_name_excluded;

    #[test]
    fn excludes_audio_and_driver_thread_names() {
        for name in [
            "AudioThread",
            "FAudioDevice",
            "AudioMixerRende",
            "wine_pulse_main",
            "winepipewire",
            "FMOD mixer",
            "SoundEngine",
            "DirectSound",
            "AK::EventMgr",
            "spa-data-loop",
            "alsa-sink",
            "wine_winmm",
            "bink_audio",
            "mmcss",
            "RTHeartbeat",
            "dxvk-submit",
        ] {
            assert!(is_thread_name_excluded(name), "expected {name} to be excluded");
        }

        for name in ["GameThread", "RenderThread", "RHIThread", "TaskGraphNP 0", "Postal4-Win64-S"]
        {
            assert!(
                !is_thread_name_excluded(name),
                "expected {name} NOT to be excluded"
            );
        }
    }
}
