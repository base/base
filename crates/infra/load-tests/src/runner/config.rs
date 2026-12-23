use std::{path::PathBuf, time::Duration};

use alloy_primitives::{Address, U256};
use base_execution_txpool::ValidityOperator;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _, ser::SerializeMap};
use url::Url;

use crate::{
    config::{
        TxTypeConfig, ValidityConfig, ValiditySigningMode, WeightedTxType, ensure_nonzero,
        ensure_nonzero_when_set, ensure_ratio, validate_rpc_urls, validate_timing,
    },
    utils::{BaselineError, Result},
};

/// Source for a validity predicate's address, resolved per transaction at
/// prepare time (the concrete `from`/`to` are only known then).
///
/// Written in YAML as a bare string: the keywords `sender` or `recipient`, or
/// an explicit `0x` address literal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PredicateAddress {
    /// The transaction's sender (`from`).
    #[default]
    Sender,
    /// The transaction's recipient (`to`).
    Recipient,
    /// A fixed, pre-resolved address.
    Fixed(Address),
}

impl Serialize for PredicateAddress {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Sender => serializer.serialize_str("sender"),
            Self::Recipient => serializer.serialize_str("recipient"),
            Self::Fixed(address) => address.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PredicateAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            "sender" => Ok(Self::Sender),
            "recipient" => Ok(Self::Recipient),
            _ => raw.parse().map(Self::Fixed).map_err(|e| {
                D::Error::custom(format!("invalid validity predicate address '{raw}': {e}"))
            }),
        }
    }
}

/// Source for a validity predicate's storage slot, resolved per transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlotTemplate {
    /// A static slot index.
    Fixed {
        /// Slot index.
        value: U256,
    },
    /// A Solidity mapping slot `keccak256(key ++ mapping_slot)`, e.g. the
    /// `balanceOf` slot for a given key address.
    Mapping {
        /// Declared position of the mapping in contract storage.
        mapping_slot: U256,
        /// Mapping key address, resolved per transaction.
        #[serde(default)]
        key: PredicateAddress,
    },
}

/// Source for a storage predicate's comparison value, resolved per transaction.
///
/// Fixed values are written as numbers (`"0x1"`, `"42"`); the string `sender_parity`
/// selects [`Self::SenderParity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateValue {
    /// A fixed comparison value used by every transaction.
    Fixed(U256),
    /// The low bit of the transaction sender's address.
    ///
    /// This deterministically splits senders between values zero and one, which
    /// lets stress profiles keep both matching and parked transactions in the
    /// pool while a shared one-bit storage value changes.
    SenderParity,
}

impl PredicateValue {
    /// Resolves the comparison value for `sender`.
    pub fn resolve(self, sender: Address) -> U256 {
        match self {
            Self::Fixed(value) => value,
            Self::SenderParity => U256::from(sender.as_slice()[19] & 1),
        }
    }
}

impl Serialize for PredicateValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Fixed(value) => value.serialize(serializer),
            Self::SenderParity => serializer.serialize_str("sender_parity"),
        }
    }
}

impl<'de> Deserialize<'de> for PredicateValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Fixed(U256),
            Source(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Fixed(value) => Ok(Self::Fixed(value)),
            Raw::Source(source) if source == "sender_parity" => Ok(Self::SenderParity),
            Raw::Source(source) => Err(D::Error::custom(format!(
                "invalid storage predicate value source '{source}', expected 'sender_parity'"
            ))),
        }
    }
}

/// Bound for a `block_number` validity predicate.
///
/// A block-number predicate may target a fixed absolute block height, or an
/// offset that is resolved against the current chain height at submission time
/// (`current_block + offset`). The offset form makes delayed-validity spikes
/// self-configuring: it accounts for the variable number of funding/setup blocks
/// that run before measured submission begins.
///
/// Written in YAML as exactly one of `value` (absolute) or `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockNumberBound {
    /// A fixed, absolute block number used as-is.
    Absolute(U256),
    /// An offset added to the current block height when the template is
    /// resolved (`current_block + offset`).
    Offset(U256),
}

