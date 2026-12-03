//! The check: from a submitted transaction to the facts the pool admits, read at one head.

use std::sync::Arc;

use alloy_consensus::{Signed, Transaction, transaction::SignerRecoverable};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_base_tx::IntrinsicGas;
use base_common_chains::BaseUpgradeExt;
use base_common_consensus::{
    BasePooledTransaction, CoinbaseTip, TxBaseConstants, TxBaseSigned, TxBaseStructure,
};
use base_common_genesis::BaseFeature;
use base_execution_base_tx::{
    DelegationEffect, FeeCheck, NonceValidator, ResolvedSender, TransactionAuthorizer,
};
use base_mempool::{Accounts, Charge, Checked, Facts, Fees, MAX_ACCOUNTS, Slot, Subject, Window};
use revm::{
    context_interface::cfg::gas::calculate_initial_tx_gas,
    primitives::{eip3860, eip7825, hardfork::SpecId},
};

use crate::{
    CheckConfig, CheckError, Head, Invalid, PooledTx, Reader, Retryable, State, Submission,
};

/// What a transaction type reduces to before its predicates are added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reduced {
    /// What inclusion consumes.
    pub slot: Slot,
    /// Its fees.
    pub fees: Fees,
    /// The accounts it charges.
    pub accounts: Accounts,
    /// Its protocol window.
    pub window: Window,
}

/// Checks submitted transactions against the protocol rules and the node's policy. It holds no
/// pool state, so any number of checks run in parallel.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    config: CheckConfig,
}

impl Check {
    /// Most authorizations an EIP-7702 transaction may carry: each names an account, and the
    /// sender takes one of the [`MAX_ACCOUNTS`] a transaction may name. Bounding the list also
    /// bounds the signatures one submission makes the check recover.
    pub const MAX_AUTHORIZATIONS: usize = MAX_ACCOUNTS - 1;

    /// A check with the node policy `config`.
    pub const fn new(config: CheckConfig) -> Self {
        Self { config }
    }

    /// Its policy.
    pub const fn config(&self) -> &CheckConfig {
        &self.config
    }

    /// Checks `submission` at `head`, reading `state`, the state at `head`.
    ///
    /// Sizes are bounded before any decoding, the signatures recovered after every cheaper rule
    /// passed, and state read last. The result carries every value read, so the pool decides
    /// readiness, funding and expiry on its own current values.
    ///
    /// A refusal is [`CheckError::Invalid`] when no later head accepts the same bytes, and
    /// [`CheckError::Retryable`] when only this head refuses them.
    pub fn check(
        &self,
        head: &Head,
        state: &(impl State + ?Sized),
        submission: Submission,
    ) -> Result<Checked<PooledTx>, CheckError> {
        let size = submission.raw.len();
        if size > self.config.max_tx_bytes {
            return Err(Invalid::Oversized { size, limit: self.config.max_tx_bytes }.into());
        }
        let conds = submission.validity.conds().map_err(Invalid::from)?;
        let tx = BasePooledTransaction::decode_2718_exact(&submission.raw)
            .map_err(|_| Invalid::Undecodable)?;

        let mut reader = Reader::new(state);
        let reduced = match &tx {
            BasePooledTransaction::Base(signed) => {
                self.reduce_base(head, &mut reader, signed, &submission)?
            }
            BasePooledTransaction::Legacy(signed) => {
                self.reduce_classic(head, &mut reader, signed, *tx.hash(), &submission)?
            }
            BasePooledTransaction::Eip2930(signed) => {
                self.reduce_classic(head, &mut reader, signed, *tx.hash(), &submission)?
            }
            BasePooledTransaction::Eip1559(signed) => {
                self.reduce_classic(head, &mut reader, signed, *tx.hash(), &submission)?
            }
            BasePooledTransaction::Eip7702(signed) => {
                self.reduce_classic(head, &mut reader, signed, *tx.hash(), &submission)?
            }
        };
        let sender = reduced.sender();
        let payer = reduced.accounts.sponsor.as_ref().map_or(sender, |sponsor| sponsor.account);
        for cond in &conds {
            match cond.subject {
                Subject::Balance(address) | Subject::Nonce(address) => {
                    reader.account(address)?;
                }
                Subject::Storage(slot, _) => {
                    reader.storage(slot)?;
                }
                Subject::Timestamp | Subject::Number => {}
            }
        }

        let size = u32::try_from(size)
            .map_err(|_| Invalid::Oversized { size, limit: self.config.max_tx_bytes })?;
        let facts = Facts::new(
            *tx.hash(),
            size,
            reduced.slot,
            reduced.fees,
            reduced.accounts,
            reduced.window,
            &conds,
        )
        .map_err(Invalid::from)?;
        let pooled = PooledTx::new(tx, sender, payer, submission.raw, submission.validity);
        let checked = Checked::new(Arc::new(pooled), head.id(), facts, reader.into_reads())
            .expect("the check reads every key its facts name");
        Ok(checked)
    }

