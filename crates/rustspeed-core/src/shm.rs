use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

use crate::math::{AttachedProcessSlot, SharedSpeedState, TimeSnapshot};

/// Maximum real-time silence before a foreign-PID-namespace game slot is considered exited.
pub const SLOT_HEARTBEAT_TIMEOUT_NS: u64 = 5_000_000_000;
/// Maximum real-time silence before an active hotkey controller (`rustspeed-gui`) is considered gone.
pub const CONTROLLER_HEARTBEAT_TIMEOUT_NS: u64 = 2_500_000_000;

/// Default shared memory path in `/dev/shm` (shared into Steam Pressure Vessel
/// containers by default and accessible from Wine via `Z:\dev\shm\...`), with
/// graceful fallback to `$XDG_RUNTIME_DIR` or `/tmp` in restricted sandboxes.
pub fn default_shm_path() -> PathBuf {
    if let Ok(custom) = std::env::var("RUSTSPEED_SHM_PATH") {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    let uid = unsafe { libc::geteuid() };
    let filename = format!("rustspeed_{uid}.shm");
    if Path::new("/dev/shm").is_dir() {
        return PathBuf::from("/dev/shm").join(filename);
    }
    if let Ok(xdg_rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg_rt.is_empty() && Path::new(&xdg_rt).is_dir() {
            return PathBuf::from(xdg_rt).join(filename);
        }
    }
    PathBuf::from("/tmp").join(filename)
}

/// One-shot armed sentinel file path used by `rustspeed-launch --armed-only` and `rustspeed-gui`.
/// Prefers `$XDG_RUNTIME_DIR/rustspeed.armed`, falling back to `/tmp/rustspeed_<uid>.armed`.
pub fn armed_sentinel_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = runtime_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("rustspeed.armed");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/rustspeed_{uid}.armed"))
}

/// Returns `true` if the one-shot armed sentinel file currently exists.
pub fn is_armed() -> bool {
    armed_sentinel_path().exists()
}

/// Create the one-shot armed sentinel file and return its path.
pub fn arm_next_launch() -> io::Result<PathBuf> {
    let path = armed_sentinel_path();
    arm_at(&path)?;
    Ok(path)
}

/// Remove the one-shot armed sentinel file (succeeds if already absent).
pub fn disarm() -> io::Result<()> {
    disarm_at(&armed_sentinel_path())
}

fn arm_at(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, b"1")
}

fn disarm_at(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Low 32 bits of `/proc/self/ns/pid` inode (`0` if unavailable), cached per process.
pub fn self_pid_ns_ino() -> u32 {
    static NS_INO: OnceLock<u32> = OnceLock::new();
    *NS_INO.get_or_init(|| unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::stat(c"/proc/self/ns/pid".as_ptr(), &mut st) == 0 {
            st.st_ino as u32
        } else {
            0
        }
    })
}

/// Read the raw unhooked Linux clock via direct kernel `syscall` instruction (bypassing
/// any `LD_PRELOAD` hooks on `clock_gettime` or `libc::syscall`).
#[inline]
pub fn raw_clock_ns(clock_id: libc::clockid_t) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let ret: isize;
        unsafe {
            std::arch::asm!(
                "syscall",
                inlateout("rax") libc::SYS_clock_gettime as usize => ret,
                in("rdi") clock_id as usize,
                in("rsi") &mut ts as *mut libc::timespec as usize,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack, preserves_flags)
            );
        }
        if ret == 0 {
            return timespec_to_ns(&ts);
        }
    }
    #[cfg(target_arch = "x86")]
    {
        #[repr(C)]
        struct Ts64 {
            tv_sec: i64,
            tv_nsec: i64,
        }
        let mut ts64 = Ts64 {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let ret: i32;
        unsafe {
            std::arch::asm!(
                "xchg edx, ebx",
                "int 0x80",
                "xchg edx, ebx",
                inlateout("eax") 403i32 => ret,
                in("edx") clock_id,
                in("ecx") &mut ts64 as *mut Ts64 as usize,
                options(nostack, preserves_flags)
            );
        }
        if ret == 0 {
            return (ts64.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(((ts64.tv_nsec as i32).max(0)) as u64);
        }
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::syscall(
            libc::SYS_clock_gettime,
            clock_id,
            &mut ts as *mut libc::timespec,
        );
    }
    timespec_to_ns(&ts)
}

#[inline]
pub fn timespec_to_ns(ts: &libc::timespec) -> u64 {
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u64)
}

