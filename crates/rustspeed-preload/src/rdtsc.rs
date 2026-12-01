//! Opt-in hardware `RDTSC` / `RDTSCP` instruction trapping for x86_64 and x86 Linux.
//!
//! When enabled via `SharedSpeedState.trap_rdtsc`, installs a chained `SIGSEGV`
//! handler (`SA_ONSTACK` compatible with Wine/Proton `sigaltstack` SEH) and enables
//! `prctl(PR_SET_TSC, PR_TSC_SIGSEGV)` on non-excluded game threads. Any `rdtsc`
//! (`0F 31`) or `rdtscp` (`0F 01 F9`) instruction (including optional legacy/REX prefixes)
//! is emulated seamlessly anchored to hardware TSC at calibration time so toggling
//! `trap_rdtsc` mid-game never introduces discontinuities; all other `SIGSEGV` faults
//! are chained transparently to the previous handler (preserving Wine SEH & guard pages).

#![cfg(any(target_arch = "x86_64", target_arch = "x86"))]

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::hint::spin_loop;
use std::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU64, AtomicU8, Ordering};

use crate::hooks::{call_real_syscall, virtual_mono_ns_signal_safe};

type SigactionFn =
    unsafe extern "C" fn(libc::c_int, *const libc::sigaction, *mut libc::sigaction) -> libc::c_int;

const H_UNINIT: u8 = 0;
const H_INSTALLING: u8 = 1;
const H_READY: u8 = 2;

struct SyncSigaction(UnsafeCell<libc::sigaction>);
unsafe impl Sync for SyncSigaction {}

static REAL_SIGACTION: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static HANDLER_STATE: AtomicU8 = AtomicU8::new(H_UNINIT);
static TSC_GHZ_BITS: AtomicU64 = AtomicU64::new(0);
static BASE_HW_TSC: AtomicU64 = AtomicU64::new(0);
static BASE_VIRT_NS: AtomicU64 = AtomicU64::new(0);
static OLD_SA_LOCK: AtomicBool = AtomicBool::new(false);
static OLD_SA_SEQ: AtomicU64 = AtomicU64::new(0);
static OLD_SIGACTION: SyncSigaction = SyncSigaction(UnsafeCell::new(unsafe { std::mem::zeroed() }));

#[inline]
unsafe fn write_old_sigaction(new_sa: libc::sigaction) {
    while OLD_SA_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spin_loop();
    }
    let odd = (OLD_SA_SEQ.load(Ordering::Relaxed) & !1).wrapping_add(1);
    OLD_SA_SEQ.store(odd, Ordering::Release);
    fence(Ordering::Release);
    std::ptr::write_volatile(OLD_SIGACTION.0.get(), new_sa);
    fence(Ordering::Release);
    OLD_SA_SEQ.store(odd.wrapping_add(1), Ordering::Release);
    OLD_SA_LOCK.store(false, Ordering::Release);
}

#[inline]
unsafe fn read_old_sigaction_signal_safe() -> libc::sigaction {
    for _ in 0..4 {
        let s1 = OLD_SA_SEQ.load(Ordering::Acquire);
        if (s1 & 1) == 0 {
            let val = std::ptr::read_volatile(OLD_SIGACTION.0.get());
            fence(Ordering::Acquire);
            if OLD_SA_SEQ.load(Ordering::Relaxed) == s1 {
                return val;
            }
        }
        spin_loop();
    }
    std::ptr::read_volatile(OLD_SIGACTION.0.get())
}

#[inline]
unsafe fn call_real_sigaction(
    signum: libc::c_int,
    act: *const libc::sigaction,
    oldact: *mut libc::sigaction,
) -> libc::c_int {
    let mut ptr = REAL_SIGACTION.load(Ordering::Acquire);
    if ptr.is_null() {
        ptr = libc::dlsym(libc::RTLD_NEXT, c"sigaction".as_ptr());
        if !ptr.is_null() {
            REAL_SIGACTION.store(ptr, Ordering::Release);
        }
    }
    if ptr.is_null() {
        return -1;
    }
    let f: SigactionFn = std::mem::transmute(ptr);
    f(signum, act, oldact)
}

