use std::hint::spin_loop;
use std::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};

/// Magic bytes: "RUSTSPED"
pub const SHM_MAGIC: u64 = 0x5255_5354_5350_4544;
/// Bumped to v4 for container-safe PID-namespace + heartbeat slot liveness & active controller tracking.
pub const SHM_VERSION: u32 = 4;
pub const MIN_SPEED: f64 = 0.05;
pub const MAX_SPEED: f64 = 50.0;
pub const MAX_PROCESS_SLOTS: usize = 8;
/// Smooth speed-ramp time constant (120 ms).
pub const RAMP_TAU_SECS: f64 = 0.120;

/// Snapshot of timing parameters read consistently via SeqLock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeSnapshot {
    pub active: bool,
    pub speed: f64,
    pub anchor_mono_ns: u64,
    pub virtual_mono_ns: u64,
    pub anchor_real_ns: u64,
    pub virtual_real_ns: u64,
    pub scale_sleep: bool,
    pub hook_realtime: bool,
    pub smooth_ramp: bool,
    pub smart_audio_bypass: bool,
    pub trap_rdtsc: bool,
}

impl TimeSnapshot {
    /// Effective multiplier applied to time deltas (1.0 when inactive).
    #[inline]
    pub fn effective_speed(&self) -> f64 {
        if self.active {
            if self.speed.is_finite() {
                self.speed.clamp(MIN_SPEED, MAX_SPEED)
            } else {
                1.0
            }
        } else {
            1.0
        }
    }

    /// Compute piecewise-linear virtual monotonic timestamp in nanoseconds.
    #[inline]
    pub fn virtual_mono_ns(&self, real_mono_ns: u64) -> u64 {
        scale_timestamp(
            real_mono_ns,
            self.anchor_mono_ns,
            self.virtual_mono_ns,
            self.effective_speed(),
        )
    }

    /// Compute piecewise-linear virtual realtime timestamp in nanoseconds.
    #[inline]
    pub fn virtual_real_ns(&self, real_wall_ns: u64) -> u64 {
        if !self.hook_realtime {
            return real_wall_ns;
        }
        scale_timestamp(
            real_wall_ns,
            self.anchor_real_ns,
            self.virtual_real_ns,
            self.effective_speed(),
        )
    }

    /// Scale a sleep duration in nanoseconds.
    #[inline]
    pub fn scale_sleep_ns(&self, sleep_ns: u64) -> u64 {
        if !self.scale_sleep || !self.active {
            return sleep_ns;
        }
        let s = self.effective_speed();
        let scaled = (sleep_ns as f64) / s;
        if scaled < 0.0 {
            0
        } else if scaled > (u64::MAX as f64) {
            u64::MAX
        } else {
            scaled as u64
        }
    }
}

/// Piecewise-linear time scaling around an anchor point.
#[inline]
pub fn scale_timestamp(
    real_ns: u64,
    anchor_real_ns: u64,
    anchor_virtual_ns: u64,
    speed: f64,
) -> u64 {
    if real_ns >= anchor_real_ns {
        let delta = real_ns - anchor_real_ns;
        let scaled_delta = ((delta as f64) * speed) as u64;
        anchor_virtual_ns.saturating_add(scaled_delta)
    } else {
        let delta = anchor_real_ns - real_ns;
        let scaled_delta = ((delta as f64) * speed) as u64;
        anchor_virtual_ns.saturating_sub(scaled_delta)
    }
}

/// Analytically integrate an exponential speed transition over `dt_ns` nanoseconds:
/// `v(t) = target_speed - (target_speed - prev_speed) * exp(-t / tau_secs)`.
///
/// Sampling-rate invariant: subdividing `dt_ns` into arbitrary sub-steps yields the
/// exact same final speed and virtual elapsed time.
/// Returns `(next_speed, virtual_delta_ns_f64, still_ramping)`.
#[inline]
pub fn integrate_exponential_ramp(
    prev_speed: f64,
    target_speed: f64,
    dt_ns: u64,
    tau_secs: f64,
) -> (f64, f64, bool) {
    if (target_speed - prev_speed).abs() <= 1e-4 || tau_secs <= 1e-6 {
        return (target_speed, (dt_ns as f64) * target_speed, false);
    }
    if dt_ns == 0 {
        return (prev_speed, 0.0, true);
    }
    let dt_sec = (dt_ns as f64) * 1e-9;
    let tau_ns = tau_secs * 1e9;
    let alpha = -(-(dt_sec / tau_secs)).exp_m1();
    let diff = target_speed - prev_speed;
    let next_speed = prev_speed + diff * alpha;
    let scaled_ns = (target_speed * (dt_ns as f64) - diff * tau_ns * alpha).max(0.0);
    if (target_speed - next_speed).abs() <= 1e-4 {
        (target_speed, scaled_ns, false)
    } else {
        (next_speed, scaled_ns, true)
    }
}

