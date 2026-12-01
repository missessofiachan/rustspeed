use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;

use evdev::{Device, InputEventKind, Key};

use crate::config::HotkeyBindings;

pub const SPEED_PRESETS: &[(&str, f64, &str)] = &[
    ("0.5x", 0.5, "Num1"),
    ("1.0x", 1.0, "Num2"),
    ("2.0x", 2.0, "Num3"),
    ("3.0x", 3.0, "Num4"),
    ("5.0x", 5.0, "Num5"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    Toggle,
    SpeedUp,
    SpeedDown,
    Preset(usize),
    HoldTurboDown,
    HoldTurboUp,
    HoldSlowMoDown,
    HoldSlowMoUp,
    /// `code` to bind, or `0` when cleared via Backspace/Delete.
    CapturedKey(u16),
    /// User pressed `Esc` while capturing to cancel rebinding without modifying the binding.
    CancelCapture,
}

pub struct HotkeyListener {
    pub device_count: Arc<AtomicUsize>,
    pub permission_denied: bool,
    pub bindings: Arc<RwLock<HotkeyBindings>>,
    pub capture_mode: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    wake_fd: RawFd,
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if self.wake_fd >= 0 {
            let val: u64 = 1;
            unsafe {
                libc::write(
                    self.wake_fd,
                    &val as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                );
                libc::close(self.wake_fd);
            }
        }
    }
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn is_supported_input_device(dev: &Device) -> bool {
    let Some(keys) = dev.supported_keys() else {
        return false;
    };
    keys.contains(Key::KEY_F5)
        || keys.contains(Key::KEY_KPPLUS)
        || keys.contains(Key::KEY_A)
        || keys.contains(Key::KEY_F13)
        || keys.contains(Key::KEY_F14)
        || keys.contains(Key::KEY_F15)
        || keys.contains(Key::KEY_F16)
        || keys.contains(Key::KEY_F17)
        || keys.contains(Key::KEY_F18)
        || keys.contains(Key::KEY_F19)
        || keys.contains(Key::KEY_F20)
        || keys.contains(Key::KEY_F21)
        || keys.contains(Key::KEY_F22)
        || keys.contains(Key::KEY_F23)
        || keys.contains(Key::KEY_F24)
        || keys.contains(Key::BTN_SIDE)
        || keys.contains(Key::BTN_EXTRA)
        || keys.contains(Key::BTN_SOUTH)
        || keys.contains(Key::BTN_MODE)
        || keys.contains(Key::BTN_GEAR_DOWN)
        || keys.contains(Key::BTN_GEAR_UP)
        || keys.contains(Key::BTN_TRIGGER_HAPPY1)
        || keys.contains(Key::BTN_TRIGGER_HAPPY2)
        || keys.contains(Key::BTN_TRIGGER_HAPPY3)
        || keys.contains(Key::BTN_TRIGGER_HAPPY4)
}

pub fn map_key_down(key: Key, bindings: &HotkeyBindings) -> Option<HotkeyEvent> {
    let code = key.code();
    if code == 0 {
        return None;
    }
    if bindings.hold_turbo_code != 0 && code == bindings.hold_turbo_code {
        return Some(HotkeyEvent::HoldTurboDown);
    }
    if bindings.hold_slowmo_code != 0 && code == bindings.hold_slowmo_code {
        return Some(HotkeyEvent::HoldSlowMoDown);
    }
    if bindings.toggle_code != 0 && code == bindings.toggle_code {
        return Some(HotkeyEvent::Toggle);
    }
    if bindings.speed_up_code != 0 && code == bindings.speed_up_code {
        return Some(HotkeyEvent::SpeedUp);
    }
    if bindings.speed_down_code != 0 && code == bindings.speed_down_code {
        return Some(HotkeyEvent::SpeedDown);
    }
    if bindings.enable_numpad {
        match key {
            Key::KEY_KPASTERISK => return Some(HotkeyEvent::Toggle),
            Key::KEY_KPPLUS => return Some(HotkeyEvent::SpeedUp),
            Key::KEY_KPMINUS => return Some(HotkeyEvent::SpeedDown),
            Key::KEY_KP1 => return Some(HotkeyEvent::Preset(0)),
            Key::KEY_KP2 => return Some(HotkeyEvent::Preset(1)),
            Key::KEY_KP3 => return Some(HotkeyEvent::Preset(2)),
            Key::KEY_KP4 => return Some(HotkeyEvent::Preset(3)),
            Key::KEY_KP5 => return Some(HotkeyEvent::Preset(4)),
            _ => {}
        }
    }
    None
}

pub fn map_key_up(key: Key, bindings: &HotkeyBindings) -> Option<HotkeyEvent> {
    let code = key.code();
    if code == 0 {
        return None;
    }
    if bindings.hold_turbo_code != 0 && code == bindings.hold_turbo_code {
        return Some(HotkeyEvent::HoldTurboUp);
    }
    if bindings.hold_slowmo_code != 0 && code == bindings.hold_slowmo_code {
        return Some(HotkeyEvent::HoldSlowMoUp);
    }
    None
}

fn scan_new_devices(devices: &mut Vec<(PathBuf, Device)>, known_paths: &mut HashSet<PathBuf>) {
    for (path, dev) in evdev::enumerate() {
        if known_paths.contains(&path) {
            continue;
        }
        if is_supported_input_device(&dev) {
            set_nonblocking(dev.as_raw_fd());
            known_paths.insert(path.clone());
            devices.push((path, dev));
        }
    }
}

fn setup_input_inotify() -> RawFd {
    unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        if fd < 0 {
            return -1;
        }
        if let Ok(c_dir) = CString::new("/dev/input") {
            let wd = libc::inotify_add_watch(fd, c_dir.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB);
            if wd < 0 {
                libc::close(fd);
                return -1;
            }
        }
        fd
    }
}

