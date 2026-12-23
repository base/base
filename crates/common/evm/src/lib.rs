#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub use base_common_genesis::BaseFeature;

mod spec;
pub use spec::BaseSpecId;

mod canyon;
pub use canyon::Canyon;

mod everest;
pub use everest::Everest;

mod base_time;
pub use base_time::{BaseTime, BaseTimeTransitionError};

mod transaction;
pub use transaction::{BaseTxEnvelope, TxBaseEnv, TxBaseSimulation, TxBaseSimulationMode};

mod handler;
pub use handler::BaseTxHandlerHooks;

mod precompiles;

pub use base_common_precompiles::BerylPrecompileMetricsObserver;

mod l1_block;
pub use l1_block::L1Block;

mod executor;
pub use executor::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseExecutedTx, BaseTxSimulationInBlock,
    BlockExecutionResult, BlockGasLimitExceeded, CumulativeGasOverflow, DaFootprintAboveGasLimit,
    PreExecutionError,
};

#[cfg(feature = "std")]
mod base_tx;
#[cfg(feature = "std")]
pub use base_tx::{Evm2CallHost, TxBaseHandler, TxBasePrepared, TxBaseSettlement};

mod registry;

pub use base_common_base_tx::{IntrinsicGas, TxBaseGasSchedule};

mod nonce_manager;
pub use nonce_manager::{NonceManager, NonceOverflow};

mod transition;
pub use transition::{BaseBlockState, BaseForkActivations, IrregularStateChange};

mod types;
pub use types::{BaseEvmExt, BaseEvmTypes, BaseTxResultExt, MeteredGasEvmTypes, MeteredGasReport};

#[cfg(feature = "reth")]
mod reth;
