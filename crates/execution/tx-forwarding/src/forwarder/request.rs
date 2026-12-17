//! What a forwarder sends: one JSON-RPC call to one destination.

use std::sync::{Arc, OnceLock};

use alloy_primitives::TxHash;
use base_execution_txpool::{NoExtensions, ValidatedTransaction};
use jsonrpsee::core::params::ArrayParams;
use serde::Serialize;
use serde_json::value::RawValue;

/// One JSON-RPC call relayed to one forwarding destination.
///
/// This is the only thing a [`DestinationForwarder`](super::DestinationForwarder) knows about what
/// it carries. Batching, rate limiting, retries, metrics and shutdown are all expressed over this
/// trait, so a producer that is not the transaction pool can drive the same transport.
///
/// This crate only ever names [`InsertValidatedTransaction`]. Downstream node builds implement it
/// on their own message type to relay additional methods over one ordered per-destination queue.
///
/// `Sync` is required because the forwarder holds a borrow of its buffer across the await on an
/// in-flight batch.
pub trait ForwardRequest: Send + Sync + 'static {
    /// JSON-RPC method this call invokes.
    ///
    /// Read per request rather than per batch, so one batch may mix methods. Batch entries are
    /// executed in order by the server, which is what lets a producer rely on submission order
    /// between different kinds of call to the same destination.
    fn method(&self) -> &'static str;

    /// Positional parameters for the call.
    ///
    /// Fallible because serialization is: a producer that hands over an unserializable payload must
    /// cost its batch, not panic the forwarder task.
    fn params(&self) -> Result<ArrayParams, serde_json::Error>;

    /// Transaction this call concerns, for metrics and transaction events.
    ///
    /// [`None`] for a call not attributable to a single transaction.
    fn tx_hash(&self) -> Option<TxHash>;

    /// The serialized transaction, when this call is a `base_insertValidatedTransaction` that may
    /// instead travel in one `base_insertValidatedTransactions` call with the rest of its batch.
    ///
    /// A batch uses that method only when every call in it returns [`Some`]; the default [`None`]
    /// keeps the call in a JSON-RPC batch of individual calls.
    fn batched_insert(&self) -> Option<Result<Box<RawValue>, serde_json::Error>> {
        None
    }

    /// Shared-ownership variant of [`Self::batched_insert`] so a single serialized JSON payload can
    /// be fanned out across all destinations without copying the underlying string.
    fn batched_insert_arc(&self) -> Option<Result<Arc<RawValue>, serde_json::Error>> {
        self.batched_insert().map(|res| res.map(Arc::from))
    }
}

/// A `base_insertValidatedTransaction` call.
///
/// Pairs the wire form with its hash because the hash is not recoverable from
/// [`ValidatedTransaction`] without re-decoding `raw`, and every send path needs it for metrics and
/// event attribution.
#[derive(Debug, Clone)]
pub struct InsertValidatedTransaction<E = NoExtensions> {
    /// The transaction in builder-RPC wire form.
    pub transaction: ValidatedTransaction<E>,
    /// Hash of the transaction being forwarded.
    pub tx_hash: TxHash,
}

impl<E> ForwardRequest for InsertValidatedTransaction<E>
where
    E: Serialize + Send + Sync + 'static,
{
    fn method(&self) -> &'static str {
        "base_insertValidatedTransaction"
    }

    fn params(&self) -> Result<ArrayParams, serde_json::Error> {
        let mut params = ArrayParams::new();
        params.insert(&self.transaction)?;
        Ok(params)
    }

    fn tx_hash(&self) -> Option<TxHash> {
        Some(self.tx_hash)
    }

    fn batched_insert(&self) -> Option<Result<Box<RawValue>, serde_json::Error>> {
        Some(serde_json::value::to_raw_value(&self.transaction))
    }
}

/// Reference-counted [`InsertValidatedTransaction`] whose JSON representation is serialized once
/// and shared across all forwarding destinations.
#[derive(Debug)]
pub struct SharedValidatedTransaction<E = NoExtensions> {
    inner: Arc<SharedValidatedTransactionInner<E>>,
}

#[derive(Debug)]
struct SharedValidatedTransactionInner<E> {
    insert: InsertValidatedTransaction<E>,
    raw_json: OnceLock<Result<Arc<RawValue>, String>>,
}