#[inline]
unsafe fn read_hw_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    std::arch::asm!(
        "rdtsc",
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack, preserves_flags)
    );
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
unsafe fn raw_monotonic_raw_ns() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        call_real_syscall(
            libc::SYS_clock_gettime,
            libc::CLOCK_MONOTONIC_RAW as libc::c_long,
            &mut ts as *mut libc::timespec as libc::c_long,
            0,
            0,
            0,
            0,
        );
        (ts.tv_sec.max(0) as u64) * 1_000_000_000 + (ts.tv_nsec.max(0) as u64)
    }
    #[cfg(target_arch = "x86")]
    {
        #[repr(C)]
        struct Ts64 {
            tv_sec: i64,
            tv_nsec: i64,
        }
        const SYS_CLOCK_GETTIME64: libc::c_long = 403;
        let mut ts = Ts64 {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if call_real_syscall(
            SYS_CLOCK_GETTIME64,
            libc::CLOCK_MONOTONIC_RAW as libc::c_long,
            &mut ts as *mut Ts64 as libc::c_long,
            0,
            0,
            0,
            0,
        ) == 0
        {
            (ts.tv_sec.max(0) as u64) * 1_000_000_000 + ((ts.tv_nsec as i32).max(0) as u64)
        } else {
            let mut ts32 = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            call_real_syscall(
                libc::SYS_clock_gettime,
                libc::CLOCK_MONOTONIC_RAW as libc::c_long,
                &mut ts32 as *mut libc::timespec as libc::c_long,
                0,
                0,
                0,
                0,
            );
            (ts32.tv_sec.max(0) as u64) * 1_000_000_000 + (ts32.tv_nsec.max(0) as u64)
        }
    }
}

/// Query exact TSC frequency in GHz from CPUID leaf `0x15` (Time Stamp Counter / Core Crystal
/// Clock) when supported by the CPU (`eax != 0 && ebx != 0 && ecx != 0`).
#[inline]
fn cpuid_tsc_ghz() -> Option<f64> {
    #[cfg(target_arch = "x86_64")]
    let (max_leaf, ratio_denom, ratio_num, crystal_hz) = {
        let leaf0 = core::arch::x86_64::__cpuid(0);
        if leaf0.eax < 0x15 {
            return None;
        }
        let leaf15 = core::arch::x86_64::__cpuid(0x15);
        (leaf0.eax, leaf15.eax, leaf15.ebx, leaf15.ecx)
    };
    #[cfg(target_arch = "x86")]
    let (max_leaf, ratio_denom, ratio_num, crystal_hz) = {
        let leaf0 = core::arch::x86::__cpuid(0);
        if leaf0.eax < 0x15 {
            return None;
        }
        let leaf15 = core::arch::x86::__cpuid(0x15);
        (leaf0.eax, leaf15.eax, leaf15.ebx, leaf15.ecx)
    };
    let _ = max_leaf;
    if ratio_denom != 0 && ratio_num != 0 && crystal_hz != 0 {
        let tsc_hz = (crystal_hz as f64) * (ratio_num as f64) / (ratio_denom as f64);
        let ghz = tsc_hz * 1e-9;
        if (0.5..=10.0).contains(&ghz) {
            return Some(ghz);
        }
    }
    None
}

/// Calibrate TSC ticks per nanosecond (GHz) using CPUID leaf `0x15` when available,
/// falling back to a ~1.5 ms measurement against raw `CLOCK_MONOTONIC_RAW`,
/// and anchor `(BASE_HW_TSC, BASE_VIRT_NS)` so emulated TSC continues smoothly from hardware TSC.
fn calibrate_tsc_ghz() -> f64 {
    let cached = TSC_GHZ_BITS.load(Ordering::Acquire);
    if cached != 0 {
        return f64::from_bits(cached);
    }

    if let Some(ghz) = cpuid_tsc_ghz() {
        let tsc = unsafe { read_hw_tsc() };
        let virt_anchor = virtual_mono_ns_signal_safe();
        BASE_HW_TSC.store(tsc, Ordering::Relaxed);
        BASE_VIRT_NS.store(virt_anchor, Ordering::Relaxed);
        TSC_GHZ_BITS.store(ghz.to_bits(), Ordering::Release);
        return ghz;
    }

    let (ns0, t0) = unsafe {
        let ns = raw_monotonic_raw_ns();
        let tsc = read_hw_tsc();
        (ns, tsc)
    };

    let req = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_500_000, // 1.5 ms
    };
    unsafe {
        call_real_syscall(
            libc::SYS_nanosleep,
            &req as *const libc::timespec as libc::c_long,
            0,
            0,
            0,
            0,
            0,
        );
    }

    let (t1, ns1) = unsafe {
        let tsc = read_hw_tsc();
        let ns = raw_monotonic_raw_ns();
        (tsc, ns)
    };
    let virt_anchor = virtual_mono_ns_signal_safe();

    let dt_ns = ns1.saturating_sub(ns0).max(1);
    let dt_tsc = t1.saturating_sub(t0);

    let ghz = ((dt_tsc as f64) / (dt_ns as f64)).clamp(0.5, 10.0);
    BASE_HW_TSC.store(t1, Ordering::Relaxed);
    BASE_VIRT_NS.store(virt_anchor, Ordering::Relaxed);
    TSC_GHZ_BITS.store(ghz.to_bits(), Ordering::Release);
    ghz
}

