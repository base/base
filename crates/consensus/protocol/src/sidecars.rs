//! Detached PQ sidecars for one unified devnet EL/CL. Never opened by derivation or the batcher.

use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{Arc, Mutex, OnceLock, RwLock, mpsc},
    thread,
};

use alloy_consensus::TxEip8141;
use alloy_primitives::{B256, Bytes};
use base_common_consensus::PqAuth;
use lean_sphincs::{PUB_KEY_SIZE, SIG_SIZE};
use redb::{Database, TableDefinition};

use crate::PqBatch;

static LOCAL: OnceLock<PqSidecars> = OnceLock::new();
const SIDECARS: TableDefinition<'static, &[u8], &[u8]> = TableDefinition::new("pq_sidecars");

type SidecarWriteOp = (Vec<(B256, Bytes)>, Vec<B256>, Option<mpsc::SyncSender<io::Result<()>>>);

/// Verified detached wallet transport payload ready for staging and pool admission.
#[derive(Debug, Clone)]
pub struct VerifiedSidecar {
    tx_hash: B256,
    canonical: Bytes,
    bundle: Bytes,
}

impl VerifiedSidecar {
    /// Canonical compact transaction bytes with the transport envelope stripped.
    pub const fn canonical(&self) -> &Bytes {
        &self.canonical
    }

    /// Canonical transaction hash used as the sidecar lookup key.
    pub const fn tx_hash(&self) -> B256 {
        self.tx_hash
    }
}

/// Persistent, node-local key and signature pairs keyed by canonical transaction ID.
///
/// Writes are served immediately from an in-memory hot map and flushed durably to
/// `pq-sidecars.redb` via a background group-commit thread, eliminating per-transaction fsync
/// stalls during high-throughput RPC ingress while preserving crash durability and prune order.
#[derive(Debug)]
pub struct PqSidecars {
    db: Arc<Database>,
    hot: RwLock<HashMap<B256, Bytes>>,
    tx: Mutex<Option<mpsc::Sender<SidecarWriteOp>>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for PqSidecars {
    fn drop(&mut self) {
        if let Ok(mut tx) = self.tx.lock() {
            let _ = tx.take();
        }
        if let Ok(mut worker) = self.worker.lock()
            && let Some(handle) = worker.take()
        {
            let _ = handle.join();
        }
    }
}

impl PqSidecars {
    /// Fixed-size record; its position in the compact transaction subsequence binds it to a block.
    pub const SIZE: usize = PUB_KEY_SIZE + SIG_SIZE;

    /// Maximum detached claims carried in a single CL block gossip attachment.
    pub const MAX_BLOCK_CLAIMS: usize = 1024;

    /// Check the transport bounds before decoding the associated block.
    pub const fn valid_length(len: usize) -> bool {
        len > 0 && len <= Self::MAX_BLOCK_CLAIMS * Self::SIZE && len.is_multiple_of(Self::SIZE)
    }

    /// Open the execution node's database for the unified node's RPC and gossip handlers.
    pub fn init(dir: &Path) -> io::Result<()> {
        LOCAL.set(Self::open(dir)?).map_err(|_| io::Error::other("PQ database already initialized"))
    }

    /// Open or create a sidecar database without changing canonical block storage.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let db = Arc::new(Database::create(dir.join("pq-sidecars.redb")).map_err(io::Error::other)?);
        let write = db.begin_write().map_err(io::Error::other)?;
        write.open_table(SIDECARS).map_err(io::Error::other)?;
        write.commit().map_err(io::Error::other)?;
        let (tx, rx) = mpsc::channel();
        let writer_db = Arc::clone(&db);
        let handle = thread::Builder::new()
            .name("pq-sidecar-writer".into())
            .spawn(move || Self::writer_loop(&writer_db, &rx))
            .map_err(io::Error::other)?;
        Ok(Self {
            db,
            hot: RwLock::new(HashMap::new()),
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
        })
    }

    /// Both wallet envelope versions are transport-only, including when forwarded.
    pub fn is_transport(input: &[u8]) -> bool {
        input.starts_with(b"PQS1") || input.starts_with(b"PQS2")
    }