impl<E> Clone for SharedValidatedTransaction<E> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl<E> SharedValidatedTransaction<E> {
    /// Wraps an [`InsertValidatedTransaction`] for shared fan-out with lazy once-only JSON
    /// serialization.
    pub fn new(insert: InsertValidatedTransaction<E>) -> Self {
        Self {
            inner: Arc::new(SharedValidatedTransactionInner { insert, raw_json: OnceLock::new() }),
        }
    }

    /// Wraps an [`InsertValidatedTransaction`] and eagerly serializes its JSON representation on
    /// the calling blocking thread so async forwarders reuse the shared [`Arc<RawValue>`].
    pub fn pre_serialized(insert: InsertValidatedTransaction<E>) -> Self
    where
        E: Serialize,
    {
        let raw_json = OnceLock::new();
        let serialized = serde_json::value::to_raw_value(&insert.transaction)
            .map(Arc::from)
            .map_err(|err| err.to_string());
        let _ = raw_json.set(serialized);
        Self { inner: Arc::new(SharedValidatedTransactionInner { insert, raw_json }) }
    }

    /// Returns the forwarded transaction's hash.
    pub fn tx_hash(&self) -> TxHash {
        self.inner.insert.tx_hash
    }
}

impl<E> ForwardRequest for SharedValidatedTransaction<E>
where
    E: Serialize + Send + Sync + 'static,
{
    fn method(&self) -> &'static str {
        self.inner.insert.method()
    }

    fn params(&self) -> Result<ArrayParams, serde_json::Error> {
        let mut params = ArrayParams::new();
        match self.batched_insert_arc() {
            Some(Ok(raw)) => {
                params.insert(raw.as_ref())?;
                Ok(params)
            }
            Some(Err(err)) => Err(err),
            None => self.inner.insert.params(),
        }
    }

    fn tx_hash(&self) -> Option<TxHash> {
        Some(self.inner.insert.tx_hash)
    }

    fn batched_insert(&self) -> Option<Result<Box<RawValue>, serde_json::Error>> {
        self.batched_insert_arc()
            .map(|res| res.and_then(|arc| RawValue::from_string(arc.get().to_owned())))
    }

    fn batched_insert_arc(&self) -> Option<Result<Arc<RawValue>, serde_json::Error>> {
        let cached = self.inner.raw_json.get_or_init(|| {
            serde_json::value::to_raw_value(&self.inner.insert.transaction)
                .map(Arc::from)
                .map_err(|err| err.to_string())
        });
        Some(match cached {
            Ok(raw) => Ok(Arc::clone(raw)),
            Err(msg) => Err(serde::ser::Error::custom(msg)),
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256, Bytes};
    use jsonrpsee::core::traits::ToRpcParams;
    use serde_json::{Value, json};

    use super::*;

    fn insert(tx_hash: TxHash) -> InsertValidatedTransaction {
        InsertValidatedTransaction {
            transaction: ValidatedTransaction {
                sender: Address::repeat_byte(0x11),
                raw: Bytes::from_static(&[0x02, 0x03]),
                metering: None,
                extensions: NoExtensions {},
            },
            tx_hash,
        }
    }

    /// The params must reach the wire as the single-element positional array the builder RPC
    /// expects, not as a bare transaction object. A mismatch here fails only at runtime, against a
    /// real peer, so it is asserted on the serialized form rather than on the builder call.
    #[test]
    fn params_serialize_as_a_single_positional_argument() {
        let raw = insert(B256::repeat_byte(0xaa))
            .params()
            .expect("serializable")
            .to_rpc_params()
            .expect("valid params")
            .expect("params present");
        let encoded: Value = serde_json::from_str(raw.get()).expect("valid json");

        assert_eq!(encoded.as_array().expect("positional array").len(), 1);
        assert_eq!(encoded[0]["sender"], json!("0x1111111111111111111111111111111111111111"));
    }

    #[test]
    fn insert_reports_its_method_and_hash() {
        let hash = B256::repeat_byte(0xbb);
        let request = insert(hash);

        assert_eq!(request.method(), "base_insertValidatedTransaction");
        assert_eq!(request.tx_hash(), Some(hash));
    }
}
