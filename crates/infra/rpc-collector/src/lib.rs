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
pub use units::Wei;

mod collector;
#[cfg(test)]
pub use collector::MockRecorder;
pub use collector::{Collector, Recorder};

mod recorders;
pub use recorders::{BalanceRecorder, LatestBlockRecorder};

mod health;
pub use health::HealthServer;

mod tasks;
pub use tasks::TaskGroup;

mod service;
pub use service::RpcCollector;

#[cfg(test)]
pub mod test_utils;
