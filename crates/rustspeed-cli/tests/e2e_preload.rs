use std::env;
use std::ffi::c_void;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustspeed_core::ShmHandle;

fn locate_preload_so() -> (PathBuf, PathBuf) {
    let test_exe = env::current_exe().expect("current_exe");
    let target_dir = test_exe
        .parent()
        .and_then(|p| p.parent())
        .expect("target profile dir");
    let preload_so = target_dir.join("librustspeed_preload.so");
    assert!(
        preload_so.exists(),
        "Expected {} to exist; run `cargo build --workspace` first",
        preload_so.display()
    );
    (test_exe, preload_so)
}

#[test]
fn e2e_launch_exact_target_and_game_directory_guard() {
    if env::var_os("RUSTSPEED_E2E_EXACT_CHILD").is_some() {
        return;
    }

    let (test_exe, preload_so) = locate_preload_so();
    let basename = test_exe.file_name().unwrap().to_str().unwrap();
    let temp = env::temp_dir().join(format!("rustspeed_exact_e2e_{}", std::process::id()));
    let common = temp.join("steamapps").join("common");
    let root = common.join("Boltgun2");
    std::fs::create_dir_all(&root).expect("create test directory");
    std::fs::create_dir_all(common.join("Proton EasyAntiCheat Runtime")).unwrap();
    let run = |target: &str| {
        Command::new(env!("CARGO_BIN_EXE_rustspeed-launch"))
            .args(["--target-exe", target, "--game-dir"])
            .arg(&root)
            .arg(&test_exe)
            .args([
                "--exact",
                "e2e_launch_exact_target_and_game_directory_guard",
            ])
            .env("RUSTSPEED_PRELOAD_SO", &preload_so)
            .env("RUSTSPEED_E2E_EXACT_CHILD", "1")
            .env("RUSTSPEED_LOG", "1")
            .env("RUSTSPEED_FORCE_HOOK", "all")
            .env("RUSTSPEED_SHM_PATH", temp.join("test.shm"))
            .env_remove("LD_PRELOAD")
            .current_dir(&root)
            .output()
            .expect("run launcher")
    };

    let matched = run(basename);
    assert!(matched.status.success(), "{:?}", matched);
    assert!(String::from_utf8_lossy(&matched.stderr).contains("HOOKED target process"));
    let unmatched = run("not-the-game.exe");
    assert!(unmatched.status.success(), "{:?}", unmatched);
    let unmatched_stderr = String::from_utf8_lossy(&unmatched.stderr);
    assert!(unmatched_stderr.contains("bypassed non-target process"));
    assert!(unmatched_stderr.contains("executable does not match the exact target"));

    std::fs::write(root.join("EasyAntiCheat.dll"), b"").unwrap();
    let guarded = run(basename);
    assert!(!guarded.status.success(), "{:?}", guarded);
    let stderr = String::from_utf8_lossy(&guarded.stderr);
    assert!(stderr.contains("Anti-cheat marker"), "{stderr}");
    assert!(!stderr.contains("HOOKED target process"), "{stderr}");

    std::fs::remove_dir_all(&temp).unwrap();
}

