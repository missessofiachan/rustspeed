mod filter;
mod hooks;
mod kuser;
#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
mod rdtsc;

use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};

use rustspeed_core::{SharedSpeedState, ShmHandle, MAX_PROCESS_SLOTS};

const STATE_UNINIT: u8 = 0;
const STATE_INITING: u8 = 1;
const STATE_HOOKED: u8 = 2;
const STATE_BYPASS: u8 = 3;
const STATE_DETACHED: u8 = 4;

static HOOK_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static SHM_PTR: AtomicPtr<SharedSpeedState> = AtomicPtr::new(std::ptr::null_mut());
static SLOT_INDEX: AtomicUsize = AtomicUsize::new(usize::MAX);

pub(crate) enum HookMode {
    /// Non-target process: pass straight through to raw syscalls.
    Bypass,
    /// Actively hooked game controlled by shared memory.
    Active(&'static SharedSpeedState, usize),
    /// Detached (unhooked): frozen at 1.0x passthrough while preserving monotonic offset.
    Detached,
}

#[inline]
fn is_slot_unhooked(state: &SharedSpeedState, slot_idx: usize) -> bool {
    slot_idx < MAX_PROCESS_SLOTS && state.slots[slot_idx].unhooked.load(Ordering::Relaxed)
}

/// Fast-path accessor used by every C ABI hook.
#[inline]
pub(crate) fn hook_mode() -> HookMode {
    match HOOK_STATE.load(Ordering::Acquire) {
        STATE_HOOKED => {
            let ptr = SHM_PTR.load(Ordering::Relaxed);
            if ptr.is_null() {
                return HookMode::Bypass;
            }
            let state = unsafe { &*ptr };
            let idx = SLOT_INDEX.load(Ordering::Relaxed);
            if is_slot_unhooked(state, idx) {
                HOOK_STATE.store(STATE_DETACHED, Ordering::Release);
                debug_log("UNHOOKED by controller; entering 1.0x passthrough");
                return HookMode::Detached;
            }
            HookMode::Active(state, idx)
        }
        STATE_DETACHED => {
            let ptr = SHM_PTR.load(Ordering::Relaxed);
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                let idx = SLOT_INDEX.load(Ordering::Relaxed);
                if !is_slot_unhooked(state, idx) {
                    HOOK_STATE.store(STATE_HOOKED, Ordering::Release);
                    debug_log("REHOOKED by controller; resuming speed control");
                    return HookMode::Active(state, idx);
                }
            }
            HookMode::Detached
        }
        STATE_BYPASS | STATE_INITING => HookMode::Bypass,
        _ => {
            init_preload();
            match HOOK_STATE.load(Ordering::Acquire) {
                STATE_HOOKED => {
                    let ptr = SHM_PTR.load(Ordering::Relaxed);
                    let idx = SLOT_INDEX.load(Ordering::Relaxed);
                    if !ptr.is_null() {
                        return HookMode::Active(unsafe { &*ptr }, idx);
                    }
                    HookMode::Bypass
                }
                STATE_DETACHED => HookMode::Detached,
                _ => HookMode::Bypass,
            }
        }
    }
}

pub(crate) fn debug_log(msg: &str) {
    if std::env::var_os("RUSTSPEED_LOG").is_some() {
        let line = format!("[rustspeed-preload pid={}] {msg}\n", std::process::id());
        unsafe {
            libc::write(
                libc::STDERR_FILENO,
                line.as_ptr() as *const libc::c_void,
                line.len(),
            );
        }
    }
}

/// Reset hook state in a `fork()`ed child process so non-`exec` children never corrupt
/// the parent process's `AttachedProcessSlot` or assume the `rustspeed-kuser` thread survived.
extern "C" fn after_fork_child() {
    SLOT_INDEX.store(usize::MAX, Ordering::Relaxed);
    HOOK_STATE.store(STATE_BYPASS, Ordering::Release);
    kuser::reset_on_fork();
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    rdtsc::reset_on_fork();
}

