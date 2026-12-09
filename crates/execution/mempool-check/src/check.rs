//! The check: from a submitted transaction to the facts the pool admits, read at one head.

use std::sync::Arc;

use alloy_consensus::{Signed, Transaction, transaction::SignerRecoverable};
use alloy_eips::{eip1559::MIN_PROTOCOL_BASE_FEE, eip2718::Decodable2718};
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_base_tx::IntrinsicGas;
use base_common_chains::BaseUpgradeExt;
use base_common_consensus::{
    BasePooledTransaction, CoinbaseTip, TxBaseConstants, TxBaseSigned, TxBaseStructure,
};
use base_common_genesis::BaseFeature;
use base_execution_base_tx::{
    AuthorizedTransaction, DelegationEffect, FeeCheck, NonceValidator, ResolvedSender,
    TransactionAuthorizer,
};
use base_mempool::{
    Accounts, Charge, Checked, Cond, Facts, FactsError, Fees, MAX_ACCOUNTS, Slot, Subject, Window,
};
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

/// A submission that passed the rules needing neither a head nor state ([`Check::shape`]).
#[derive(Debug, Clone)]
pub struct Shaped {
    /// The decoded transaction.
    pub tx: BasePooledTransaction,
    /// Its authorized sender.
    pub sender: Address,
    /// The account that pays its fees: a Base transaction's payer, or else its sender.
    pub payer: Address,
    /// The delegation a Base transaction's own entry installs.
    pub delegation: Option<DelegationEffect>,
    /// The conditions of its validity predicates.
    pub conds: Vec<Cond>,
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

