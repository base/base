//! Scripted transaction pool for driving lookahead builds through the production entrypoint.
//!
//! Hand-rolled because `mockall::automock` cannot express a pool whose iterator, removal, and
//! drop block on gates released by the test while the build and scout threads are in flight.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, ThreadId},
    time::Duration,
};

use alloy_consensus::transaction::Recovered;
use alloy_eips::{
    eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M,
    eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarVariant},
};
use alloy_primitives::{Address, B256, TxHash, map::AddressSet};
use base_execution_txpool::{
    BasePooledTransaction, DormancyBuild, ParkableBestTransactions, ParkableTransactionPool,
    ValidityClock,
};
use crossbeam_channel::{Receiver as GateReceiver, Sender as GateSender};
use reth_eth_wire_types::HandleMempoolData;
use reth_transaction_pool::{
    AddedTransactionOutcome, AllPoolTransactions, AllTransactionsEvents, BestTransactions,
    BestTransactionsAttributes, BlockInfo, GetPooledTransactionLimit, NewBlobSidecar,
    NewTransactionEvent, PoolResult, PoolSize, PoolTransaction, PropagatedTransactions,
    TransactionEvents, TransactionOrigin, TransactionPool, ValidPoolTransaction,
    blobstore::{BlobStore, BlobStoreError, NoopBlobStore},
    error::{InvalidPoolTransactionError, PoolError},
    pool::TransactionListenerKind,
};
use revm::database::TransitionState;
use tokio::sync::mpsc::{self, Receiver};

/// Transaction handle served by [`ScriptedLookaheadPool`].
pub type PooledCandidate = Arc<ValidPoolTransaction<BasePooledTransaction>>;

/// Point where a pool operation signals its arrival and then waits for the test.
#[derive(Debug)]
pub struct PoolGate {
    /// Signalled once the operation reaches the gate.
    pub started: GateSender<()>,
    /// Waited on before the operation continues. Dropping the sender also releases it.
    pub release: GateReceiver<()>,
    /// Whether the operation panics once released.
    pub panics: bool,
}

/// Test side of a [`PoolGate`].
#[derive(Debug)]
pub struct PoolGateControl {
    /// Receives a signal once the operation reaches the gate.
    pub started: GateReceiver<()>,
    /// Releases the operation when sent to or dropped.
    pub release: GateSender<()>,
}

impl PoolGate {
    /// Creates a gate and its test side.
    pub fn new(panics: bool) -> (Self, PoolGateControl) {
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        (
            Self { started: started_tx, release: release_rx, panics },
            PoolGateControl { started: started_rx, release: release_tx },
        )
    }

    /// Signals arrival, waits for release, and panics if configured to.
    pub fn pass(self) {
        let _ = self.started.send(());
        let _ = self.release.recv();
        assert!(!self.panics, "intentional scripted pool panic");
    }
}

impl PoolGateControl {
    /// Waits until the gated operation has arrived.
    pub fn wait_started(&self) {
        self.started.recv_timeout(Duration::from_secs(10)).expect("operation must reach the gate");
    }

    /// Lets the gated operation continue.
    pub fn release(&self) {
        let _ = self.release.send(());
    }
}

/// Script and recorded effects shared by every clone of a [`ScriptedLookaheadPool`].
#[derive(Debug, Default)]
pub struct ScriptedPoolState {
    /// Transactions served by each new iterator.
    pub txs: Vec<PooledCandidate>,
    /// Hashes passed to `remove_transactions`.
    pub removed: Vec<TxHash>,
    /// Hashes passed to `prune_transactions`.
    pub pruned: Vec<TxHash>,
    /// Gate for the next removal.
    pub remove_gate: Option<PoolGate>,
    /// Gate for the next iterator, passed after it yields this many transactions.
    pub iterator_gate: Option<(usize, PoolGate)>,
    /// Gate for the next pool clone dropped on a thread other than the given one.
    pub drop_gate: Option<(ThreadId, PoolGate)>,
    /// Whether the pool has a dormancy index.
    pub dormancy_enabled: bool,
    /// Whether a build holds the dormancy index. The pool lends it to one build at a time.
    pub dormancy_held: bool,
    /// Block hash the dormancy index was last sealed with.
    pub dormancy_sealed: Option<B256>,
    /// Whether a dormancy build was dropped without sealing.
    pub dormancy_dropped: bool,
}

/// Read-only pool serving a fixed transaction list and recording evictions.
#[derive(Clone, Debug, Default)]
pub struct ScriptedLookaheadPool {
    /// Script and recorded effects.
    pub state: Arc<Mutex<ScriptedPoolState>>,
}

