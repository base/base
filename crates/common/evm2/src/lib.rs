#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub use base_common_genesis::{BaseFeature, BaseUpgrade};

mod l1block;
pub use l1block::L1BlockInfo;

mod metered_gas;
pub use metered_gas::MeteredGas;

mod spec;
pub use spec::BaseSpecId;

mod canyon;
pub use canyon::Canyon;

mod base_time;
pub use base_time::{BaseTime, BaseTimeTransitionError};

mod simulation;
pub use simulation::SimulationEncoding;

mod transaction;
pub use transaction::BaseTxEnvelope;

mod handler;
pub use handler::BaseTxHandlerHooks;

mod precompiles;

mod executor;
pub use executor::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseBlockGas, BlockExecutionResult,
    BlockGasLimitExceeded, CumulativeGasOverflow, DaFootprintAboveGasLimit, PreExecutionError,
};

mod registry;

mod transition;
pub use transition::{BaseForkActivations, IrregularStateChange};

mod types;
pub use types::{BaseEvmExt, BaseEvmTypes, BaseTxResultExt};

mod factory;
pub use factory::BaseEvmFactory;

mod beryl_metrics;
pub use beryl_metrics::BerylPrecompileMetricsObserver;

/// EVM2 configured for Base.
pub type BaseEvm<'a> = evm2::Evm<'a, BaseEvmTypes>;
/// Base transaction environment used by Reth.
pub type BaseTxEnv = BaseTxEnvelope;
/// Base executable transaction.
pub type BaseTransaction = BaseTxEnvelope;
pub use base_common_consensus::DEPOSIT_TX_TYPE_ID as DEPOSIT_TRANSACTION_TYPE;

/// Base fork and network configuration for the EVM2 precompile provider.
pub type BasePrecompiles = base_common_precompiles::BasePrecompiles<BaseSpecId>;
