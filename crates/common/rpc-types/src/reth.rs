//! Reth compatibility implementations for RPC types.

use core::convert::Infallible;

use alloy_consensus::{SignableTransaction, error::ValueError, transaction::Recovered};
use alloy_network::TxSigner;
use alloy_primitives::{Address, Bytes};
use alloy_signer::Signature;
use base_common_consensus::{BaseTransactionInfo, BaseTxEnvelope};
use base_common_evm2::BaseTxEnvelope as BaseTxEnv;
use evm2::ethereum::TxEnvelope as Evm2TxEnvelope;
use reth_evm::EvmEnv;
use reth_rpc_convert::{
    EthTxEnvError, FromConsensusTx, SignTxRequestError, SignableTxRequest, TryIntoSimTx,
    TryIntoTxEnv,
};

use crate::{
    BaseHeaderResponse, BaseLogResponse, BaseTransactionReceipt, BaseTransactionRequest,
    Transaction,
};

/// Base response types used by Reth's `eth_` RPC implementation.
#[derive(Clone, Copy, Debug, Default)]
pub struct BaseRpcTypes;

impl reth_rpc_convert::RpcTypes for BaseRpcTypes {
    type Header = BaseHeaderResponse;
    type Receipt = BaseTransactionReceipt;
    type Log = BaseLogResponse;
    type TransactionResponse = Transaction;
    type TransactionRequest = BaseTransactionRequest;
}

impl FromConsensusTx<BaseTxEnvelope> for Transaction {
    type TxInfo = BaseTransactionInfo;
    type Err = Infallible;

    fn from_consensus_tx(
        tx: BaseTxEnvelope,
        signer: Address,
        tx_info: BaseTransactionInfo,
    ) -> Result<Self, Infallible> {
        Ok(Self::from_transaction(
            alloy_consensus::transaction::Recovered::new_unchecked(tx, signer),
            tx_info,
        ))
    }
}

/// Why a [`BaseTransactionRequest`] cannot be converted into a transaction
/// environment for the standard call paths.
#[derive(Debug, thiserror::Error)]
pub enum BaseTxEnvError {
    /// The standard request fields are invalid.
    #[error(transparent)]
    Eth(#[from] EthTxEnvError),
    /// The request carries Base transaction fields, which the standard call paths cannot
    /// represent: converting it would silently drop them.
    #[error("Base transaction requests are supported only by eth_call and eth_estimateGas")]
    TxBaseUnsupported,
}

/// Requests on the standard call paths carry no signed EIP-2718 encoding, so the
/// transaction environment holds empty enveloped bytes: the L1 data and operator
/// fees price as zero, as they do for `eth_call` on every OP-stack client.
impl<Env: EvmEnv> TryIntoTxEnv<Recovered<BaseTxEnv>, Env> for BaseTransactionRequest {
    type Err = BaseTxEnvError;