impl Serialize for BlockNumberBound {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            Self::Absolute(value) => map.serialize_entry("value", value)?,
            Self::Offset(offset) => map.serialize_entry("offset", offset)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for BlockNumberBound {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            value: Option<U256>,
            offset: Option<U256>,
        }
        let fields = Fields::deserialize(deserializer)?;
        match (fields.value, fields.offset) {
            (Some(value), None) => Ok(Self::Absolute(value)),
            (None, Some(offset)) => Ok(Self::Offset(offset)),
            _ => Err(D::Error::custom(
                "block_number predicate requires exactly one of 'value' or 'offset'",
            )),
        }
    }
}

/// A validity predicate template, deserialized directly from the `validity.predicates`
/// YAML entries.
///
/// Numeric values, slots, and masks accept hex (`0x`-prefixed), decimal, and other
/// radix-prefixed forms. Addresses and slots may remain symbolic
/// ([`PredicateAddress::Sender`], [`SlotTemplate::Mapping`]) and are resolved into
/// concrete `ValidityPredicate` values against each transaction at prepare time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ValidityPredicateTemplate {
    /// Balance comparison template.
    Balance {
        /// Account whose balance is read.
        #[serde(default)]
        address: PredicateAddress,
        /// Comparison operator (`<`, `<=`, `=`, `!=`, `>`, `>=`).
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Protocol-nonce comparison template.
    Nonce {
        /// Account whose protocol nonce is read.
        #[serde(default)]
        address: PredicateAddress,
        /// Comparison operator (`<`, `<=`, `=`, `!=`, `>`, `>=`).
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Storage comparison template.
    Storage {
        /// Contract whose storage is read.
        #[serde(default)]
        address: PredicateAddress,
        /// Storage slot source.
        slot: SlotTemplate,
        /// Optional bit mask; `None` uses the server default (all ones).
        #[serde(default)]
        mask: Option<U256>,
        /// Comparison operator (`<`, `<=`, `=`, `!=`, `>`, `>=`).
        op: ValidityOperator,
        /// Comparison value source.
        value: PredicateValue,
    },
    /// Block-number comparison template.
    ///
    /// Carries no address or slot: the block being built is read from the
    /// builder's context. The [`BlockNumberBound`] is either a fixed absolute
    /// value (same predicate for every transaction) or an offset resolved
    /// against the current chain height per prepare round.
    BlockNumber {
        /// Comparison operator (`<`, `<=`, `=`, `!=`, `>`, `>=`).
        op: ValidityOperator,
        /// Right-hand comparison bound (absolute value or runtime offset).
        #[serde(flatten)]
        bound: BlockNumberBound,
    },
}

/// Default maximum gas price cap (1000 gwei).
pub const DEFAULT_MAX_GAS_PRICE: u128 = 1_000_000_000_000;
/// Default per-sender in-flight limit, aligned with Reth's default account slots.
pub const DEFAULT_MAX_IN_FLIGHT_PER_SENDER: usize = 16;

/// Configuration for a load test run.
#[derive(Debug, Clone)]
pub struct LoadConfig {
    /// HTTP JSON-RPC endpoints used for sharded transaction submission.
    pub transaction_submission_rpcs: Vec<Url>,
    /// HTTP JSON-RPC endpoint used for read/query operations.
    pub query_rpc: Url,
    /// Optional HTTP JSON-RPC endpoints whose txpools should be cleared before a test.
    pub txpool_nodes: Vec<Url>,
    /// Chain ID.
    pub chain_id: u64,
    /// Number of test accounts to create.
    pub account_count: usize,
    /// Seed for deterministic account generation (used if mnemonic is None).
    pub seed: u64,
    /// Mnemonic phrase for deriving sender accounts.
    pub mnemonic: Option<String>,
    /// Offset into account derivation (skip first N accounts).
    pub sender_offset: usize,
    /// Transaction types with weights.
    pub transactions: Vec<WeightedTxType>,
    /// Optional gas-per-second target used to size each block's mempool floor.
    pub target_gps: Option<u64>,
    /// Optional block gas limit override used to size uncapped mempool inventory.
    pub block_gas_limit: Option<u64>,
    /// Expected cadence between canonical blocks.
    pub block_time: Duration,
    /// Optional fixed interval at which to submit `target_gps` worth of gas per elapsed time,
    /// instead of refilling once per observed block.
    pub steady_submission_interval: Option<Duration>,
    /// Benchmark-only control directory used to separate setup from measurement.
    pub separate_setup: Option<PathBuf>,
    /// Duration of the load test. `None` means run indefinitely until stopped.
    pub duration: Option<Duration>,
    /// Optional measured canonical block window size.
    pub measurement_blocks: Option<u64>,
    /// Maximum in-flight (unconfirmed) transactions per sender.
    pub max_in_flight_per_sender: usize,
    /// Optional ceiling on total in-flight (unconfirmed) transactions across all senders.
    ///
    /// Without this, the aggregate cap is implicitly `max_in_flight_per_sender *
    /// account_count`. Setting this bounds the open-loop headroom target
    /// independently of sender count, e.g. to protect a shared target node's
    /// mempool size regardless of how many senders are configured. `None` keeps
    /// the previous per-sender-derived behavior.
    pub max_total_in_flight: Option<usize>,
    /// Optional cap on concurrent outbound submission RPC requests across all
    /// sender workers.
    ///
    /// This throttles request *rate* to the submission endpoint(s) directly,
    /// independently of `max_in_flight_per_sender` / `max_total_in_flight`
    /// (which bound unconfirmed transactions, not outbound requests). Useful
    /// for staying under an RPC endpoint's rate limit without shrinking the
    /// in-flight inventory target. `None` leaves concurrency bounded by sender
    /// workers and the number of RPC chunks in each transaction batch.
    pub max_concurrent_submit_requests: Option<usize>,
    /// Maximum number of transactions in each JSON-RPC batch request.
    pub batch_size: usize,
    /// Maximum gas price cap to prevent overspending during congestion.
    pub max_gas_price: u128,
    /// Optional canonical `newHeads` WebSocket used for lightweight block-boundary pacing.
    pub canonical_heads_ws: Option<Url>,
    /// Fraction of transactions that draw a fresh recipient address instead of cycling through
    /// the sender pool. Used to drive account-trie fan-out for account-create workloads.
    pub fresh_recipient_ratio: f64,
    /// Fraction `0.0..=1.0` of senders routed through `base_sendRawTransactionValidity`.
    pub validity_ratio: f64,
    /// Sidecar signing strategy during staged signature rollout.
    pub validity_signing: ValiditySigningMode,
    /// Predicate templates attached to each validity-bearing transaction.
    pub validity_predicates: Vec<ValidityPredicateTemplate>,
    /// Fraction of validity senders in the priority-lead cohort.
    pub validity_priority_lead_ratio: f64,
    /// Priority-tip multiplier for the validity priority-lead cohort.
    pub validity_priority_lead_multiplier: u128,
    /// Priority-tip divisor for validity-cohort measured transactions.
    pub validity_priority_fee_divisor: u128,
    /// Payload generated for every priority-lead validity transaction instead of the weighted
    /// `transactions` mix. `None` keeps the lead cohort on the shared mix.
    pub validity_priority_lead_payload: Option<TxTypeConfig>,
}

impl LoadConfig {
    /// Creates a new load config for devnet.
    pub fn devnet() -> Self {
        Self {
            transaction_submission_rpcs: vec![
                "http://localhost:8545".parse().expect("valid default transaction_submission_rpc"),
            ],
            query_rpc: "http://localhost:8545".parse().expect("valid default query_rpc"),
            txpool_nodes: Vec::new(),
            chain_id: 84538453,
            account_count: 10,
            seed: 42,
            mnemonic: None,
            sender_offset: 0,
            transactions: vec![WeightedTxType { weight: 100, tx_type: TxTypeConfig::Transfer }],
            target_gps: None,
            block_gas_limit: None,
            block_time: Duration::from_secs(2),
            steady_submission_interval: None,
            separate_setup: None,
            duration: Some(Duration::from_secs(30)),
            measurement_blocks: None,
            max_in_flight_per_sender: DEFAULT_MAX_IN_FLIGHT_PER_SENDER,
            max_total_in_flight: None,
            max_concurrent_submit_requests: None,
            batch_size: crate::rpc::MAX_BATCH_RPC_SIZE,
            max_gas_price: DEFAULT_MAX_GAS_PRICE,
            canonical_heads_ws: None,
            fresh_recipient_ratio: 0.0,
            validity_ratio: 0.0,
            validity_signing: ValiditySigningMode::Adaptive,
            validity_predicates: Vec::new(),
            validity_priority_lead_ratio: 0.0,
            validity_priority_lead_multiplier: 1,
            validity_priority_fee_divisor: 1,
            validity_priority_lead_payload: None,
        }
    }

    /// Returns the first transaction submission endpoint.
    pub fn primary_submission_rpc(&self) -> &Url {
        self.transaction_submission_rpcs
            .first()
            .expect("LoadConfig::validate guarantees at least one submission RPC")
    }

    /// Validates every runtime invariant, so a `LoadConfig` built without [`TestConfig`] is
    /// checked too. Settings shared with [`TestConfig::validate`] use the same helpers.
    ///
    /// [`TestConfig`]: crate::TestConfig
    /// [`TestConfig::validate`]: crate::TestConfig::validate
    pub fn validate(&self) -> Result<()> {
        if self.transactions.is_empty() {
            return Err(BaselineError::Config("transactions must not be empty".into()));
        }
        for tx in &self.transactions {
            tx.tx_type.validate()?;
        }
        if let Some(payload) = &self.validity_priority_lead_payload {
            payload.validate()?;
        }
        let active = || self.transactions.iter().filter(|tx| tx.weight > 0);
        if self.validity_ratio > 0.0 && active().any(|tx| tx.tx_type.is_native()) {
            return Err(BaselineError::Config(
                "native EIP-8430 workloads cannot be combined with validity submission".into(),
            ));
        }
        for tx in active() {
            if let TxTypeConfig::UniswapV3 { native: true, router, token_in, token_out, .. } =
                &tx.tx_type
            {
                for other in active() {
                    let (other_router, other_in, other_out) = match &other.tx_type {
                        TxTypeConfig::UniswapV3 {
                            native: false,
                            router,
                            token_in,
                            token_out,
                            ..
                        }
                        | TxTypeConfig::AerodromeCl { router, token_in, token_out, .. } => {
                            (router, token_in, token_out)
                        }
                        _ => continue,
                    };
                    // Both directions spend allowance, so either token can overlap.
                    if router == other_router
                        && [token_in, token_out]
                            .iter()
                            .any(|token| *token == other_in || *token == other_out)
                    {
                        return Err(BaselineError::Config(
                            "native and ordinary swaps cannot share a router/token allowance"
                                .into(),
                        ));
                    }
                }
            }
        }
        ensure_nonzero(self.account_count, "account_count")?;
        ensure_nonzero(self.max_in_flight_per_sender, "max_in_flight_per_sender")?;
        ensure_nonzero_when_set(self.max_total_in_flight, "max_total_in_flight")?;
        ensure_nonzero_when_set(
            self.max_concurrent_submit_requests,
            "max_concurrent_submit_requests",
        )?;
        ensure_nonzero(self.batch_size, "batch_size")?;
        ensure_nonzero_when_set(self.target_gps, "target_gps")?;
        ensure_nonzero_when_set(self.block_gas_limit, "block_gas_limit")?;
        ensure_nonzero_when_set(self.measurement_blocks, "measurement_blocks")?;
        validate_timing(
            self.block_time,
            self.steady_submission_interval,
            self.target_gps,
            self.duration,
        )?;
        ensure_ratio(self.fresh_recipient_ratio, "fresh_recipient_ratio")?;
        ValidityConfig::check(
            self.validity_ratio,
            self.validity_priority_lead_ratio,
            self.validity_priority_lead_multiplier,
            self.validity_priority_fee_divisor,
            self.validity_priority_lead_payload.as_ref(),
            self.validity_predicates.len(),
        )?;
        validate_rpc_urls(
            &self.transaction_submission_rpcs,
            Some(&self.query_rpc),
            &self.txpool_nodes,
        )?;
        if self.canonical_heads_ws.as_ref().is_some_and(|url| !matches!(url.scheme(), "ws" | "wss"))
        {
            return Err(BaselineError::Config(
                "canonical_heads_ws must use ws:// or wss://".into(),
            ));
        }
        Ok(())
    }

    /// Sets the test to run indefinitely until stopped via the stop token or Ctrl-C.
    pub const fn with_continuous(mut self) -> Self {
        self.duration = None;
        self.measurement_blocks = None;
        self
    }

    /// Returns the effective in-flight capacity for `account_count` senders: the
    /// per-sender limit multiplied by the sender count, clamped by
    /// [`Self::max_total_in_flight`] when set.
    pub fn effective_in_flight_capacity(&self, account_count: usize) -> usize {
        let per_sender_capacity = self.max_in_flight_per_sender.saturating_mul(account_count);
        self.max_total_in_flight
            .map_or(per_sender_capacity, |max_total| per_sender_capacity.min(max_total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_in_flight_capacity_defaults_to_per_sender_times_count() {
        let config = LoadConfig { max_in_flight_per_sender: 128, ..LoadConfig::devnet() };
        assert_eq!(config.effective_in_flight_capacity(10), 1280);
    }

    #[test]
    fn effective_in_flight_capacity_clamps_to_max_total_in_flight() {
        let config = LoadConfig {
            max_in_flight_per_sender: 128,
            max_total_in_flight: Some(500),
            ..LoadConfig::devnet()
        };
        assert_eq!(config.effective_in_flight_capacity(10), 500, "clamped below per-sender total");
        assert_eq!(config.effective_in_flight_capacity(2), 256, "per-sender total stays below cap");
    }

    #[test]
    fn devnet_config_is_valid() {
        LoadConfig::devnet().validate().unwrap();
    }

    #[test]
    fn validate_rejects_invalid_runtime_settings() {
        let devnet = LoadConfig::devnet;
        let cases = [
            (
                "transaction_submission_rpcs must not be empty",
                LoadConfig { transaction_submission_rpcs: Vec::new(), ..devnet() },
            ),
            (
                "max_total_in_flight must be > 0 when set",
                LoadConfig { max_total_in_flight: Some(0), ..devnet() },
            ),
            (
                "max_concurrent_submit_requests must be > 0 when set",
                LoadConfig { max_concurrent_submit_requests: Some(0), ..devnet() },
            ),
            (
                "validity.priority_fee_divisor must be >= 1",
                LoadConfig { validity_priority_fee_divisor: 0, ..devnet() },
            ),
            (
                "steady_submission_interval must be > 0",
                LoadConfig { steady_submission_interval: Some(Duration::ZERO), ..devnet() },
            ),
            (
                "measurement_blocks must be > 0 when set",
                LoadConfig { measurement_blocks: Some(0), ..devnet() },
            ),
            (
                "query_rpc uses 'ws://'",
                LoadConfig { query_rpc: "ws://localhost:8546".parse().unwrap(), ..devnet() },
            ),
        ];
        for (expected, config) in cases {
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains(expected), "expected {expected:?}, got {error:?}");
        }
    }

    #[test]
    fn validate_rejects_lead_payload_without_lead_cohort_or_with_native_envelope() {
        let mut config = LoadConfig::devnet();
        config.validity_priority_lead_payload = Some(TxTypeConfig::RevertArb {
            contract: Address::repeat_byte(0x11),
            gas_limit: 2_000_000,
        });
        assert!(config.validate().is_err(), "no validity senders means no lead cohort");

        config.validity_ratio = 1.0;
        config.validity_predicates = vec![ValidityPredicateTemplate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            bound: BlockNumberBound::Absolute(U256::ZERO),
        }];
        assert!(config.validate().is_err(), "lead ratio of zero still has no lead cohort");

        config.validity_priority_lead_ratio = 0.5;
        config.validate().unwrap();

        config.validity_priority_lead_payload = Some(TxTypeConfig::Eip8430Transfer);
        assert!(config.validate().is_err(), "native envelopes cannot carry validity predicates");
    }

    #[test]
    fn with_continuous_clears_duration_and_measurement_blocks() {
        let mut config = LoadConfig::devnet();
        config.measurement_blocks = Some(250);

        let continuous = config.with_continuous();

        assert_eq!(continuous.duration, None);
        assert_eq!(continuous.measurement_blocks, None);
    }
}
