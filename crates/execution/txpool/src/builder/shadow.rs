//! Shadow mode on the builder RPC: the node's pool answers each insert, the new mempool gets
//! the same transactions, and the two answers are compared.

use core::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use alloy_primitives::{Bytes, keccak256};
use base_mempool_actor::{Mempool, Verdict};
use base_mempool_check::Submission;
use jsonrpsee::types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE};
use tracing::warn;

use crate::{
    BasePooledTransaction, ValidatedTransaction, ValidatedTransactionExtensions,
    is_already_imported_rejection,
};

base_metrics::define_metrics! {
    mempool,
    struct = ShadowMetrics,
    #[describe("Builder submissions in shadow mode, by the answer of the node's own pool and the mempool's")]
    #[label(name = "old", default = ["accepted", "rejected"])]
    #[label(name = "new", default = ["held", "not_now", "final"])]
    shadow_verdicts: counter,
}

/// Transactions the node's pool answers, to submit to the mempool as well.
#[derive(Debug)]
pub struct ShadowBatch {
    mempool: Mempool,
    submissions: Vec<Submission>,
}

impl ShadowBatch {
    /// The batch of `txs` for `mempool`.
    pub fn new<E: ValidatedTransactionExtensions<BasePooledTransaction>>(
        mempool: &Mempool,
        txs: &[ValidatedTransaction<E>],
    ) -> Self {
        Self {
            mempool: mempool.clone(),
            submissions: txs.iter().map(|tx| tx.submission()).collect(),
        }
    }

    /// Submits the batch to the mempool on a task of its own, so the insert never waits on it,
    /// and counts each of its verdicts against `pool`, the pool's answers in order: `None` for
    /// a transaction it accepted. A transaction the pool already held counts as accepted.
    ///
    /// The RPC's own checks (decoding, extensions, signature policy) refuse a transaction with
    /// `InvalidParams` before the node's pool sees it, and they refuse it in `on` mode too, so
    /// the mempool does not get it: the comparison is of the two pools alone.
    pub fn compare(self, pool: Vec<Option<ErrorObjectOwned>>) {
        tokio::spawn(async move {
            let (submissions, pool): (Vec<_>, Vec<_>) = self
                .submissions
                .into_iter()
                .zip(pool)
                .filter(|(_, answer)| {
                    answer.as_ref().is_none_or(|error| error.code() != INVALID_PARAMS_CODE)
                })
                .unzip();
            let raws: Vec<Bytes> = submissions.iter().map(|tx| tx.raw.clone()).collect();
            let verdicts = self.mempool.submit(submissions).await;
            for ((raw, pool), verdict) in raws.iter().zip(&pool).zip(&verdicts) {
                let accepted = pool.as_ref().is_none_or(is_already_imported_rejection);
                let new = match verdict {
                    Verdict::Held => "held",
                    Verdict::NotNow(_) => "not_now",
                    Verdict::Final(_) => "final",
                };
                let old = if accepted { "accepted" } else { "rejected" };
                ShadowMetrics::shadow_verdicts(old, new).increment(1);
                if accepted != (*verdict == Verdict::Held) && Self::may_log() {
                    warn!(
                        tx = %keccak256(raw),
                        pool = ?pool.as_ref().map(ErrorObjectOwned::message),
                        mempool = ?verdict,
                        "the mempool and the node's pool disagree"
                    );
                }
            }
        });
    }

    /// Whether a disagreement may be logged now: one a second at most, so a flood of them
    /// costs one line a second.
    fn may_log() -> bool {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        LAST.swap(now, Ordering::Relaxed) != now
    }
}
