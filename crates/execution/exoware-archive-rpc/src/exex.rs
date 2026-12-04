//! The exporter's `ExEx`: holds reth's pruner at the archive's head.

use alloy_eips::BlockNumHash;
use base_exoware_archive::ArchiveMetrics;
use futures::{Stream, StreamExt};
use reth_exex::{ExExEvent, ExExNotification};
use reth_primitives_traits::{AlloyBlockHeader, NodePrimitives};
use tokio::sync::{mpsc::UnboundedSender, watch};
use tracing::{error, info, warn};

/// Reports the archive's verified head `H` (the last block of the highest durable marker)
/// as this `ExEx`'s finished height. reth's pruner then prunes to `H - distance` at most, so the
/// node never prunes a block the archive has not published.
///
/// Until the exporter releases a verified `H`, it reports genesis, which prunes nothing. The
/// height is reported on every notification as well as on every new `H`: the `ExEx` manager
/// only moves its buffer when it is woken, and an event wakes it.
///
/// The task never returns (reth treats a returned `ExEx` as fatal): when the notification
/// stream or the exporter ends, the last height stays and the task idles until shutdown. A
/// halted exporter or an unreachable store therefore freezes pruning (disk grows, no gap).
#[derive(Debug)]
pub struct ArchiveExEx {
    /// Verified archive head released by the exporter; `None` holds pruning at genesis.
    pub released: watch::Receiver<Option<BlockNumHash>>,
    /// Genesis, reported while nothing is released.
    pub genesis: BlockNumHash,
    /// Blocks of hold (`tip - H`) above which an error is logged once.
    pub alert_after: u64,
}

impl ArchiveExEx {
    /// Drains `notifications` and reports the finished height on `events` until shutdown.
    pub async fn run<N: NodePrimitives>(
        mut self,
        mut notifications: impl Stream<Item = eyre::Result<ExExNotification<N>>> + Unpin,
        events: UnboundedSender<ExExEvent>,
    ) -> eyre::Result<()> {
        let (mut streaming, mut exporting) = (true, true);
        let (mut tip, mut alerted) = (None, false);
        loop {
            tokio::select! {
                next = notifications.next(), if streaming => match next {
                    Some(Ok(notification)) => {
                        if let Some(chain) = notification.committed_chain() {
                            tip = Some(chain.tip().header().number());
                        }
                    }
                    Some(Err(err)) => warn!(error = %err, "archive ExEx notification failed"),
                    None => {
                        info!("archive ExEx notifications ended; the prune hold stays");
                        streaming = false;
                    }
                },
                changed = self.released.changed(), if exporting => if changed.is_err() {
                    // The exporter exited: its last released height stays.
                    exporting = false;
                },
                else => std::future::pending::<()>().await,
            }
            let height = self.report(&events);
            if let Some(tip) = tip {
                alerted = self.observe_hold(tip, height, alerted);
            }
        }
    }

    /// Sends the current finished height: the released head, or genesis. A closed manager
    /// channel only happens at shutdown and is ignored.
    pub fn report(&self, events: &UnboundedSender<ExExEvent>) -> BlockNumHash {
        let height = self.released.borrow().unwrap_or(self.genesis);
        let _ = events.send(ExExEvent::FinishedHeight(height));
        height
    }

    /// Records `tip - height` as `prune_held_blocks` and logs an error once the hold first
    /// exceeds [`Self::alert_after`]; returns whether the hold is above it.
    pub fn observe_hold(&self, tip: u64, height: BlockNumHash, alerted: bool) -> bool {
        let held = tip.saturating_sub(height.number);
        ArchiveMetrics::prune_held_blocks().set(held as f64);
        let above = held > self.alert_after;
        if above && !alerted {
            error!(
                tip,
                archived = height.number,
                held,
                "the node holds {held} blocks of history for the archive exporter; pruning resumes \
                 once the exporter publishes again (check the store and the exporter)"
            );
        }
        above
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::B256;
    use reth_chain_state::ForkChoiceStream;
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::EthPrimitives;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::Chain;
    use reth_exex::{ExExHandle, ExExManager, ExExNotificationSource, FinishedExExHeight, Wal};
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{providers::BlockchainProvider, test_utils::create_test_provider_factory};

    use super::*;

    /// The manager's notification buffer.
    const MANAGER_CAPACITY: usize = 4;

    /// With nothing released, the `ExEx` still drains three buffers' worth of notifications
    /// (the manager only moves its buffer when woken, and the reported height wakes it), and
    /// the manager's finished height is genesis, which prunes nothing. A released head then
    /// becomes the finished height.
    #[tokio::test]
    async fn drains_the_manager_while_holding_pruning() {
        let factory = create_test_provider_factory();
        init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let wal_dir = tempfile::tempdir().expect("wal dir");
        let wal = Wal::new(wal_dir.path()).expect("wal");
        let (handle, events, notifications) = ExExHandle::new(
            "exoware-archive".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let (finalized_tx, finalized_rx) = watch::channel(None);
        let manager = ExExManager::new(
            provider,
            vec![handle],
            MANAGER_CAPACITY,
            wal,
            ForkChoiceStream::new(finalized_rx),
        );
        let manager_handle = manager.handle();
        let mut finished = manager_handle.finished_height();
        let chain = Arc::new(Chain::<EthPrimitives>::new(
            vec![RecoveredBlock::default()],
            Default::default(),
            Default::default(),
        ));
        let notification = ExExNotification::ChainReorged { old: Arc::clone(&chain), new: chain };
        let sent = 3 * MANAGER_CAPACITY;
        for _ in 0..sent {
            manager_handle
                .send(ExExNotificationSource::Pipeline, notification.clone())
                .expect("queue notification");
        }
        let manager_task = tokio::spawn(async move {
            let _finalized_tx = finalized_tx;
            manager.await
        });
        let genesis = BlockNumHash::new(0, B256::repeat_byte(7));
        let (hold, released) = watch::channel(None);
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&seen);
        let exex = ArchiveExEx { released, genesis, alert_after: 100 };
        let exex_task = tokio::spawn(exex.run(
            notifications.inspect(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
            events,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.load(Ordering::SeqCst) < sent {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the ExEx drains every notification");
        assert_eq!(seen.load(Ordering::SeqCst), sent, "exactly the queued notifications arrive");
        tokio::time::timeout(
            Duration::from_secs(5),
            finished.wait_for(|h| *h != FinishedExExHeight::NotReady),
        )
        .await
        .expect("the manager publishes a height")
        .expect("watch open");
        assert_eq!(
            *finished.borrow(),
            FinishedExExHeight::Height(0),
            "nothing released: the finished height is genesis"
        );

        let head = BlockNumHash::new(42, B256::repeat_byte(9));
        hold.send_replace(Some(head));
        tokio::time::timeout(
            Duration::from_secs(5),
            finished.wait_for(|h| *h == FinishedExExHeight::Height(42)),
        )
        .await
        .expect("the released head becomes the finished height")
        .expect("watch open");
        drop(hold);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!exex_task.is_finished(), "the ExEx never returns, even after the exporter exits");
        exex_task.abort();
        manager_task.abort();
    }
}