    /// Reduces a legacy, EIP-2930, EIP-1559 or EIP-7702 transaction.
    ///
    /// The sender pays gas, L1 and operator fees, and the value, which the protocol requires
    /// up front; the lane is the account nonce. The authorities an EIP-7702 transaction would
    /// delegate at the head are named so that their other transactions see the nonce and code
    /// changes it makes.
    fn reduce_classic<T: Transaction, S: State + ?Sized>(
        &self,
        head: &Head,
        reader: &mut Reader<'_, S>,
        signed: &Signed<T>,
        tx_hash: B256,
        submission: &Submission,
    ) -> Result<Reduced, CheckError>
    where
        Signed<T>: SignerRecoverable,
    {
        let tx = signed.tx();
        if let Some(authorizations) = tx.authorization_list() {
            if !head.has(BaseFeature::Eip7702) {
                return Err(Retryable::TypeNotActive.into());
            }
            if authorizations.is_empty() {
                return Err(Invalid::EmptyAuthorizationList.into());
            }
            if authorizations.len() > Self::MAX_AUTHORIZATIONS {
                return Err(Invalid::TooManyAuthorizations.into());
            }
        }
        if tx.chain_id().is_some_and(|chain_id| chain_id != self.config.chain_id) {
            return Err(Invalid::ChainId.into());
        }
        if tx.nonce() == u64::MAX {
            return Err(Invalid::NonceSaturated.into());
        }
        let spec = head.upgrade().into_eth_spec();
        if tx.is_create()
            && spec.is_enabled_in(SpecId::SHANGHAI)
            && tx.input().len() > eip3860::MAX_INITCODE_SIZE
        {
            return Err(Invalid::InitCodeTooLarge.into());
        }
        let gas_limit = tx.gas_limit();
        self.check_gas(head, gas_limit, tx.priority_fee_or_price())?;
        let access_list = tx.access_list();
        let intrinsic = calculate_initial_tx_gas(
            spec,
            tx.input(),
            tx.is_create(),
            access_list.map_or(0, |list| list.len() as u64),
            access_list
                .map_or(0, |list| list.iter().map(|item| item.storage_keys.len() as u64).sum()),
            tx.authorization_list().map_or(0, |list| list.len() as u64),
            None,
        );
        if gas_limit < intrinsic.initial_total_gas() || gas_limit < intrinsic.floor_gas {
            return Err(Invalid::IntrinsicGasTooLow.into());
        }
        Self::check_da_footprint(head, &submission.raw)?;

        let sender = match submission.sender {
            Some(sender) => sender,
            None => signed.recover_signer().map_err(|_| Invalid::Signature)?,
        };
        self.authorize_predicates(submission, tx.chain_id(), tx_hash, sender)?;
        // The authorities of the authorizations execution would not skip whatever the state:
        // on this chain or any, with a valid signature. The sender is already named.
        let mut authorizations: Vec<(Address, u64)> = Vec::new();
        for authorization in tx.authorization_list().unwrap_or_default() {
            let chain_id = authorization.chain_id();
            if !chain_id.is_zero() && *chain_id != U256::from(self.config.chain_id) {
                continue;
            }
            if let Ok(authority) = authorization.recover_authority()
                && authority != sender
            {
                authorizations.push((authority, authorization.nonce));
            }
        }

        let account = reader.account(sender)?;
        if account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !(head.has(BaseFeature::Eip7702) && Self::is_delegation(&code)) {
                return Err(Invalid::SenderHasCode.into());
            }
        }
        // Execution applies an authorization only on the authority's current nonce and over no
        // code but a delegation. One it would skip names nobody, so a replayed authorization
        // cannot fill its authority's quota. The first applicable one per authority counts.
        let mut others: Vec<Charge> = Vec::new();
        for (authority, nonce) in authorizations {
            if others.iter().any(|other| other.account == authority) {
                continue;
            }
            let state = reader.account(authority)?;
            if nonce != state.nonce {
                continue;
            }
            if state.code_hash.has_code() && !Self::is_delegation(&reader.code(authority)?) {
                continue;
            }
            others.push(Charge { account: authority, value: U256::ZERO });
        }
        reader.set_lane_nonce(account.nonce);

