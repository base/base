//! `eth_call` and `eth_estimateGas` for Base transaction requests (`type: 0x79` or
//! account-abstraction fields), as base-reth's `TxBaseGasEstimator` answers them: the request
//! becomes an unsigned Base transaction with stub authentication, and the executor's read-only
//! simulation runs it once (`eth_call`) or searches its call pool (`eth_estimateGas`).

use std::fmt::Display;

use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_rpc_types_eth::{BlockOverrides, state::StateOverride};
use base_common_consensus::{AccountChange, Call, TxBase, TxBaseConstants, TxBaseSigned, TxBaseStructure};
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::{NonceOverflow, TxBaseError, TxBaseExecutor, TxBaseSimulation};
use evm2::registry::HandlerError;
use serde_json::{Value, json};

use super::{
    call::{CallKind, RPC_GAS_CAP},
    param,
};
use crate::{Node, RpcError};

/// Filler byte of the authentication stubs a simulation prices in place of signatures.
const STUB_AUTH_FILL: u8 = 0xff;
/// Length of a secp256k1 signature, `r || s || v`.
const K1_SIGNATURE_LEN: usize = 65;
/// Length of the authenticator selector that prefixes a named account's authentication.
const AUTHENTICATOR_SELECTOR_LEN: usize = 20;