fn drain_fd(fd: RawFd) {
    let mut buf = [0u8; 512];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

impl HotkeyListener {
    /// Start an event-driven `poll()` + `inotify` global hotkey listener.
    pub fn start<F>(initial_bindings: HotkeyBindings, mut on_event: F) -> Self
    where
        F: FnMut(HotkeyEvent) + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let bindings = Arc::new(RwLock::new(initial_bindings));
        let capture_mode = Arc::new(AtomicBool::new(false));
        let device_count = Arc::new(AtomicUsize::new(0));

        let mut known_paths = HashSet::new();
        let mut devices: Vec<(PathBuf, Device)> = Vec::new();
        scan_new_devices(&mut devices, &mut known_paths);

        let has_input_dir_access = !devices.is_empty()
            || std::fs::read_dir("/dev/input")
                .ok()
                .and_then(|mut d| {
                    d.find(|e| {
                        e.as_ref()
                            .ok()
                            .and_then(|e| e.file_name().into_string().ok())
                            .map(|n| n.starts_with("event"))
                            .unwrap_or(false)
                    })
                })
                .and_then(|res| res.ok())
                .and_then(|entry| std::fs::File::open(entry.path()).ok())
                .is_some();

        if !has_input_dir_access && devices.is_empty() {
            return Self {
                device_count,
                permission_denied: true,
                bindings,
                capture_mode,
                stop_flag,
                wake_fd: -1,
            };
        }

        device_count.store(devices.len(), Ordering::Release);

        let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let wake_fd_thread = if wake_fd >= 0 {
            unsafe { libc::fcntl(wake_fd, libc::F_DUPFD_CLOEXEC, 0) }
        } else {
            -1
        };

        let stop_clone = Arc::clone(&stop_flag);
        let bindings_clone = Arc::clone(&bindings);
        let capture_clone = Arc::clone(&capture_mode);
        let dev_count_clone = Arc::clone(&device_count);

        thread::spawn(move || {
            let inotify_fd = setup_input_inotify();
            let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(16);
            let mut pending_acl_rescan = false;
            let mut active_hold_turbo = false;
            let mut active_hold_slowmo = false;

            while !stop_clone.load(Ordering::Acquire) {
                pollfds.clear();
                if wake_fd_thread >= 0 {
                    pollfds.push(libc::pollfd {
                        fd: wake_fd_thread,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let inotify_idx = if inotify_fd >= 0 {
                    let idx = pollfds.len();
                    pollfds.push(libc::pollfd {
                        fd: inotify_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    Some(idx)
                } else {
                    None
                };

                let dev_base_idx = pollfds.len();
                for (_path, dev) in &devices {
                    pollfds.push(libc::pollfd {
                        fd: dev.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }

                let timeout_ms = if pending_acl_rescan {
                    150
                } else if inotify_fd >= 0 {
                    -1
                } else {
                    2000
                };
                let ready = unsafe {
                    libc::poll(
                        pollfds.as_mut_ptr(),
                        pollfds.len() as libc::nfds_t,
                        timeout_ms,
                    )
                };
                if stop_clone.load(Ordering::Acquire) {
                    break;
                }
                if ready < 0 {
                    continue;
                }

                let mut need_rescan = ready == 0 && (inotify_fd < 0 || pending_acl_rescan);
                if ready == 0 && pending_acl_rescan {
                    pending_acl_rescan = false;
                }
                if let Some(idx) = inotify_idx {
                    if (pollfds[idx].revents & libc::POLLIN) != 0 {
                        drain_fd(inotify_fd);
                        need_rescan = true;
                        pending_acl_rescan = true;
                    }
                }

                let mut dead_indices: Vec<usize> = Vec::new();
                for (i, (_path, dev)) in devices.iter_mut().enumerate() {
                    let revents = pollfds[dev_base_idx + i].revents;
                    if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        dead_indices.push(i);
                        continue;
                    }
                    if (revents & libc::POLLIN) == 0 {
                        continue;
                    }

                    match dev.fetch_events() {
                        Ok(events) => {
                            for ev in events {
                                let val = ev.value();
                                if val != 0 && val != 1 {
                                    continue;
                                }
                                if let InputEventKind::Key(key) = ev.kind() {
                                    if val == 1 && capture_clone.load(Ordering::Acquire) {
                                        if matches!(key, Key::BTN_LEFT | Key::BTN_RIGHT) {
                                            continue;
                                        }
                                        capture_clone.store(false, Ordering::Release);
                                        if key == Key::KEY_ESC {
                                            on_event(HotkeyEvent::CancelCapture);
                                        } else if matches!(
                                            key,
                                            Key::KEY_BACKSPACE | Key::KEY_DELETE
                                        ) {
                                            on_event(HotkeyEvent::CapturedKey(0));
                                        } else {
                                            on_event(HotkeyEvent::CapturedKey(key.code()));
                                        }
                                    } else if let Ok(b) = bindings_clone.read() {
                                        let mapped = if val == 1 {
                                            map_key_down(key, &b)
                                        } else {
                                            map_key_up(key, &b)
                                        };
                                        if let Some(action) = mapped {
                                            match action {
                                                HotkeyEvent::HoldTurboDown => {
                                                    active_hold_turbo = true;
                                                }
                                                HotkeyEvent::HoldTurboUp => {
                                                    active_hold_turbo = false;
                                                }
                                                HotkeyEvent::HoldSlowMoDown => {
                                                    active_hold_slowmo = true;
                                                }
                                                HotkeyEvent::HoldSlowMoUp => {
                                                    active_hold_slowmo = false;
                                                }
                                                _ => {}
                                            }
                                            on_event(action);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
                            dead_indices.push(i);
                        }
                        Err(_) => {}
                    }
                }

                if !dead_indices.is_empty() {
                    for &idx in dead_indices.iter().rev() {
                        let (path, _) = devices.swap_remove(idx);
                        known_paths.remove(&path);
                    }
                    dev_count_clone.store(devices.len(), Ordering::Release);
                    // Release any held Turbo/SlowMo state if the input device disconnected mid-hold
                    if active_hold_turbo {
                        active_hold_turbo = false;
                        on_event(HotkeyEvent::HoldTurboUp);
                    }
                    if active_hold_slowmo {
                        active_hold_slowmo = false;
                        on_event(HotkeyEvent::HoldSlowMoUp);
                    }
                }

                if need_rescan {
                    scan_new_devices(&mut devices, &mut known_paths);
                    dev_count_clone.store(devices.len(), Ordering::Release);
                }
            }

            if inotify_fd >= 0 {
                unsafe { libc::close(inotify_fd) };
            }
            if wake_fd_thread >= 0 {
                unsafe { libc::close(wake_fd_thread) };
            }
        });

        Self {
            device_count,
            permission_denied: false,
            bindings,
            capture_mode,
            stop_flag,
            wake_fd,
        }
    }

    pub fn update_bindings(&self, new_bindings: HotkeyBindings) {
        if let Ok(mut b) = self.bindings.write() {
            *b = new_bindings;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_shortcuts_can_be_disabled_without_breaking_explicit_bindings() {
        let mut b = HotkeyBindings::default();
        assert_eq!(map_key_down(Key::KEY_KP1, &b), Some(HotkeyEvent::Preset(0)));
        assert_eq!(
            map_key_down(Key::KEY_KPASTERISK, &b),
            Some(HotkeyEvent::Toggle)
        );

        b.enable_numpad = false;
        assert_eq!(map_key_down(Key::KEY_KP1, &b), None);
        assert_eq!(map_key_down(Key::KEY_KPASTERISK, &b), None);

        // Explicit binding to a numpad key still works when generic numpad shortcuts are off
        b.toggle_code = Key::KEY_KPASTERISK.code();
        assert_eq!(
            map_key_down(Key::KEY_KPASTERISK, &b),
            Some(HotkeyEvent::Toggle)
        );
    }

    #[test]
    fn maps_steam_paddles_and_f13_f14_bindings() {
        let mut b = HotkeyBindings {
            hold_slowmo_code: Key::BTN_GEAR_DOWN.code(),
            hold_turbo_code: Key::BTN_GEAR_UP.code(),
            toggle_code: Key::BTN_TRIGGER_HAPPY1.code(),
            ..Default::default()
        };

        assert_eq!(
            map_key_down(Key::BTN_GEAR_DOWN, &b),
            Some(HotkeyEvent::HoldSlowMoDown)
        );
        assert_eq!(
            map_key_up(Key::BTN_GEAR_DOWN, &b),
            Some(HotkeyEvent::HoldSlowMoUp)
        );
        assert_eq!(
            map_key_down(Key::BTN_GEAR_UP, &b),
            Some(HotkeyEvent::HoldTurboDown)
        );
        assert_eq!(
            map_key_up(Key::BTN_GEAR_UP, &b),
            Some(HotkeyEvent::HoldTurboUp)
        );
        assert_eq!(
            map_key_down(Key::BTN_TRIGGER_HAPPY1, &b),
            Some(HotkeyEvent::Toggle)
        );

        b.apply_steam_paddle_preset();
        assert_eq!(
            map_key_down(Key::KEY_F13, &b),
            Some(HotkeyEvent::HoldSlowMoDown)
        );
        assert_eq!(
            map_key_up(Key::KEY_F13, &b),
            Some(HotkeyEvent::HoldSlowMoUp)
        );
        assert_eq!(
            map_key_down(Key::KEY_F14, &b),
            Some(HotkeyEvent::HoldTurboDown)
        );
        assert_eq!(map_key_up(Key::KEY_F14, &b), Some(HotkeyEvent::HoldTurboUp));
    }
}
