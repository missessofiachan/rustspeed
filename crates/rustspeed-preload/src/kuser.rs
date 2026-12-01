//! In-process Wine/Proton `KUSER_SHARED_DATA` (`0x7ffe0000`) virtualization.
//!
//! In Wine and Proton (both 32-bit `i386` and 64-bit `x86_64`), `GetTickCount()`,
//! `GetTickCount64()`, and `winmm!timeGetTime()` read `0x7ffe0320` (`TickCountQuad`)
//! and `0x7ffe0008` (`InterruptTime`) directly from the read-only shared page at
//! `0x7ffe0000` updated by `wineserver` — without calling `clock_gettime`.
//!
//! When a hooked Wine game process maps `0x7ffe0000` (`7ffe0000-7ffe1000 r--s`),
//! we create a process-private `memfd` pre-populated with `0x7ffe0000`'s exact static
//! fields, atomically `MAP_FIXED` it read-only (`PROT_READ`) over `0x7ffe0000`, and
//! keep a separate writable view to update `InterruptTime`, `TickCount`, and
//! `SystemTime` using our scaled virtual clocks.

use std::ffi::c_void;
use std::fs;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering,
};
use std::thread;

const KUSER_ADDR: usize = 0x7ffe_0000;
const KUSER_SIZE: usize = 4096;
const WINE_TICK_MULTIPLIER: u32 = 0x0100_0000;
const WINDOWS_TICK_MULTIPLIER: u32 = 0x0fa0_0000;
const WIN32_FILETIME_EPOCH_100NS: u64 = 116_444_736_000_000_000;
/// `KUSER_SHARED_DATA.QpcBypassEnabled` byte offset (identical on x86 and x86_64 Windows/Wine).
/// Non-zero tells `ntdll!RtlQueryPerformanceCounter` to read raw `rdtsc` directly in user space,
/// bypassing `NtQueryPerformanceCounter` -> `clock_gettime`.
const KUSER_QPC_BYPASS_OFFSET: usize = 0x3c6;

const STATE_UNCHECKED: u8 = 0;
const STATE_PROBING: u8 = 1;
const STATE_READY: u8 = 2;
const STATE_ABSENT: u8 = 3;

static KUSER_STATE: AtomicU8 = AtomicU8::new(STATE_UNCHECKED);
static PROBE_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static LAST_PROBE_REAL_NS: AtomicU64 = AtomicU64::new(0);
static KUSER_RW_PTR: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
static LAST_UPDATE_NS: AtomicU64 = AtomicU64::new(0);
static STOP_TICKER: AtomicBool = AtomicBool::new(false);
static PROBE_THREAD_STARTED: AtomicBool = AtomicBool::new(false);

/// Write a 64-bit timestamp into a Windows `KSYSTEM_TIME` struct at `base + offset`
/// using the lock-free `High2Time -> LowPart -> High1Time` protocol expected by
/// `GetTickCount64` and `RtlQueryTimeZoneInformation`.
#[inline]
unsafe fn write_ksystem_time(base: *mut u8, offset: usize, val: u64) {
    let lo = (val & 0xFFFF_FFFF) as u32;
    let hi = (val >> 32) as i32;

    let low_part = &*(base.add(offset) as *const AtomicU32);
    let high1 = &*(base.add(offset + 4) as *const AtomicI32);
    let high2 = &*(base.add(offset + 8) as *const AtomicI32);

    high2.store(hi, Ordering::Release);
    low_part.store(lo, Ordering::Release);
    high1.store(hi, Ordering::Release);
}

#[inline]
unsafe fn write_all_kuser_clocks(rw_base: *mut u8, virt_mono_ns: u64, virt_real_ns: u64) {
    let interrupt_100ns = virt_mono_ns / 100;
    let tick_ms = virt_mono_ns / 1_000_000;
    let sys_100ns = (virt_real_ns / 100).saturating_add(WIN32_FILETIME_EPOCH_100NS);

    // +0x008: InterruptTime (100ns units)
    write_ksystem_time(rw_base, 0x008, interrupt_100ns);
    // +0x320: TickCountQuad / TickCount (1ms units)
    write_ksystem_time(rw_base, 0x320, tick_ms);
    // +0x000: TickCountLowDeprecated
    let tick_low_dep = &*(rw_base as *const AtomicU32);
    tick_low_dep.store(tick_ms as u32, Ordering::Release);
    // +0x014: SystemTime (100ns FILETIME since 1601)
    write_ksystem_time(rw_base, 0x014, sys_100ns);
}

fn has_wine_kuser_mapping() -> bool {
    let Ok(maps) = fs::read_to_string("/proc/self/maps") else {
        return false;
    };
    maps.lines().any(|line| {
        line.starts_with("7ffe0000-")
            && (line.contains(" r--s ")
                || line.contains(" r--p ")
                || line.contains(" rw-s ")
                || line.contains(" rw-p "))
    })
}

