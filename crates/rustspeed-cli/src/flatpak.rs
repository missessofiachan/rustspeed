use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

#[derive(Debug, PartialEq)]
struct Probe {
    launcher: bool,
    preload: bool,
    shm: Option<(u64, u64)>,
    preload_32: Option<bool>,
}

fn parse_probe(output: &str) -> io::Result<Probe> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid Flatpak probe output");
    let mut lines = output.lines();
    let value = |line: Option<&str>, key: &str| {
        line.and_then(|line| line.strip_prefix(key))
            .map(str::to_owned)
            .ok_or_else(invalid)
    };
    let flag = |value: &str| match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(invalid()),
    };
    let launcher = flag(&value(lines.next(), "launcher=")?)?;
    let preload = flag(&value(lines.next(), "preload=")?)?;
    let shm = value(lines.next(), "shm=")?;
    let shm = if shm == "unavailable" {
        None
    } else {
        let (dev, ino) = shm.split_once(':').ok_or_else(invalid)?;
        Some((
            dev.parse().map_err(|_| invalid())?,
            ino.parse().map_err(|_| invalid())?,
        ))
    };
    let preload_32 = value(lines.next(), "preload32=")?;
    let preload_32 = if preload_32 == "absent" {
        None
    } else {
        Some(flag(&preload_32)?)
    };
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok(Probe {
        launcher,
        preload,
        shm,
        preload_32,
    })
}

pub fn diagnose(
    app: &str,
    launcher: &Path,
    preload: &Path,
    preload_32: Option<&Path>,
    shm: &Path,
) -> io::Result<()> {
    let host_shm = std::fs::metadata(shm)?;
    let output = Command::new("flatpak")
        .args(["run", "--command=sh", app, "-c"])
        .arg(
            r#"
            if [ -x "$1" ]; then echo launcher=yes; else echo launcher=no; fi
            if [ -r "$2" ]; then echo preload=yes; else echo preload=no; fi
            if [ -r "$3" ] && [ -w "$3" ]; then
                printf 'shm='
                stat -Lc '%d:%i' -- "$3" || exit 1
            else
                echo shm=unavailable
            fi
            if [ -z "$4" ]; then echo preload32=absent
            elif [ -r "$4" ]; then echo preload32=yes
            else echo preload32=no
            fi
            "#,
        )
        .arg("rustspeed-flatpak-probe")
        .arg(launcher)
        .arg(preload)
        .arg(shm)
        .arg(preload_32.unwrap_or_else(|| Path::new("")))
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Flatpak probe failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let probe = parse_probe(stdout)?;
    println!("  Flatpak app         : {app}");
    println!(
        "  [{}] Launcher access : {}",
        if probe.launcher { "OK" } else { "!!" },
        launcher.display()
    );
    println!(
        "  [{}] Preload access  : {}",
        if probe.preload { "OK" } else { "!!" },
        preload.display()
    );
    if let (Some(path), Some(readable)) = (preload_32, probe.preload_32) {
        println!(
            "  [{}] 32-bit access   : {}",
            if readable { "OK" } else { "!!" },
            path.display()
        );
    }
    match probe.shm {
        Some((dev, ino)) if (dev, ino) == (host_shm.dev(), host_shm.ino()) => {
            println!("  [OK] Shared memory  : same file as host")
        }
        Some(_) => println!(
            "  [!!] Shared memory  : sandbox sees a different file at {}",
            shm.display()
        ),
        None => println!(
            "  [!!] Shared memory  : sandbox cannot read and write {}",
            shm.display()
        ),
    }
    println!("  [--] These checks do not verify game paths or the nested UMU container.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flatpak_access_and_rejects_bad_results() {
        assert_eq!(
            parse_probe("launcher=yes\npreload=no\nshm=12:34\npreload32=absent\n").unwrap(),
            Probe {
                launcher: true,
                preload: false,
                shm: Some((12, 34)),
                preload_32: None,
            }
        );
        assert_eq!(
            parse_probe("launcher=no\npreload=yes\nshm=unavailable\npreload32=no\n")
                .unwrap()
                .shm,
            None
        );
        assert!(parse_probe("launcher=yes\npreload=yes\nshm=broken\npreload32=yes\n").is_err());
        assert!(parse_probe("launcher=yes\n").is_err());
    }
}