/// Initialize the preload hook: open shared memory, check process filter, and
/// register this process in the multi-process slot table.
pub(crate) fn init_preload() {
    if HOOK_STATE
        .compare_exchange(
            STATE_UNINIT,
            STATE_INITING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }

    let args = filter::read_self_cmdline();
    let force_hook = std::env::var("RUSTSPEED_FORCE_HOOK").ok();
    let env_target = std::env::var("RUSTSPEED_TARGET").unwrap_or_default();
    let exact_exe = std::env::var_os("RUSTSPEED_TARGET_EXE").map(|value| {
        value.into_string().unwrap_or_else(|_| {
            debug_log("RUSTSPEED_TARGET_EXE is not valid UTF-8; bypassing");
            String::new()
        })
    });

    let handle = match ShmHandle::open_or_create(None) {
        Ok(handle) => handle,
        Err(error) => {
            debug_log(&format!("failed to open shared memory; bypassing: {error}"));
            HOOK_STATE.store(STATE_BYPASS, Ordering::Release);
            return;
        }
    };

    let target_filter = if !env_target.is_empty() {
        env_target
    } else {
        SharedSpeedState::read_cstr(&handle.state().target_filter)
    };

    let env = filter::ProcessEnv::from_current_env();

    match filter::decide_process(
        &args,
        &target_filter,
        exact_exe.as_deref(),
        force_hook.as_deref(),
        &env,
    ) {
        Ok(display_name) => {
            let pid = std::process::id();
            let Some(slot_idx) = handle.register_process(pid, &display_name) else {
                debug_log("all SHM process slots are exhausted; bypassing");
                drop(handle);
                HOOK_STATE.store(STATE_BYPASS, Ordering::Release);
                return;
            };
            SLOT_INDEX.store(slot_idx, Ordering::Release);

            let raw_ptr = handle.as_mut_ptr();
            std::mem::forget(handle);

            unsafe {
                let _ = libc::pthread_atfork(None, None, Some(after_fork_child));
            }

            SHM_PTR.store(raw_ptr, Ordering::Release);
            HOOK_STATE.store(STATE_HOOKED, Ordering::Release);
            if display_name.ends_with(".exe") || env.is_wine_child {
                kuser::start_probing();
            }
            debug_log(&format!(
                "HOOKED target process: {display_name} (slot {slot_idx})"
            ));
        }
        Err(reason) => {
            let first = args.first().map(|s| s.as_str()).unwrap_or("<unknown>");
            debug_log(&format!(
                "bypassed non-target process: {first} ({})",
                reason.message()
            ));
            drop(handle);
            HOOK_STATE.store(STATE_BYPASS, Ordering::Release);
        }
    }
}

/// Cleanly release our process slot in shared memory on normal process exit.
fn fini_preload() {
    kuser::shutdown();

    let st = HOOK_STATE.load(Ordering::Acquire);
    if st != STATE_HOOKED && st != STATE_DETACHED {
        return;
    }
    let raw_ptr = SHM_PTR.load(Ordering::Acquire);
    let slot_idx = SLOT_INDEX.load(Ordering::Acquire);
    if raw_ptr.is_null() || slot_idx >= MAX_PROCESS_SLOTS {
        return;
    }

    let my_pid = std::process::id();
    let state = unsafe { &*raw_ptr };
    let slot = &state.slots[slot_idx];
    if slot
        .pid
        .compare_exchange(my_pid, u32::MAX, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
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
        SharedSpeedState::write_cstr(&slot.name, "");
        slot.pid.store(0, Ordering::Release);
    }
}

/// ELF `.init_array` constructor so hooks initialize eagerly on process startup.
#[used]
#[link_section = ".init_array"]
static INIT_ARRAY: extern "C" fn() = {
    extern "C" fn ctor() {
        init_preload();
    }
    ctor
};

/// ELF `.fini_array` destructor so exited processes release their SHM slot immediately.
#[used]
#[link_section = ".fini_array"]
static FINI_ARRAY: extern "C" fn() = {
    extern "C" fn dtor() {
        fini_preload();
    }
    dtor
};