    fn try_into_tx_env(self, evm_env: &Env) -> Result<Recovered<BaseTxEnv>, Self::Err> {
        if self.as_base_tx().is_some() {
            return Err(BaseTxEnvError::TxBaseUnsupported);
        }
        let max_fee_per_gas = self.as_ref().max_fee_per_gas;
        let max_priority_fee_per_gas = self.as_ref().max_priority_fee_per_gas;
        let (mut tx, caller) = self.as_ref().clone().try_into_tx_env(evm_env)?.into_parts();
        // The standard conversion prices an EIP-1559 request at its effective gas price.
        // Keep the fee cap as the price instead, as a signed transaction carries it, so the
        // gas the sender can afford is bounded by `gas * maxFeePerGas + value`, the same
        // balance the transaction pool requires. The EVM still charges
        // `min(maxFeePerGas, baseFee + maxPriorityFeePerGas)`; a missing tip is zero.
        if let Some(fee_cap) = max_fee_per_gas {
            let tip = max_priority_fee_per_gas.unwrap_or(0);
            match &mut tx {
                Evm2TxEnvelope::Eip1559(inner) => {
                    inner.max_fee_per_gas = fee_cap;
                    inner.max_priority_fee_per_gas = tip;
                }
                Evm2TxEnvelope::Eip4844(inner) => {
                    inner.as_mut().max_fee_per_gas = fee_cap;
                    inner.as_mut().max_priority_fee_per_gas = tip;
                }
                Evm2TxEnvelope::Eip7702(inner) => {
                    inner.max_fee_per_gas = fee_cap;
                    inner.max_priority_fee_per_gas = tip;
                }
                Evm2TxEnvelope::Legacy(_) | Evm2TxEnvelope::Eip2930(_) => {}
            }
        }
        Ok(Recovered::new_unchecked(BaseTxEnv::Standard { tx, enveloped: Bytes::new() }, caller))
    }
}

impl TryIntoSimTx<BaseTxEnvelope> for BaseTransactionRequest {
    fn try_into_sim_tx(self) -> Result<BaseTxEnvelope, ValueError<Self>> {
        if self.as_base_tx().is_some() {
            return Err(ValueError::new(
                self,
                "Base transaction requests are not supported by simulation",
            ));
        }
        let tx = self
            .build_typed_tx()
            .map_err(|request| ValueError::new(request, "Required fields missing"))?;

        // Create an empty signature for the transaction.
        let signature = Signature::new(Default::default(), Default::default(), false);

        Ok(tx.into_signed(signature).into())
    }
}

impl SignableTxRequest<BaseTxEnvelope> for BaseTransactionRequest {
    async fn try_build_and_sign(
        self,
        signer: impl TxSigner<Signature> + Send,
    ) -> Result<BaseTxEnvelope, SignTxRequestError> {
        let mut tx =
            self.build_typed_tx().map_err(|_| SignTxRequestError::InvalidTransactionRequest)?;

        // sanity check: deposit transactions must not be signed by the user
        if tx.is_deposit() {
            return Err(SignTxRequestError::InvalidTransactionRequest);
        }

        let signature = signer.sign_transaction(&mut tx).await?;

        Ok(tx.into_signed(signature).into())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Transaction as _;
    use alloy_primitives::address;
    use base_common_consensus::{TxBaseConstants, TxBaseSigned, TxBaseStructuralError};
    use base_common_evm2::TxBaseSimulationMode;
    use reth_evm_ethereum::EthEvmEnv;
    use serde_json::json;

    use super::*;
    use crate::{
        TxBaseSimulationRequestError,
        base_tx::{K1_SIGNATURE_LEN, STUB_AUTH_FILL},
    };

    const CHAIN_ID: u64 = 8453;
    const GAS_CAP: u64 = 30_000_000;
    const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");
    const FROM: Address = address!("0x00000000000000000000000000000000000000c3");

    fn sim_tx(request: serde_json::Value) -> Recovered<BaseTxEnv> {
        let req: BaseTransactionRequest = serde_json::from_value(request).expect("valid request");
        req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate)
            .expect("simulation tx")
    }

    fn signed(tx: &Recovered<BaseTxEnv>) -> &TxBaseSigned {
        &tx.inner().as_base_tx().expect("base_tx parts").signed
    }

    /// Builds a hex (`0x`-prefixed) authentication blob: an optional 20-byte
    /// authenticator selector followed by `data_len` filler bytes.
    fn blob(authenticator: Option<Address>, data_len: usize) -> alloc::string::String {
        let mut v = alloc::vec::Vec::new();
        if let Some(a) = authenticator {
            v.extend_from_slice(a.as_slice());
        }
        v.resize(v.len() + data_len, STUB_AUTH_FILL);
        alloy_primitives::hex::encode_prefixed(v)
    }

    fn standard_tx_env(request: serde_json::Value) -> Result<Recovered<BaseTxEnv>, BaseTxEnvError> {
        let request: BaseTransactionRequest = serde_json::from_value(request).unwrap();
        request.try_into_tx_env(&EthEvmEnv::<base_common_evm2::BaseEvmTypes>::default())
    }

    /// The standard call paths cannot represent Base transaction fields, so they reject
    /// the request instead of silently dropping them.
    #[test]
    fn standard_tx_env_rejects_base_tx_request() {
        assert!(matches!(
            standard_tx_env(json!({ "sender": SENDER, "calls": [] })),
            Err(BaseTxEnvError::TxBaseUnsupported)
        ));
    }

    /// A plain request becomes a standard transaction from the requested caller,
    /// with empty enveloped bytes so it is exempt from the L1 data fee.
    #[test]
    fn standard_tx_env_is_an_l1_fee_exempt_standard_tx() {
        let tx = standard_tx_env(json!({ "from": FROM, "to": SENDER })).unwrap();
        assert_eq!(tx.signer(), FROM);
        assert!(tx.inner().as_standard().is_some());
        assert_eq!(tx.inner().to(), Some(SENDER));
        assert_eq!(tx.inner().enveloped(), Some(&Bytes::new()));
    }

