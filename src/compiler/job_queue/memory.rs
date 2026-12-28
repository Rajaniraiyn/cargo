//! Starts fewer jobs at once while the machine is low on memory.
//!
//! The number of cores says nothing about how many compilers fit into memory. If they don't,
//! then the system swaps, which is much slower than waiting, or stops programs.
//!
//! A new job has to wait while less than [`MIN_FREE`] is available. As a compiler needs a while
//! until it uses its memory, [`NEW_JOB`] is set aside for each one that was just started. One job
//! can always run, so a build finishes regardless of what else uses memory.

use std::time::{Duration, Instant};

use tracing::debug;

use super::JobId;
use crate::util::{GlobalContext, fork};

const MIB: u64 = 1024 * 1024;
const MIN_FREE: u64 = 768 * MIB;
const NEW_JOB: u64 = 200 * MIB;
/// How long a job counts as new.
const NEW: Duration = Duration::from_secs(4);

pub struct MemoryWatch {
    enabled: bool,
    new_jobs: Vec<(JobId, Instant)>,
    /// Whether a job was held back the last time.
    pub is_waiting: bool,
    /// How many more times to pretend that there is no memory, for tests.
    pretend_low: usize,
}

impl MemoryWatch {
    /// `fork.watch-memory = false` turns this off.
    pub fn new(gctx: &GlobalContext) -> MemoryWatch {
        MemoryWatch {
            enabled: fork::enabled(gctx, "watch-memory"),
            new_jobs: Vec::new(),
            is_waiting: false,
            pretend_low: gctx
                .get_env("__CARGO_TEST_LOW_MEMORY_CHECKS")
                .ok()
                .filter(|_| cfg!(debug_assertions))
                .and_then(|count| count.parse().ok())
                .unwrap_or(0),
        }
    }

    pub fn started(&mut self, id: JobId) {
        if self.enabled {
            self.new_jobs.push((id, Instant::now()));
        }
    }

    /// Whether another job can be started, besides the `active` ones.
    pub fn has_room(&mut self, active: usize, is_active: impl Fn(JobId) -> bool) -> bool {
        self.is_waiting = false;
        if !self.enabled || active == 0 {
            return true;
        }
        self.new_jobs
            .retain(|(id, start)| start.elapsed() < NEW && is_active(*id));
        let Some(available) = available() else {
            return true;
        };
        let needed = MIN_FREE + NEW_JOB * self.new_jobs.len() as u64;
        let has_room = self.pretend_low == 0 && available >= needed;
        self.pretend_low = self.pretend_low.saturating_sub(1);
        if !has_room {
            debug!(
                "{active} jobs are enough with {} MiB available",
                available / MIB
            );
        }
        self.is_waiting = !has_room;
        has_room
    }
}

/// Memory in bytes that programs can still get without swapping.
#[cfg(windows)]
fn available() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: All zeros are valid for this type, and its length is set as required.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of_val(&status) as u32;
        // Allocations fail when the page file is full, even if there is unused memory.
        (GlobalMemoryStatusEx(&mut status) != 0)
            .then(|| status.ullAvailPhys.min(status.ullAvailPageFile))
    }
}

#[cfg(target_os = "linux")]
fn available() -> Option<u64> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// macOS compresses memory, and has no number that means the same.
#[cfg(not(any(windows, target_os = "linux")))]
fn available() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo() {
        let text = "MemTotal:       16000000 kB\nMemFree:  1 kB\nMemAvailable:    2048 kB\n";
        assert_eq!(parse_meminfo(text), Some(2 * MIB));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn asks_the_system() {
        assert!(available().unwrap() > MIB);
    }

    #[test]
    fn one_job_always_runs() {
        let mut watch = MemoryWatch {
            enabled: true,
            new_jobs: vec![(JobId(0), Instant::now()); 1_000_000],
            is_waiting: false,
            pretend_low: 0,
        };
        assert!(watch.has_room(0, |_| true));
        #[cfg(any(windows, target_os = "linux"))]
        assert!(!watch.has_room(1, |_| true));
        // Finished jobs don't count.
        watch.has_room(1, |_| false);
        assert!(watch.new_jobs.is_empty());
    }
}