        let max_fee_per_gas = tx.max_fee_per_gas();
        Ok(Reduced {
            slot: Slot::Nonce { key: U256::ZERO, nonce: tx.nonce() },
            fees: Fees {
                gas_limit,
                max_fee_per_gas,
                max_priority_fee_per_gas: tx.max_priority_fee_per_gas().unwrap_or(max_fee_per_gas),
                coinbase_tip: U256::ZERO,
                l1_units: head.l1_units(&submission.raw),
            },
            accounts: Accounts {
                sender: Charge { account: sender, value: tx.value() },
                sponsor: None,
                others,
            },
            window: Window::ANY,
        })
    }

    /// Reduces a Base transaction (type `0x79`).
    ///
    /// The payer, when it is not the sender, pays gas, L1 and operator fees on the gas limit
    /// plus the payer authentication; the sender pays the coinbase tip. That is what execution
    /// prepays: the value of the other calls is not, since a call the sender cannot fund
    /// reverts and the transaction is still included. The slot is a position in a 2D nonce lane, or the one-time id of a
    /// nonce-free transaction, and the window is the transaction's own.
    fn reduce_base<S: State + ?Sized>(
        &self,
        head: &Head,
        reader: &mut Reader<'_, S>,
        signed: &TxBaseSigned,
        submission: &Submission,
    ) -> Result<Reduced, CheckError> {
        let tx = signed.tx();
        if !head.has(BaseFeature::TxBase) {
            return Err(Retryable::TypeNotActive.into());
        }
        TxBaseStructure::validate(signed).map_err(Invalid::from)?;
        signed.validate_admission_static(self.config.chain_id).map_err(Invalid::from)?;
        let nonce_free = tx.nonce_key == TxBaseConstants::NONCE_KEY_MAX;
        if nonce_free {
            signed.validate_nonce_free_shape().map_err(Invalid::from)?;
            // The including block is never earlier than the head.
            signed
                .validate_nonce_free_horizon(head.timestamp_ms())
                .map_err(|_| Retryable::NonceFreeExpiryTooFar)?;
        } else if tx.nonce_sequence == u64::MAX {
            return Err(Invalid::NonceSaturated.into());
        }
        NonceValidator::validate_delegation(tx).map_err(Invalid::from)?;

        let resolved = ResolvedSender::resolve(signed).map_err(Invalid::from)?;
        let authorized =
            TransactionAuthorizer::authorize(signed, resolved).map_err(Invalid::from)?;
        let sender = authorized.sender;
        if submission.sender.is_some_and(|forwarded| forwarded != sender) {
            return Err(Invalid::SenderMismatch.into());
        }
        self.authorize_predicates(submission, Some(tx.chain_id), *signed.hash(), sender)?;
        let intrinsic = IntrinsicGas::compute(signed, sender);
        if tx.gas_limit < intrinsic.sender_floor()
            || intrinsic.execution_gas_available(tx.gas_limit).is_none()
        {
            return Err(Invalid::IntrinsicGasTooLow.into());
        }
        let gas = FeeCheck::max_chargeable_gas(tx.gas_limit, intrinsic.payer_auth_cost);
        self.check_gas(head, gas, tx.max_priority_fee_per_gas)?;
        Self::check_da_footprint(head, &submission.raw)?;

        let account = reader.account(sender)?;
        if authorized.delegation.is_some() && account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !DelegationEffect::can_replace_code(&code) {
                return Err(Invalid::DelegationOverCode.into());
            }
        }
        let sponsor = if authorized.payer == sender {
            None
        } else {
            reader.account(authorized.payer)?;
            Some(Charge { account: authorized.payer, value: U256::ZERO })
        };
        let slot = if nonce_free {
            let id = tx.replay_id(sender);
            if reader.once_expiry_ms(id)? > head.timestamp_ms() {
                return Err(Invalid::Replayed.into());
            }
            Slot::Once { id }
        } else if tx.nonce_key.is_zero() {
            reader.set_lane_nonce(account.nonce);
            Slot::Nonce { key: U256::ZERO, nonce: tx.nonce_sequence }
        } else {
            reader.read_channel_nonce(sender, tx.nonce_key)?;
            Slot::Nonce { key: tx.nonce_key, nonce: tx.nonce_sequence }
        };

        let coinbase_tip = CoinbaseTip::decode(tx).unwrap_or_default();
        Ok(Reduced {
            slot,
            fees: Fees {
                gas_limit: gas,
                max_fee_per_gas: tx.max_fee_per_gas,
                max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                coinbase_tip,
                l1_units: head.l1_units(&submission.raw),
            },
            accounts: Accounts {
                sender: Charge { account: sender, value: U256::ZERO },
                sponsor,
                others: Vec::new(),
            },
            window: Window {
                first_ms: tx.valid_after_ms(),
                last_ms: tx.last_valid_ms().unwrap_or(u64::MAX),
            },
        })
    }

    /// The gas rules every type shares, on `gas`, the most gas the transaction reserves in a
    /// block, and `tip`, its tip per gas.
    fn check_gas(&self, head: &Head, gas: u64, tip: u128) -> Result<(), CheckError> {
        if gas > head.gas_limit() {
            return Err(Retryable::GasAboveBlockLimit { gas, limit: head.gas_limit() }.into());
        }
        if head.has(BaseFeature::TransactionGasLimitCap) && gas > eip7825::TX_GAS_LIMIT_CAP {
            return Err(Invalid::GasAboveTxCap { gas, cap: eip7825::TX_GAS_LIMIT_CAP }.into());
        }
        if let Some(cap) = self.config.max_tx_gas
            && gas > cap
        {
            return Err(Invalid::GasAboveTxCap { gas, cap }.into());
        }
        if tip < self.config.min_priority_fee {
            return Err(Invalid::PriorityFeeBelowMinimum.into());
        }
        Ok(())
    }

    /// The DA footprint of the encoding `raw` must fit in a block.
    fn check_da_footprint(head: &Head, raw: &Bytes) -> Result<(), Retryable> {
        let footprint = head.da_footprint(raw);
        if footprint > head.gas_limit() {
            return Err(Retryable::DaFootprint { footprint, limit: head.gas_limit() });
        }
        Ok(())
    }

    /// Verifies the signature over the submission's predicates, before any state is read.
    fn authorize_predicates(
        &self,
        submission: &Submission,
        chain_id: Option<u64>,
        tx_hash: B256,
        sender: Address,
    ) -> Result<(), Invalid> {
        submission.validity.authorize(
            self.config.signature_mode,
            chain_id,
            tx_hash,
            sender,
            submission.sender.is_some(),
        )?;
        Ok(())
    }

    /// Whether `code` is an EIP-7702 delegation designator, the only code a sender may hold.
    fn is_delegation(code: &[u8]) -> bool {
        code.len() == TxBaseConstants::DELEGATION_INDICATOR_SIZE
            && code.starts_with(&TxBaseConstants::DELEGATION_INDICATOR_PREFIX)
    }
}

impl Reduced {
    /// Its sender.
    pub const fn sender(&self) -> Address {
        self.accounts.sender.account
    }
}
