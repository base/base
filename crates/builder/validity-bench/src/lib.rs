#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod config;
pub use config::{
    BenchArgs, ChurnArgs, DEFAULT_BENCH_GAS_LIMIT, DENIM_SLOT_MILLIS, Diversity, DriverArgs,
    FlipPhase, GateKind, InjectPath, InsertOrigin, MAX_BENCH_PREDICATES, MIXED_PREDICATE_COUNTS,
    OutputArgs, PredicateCount, TrafficArgs, WorkloadArgs,
};

mod keys;
pub use keys::{DrawTag, KeyRole, SeedStream};

mod genesis;
pub use genesis::{
    BALANCE_GATE_OPEN, BenchGenesis, ETHER, FEE_RECIPIENT, FLIPPER_BALANCE, FundedAccounts,
    GenesisLayout, ORDINARY_SENDER_BALANCE, SINK, STORAGE_CONTRACT, STORAGE_WRITER_CODE, SlotSpace,
    VALIDITY_SENDER_BALANCE,
};

mod workload;
pub use workload::{GateFlip, TxClass, ValidityTx, Workload};

mod inject;
pub use inject::{
    InsertOutcome, PoolInserter, RejectionCount, RejectionTally, RpcSubmitter, ValidityIngress,
};

mod node;
pub use node::{
    BenchNode, ChainHead, ENGINE_TIMEOUT, ImportTimings, L1_BLOCK_INFO_DEPOSIT_TX,
    PARENT_BEACON_BLOCK_ROOT, StartedBuild,
};

mod traffic;
pub use traffic::{
    GateFlipper, ORDINARY_MAX_IN_FLIGHT, ORDINARY_TICK, OrdinaryTraffic, TrafficReport,
    TrafficTally,
};

mod churn;
pub use churn::{
    Churn, ChurnReport, IncludedValidity, LiveValidity, NonceReader, Recycle, TOPUP_BATCH,
    ValidityHashes, ValidityTracking,
};

mod process;
pub use process::{ProcessSample, RSS_SAMPLE_INTERVAL, RssPoint, RssSampler};

mod report;
pub use report::{
    BuildRecord, LoadReport, MachineInfo, MemoryReport, Occupancy, Percentiles, PhaseReport,
    SUMMARY_METRIC_FRAGMENTS, SetupReport, Summary,
};

mod runner;
pub use runner::{
    BenchSigners, CHURN_WORKERS, DEFAULT_LOG_FILTER, LOAD_BLOCK, METRIC_QUANTILES, ValidityBench,
};
