//! Crash and disk-fault primitives the chaos driver uses, public for other tiger harnesses (such
//! as the CL differential fuzzer): finding and killing a node's processes, arming a `TIGER_FAULT`
//! store fault, and a small tmpfs datadir that a ballast file fills to a real `ENOSPC`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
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

    /// Kills the node on `datadir` with SIGKILL after `delay`, from another thread, so the kill
    /// lands inside whatever the node is doing then. With `term` it first sends SIGTERM now
    /// (SIGKILL then lands inside the shutdown). `before_kill` runs just before the SIGKILL, for
    /// the caller to mark the death as expected.
    pub fn kill_after(
        datadir: PathBuf,
        delay: Duration,
        term: bool,
        before_kill: impl FnOnce() + Send + 'static,
    ) -> thread::JoinHandle<()> {
        if term {
            Self::signal(&datadir, libc::SIGTERM);
        }
        thread::spawn(move || {
            thread::sleep(delay);
            before_kill();
            Self::signal(&datadir, libc::SIGKILL);
        })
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
