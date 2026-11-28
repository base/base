//! Crash and disk-fault primitives the chaos driver uses, public for other tiger harnesses (such
//! as the CL differential fuzzer): finding and killing a node's processes, arming a `TIGER_FAULT`
//! store fault, and a small tmpfs datadir that a ballast file fills to a real `ENOSPC`.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use base_diff_fuzz::Rng;

/// A node's processes, found by its datadir.
#[derive(Debug, Clone, Copy)]
pub struct NodeProcs;

impl NodeProcs {
    /// Processes other than this one whose command line has the `node` argument and `datadir`
    /// as an argument of its own.
    pub fn pids(datadir: &Path) -> Vec<i32> {
        let needle = datadir.to_string_lossy().into_owned();
        let me = std::process::id() as i32;
        let mut pids = Vec::new();
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
            if pid == me {
                continue;
            }
            let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else { continue };
            let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
            if args.contains(&needle.as_bytes()) && args.contains(&b"node".as_slice()) {
                pids.push(pid);
            }
        }
        pids
    }

    /// Sends `signal` (such as `libc::SIGKILL`) to the node on `datadir`.
    pub fn signal(datadir: &Path, signal: i32) {
        for pid in Self::pids(datadir) {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe { libc::kill(pid, signal) };
        }
    }

    /// Stops the node on `datadir` with SIGSTOP and reports where it stopped in a libmdbx
    /// commit. The caller kills it next, so the kill lands exactly there.
    pub fn freeze(datadir: &Path) -> KillPoint {
        let pids = Self::pids(datadir);
        for pid in &pids {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe { libc::kill(*pid, libc::SIGSTOP) };
        }
        // SIGSTOP lands asynchronously: wait until every thread is stopped (or gone).
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(200)
            && !pids.iter().all(|pid| KillPoint::stopped(*pid))
        {
            thread::sleep(Duration::from_micros(200));
        }
        pids.iter().fold(KillPoint::default(), |sum, pid| sum.add(KillPoint::of(*pid)))
    }

    /// Freezes and SIGKILLs the node on `datadir`, returning where the kill landed.
    pub fn kill(datadir: &Path) -> KillPoint {
        let point = Self::freeze(datadir);
        Self::signal(datadir, libc::SIGKILL);
        point
    }

    /// Kills the node on `datadir` with SIGKILL after `delay`, from another thread, so the kill
    /// lands inside whatever the node is doing then. With `term` it first sends SIGTERM now
    /// (SIGKILL then lands inside the shutdown). `before_kill` runs just before the SIGKILL, for
    /// the caller to mark the death as expected. The thread returns where the kill landed.
    pub fn kill_after(
        datadir: PathBuf,
        delay: Duration,
        term: bool,
        before_kill: impl FnOnce() + Send + 'static,
    ) -> thread::JoinHandle<KillPoint> {
        if term {
            Self::signal(&datadir, libc::SIGTERM);
        }
        thread::spawn(move || {
            thread::sleep(delay);
            before_kill();
            Self::kill(&datadir)
        })
    }

    /// Kills the node on `datadir` inside the page-write phase of a persistence commit: waits up
    /// to `timeout` for tiger's parallel libmdbx page writers to start (a `persistence` thread
    /// beyond the first; they live only while a commit writes its dirty pages, before the sync
    /// and the meta page), sleeps `delay` into the phase, and kills it there. Without a phase in
    /// time it kills it anyway. `before_kill` as in [`Self::kill_after`].
    pub fn kill_in_page_writes(
        datadir: PathBuf,
        timeout: Duration,
        delay: Duration,
        before_kill: impl FnOnce() + Send + 'static,
    ) -> thread::JoinHandle<KillPoint> {
        thread::spawn(move || {
            let started = Instant::now();
            let pids = Self::pids(&datadir);
            // Thread names by task directory: only new threads' names are read, so a poll
            // takes microseconds and catches short commits.
            let mut names: HashMap<PathBuf, bool> = HashMap::new();
            while started.elapsed() < timeout {
                let mut persistence = 0;
                for pid in &pids {
                    for task in KillPoint::tasks(*pid) {
                        let named = *names
                            .entry(task)
                            .or_insert_with_key(|task| KillPoint::comm(task) == "persistence");
                        persistence += usize::from(named);
                    }
                }
                if persistence > 1 {
                    break;
                }
                thread::sleep(Duration::from_micros(20));
            }
            thread::sleep(delay);
            before_kill();
            Self::kill(&datadir)
        })
    }
}

/// Where a kill landed in a libmdbx commit: what the stopped node's threads were doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KillPoint {
    /// Threads inside a `pwrite` or `pwritev` to libmdbx's data file (`mdbx.dat`).
    pub page_writes: usize,
    /// `persistence` threads beyond the first: tiger's parallel commit page writers, which a
    /// persistence commit starts for its page-write phase and joins before the sync.
    pub page_writers: usize,
}

impl KillPoint {
    /// Whether the kill landed while a commit wrote its pages from several threads.
    pub const fn in_parallel_page_writes(&self) -> bool {
        self.page_writers > 0 || self.page_writes > 1
    }

    const fn add(self, other: Self) -> Self {
        Self {
            page_writes: self.page_writes + other.page_writes,
            page_writers: self.page_writers + other.page_writers,
        }
    }