#[test]
fn e2e_ld_preload_speed_scaling_and_monotonicity() {
    if env::var("RUSTSPEED_E2E_CHILD").is_ok() {
        run_child_probe();
        return;
    }

    let (test_exe, preload_so) = locate_preload_so();
    let shm_path = PathBuf::from(format!("/dev/shm/rustspeed_e2e_{}.shm", std::process::id()));
    let _ = std::fs::remove_file(&shm_path);
    let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("create test shm");

    // Start at 4.0x active, scale_sleep=false, smooth_ramp=false, trap_rdtsc=false
    shm.set_all(true, 4.0, false, false, false, true, false);

    let child = Command::new(&test_exe)
        .args([
            "--exact",
            "e2e_ld_preload_speed_scaling_and_monotonicity",
            "--nocapture",
        ])
        .env("RUSTSPEED_E2E_CHILD", "1")
        .env("RUSTSPEED_FORCE_HOOK", "1")
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("LD_PRELOAD", &preload_so)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn child with LD_PRELOAD");

    thread::sleep(Duration::from_millis(160));
    shm.set_speed(0.25);

    let output = child.wait_with_output().expect("wait child");
    assert!(
        output.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let samples: Vec<u64> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("TS="))
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .collect();

    assert!(samples.len() >= 10, "expected >= 10 samples, got {stdout}");
    for win in samples.windows(2) {
        assert!(win[1] >= win[0], "backward jump: {} -> {}", win[0], win[1]);
    }

    let early_delta_ms = (samples[4] - samples[0]) as f64 / 1_000_000.0;
    assert!(
        early_delta_ms > 220.0,
        "expected 4.0x phase (~320-400ms), got {early_delta_ms:.1}ms"
    );

    // Verify `.fini_array` destructor cleared the slot immediately on normal exit
    assert_eq!(
        shm.state().slots[0].pid.load(Ordering::Acquire),
        0,
        "expected .fini_array destructor to clear slot PID immediately on exit"
    );

    drop(shm);
    let _ = std::fs::remove_file(&shm_path);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn e2e_rdtsc_trap_emulation() {
    if env::var("RUSTSPEED_E2E_RDTSC_CHILD").is_ok() {
        run_rdtsc_child_probe();
        return;
    }

    let (test_exe, preload_so) = locate_preload_so();
    let shm_path = PathBuf::from(format!(
        "/dev/shm/rustspeed_e2e_rdtsc_{}.shm",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&shm_path);
    let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("create test shm");

    // Start with trap_rdtsc=false so child reads real hardware TSC first, then toggle trap_rdtsc=true!
    shm.set_all(true, 4.0, false, false, false, true, false);

    let child = Command::new(&test_exe)
        .args(["--exact", "e2e_rdtsc_trap_emulation", "--nocapture"])
        .env("RUSTSPEED_E2E_RDTSC_CHILD", "1")
        .env("RUSTSPEED_FORCE_HOOK", "1")
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("LD_PRELOAD", &preload_so)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn rdtsc child");

    thread::sleep(Duration::from_millis(30));
    shm.set_all(true, 4.0, false, false, false, true, true);

    let output = child.wait_with_output().expect("wait rdtsc child");
    assert!(
        output.status.success(),
        "rdtsc child failed (status {:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let ticks: Vec<u64> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("TSC="))
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .collect();

    assert!(ticks.len() >= 6, "expected >= 6 TSC samples, got {stdout}");
    for win in ticks.windows(2) {
        assert!(
            win[1] >= win[0],
            "TSC went backwards across mid-run trap_rdtsc activation: {} -> {}",
            win[0],
            win[1]
        );
    }
    assert!(
        ticks.last().unwrap() > ticks.first().unwrap(),
        "expected emulated RDTSC to advance monotonically from hardware TSC"
    );

    drop(shm);
    let _ = std::fs::remove_file(&shm_path);
}

#[test]
fn e2e_dlvsym_syscall_kuser_and_thread_guard() {
    if env::var("RUSTSPEED_E2E_ADV_CHILD").is_ok() {
        run_advanced_child_probe();
        return;
    }

    let (test_exe, preload_so) = locate_preload_so();
    let shm_path = PathBuf::from(format!(
        "/dev/shm/rustspeed_e2e_adv_{}.shm",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&shm_path);
    let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("create test shm");

    // 4.0x speed, scale_sleep=true, smooth_ramp=false, smart_audio_bypass=true
    shm.set_all(true, 4.0, true, false, false, true, false);

    let output = Command::new(&test_exe)
        .args([
            "--exact",
            "e2e_dlvsym_syscall_kuser_and_thread_guard",
            "--nocapture",
        ])
        .env("RUSTSPEED_E2E_ADV_CHILD", "1")
        .env("RUSTSPEED_FORCE_HOOK", "1")
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("LD_PRELOAD", &preload_so)
        .output()
        .expect("run advanced e2e child");

    assert!(
        output.status.success(),
        "advanced child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ADV_OK"),
        "unexpected child output: {stdout}"
    );

    drop(shm);
    let _ = std::fs::remove_file(&shm_path);
}

#[test]
fn e2e_futex_waitv_timerfd_eintr_dladdr_and_fork_safety() {
    if env::var("RUSTSPEED_E2E_PHASE2_CHILD").is_ok() {
        run_phase2_child_probe();
        return;
    }
    if env::var("RUSTSPEED_E2E_DLADDR_CHILD").is_ok() {
        run_dladdr_child_probe();
        return;
    }

    let (test_exe, preload_so) = locate_preload_so();
    let exe_base = test_exe
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_ascii_lowercase();
    let shm_path = PathBuf::from(format!(
        "/dev/shm/rustspeed_e2e_p2_{}.shm",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&shm_path);
    let shm = ShmHandle::open_or_create(Some(shm_path.clone())).expect("create test shm");

    // 4.0x speed, scale_sleep=true, hook_realtime=true, smooth_ramp=false, smart_audio_bypass=true
    shm.set_all(true, 4.0, true, true, false, true, false);

    let output = Command::new(&test_exe)
        .args([
            "--exact",
            "e2e_futex_waitv_timerfd_eintr_dladdr_and_fork_safety",
            "--nocapture",
        ])
        .env("RUSTSPEED_E2E_PHASE2_CHILD", "1")
        .env("RUSTSPEED_FORCE_HOOK", "1")
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("LD_PRELOAD", &preload_so)
        .output()
        .expect("run phase2 e2e child");

    assert!(
        output.status.success(),
        "phase2 child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("PHASE2_OK"),
        "unexpected phase2 child output"
    );

    // Sub-probe 2: verify `pthread_create` + `dladdr(start_routine)` unnamed audio DSO bypass!
    let dladdr_out = Command::new(&test_exe)
        .args([
            "--exact",
            "e2e_futex_waitv_timerfd_eintr_dladdr_and_fork_safety",
            "--nocapture",
        ])
        .env("RUSTSPEED_E2E_DLADDR_CHILD", "1")
        .env("RUSTSPEED_FORCE_HOOK", "1")
        .env("RUSTSPEED_SHM_PATH", &shm_path)
        .env("RUSTSPEED_EXTRA_AUDIO_DSO", &exe_base)
        .env("LD_PRELOAD", &preload_so)
        .output()
        .expect("run dladdr e2e child");

    assert!(
        dladdr_out.status.success(),
        "dladdr child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&dladdr_out.stdout),
        String::from_utf8_lossy(&dladdr_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dladdr_out.stdout).contains("DLADDR_OK"),
        "unexpected dladdr child output"
    );

    drop(shm);
    let _ = std::fs::remove_file(&shm_path);
}

#[test]
fn e2e_32bit_time64_exports_if_built() {
    let test_exe = env::current_exe().expect("current_exe");
    let workspace_target = test_exe
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace target root");
    let so32 = workspace_target.join("release/librustspeed_preload_32.so");
    if !so32.exists() {
        return;
    }

    let out = Command::new("nm")
        .arg("-D")
        .arg(&so32)
        .output()
        .expect("nm -D on 32-bit preload so");
    assert!(out.status.success());
    let syms = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "__clock_gettime64",
        "__vdso_clock_gettime64",
        "__gettimeofday64",
        "__timespec_get64",
        "__timerfd_settime64",
        "__ioctl_time64",
        "__nanosleep64",
        "__clock_nanosleep_time64",
        "pthread_create",
        "dlvsym",
        "syscall",
        "sigaction",
    ] {
        assert!(
            syms.contains(expected),
            "missing exported symbol `{expected}` in {}",
            so32.display()
        );
    }
}

fn run_child_probe() {
    let start = Instant::now();
    for _ in 0..16 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        let ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
        println!("TS={ns}");
        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        unsafe {
            libc::syscall(
                libc::SYS_nanosleep,
                &req,
                std::ptr::null_mut::<libc::timespec>(),
            );
        }
    }
    let _ = start.elapsed();
}

#[cfg(target_arch = "x86_64")]
fn run_rdtsc_child_probe() {
    for i in 0..8 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }

        let lo: u32;
        let hi: u32;
        unsafe {
            if i % 2 == 0 {
                std::arch::asm!(
                    "rdtsc",
                    out("eax") lo,
                    out("edx") hi,
                    options(nomem, nostack, preserves_flags)
                );
            } else {
                // Also verify `rdtscp` (3-byte `0F 01 F9`) decoding & RCX clearing!
                let _aux: u32;
                std::arch::asm!(
                    "rdtscp",
                    out("eax") lo,
                    out("edx") hi,
                    out("ecx") _aux,
                    options(nomem, nostack, preserves_flags)
                );
            }
        }
        let tsc = ((hi as u64) << 32) | (lo as u64);
        println!("TSC={tsc}");
        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: 15_000_000,
        };
        unsafe {
            libc::syscall(
                libc::SYS_nanosleep,
                &req,
                std::ptr::null_mut::<libc::timespec>(),
            );
        }
    }
}

