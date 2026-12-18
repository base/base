//! Process memory and CPU sampling.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::Serialize;

/// Interval between background memory samples.
pub const RSS_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Point-in-time resource usage of this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ProcessSample {
    /// Current resident memory in bytes: `phys_footprint` on macOS, `VmRSS` on Linux.
    pub rss_bytes: u64,
    /// Peak resident memory in bytes, from `getrusage`.
    pub peak_rss_bytes: u64,
    /// Cumulative user CPU time in microseconds.
    pub user_cpu_us: u64,
    /// Cumulative system CPU time in microseconds.
    pub sys_cpu_us: u64,
}

impl ProcessSample {
    /// Samples this process.
    pub fn now() -> Self {
        let usage = Self::rusage();
        Self {
            rss_bytes: Self::current_rss(),
            // macOS reports `ru_maxrss` in bytes, Linux in kilobytes.
            peak_rss_bytes: if cfg!(target_os = "macos") {
                usage.ru_maxrss as u64
            } else {
                usage.ru_maxrss as u64 * 1024
            },
            user_cpu_us: Self::micros(usage.ru_utime),
            sys_cpu_us: Self::micros(usage.ru_stime),
        }
    }

    fn rusage() -> libc::rusage {
        // SAFETY: `rusage` is plain old data, so all-zero bytes are a valid value.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid, writable `rusage` for the duration of the call.
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        usage
    }

    const fn micros(time: libc::timeval) -> u64 {
        time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64
    }

    #[cfg(target_os = "macos")]
    fn current_rss() -> u64 {
        // SAFETY: `rusage_info_v2` is plain old data, so all-zero bytes are a valid value.
        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a writable `rusage_info_v2`, matching the requested flavor, and
        // lives for the duration of the call.
        let status = unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V2,
                (&mut info as *mut libc::rusage_info_v2).cast(),
            )
        };
        if status == 0 { info.ri_phys_footprint } else { 0 }
    }

    #[cfg(not(target_os = "macos"))]
    fn current_rss() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    let kib = line.strip_prefix("VmRSS:")?.trim().strip_suffix("kB")?;
                    kib.trim().parse::<u64>().ok()
                })
            })
            .map_or(0, |kib| kib * 1024)
    }

    /// CPU time spent between `earlier` and `self`, in milliseconds: `(user, system)`.
    pub fn cpu_ms_since(&self, earlier: &Self) -> (f64, f64) {
        (
            self.user_cpu_us.saturating_sub(earlier.user_cpu_us) as f64 / 1e3,
            self.sys_cpu_us.saturating_sub(earlier.sys_cpu_us) as f64 / 1e3,
        )
    }
}

/// One background memory sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RssPoint {
    /// Milliseconds since the sampler started.
    pub elapsed_ms: u64,
    /// Current resident memory in bytes.
    pub rss_bytes: u64,
}

/// Samples resident memory every [`RSS_SAMPLE_INTERVAL`] on a background thread.
#[derive(Debug)]
pub struct RssSampler {
    stop: Arc<AtomicBool>,
    points: Arc<Mutex<Vec<RssPoint>>>,
    thread: Option<JoinHandle<()>>,
}

impl RssSampler {
    /// Starts sampling.
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let points = Arc::new(Mutex::new(Vec::new()));
        let thread = {
            let (stop, points) = (Arc::clone(&stop), Arc::clone(&points));
            std::thread::Builder::new()
                .name("validity-bench-rss".into())
                .spawn(move || {
                    let started = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        points.lock().push(RssPoint {
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            rss_bytes: ProcessSample::now().rss_bytes,
                        });
                        std::thread::park_timeout(RSS_SAMPLE_INTERVAL);
                    }
                })
                .expect("spawn RSS sampler")
        };
        Self { stop, points, thread: Some(thread) }
    }

    /// Stops sampling and returns every sample.
    pub fn finish(mut self) -> Vec<RssPoint> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        std::mem::take(&mut *self.points.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_report_live_memory_and_monotonic_cpu() {
        let first = ProcessSample::now();
        let buffer = vec![1u8; 64 << 20];
        let spin = (0..20_000_000u64).fold(0u64, |acc, value| acc.wrapping_add(value ^ acc));
        let second = ProcessSample::now();
        assert!(buffer.iter().all(|byte| *byte == 1));
        assert_ne!(spin, 1);
        assert!(second.rss_bytes >= 64 << 20, "rss {}", second.rss_bytes);
        assert!(second.peak_rss_bytes >= second.rss_bytes / 2);
        let (user, sys) = second.cpu_ms_since(&first);
        assert!(user + sys > 0.0);
    }
}
