use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

fn process_file(root: &Path, path: &Path, writable: bool) -> io::Result<Metadata> {
    path.strip_prefix("/")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "expected an absolute path"))?;
    let root = File::open(root)?;
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let how = OpenHow {
        flags: (if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        } | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS,
    };
    // Resolve absolute symlinks relative to the process root, not the doctor's root.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { File::from_raw_fd(fd as i32) }.metadata()
}

fn report_file(root: &Path, label: &str, path: &Path, writable: bool) -> io::Result<()> {
    let host = fs::metadata(path)?;
    match process_file(root, path, writable) {
        Ok(seen) if (seen.dev(), seen.ino()) == (host.dev(), host.ino()) => {
            println!("  [OK] {label}: same file as host ({})", path.display());
        }
        Ok(_) => println!(
            "  [!!] {label}: different file visible at {}",
            path.display()
        ),
        Err(error) => println!(
            "  [!!] {label}: cannot {} {} in process root: {error}",
            if writable { "read/write" } else { "read" },
            path.display()
        ),
    }
    Ok(())
}

pub fn diagnose(
    pid: u32,
    launcher: &Path,
    preload: &Path,
    preload_32: Option<&Path>,
    shm: &Path,
) -> io::Result<()> {
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PID must be nonzero",
        ));
    }
    let root = PathBuf::from(format!("/proc/{pid}/root"));
    fs::metadata(&root).map_err(|error| {
        io::Error::new(error.kind(), format!("cannot inspect PID {pid}: {error}"))
    })?;
    println!("  Process root (PID {pid}):");
    report_file(&root, "Launcher", launcher, false)?;
    report_file(&root, "64-bit preload", preload, false)?;
    if let Some(path) = preload_32 {
        report_file(&root, "32-bit preload", path, false)?;
    }
    report_file(&root, "Shared memory", shm, true)?;
    println!("  [--] Select a host PID inside the game/UMU container. Access is tested as the current user, not the game's credentials; this does not verify injection.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_a_live_process_root_without_modifying_files() {
        let exe = std::env::current_exe().unwrap();
        let host = fs::metadata(&exe).unwrap();
        let seen = process_file(Path::new("/proc/self/root"), &exe, false).unwrap();
        assert_eq!((seen.dev(), seen.ino()), (host.dev(), host.ino()));
        assert!(process_file(Path::new("/proc/self/root"), Path::new("relative"), false).is_err());
        assert!(process_file(
            Path::new("/proc/self/root"),
            Path::new("/no-such-rustspeed-probe"),
            false
        )
        .is_err());
    }

    #[test]
    fn absolute_symlinks_cannot_escape_the_process_root() {
        let root = std::env::temp_dir().join(format!(
            "rustspeed_probe_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
        assert!(process_file(&root, Path::new("/link"), false).is_err());
        fs::remove_file(root.join("link")).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