fn run_advanced_child_probe() {
    type ClockGettimeFn = unsafe extern "C" fn(libc::clockid_t, *mut libc::timespec) -> libc::c_int;
    extern "C" {
        fn dlvsym(
            handle: *mut c_void,
            symbol: *const libc::c_char,
            version: *const libc::c_char,
        ) -> *mut c_void;
    }

    // 1. Set up a synthetic Wine-style `0x7ffe0000` read-only shared memfd (`TickCountMultiplier = 0x0100_0000`)
    let kuser_mapped = unsafe {
        let mfd = libc::memfd_create(c"wine-mapping".as_ptr(), libc::MFD_CLOEXEC);
        if mfd >= 0 && libc::ftruncate(mfd, 4096) == 0 {
            let rw = libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                mfd,
                0,
            );
            if rw != libc::MAP_FAILED {
                std::ptr::write_volatile((rw as *mut u8).add(0x004) as *mut u32, 0x0100_0000);
                libc::munmap(rw, 4096);
            }
            let ro = libc::mmap(
                0x7ffe_0000 as *mut c_void,
                4096,
                libc::PROT_READ,
                libc::MAP_SHARED | libc::MAP_FIXED_NOREPLACE,
                mfd,
                0,
            );
            libc::close(mfd);
            ro == (0x7ffe_0000 as *mut c_void)
        } else {
            false
        }
    };

    // 2. Test `dlvsym(RTLD_DEFAULT, "__vdso_clock_gettime", "LINUX_2.6")` + `syscall(SYS_nanosleep)`
    unsafe {
        let vdso_ptr = dlvsym(
            libc::RTLD_DEFAULT,
            c"__vdso_clock_gettime".as_ptr(),
            c"LINUX_2.6".as_ptr(),
        );
        assert!(!vdso_ptr.is_null(), "dlvsym returned null");
        let vdso_fn: ClockGettimeFn = std::mem::transmute(vdso_ptr);

        let mut ts0 = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if kuser_mapped {
            let tiny = libc::timespec {
                tv_sec: 0,
                tv_nsec: 15_000_000,
            };
            libc::nanosleep(&tiny, std::ptr::null_mut());
        }
        vdso_fn(libc::CLOCK_MONOTONIC, &mut ts0);

        let tick0 = if kuser_mapped {
            std::ptr::read_volatile(0x7ffe_0320 as *const u32)
        } else {
            0
        };

        // Request 200ms sleep via `libc::syscall(SYS_nanosleep)` -> scaled to ~50ms real at 4.0x!
        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: 200_000_000,
        };
        libc::syscall(
            libc::SYS_nanosleep,
            &req,
            std::ptr::null_mut::<libc::timespec>(),
        );

        let mut ts1 = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        libc::syscall(libc::SYS_clock_gettime, libc::CLOCK_MONOTONIC, &mut ts1);

        let ns0 = (ts0.tv_sec as u64) * 1_000_000_000 + (ts0.tv_nsec as u64);
        let ns1 = (ts1.tv_sec as u64) * 1_000_000_000 + (ts1.tv_nsec as u64);
        let virt_delta_ms = (ns1 - ns0) / 1_000_000;
        assert!(
            (170..=280).contains(&virt_delta_ms),
            "expected ~200ms virtual delta via dlvsym + syscall, got {virt_delta_ms}ms"
        );

        if kuser_mapped {
            let tick1 = std::ptr::read_volatile(0x7ffe_0320 as *const u32);
            let kuser_delta = tick1.wrapping_sub(tick0);
            assert!(
                (170..=280).contains(&kuser_delta),
                "expected KUSER_SHARED_DATA TickCount (0x7ffe0320) to advance ~200ms, got {kuser_delta}ms"
            );
        }
    }

    // 3. Test live RAII `ExcludedThreadState` increment & decrement on named thread exit
    let shm = ShmHandle::open_or_create(None).expect("open child shm");
    assert_eq!(
        shm.state().slots[0]
            .bypassed_threads
            .load(Ordering::Relaxed),
        0
    );

    let handle = thread::spawn(|| unsafe {
        libc::prctl(libc::PR_SET_NAME, c"fmod-mixer".as_ptr(), 0, 0, 0);
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        let s = ShmHandle::open_or_create(None).expect("open shm in audio thread");
        assert_eq!(
            s.state().slots[0].bypassed_threads.load(Ordering::Relaxed),
            1,
            "expected bypassed_threads == 1 while audio thread is alive"
        );
    });
    handle.join().expect("join audio thread");

    assert_eq!(
        shm.state().slots[0]
            .bypassed_threads
            .load(Ordering::Relaxed),
        0,
        "expected bypassed_threads to drop back to 0 when audio thread exited"
    );

    println!("ADV_OK");
}

