//! An injected delay on every flat state read that reaches the datadir (`TIGER_READ_LATENCY`),
//! for measuring how block execution would fare on a slower or remote state store.
//!
//! `TIGER_READ_LATENCY=<n>[ns|us|ms]` (a bare number is microseconds) makes each account, storage
//! slot and bytecode read that misses the in-memory layers and goes to the datadir sleep that
//! long before it reads, and counts it. Trie node reads (state roots, proofs) are not delayed.
//! `TIGER_READ_LATENCY=0` counts without delaying. Unset, nothing is counted or delayed: the
//! check is one load of an initialized `OnceLock`.

use std::{
    cell::Cell,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// The injected read latency and its counters (see the module docs).
#[derive(Debug)]
pub struct ReadLatency;

static LATENCY: OnceLock<Option<Duration>> = OnceLock::new();
static READS: AtomicU64 = AtomicU64::new(0);
static WAITED_NANOS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static THREAD_READS: Cell<u64> = const { Cell::new(0) };
    static SLACK_SET: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "C" {
    fn prctl(option: i32, ...) -> i32;
}

/// `PR_SET_TIMERSLACK`: how late the kernel may wake this thread from a sleep (default 50 µs).
const PR_SET_TIMERSLACK: i32 = 29;

impl ReadLatency {
    /// The configured latency, `None` when `TIGER_READ_LATENCY` is unset.
    pub fn configured() -> Option<Duration> {
        *LATENCY.get_or_init(|| {
            let value = std::env::var("TIGER_READ_LATENCY").ok()?;
            let parsed = Self::parse(&value);
            assert!(parsed.is_some(), "TIGER_READ_LATENCY={value}: expected a duration such as 200us or 1ms");
            parsed
        })
    }

    fn parse(value: &str) -> Option<Duration> {
        let value = value.trim();
        let (number, unit) = value.find(|c: char| !c.is_ascii_digit()).map_or((value, "us"), |at| value.split_at(at));
        let number: u64 = number.parse().ok()?;
        match unit {
            "ns" => Some(Duration::from_nanos(number)),
            "us" | "µs" => Some(Duration::from_micros(number)),
            "ms" => Some(Duration::from_millis(number)),
            _ => None,
        }
    }

    /// Delays and counts one datadir read when `TIGER_READ_LATENCY` is set.
    #[inline]
    pub fn wait() {
        if let Some(latency) = Self::configured() {
            Self::wait_slow(latency);
        }
    }

    #[cold]
    fn wait_slow(latency: Duration) {
        READS.fetch_add(1, Ordering::Relaxed);
        THREAD_READS.with(|reads| reads.set(reads.get() + 1));
        if latency.is_zero() {
            return;
        }
        if !SLACK_SET.with(Cell::get) {
            // SAFETY: PR_SET_TIMERSLACK takes one unsigned long and only changes this thread's
            // timer slack, so sleeps of tens of microseconds wake on time.
            unsafe { prctl(PR_SET_TIMERSLACK, 1u64) };
            SLACK_SET.with(|set| set.set(true));
        }
        let started = Instant::now();
        std::thread::sleep(latency);
        WAITED_NANOS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Datadir reads counted so far, on every thread.
    pub fn reads() -> u64 {
        READS.load(Ordering::Relaxed)
    }

    /// Datadir reads counted so far on this thread.
    pub fn thread_reads() -> u64 {
        THREAD_READS.with(Cell::get)
    }

    /// Time actually spent in the injected delays so far, on every thread.
    pub fn waited() -> Duration {
        Duration::from_nanos(WAITED_NANOS.load(Ordering::Relaxed))
    }
}