unsafe fn try_setup_kuser_shadow() -> bool {
    if !has_wine_kuser_mapping() {
        return false;
    }

    let mult = ptr::read_volatile((KUSER_ADDR + 0x004) as *const u32);
    if mult != WINE_TICK_MULTIPLIER && mult != WINDOWS_TICK_MULTIPLIER {
        return false;
    }

    let mfd = crate::hooks::call_real_syscall(
        libc::SYS_memfd_create,
        c"rustspeed_kuser".as_ptr() as libc::c_long,
        libc::MFD_CLOEXEC as libc::c_long,
        0,
        0,
        0,
        0,
    ) as libc::c_int;
    if mfd < 0 {
        return false;
    }

    if libc::ftruncate(mfd, KUSER_SIZE as libc::off_t) != 0 {
        libc::close(mfd);
        return false;
    }

    let rw_map = libc::mmap(
        ptr::null_mut(),
        KUSER_SIZE,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED,
        mfd,
        0,
    );
    if rw_map == libc::MAP_FAILED {
        libc::close(mfd);
        return false;
    }

    // Populate the memfd BEFORE replacing 0x7ffe0000 so there is zero window where
    // another thread could observe unmapped or zeroed KUSER_SHARED_DATA.
    ptr::copy_nonoverlapping(KUSER_ADDR as *const u8, rw_map as *mut u8, KUSER_SIZE);

    // Clear Wine/Proton's user-mode RDTSC QPC bypass flag (`QpcBypassEnabled` at +0x3c6)
    // unless explicitly disabled via `RUSTSPEED_KEEP_QPC_BYPASS=1`. Without this, modern
    // Proton runs `QueryPerformanceCounter` via raw user-space `rdtsc`, causing UE4/UE5
    // games (e.g. Postal 4, Space Hulk: Deathwing) to ignore speed changes unless
    // `trap_rdtsc` is enabled.
    let qpc_bypass_ptr = (rw_map as *mut u8).add(KUSER_QPC_BYPASS_OFFSET);
    let prev_qpc_bypass = ptr::read_volatile(qpc_bypass_ptr);
    if prev_qpc_bypass != 0 && std::env::var_os("RUSTSPEED_KEEP_QPC_BYPASS").is_none() {
        ptr::write_volatile(qpc_bypass_ptr, 0);
    }

    let ro_map = libc::mmap(
        KUSER_ADDR as *mut c_void,
        KUSER_SIZE,
        libc::PROT_READ,
        libc::MAP_SHARED | libc::MAP_FIXED,
        mfd,
        0,
    );
    libc::close(mfd);

    if ro_map == libc::MAP_FAILED {
        libc::munmap(rw_map, KUSER_SIZE);
        return false;
    }

    KUSER_RW_PTR.store(rw_map as *mut u8, Ordering::Release);
    spawn_kuser_ticker();
    crate::debug_log(&format!(
        "virtualized Wine KUSER_SHARED_DATA at 0x7ffe0000 (QpcBypassEnabled was 0x{prev_qpc_bypass:02x})"
    ));
    true
}

fn spawn_kuser_ticker() {
    let _ = thread::Builder::new()
        .name("rustspeed-kuser".to_string())
        .spawn(|| {
            unsafe {
                libc::prctl(
                    libc::PR_SET_NAME,
                    c"rustspeed-kuser".as_ptr(),
                    0,
                    0,
                    0,
                );
            }

            let req = libc::timespec {
                tv_sec: 0,
                tv_nsec: 1_500_000, // 1.5 ms (~666 Hz, matching 1ms TickCount resolution)
            };

            while !STOP_TICKER.load(Ordering::Acquire) {
                let rw = KUSER_RW_PTR.load(Ordering::Acquire);
                if !rw.is_null() {
                    let (virt_mono, virt_real) = crate::hooks::sample_virtual_clocks_for_kuser();
                    if virt_mono != 0 && virt_real != 0 {
                        LAST_UPDATE_NS.store(virt_mono, Ordering::Relaxed);
                        unsafe {
                            write_all_kuser_clocks(rw, virt_mono, virt_real);
                        }
                    }
                }
                unsafe {
                    crate::hooks::raw_nanosleep_unhooked(&req);
                }
            }
        });
}

