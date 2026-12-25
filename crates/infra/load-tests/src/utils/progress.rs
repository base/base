use std::{fmt::Debug, future::Future, time::Duration};

use indicatif::{ProgressBar, ProgressStyle};
use tokio::time::Instant;

use super::{BaselineError, Result};

/// Progress bars and settlement polling shared by setup, funding, and teardown phases.
#[derive(Debug, Clone, Copy)]
pub struct SetupProgress;

impl SetupProgress {
    /// How long [`Self::await_settled`] polls before giving up.
    pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

    /// Delay before each [`Self::await_settled`] polling pass.
    pub const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(500);

    /// Applies the setup progress style and `prefix` to `pb`.
    pub fn styled(pb: ProgressBar, prefix: &str) -> ProgressBar {
        pb.set_style(
            ProgressStyle::with_template("{prefix} [{bar:40.cyan/blue}] {pos}/{len} ({eta})")
                .expect("valid template")
                .progress_chars("█▓░"),
        );
        pb.set_prefix(prefix.to_string());
        pb
    }

    /// Polls `pending` until `is_settled` holds for every item, for up to [`Self::SETTLE_TIMEOUT`].
    ///
    /// Each pass sleeps [`Self::SETTLE_POLL_INTERVAL`], then checks the remaining items in order,
    /// removing settled ones and advancing `pb` for each. `is_settled` logs its own successes and
    /// check failures. Items still pending at the timeout stay in `pending`, and the error reads
    /// `"{count} {unsettled} within timeout; sample: [..]"` with up to three items.
    pub async fn await_settled<T, F, Fut>(
        pending: &mut Vec<T>,
        pb: &ProgressBar,
        unsettled: &str,
        mut is_settled: F,
    ) -> Result<()>
    where
        T: Copy + Debug,
        F: FnMut(T) -> Fut,
        Fut: Future<Output = bool>,
    {
        let start = Instant::now();
        while !pending.is_empty() && start.elapsed() < Self::SETTLE_TIMEOUT {
            tokio::time::sleep(Self::SETTLE_POLL_INTERVAL).await;

            let mut still_pending = Vec::new();
            for item in pending.drain(..) {
                if is_settled(item).await {
                    pb.inc(1);
                } else {
                    still_pending.push(item);
                }
            }
            *pending = still_pending;
        }

        if pending.is_empty() {
            return Ok(());
        }
        let sample: Vec<_> = pending.iter().take(3).copied().collect();
        Err(BaselineError::Transaction(format!(
            "{} {unsettled} within timeout; sample: {sample:?}",
            pending.len(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn await_settled_rechecks_unsettled_items_until_timeout() {
        let pb = ProgressBar::hidden();
        let mut pending = vec![1u32, 2, 3, 4, 5, 6];
        let mut checked = Vec::new();
        let start = Instant::now();
        // Item 1 settles on its first check and item 2 on its second; the rest never settle.
        let err = SetupProgress::await_settled(&mut pending, &pb, "items did not settle", |item| {
            let settled = item == 1 || (item == 2 && checked.contains(&2));
            checked.push(item);
            async move { settled }
        })
        .await
        .unwrap_err();

        assert!(start.elapsed() >= SetupProgress::SETTLE_TIMEOUT);
        assert_eq!(&checked[..11], &[1, 2, 3, 4, 5, 6, 2, 3, 4, 5, 6]);
        assert!(checked[11..].iter().all(|item| *item > 2));
        assert_eq!(pb.position(), 2);
        assert_eq!(pending, vec![3, 4, 5, 6]);
        let expected = "4 items did not settle within timeout; sample: [3, 4, 5]";
        assert_eq!(err.to_string(), BaselineError::Transaction(expected.into()).to_string());
    }
}
