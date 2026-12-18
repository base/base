//! The check: from a submitted transaction to the facts the pool admits, read at one head.

use std::sync::Arc;

use alloy_consensus::{Signed, Transaction, transaction::SignerRecoverable};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_base_tx::{IntrinsicGas, NonceManagerSlots};
use base_common_chains::BaseUpgradeExt;
use base_common_consensus::{
    BasePooledTransaction, CoinbaseTip, TxBaseConstants, TxBaseSigned, TxBaseStructure,
};
use base_common_flz::tx_estimated_size_fjord;
use base_common_genesis::BaseFeature;
use base_execution_base_tx::{
    AuthorizedTransaction, DelegationEffect, FeeCheck, NonceValidator, ResolvedSender,
    TransactionAuthorizer,
};
use base_mempool::{
    Accounts, Charge, Checked, Conditional, Facts, FactsError, Fees, Predicate, ReplaySlot,
    StorageSlot, Subject,
};
use revm::{
    context_interface::cfg::gas::calculate_initial_tx_gas,
    primitives::{eip3860, eip7825, hardfork::SpecId},
};

use crate::{CheckConfig, CheckError, CheckRefusal, Head, PooledTx, Reader, State, Submission};

/// What a transaction type reduces to before its predicates are added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reduced {
    /// What inclusion consumes.
    pub replay_slot: ReplaySlot,
    /// Its fees.
    pub fees: Fees,
    /// The accounts it charges.
    pub accounts: Accounts,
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
    /// Its validity predicates, as the pool reads them.
    pub predicates: Vec<Predicate>,
}

/// Checks submitted transactions against the protocol rules and the node's policy. It holds no
/// pool state, so any number of checks run in parallel.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    config: CheckConfig,
}

impl Check {
    /// A check with the node policy `config`.
    pub const fn new(config: CheckConfig) -> Self {
        Self { config }
    }