impl Node {
    /// base-reth's `TxBaseEthApiExt::call` / `estimate_gas` for a Base transaction request:
    /// the Everest gate, then `TxBaseGasEstimator::simulate` at block `p[1]` with the state and
    /// block overrides `p[2]` and `p[3]`. `eth_call` answers the final call's output,
    /// `eth_estimateGas` the gas the simulation reports.
    pub(super) fn base_tx_simulate(
        &self,
        p: &Value,
        request: &BaseTransactionRequest,
        mode: TxBaseSimulation,
    ) -> Result<Value, RpcError> {
        let state_overrides: Option<StateOverride> = param(p, 2)?;
        let block_overrides: Option<BlockOverrides> = param(p, 3)?;
        let _ = self.everest_gate(p.get(1))?;
        let mut block = self.call_block(p.get(1), true)?;
        // The gas cap and the validity window read the block before its overrides, except a
        // `time` override, which the window honors.
        let block_gas_limit: u64 = block.env.gas_limit.saturating_to();
        let now = block_overrides.as_ref().and_then(|overrides| overrides.time).unwrap_or(block.env.timestamp.saturating_to());
        if let Some(overrides) = &block_overrides {
            Self::apply_block_overrides(&mut block.env, overrides);
        }
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block.parent)?;
        let simulate = || -> Result<Value, RpcError> {
            // An estimate environment keeps the fork's EIP-7825 cap, which bounds the simulation.
            let mut evm = self.call_evm(&chain, &state, &block, CallKind::Estimate);
            let gas_cap = block_gas_limit.min(evm.version().tx_gas_limit_cap).min(RPC_GAS_CAP);
            let (signed, sender) = Self::base_tx_simulation_tx(request, self.spec.chain_id, gas_cap)?;
            // The rules pool admission applies that the simulation itself skips.
            signed.validate_timestamp(now.saturating_mul(1_000)).map_err(Self::invalid_base_tx)?;
            let tx = signed.tx();
            if !tx.nonce_key.is_zero() && tx.account_changes.iter().any(|change| matches!(change, AccountChange::Delegation(_))) {
                return Err(Self::invalid_base_tx(TxBaseError::DelegationRequiresProtocolNonce));
            }
            if let Some(overrides) = &block_overrides {
                Self::apply_block_hash_overrides(&chain, &mut evm, overrides, block.parent.number());
            }
            self.apply_forecast(&mut evm, &block)?;
            if let Some(overrides) = &state_overrides {
                Self::apply_state_overrides(&mut evm, overrides)?;
            }
            let result = TxBaseExecutor::simulate(&mut evm, &signed, sender, mode)
                .map_err(|error| Self::base_tx_rejected(error, sender))?;
            if !result.status {
                return Err(Self::failure(&result, result.tx_gas_used()));
            }
            Ok(match mode {
                TxBaseSimulation::Call => json!(result.output),
                TxBaseSimulation::Estimate => json!(U256::from(result.tx_gas_used())),
            })
        };
        simulate().map_err(|error| state.read_error(error))
    }

    /// base-reth's `BaseTransactionRequest::to_base_tx_simulation_tx`: the unsigned transaction a
    /// request simulates, with stub authentication of the shape and length the real one would
    /// have, and the account it runs as. The gas limit is the request's `gas`, capped at
    /// `gas_limit_cap`, or the cap.
    pub(super) fn base_tx_simulation_tx(
        request: &BaseTransactionRequest,
        chain_id: u64,
        gas_limit_cap: u64,
    ) -> Result<(TxBaseSigned, Address), RpcError> {
        let fields = request.as_base_tx().ok_or_else(|| Self::invalid_base_tx("request carries no Base transaction fields"))?;
        let req = request.as_ref();
        let account = match (fields.sender, req.from) {
            (Some(sender), Some(from)) if sender != from => return Err(Self::invalid_base_tx("`sender` and `from` differ")),
            (Some(sender), _) => sender,
            (None, Some(from)) => from,
            (None, None) => return Err(Self::invalid_base_tx("no sender account: set `sender` or `from`")),
        };
        let (sender, sender_auth) = match &fields.sender_auth {
            Some(blob) => {
                let prefixed = blob.starts_with(TxBaseConstants::K1_AUTHENTICATOR.as_slice());
                (prefixed.then_some(account), Self::stub_auth(blob, prefixed))
            }
            None if fields.sender.is_some() => (Some(account), Self::prefixed_stub_auth()),
            None => (None, Bytes::from(vec![STUB_AUTH_FILL; K1_SIGNATURE_LEN])),
        };
        let payer_auth = match fields.payer {
            None => Bytes::new(),
            Some(payer) => {
                let named = payer != TxBaseConstants::OPEN_PAYER;
                match &fields.payer_auth {
                    Some(blob) if named => {
                        if !blob.starts_with(TxBaseConstants::K1_AUTHENTICATOR.as_slice()) {
                            return Err(Self::invalid_base_tx(
                                "`payerAuth` for a named payer must start with the k1 authenticator",
                            ));
                        }
                        Self::stub_auth(blob, true)
                    }
                    // An open payer is whoever its signature recovers to, so its bytes are kept.
                    Some(blob) => blob.clone(),
                    None if named => Self::prefixed_stub_auth(),
                    // A bare stub never recovers: the payer stays unknown.
                    None => Bytes::from(vec![STUB_AUTH_FILL; K1_SIGNATURE_LEN]),
                }
            }
        };
        let tx = TxBase {
            chain_id,
            sender,
            nonce_key: fields.nonce_key.unwrap_or_default(),
            nonce_sequence: 0,
            valid_after: fields.valid_after.unwrap_or_default(),
            valid_before: fields.valid_before.unwrap_or_default(),
            max_priority_fee_per_gas: req.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: req.max_fee_per_gas.unwrap_or_default(),
            gas_limit: req.gas.map_or(gas_limit_cap, |gas| gas.min(gas_limit_cap)),
            account_changes: fields.account_changes.clone().unwrap_or_default(),
            calls: Self::base_tx_calls(request, fields.calls.as_ref())?,
            metadata: fields.metadata.clone().unwrap_or_default(),
            payer: fields.payer,
        };
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);
        TxBaseStructure::validate(&signed).map_err(Self::invalid_base_tx)?;
        Ok((signed, account))
    }

    /// The request's calls: `calls`, or one call from a top-level `to` / `value` / `data`. A
    /// zero `value` and empty `data` count as unset.
    fn base_tx_calls(request: &BaseTransactionRequest, calls: Option<&Vec<Vec<Call>>>) -> Result<Vec<Vec<Call>>, RpcError> {
        let req = request.as_ref();
        let value = req.value.filter(|value| !value.is_zero());
        let data = req.input.input().filter(|data| !data.is_empty());
        let single_call = req.to.is_some() || value.is_some() || data.is_some();
        if let Some(calls) = calls {
            if single_call {
                return Err(Self::invalid_base_tx("set either `calls` or a top-level `to`/`value`/`data`, not both"));
            }
            return Ok(calls.clone());
        }
        if !single_call {
            return Ok(Vec::new());
        }
        let to = match req.to {
            Some(TxKind::Call(to)) => to,
            Some(TxKind::Create) => return Err(Self::invalid_base_tx("a Base transaction call cannot create a contract")),
            None => return Err(Self::invalid_base_tx("a top-level `value` or `data` needs a `to`")),
        };
        Ok(vec![vec![Call { to, value: value.unwrap_or_default(), data: data.cloned().unwrap_or_default() }]])
    }

    /// A supplied blob kept for its shape and length only: the authenticator selector of a
    /// prefixed blob stays, every other byte becomes [`STUB_AUTH_FILL`].
    fn stub_auth(blob: &Bytes, prefixed: bool) -> Bytes {
        let kept = if prefixed { AUTHENTICATOR_SELECTOR_LEN } else { 0 };
        let mut stub = blob.to_vec();
        if let Some(data) = stub.get_mut(kept..) {
            data.fill(STUB_AUTH_FILL);
        }
        Bytes::from(stub)
    }

    /// The k1 authenticator selector followed by a signature-sized stub.
    fn prefixed_stub_auth() -> Bytes {
        let mut blob = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
        blob.resize(blob.len() + K1_SIGNATURE_LEN, STUB_AUTH_FILL);
        Bytes::from(blob)
    }

    /// base-reth's `-32602` for a request it cannot simulate.
    fn invalid_base_tx(reason: impl Display) -> RpcError {
        RpcError::invalid_params(format!("invalid Base transaction estimate request: {reason}"))
    }

    /// base-reth's `-32003 Base transaction rejected: <reason>` for a simulation or a replayed
    /// Base transaction the pipeline rejected, with the reference's reasons where tiger's executor words them differently:
    /// the delegation error names the account, and a channel nonce overflow is the Nonce
    /// Manager's revert. Other errors (state reads) map as for any transaction.
    pub(super) fn base_tx_rejected(error: HandlerError, sender: Address) -> RpcError {
        let reason = match (error.external_ref::<TxBaseError>(), error.external_ref::<NonceOverflow>()) {
            (Some(TxBaseError::NonDelegatableCode), _) => {
                format!("delegation cannot replace non-delegation code at account {sender}")
            }
            (Some(error), _) => error.to_string(),
            (None, Some(_)) => "Revert".to_owned(),
            // Before Everest the registry has no 0x79 handler; the reference rejects it by name.
            (None, None) if error == HandlerError::UnsupportedTransactionType(TxBaseConstants::BASE_TX_TYPE) => {
                TxBaseError::NotActive.to_string()
            }
            (None, None) => return Self::handler_error(error),
        };
        RpcError::new(-32003, format!("Base transaction rejected: {reason}"))
    }
}