/// Lazily attach to `0x7ffe0000` (if running under Wine/Proton) and refresh `KUSER_SHARED_DATA`
/// inline during monotonic clock queries. `sample_virt_real_ns` is only invoked when an update
/// actually occurs, avoiding any `CLOCK_REALTIME` syscall on the steady-state fast path.
#[inline]
pub fn maybe_sync_kuser<F>(real_mono_ns: u64, virt_mono_ns: u64, sample_virt_real_ns: F)
where
    F: FnOnce() -> u64,
{
    match KUSER_STATE.load(Ordering::Acquire) {
        STATE_ABSENT | STATE_PROBING => (),
        STATE_READY => {
            let rw = KUSER_RW_PTR.load(Ordering::Relaxed);
            if !rw.is_null() {
                let prev = LAST_UPDATE_NS.load(Ordering::Relaxed);
                // Throttle inline writes to ~100 µs virtual delta to keep clock_gettime wait-free fast
                if virt_mono_ns.saturating_sub(prev) >= 100_000 {
                    LAST_UPDATE_NS.store(virt_mono_ns, Ordering::Relaxed);
                    let virt_real_ns = sample_virt_real_ns();
                    unsafe {
                        write_all_kuser_clocks(rw, virt_mono_ns, virt_real_ns);
                    }
                }
            }
        }
        STATE_UNCHECKED => {
            // Rate-limit `/proc/self/maps` probes to once every 2 ms of real time (for up to ~10 s
            // of Wine/Proton startup) so we catch `0x7ffe0000` right after `ntdll` maps it.
            let last_probe = LAST_PROBE_REAL_NS.load(Ordering::Relaxed);
            if last_probe != 0 && real_mono_ns.saturating_sub(last_probe) < 2_000_000 {
                return;
            }
            if KUSER_STATE
                .compare_exchange(
                    STATE_UNCHECKED,
                    STATE_PROBING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
            LAST_PROBE_REAL_NS.store(real_mono_ns, Ordering::Relaxed);

            if std::env::var_os("RUSTSPEED_NO_KUSER").is_some() {
                KUSER_STATE.store(STATE_ABSENT, Ordering::Release);
                return;
            }

            let ok = unsafe { try_setup_kuser_shadow() };
            if ok {
                let rw = KUSER_RW_PTR.load(Ordering::Relaxed);
                if !rw.is_null() {
                    LAST_UPDATE_NS.store(virt_mono_ns, Ordering::Relaxed);
                    let virt_real_ns = sample_virt_real_ns();
                    unsafe {
                        write_all_kuser_clocks(rw, virt_mono_ns, virt_real_ns);
                    }
                }
                KUSER_STATE.store(STATE_READY, Ordering::Release);
            } else {
                let tries = PROBE_ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1;
                if tries >= 5000 {
                    KUSER_STATE.store(STATE_ABSENT, Ordering::Release);
                } else {
                    KUSER_STATE.store(STATE_UNCHECKED, Ordering::Release);
                }
            }
        }
        _ => {}
    }
}

/// Eagerly probe for Wine/Proton's `KUSER_SHARED_DATA` (`0x7ffe0000`) in a lightweight
/// self-terminating background thread. This breaks the catch-22 on custom Proton/Wine builds
/// where `QpcBypassEnabled` causes all QPC/TickCount queries to stay in user space without
/// ever invoking glibc `clock_gettime`.
pub fn start_probing() {
    if std::env::var_os("RUSTSPEED_NO_KUSER").is_some() {
        KUSER_STATE.store(STATE_ABSENT, Ordering::Release);
        return;
    }
    if KUSER_STATE.load(Ordering::Acquire) != STATE_UNCHECKED {
        return;
    }
    if PROBE_THREAD_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let _ = thread::Builder::new()
        .name("rustspeed-kuser-probe".to_string())
        .spawn(|| {
            unsafe {
                libc::prctl(
                    libc::PR_SET_NAME,
                    c"rustspeed-kuser-probe".as_ptr(),
                    0,
                    0,
                    0,
                );
            }

            let req = libc::timespec {
                tv_sec: 0,
                tv_nsec: 25_000_000, // 25 ms
            };

            for _ in 0..600 {
                if STOP_TICKER.load(Ordering::Acquire) {
                    return;
                }
                let state = KUSER_STATE.load(Ordering::Acquire);
                if state == STATE_READY || state == STATE_ABSENT {
                    return;
                }
                if state == STATE_UNCHECKED
                    && KUSER_STATE
                        .compare_exchange(
                            STATE_UNCHECKED,
                            STATE_PROBING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                {
                    let ok = unsafe { try_setup_kuser_shadow() };
                    if ok {
                        let rw = KUSER_RW_PTR.load(Ordering::Relaxed);
                        if !rw.is_null() {
                            let (virt_mono, virt_real) =
                                crate::hooks::sample_virtual_clocks_for_kuser();
                            if virt_mono != 0 && virt_real != 0 {
                                LAST_UPDATE_NS.store(virt_mono, Ordering::Relaxed);
                                unsafe {
                                    write_all_kuser_clocks(rw, virt_mono, virt_real);
                                }
                            }
                        }
                        KUSER_STATE.store(STATE_READY, Ordering::Release);
                        return;
                    }
                    KUSER_STATE.store(STATE_UNCHECKED, Ordering::Release);
                }
                unsafe {
                    crate::hooks::raw_nanosleep_unhooked(&req);
                }
            }
        });
}

pub fn reset_on_fork() {
    KUSER_STATE.store(STATE_ABSENT, Ordering::Release);
    KUSER_RW_PTR.store(ptr::null_mut(), Ordering::Release);
    PROBE_THREAD_STARTED.store(false, Ordering::Release);
}

pub fn shutdown() {
    STOP_TICKER.store(true, Ordering::Release);
}