impl ScriptedLookaheadPool {
    /// Locks the shared state.
    pub fn lock(&self) -> MutexGuard<'_, ScriptedPoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces the transactions served by later iterators.
    pub fn set_txs(&self, txs: Vec<PooledCandidate>) {
        self.lock().txs = txs;
    }

    /// Gates the next removal.
    pub fn gate_removal(&self) -> PoolGateControl {
        let (gate, control) = PoolGate::new(false);
        self.lock().remove_gate = Some(gate);
        control
    }

    /// Gates the next iterator once it has yielded `after` transactions.
    pub fn gate_iterator(&self, after: usize, panics: bool) -> PoolGateControl {
        let (gate, control) = PoolGate::new(panics);
        self.lock().iterator_gate = Some((after, gate));
        control
    }

    /// Gates the next clone dropped on another thread. A scout drops its clone while its job
    /// returns, which is after it published its result and closed the feed.
    pub fn gate_scout_exit(&self, panics: bool) -> PoolGateControl {
        let (gate, control) = PoolGate::new(panics);
        self.lock().drop_gate = Some((thread::current().id(), gate));
        control
    }

    /// Gives the pool a dormancy index.
    pub fn enable_dormancy(&self) {
        self.lock().dormancy_enabled = true;
    }

    /// Returns the removed hashes.
    pub fn removed(&self) -> Vec<TxHash> {
        self.lock().removed.clone()
    }

    /// Returns the pruned hashes.
    pub fn pruned(&self) -> Vec<TxHash> {
        self.lock().pruned.clone()
    }

    /// Returns the block hash the dormancy index was sealed with.
    pub fn dormancy_sealed(&self) -> Option<B256> {
        self.lock().dormancy_sealed
    }

    /// Returns whether a dormancy build was dropped without sealing.
    pub fn dormancy_dropped(&self) -> bool {
        self.lock().dormancy_dropped
    }

    /// Creates an iterator over the scripted transactions, taking any armed iterator gate.
    pub fn scripted_best(&self) -> ScriptedBestTransactions {
        let mut guard = self.lock();
        ScriptedBestTransactions {
            ready: guard.txs.clone().into(),
            parked: HashMap::new(),
            gate: guard.iterator_gate.take(),
            yielded: 0,
        }
    }
}

impl Drop for ScriptedLookaheadPool {
    fn drop(&mut self) {
        let gate = {
            let mut guard = self.lock();
            match &guard.drop_gate {
                Some((owner, _)) if *owner != thread::current().id() => guard.drop_gate.take(),
                _ => None,
            }
        };
        if let Some((_, gate)) = gate {
            gate.pass();
        }
    }
}

/// Iterator returned by [`ScriptedLookaheadPool`].
pub struct ScriptedBestTransactions {
    /// Transactions not yet yielded.
    pub ready: VecDeque<PooledCandidate>,
    /// Parked transactions by hash.
    pub parked: HashMap<TxHash, PooledCandidate>,
    /// Gate passed once this many transactions were yielded.
    pub gate: Option<(usize, PoolGate)>,
    /// Number of transactions yielded so far.
    pub yielded: usize,
}

impl fmt::Debug for ScriptedBestTransactions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedBestTransactions")
            .field("ready", &self.ready.len())
            .field("parked", &self.parked.len())
            .field("yielded", &self.yielded)
            .finish_non_exhaustive()
    }
}

impl Iterator for ScriptedBestTransactions {
    type Item = PooledCandidate;

    fn next(&mut self) -> Option<Self::Item> {
        if self.gate.as_ref().is_some_and(|(after, _)| *after == self.yielded)
            && let Some((_, gate)) = self.gate.take()
        {
            gate.pass();
        }
        let next = self.ready.pop_front();
        self.yielded += usize::from(next.is_some());
        next
    }
}

impl BestTransactions for ScriptedBestTransactions {
    fn mark_invalid(&mut self, _transaction: &Self::Item, _kind: InvalidPoolTransactionError) {}

    fn no_updates(&mut self) {}

    fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
}

impl ParkableBestTransactions<BasePooledTransaction> for ScriptedBestTransactions {
    fn park(&mut self, transaction: &PooledCandidate) {
        self.parked.insert(*transaction.hash(), Arc::clone(transaction));
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        let Some(tx) = self.parked.remove(&transaction_hash) else {
            return false;
        };
        self.ready.push_back(tx);
        true
    }

    fn discard_parked(
        &mut self,
        transaction_hash: TxHash,
        _kind: InvalidPoolTransactionError,
    ) -> bool {
        self.parked.remove(&transaction_hash).is_some()
    }

    fn mark_committed(&mut self, _transaction: &PooledCandidate) {}
}

impl TransactionPool for ScriptedLookaheadPool {
    type Transaction = BasePooledTransaction;

