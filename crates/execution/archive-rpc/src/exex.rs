//! Prune hold `ExEx`: caps reth's pruner at the exporter's verified archive head.

use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use base_archive::ArchiveMetrics;
use futures::{Stream, StreamExt};
use reth_exex::{ExExEvent, ExExNotification};
use reth_primitives_traits::NodePrimitives;
use tokio::sync::{mpsc::UnboundedSender, watch};
use tracing::{error, info, warn};

/// Holds reth's pruner at the verified archive head released by the exporter, draining
/// `ExEx` notifications so the manager buffer never stalls. Never returns until shutdown so
/// an unreachable store or halted exporter freezes pruning rather than creating a gap.
///
/// Note: reth's `ExExManager::finalize_wal` only clears the `ExEx` WAL up to
/// `min(finished_height, finalized)`. While active, the WAL retains roughly one segment plus
/// finality lag of committed `Chain` outcomes, and grows unboundedly while the exporter is halted
/// or disconnected until disk alerting / remediation occurs.
#[derive(Debug)]
pub struct ArchiveExEx {
    /// Verified archive head released by the exporter; `None` holds pruning at genesis.
    pub released: watch::Receiver<Option<BlockNumHash>>,
    /// Genesis block, reported while nothing is released.
    pub genesis: BlockNumHash,
    /// Hold distance (`tip - H`) above which an error is logged once.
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
                        info!("archive ExEx notifications ended; prune hold stays active");
                        streaming = false;
                    }
                },
                changed = self.released.changed(), if exporting => if changed.is_err() {
                    exporting = false;
                    let held_at = self.released.borrow().unwrap_or(self.genesis).number;
                    error!(
                        archived = held_at,
                        "archive exporter stopped; pruning and ExEx WAL remain held until restart"
                    );
                },
                else => std::future::pending::<()>().await,
            }
            let height = self.report(&events);
            if let Some(tip) = tip {
                alerted = self.observe_hold(tip, height, alerted);
            }
        }
    }

    /// Sends the current finished height (released head or genesis).
    pub fn report(&self, events: &UnboundedSender<ExExEvent>) -> BlockNumHash {
        let height = self.released.borrow().unwrap_or(self.genesis);
        let _ = events.send(ExExEvent::FinishedHeight(height));
        height
    }

    /// Records `tip - height` in `prune_held_blocks` and logs once when exceeding
    /// [`Self::alert_after`].
    pub fn observe_hold(&self, tip: u64, height: BlockNumHash, alerted: bool) -> bool {
        let held = tip.saturating_sub(height.number);
        ArchiveMetrics::prune_held_blocks().set(held as f64);
        let above = held > self.alert_after;
        if above && !alerted {
            error!(
                tip,
                archived = height.number,
                held,
                "node is holding history and ExEx WAL for archive exporter beyond alert threshold"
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

    const MANAGER_CAPACITY: usize = 4;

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
        assert_eq!(seen.load(Ordering::SeqCst), sent);
        tokio::time::timeout(
            Duration::from_secs(5),
            finished.wait_for(|h| *h != FinishedExExHeight::NotReady),
        )
        .await
        .expect("manager publishes height")
        .expect("watch open");
        assert_eq!(*finished.borrow(), FinishedExExHeight::Height(0));

        let head = BlockNumHash::new(42, B256::repeat_byte(9));
        hold.send_replace(Some(head));
        tokio::time::timeout(
            Duration::from_secs(5),
            finished.wait_for(|h| *h == FinishedExExHeight::Height(42)),
        )
        .await
        .expect("released head becomes finished height")
        .expect("watch open");
        drop(hold);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!exex_task.is_finished(), "ExEx stays alive after exporter exit");
        exex_task.abort();
        manager_task.abort();
    }
}