/// Decode `rdtsc` (`0F 31`) or `rdtscp` (`0F 01 F9`) with up to 4 optional legacy/REX prefixes.
/// Returns `(total_instruction_bytes, is_rdtscp)` or `(0, false)`.
#[inline]
unsafe fn decode_rdtsc_at(rip: *const u8) -> (usize, bool) {
    let mut off = 0usize;
    while off < 4 {
        let b = *rip.add(off);
        #[cfg(target_arch = "x86_64")]
        let is_prefix = matches!(b, 0x66 | 0xF2 | 0xF3 | 0x40..=0x4F);
        #[cfg(target_arch = "x86")]
        let is_prefix = matches!(b, 0x66 | 0xF2 | 0xF3);
        if is_prefix {
            off += 1;
        } else {
            break;
        }
    }
    let b0 = *rip.add(off);
    let b1 = *rip.add(off + 1);
    if b0 == 0x0F && b1 == 0x31 {
        (off + 2, false)
    } else if b0 == 0x0F && b1 == 0x01 && *rip.add(off + 2) == 0xF9 {
        (off + 3, true)
    } else {
        (0, false)
    }
}

unsafe extern "C" fn sigsegv_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ucontext: *mut c_void,
) {
    // Only `SI_KERNEL` (0x80) or general protection fault from `PR_TSC_SIGSEGV` can be RDTSC;
    // avoid dereferencing unmapped instruction pointers if `SIGSEGV` was caused by jumping to a bad address (`SEGV_MAPERR` / `SEGV_ACCERR` at `si_addr == ip`).
    if !ucontext.is_null() {
        let uctx = &mut *(ucontext as *mut libc::ucontext_t);
        #[cfg(target_arch = "x86_64")]
        let ip_reg = libc::REG_RIP as usize;
        #[cfg(target_arch = "x86")]
        let ip_reg = libc::REG_EIP as usize;

        let rip = uctx.uc_mcontext.gregs[ip_reg] as usize as *const u8;
        const SEGV_MAPERR: libc::c_int = 1;
        const SEGV_ACCERR: libc::c_int = 2;
        let is_bad_exec_addr = !info.is_null() && {
            let si = &*info;
            (si.si_code == SEGV_MAPERR || si.si_code == SEGV_ACCERR)
                && (si.si_addr() as *const u8) == rip
        };

        if !rip.is_null() && !is_bad_exec_addr {
            let (instr_len, is_rdtscp) = decode_rdtsc_at(rip);

            if instr_len != 0 {
                let virt_ns = virtual_mono_ns_signal_safe();
                let ghz_bits = TSC_GHZ_BITS.load(Ordering::Relaxed);
                let ghz = if ghz_bits != 0 {
                    f64::from_bits(ghz_bits)
                } else {
                    3.0
                };
                let base_tsc = BASE_HW_TSC.load(Ordering::Relaxed);
                let base_virt = BASE_VIRT_NS.load(Ordering::Relaxed);
                let virt_tsc = if base_tsc == 0 {
                    ((virt_ns as f64) * ghz) as u64
                } else if virt_ns >= base_virt {
                    base_tsc.wrapping_add((((virt_ns - base_virt) as f64) * ghz) as u64)
                } else {
                    base_tsc.wrapping_sub((((base_virt - virt_ns) as f64) * ghz) as u64)
                };

                #[cfg(target_arch = "x86_64")]
                {
                    uctx.uc_mcontext.gregs[libc::REG_RAX as usize] =
                        (virt_tsc & 0xFFFF_FFFF) as libc::greg_t;
                    uctx.uc_mcontext.gregs[libc::REG_RDX as usize] =
                        (virt_tsc >> 32) as libc::greg_t;
                    if is_rdtscp {
                        uctx.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;
                    }
                    uctx.uc_mcontext.gregs[libc::REG_RIP as usize] += instr_len as libc::greg_t;
                }
                #[cfg(target_arch = "x86")]
                {
                    uctx.uc_mcontext.gregs[libc::REG_EAX as usize] =
                        (virt_tsc & 0xFFFF_FFFF) as u32 as libc::greg_t;
                    uctx.uc_mcontext.gregs[libc::REG_EDX as usize] =
                        (virt_tsc >> 32) as u32 as libc::greg_t;
                    if is_rdtscp {
                        uctx.uc_mcontext.gregs[libc::REG_ECX as usize] = 0;
                    }
                    uctx.uc_mcontext.gregs[libc::REG_EIP as usize] += instr_len as libc::greg_t;
                }
                return;
            }
        }
    }

    // Not an rdtsc/rdtscp fault — chain cleanly to the previous SIGSEGV handler (e.g. Wine SEH)
    let old = read_old_sigaction_signal_safe();
    let handler_addr = old.sa_sigaction;
    if (old.sa_flags & libc::SA_SIGINFO) != 0 && handler_addr != 0 {
        let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut c_void) =
            std::mem::transmute(handler_addr);
        f(sig, info, ucontext);
    } else if handler_addr != libc::SIG_DFL && handler_addr != libc::SIG_IGN && handler_addr != 0 {
        let f: extern "C" fn(libc::c_int) = std::mem::transmute(handler_addr);
        f(sig);
    } else {
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        let _ = call_real_sigaction(libc::SIGSEGV, &dfl, std::ptr::null_mut());
        libc::raise(libc::SIGSEGV);
    }
}