/// Bitmask flags for `AttachedProcessSlot::clock_sources` telemetry.
pub const CLOCK_SRC_MONO: u8 = 1 << 0;
pub const CLOCK_SRC_MONO_RAW: u8 = 1 << 1;
pub const CLOCK_SRC_REALTIME: u8 = 1 << 2;
pub const CLOCK_SRC_KUSER: u8 = 1 << 3;
pub const CLOCK_SRC_RDTSC: u8 = 1 << 4;
pub const CLOCK_SRC_WAIT: u8 = 1 << 5;

/// Format a `clock_sources` bitmask as a compact human-readable list (e.g. `"mono,kuser,wait"`).
pub fn format_clock_sources(mask: u8) -> String {
    let mut parts = Vec::with_capacity(6);
    if (mask & CLOCK_SRC_MONO) != 0 {
        parts.push("mono");
    }
    if (mask & CLOCK_SRC_MONO_RAW) != 0 {
        parts.push("mono_raw");
    }
    if (mask & CLOCK_SRC_REALTIME) != 0 {
        parts.push("real");
    }
    if (mask & CLOCK_SRC_KUSER) != 0 {
        parts.push("kuser");
    }
    if (mask & CLOCK_SRC_RDTSC) != 0 {
        parts.push("rdtsc");
    }
    if (mask & CLOCK_SRC_WAIT) != 0 {
        parts.push("wait");
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(",")
    }
}

/// Per-process slot inside `SharedSpeedState` supporting up to 8 concurrent hooked games/helpers.
#[repr(C, align(64))]
pub struct AttachedProcessSlot {
    pub pid: AtomicU32,
    pub unhooked: AtomicBool,
    /// Bitmask of `CLOCK_SRC_*` timing APIs observed from this process.
    pub clock_sources: AtomicU8,
    /// `true` while `librustspeed_preload.so` owns timing hooks in this process (prevents
    /// `rustspeed_wine.dll` from double-scaling QPC/TickCount if both are loaded).
    pub preload_active: AtomicBool,
    pub _pad0: u8,
    pub hook_calls: AtomicU64,
    /// Live post-ramp speed currently applied by `ClockTracker` (`f64::to_bits`).
    pub effective_speed_bits: AtomicU64,
    /// Live `(virtual_mono_ns - real_mono_ns)` drift in milliseconds.
    pub virtual_drift_ms: AtomicI64,
    /// Number of audio / GPU driver threads automatically excluded in this process.
    pub bypassed_threads: AtomicU32,
    /// Low 32 bits of `/proc/self/ns/pid` inode (`0` if unknown) for container-safe liveness checks.
    pub pid_ns_ino: AtomicU32,
    /// Last real `CLOCK_MONOTONIC` timestamp (ns) observed from this process.
    pub last_heartbeat_ns: AtomicU64,
    pub name: [AtomicU8; 48],
}

/// Shared memory layout mapped by the Linux LD_PRELOAD hook,
/// the optional Windows PE Wine DLL, and the GUI/CLI controller.
///
/// Note on clock anchors: `anchor_*_ns` and `virtual_*_ns` provide a global reference clock
/// snapshot, while each hooked process also runs its own lock-free smooth-ramping `ClockTracker`
/// driven by `speed_bits`, `active`, and `smooth_ramp` to guarantee zero cross-process contention.
#[repr(C, align(64))]
pub struct SharedSpeedState {
    pub magic: AtomicU64,
    pub version: AtomicU32,
    /// PID of the active global-hotkey controller (`rustspeed-gui` or `rustspeed-cli daemon`), or `0`.
    pub controller_pid: AtomicU32,

    /// SeqLock counter: even = consistent, odd = writer in progress.
    pub seq: AtomicU64,

    /// Master enable/disable flag.
    pub active: AtomicBool,
    /// Scale nanosleep / clock_nanosleep / usleep / poll / timerfd / futex durations.
    pub scale_sleep: AtomicBool,
    /// Also scale CLOCK_REALTIME / gettimeofday / timespec_get.
    pub hook_realtime: AtomicBool,
    /// Smoothly ramp speed transitions over ~120ms to avoid physics/audio spikes.
    pub smooth_ramp: AtomicBool,
    /// Auto-detect audio/driver threads by thread name (`prctl`) and caller DSO (`dladdr`).
    pub smart_audio_bypass: AtomicBool,
    /// Opt-in hardware RDTSC/RDTSCP trapping via `prctl(PR_SET_TSC, PR_TSC_SIGSEGV)`.
    pub trap_rdtsc: AtomicBool,
    /// Writer spinlock serializing concurrent `update_timing` writers on `seq`.
    pub writer_lock: AtomicBool,
    pub _pad1: u8,

