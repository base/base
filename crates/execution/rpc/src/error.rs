//! RPC errors specific to Base.

use std::convert::Infallible;

use alloy_json_rpc::ErrorPayload;
use alloy_primitives::Bytes;
use alloy_rpc_types_eth::{BlockError, error::EthRpcErrorCode};
use alloy_transport::{RpcError, TransportErrorKind};
use base_execution_evm::BaseBlockExecutionError;
use evm2::interpreter::InstrStop;
use reth_errors::ProviderError;
use reth_evm::BlockExecutionError;
use reth_jsonrpsee_types::error::INTERNAL_ERROR_CODE;
use reth_rpc_eth_api::{AsEthApiError, EthTxEnvError, TransactionConversionError};
use reth_rpc_eth_types::{
    EthApiError,
    error::api::{FromEvmHalt, FromRevert},
};
use reth_rpc_server_types::result::{internal_rpc_err, rpc_err};

/// Base-specific errors, that extend [`EthApiError`].
#[derive(Debug, thiserror::Error)]
pub enum BaseEthApiError {
    /// L1 ethereum error.
    #[error(transparent)]
    Eth(#[from] EthApiError),
    /// EVM error originating from invalid Base data.
    #[error(transparent)]
    Evm(#[from] BaseBlockExecutionError),
    /// Thrown when calculating L1 gas fee.
    #[error("failed to calculate l1 gas fee")]
    L1BlockFeeError,
    /// Thrown when calculating L1 gas used
    #[error("failed to calculate l1 gas used")]
    L1BlockGasError,
    /// Base-specific transaction rejection.
    #[error(transparent)]
    InvalidTransaction(#[from] BaseInvalidTransactionError),
    /// Sequencer client error.
    #[error(transparent)]
    Sequencer(#[from] SequencerClientError),
    /// `eth_createAccessList` traced the call this many times without the access list settling.
    #[error("access list did not stabilize after {0} traced runs")]
    AccessListUnstable(usize),
}

impl AsEthApiError for BaseEthApiError {
    fn as_err(&self) -> Option<&EthApiError> {
        match self {
            Self::Eth(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BaseEthApiError> for reth_jsonrpsee_types::error::ErrorObject<'static> {
    fn from(err: BaseEthApiError) -> Self {
        match err {
            BaseEthApiError::Eth(err) => err.into(),
            BaseEthApiError::InvalidTransaction(err) => err.into(),
            BaseEthApiError::Evm(_)
            | BaseEthApiError::L1BlockFeeError
            | BaseEthApiError::L1BlockGasError
            | BaseEthApiError::AccessListUnstable(_) => internal_rpc_err(err.to_string()),
            BaseEthApiError::Sequencer(err) => err.into(),
        }
    }
}

/// Base-specific invalid transaction errors
#[derive(thiserror::Error, Debug)]
pub enum BaseInvalidTransactionError {
    /// A deposit transaction was submitted as a system transaction post-regolith.
    #[error("no system transactions allowed after regolith")]
    DepositSystemTxPostRegolith,
    /// A deposit transaction halted post-regolith
    #[error("deposit transaction halted after regolith")]
    HaltedDepositPostRegolith,
    /// The encoded transaction was missing during evm execution.
    #[error("missing enveloped transaction bytes")]
    MissingEnvelopedTx,
}

impl From<BaseInvalidTransactionError> for reth_jsonrpsee_types::error::ErrorObject<'static> {
    fn from(err: BaseInvalidTransactionError) -> Self {
        match err {
            BaseInvalidTransactionError::DepositSystemTxPostRegolith
            | BaseInvalidTransactionError::HaltedDepositPostRegolith
            | BaseInvalidTransactionError::MissingEnvelopedTx => {
                rpc_err(EthRpcErrorCode::TransactionRejected.code(), err.to_string(), None)
            }
        }
    }
}

/// Error type when interacting with the Sequencer
#[derive(Debug, thiserror::Error)]
pub enum SequencerClientError {
    /// Wrapper around an [`RpcError<TransportErrorKind>`].
    #[error(transparent)]
    HttpError(#[from] RpcError<TransportErrorKind>),
}

impl From<SequencerClientError> for reth_jsonrpsee_types::error::ErrorObject<'static> {
    fn from(err: SequencerClientError) -> Self {
        match err {
            SequencerClientError::HttpError(RpcError::ErrorResp(ErrorPayload {
                code,
                message,
                data,
            })) => reth_jsonrpsee_types::error::ErrorObject::owned(code as i32, message, data),
            err => reth_jsonrpsee_types::error::ErrorObject::owned(
                INTERNAL_ERROR_CODE,
                err.to_string(),
                None::<String>,
            ),
        }
    }
}

impl From<BlockExecutionError> for BaseEthApiError {
    fn from(err: BlockExecutionError) -> Self {
        Self::Eth(err.into())
    }
}

impl FromEvmHalt<InstrStop> for BaseEthApiError {
    fn from_evm_halt(halt: InstrStop, gas_limit: u64) -> Self {
        EthApiError::from_evm_halt(halt, gas_limit).into()
    }
}

impl FromRevert for BaseEthApiError {
    fn from_revert(output: Bytes) -> Self {
        Self::Eth(EthApiError::from_revert(output))
    }
}

impl From<TransactionConversionError> for BaseEthApiError {
    fn from(value: TransactionConversionError) -> Self {
        Self::Eth(EthApiError::from(value))
    }
}

impl From<EthTxEnvError> for BaseEthApiError {
    fn from(value: EthTxEnvError) -> Self {
        Self::Eth(EthApiError::from(value))
    }
}

impl From<ProviderError> for BaseEthApiError {
    fn from(value: ProviderError) -> Self {
        Self::Eth(EthApiError::from(value))
    }
}

impl From<BlockError> for BaseEthApiError {
    fn from(value: BlockError) -> Self {
        Self::Eth(EthApiError::from(value))
    }
}

impl From<Infallible> for BaseEthApiError {
    fn from(value: Infallible) -> Self {
        match value {}
    }
}