#[inline]
pub fn ns_to_timespec(ns: u64) -> libc::timespec {
    let secs = (ns / 1_000_000_000).min(libc::time_t::MAX as u64) as libc::time_t;
    libc::timespec {
        tv_sec: secs,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    }
}

/// Snapshot of one attached game process slot.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "controller", derive(serde::Serialize))]
pub struct ProcessSlotInfo {
    pub slot_index: usize,
    pub pid: u32,
    pub foreign_pid_ns: bool,
    pub name: String,
    pub unhooked: bool,
    pub clock_sources: u8,
    pub hook_calls: u64,
    pub effective_speed: f64,
    pub virtual_drift_ms: i64,
    pub bypassed_threads: u32,
}

/// Telemetry reported by all attached game processes.
#[derive(Debug, Clone)]
pub struct Telemetry {
    pub processes: Vec<ProcessSlotInfo>,
    pub target_filter: String,
    pub controller_pid: Option<u32>,
    pub snapshot: TimeSnapshot,
}

impl Telemetry {
    pub fn total_hook_calls(&self) -> u64 {
        self.processes.iter().map(|p| p.hook_calls).sum()
    }

    /// Select the primary active game executable (preferring hooked processes with actual
    /// timer activity over idle two-stage launcher stubs like `launcher.exe` or UE4 bootstrap `.exe`s).
    pub fn primary_process(&self) -> Option<&ProcessSlotInfo> {
        const LAUNCHER_STUBS: &[&str] = &[
            "launcher.exe",
            "gamelaunchhelper.exe",
            "start_protected_game.exe",
            "eaanticheat.gameservice.launcher.exe",
        ];

        let score = |p: &&ProcessSlotInfo| -> (u8, u8, u64) {
            let hooked_rank = u8::from(!p.unhooked);
            let name_lower = p.name.to_ascii_lowercase();
            let not_stub = if LAUNCHER_STUBS.contains(&name_lower.as_str()) {
                0
            } else if p.hook_calls >= 200 {
                2
            } else {
                1
            };
            (hooked_rank, not_stub, p.hook_calls)
        };

        self.processes.iter().max_by_key(score)
    }
}

/// Check whether a Linux PID in the current PID namespace is alive without heap allocation.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            return true;
        }
        *libc::__errno_location() == libc::EPERM
    }
}

/// Container-aware slot liveness check: uses instantaneous kernel `kill(pid, 0)` when the
/// hooked process shares our PID namespace, and falls back to monotonic heartbeat freshness
/// when the game runs inside a separate PID namespace (e.g. Flatpak Steam or `bwrap --unshare-pid`).
pub fn slot_is_alive(slot: &AttachedProcessSlot, now_mono_ns: u64) -> bool {
    let pid = slot.pid.load(Ordering::Acquire);
    if pid == 0 {
        return false;
    }
    let slot_ns = slot.pid_ns_ino.load(Ordering::Relaxed);
    let my_ns = self_pid_ns_ino();
    if slot_ns != 0 && my_ns != 0 && slot_ns != my_ns {
        let hb = slot.last_heartbeat_ns.load(Ordering::Relaxed);
        return hb != 0 && now_mono_ns.saturating_sub(hb) <= SLOT_HEARTBEAT_TIMEOUT_NS;
    }
    pid_is_alive(pid)
}

/// Safe handle to the memory-mapped `SharedSpeedState`.
pub struct ShmHandle {
    ptr: *mut SharedSpeedState,
    len: usize,
    path: PathBuf,
}

unsafe impl Send for ShmHandle {}
unsafe impl Sync for ShmHandle {}