    /// Current speed multiplier stored as `f64::to_bits`.
    pub speed_bits: AtomicU64,

    /// Real CLOCK_MONOTONIC timestamp at last speed/active change (ns).
    pub anchor_mono_ns: AtomicU64,
    /// Virtual CLOCK_MONOTONIC timestamp at last speed/active change (ns).
    pub virtual_mono_ns: AtomicU64,

    /// Real CLOCK_REALTIME timestamp at last speed/active change (ns).
    pub anchor_real_ns: AtomicU64,
    /// Virtual CLOCK_REALTIME timestamp at last speed/active change (ns).
    pub virtual_real_ns: AtomicU64,

    /// Real CLOCK_MONOTONIC heartbeat (ns) of the active hotkey controller (`rustspeed-gui`).
    pub controller_heartbeat_ns: AtomicU64,

    /// Optional substring filter for target `.exe` (null-terminated UTF-8).
    pub target_filter: [AtomicU8; 64],

    /// Multi-process table for concurrent Proton `.exe` processes.
    pub slots: [AttachedProcessSlot; MAX_PROCESS_SLOTS],
}

// Compile-time cross-architecture ABI layout assertions (identical across 32-bit & 64-bit Linux/Windows).
const _: () = {
    assert!(std::mem::size_of::<AttachedProcessSlot>() == 128);
    assert!(std::mem::offset_of!(AttachedProcessSlot, last_heartbeat_ns) == 40);
    assert!(std::mem::offset_of!(AttachedProcessSlot, name) == 48);
    assert!(std::mem::offset_of!(SharedSpeedState, slots) == 192);
    assert!(std::mem::size_of::<SharedSpeedState>() == 192 + 128 * MAX_PROCESS_SLOTS);
};

impl SharedSpeedState {
    /// Initialize a freshly allocated shared memory region at the given real timestamps.
    pub fn init(&self, now_mono_ns: u64, now_real_ns: u64) {
        self.seq.store(1, Ordering::Release);
        fence(Ordering::Release);

        self.controller_pid.store(0, Ordering::Relaxed);
        self.controller_heartbeat_ns.store(0, Ordering::Relaxed);
        self.writer_lock.store(false, Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
        self.scale_sleep.store(false, Ordering::Relaxed);
        self.hook_realtime.store(false, Ordering::Relaxed);
        self.smooth_ramp.store(true, Ordering::Relaxed);
        self.smart_audio_bypass.store(true, Ordering::Relaxed);
        self.trap_rdtsc.store(false, Ordering::Relaxed);
        self.speed_bits.store(1.0_f64.to_bits(), Ordering::Relaxed);
        self.anchor_mono_ns.store(now_mono_ns, Ordering::Relaxed);
        self.virtual_mono_ns.store(now_mono_ns, Ordering::Relaxed);
        self.anchor_real_ns.store(now_real_ns, Ordering::Relaxed);
        self.virtual_real_ns.store(now_real_ns, Ordering::Relaxed);
        Self::write_cstr(&self.target_filter, "");

        for slot in &self.slots {
            slot.pid.store(0, Ordering::Relaxed);
            slot.unhooked.store(false, Ordering::Relaxed);
            slot.clock_sources.store(0, Ordering::Relaxed);
            slot.preload_active.store(false, Ordering::Relaxed);
            slot.hook_calls.store(0, Ordering::Relaxed);
            slot.effective_speed_bits
                .store(1.0_f64.to_bits(), Ordering::Relaxed);
            slot.virtual_drift_ms.store(0, Ordering::Relaxed);
            slot.bypassed_threads.store(0, Ordering::Relaxed);
            slot.pid_ns_ino.store(0, Ordering::Relaxed);
            slot.last_heartbeat_ns.store(0, Ordering::Relaxed);
            Self::write_cstr(&slot.name, "");
        }

        fence(Ordering::Release);
        self.seq.store(2, Ordering::Release);
        self.version.store(SHM_VERSION, Ordering::Release);
        self.magic.store(SHM_MAGIC, Ordering::Release);
    }

    /// Returns true if the shared memory header has been initialized with matching magic & version.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.magic.load(Ordering::Acquire) == SHM_MAGIC
            && self.version.load(Ordering::Acquire) == SHM_VERSION
    }