    fn pool_size(&self) -> PoolSize {
        PoolSize::default()
    }

    fn block_info(&self) -> BlockInfo {
        BlockInfo {
            block_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            last_seen_block_hash: B256::ZERO,
            last_seen_block_number: 0,
            pending_basefee: 0,
            pending_blob_fee: None,
        }
    }

    async fn add_transaction_and_subscribe(
        &self,
        _origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> PoolResult<TransactionEvents> {
        let hash = *transaction.hash();
        Err(PoolError::other(hash, Box::new(std::io::Error::other("read-only scripted pool"))))
    }

    async fn add_transaction(
        &self,
        _origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> PoolResult<AddedTransactionOutcome> {
        let hash = *transaction.hash();
        Err(PoolError::other(hash, Box::new(std::io::Error::other("read-only scripted pool"))))
    }

    async fn add_transactions(
        &self,
        _origin: TransactionOrigin,
        transactions: Vec<Self::Transaction>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        transactions
            .into_iter()
            .map(|tx| {
                let hash = *tx.hash();
                Err(PoolError::other(
                    hash,
                    Box::new(std::io::Error::other("read-only scripted pool")),
                ))
            })
            .collect()
    }

    async fn add_transactions_with_origins(
        &self,
        transactions: Vec<(TransactionOrigin, Self::Transaction)>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        transactions
            .into_iter()
            .map(|(_, tx)| {
                let hash = *tx.hash();
                Err(PoolError::other(
                    hash,
                    Box::new(std::io::Error::other("read-only scripted pool")),
                ))
            })
            .collect()
    }

    fn transaction_event_listener(&self, _tx_hash: TxHash) -> Option<TransactionEvents> {
        None
    }

    fn all_transactions_event_listener(&self) -> AllTransactionsEvents<Self::Transaction> {
        AllTransactionsEvents::new(mpsc::channel(1).1)
    }

    fn pending_transactions_listener_for(
        &self,
        _kind: TransactionListenerKind,
    ) -> Receiver<TxHash> {
        mpsc::channel(1).1
    }

    fn new_transactions_listener(&self) -> Receiver<NewTransactionEvent<Self::Transaction>> {
        mpsc::channel(1).1
    }

    fn blob_transaction_sidecars_listener(&self) -> Receiver<NewBlobSidecar> {
        mpsc::channel(1).1
    }

    fn new_transactions_listener_for(
        &self,
        _kind: TransactionListenerKind,
    ) -> Receiver<NewTransactionEvent<Self::Transaction>> {
        mpsc::channel(1).1
    }

    fn pooled_transaction_hashes(&self) -> Vec<TxHash> {
        vec![]
    }

    fn pooled_transaction_hashes_max(&self, _max: usize) -> Vec<TxHash> {
        vec![]
    }

    fn pooled_transactions(&self) -> Vec<PooledCandidate> {
        vec![]
    }

    fn pooled_transactions_max(&self, _max: usize) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_pooled_transaction_elements(
        &self,
        _tx_hashes: Vec<TxHash>,
        _limit: GetPooledTransactionLimit,
    ) -> Vec<<Self::Transaction as PoolTransaction>::Pooled> {
        vec![]
    }

    fn append_pooled_transaction_elements(
        &self,
        _tx_hashes: &[TxHash],
        _limit: GetPooledTransactionLimit,
        _out: &mut Vec<<Self::Transaction as PoolTransaction>::Pooled>,
    ) {
    }

    fn get_pooled_transaction_element(
        &self,
        _tx_hash: TxHash,
    ) -> Option<Recovered<<Self::Transaction as PoolTransaction>::Pooled>> {
        None
    }

    fn best_transactions(&self) -> Box<dyn BestTransactions<Item = PooledCandidate>> {
        Box::new(self.scripted_best())
    }

    fn best_transactions_with_attributes(
        &self,
        _attributes: BestTransactionsAttributes,
    ) -> Box<dyn BestTransactions<Item = PooledCandidate>> {
        self.best_transactions()
    }

    fn pending_transactions(&self) -> Vec<PooledCandidate> {
        vec![]
    }

    fn pending_transactions_max(&self, _max: usize) -> Vec<PooledCandidate> {
        vec![]
    }

    fn queued_transactions(&self) -> Vec<PooledCandidate> {
        vec![]
    }

    fn pending_and_queued_txn_count(&self) -> (usize, usize) {
        (0, 0)
    }

    fn all_transactions(&self) -> AllPoolTransactions<Self::Transaction> {
        AllPoolTransactions::default()
    }

    fn all_transactions_by_sender(
        &self,
        _sender: Address,
    ) -> AllPoolTransactions<Self::Transaction> {
        AllPoolTransactions::default()
    }

    fn all_transaction_hashes(&self) -> Vec<TxHash> {
        vec![]
    }

    fn remove_transactions(&self, hashes: Vec<TxHash>) -> Vec<PooledCandidate> {
        let gate = self.lock().remove_gate.take();
        if let Some(gate) = gate {
            gate.pass();
        }
        self.lock().removed.extend(hashes);
        vec![]
    }

    fn remove_transactions_and_descendants(&self, _hashes: Vec<TxHash>) -> Vec<PooledCandidate> {
        vec![]
    }

    fn remove_transactions_by_sender(&self, _sender: Address) -> Vec<PooledCandidate> {
        vec![]
    }

    fn prune_transactions(&self, hashes: Vec<TxHash>) -> Vec<PooledCandidate> {
        self.lock().pruned.extend(hashes);
        vec![]
    }

    fn retain_unknown<A>(&self, _announcement: &mut A)
    where
        A: HandleMempoolData,
    {
    }

    fn retain_contains<A>(&self, _announcement: &mut A)
    where
        A: HandleMempoolData,
    {
    }

    fn get(&self, _tx_hash: &TxHash) -> Option<PooledCandidate> {
        None
    }

    fn get_all(&self, _txs: Vec<TxHash>) -> Vec<PooledCandidate> {
        vec![]
    }

    fn on_propagated(&self, _txs: PropagatedTransactions) {}

    fn get_transactions_by_sender(&self, _sender: Address) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_pending_transactions_with_predicate(
        &self,
        _predicate: impl FnMut(&ValidPoolTransaction<Self::Transaction>) -> bool,
    ) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_pending_transactions_by_sender(&self, _sender: Address) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_queued_transactions_by_sender(&self, _sender: Address) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_highest_transaction_by_sender(&self, _sender: Address) -> Option<PooledCandidate> {
        None
    }

    fn get_highest_consecutive_transaction_by_sender(
        &self,
        _sender: Address,
        _on_chain_nonce: u64,
    ) -> Option<PooledCandidate> {
        None
    }

    fn get_transaction_by_sender_and_nonce(
        &self,
        _sender: Address,
        _nonce: u64,
    ) -> Option<PooledCandidate> {
        None
    }

    fn get_transactions_by_origin(&self, _origin: TransactionOrigin) -> Vec<PooledCandidate> {
        vec![]
    }

    fn get_pending_transactions_by_origin(
        &self,
        _origin: TransactionOrigin,
    ) -> Vec<PooledCandidate> {
        vec![]
    }

    fn unique_senders(&self) -> AddressSet {
        AddressSet::default()
    }

    fn get_blob(
        &self,
        _tx_hash: TxHash,
    ) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        Ok(None)
    }

    fn get_all_blobs(
        &self,
        _tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<(TxHash, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        Ok(vec![])
    }

    fn get_all_blobs_exact(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if tx_hashes.is_empty() {
            return Ok(vec![]);
        }
        Err(BlobStoreError::MissingSidecar(tx_hashes[0]))
    }

    fn get_blobs_for_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        Ok(vec![None; versioned_hashes.len()])
    }

    fn get_blobs_for_versioned_hashes_v2(
        &self,
        _versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        Ok(None)
    }

    fn get_blobs_for_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        Ok(vec![None; versioned_hashes.len()])
    }

