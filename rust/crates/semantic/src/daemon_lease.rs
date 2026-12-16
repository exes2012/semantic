//! Shared hub PID lease tracking and cross-platform process liveness checks for background daemons.

use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Default orphan grace period after the last hub lease disappears (seconds).
pub const DEFAULT_ORPHAN_GRACE_SECS: u64 = 120;
/// Periodic PID liveness sweep interval (10 seconds per lease contract).
pub const LEASE_SWEEP_INTERVAL: Duration = Duration::from_secs(10);

/// Resolves `SEMANTIC_DAEMON_ORPHAN_GRACE_SECS` (default 120s).
pub fn orphan_grace_from_env() -> Duration {
    let secs = std::env::var("SEMANTIC_DAEMON_ORPHAN_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_ORPHAN_GRACE_SECS);
    Duration::from_secs(secs)
}

/// True when an RPC error indicates the remote daemon predates the `"lease"` method.
pub(crate) fn is_unknown_method_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown method") || lower.contains("method not found")
}

/// Checks whether an OS process with `pid` is still alive.
#[cfg(windows)]
pub fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };

    if pid == 0 {
        return false;
    }

    // SAFETY: OpenProcess probes an external PID; handle is always closed before returning.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // ERROR_ACCESS_DENIED (5) indicates an existing protected/elevated process;
        // ERROR_INVALID_PARAMETER (87) indicates no process exists for `pid`.
        return std::io::Error::last_os_error().raw_os_error() == Some(5);
    }

    // SAFETY: `handle` is a valid process handle opened with SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION.
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    let alive = if wait == WAIT_OBJECT_0 {
        false
    } else {
        let mut exit_code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        ok != 0 && exit_code == STILL_ACTIVE as u32
    };

    // SAFETY: `handle` was non-null and has not been closed yet.
    unsafe {
        CloseHandle(handle);
    }
    alive
}