    /// Wait-free SeqLock read of the current timing snapshot.
    #[inline]
    pub fn read_snapshot(&self) -> TimeSnapshot {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                spin_loop();
                continue;
            }

            let snap = TimeSnapshot {
                active: self.active.load(Ordering::Relaxed),
                speed: f64::from_bits(self.speed_bits.load(Ordering::Relaxed)),
                anchor_mono_ns: self.anchor_mono_ns.load(Ordering::Relaxed),
                virtual_mono_ns: self.virtual_mono_ns.load(Ordering::Relaxed),
                anchor_real_ns: self.anchor_real_ns.load(Ordering::Relaxed),
                virtual_real_ns: self.virtual_real_ns.load(Ordering::Relaxed),
                scale_sleep: self.scale_sleep.load(Ordering::Relaxed),
                hook_realtime: self.hook_realtime.load(Ordering::Relaxed),
                smooth_ramp: self.smooth_ramp.load(Ordering::Relaxed),
                smart_audio_bypass: self.smart_audio_bypass.load(Ordering::Relaxed),
                trap_rdtsc: self.trap_rdtsc.load(Ordering::Relaxed),
            };

            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                return snap;
            }
            spin_loop();
        }
    }

    /// Atomically update speed and/or active state while re-anchoring virtual clocks.
    #[allow(clippy::too_many_arguments)]
    pub fn update_timing(
        &self,
        now_mono_ns: u64,
        now_real_ns: u64,
        new_active: bool,
        new_speed: f64,
        new_scale_sleep: bool,
        new_hook_realtime: bool,
        new_smooth_ramp: bool,
        new_smart_audio_bypass: bool,
        new_trap_rdtsc: bool,
    ) -> bool {
        let clamped_speed = if new_speed.is_finite() {
            new_speed.clamp(MIN_SPEED, MAX_SPEED)
        } else {
            1.0
        };

        // Serialize concurrent controller writers with a bounded spin so a SIGKILLed writer
        // can never permanently wedge shared memory.
        let mut acquired = false;
        for _ in 0..100_000 {
            if self
                .writer_lock
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                acquired = true;
                break;
            }
            spin_loop();
        }
        if !acquired {
            return false;
        }

        let prev = self.read_snapshot();
        let cur_virt_mono = prev.virtual_mono_ns(now_mono_ns);
        let cur_virt_real = if prev.hook_realtime {
            scale_timestamp(
                now_real_ns,
                prev.anchor_real_ns,
                prev.virtual_real_ns,
                prev.effective_speed(),
            )
        } else {
            now_real_ns
        };

        let seq = self.seq.load(Ordering::Relaxed);
        let odd_seq = (seq & !1).wrapping_add(1);
        self.seq.store(odd_seq, Ordering::Release);
        fence(Ordering::Release);

        self.anchor_mono_ns.store(now_mono_ns, Ordering::Relaxed);
        self.virtual_mono_ns.store(cur_virt_mono, Ordering::Relaxed);
        self.anchor_real_ns.store(now_real_ns, Ordering::Relaxed);
        self.virtual_real_ns.store(cur_virt_real, Ordering::Relaxed);
        self.speed_bits
            .store(clamped_speed.to_bits(), Ordering::Relaxed);
        self.active.store(new_active, Ordering::Relaxed);
        self.scale_sleep.store(new_scale_sleep, Ordering::Relaxed);
        self.hook_realtime
            .store(new_hook_realtime, Ordering::Relaxed);
        self.smooth_ramp.store(new_smooth_ramp, Ordering::Relaxed);
        self.smart_audio_bypass
            .store(new_smart_audio_bypass, Ordering::Relaxed);
        self.trap_rdtsc.store(new_trap_rdtsc, Ordering::Relaxed);

        fence(Ordering::Release);
        self.seq.store(odd_seq.wrapping_add(1), Ordering::Release);
        self.writer_lock.store(false, Ordering::Release);
        true
    }

    /// Read a null-terminated UTF-8 atomic byte slice without data races.
    pub fn read_cstr(buf: &[AtomicU8]) -> String {
        let mut tmp = Vec::with_capacity(buf.len());
        for cell in buf {
            let b = cell.load(Ordering::Acquire);
            if b == 0 {
                break;
            }
            tmp.push(b);
        }
        String::from_utf8_lossy(&tmp).into_owned()
    }

    /// Write a string into a fixed-size null-terminated UTF-8 atomic buffer without aliasing UB.
    pub fn write_cstr(buf: &[AtomicU8], text: &str) {
        if buf.is_empty() {
            return;
        }
        let bytes = text.as_bytes();
        let copy_len = bytes.len().min(buf.len() - 1);
        // Terminate at `0` first so concurrent readers never observe a half-overwritten string
        buf[0].store(0, Ordering::Release);
        for (i, &b) in bytes[..copy_len].iter().enumerate().skip(1) {
            buf[i].store(b, Ordering::Relaxed);
        }
        for cell in &buf[copy_len..] {
            cell.store(0, Ordering::Relaxed);
        }
        if copy_len > 0 {
            buf[0].store(bytes[0], Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_state(t0: u64) -> SharedSpeedState {
        let state: SharedSpeedState = unsafe { std::mem::zeroed() };
        state.init(t0, t0);
        state
    }

    #[test]
    fn monotonic_across_speed_transitions() {
        let state = new_state(1_000_000_000);
        let mut t = 1_000_000_000u64;

        t += 1_000_000_000;
        let v1 = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v1, 2_000_000_000);

        state.update_timing(t, t, true, 5.0, true, false, true, true, false);
        let v_at_switch = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v_at_switch, v1, "no jump on activation");

        t += 1_000_000_000;
        let v2 = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v2, 7_000_000_000);

        state.update_timing(t, t, true, 0.25, true, false, true, true, false);
        let v_at_slowmo = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v_at_slowmo, v2, "no backward jump when slowing down");

        t += 4_000_000_000;
        let v3 = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v3, 8_000_000_000);

        state.update_timing(t, t, false, 0.25, true, false, true, true, false);
        let v_at_disable = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v_at_disable, v3, "no jump on disable");

        t += 2_000_000_000;
        let v4 = state.read_snapshot().virtual_mono_ns(t);
        assert_eq!(v4, 10_000_000_000);
    }

    #[test]
    fn sleep_scaling_behaviour() {
        let state = new_state(0);
        state.update_timing(0, 0, true, 2.0, true, false, true, true, false);
        let snap = state.read_snapshot();
        assert_eq!(snap.scale_sleep_ns(16_000_000), 8_000_000);

        state.update_timing(0, 0, true, 0.5, true, false, true, true, false);
        let snap = state.read_snapshot();
        assert_eq!(snap.scale_sleep_ns(16_000_000), 32_000_000);

        state.update_timing(0, 0, false, 4.0, true, false, true, true, false);
        let snap = state.read_snapshot();
        assert_eq!(snap.scale_sleep_ns(16_000_000), 16_000_000);
    }

    #[test]
    fn rejects_non_finite_speed_values() {
        let state = new_state(0);
        assert!(state.update_timing(0, 0, true, f64::NAN, true, false, true, true, false));
        let snap = state.read_snapshot();
        assert_eq!(snap.effective_speed(), 1.0);

        assert!(state.update_timing(0, 0, true, f64::INFINITY, true, false, true, true, false));
        let snap = state.read_snapshot();
        assert_eq!(snap.effective_speed(), 1.0);
    }

    #[test]
    fn analytical_exponential_ramp_is_exact_and_subdivision_invariant() {
        // 1. Multi-second pause during a 1.0x -> 5.0x ramp must NOT average (1+5)/2 across 5s!
        let (next_spd, virt_5s, ramping) =
            integrate_exponential_ramp(1.0, 5.0, 5_000_000_000, RAMP_TAU_SECS);
        assert!(!ramping);
        assert!((next_spd - 5.0).abs() < 1e-9);
        // Exact integral: 5.0 * 5.0s - (5.0 - 1.0) * 0.12s = 24.52s = 24_520_000_000 ns
        assert!((virt_5s - 24_520_000_000.0).abs() < 1.0);

        // 2. Subdivision invariance: 100 steps of 2ms == 1 step of 200ms
        let (_, single_200ms, _) = integrate_exponential_ramp(1.0, 4.0, 200_000_000, RAMP_TAU_SECS);
        let mut spd = 1.0;
        let mut sum_virt = 0.0;
        for _ in 0..100 {
            let (ns_spd, dv, _) = integrate_exponential_ramp(spd, 4.0, 2_000_000, RAMP_TAU_SECS);
            spd = ns_spd;
            sum_virt += dv;
        }
        assert!((sum_virt - single_200ms).abs() < 1e-3);

        // 3. Monotonic slowdown (5.0x -> 0.1x) never produces negative virtual deltas
        let mut s = 5.0;
        for dt in [100u64, 15_000, 4_000_000, 80_000_000, 500_000_000] {
            let (ns, dv, _) = integrate_exponential_ramp(s, 0.1, dt, RAMP_TAU_SECS);
            assert!(dv > 0.0);
            s = ns;
        }
    }
}