    fn tasks(pid: i32) -> Vec<PathBuf> {
        fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect()
    }

    fn comm(task: &Path) -> String {
        fs::read_to_string(task.join("comm")).unwrap_or_default().trim_end().to_owned()
    }

    /// Whether every thread of `pid` is stopped.
    fn stopped(pid: i32) -> bool {
        Self::tasks(pid).iter().all(|task| {
            fs::read_to_string(task.join("stat")).map_or(true, |stat| {
                // The state follows the parenthesized command name.
                stat.rsplit_once(") ").is_none_or(|(_, rest)| {
                    rest.starts_with('T') || rest.starts_with('t') || rest.starts_with('Z')
                })
            })
        })
    }

    /// What the threads of the stopped process `pid` are doing.
    fn of(pid: i32) -> Self {
        let mut point = Self::default();
        let mut persistence = 0usize;
        for task in Self::tasks(pid) {
            if Self::comm(&task) == "persistence" {
                persistence += 1;
            }
            let Ok(syscall) = fs::read_to_string(task.join("syscall")) else { continue };
            let mut fields = syscall.split_whitespace();
            // pwrite64, pwritev and pwritev2 on x86-64; the first argument is the descriptor.
            if !matches!(fields.next(), Some("18" | "296" | "328")) {
                continue;
            }
            let Some(fd) = fields.next().and_then(|f| i64::from_str_radix(f.trim_start_matches("0x"), 16).ok())
            else {
                continue;
            };
            if fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                .is_ok_and(|target| target.file_name().is_some_and(|n| n == "mdbx.dat"))
            {
                point.page_writes += 1;
            }
        }
        point.page_writers = persistence.saturating_sub(1);
        point
    }
}

/// `TIGER_FAULT` store faults (see `tiger/store/src/fault.rs` for the modes).
#[derive(Debug, Clone, Copy)]
pub struct StoreFault;

impl StoreFault {
    /// Every mode tiger's fault layer supports.
    pub const MODES: [&'static str; 5] = ["torn", "lose_unsynced", "enospc", "eio", "fsync_eio"];

    /// A random `TIGER_FAULT` value in one of `modes`: the crash or first failure lands at a
    /// write between 1 and 40, 300, 2,000 or 8,000 counted store writes after the process starts.
    pub fn random(rng: &mut Rng, modes: &[String]) -> String {
        let mode = rng.pick(modes).clone();
        let limit = *rng.pick(&[40u64, 300, 2_000, 8_000]);
        let writes = rng.range(1, limit);
        let seed = rng.next_u64() % 1_000_000;
        let mut spec = format!("seed={seed},crash_after_writes={writes},mode={mode}");
        if mode == "enospc" || mode == "eio" {
            let count = *rng.pick(&[1u64, 1, 2, 6, 30]);
            spec.push_str(&format!(",fail_writes={count}"));
        }
        spec
    }

    /// Whether `spec`'s mode keeps the process running with failing writes or fsyncs, so disk
    /// errors are expected from the node instead of a crash.
    pub fn fails_without_crash(spec: &str) -> bool {
        ["mode=enospc", "mode=eio", "mode=fsync_eio"].iter().any(|m| spec.contains(m))
    }
}

/// A datadir on a tmpfs of its own (needs passwordless `sudo`), filled with a ballast file for
/// real `ENOSPC` on every write path.
#[derive(Debug, Clone, Copy)]
pub struct SmallDisk;

impl SmallDisk {
    /// The ballast's file name inside the datadir.
    pub const BALLAST: &'static str = "ballast";

    /// Mounts a 256-megabyte tmpfs on `dir` (which must exist) owned by this user. Returns
    /// whether it worked.
    pub fn mount(dir: &Path) -> io::Result<bool> {
        let mount = Command::new("sudo")
            .args(["-n", "mount", "-t", "tmpfs", "-o", "size=256m", "tmpfs"])
            .arg(dir)
            .status()?;
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let chown =
            Command::new("sudo").args(["-n", "chown", &uid.to_string()]).arg(dir).status()?;
        Ok(mount.success() && chown.success())
    }

    /// Unmounts `dir`; `lazy` detaches a mount that is still busy (left by a run that died).
    pub fn unmount(dir: &Path, lazy: bool) {
        let flags: &[&str] = if lazy { &["-n", "umount", "-l"] } else { &["-n", "umount"] };
        let _ = Command::new("sudo").args(flags).arg(dir).status();
    }

    /// Fills the file system of `dir` with a ballast file, leaving `leave` bytes free. Returns
    /// the bytes that were available and whether the ballast was written.
    pub fn fill(dir: &Path, leave: u64) -> io::Result<(u64, bool)> {
        let output = Command::new("df").args(["--output=avail", "-B1"]).arg(dir).output()?;
        let avail: u64 = String::from_utf8_lossy(&output.stdout)
            .lines()
            .nth(1)
            .and_then(|l| l.trim().parse().ok())
            .unwrap_or(0);
        let status = Command::new("fallocate")
            .args(["-l", &avail.saturating_sub(leave).max(4096).to_string()])
            .arg(dir.join(Self::BALLAST))
            .status()?;
        Ok((avail, status.success()))
    }

    /// Removes the ballast.
    pub fn release(dir: &Path) {
        let _ = fs::remove_file(dir.join(Self::BALLAST));
    }
}
