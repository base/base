//! A block reth executed, reduced to what the pool follows.

use alloy_consensus::BlockHeader;
use alloy_primitives::B256;
use base_common_base_tx::NonceManagerSlots;
use base_common_chains::{BaseUpgradeExt, Upgrades};
use base_common_consensus::{BaseBlock, BaseTimeUpdateTx, BaseTxEnvelope, TxBaseConstants};
use base_common_evm::L1BlockInfo;
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::{BaseBlockExecutionError, extract_l1_info};
use base_mempool::{AccountState, Block, Change, Changes, CodeHash, Env, LaneId, StorageSlot};
use base_mempool_actor::ChainBlock;
use base_mempool_check::{Head, HeadError};
use reth_chainspec::EthChainSpec;
use reth_primitives_traits::RecoveredBlock;
use revm::{database::BundleState, state::AccountInfo};

/// Why a block cannot be followed. Every block reth executed converts; an error is a node
/// fault.
#[derive(Debug, thiserror::Error)]
pub enum ChainBlockError {
    /// The block has no readable L1 info transaction.
    #[error("no L1 info in the block: {0}")]
    L1Info(#[from] BaseBlockExecutionError),
    /// The block's rollup fees cannot be priced.
    #[error(transparent)]
    Head(#[from] HeadError),
}

/// Converts the blocks reth executed into the blocks the pool follows.
#[derive(Debug, Clone, Copy)]
pub struct RethBlock;

impl RethBlock {
    /// Converts `block`, executed into `bundle`, the state changes of that block alone. Pure: it
    /// reads nothing but its arguments.
    ///
    /// The head's rollup fees come from the block's L1 info transaction, which is what its state
    /// holds once it executed; genesis has none and prices them at zero. Until a build gives the
    /// next block's timestamp, the pool takes it at its parent's time: the earliest it can be, so
    /// no window closes early. The next block's rules are read at that time too, so at a fork
    /// the first block's transactions are checked by the rules before it, and those rules alone
    /// refuse or allow are caught by the build or wait one block.
    pub fn convert(
        block: &RecoveredBlock<BaseBlock>,
        bundle: &BundleState,
        spec: &BaseChainSpec,
    ) -> Result<ChainBlock, ChainBlockError> {
        let header = block.header();
        let id = block.num_hash();
        let txs = &block.body().transactions;
        let timestamp = header.timestamp();
        let timestamp_ms = spec
            .is_feature_active_at_timestamp(BaseFeature::SubsecondBlocks, timestamp)
            .then(|| BaseTimeUpdateTx::decode_timestamp_ms(txs, timestamp))
            .flatten()
            .unwrap_or_else(|| timestamp.saturating_mul(1_000));
        let l1_info =
            if id.number == 0 { L1BlockInfo::default() } else { extract_l1_info(block.body())? };
        let upgrade = BaseUpgrade::from_timestamp(spec, timestamp);
        let head = Head::from_l1_info(id, timestamp_ms, header.gas_limit(), upgrade, &l1_info)?;
        let env = Env {
            number: id.number + 1,
            timestamp_ms,
            // As the EVM config computes it: genesis has no base fee parameters to read.
            base_fee: spec.next_block_base_fee(header, timestamp).unwrap_or_default(),
            tx_gas_limit: header.gas_limit(),
            prices: head.prices(),
            rules: upgrade as u64,
        };
        let (lanes, onces) = Self::lanes_and_onces(block);
        let block = Block {
            id,
            parent: header.parent_hash(),
            changes: Self::changes(bundle, lanes),
            txs: txs.iter().map(BaseTxEnvelope::tx_hash).collect(),
            onces,
        };
        Ok(ChainBlock::new(block, head, env))
    }

    /// The lanes with a nonzero key the block's transactions used, and the one-time ids its
    /// nonce-free transactions consumed. Both come from the transactions: a lane's nonce slot is
    /// a hash, so the lane cannot be read back from the slot.
    fn lanes_and_onces(block: &RecoveredBlock<BaseBlock>) -> (Vec<LaneId>, Vec<B256>) {
        let (mut lanes, mut onces) = (Vec::new(), Vec::new());
        for (sender, tx) in block.transactions_with_sender() {
            let BaseTxEnvelope::Base(signed) = tx else { continue };
            let key = signed.tx().nonce_key;
            if key == TxBaseConstants::NONCE_KEY_MAX {
                onces.push(signed.tx().replay_id(*sender));
            } else if !key.is_zero() {
                lanes.push(LaneId { sender: *sender, key });
            }
        }
        lanes.sort_unstable();
        lanes.dedup();
        (lanes, onces)
    }

    /// The values `bundle` changed. A bundle also lists what the block loaded without changing,
    /// so only entries whose value moved are kept.
    fn changes(bundle: &BundleState, lanes: Vec<LaneId>) -> Changes {
        let mut changes = Changes::default();
        for (address, account) in &bundle.state {
            // The bundle compares a destroyed account's storage against zero. EIP-6780 and
            // EIP-7610 leave no storage before the block on an account destroyed in it.
            debug_assert!(
                !account.was_destroyed()
                    || account.original_info.as_ref().is_none_or(AccountInfo::is_empty_code_hash),
                "an account with code before the block was destroyed in it"
            );
            let before = Self::account_state(account.original_info.as_ref());
            let after = Self::account_state(account.info.as_ref());
            if before != after {
                changes.accounts.push((*address, Change { before, after }));
            }
            for (slot, value) in &account.storage {
                if value.is_changed() {
                    let change = Change {
                        before: value.previous_or_original_value,
                        after: value.present_value,
                    };
                    changes.storage.push((StorageSlot { address: *address, slot: *slot }, change));
                }
            }
        }
        let nonces = bundle.state.get(&NonceManagerSlots::ADDRESS);
        for lane in lanes {
            let slot = NonceManagerSlots::nonce_slot(lane.sender, lane.key)
                .expect("a nonzero nonce key has a nonce manager slot");
            if let Some(value) = nonces.and_then(|account| account.storage.get(&slot))
                && value.is_changed()
            {
                let before = value.previous_or_original_value.as_limbs()[0];
                changes
                    .sequences
                    .push((lane, Change { before, after: value.present_value.as_limbs()[0] }));
            }
        }
        changes
    }

    /// An account as the pool reads it; a missing one is the default.
    fn account_state(info: Option<&AccountInfo>) -> AccountState {
        info.map(|info| AccountState {
            balance: info.balance,
            nonce: info.nonce,
            code_hash: CodeHash::new(info.code_hash),
        })
        .unwrap_or_default()
    }
}