impl ShmHandle {
    pub fn open_or_create(path: Option<PathBuf>) -> io::Result<Self> {
        let path = path.unwrap_or_else(default_shm_path);
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let len = std::mem::size_of::<SharedSpeedState>();

        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        if (st.st_size as usize) < len && unsafe { libc::ftruncate(fd, len as libc::off_t) } < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        unsafe { libc::close(fd) };

        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        let ptr = mapped as *mut SharedSpeedState;
        let state = unsafe { &*ptr };
        if !state.is_valid() {
            let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
            let now_real = raw_clock_ns(libc::CLOCK_REALTIME);
            state.init(now_mono, now_real);
        }

        Ok(Self { ptr, len, path })
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    #[inline]
    pub fn state(&self) -> &SharedSpeedState {
        unsafe { &*self.ptr }
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut SharedSpeedState {
        self.ptr
    }

    #[inline]
    pub fn snapshot(&self) -> TimeSnapshot {
        self.state().read_snapshot()
    }

    pub fn set_speed(&self, speed: f64) {
        let s = self.snapshot();
        self.set_all(
            s.active,
            speed,
            s.scale_sleep,
            s.hook_realtime,
            s.smooth_ramp,
            s.smart_audio_bypass,
            s.trap_rdtsc,
        );
    }

    pub fn set_active(&self, active: bool) {
        let s = self.snapshot();
        self.set_all(
            active,
            s.speed,
            s.scale_sleep,
            s.hook_realtime,
            s.smooth_ramp,
            s.smart_audio_bypass,
            s.trap_rdtsc,
        );
    }

    pub fn toggle(&self) -> bool {
        let new_active = !self.snapshot().active;
        self.set_active(new_active);
        new_active
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_all(
        &self,
        active: bool,
        speed: f64,
        scale_sleep: bool,
        hook_realtime: bool,
        smooth_ramp: bool,
        smart_audio_bypass: bool,
        trap_rdtsc: bool,
    ) {
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        let now_real = raw_clock_ns(libc::CLOCK_REALTIME);
        let _ = self.state().update_timing(
            now_mono,
            now_real,
            active,
            speed,
            scale_sleep,
            hook_realtime,
            smooth_ramp,
            smart_audio_bypass,
            trap_rdtsc,
        );
    }

    pub fn set_target_filter(&self, filter: &str) {
        SharedSpeedState::write_cstr(&self.state().target_filter, filter.trim());
    }

    /// Advertise that `my_pid` is actively handling global `evdev` hotkeys.
    pub fn refresh_controller_heartbeat(&self, my_pid: u32) {
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        let state = self.state();
        state.controller_pid.store(my_pid, Ordering::Release);
        state
            .controller_heartbeat_ns
            .store(now_mono, Ordering::Release);
    }

    /// Clear `controller_pid` on shutdown if owned by `my_pid`.
    pub fn release_controller(&self, my_pid: u32) {
        let state = self.state();
        if state
            .controller_pid
            .compare_exchange(my_pid, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            state.controller_heartbeat_ns.store(0, Ordering::Release);
        }
    }

    /// Returns `Some(pid)` if a global-hotkey controller is currently alive.
    pub fn active_controller_pid(&self) -> Option<u32> {
        let state = self.state();
        let pid = state.controller_pid.load(Ordering::Acquire);
        if pid == 0 {
            return None;
        }
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        let hb = state.controller_heartbeat_ns.load(Ordering::Relaxed);
        if hb != 0 && now_mono.saturating_sub(hb) <= CONTROLLER_HEARTBEAT_TIMEOUT_NS {
            Some(pid)
        } else {
            None
        }
    }

    /// Returns `Some(other_pid)` if another process (e.g. `rustspeed-gui`) is already handling hotkeys.
    pub fn other_controller_active(&self, my_pid: u32) -> Option<u32> {
        self.active_controller_pid().filter(|&pid| pid != my_pid)
    }

    /// Claim an available (or dead-PID) slot for a newly hooked process.
    /// Reserves the slot with `u32::MAX` while writing metadata so concurrent readers
    /// never observe `pid != 0` with an empty or half-written `name`.
    pub fn register_process(&self, pid: u32, proc_name: &str) -> Option<usize> {
        let state = self.state();
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        let my_ns = self_pid_ns_ino();

        for (idx, slot) in state.slots.iter().enumerate() {
            let existing = slot.pid.load(Ordering::Acquire);
            if existing != u32::MAX
                && (existing == 0 || existing == pid || !slot_is_alive(slot, now_mono))
                && slot
                    .pid
                    .compare_exchange(existing, u32::MAX, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                slot.unhooked.store(false, Ordering::Relaxed);
                slot.clock_sources.store(0, Ordering::Relaxed);
                slot.preload_active.store(true, Ordering::Relaxed);
                slot.hook_calls.store(0, Ordering::Relaxed);
                slot.effective_speed_bits
                    .store(1.0_f64.to_bits(), Ordering::Relaxed);
                slot.virtual_drift_ms.store(0, Ordering::Relaxed);
                slot.bypassed_threads.store(0, Ordering::Relaxed);
                slot.pid_ns_ino.store(my_ns, Ordering::Relaxed);
                slot.last_heartbeat_ns.store(now_mono, Ordering::Relaxed);
                SharedSpeedState::write_cstr(&slot.name, proc_name);
                slot.pid.store(pid, Ordering::Release);
                return Some(idx);
            }
        }
        None
    }

    pub fn set_slot_unhooked(&self, slot_index: usize, unhooked: bool) {
        if let Some(slot) = self.state().slots.get(slot_index) {
            slot.unhooked.store(unhooked, Ordering::Release);
        }
    }

    pub fn unhook_all(&self) -> usize {
        let mut count = 0;
        for slot in &self.state().slots {
            let pid = slot.pid.load(Ordering::Acquire);
            if pid != 0 && pid != u32::MAX {
                slot.unhooked.store(true, Ordering::Release);
                count += 1;
            }
        }
        self.set_active(false);
        count
    }

    pub fn rehook_all(&self) -> usize {
        let mut count = 0;
        for slot in &self.state().slots {
            let pid = slot.pid.load(Ordering::Acquire);
            if pid != 0 && pid != u32::MAX {
                slot.unhooked.store(false, Ordering::Release);
                count += 1;
            }
        }
        count
    }

    pub fn prune_dead_slots(&self) {
        let state = self.state();
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        for slot in &state.slots {
            let pid = slot.pid.load(Ordering::Acquire);
            if pid != 0
                && pid != u32::MAX
                && !slot_is_alive(slot, now_mono)
                && slot
                    .pid
                    .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                slot.unhooked.store(false, Ordering::Release);
                slot.clock_sources.store(0, Ordering::Relaxed);
                slot.preload_active.store(false, Ordering::Relaxed);
                slot.hook_calls.store(0, Ordering::Relaxed);
                slot.effective_speed_bits
                    .store(1.0_f64.to_bits(), Ordering::Relaxed);
                slot.virtual_drift_ms.store(0, Ordering::Relaxed);
                slot.bypassed_threads.store(0, Ordering::Relaxed);
                slot.pid_ns_ino.store(0, Ordering::Relaxed);
                slot.last_heartbeat_ns.store(0, Ordering::Relaxed);
                SharedSpeedState::write_cstr(&slot.name, "");
            }
        }
    }

    pub fn telemetry(&self) -> Telemetry {
        self.prune_dead_slots();
        let state = self.state();
        let my_ns = self_pid_ns_ino();
        let mut processes = Vec::new();
        for (idx, slot) in state.slots.iter().enumerate() {
            let pid = slot.pid.load(Ordering::Acquire);
            if pid != 0 && pid != u32::MAX {
                let slot_ns = slot.pid_ns_ino.load(Ordering::Relaxed);
                processes.push(ProcessSlotInfo {
                    slot_index: idx,
                    pid,
                    foreign_pid_ns: slot_ns != 0 && my_ns != 0 && slot_ns != my_ns,
                    name: SharedSpeedState::read_cstr(&slot.name),
                    unhooked: slot.unhooked.load(Ordering::Acquire),
                    clock_sources: slot.clock_sources.load(Ordering::Relaxed),
                    hook_calls: slot.hook_calls.load(Ordering::Relaxed),
                    effective_speed: f64::from_bits(
                        slot.effective_speed_bits.load(Ordering::Relaxed),
                    ),
                    virtual_drift_ms: slot.virtual_drift_ms.load(Ordering::Relaxed),
                    bypassed_threads: slot.bypassed_threads.load(Ordering::Relaxed),
                });
            }
        }
        Telemetry {
            processes,
            target_filter: SharedSpeedState::read_cstr(&state.target_filter),
            controller_pid: self.active_controller_pid(),
            snapshot: state.read_snapshot(),
        }
    }
}

impl Drop for ShmHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_registration_when_all_process_slots_are_full() {
        let path = PathBuf::from(format!(
            "/dev/shm/rustspeed_slots_test_{}.shm",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let handle = ShmHandle::open_or_create(Some(path.clone())).expect("open shm");

        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        let foreign_ns = self_pid_ns_ino().wrapping_add(42).max(1);
        for (idx, slot) in handle.state().slots.iter().enumerate() {
            slot.pid.store(100_001 + idx as u32, Ordering::Relaxed);
            slot.pid_ns_ino.store(foreign_ns, Ordering::Relaxed);
            slot.last_heartbeat_ns.store(now_mono, Ordering::Relaxed);
            SharedSpeedState::write_cstr(&slot.name, &format!("game_{idx}.exe"));
        }
        assert!(
            handle.register_process(200_001, "overflow.exe").is_none(),
            "overflow registration must fail closed"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn shm_roundtrip_multi_slot_and_foreign_pid_ns_resilience() {
        let path = PathBuf::from(format!(
            "/dev/shm/rustspeed_test_{}.shm",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let handle = ShmHandle::open_or_create(Some(path.clone())).expect("open shm");
        handle.set_all(true, 3.5, true, false, true, true, true);
        handle.set_target_filter("w40k.exe");

        let my_pid = std::process::id();
        let slot_idx = handle
            .register_process(my_pid, "w40k.exe")
            .expect("claim slot");

        let reader = ShmHandle::open_or_create(Some(path.clone())).expect("open reader");
        let tel = reader.telemetry();
        assert!(tel.snapshot.active);
        assert!(tel.snapshot.trap_rdtsc);
        assert!((tel.snapshot.speed - 3.5).abs() < 1e-9);
        assert_eq!(tel.processes.len(), 1);
        assert_eq!(tel.processes[0].pid, my_pid);
        assert!(!tel.processes[0].unhooked);

        handle.set_slot_unhooked(slot_idx, true);
        assert!(reader.telemetry().processes[0].unhooked);

        handle.set_slot_unhooked(slot_idx, false);
        assert!(!reader.telemetry().processes[0].unhooked);

        // Simulate a containerized game inside a foreign PID namespace whose internal PID
        // (`999_999`) does NOT exist in host `/proc`: must stay alive while heartbeat is fresh!
        let fake_container_slot = &handle.state().slots[1];
        let now_mono = raw_clock_ns(libc::CLOCK_MONOTONIC);
        fake_container_slot
            .pid_ns_ino
            .store(self_pid_ns_ino().wrapping_add(42).max(1), Ordering::Relaxed);
        fake_container_slot
            .last_heartbeat_ns
            .store(now_mono, Ordering::Relaxed);
        fake_container_slot.pid.store(999_999, Ordering::Release);

        let tel2 = reader.telemetry();
        assert_eq!(
            tel2.processes.len(),
            2,
            "foreign PID-namespace slot with fresh heartbeat must NOT be pruned"
        );
        assert!(tel2.processes[1].foreign_pid_ns);

        // Expire the foreign slot's heartbeat -> must now be pruned cleanly!
        fake_container_slot.last_heartbeat_ns.store(
            now_mono.saturating_sub(SLOT_HEARTBEAT_TIMEOUT_NS + 1_000_000),
            Ordering::Relaxed,
        );
        assert_eq!(reader.telemetry().processes.len(), 1);

        // Controller ownership heartbeat roundtrip
        handle.refresh_controller_heartbeat(my_pid);
        assert_eq!(reader.active_controller_pid(), Some(my_pid));
        assert_eq!(reader.other_controller_active(my_pid + 1), Some(my_pid));
        assert_eq!(reader.other_controller_active(my_pid), None);
        handle.release_controller(my_pid);
        assert_eq!(reader.active_controller_pid(), None);

        drop(reader);
        drop(handle);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn armed_sentinel_lifecycle_and_idempotent_disarm() {
        let dir = std::env::temp_dir().join(format!(
            "rustspeed_arm_test_{}_{}",
            std::process::id(),
            raw_clock_ns(libc::CLOCK_MONOTONIC)
        ));
        let sentinel = dir.join("rustspeed.armed");

        assert!(!sentinel.exists());
        // Disarming when already absent must succeed idempotently
        disarm_at(&sentinel).unwrap();
        assert!(!sentinel.exists());

        // Arm creates parent dir and sentinel file
        arm_at(&sentinel).unwrap();
        assert!(sentinel.exists());

        // Disarm removes sentinel file
        disarm_at(&sentinel).unwrap();
        assert!(!sentinel.exists());

        // Second disarm is still Ok(())
        disarm_at(&sentinel).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