fn ensure_handler_installed() {
    if HANDLER_STATE.load(Ordering::Acquire) == H_READY {
        return;
    }
    if HANDLER_STATE
        .compare_exchange(H_UNINIT, H_INSTALLING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let _ = calibrate_tsc_ghz();
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            let mut prev: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = sigsegv_handler as *const () as usize;
            // CRITICAL: `SA_ONSTACK` is required for 32-bit and 64-bit Wine/Proton!
            // Without `SA_ONSTACK`, delivering SIGSEGV on a Win32 PE thread pushes a Linux
            // signal frame onto the tiny/guarded Win32 stack instead of Wine's `sigaltstack`.
            sa.sa_flags =
                libc::SA_SIGINFO | libc::SA_NODEFER | libc::SA_RESTART | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            let _ = call_real_sigaction(libc::SIGSEGV, &sa, &mut prev);
            write_old_sigaction(prev);
        }
        HANDLER_STATE.store(H_READY, Ordering::Release);
    } else {
        while HANDLER_STATE.load(Ordering::Acquire) != H_READY {
            spin_loop();
        }
    }
}

/// Intercept `sigaction(SIGSEGV, ...)` once our RDTSC handler is active so Wine's SEH
/// handler and our RDTSC trap never overwrite each other regardless of init order.
#[no_mangle]
pub unsafe extern "C" fn sigaction(
    signum: libc::c_int,
    act: *const libc::sigaction,
    oldact: *mut libc::sigaction,
) -> libc::c_int {
    if signum == libc::SIGSEGV && HANDLER_STATE.load(Ordering::Acquire) == H_READY {
        if !oldact.is_null() {
            *oldact = read_old_sigaction_signal_safe();
        }
        if !act.is_null() && (*act).sa_sigaction != (sigsegv_handler as *const () as usize) {
            write_old_sigaction(*act);
        }
        return 0;
    }
    call_real_sigaction(signum, act, oldact)
}

/// Synchronize the calling thread's `PR_SET_TSC` state with `want_trap`.
/// Uses a thread-local flag so steady-state overhead is a single TLS read.
#[inline]
pub fn sync_thread_tsc_trap(want_trap: bool) {
    thread_local! {
        static TRAPPED: Cell<bool> = const { Cell::new(false) };
    }
    TRAPPED.with(|t| {
        let currently = t.get();
        if want_trap && !currently {
            ensure_handler_installed();
            let ret = unsafe { libc::prctl(libc::PR_SET_TSC, libc::PR_TSC_SIGSEGV, 0, 0, 0) };
            if ret == 0 {
                t.set(true);
            }
        } else if !want_trap && currently {
            let _ = unsafe { libc::prctl(libc::PR_SET_TSC, libc::PR_TSC_ENABLE, 0, 0, 0) };
            t.set(false);
        }
    });
}

/// Re-enable hardware `RDTSC` in a `fork()`ed child so non-`exec` children never inherit
/// `PR_TSC_SIGSEGV` from a trapped parent thread.
pub fn reset_on_fork() {
    let _ = unsafe { libc::prctl(libc::PR_SET_TSC, libc::PR_TSC_ENABLE, 0, 0, 0) };
}