    fn writer_loop(db: &Database, rx: &mpsc::Receiver<SidecarWriteOp>) {
        const MAX_BATCH_OPS: usize = 4096;
        while let Ok(first) = rx.recv() {
            let mut ops = Vec::with_capacity(64);
            ops.push(first);
            while ops.len() < MAX_BATCH_OPS {
                match rx.try_recv() {
                    Ok(op) => ops.push(op),
                    Err(_) => break,
                }
            }
            let result = Self::apply_write_batch(db, &ops);
            for (_, _, flush) in ops {
                if let Some(reply) = flush {
                    let status = match &result {
                        Ok(()) => Ok(()),
                        Err(err) => Err(io::Error::other(err.to_string())),
                    };
                    let _ = reply.send(status);
                }
            }
        }
    }

    fn apply_write_batch(db: &Database, ops: &[SidecarWriteOp]) -> io::Result<()> {
        let has_mutations = ops.iter().any(|(puts, prunes, _)| !puts.is_empty() || !prunes.is_empty());
        if !has_mutations {
            return Ok(());
        }
        let write = db.begin_write().map_err(io::Error::other)?;
        {
            let mut table = write.open_table(SIDECARS).map_err(io::Error::other)?;
            for (puts, prunes, _) in ops {
                for (id, bundle) in puts {
                    table
                        .insert(id.as_slice(), bundle.as_ref())
                        .map_err(io::Error::other)?;
                }
                for id in prunes {
                    table.remove(id.as_slice()).map_err(io::Error::other)?;
                }
            }
        }
        write.commit().map_err(io::Error::other)
    }

    fn enqueue(&self, op: SidecarWriteOp) -> Option<()> {
        self.tx.lock().ok()?.as_ref()?.send(op).ok()
    }