    /// An EIP-1559 request keeps its fee cap as the price, which bounds the gas the sender
    /// can afford, while the EVM charges base fee + tip, or the base fee when no tip is given.
    #[test]
    fn standard_tx_env_keeps_the_fee_cap_as_price() {
        let mut env = EthEvmEnv::<base_common_evm2::BaseEvmTypes>::default();
        env.block_env_mut().basefee = alloy_primitives::U256::from(7);
        let convert = |request: serde_json::Value| {
            let request: BaseTransactionRequest = serde_json::from_value(request).unwrap();
            request.try_into_tx_env(&env).unwrap()
        };

        let tx = convert(
            json!({ "to": SENDER, "maxFeePerGas": "0x100", "maxPriorityFeePerGas": "0x2" }),
        );
        assert_eq!(tx.inner().max_fee_per_gas(), 0x100);
        assert_eq!(tx.inner().effective_gas_price(Some(7)), 9);

        let tx = convert(json!({ "to": SENDER, "maxFeePerGas": "0x100" }));
        assert_eq!(tx.inner().max_fee_per_gas(), 0x100);
        assert_eq!(tx.inner().effective_gas_price(Some(7)), 7);

        // A legacy gas price is unchanged.
        let tx = convert(json!({ "to": SENDER, "gasPrice": "0x10" }));
        assert_eq!(tx.inner().max_fee_per_gas(), 0x10);
        assert_eq!(tx.inner().effective_gas_price(Some(7)), 0x10);
    }

    #[test]
    fn sender_only_absent_auth_defaults_to_named_k1() {
        // A declared `sender` with no auth blob is a named sender: the absent
        // blob defaults to a k1-prefixed stub, rather than being
        // under-estimated as a bare EOA.
        let tx = sim_tx(json!({ "sender": SENDER, "calls": [] }));
        let s = signed(&tx);
        assert_eq!(s.tx().sender, Some(SENDER), "a declared sender sets the named sender");
        let auth = s.sender_auth();
        assert_eq!(
            &auth[..20],
            TxBaseConstants::K1_AUTHENTICATOR.as_slice(),
            "an absent blob defaults to a prefixed secp256k1 authorization",
        );
        assert_eq!(
            auth.len(),
            20 + K1_SIGNATURE_LEN,
            "the default stub is selector + the scheme's default data length",
        );
        assert!(s.payer_auth().is_empty(), "no declared payer means no payer auth");
    }

    #[test]
    fn prefixed_k1_auth_is_priced_at_its_length() {
        let tx = sim_tx(json!({
            "sender": SENDER,
            "calls": [],
            "senderAuth": blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 65),
        }));
        let s = signed(&tx);
        assert_eq!(s.tx().sender, Some(SENDER));
        assert_eq!(s.sender_auth().len(), 20 + 65);
    }

    #[test]
    fn from_only_absent_auth_is_bare_eoa() {
        // A `from`-only request (no `sender`) with no auth blob prices the
        // default-EOA path: `tx.sender` unset, a bare k1 stub of the scheme's
        // default length.
        let tx = sim_tx(json!({ "from": FROM, "calls": [] }));
        let s = signed(&tx);
        assert!(s.tx().sender.is_none(), "a `from`-only absent-auth request is the EOA path");
        assert_eq!(
            s.sender_auth().len(),
            K1_SIGNATURE_LEN,
            "the bare secp256k1 stub is the scheme's default length (no selector)",
        );
    }