extern "C" fn noop_sigusr1(_sig: libc::c_int) {}

extern "C" fn unnamed_audio_worker(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let base_bypassed = arg as usize as u32;
        let t0 = raw_real_mono_ms();
        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: 80_000_000, // Must NOT be scaled to 20ms because this unnamed thread was bypassed via dladdr!
        };
        libc::nanosleep(&req, std::ptr::null_mut());
        let dt_real = raw_real_mono_ms().saturating_sub(t0);
        assert!(
            dt_real >= 65,
            "expected unnamed audio DSO thread sleep to stay unscaled (~80ms real), got {dt_real}ms"
        );

        let shm = ShmHandle::open_or_create(None).expect("open shm in unnamed audio worker");
        assert_eq!(
            shm.state().slots[0].bypassed_threads.load(Ordering::Relaxed),
            base_bypassed + 1,
            "expected unnamed thread spawned from excluded DSO (`dladdr`) to increment bypassed_threads"
        );
    }
    std::ptr::null_mut()
}

fn raw_real_mono_ms() -> u64 {
    rustspeed_core::raw_clock_ns(libc::CLOCK_MONOTONIC) / 1_000_000
}

fn run_phase2_child_probe() {
    #[repr(C)]
    struct FutexWaitv {
        val: u64,
        uaddr: u64,
        flags: u32,
        __reserved: u32,
    }
    #[repr(C)]
    struct KernelTimespec64 {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn timespec_get(ts: *mut libc::timespec, base: libc::c_int) -> libc::c_int;
    }

    // 1. Accumulate ~300ms of positive virtual drift on CLOCK_MONOTONIC at 4.0x
    unsafe {
        let mut ts_init = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts_init);
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: 400_000_000, // 400ms virtual -> ~100ms real at 4.0x => +300ms virtual drift!
        };
        libc::nanosleep(&pause, std::ptr::null_mut());
    }

    // 2. Test `SYS_futex` (`FUTEX_WAIT_BITSET`) & Proton `fsync` (`SYS_futex_waitv` = 449)
    // with a virtual CLOCK_MONOTONIC deadline (+160ms virtual -> ~40ms real at 4.0x, NOT 460ms!)
    let futex_word = AtomicU32::new(7);
    unsafe {
        let mut now_virt = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now_virt);
        let deadline_ns =
            (now_virt.tv_sec as u64) * 1_000_000_000 + (now_virt.tv_nsec as u64) + 160_000_000;
        let abs_ts = libc::timespec {
            tv_sec: (deadline_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (deadline_ns % 1_000_000_000) as libc::c_long,
        };

        let t0 = raw_real_mono_ms();
        let ret = libc::syscall(
            libc::SYS_futex,
            &futex_word as *const AtomicU32,
            libc::FUTEX_WAIT_BITSET | libc::FUTEX_PRIVATE_FLAG,
            7u32,
            &abs_ts as *const libc::timespec,
            std::ptr::null::<u32>(),
            u32::MAX,
        );
        let elapsed_futex = raw_real_mono_ms().saturating_sub(t0);
        assert_eq!(ret, -1);
        assert!(
            elapsed_futex < 110,
            "FUTEX_WAIT_BITSET was not scaled/translated from virtual clock (took {elapsed_futex}ms real)"
        );

        // Also test `SYS_futex_waitv` (449) if supported by the running Linux kernel (>= 5.16)
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now_virt);
        let dl2_ns =
            (now_virt.tv_sec as u64) * 1_000_000_000 + (now_virt.tv_nsec as u64) + 160_000_000;
        let kts = KernelTimespec64 {
            tv_sec: (dl2_ns / 1_000_000_000) as i64,
            tv_nsec: (dl2_ns % 1_000_000_000) as i64,
        };
        let waiter = FutexWaitv {
            val: 7,
            uaddr: &futex_word as *const AtomicU32 as usize as u64,
            flags: 2, // FUTEX_32
            __reserved: 0,
        };
        let t1 = raw_real_mono_ms();
        let rv = libc::syscall(
            449 as libc::c_long, // SYS_futex_waitv
            &waiter as *const FutexWaitv,
            1u32,
            0u32,
            &kts as *const KernelTimespec64,
            libc::CLOCK_MONOTONIC,
        );
        let err = *libc::__errno_location();
        let elapsed_waitv = raw_real_mono_ms().saturating_sub(t1);
        if !(rv == -1 && err == libc::ENOSYS) {
            assert_eq!(rv, -1);
            assert_eq!(err, libc::ETIMEDOUT);
            assert!(
                elapsed_waitv < 110,
                "SYS_futex_waitv was not scaled/translated from virtual clock (took {elapsed_waitv}ms real)"
            );
        }
    }

    // 3. Test `timerfd_create` + `timerfd_settime` scaling (160ms virtual -> ~40ms real at 4.0x)
    unsafe {
        let tfd = libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC);
        assert!(tfd >= 0, "timerfd_create failed");
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: 160_000_000,
            },
        };
        let t0 = raw_real_mono_ms();
        assert_eq!(
            libc::timerfd_settime(tfd, 0, &spec, std::ptr::null_mut()),
            0
        );
        let mut expirations: u64 = 0;
        let n = libc::read(
            tfd,
            &mut expirations as *mut u64 as *mut c_void,
            std::mem::size_of::<u64>(),
        );
        let dt_tfd = raw_real_mono_ms().saturating_sub(t0);
        libc::close(tfd);
        assert_eq!(n, 8);
        assert!(
            dt_tfd < 110,
            "expected timerfd_settime 160ms to scale to ~40ms real at 4.0x, got {dt_tfd}ms"
        );
    }

    // 4. Test C11 `timespec_get(&ts, TIME_UTC)` scaling when `hook_realtime = true`
    unsafe {
        let mut utc0 = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(timespec_get(&mut utc0, 1), 1);
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: 120_000_000, // 120ms virtual (~30ms real)
        };
        libc::nanosleep(&pause, std::ptr::null_mut());
        let mut utc1 = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(timespec_get(&mut utc1, 1), 1);
        let d_utc_ms = rustspeed_core::timespec_to_ns(&utc1)
            .saturating_sub(rustspeed_core::timespec_to_ns(&utc0))
            / 1_000_000;
        assert!(
            d_utc_ms >= 90,
            "expected timespec_get(TIME_UTC) to advance ~120ms virtual, got {d_utc_ms}ms"
        );
    }

    // 5. Test `EINTR` remaining-time scaling in `nanosleep`
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = noop_sigusr1 as *const () as usize;
        sa.sa_flags = 0; // No SA_RESTART so nanosleep returns EINTR!
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());

        let main_pt = libc::pthread_self();
        extern "C" fn poker(arg: *mut c_void) -> *mut c_void {
            unsafe {
                // Name helper thread `fmod-poker` so it sleeps real hardware 15ms!
                libc::prctl(libc::PR_SET_NAME, c"fmod-poker".as_ptr(), 0, 0, 0);
                let target = arg as libc::pthread_t;
                let req = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 15_000_000,
                };
                libc::nanosleep(&req, std::ptr::null_mut());
                libc::pthread_kill(target, libc::SIGUSR1);
            }
            std::ptr::null_mut()
        }
        let mut pt: libc::pthread_t = std::mem::zeroed();
        assert_eq!(
            libc::pthread_create(&mut pt, std::ptr::null(), poker, main_pt as *mut c_void),
            0
        );

        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: 400_000_000, // 400ms virtual -> scaled to 100ms real; interrupted at ~15ms real -> ~340ms virtual left!
        };
        let mut rem = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let r = libc::nanosleep(&req, &mut rem);
        libc::pthread_join(pt, std::ptr::null_mut());
        assert_eq!(r, -1);
        let rem_ms = (rem.tv_sec as u64) * 1_000 + (rem.tv_nsec as u64) / 1_000_000;
        assert!(
            (200..=400).contains(&rem_ms),
            "expected EINTR remaining virtual time in 200..=400ms (not unscaled ~85ms), got {rem_ms}ms"
        );
    }

    // 6. Test `fork()` safety: forked child without `exec` must NOT clear or steal parent's slot!
    unsafe {
        let shm = ShmHandle::open_or_create(None).expect("open shm before fork");
        let parent_pid = std::process::id();
        let fpid = libc::fork();
        assert!(fpid >= 0, "fork failed");
        if fpid == 0 {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
            libc::exit(0);
        }
        let mut status: libc::c_int = 0;
        libc::waitpid(fpid, &mut status, 0);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        assert_eq!(
            shm.state().slots[0].pid.load(Ordering::Acquire),
            parent_pid,
            "forked child must not wipe or steal parent's SHM process slot"
        );
    }

    println!("PHASE2_OK");
}

fn run_dladdr_child_probe() {
    unsafe {
        let shm = ShmHandle::open_or_create(None).expect("open shm before unnamed worker");
        let base_bypassed = shm.state().slots[0]
            .bypassed_threads
            .load(Ordering::Relaxed);
        let mut pt: libc::pthread_t = std::mem::zeroed();
        assert_eq!(
            libc::pthread_create(
                &mut pt,
                std::ptr::null(),
                unnamed_audio_worker,
                base_bypassed as usize as *mut c_void,
            ),
            0
        );
        libc::pthread_join(pt, std::ptr::null_mut());
        assert_eq!(
            shm.state().slots[0].bypassed_threads.load(Ordering::Relaxed),
            base_bypassed,
            "expected bypassed_threads to drop back to {base_bypassed} after unnamed DSO worker exited"
        );
    }
    println!("DLADDR_OK");
}
