//! Blocks to convert: an L1 info transaction, transfers and Base transactions, with the
//! senders a node recovers and signatures nobody checks.

use alloy_consensus::{Block, BlockBody, Header, Sealed, Signed, TxEip1559};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use base_common_consensus::{
    BaseBlock, BaseTxEnvelope, L1BlockInfoJovian, Predeploys, TxBase, TxBaseSigned, TxDeposit,
};
use reth_primitives_traits::RecoveredBlock;
use revm::{
    database::{AccountStatus, BundleAccount, BundleState, states::StorageSlot},
    state::AccountInfo,
};

/// Gas limit of every test block.
pub const GAS_LIMIT: u64 = 30_000_000;

/// Base fee of every test block.
pub const BASE_FEE: u64 = 1_000_000_000;

/// Jovian base fee parameters in a header's extra data: version 1, with zero elasticity and
/// denominator for the chain's defaults, and no minimum base fee.
pub const JOVIAN_EXTRA_DATA: [u8; 17] = {
    let mut extra = [0; 17];
    extra[0] = 1;
    extra
};

/// An account a hand-made bundle lists: its info before and after the block, and its slots
/// as `(slot, before, after)`.
#[derive(Debug, Clone)]
pub struct BundleEntry {
    /// The account.
    pub address: Address,
    /// Its info before the block; `None` if it did not exist.
    pub before: Option<AccountInfo>,
    /// Its info after the block; `None` if it was deleted.
    pub after: Option<AccountInfo>,
    /// Its slots the block wrote or read.
    pub slots: Vec<(U256, U256, U256)>,
}

/// Builds test blocks, their transactions and bundles.
#[derive(Debug, Clone, Copy)]
pub struct TestBlocks;

impl TestBlocks {
    /// An account with `balance` and `nonce`, without code.
    pub fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo { balance: U256::from(balance), nonce, ..AccountInfo::default() }
    }

    /// The bundle of a block that changed `entries`.
    pub fn bundle(entries: impl IntoIterator<Item = BundleEntry>) -> BundleState {
        let state = entries
            .into_iter()
            .map(|entry| {
                let slots = entry
                    .slots
                    .into_iter()
                    .map(|(slot, before, after)| (slot, StorageSlot::new_changed(before, after)))
                    .collect();
                let account =
                    BundleAccount::new(entry.before, entry.after, slots, AccountStatus::Changed);
                (entry.address, account)
            })
            .collect();
        BundleState { state, ..BundleState::default() }
    }

    /// L1 info whose fee fields all derive from `seed`, none of them zero.
    pub const fn l1_info(seed: u64) -> L1BlockInfoJovian {
        L1BlockInfoJovian::new(
            100 + seed,
            1_700_000_000 + seed,
            7 + seed,
            B256::repeat_byte(0x11),
            seed % 5,
            Address::repeat_byte(0x22),
            11 + seed as u128,
            13 + seed as u32 % 1_000,
            17 + seed as u32 % 1_000,
            19 + seed as u32 % 1_000,
            23 + seed,
            29 + seed as u16 % 100,
        )
    }

    /// The L1 info deposit carrying `calldata`, the first transaction of every block.
    pub fn l1_info_tx(calldata: Bytes) -> BaseTxEnvelope {
        BaseTxEnvelope::Deposit(Sealed::new(TxDeposit {
            to: TxKind::Call(Predeploys::L1_BLOCK_INFO),
            gas_limit: 1_000_000,
            input: calldata,
            ..TxDeposit::default()
        }))
    }

    /// A transfer at account nonce `nonce`.
    pub fn transfer(nonce: u64) -> BaseTxEnvelope {
        let tx = TxEip1559 {
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 2 * BASE_FEE as u128,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            value: U256::from(1),
            ..TxEip1559::default()
        };
        BaseTxEnvelope::Eip1559(Signed::new_unhashed(tx, Signature::test_signature()))
    }

    /// A Base transaction on lane `nonce_key` at `nonce_sequence`; the maximum key makes it
    /// nonce-free.
    pub fn base_tx(nonce_key: U256, nonce_sequence: u64) -> BaseTxEnvelope {
        let tx = TxBase { nonce_key, nonce_sequence, valid_before: 9, ..TxBase::default() };
        BaseTxEnvelope::Base(TxBaseSigned::new(tx, Bytes::from(vec![1; 65]), Bytes::new()))
    }

    /// Block `number` on `parent` at `timestamp`, with `txs` and their senders.
    pub fn block(
        number: u64,
        parent: B256,
        timestamp: u64,
        txs: Vec<(Address, BaseTxEnvelope)>,
    ) -> RecoveredBlock<BaseBlock> {
        let (senders, transactions) = txs.into_iter().unzip();
        let header = Header {
            number,
            parent_hash: parent,
            timestamp,
            gas_limit: GAS_LIMIT,
            base_fee_per_gas: Some(BASE_FEE),
            extra_data: JOVIAN_EXTRA_DATA.into(),
            ..Header::default()
        };
        let body = BlockBody { transactions, ..BlockBody::default() };
        RecoveredBlock::new_unhashed(Block { header, body }, senders)
    }
}
