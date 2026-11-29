#[cfg(all(unix, feature = "controller"))]
pub mod config;
#[cfg(all(unix, feature = "controller"))]
pub mod controller;
#[cfg(all(unix, feature = "controller"))]
pub mod hotkeys;
pub mod math;
#[cfg(unix)]
pub mod shm;

pub use math::{
    integrate_exponential_ramp, scale_timestamp, AttachedProcessSlot, SharedSpeedState,
    TimeSnapshot, MAX_PROCESS_SLOTS, MAX_SPEED, MIN_SPEED, RAMP_TAU_SECS, SHM_MAGIC, SHM_VERSION,
};
#[cfg(unix)]
pub use shm::{
    default_shm_path, ns_to_timespec, pid_is_alive, raw_clock_ns, self_pid_ns_ino, slot_is_alive,
    timespec_to_ns, ProcessSlotInfo, ShmHandle, Telemetry, CONTROLLER_HEARTBEAT_TIMEOUT_NS,
    SLOT_HEARTBEAT_TIMEOUT_NS,
};