    fn get_blobs_for_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        _cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        Ok(vec![None; versioned_hashes.len()])
    }

    fn has_blobs_for_versioned_hashes(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<bool>, BlobStoreError> {
        Ok(vec![false; versioned_hashes.len()])
    }

    fn blob_store(&self) -> Box<dyn BlobStore> {
        Box::new(NoopBlobStore::default())
    }
}

impl ParkableTransactionPool for ScriptedLookaheadPool {
    fn best_transactions_with_attributes_and_parking(
        &self,
        _attributes: BestTransactionsAttributes,
        _dormancy: Option<&DormancyBuild>,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>> {
        Box::new(self.scripted_best())
    }

    fn begin_dormancy_build(
        &self,
        _parent: B256,
        _block_number: u64,
        _pre_selection: Option<&TransitionState>,
        cutoff: Duration,
    ) -> Option<DormancyBuild> {
        let mut guard = self.lock();
        if !guard.dormancy_enabled || guard.dormancy_held {
            return None;
        }
        guard.dormancy_held = true;
        drop(guard);
        let state = Arc::clone(&self.state);
        Some(DormancyBuild::new(1, ValidityClock::new(cutoff), move |result| {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.dormancy_held = false;
            match result {
                Some((hash, _bundle, _parks)) => guard.dormancy_sealed = Some(hash),
                None => guard.dormancy_dropped = true,
            }
        }))
    }
}
