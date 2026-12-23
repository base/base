#![doc = include_str!("../README.md")]

mod config;
pub use config::{
    CanaryBuilder, CanaryBuilders, ContractBalanceCall, List, Optional, OutputSource,
    RpcCollectorArgs,
};

mod contracts;
pub use contracts::{
    IAggregateVerifier, IBalanceTracker, IDisputeGameFactory, IFaultDisputeGame, IFeeDisburser,
    IGasPriceOracle, IL1Block, IL1StandardBridge, IL2OutputOracle, IL2StandardBridge,
    IL2ToL1MessagePasser, IOptimismPortal, ISystemConfig,
};

mod metrics;
pub use metrics::{DefaultTags, Metrics, StatsdArgs};

mod names;
pub use names::MetricNames;

mod rpc;
pub use rpc::{HttpTransport, Rpc, RpcUrl};

mod units;
pub use units::{UnixTime, Wei};

mod collector;
#[cfg(test)]
pub use collector::MockRecorder;
pub use collector::{Collector, Recorder};

mod recorders;
pub use recorders::{
    AggregateVerifierRecorder, BalanceRecorder, BatchRecorder, DaFootprintScalarRecorder,
    EventCountRecorder, EventRule, EventTags, GasPriceOracleRecorder, GasTargetRecorder,
    L2BlockRecorder, L2ReceiptsRecorder, LatestBlockRecorder, OutputRecorder, ReorgRecorder,
};

mod health;
pub use health::HealthServer;

mod tasks;
pub use tasks::TaskGroup;

mod node_health;
pub use node_health::{Node, NodeHealthChecker};

mod shadow_builder;
pub use shadow_builder::ShadowBuilderMonitor;

mod shadow_block;
pub use shadow_block::ShadowBlockComposer;

mod snapshots;
pub use snapshots::{ProfileSizes, SnapshotsCollector, V2Component, V2Snapshot};

mod service;
pub use service::RpcCollector;

#[cfg(test)]
pub mod test_utils;