    #[test]
    fn from_only_prefixed_auth_is_named() {
        // `from` is interchangeable with `sender` as the account; a prefixed blob
        // selects the named-sender path regardless of which field named the account.
        let tx = sim_tx(json!({
            "from": FROM,
            "calls": [],
            "senderAuth": blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 65),
        }));
        assert_eq!(
            signed(&tx).tx().sender,
            Some(FROM),
            "a prefixed blob selects the named-sender path"
        );
    }

    #[test]
    fn bare_sender_auth_is_the_eoa_path() {
        // A supplied unprefixed (bare) blob is the default-EOA path, priced
        // at its length — the blob's form wins even when `sender` named the account.
        let tx = sim_tx(json!({
            "sender": SENDER,
            "calls": [],
            "senderAuth": blob(None, 65),
        }));
        let s = signed(&tx);
        assert!(s.tx().sender.is_none(), "an unprefixed blob stays on the EOA path");
        assert_eq!(s.sender_auth().len(), 65, "the bare blob is priced at its length");
    }

    #[test]
    fn unrecognized_sender_auth_prefix_is_rejected() {
        // An unrecognized 20-byte prefix is not an enshrined authenticator, so the
        // blob is read as a bare EOA signature, and at 85 bytes it is not one.
        let unrecognized = address!("0x000000000000000000000000000000000000dead");
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "from": FROM,
            "calls": [],
            "senderAuth": blob(Some(unrecognized), 65),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::Structural(
                TxBaseStructuralError::MalformedSenderAuth
            )),
        );
    }

    #[test]
    fn from_and_sender_mismatch_is_rejected() {
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "from": FROM,
            "sender": SENDER,
            "calls": [],
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::SenderFromMismatch),
            "a `from`/`sender` mismatch is rejected rather than guessing the account",
        );
    }

    #[test]
    fn from_and_matching_sender_is_named() {
        // Both present and equal is valid; a declared `sender` means the absent
        // blob defaults to the prefixed k1 stub, not the bare EOA form.
        let tx = sim_tx(json!({ "from": SENDER, "sender": SENDER, "calls": [] }));
        let s = signed(&tx);
        assert_eq!(s.tx().sender, Some(SENDER), "matching `from`/`sender` resolves the account");
        assert_eq!(
            &s.sender_auth()[..20],
            TxBaseConstants::K1_AUTHENTICATOR.as_slice(),
            "a declared sender defaults the absent blob to the prefixed k1 stub",
        );
    }

    #[test]
    fn no_account_is_rejected() {
        // A request with Base transaction fields but neither `from` nor `sender` is rejected
        // rather than defaulting the account to the zero address.
        let req: BaseTransactionRequest =
            serde_json::from_value(json!({ "calls": [] })).expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::MissingSender),
            "a Base transaction request with no account is rejected",
        );
    }

    #[test]
    fn bare_sender_auth_of_the_wrong_length_is_rejected() {
        // On the EOA path the blob is a raw secp256k1 signature: exactly 65
        // bytes, as pool admission requires, so a shorter or longer one is not
        // priced.
        for len in [64, 66, 8_192] {
            let req: BaseTransactionRequest = serde_json::from_value(json!({
                "from": FROM,
                "calls": [],
                "senderAuth": blob(None, len),
            }))
            .expect("valid request");
            assert_eq!(
                req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate)
                    .err(),
                Some(TxBaseSimulationRequestError::Structural(
                    TxBaseStructuralError::MalformedSenderAuth
                )),
                "a {len}-byte bare signature is rejected",
            );
        }
    }

    #[test]
    fn named_sender_auth_of_the_wrong_length_is_rejected() {
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "sender": SENDER,
            "calls": [],
            "senderAuth": blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 8_192),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::Structural(
                TxBaseStructuralError::MalformedSenderAuth
            )),
            "a named sender auth blob that is not a k1 signature is rejected rather than priced",
        );
    }

    #[test]
    fn named_payer_auth_of_the_wrong_length_is_rejected() {
        let payer = address!("0x00000000000000000000000000000000000000b2");
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "sender": SENDER,
            "calls": [],
            "payer": payer,
            "payerAuth": blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 8_192),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::Structural(
                TxBaseStructuralError::MalformedPayerAuth
            )),
            "a named payer auth blob that is not a k1 signature is rejected rather than priced",
        );
    }

    /// A `payerAuth` without a `payer` is rejected, as pool admission rejects a
    /// self-paid transaction carrying one, rather than dropped and simulated.
    #[test]
    fn payer_auth_without_payer_is_rejected() {
        for payer_auth in
            [blob(None, 4), blob(None, 65), blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 65)]
        {
            let req: BaseTransactionRequest = serde_json::from_value(json!({
                "sender": SENDER,
                "calls": [],
                "payerAuth": payer_auth,
            }))
            .expect("valid request");
            assert_eq!(
                req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate)
                    .err(),
                Some(TxBaseSimulationRequestError::Structural(
                    TxBaseStructuralError::MalformedPayerAuth
                )),
                "payerAuth {payer_auth} without a payer is rejected",
            );
        }

        let tx = sim_tx(json!({ "sender": SENDER, "calls": [], "payerAuth": "0x" }));
        assert!(signed(&tx).payer_auth().is_empty(), "an empty payerAuth is self-pay");
    }

    #[test]
    fn declared_payer_auth_is_priced_at_its_length() {
        let payer = address!("0x00000000000000000000000000000000000000b2");
        let tx = sim_tx(json!({
            "sender": SENDER,
            "calls": [],
            "payer": payer,
            "payerAuth": blob(Some(TxBaseConstants::K1_AUTHENTICATOR), 65),
        }));
        let s = signed(&tx);
        assert_eq!(s.tx().payer, Some(payer), "the payer is set on the transaction");
        let auth = s.payer_auth();
        assert_eq!(&auth[..20], TxBaseConstants::K1_AUTHENTICATOR.as_slice());
        assert_eq!(auth.len(), 20 + 65);
    }

    /// An open payer request is estimated before any payer has signed, so an
    /// absent `payer_auth` is priced as a 65-byte signature that never recovers
    /// (the payer stays unknown, never the sender); a supplied one is used
    /// verbatim.
    #[test]
    fn open_payer_without_payer_auth_prices_a_signature() {
        let tx = sim_tx(json!({
            "sender": SENDER,
            "calls": [],
            "payer": "0x00",
        }));
        let s = signed(&tx);
        assert_eq!(s.tx().payer, Some(TxBaseConstants::OPEN_PAYER));
        assert_eq!(s.payer_auth().len(), 65, "priced as a raw secp256k1 signature");
        assert!(s.resolved_payer(SENDER).is_err(), "the stub never recovers");

        let tx = sim_tx(json!({
            "sender": SENDER,
            "calls": [],
            "payer": "0x00",
            "payerAuth": blob(None, 65),
        }));
        assert_eq!(signed(&tx).payer_auth().len(), 65, "the supplied signature is used verbatim");
    }

    /// A named sender or payer authenticates with the k1 authenticator only.
    /// Any other selector is read as a bare signature for the sender and
    /// rejected for a named payer.
    #[test]
    fn non_k1_authenticators_are_not_priced() {
        let other = address!("0x0000000000000000000000000000000000000100");
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "sender": SENDER,
            "calls": [],
            "senderAuth": blob(Some(other), 128),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::Structural(
                TxBaseStructuralError::MalformedSenderAuth
            )),
        );

        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "sender": SENDER,
            "calls": [],
            "payer": address!("0x00000000000000000000000000000000000000b2"),
            "payerAuth": blob(Some(other), 128),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::UnrecognizedPayerAuthenticator),
        );
    }

    #[test]
    fn payer_auth_with_unrecognized_authenticator_is_rejected() {
        // An arbitrary 20-byte prefix must not be forwarded to the intrinsic
        // schedule verbatim: an unrecognized authenticator is rejected rather
        // than silently priced (potentially as zero, under-pricing the estimate).
        let payer = address!("0x00000000000000000000000000000000000000b2");
        let unrecognized = address!("0x000000000000000000000000000000000000dead");
        let req: BaseTransactionRequest = serde_json::from_value(json!({
            "sender": SENDER,
            "calls": [],
            "payer": payer,
            "payerAuth": blob(Some(unrecognized), 65),
        }))
        .expect("valid request");
        assert_eq!(
            req.to_base_tx_simulation_tx(CHAIN_ID, GAS_CAP, TxBaseSimulationMode::Estimate).err(),
            Some(TxBaseSimulationRequestError::UnrecognizedPayerAuthenticator),
            "an unrecognized payer authenticator selector is rejected rather than priced",
        );
    }

    #[test]
    fn declared_payer_without_auth_defaults_to_secp256k1() {
        let payer = address!("0x00000000000000000000000000000000000000b2");
        let tx = sim_tx(json!({ "sender": SENDER, "calls": [], "payer": payer }));
        let s = signed(&tx);
        assert_eq!(s.tx().payer, Some(payer));
        let auth = s.payer_auth();
        assert_eq!(
            &auth[..20],
            TxBaseConstants::K1_AUTHENTICATOR.as_slice(),
            "the default payer authorization is prefixed with the k1 authenticator",
        );
        assert_eq!(auth.len(), 20 + K1_SIGNATURE_LEN);
    }
}
