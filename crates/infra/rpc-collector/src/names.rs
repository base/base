/// Names of every emitted metric. Dashboards and alerts depend on these exact strings.
#[derive(Debug, Clone, Copy)]
pub struct MetricNames;

impl MetricNames {
    /// Gauge: L2 block gas limit.
    pub const BLOCK_GAS_LIMIT: &str = "base.gas.limit";
    /// Histogram: gas used by an L2 block.
    pub const BLOCK_GAS_USED: &str = "base.gas.used";
    /// Gauge: L2 block gas limit divided by the EIP-1559 elasticity.
    pub const BLOCK_GAS_TARGET: &str = "base.gas.target";
    /// Histogram: L2 base fee in wei.
    pub const BLOCK_BASE_GAS_FEE: &str = "base.gas.base.fee";
    /// Gauge: latest processed L2 block.
    pub const L2_LATEST_BLOCK: &str = "base.l2.collector.block";
    /// Gauge: latest processed L1 block.
    pub const L1_LATEST_BLOCK: &str = "base.l1.collector.block";
    /// Count: transactions in an L2 block.
    pub const TRANSACTION_COUNT: &str = "base.transactions";
    /// Histogram: L1 gas used by an L2 transaction.
    pub const L1_GAS_USED_BY_TXN: &str = "base.txn.l1.gas.used";
    /// Count: incremented by the numeric transaction type, tagged `txnType`.
    pub const TRANSACTION_TYPE: &str = "base.txn.type";
    /// Histogram: priority fee cap in gwei, tagged `txnType`.
    pub const TRANSACTION_MAX_PRIORITY_FEE: &str = "base.txn.gas.priorityfee";
    /// Histogram: gas fee cap in gwei, tagged `txnType`.
    pub const TRANSACTION_GAS_PRICE_MAX: &str = "base.txn.gas.maximum";
    /// Histogram: effective gas price in gwei, tagged `txnType`.
    pub const TRANSACTION_GAS_PRICE: &str = "base.txn.gas.price";
    /// Gauge: priority fees paid in an L2 block, in gwei.
    pub const TRANSACTION_TOTAL_PRI_FEES: &str = "base.txn.gas.totalpriorityfee";
    /// Histogram: L2 execution fee of a transaction in gwei.
    pub const TRANSACTION_L2_FEES: &str = "base.txn.l2.fees";
    /// Gauge: sequencer fee vault balance in ether.
    pub const SEQUENCER_BALANCE: &str = "base.sequencer.vault.balance";
    /// Gauge: base fee vault balance in ether.
    pub const BASE_FEE_BALANCE: &str = "base.base.fee.vault.balance";
    /// Gauge: L1 fee vault balance in ether.
    pub const L1_FEE_BALANCE: &str = "base.l1.fee.vault.balance";
    /// Count: withdrawals initiated on L2.
    pub const WITHDRAWAL_INITIATED_COUNT: &str = "base.withdrawal.initiated.count";
    /// Count: withdrawals finalized on L1.
    pub const WITHDRAWAL_FINALIZED_COUNT: &str = "base.withdrawal.finalized.count";
    /// Count: deposits initiated on L1.
    pub const DEPOSIT_INITIATED_COUNT: &str = "base.deposit.initiated.count";
    /// Count: deposits finalized on L2.
    pub const DEPOSIT_FINALIZED_COUNT: &str = "base.deposit.finalized.count";
    /// Gauge: L1 base fee known to L2, in wei.
    pub const L1_BASE_FEE: &str = "base.l1.base.fee";
    /// Gauge: L1 blob base fee known to L2, in wei.
    pub const L1_BLOB_BASE_FEE: &str = "base.l1.blob.base.fee";
    /// Gauge: proposer balance in ether.
    pub const PROPOSER_BALANCE: &str = "base.proposer.balance";
    /// Gauge: batcher balance in ether.
    pub const BATCH_BALANCE: &str = "base.batch.balance";
    /// Count: successful L2 transactions.
    pub const TRANSACTIONS_SUCCESS: &str = "base.l2.txn.success";
    /// Count: failed L2 transactions.
    pub const TRANSACTIONS_FAILED: &str = "base.l2.txn.failed";
    /// Gauge: L2 block of the latest output proposal.
    pub const OUTPUT_ORACLE_LATEST_BLOCK: &str = "base.output.latest.block";
    /// Count: proofs accepted by registered games, tagged `proof_type`.
    pub const AGGREGATE_VERIFIER_PROVED_COUNT: &str = "base.aggregate_verifier.proved.count";
    /// Count: challenges of registered games.
    pub const AGGREGATE_VERIFIER_CHALLENGED_COUNT: &str =
        "base.aggregate_verifier.challenged.count";
    /// Count: batch inbox bytes from senders other than the batcher.
    pub const BATCH_SENT_BY_NON_BATCH_SENDER: &str = "base.batch.inbox.unknown";
    /// Count: batch inbox bytes from the batcher.
    pub const BATCH_SENT_BY_BATCH_SENDER: &str = "base.batch.inbox.batcher";
    /// Count: failed snapshot checks.
    pub const SNAPSHOT_ERROR: &str = "base.snapshot.error";
    /// Gauge: Unix timestamp of the latest snapshot.
    pub const SNAPSHOT_SUCCESS: &str = "base.snapshot.time";
    /// Gauge: age of the latest snapshot in seconds.
    pub const SNAPSHOT_AGE: &str = "base.snapshot.age";
    /// Gauge: size of the latest snapshot in bytes.
    pub const SNAPSHOT_SIZE: &str = "base.snapshot.size";
    /// Histogram: L1 data fee of an L2 transaction in gwei.
    pub const L1_FEE: &str = "base.l2.da.fee";
    /// Count: L1 data fees in whole gwei.
    pub const L1_FEE_TOTAL: &str = "base.l2.da.total.fee";
    /// Count: `FeesDisbursed` events.
    pub const FEES_DISBURSED_COUNT: &str = "base.fees.disbursed.count";
    /// Count: `ReceivedFunds` events, tagged `sender` and `amount`.
    pub const RECEIVED_FUNDS_COUNT: &str = "base.received.funds.count";
    /// Count: `SentProfit` events, tagged `profitWallet`, `success` and `balanceSent`.
    pub const SENT_PROFIT_COUNT: &str = "base.sent.profit.count";
    /// Count: L2 blocks holding only system transactions.
    pub const EMPTY_BLOCKS: &str = "base.blocks.empty";
    /// Histogram: depth of a detected reorg in blocks.
    pub const REORG_DEPTH: &str = "base.reorg.depth";
    /// Gauge: EIP-1559 elasticity.
    pub const ELASTICITY: &str = "base.elasticity";
    /// Gauge: minimum L2 base fee in wei.
    pub const MIN_BASE_FEE: &str = "base.gas.minbasefee";
    /// Gauge: data availability footprint of an L2 block.
    pub const DA_FOOTPRINT: &str = "base.gas.dafootprint";
    /// Gauge: data availability footprint gas scalar.
    pub const DA_FOOTPRINT_GAS_SCALAR: &str = "base.gas.dafootprintscalar";
    /// Gauge: latest shadow builder block.
    pub const SHADOW_BUILDER_LATEST_BLOCK: &str = "base.shadow.builder.latest.num";
    /// Gauge: Unix timestamp of the latest shadow builder block.
    pub const SHADOW_BUILDER_LATEST_TIME: &str = "base.shadow.builder.latest.time";
    /// Gauge: age of the latest shadow builder block in seconds.
    pub const SHADOW_BUILDER_LAG_SECONDS: &str = "base.shadow.builder.lag.seconds";
    /// Gauge: latest block of a shadow builder within its grace period.
    pub const SHADOW_BUILDER_HEALTHY: &str = "base.shadow.builder.healthy";
    /// Count: shadow builder polls past the grace period.
    pub const SHADOW_BUILDER_STALL: &str = "base.shadow.builder.stall";
    /// Count: failed shadow builder polls.
    pub const SHADOW_BUILDER_ERROR: &str = "base.shadow.builder.error";
    /// Count: rate-limited shadow builder polls.
    pub const SHADOW_BUILDER_RATE_LIMITED: &str = "base.shadow.builder.ratelimited";
    /// Gauge: transactions in the latest shadow block.
    pub const SHADOW_BLOCK_TX_COUNT: &str = "base.shadow.block.tx.count";
    /// Gauge: gas used by the latest shadow block.
    pub const SHADOW_BLOCK_GAS_USED: &str = "base.shadow.block.gas.used";
    /// Histogram: transactions per shadow block.
    pub const SHADOW_BLOCK_TX_COUNT_PER_BLOCK: &str = "base.shadow.block.tx.per_block";
    /// Histogram: gas used per shadow block.
    pub const SHADOW_BLOCK_GAS_USED_PER_BLOCK: &str = "base.shadow.block.gas.per_block";
    /// Gauge: runs of non-increasing priority fees in a shadow block.
    pub const SHADOW_BLOCK_PRIORITY_FEE_DESCENTS: &str = "base.shadow.block.priorityfee.descents";
    /// Count: shadow blocks too old to attribute to the builder.
    pub const SHADOW_BLOCK_STALE: &str = "base.shadow.block.stale";
    /// Count: failed shadow block reads.
    pub const SHADOW_BLOCK_ERROR: &str = "base.shadow.block.error";
    /// Gauge: latest block of a node.
    pub const NODE_LATEST_BLOCK: &str = "base.node.latest.num";
    /// Gauge: Unix timestamp of a node's latest block.
    pub const NODE_LATEST_TIME: &str = "base.node.latest.time";
    /// Gauge: latest block of a node within its grace period.
    pub const NODE_HEALTHY: &str = "base.node.healthy";
    /// Count: node polls past the grace period.
    pub const NODE_STALL: &str = "base.node.stall";
    /// Count: failed node polls.
    pub const NODE_ERROR: &str = "base.node.error";
    /// Count: rate-limited node polls.
    pub const NODE_RATE_LIMITED: &str = "base.node.ratelimited";
    /// Gauge: blocks a node is behind the sequencer.
    pub const NODE_SEQUENCER_DELTA: &str = "base.node.sequencer.delta";
    /// Gauge: latest sequencer block.
    pub const SEQUENCER_LATEST_BLOCK: &str = "base.sequencer.latest.num";
    /// Gauge: Unix timestamp of the latest sequencer block.
    pub const SEQUENCER_LATEST_TIME: &str = "base.sequencer.latest.time";
}