/// Checks whether an OS process with `pid` is still alive via POSIX `kill(pid, 0)`.
#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 performs only existence and permission checks without delivering a signal.
    let rc = unsafe { kill(pid_i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

/// Tracks active hub PID leases for a shared daemon and decides orphan shutdown eligibility.
#[derive(Debug, Default)]
pub struct DaemonLeaseSet {
    leases: HashSet<u32>,
    ever_leased: bool,
    empty_since: Option<Instant>,
}

impl DaemonLeaseSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `hub_pid` as an active lease holder and returns the live lease count.
    pub fn register(&mut self, hub_pid: u32, _now: Instant) -> usize {
        self.leases.insert(hub_pid);
        self.ever_leased = true;
        self.empty_since = None;
        self.leases.len()
    }

    /// Removes `hub_pid` from the active lease set and returns the remaining lease count.
    pub fn release(&mut self, hub_pid: u32, now: Instant) -> usize {
        self.leases.remove(&hub_pid);
        if self.ever_leased && self.leases.is_empty() && self.empty_since.is_none() {
            self.empty_since = Some(now);
        }
        self.leases.len()
    }

    /// Returns a snapshot of currently tracked hub PIDs (for lock-free OS liveness probing).
    pub fn pids(&self) -> Vec<u32> {
        self.leases.iter().copied().collect()
    }

    pub fn active_count(&self) -> usize {
        self.leases.len()
    }

    pub fn ever_leased(&self) -> bool {
        self.ever_leased
    }

    pub fn empty_since(&self) -> Option<Instant> {
        self.empty_since
    }

    /// Drops dead PIDs using `is_pid_alive` and starts the orphan grace timer if the set empties.
    pub fn drop_dead(&mut self, now: Instant) -> Vec<u32> {
        self.drop_dead_with(now, is_pid_alive)
    }

    /// Drops PIDs for which `is_alive(pid)` returns `false`, returning all removed PIDs.
    pub fn drop_dead_with<F>(&mut self, now: Instant, mut is_alive: F) -> Vec<u32>
    where
        F: FnMut(u32) -> bool,
    {
        let mut dropped = Vec::new();
        self.leases.retain(|&pid| {
            if is_alive(pid) {
                true
            } else {
                dropped.push(pid);
                false
            }
        });
        if self.ever_leased && self.leases.is_empty() && self.empty_since.is_none() {
            self.empty_since = Some(now);
        }
        dropped
    }

    /// True ONLY when this daemon has seen at least one lease, the live set has been empty for
    /// `>= grace`, no RPC is in flight, and no background build is active.
    pub fn should_shutdown_orphan(
        &self,
        now: Instant,
        grace: Duration,
        active_bg_builds: usize,
        in_flight: usize,
    ) -> bool {
        if !self.ever_leased || !self.leases.is_empty() {
            return false;
        }
        if active_bg_builds > 0 || in_flight > 0 {
            return false;
        }
        self.empty_since
            .is_some_and(|since| now.saturating_duration_since(since) >= grace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_pid_is_removed_and_grace_timer_controls_orphan_shutdown() {
        let t0 = Instant::now();
        let grace = Duration::from_secs(120);
        let mut set = DaemonLeaseSet::new();

        // Never-leased daemon stays on idle-TTL path and never triggers orphan shutdown.
        assert!(!set.ever_leased());
        assert!(!set.should_shutdown_orphan(t0 + Duration::from_secs(600), grace, 0, 0));

        assert_eq!(set.register(101, t0), 1);
        assert_eq!(set.register(101, t0), 1); // idempotent per PID
        assert_eq!(set.register(202, t0), 2);
        assert!(set.ever_leased());
        assert_eq!(set.empty_since(), None);

        // Explicit release of 101 leaves 202 active -> no shutdown.
        assert_eq!(set.release(101, t0 + Duration::from_secs(10)), 1);
        assert_eq!(set.empty_since(), None);

        // Sweep finds 202 dead -> drops it and starts grace timer at t_sweep.
        let t_sweep = t0 + Duration::from_secs(20);
        let dropped = set.drop_dead_with(t_sweep, |pid| pid != 202);
        assert_eq!(dropped, vec![202]);
        assert_eq!(set.active_count(), 0);
        assert_eq!(set.empty_since(), Some(t_sweep));

        // Before grace elapses -> must NOT shut down.
        assert!(!set.should_shutdown_orphan(t_sweep + Duration::from_secs(119), grace, 0, 0));

        // New lease cancels grace timer.
        assert_eq!(set.register(303, t_sweep + Duration::from_secs(50)), 1);
        assert_eq!(set.empty_since(), None);
        assert!(!set.should_shutdown_orphan(t_sweep + Duration::from_secs(200), grace, 0, 0));

        // Releasing 303 restarts grace timer; bg build or in-flight blocks shutdown even past grace.
        let t_rel = t_sweep + Duration::from_secs(60);
        assert_eq!(set.release(303, t_rel), 0);
        assert!(!set.should_shutdown_orphan(t_rel + Duration::from_secs(120), grace, 1, 0));
        assert!(!set.should_shutdown_orphan(t_rel + Duration::from_secs(120), grace, 0, 1));
        assert!(set.should_shutdown_orphan(t_rel + Duration::from_secs(120), grace, 0, 0));
    }

    #[test]
    fn real_process_liveness_distinguishes_live_and_exited_pids() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));

        let mut child = if cfg!(windows) {
            std::process::Command::new("cmd.exe")
                .args(["/C", "exit 0"])
                .spawn()
                .expect("spawn short-lived cmd")
        } else {
            std::process::Command::new("true")
                .spawn()
                .expect("spawn short-lived true")
        };
        let dead_pid = child.id();
        let _ = child.wait();
        assert!(
            !is_pid_alive(dead_pid),
            "exited child pid {dead_pid} must be reported dead"
        );
    }
}