    /// The rules of the check that need neither a head nor state: the size bound, the
    /// predicates' shape, the decoding, the max fees, the chain id, and the signatures of
    /// the sender, the payer and the predicates. A trusted submission skips recovering an
    /// Ethereum sender and verifying the predicates' signature; a Base transaction is still
    /// authorized.
    ///
    /// Every refusal is the one [`Self::check`] gives for the same submission.
    pub fn shape(&self, submission: &Submission) -> Result<Shaped, CheckRefusal> {
        let size = submission.raw.len();
        if size > self.config.max_tx_bytes {
            return Err(CheckRefusal::Oversized { size, limit: self.config.max_tx_bytes });
        }
        let predicates = submission.validity.pool_predicates()?;
        let tx = BasePooledTransaction::decode_2718_exact(&submission.raw)
            .map_err(|_| CheckRefusal::Undecodable)?;
        let (sender, payer, delegation) = match &tx {
            BasePooledTransaction::Base(signed) => {
                let authorized = self.shape_base(signed, submission)?;
                (authorized.sender, authorized.payer, authorized.delegation)
            }
            BasePooledTransaction::Legacy(signed) => {
                self.shape_ethereum(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip2930(signed) => {
                self.shape_ethereum(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip1559(signed) => {
                self.shape_ethereum(signed, *tx.hash(), submission)?
            }
            BasePooledTransaction::Eip7702(signed) => {
                self.shape_ethereum(signed, *tx.hash(), submission)?
            }
        };
        Ok(Shaped { tx, sender, payer, delegation, predicates })
    }

    /// Checks `submission` at `head`, reading `state`, the state at `head`.
    ///
    /// [`Self::shape`] runs first, so sizes are bounded before any decoding and the signatures
    /// verified before any rule of the head, the first of which is the predicates' expiry
    /// ([`Validity::check_expiry`](crate::Validity::check_expiry)); state is read last. An account
    /// that cannot pay for the transaction alone is refused here, before the transaction takes the
    /// pool's time. The result carries every value read, so the pool decides readiness, funding and
    /// expiry on its own current values.
    ///
    /// A refusal is [`CheckError::Refused`], with the rule broken; a failed state read is
    /// [`CheckError::State`], which says nothing of the transaction.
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
        // The one `FastLZ` pass of the check: the L1 fee, the DA footprint and the pool's DA size
        // all derive from it.
        let estimated_size = tx_estimated_size_fjord(raw);
        let mut reader = Reader::new(state);
        let reduced = match &shaped.tx {
            BasePooledTransaction::Base(signed) => {
                self.reduce_base(head, &mut reader, signed, &shaped, raw, estimated_size)?
            }
            BasePooledTransaction::Legacy(signed) => {
                self.reduce_ethereum(head, &mut reader, signed, shaped.sender, raw, estimated_size)?
            }
            BasePooledTransaction::Eip2930(signed) => {
                self.reduce_ethereum(head, &mut reader, signed, shaped.sender, raw, estimated_size)?
            }
            BasePooledTransaction::Eip1559(signed) => {
                self.reduce_ethereum(head, &mut reader, signed, shaped.sender, raw, estimated_size)?
            }
            BasePooledTransaction::Eip7702(signed) => {
                self.reduce_ethereum(head, &mut reader, signed, shaped.sender, raw, estimated_size)?
            }
        };
        let size = raw.len();
        let size = u32::try_from(size)
            .map_err(|_| CheckRefusal::Oversized { size, limit: self.config.max_tx_bytes })?;
        let pooled = PooledTx::new(
            shaped.tx,
            shaped.sender,
            shaped.payer,
            submission.raw,
            estimated_size / 1_000_000,
            shaped.predicates,
            submission.validity.signature,
        );
        let facts = Facts::new(
            pooled.hash(),
            size,
            reduced.replay_slot,
            reduced.fees,
            reduced.accounts,
            &pooled,
        )
        .map_err(CheckRefusal::from)?;
        // The pool's own rule on the same values: what an account cannot pay for alone, no
        // ordering of the pool funds.
        let prices = head.prices();
        for (index, charge) in facts.charges().iter().enumerate() {
            let cost = facts.cost(index, &prices);
            let balance = reader.account(charge.account)?.balance;
            if cost > balance {
                let account = charge.account;
                return Err(CheckRefusal::InsufficientFunds { account, balance, cost }.into());
            }
        }
        // After the funds rule, so a transaction nobody pays for costs no predicate read.
        for predicate in pooled.predicates() {
            match predicate.subject() {
                Subject::Balance(address) | Subject::Nonce(address) => {
                    reader.account(address)?;
                }
                Subject::Storage(slot, _) => {
                    reader.storage(slot)?;
                }
                Subject::Number => {}
            }
        }
        let checked = Checked::new(Arc::new(pooled), head.id(), facts, reader.into_reads())
            .expect("the check reads every key its facts name");
        Ok(checked)
    }

    /// The stateless rules of a legacy, EIP-2930, EIP-1559 or EIP-7702 transaction, then its
    /// signature, unless a trusted caller sent its sender, and its predicates'. Returns its
    /// sender, its payer (the sender) and the delegation it installs (none of its own).
    fn shape_ethereum<T: Transaction>(
        &self,
        signed: &Signed<T>,
        tx_hash: B256,
        submission: &Submission,
    ) -> Result<(Address, Address, Option<DelegationEffect>), CheckRefusal>
    where
        Signed<T>: SignerRecoverable,
    {
        let tx = signed.tx();
        if tx.chain_id().is_some_and(|chain_id| chain_id != self.config.chain_id) {
            return Err(CheckRefusal::ChainId);
        }
        if tx.nonce() == u64::MAX {
            return Err(CheckRefusal::NonceSaturated);
        }
        if tx
            .max_priority_fee_per_gas()
            .is_some_and(|max_priority_fee_per_gas| max_priority_fee_per_gas > tx.max_fee_per_gas())
        {
            return Err(FactsError::MaxPriorityFeeAboveMaxFee.into());
        }
        if tx.authorization_list().is_some_and(|authorizations| authorizations.is_empty()) {
            return Err(CheckRefusal::EmptyAuthorizationList);
        }
        let sender = match submission.sender {
            Some(sender) => sender,
            None => signed.recover_signer().map_err(|_| CheckRefusal::Signature)?,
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
    ) -> Result<AuthorizedTransaction, CheckRefusal> {
        let tx = signed.tx();
        TxBaseStructure::validate(signed)?;
        signed.validate_admission_static(self.config.chain_id)?;
        match tx.nonce_key {
            TxBaseConstants::NONCE_KEY_MAX => signed.validate_nonceless_shape()?,
            _ if tx.nonce_sequence == u64::MAX => return Err(CheckRefusal::NonceSaturated),
            _ => {}
        }
        NonceValidator::validate_delegation(tx)?;

        let resolved = ResolvedSender::resolve(signed)?;
        let authorized = TransactionAuthorizer::authorize(signed, resolved)?;
        if submission.sender.is_some_and(|forwarded| forwarded != authorized.sender) {
            return Err(CheckRefusal::SenderMismatch);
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
    /// up front; the lane is the account nonce.
    fn reduce_ethereum<T: Transaction, S: State + ?Sized>(
        &self,
        head: &Head,
        reader: &mut Reader<'_, S>,
        signed: &Signed<T>,
        sender: Address,
        raw: &Bytes,
        estimated_size: u64,
    ) -> Result<Reduced, CheckError> {
        let tx = signed.tx();
        if tx.authorization_list().is_some() && !head.has(BaseFeature::Eip7702) {
            return Err(CheckRefusal::TypeNotActive.into());
        }
        let spec = head.upgrade().into_eth_spec();
        if tx.is_create()
            && spec.is_enabled_in(SpecId::SHANGHAI)
            && tx.input().len() > eip3860::MAX_INITCODE_SIZE
        {
            return Err(CheckRefusal::InitCodeTooLarge.into());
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
            return Err(CheckRefusal::IntrinsicGasTooLow.into());
        }
        Self::check_da_footprint(head, estimated_size)?;

        let account = reader.account(sender)?;
        Self::check_nonce(tx.nonce(), account.nonce)?;
        if account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !(head.has(BaseFeature::Eip7702) && Self::is_delegation(&code)) {
                return Err(CheckRefusal::SenderHasCode.into());
            }
        }
        let max_fee_per_gas = tx.max_fee_per_gas();
        let fees = Fees {
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas().unwrap_or(max_fee_per_gas),
            coinbase_tip: U256::ZERO,
            l1_units: head.l1_units(raw, estimated_size),
        };
        Ok(Reduced {
            replay_slot: ReplaySlot::Nonce(tx.nonce()),
            fees,
            accounts: Accounts::sender(sender, tx.value()),
        })
    }

    /// Reduces a Base transaction (type `0x79`).
    ///
    /// The payer, when it is not the sender, pays gas, L1 and operator fees on the gas limit
    /// plus the payer authentication; the sender pays the coinbase tip. That is what execution
    /// prepays: the value of the other calls is not, since a call the sender cannot fund
    /// reverts and the transaction is still included. The replay slot is a position in the sender's
    /// account nonce sequence (key zero), a position in one of its nonce channels (any other
    /// key but the maximum), or the one-time id of a nonceless transaction, and the window is
    /// the transaction's own.
    fn reduce_base<S: State + ?Sized>(
        &self,
        head: &Head,
        reader: &mut Reader<'_, S>,
        signed: &TxBaseSigned,
        shaped: &Shaped,
        raw: &Bytes,
        estimated_size: u64,
    ) -> Result<Reduced, CheckError> {
        let tx = signed.tx();
        if !head.has(BaseFeature::TxBase) {
            return Err(CheckRefusal::TypeNotActive.into());
        }
        let nonceless = tx.nonce_key == TxBaseConstants::NONCE_KEY_MAX;
        // The including block is never earlier than the head.
        if nonceless && signed.validate_nonceless_horizon(head.timestamp_ms()).is_err() {
            return Err(CheckRefusal::NoncelessWindowTooFar.into());
        }
        let sender = shaped.sender;
        let intrinsic = IntrinsicGas::compute(signed, sender);
        if tx.gas_limit < intrinsic.sender_floor()
            || intrinsic.execution_gas_available(tx.gas_limit).is_none()
        {
            return Err(CheckRefusal::IntrinsicGasTooLow.into());
        }
        let gas = FeeCheck::max_chargeable_gas(tx.gas_limit, intrinsic.payer_auth_cost);
        self.check_gas(head, gas, tx.max_priority_fee_per_gas)?;
        Self::check_da_footprint(head, estimated_size)?;

        let account = reader.account(sender)?;
        let replay_slot = match tx.nonce_key {
            TxBaseConstants::NONCE_KEY_MAX => {
                let id = tx.replay_id(sender);
                if reader.one_time_id_expiry_ms(id)? > head.timestamp_ms() {
                    return Err(CheckRefusal::Replayed.into());
                }
                ReplaySlot::OneTimeId(id)
            }
            U256::ZERO => {
                Self::check_nonce(tx.nonce_sequence, account.nonce)?;
                ReplaySlot::Nonce(tx.nonce_sequence)
            }
            key => {
                let slot = NonceManagerSlots::nonce_slot(sender, key)
                    .expect("a nonzero nonce key has a storage slot");
                let channel = StorageSlot { address: NonceManagerSlots::ADDRESS, slot };
                // A nonce channel word above `u64::MAX` saturates: execution refuses every position
                // of such a nonce channel, and so does this rule, since no sequence is `u64::MAX`.
                Self::check_nonce(
                    tx.nonce_sequence,
                    reader.storage(channel)?.saturating_to::<u64>(),
                )?;
                ReplaySlot::Channel(channel, tx.nonce_sequence)
            }
        };
        if shaped.delegation.is_some() && account.code_hash.has_code() {
            let code = reader.code(sender)?;
            if !DelegationEffect::can_replace_code(&code) {
                return Err(CheckRefusal::DelegationOverCode.into());
            }
        }
        let payer = if shaped.payer == sender {
            None
        } else {
            reader.account(shaped.payer)?;
            Some(Charge { account: shaped.payer, value: U256::ZERO })
        };

        let coinbase_tip = CoinbaseTip::decode(tx).unwrap_or_default();
        Ok(Reduced {
            replay_slot,
            fees: Fees {
                gas_limit: gas,
                max_fee_per_gas: tx.max_fee_per_gas,
                max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                coinbase_tip,
                l1_units: head.l1_units(raw, estimated_size),
            },
            accounts: Accounts { sender: Charge { account: sender, value: U256::ZERO }, payer },
        })
    }

    /// The gas rules every type shares, on `gas`, the most gas the transaction reserves in a
    /// block, and `max_priority_fee_per_gas`, its max priority fee per gas (the gas price for
    /// legacy and EIP-2930 transactions). The rules on the bytes alone run before the head's
    /// block gas limit.
    const fn check_gas(
        &self,
        head: &Head,
        gas: u64,
        max_priority_fee_per_gas: u128,
    ) -> Result<(), CheckRefusal> {
        if head.has(BaseFeature::TransactionGasLimitCap) && gas > eip7825::TX_GAS_LIMIT_CAP {
            return Err(CheckRefusal::GasAboveTxCap { gas, cap: eip7825::TX_GAS_LIMIT_CAP });
        }
        if let Some(cap) = self.config.max_tx_gas
            && gas > cap
        {
            return Err(CheckRefusal::GasAboveTxCap { gas, cap });
        }
        let minimum = self.config.min_max_priority_fee_per_gas;
        if max_priority_fee_per_gas < minimum {
            return Err(CheckRefusal::MaxPriorityFeeBelowMinimum { minimum });
        }
        if gas > head.gas_limit() {
            return Err(CheckRefusal::GasAboveBlockLimit { gas, limit: head.gas_limit() });
        }
        Ok(())
    }

    /// A nonce below `next_nonce`, the next nonce of its sequence (the sender's account nonce or a
    /// channel's), was consumed by a block. The pool has the same rule; refusing here, on a
    /// check worker, keeps a flood of used nonces off the pool's single writer.
    const fn check_nonce(nonce: u64, next_nonce: u64) -> Result<(), CheckRefusal> {
        if nonce < next_nonce {
            return Err(CheckRefusal::NonceTooLow { nonce, next_nonce });
        }
        Ok(())
    }

    /// The DA footprint of a transaction whose `FastLZ` size estimate is `estimated_size` must fit
    /// in a block.
    fn check_da_footprint(head: &Head, estimated_size: u64) -> Result<(), CheckRefusal> {
        let footprint = head.da_footprint(estimated_size);
        if footprint > head.gas_limit() {
            return Err(CheckRefusal::DaFootprint { footprint, limit: head.gas_limit() });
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
    ) -> Result<(), CheckRefusal> {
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