    /// The rules of the check that need neither a head nor state: the size bound, the
    /// predicates' shape, the decoding, the fee caps, the chain id, and the signatures of
    /// the sender, the payer and the predicates. A trusted submission skips recovering a
    /// classic sender and verifying the predicates' signature; a Base transaction is still
    /// authorized.
    ///
    /// Every refusal is [`Invalid`], the one [`Self::check`] gives for the same submission.
    pub fn shape(&self, submission: &Submission) -> Result<Shaped, Invalid> {
        let size = submission.raw.len();
        if size > self.config.max_tx_bytes {
            return Err(Invalid::Oversized { size, limit: self.config.max_tx_bytes });
        }
        let conds = submission.validity.conds()?;
        let tx = BasePooledTransaction::decode_2718_exact(&submission.raw)
            .map_err(|_| Invalid::Undecodable)?;
        // No block's base fee is below the protocol minimum, so a lower fee cap is never
        // included, and parking it would hold a pool slot for free.
        let fee_cap = tx.max_fee_per_gas();
        if fee_cap < u128::from(MIN_PROTOCOL_BASE_FEE) {
            return Err(Invalid::FeeCapBelowMinimumBaseFee { fee_cap });
        }
        let (sender, payer, delegation) = match &tx {
            BasePooledTransaction::Base(signed) => {
                let authorized = self.shape_base(signed, submission)?;
                (authorized.sender, authorized.payer, authorized.delegation)
            }
            BasePooledTransaction::Legacy(signed) => {
                self.shape_classic(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip2930(signed) => {
                self.shape_classic(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip1559(signed) => {
                self.shape_classic(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip7702(signed) => {
                self.shape_classic(signed, *tx.hash(), submission)?
            }
        };
        Ok(Shaped { tx, sender, payer, delegation, conds })
    }

    /// Checks `submission` at `head`, reading `state`, the state at `head`.
    ///
    /// [`Self::shape`] runs first, so sizes are bounded before any decoding and the signatures
    /// verified before any rule of the head, the first of which is the predicates' expiry
    /// ([`Validity::check_expiry`](crate::Validity::check_expiry)); state is read last. An account that cannot pay
    /// for the transaction alone is refused here, before the transaction takes the pool's
    /// time. The result carries every value read, so the pool decides readiness, funding and
    /// expiry on its own current values.
    ///
    /// A refusal is [`CheckError::Invalid`] when no later head accepts the same bytes, and
    /// [`CheckError::Retryable`] when only this head refuses them.
    pub fn check(
        &self,
        head: &Head,
        state: &(impl State + ?Sized),
        submission: Submission,
    ) -> Result<Checked<PooledTx>, CheckError> {
        let shaped = self.shape(&submission)?;
        submission
            .validity
            .check_expiry(head.id().number.saturating_add(1), head.block_interval_ms())?;
        let raw = &submission.raw;
        let mut reader = Reader::new(state);
        let reduced = match &shaped.tx {
            BasePooledTransaction::Base(signed) => {
                self.reduce_base(head, &mut reader, signed, &shaped, raw)?
            }
            BasePooledTransaction::Legacy(signed) => {
                self.reduce_classic(head, &mut reader, signed, shaped.sender, raw)?
            }
            BasePooledTransaction::Eip2930(signed) => {
                self.reduce_classic(head, &mut reader, signed, shaped.sender, raw)?
            }
            BasePooledTransaction::Eip1559(signed) => {
                self.reduce_classic(head, &mut reader, signed, shaped.sender, raw)?
            }
            BasePooledTransaction::Eip7702(signed) => {
                self.reduce_classic(head, &mut reader, signed, shaped.sender, raw)?
            }
        };
        let size = raw.len();
        let size = u32::try_from(size)
            .map_err(|_| Invalid::Oversized { size, limit: self.config.max_tx_bytes })?;
        let facts = Facts::new(
            *shaped.tx.hash(),
            size,
            reduced.slot,
            reduced.fees,
            reduced.accounts,
            reduced.window,
            &shaped.conds,
        )
        .map_err(Invalid::from)?;
        // The pool's own rule on the same values: what an account cannot pay for alone, no
        // ordering of the pool funds.
        let prices = head.prices();
        for (index, charge) in facts.charges().iter().enumerate() {
            let needed = facts.cost(index, &prices);
            let available = reader.account(charge.account)?.balance;
            if needed > available {
                let account = charge.account;
                return Err(Retryable::InsufficientFunds { account, needed, available }.into());
            }
        }
        // After the funds rule, so a transaction nobody pays for costs no predicate read.
        for cond in &shaped.conds {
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
        let pooled = PooledTx::new(
            shaped.tx,
            shaped.sender,
            shaped.payer,
            submission.raw,
            submission.validity,
        );
        let checked = Checked::new(Arc::new(pooled), head.id(), facts, reader.into_reads())
            .expect("the check reads every key its facts name");
        Ok(checked)
    }

    /// The stateless rules of a legacy, EIP-2930, EIP-1559 or EIP-7702 transaction, then its
    /// signature, unless a trusted caller sent its sender, and its predicates'. Returns its
    /// sender, its payer (the sender) and the delegation it installs (none of its own).
    fn shape_classic<T: Transaction>(
        &self,
        signed: &Signed<T>,
        tx_hash: B256,
        submission: &Submission,
    ) -> Result<(Address, Address, Option<DelegationEffect>), Invalid>
    where
        Signed<T>: SignerRecoverable,
    {
        let tx = signed.tx();
        if tx.chain_id().is_some_and(|chain_id| chain_id != self.config.chain_id) {
            return Err(Invalid::ChainId);
        }
        if tx.nonce() == u64::MAX {
            return Err(Invalid::NonceSaturated);
        }
        if tx.max_priority_fee_per_gas().is_some_and(|tip| tip > tx.max_fee_per_gas()) {
            return Err(FactsError::TipAboveFeeCap.into());
        }
        if let Some(authorizations) = tx.authorization_list() {
            if authorizations.is_empty() {
                return Err(Invalid::EmptyAuthorizationList);
            }
            if authorizations.len() > Self::MAX_AUTHORIZATIONS {
                return Err(Invalid::TooManyAuthorizations);
            }
        }
        let sender = match submission.sender {
            Some(sender) => sender,
            None => signed.recover_signer().map_err(|_| Invalid::Signature)?,
        };
        self.authorize_predicates(submission, tx.chain_id(), tx_hash, sender)?;
        Ok((sender, sender, None))
    }

    /// The stateless rules of a Base transaction (type `0x79`), its authorization, and its
    /// predicates' signature.
    fn shape_base(
        &self,
        signed: &TxBaseSigned,
        submission: &Submission,
    ) -> Result<AuthorizedTransaction, Invalid> {
        let tx = signed.tx();
        TxBaseStructure::validate(signed)?;
        signed.validate_admission_static(self.config.chain_id)?;
        match tx.nonce_key {
            TxBaseConstants::NONCE_KEY_MAX => signed.validate_nonce_free_shape()?,
            U256::ZERO if tx.nonce_sequence == u64::MAX => return Err(Invalid::NonceSaturated),
            U256::ZERO => {}
            _ => return Err(Invalid::NonceKey),
        }
        NonceValidator::validate_delegation(tx)?;

        let resolved = ResolvedSender::resolve(signed)?;
        let authorized = TransactionAuthorizer::authorize(signed, resolved)?;
        if submission.sender.is_some_and(|forwarded| forwarded != authorized.sender) {
            return Err(Invalid::SenderMismatch);
        }
        self.authorize_predicates(
            submission,
            Some(tx.chain_id),
            *signed.hash(),
            authorized.sender,
        )?;
        Ok(authorized)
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
        sender: Address,
        raw: &Bytes,
    ) -> Result<Reduced, CheckError> {
        let tx = signed.tx();
        if tx.authorization_list().is_some() && !head.has(BaseFeature::Eip7702) {
            return Err(Retryable::TypeNotActive.into());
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
        Self::check_da_footprint(head, raw)?;

        let account = reader.account(sender)?;
        Self::check_nonce(tx.nonce(), account.nonce)?;
        if account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !(head.has(BaseFeature::Eip7702) && Self::is_delegation(&code)) {
                return Err(Invalid::SenderHasCode.into());
            }
        }
        let max_fee_per_gas = tx.max_fee_per_gas();
        let fees = Fees {
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas().unwrap_or(max_fee_per_gas),
            coinbase_tip: U256::ZERO,
            l1_units: head.l1_units(raw),
        };
        // The funds rule of `check` on the sender, the one account a classic transaction takes
        // from, before any authority is recovered: a transaction its sender cannot pay for costs
        // no signature recovery.
        let needed = fees.cost(tx.value(), true, true, &head.prices());
        if needed > account.balance {
            let available = account.balance;
            return Err(Retryable::InsufficientFunds { account: sender, needed, available }.into());
        }

        // The authorities of the authorizations execution applies: on this chain or any, with a
        // valid signature, on the authority's current nonce, over no code but a delegation. One
        // it would skip names nobody, so a replayed authorization cannot fill its authority's
        // quota. The first applicable one per authority counts; the sender is already named.
        let mut others: Vec<Charge> = Vec::new();
        for authorization in tx.authorization_list().unwrap_or_default() {
            let chain_id = authorization.chain_id();
            if !chain_id.is_zero() && *chain_id != U256::from(self.config.chain_id) {
                continue;
            }
            let Ok(authority) = authorization.recover_authority() else { continue };
            if authority == sender || others.iter().any(|other| other.account == authority) {
                continue;
            }
            let state = reader.account(authority)?;
            if authorization.nonce != state.nonce {
                continue;
            }
            if state.code_hash.has_code() && !Self::is_delegation(&reader.code(authority)?) {
                continue;
            }
            others.push(Charge { account: authority, value: U256::ZERO });
        }

        Ok(Reduced {
            slot: Slot::Nonce(tx.nonce()),
            fees,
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
    /// reverts and the transaction is still included. The slot is a position in the sender's
    /// account nonce sequence, or the one-time id of a nonce-free transaction, and the window is
    /// the transaction's own.
    fn reduce_base<S: State + ?Sized>(
        &self,
        head: &Head,
        reader: &mut Reader<'_, S>,
        signed: &TxBaseSigned,
        shaped: &Shaped,
        raw: &Bytes,
    ) -> Result<Reduced, CheckError> {
        let tx = signed.tx();
        if !head.has(BaseFeature::TxBase) {
            return Err(Retryable::TypeNotActive.into());
        }
        let nonce_free = tx.nonce_key == TxBaseConstants::NONCE_KEY_MAX;
        // The including block is never earlier than the head.
        if nonce_free && signed.validate_nonce_free_horizon(head.timestamp_ms()).is_err() {
            return Err(Retryable::NonceFreeExpiryTooFar.into());
        }
        let sender = shaped.sender;
        let intrinsic = IntrinsicGas::compute(signed, sender);
        if tx.gas_limit < intrinsic.sender_floor()
            || intrinsic.execution_gas_available(tx.gas_limit).is_none()
        {
            return Err(Invalid::IntrinsicGasTooLow.into());
        }
        let gas = FeeCheck::max_chargeable_gas(tx.gas_limit, intrinsic.payer_auth_cost);
        self.check_gas(head, gas, tx.max_priority_fee_per_gas)?;
        Self::check_da_footprint(head, raw)?;

        let account = reader.account(sender)?;
        if !nonce_free {
            Self::check_nonce(tx.nonce_sequence, account.nonce)?;
        }
        if shaped.delegation.is_some() && account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !DelegationEffect::can_replace_code(&code) {
                return Err(Invalid::DelegationOverCode.into());
            }
        }
        let sponsor = if shaped.payer == sender {
            None
        } else {
            reader.account(shaped.payer)?;
            Some(Charge { account: shaped.payer, value: U256::ZERO })
        };
        let slot = if nonce_free {
            let id = tx.replay_id(sender);
            if reader.once_expiry_ms(id)? > head.timestamp_ms() {
                return Err(Invalid::Replayed.into());
            }
            Slot::Once(id)
        } else {
            Slot::Nonce(tx.nonce_sequence)
        };

        let coinbase_tip = CoinbaseTip::decode(tx).unwrap_or_default();
        Ok(Reduced {
            slot,
            fees: Fees {
                gas_limit: gas,
                max_fee_per_gas: tx.max_fee_per_gas,
                max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                coinbase_tip,
                l1_units: head.l1_units(raw),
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

    /// A nonce below the sender's account nonce `next` was consumed by a block. The pool has
    /// the same rule; refusing here, on a check worker, keeps a flood of used nonces off the
    /// pool's single writer.
    const fn check_nonce(nonce: u64, next: u64) -> Result<(), Invalid> {
        if nonce < next {
            return Err(Invalid::NonceTooLow { nonce, next });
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