    /// Flush all queued sidecar writes to disk.
    pub fn flush(&self) -> io::Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.enqueue((Vec::new(), Vec::new(), Some(reply_tx)))
            .ok_or_else(|| io::Error::other("sidecar writer closed"))?;
        reply_rx.recv().map_err(|_| io::Error::other("sidecar writer stopped"))?
    }

    /// Verify a wallet transport envelope without touching persistent storage.
    pub fn verify_transport(input: &[u8]) -> Option<VerifiedSidecar> {
        let (count, payload) = if let Some(payload) = input.strip_prefix(b"PQS1") {
            (1, payload)
        } else {
            let (count, payload) = input.strip_prefix(b"PQS2")?.split_first_chunk::<2>()?;
            let count = usize::from(u16::from_be_bytes(*count));
            if !(2..=PqAuth::MAX_TX_CLAIMS).contains(&count) {
                return None;
            }
            (count, payload)
        };
        let (record, raw) = payload.split_at_checked(count * Self::SIZE)?;
        let tx = PqBatch::transaction(raw)?;
        if !PqAuth::verify_sidecars(std::slice::from_ref(&tx), record) {
            return None;
        }
        Some(VerifiedSidecar {
            tx_hash: tx.tx_hash(),
            canonical: Bytes::copy_from_slice(raw),
            bundle: Bytes::copy_from_slice(record),
        })
    }

    /// Stage a verified sidecar in the in-memory hot map prior to pool admission.
    /// Returns `Some(true)` if an entry was already present, `Some(false)` if newly inserted.
    pub fn stage(&self, verified: &VerifiedSidecar) -> Option<bool> {
        let mut hot = self.hot.write().ok()?;
        if hot.contains_key(&verified.tx_hash) {
            return Some(true);
        }
        hot.insert(verified.tx_hash, verified.bundle.clone());
        Some(false)
    }

    /// Persist a staged verified sidecar asynchronously via the group-commit writer.
    pub fn commit(&self, verified: &VerifiedSidecar) -> Option<()> {
        self.enqueue((vec![(verified.tx_hash, verified.bundle.clone())], Vec::new(), None))
    }

    /// Remove a newly staged sidecar if pool admission rejected the transaction.
    pub fn unstage(&self, tx_hash: B256) {
        if let Ok(mut hot) = self.hot.write() {
            hot.remove(&tx_hash);
        }
    }

    /// Stage a verified sidecar on the node-local store.
    pub fn stage_local(verified: &VerifiedSidecar) -> Option<bool> {
        LOCAL.get()?.stage(verified)
    }

    /// Persist a staged sidecar on the node-local store.
    pub fn commit_local(verified: &VerifiedSidecar) -> Option<()> {
        LOCAL.get()?.commit(verified)
    }

    /// Remove an uncommitted staged sidecar from the node-local store.
    pub fn unstage_local(tx_hash: B256) {
        if let Some(store) = LOCAL.get() {
            store.unstage(tx_hash);
        }
    }

    /// Strip the wallet transport envelope before pool admission.
    pub fn admit(input: &[u8]) -> Option<Bytes> {
        let verified = Self::verify_transport(input)?;
        let store = LOCAL.get()?;
        store.stage(&verified)?;
        store.commit(&verified)?;
        Some(verified.canonical)
    }

    /// Persist the complete set atomically, only after authenticating each record.
    pub fn import(&self, txs: &[TxEip8141], records: &[u8]) -> Option<()> {
        if !PqAuth::verify_sidecars(txs, records) {
            return None;
        }
        let mut entries = Vec::with_capacity(txs.len());
        let mut remaining = records;
        for tx in txs {
            let (bundle, rest) = remaining.split_at_checked(Self::bundle_size(tx))?;
            entries.push((tx.tx_hash(), Bytes::copy_from_slice(bundle)));
            remaining = rest;
        }
        {
            let mut hot = self.hot.write().ok()?;
            for (id, bundle) in &entries {
                hot.insert(*id, bundle.clone());
            }
        }
        self.enqueue((entries, Vec::new(), None))
    }

    /// One record for each detached frame, indexed implicitly by proof-prefix order.
    pub fn bundle_size(tx: &TxEip8141) -> usize {
        PqAuth::detached(tx).count() * Self::SIZE
    }

    /// Return all sidecars in body order or none if any record is missing.
    pub fn read(&self, ids: &[B256]) -> Option<Vec<Bytes>> {
        if ids.len() > PqAuth::MAX {
            return None;
        }
        let mut out = vec![None; ids.len()];
        let mut missing = Vec::new();
        {
            let hot = self.hot.read().ok()?;
            for (idx, id) in ids.iter().enumerate() {
                if let Some(bundle) = hot.get(id) {
                    out[idx] = Some(bundle.clone());
                } else {
                    missing.push(idx);
                }
            }
        }
        if !missing.is_empty() {
            let read = self.db.begin_read().ok()?;
            let table = read.open_table(SIDECARS).ok()?;
            for idx in missing {
                let value = table.get(ids[idx].as_slice()).ok()??;
                out[idx] = Some(Bytes::copy_from_slice(value.value()));
            }
        }
        out.into_iter().collect()
    }

    /// Delete only IDs selected from finalized canonical block bodies.
    pub fn prune(&self, ids: &[B256]) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        {
            let mut hot = self.hot.write().map_err(|_| io::Error::other("sidecar cache poisoned"))?;
            for id in ids {
                hot.remove(id);
            }
        }
        self.enqueue((Vec::new(), ids.to_vec(), None))
            .ok_or_else(|| io::Error::other("sidecar writer closed"))?;
        self.flush()
    }

    /// Return the store owned by this unified node.
    pub fn current() -> Option<&'static Self> {
        LOCAL.get()
    }

    /// Look up the compact subsequence of a known block on this node.
    pub fn local(ids: &[B256]) -> Option<Vec<Bytes>> {
        if ids.is_empty() {
            return Some(Vec::new());
        }
        LOCAL.get()?.read(ids)
    }

    /// Verify a complete attachment before accepting the corresponding unsafe block.
    pub fn receive(txs: &[TxEip8141], records: &[u8]) -> Option<()> {
        if txs.is_empty() {
            return records.is_empty().then_some(());
        }
        LOCAL.get()?.import(txs, records)
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::eip8141::PROOF_CLAIM_LENGTH;
    use lean_sphincs::{MESSAGE_LEN, SECRET_KEY_LEN};

    use super::*;

    #[test]
    fn sidecar_bounds() {
        let size = PqSidecars::SIZE;
        assert!(!PqAuth::verify_sidecars(&[], &[]));
        assert!(!PqSidecars::valid_length(0));
        assert!(!PqSidecars::valid_length(size + 1));
        assert!(PqSidecars::valid_length(size));
        assert!(PqSidecars::valid_length(size * PqSidecars::MAX_BLOCK_CLAIMS));
        assert!(!PqSidecars::valid_length(size * (PqSidecars::MAX_BLOCK_CLAIMS + 1)));
    }

    #[test]
    fn sidecars_are_atomic_ordered_persistent_and_prunable() {
        let block: serde_json::Value = serde_json::from_str(include_str!(
            "../../../batcher/encoder/tests/encoder/fixtures/zenith-block.json"
        ))
        .unwrap();
        let mut tx: TxEip8141 = serde_json::from_value(block["transactions"][2].clone()).unwrap();
        let pk = tx.frames[0].data.slice(PROOF_CLAIM_LENGTH..PROOF_CLAIM_LENGTH + PUB_KEY_SIZE);
        tx.frames[0].data = tx.frames[0].data.slice(..PROOF_CLAIM_LENGTH);
        tx.nonce = 9001;
        let mut second = tx.clone();
        second.nonce += 1;
        let txs = [tx, second];
        let records = txs.each_ref().map(|tx| {
            let mut msg = [0; MESSAGE_LEN];
            msg[..32].copy_from_slice(tx.signature_hash().as_slice());
            let mut raw = pk.to_vec();
            raw.extend(lean_sphincs::sign(&[11; SECRET_KEY_LEN], &msg).to_bytes());
            Bytes::from(raw)
        });
        let ids = txs.each_ref().map(TxEip8141::tx_hash);
        let dir = tempfile::tempdir().unwrap();
        let db = PqSidecars::open(dir.path()).unwrap();
        let raw = records.concat();
        assert!(db.import(&txs, &raw[1..]).is_none());
        let mut wrong = raw.clone();
        wrong.rotate_left(PqSidecars::SIZE);
        assert!(db.import(&txs, &wrong).is_none());
        let mut corrupt = raw.clone();
        corrupt[PqSidecars::SIZE + PUB_KEY_SIZE] ^= 1;
        assert!(db.import(&txs, &corrupt).is_none());
        assert!(!PqAuth::permits(&txs[0]));
        assert!(db.read(&ids[..1]).is_none());
        db.import(&txs, &raw).unwrap();
        drop(db);
        let db = PqSidecars::open(dir.path()).unwrap();
        assert_eq!(db.read(&ids).unwrap(), records);
        db.prune(&ids[..1]).unwrap();
        assert!(db.read(&ids).is_none());
        assert_eq!(db.read(&ids[1..]).unwrap(), records[1..]);
    }

    #[test]
    fn staged_sidecar_is_visible_unstaged_on_reject_and_durable_on_commit() {
        let block: serde_json::Value = serde_json::from_str(include_str!(
            "../../../batcher/encoder/tests/encoder/fixtures/zenith-block.json"
        ))
        .unwrap();
        let mut tx: TxEip8141 = serde_json::from_value(block["transactions"][2].clone()).unwrap();
        let pk = tx.frames[0].data.slice(PROOF_CLAIM_LENGTH..PROOF_CLAIM_LENGTH + PUB_KEY_SIZE);
        tx.frames[0].data = tx.frames[0].data.slice(..PROOF_CLAIM_LENGTH);
        tx.nonce = 9101;
        let mut accepted = tx.clone();
        accepted.nonce = 9102;
        let make_envelope = |t: &TxEip8141| {
            let mut msg = [0; MESSAGE_LEN];
            msg[..32].copy_from_slice(t.signature_hash().as_slice());
            let mut out = b"PQS1".to_vec();
            out.extend_from_slice(&pk);
            out.extend_from_slice(&lean_sphincs::sign(&[11; SECRET_KEY_LEN], &msg).to_bytes());
            out.extend_from_slice(&alloy_eips::eip2718::Encodable2718::encoded_2718(t));
            out
        };
        let rejected_v = PqSidecars::verify_transport(&make_envelope(&tx)).unwrap();
        let accepted_v = PqSidecars::verify_transport(&make_envelope(&accepted)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = PqSidecars::open(dir.path()).unwrap();

        // Rejected pool admission unstages without persisting to redb.
        assert_eq!(db.stage(&rejected_v), Some(false));
        assert!(db.read(&[rejected_v.tx_hash()]).is_some());
        db.unstage(rejected_v.tx_hash());
        assert!(db.read(&[rejected_v.tx_hash()]).is_none());

        // Accepted pool admission is immediately readable and survives reopen via group commit.
        assert_eq!(db.stage(&accepted_v), Some(false));
        assert_eq!(db.stage(&accepted_v), Some(true));
        db.commit(&accepted_v).unwrap();
        assert!(db.read(&[accepted_v.tx_hash()]).is_some());
        drop(db);

        let reopened = PqSidecars::open(dir.path()).unwrap();
        assert!(reopened.read(&[rejected_v.tx_hash()]).is_none());
        assert!(reopened.read(&[accepted_v.tx_hash()]).is_some());
    }
}
