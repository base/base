//! Whether derived payload attributes match a block the EL already has, as base-consensus's
//! `AttributesMatch` decides it (crates/consensus/engine/src/attributes.rs). A match lets
//! consolidation mark the existing unsafe block safe; a mismatch rebuilds the block from the
//! attributes.

use alloy_eips::{Encodable2718, eip1559::BaseFeeParams};
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_eth::{BlockTransactions, Withdrawals};
use base_common_consensus::{
    BaseTxEnvelope, EIP1559ParamError, HoloceneExtraData, JovianExtraData, decode_2718_canonical,
};
use base_common_genesis::{BaseFeature, RollupConfig};
use base_protocol::AttributesWithParent;

use crate::l2::RpcBlock;

/// The first difference between attributes and a block, or `None` when they match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    /// Different parent hashes (attributes, block).
    ParentHash(B256, B256),
    /// Different timestamps.
    Timestamp(u64, u64),
    /// Different prev randao.
    PrevRandao(B256, B256),
    /// The block's transactions are not full transactions.
    MalformedBlockTransactions,
    /// An attributes transaction is not canonically encoded.
    MalformedAttributesTransaction,
    /// Different transaction counts.
    TransactionLen(usize, usize),
    /// Different transactions (hashes).
    TransactionContent(B256, B256),
    /// Holocene is active but the attributes carry no EIP-1559 parameters.
    MissingAttributesEip1559,
    /// The block's extra data carries no EIP-1559 parameters.
    MissingBlockEip1559,
    /// Jovian is active but the attributes carry no minimum base fee.
    MissingAttributesMinBaseFee,
    /// Different minimum base fees.
    MinBaseFee(u64, u64),
    /// The block's extra data has an unknown version.
    InvalidExtraDataVersion,
    /// The block's extra data does not decode.
    UnknownExtraDataDecodingError,
    /// A zero denominator with a nonzero elasticity.
    InvalidEip1559ParamsCombination,
    /// Different EIP-1559 parameters (attributes, block).
    Eip1559Parameters(BaseFeeParams, BaseFeeParams),
    /// Different gas limits.
    GasLimit(u64, u64),
    /// The attributes carry no gas limit.
    MissingAttributesGasLimit,
    /// Different fee recipients.
    FeeRecipient(alloy_primitives::Address, alloy_primitives::Address),
    /// Different parent beacon block roots.
    ParentBeaconBlockRoot(Option<B256>, Option<B256>),
    /// Canyon withdrawals are not empty.
    CanyonWithdrawalsNotEmpty,
    /// The Canyon withdrawals root is not the empty root.
    CanyonNotEmptyHash,
    /// Withdrawals before Canyon.
    BedrockWithdrawals,
    /// No withdrawals root after Isthmus.
    IsthmusMissingWithdrawalsRoot,
}

/// Compares `attributes` with `block` in base-consensus's order; `None` is a match.
pub fn check(
    config: &RollupConfig,
    attributes: &AttributesWithParent,
    block: &RpcBlock,
) -> Option<Mismatch> {
    let attrs = &attributes.attributes;
    let header = &block.header.inner;
    if attributes.parent.block_info.hash != header.parent_hash {
        return Some(Mismatch::ParentHash(attributes.parent.block_info.hash, header.parent_hash));
    }
    if attrs.payload_attributes.timestamp != header.timestamp {
        return Some(Mismatch::Timestamp(attrs.payload_attributes.timestamp, header.timestamp));
    }
    if attrs.payload_attributes.prev_randao != header.mix_hash {
        return Some(Mismatch::PrevRandao(attrs.payload_attributes.prev_randao, header.mix_hash));
    }
    let attributes_txs = attrs.transactions.as_deref().unwrap_or_default();
    if let Some(mismatch) = check_transactions(attributes_txs, block) {
        return Some(mismatch);
    }
    let Some(gas_limit) = attrs.gas_limit else {
        return Some(Mismatch::MissingAttributesGasLimit);
    };
    if gas_limit != header.gas_limit {
        return Some(Mismatch::GasLimit(gas_limit, header.gas_limit));
    }
    if let Some(mismatch) = check_withdrawals(config, attributes, block) {
        return Some(mismatch);
    }
    if attrs.payload_attributes.parent_beacon_block_root != header.parent_beacon_block_root {
        return Some(Mismatch::ParentBeaconBlockRoot(
            attrs.payload_attributes.parent_beacon_block_root,
            header.parent_beacon_block_root,
        ));
    }
    if attrs.payload_attributes.suggested_fee_recipient != header.beneficiary {
        return Some(Mismatch::FeeRecipient(
            attrs.payload_attributes.suggested_fee_recipient,
            header.beneficiary,
        ));
    }
    check_eip1559(config, attributes, block)
}

fn check_withdrawals(
    config: &RollupConfig,
    attributes: &AttributesWithParent,
    block: &RpcBlock,
) -> Option<Mismatch> {
    let timestamp = block.header.timestamp;
    let attr_withdrawals =
        attributes.attributes.payload_attributes.withdrawals.as_ref().map(|w| Withdrawals::new(w.clone()));
    if config.is_feature_active_cascading(BaseFeature::Withdrawals, timestamp) {
        if attr_withdrawals.is_none_or(|w| !w.is_empty()) {
            return Some(Mismatch::CanyonWithdrawalsNotEmpty);
        }
        if block.withdrawals.as_ref().is_none_or(|w| !w.is_empty()) {
            return Some(Mismatch::CanyonWithdrawalsNotEmpty);
        }
        if !config.is_feature_active_cascading(BaseFeature::L2ToL1MessageRoot, timestamp)
            && block.header.inner.withdrawals_root != Some(alloy_consensus::EMPTY_ROOT_HASH)
        {
            return Some(Mismatch::CanyonNotEmptyHash);
        }
    } else if attr_withdrawals.is_some() {
        return Some(Mismatch::BedrockWithdrawals);
    }
    if config.is_feature_active_cascading(BaseFeature::L2ToL1MessageRoot, timestamp)
        && block.header.inner.withdrawals_root.is_none()
    {
        return Some(Mismatch::IsthmusMissingWithdrawalsRoot);
    }
    None
}

fn check_transactions(attributes_txs: &[Bytes], block: &RpcBlock) -> Option<Mismatch> {
    let block_txs = match &block.transactions {
        BlockTransactions::Hashes(_) | BlockTransactions::Full(_)
            if attributes_txs.is_empty() && block.transactions.is_empty() =>
        {
            return None;
        }
        BlockTransactions::Uncle | BlockTransactions::Hashes(_) => {
            return Some(Mismatch::MalformedBlockTransactions);
        }
        BlockTransactions::Full(block_txs) => block_txs,
    };
    if attributes_txs.len() != block_txs.len() {
        return Some(Mismatch::TransactionLen(attributes_txs.len(), block_txs.len()));
    }
    for (attr_tx_bytes, block_tx) in attributes_txs.iter().zip(block_txs) {
        if attr_tx_bytes.as_ref() == block_tx.inner.inner.inner().encoded_2718().as_slice() {
            continue;
        }
        let Ok(attr_tx) = decode_2718_canonical::<BaseTxEnvelope>(attr_tx_bytes) else {
            return Some(Mismatch::MalformedAttributesTransaction);
        };
        return Some(Mismatch::TransactionContent(attr_tx.tx_hash(), B256::from(*block_tx.inner.inner.tx_hash())));
    }
    None
}

fn check_eip1559(
    config: &RollupConfig,
    attributes: &AttributesWithParent,
    block: &RpcBlock,
) -> Option<Mismatch> {
    let timestamp = block.header.timestamp;
    let (ae, ad): (u128, u128) = match attributes.attributes.decode_eip_1559_params() {
        None => {
            if config.is_feature_active_cascading(BaseFeature::DynamicBaseFeeParameters, timestamp) {
                return Some(Mismatch::MissingAttributesEip1559);
            }
            return None;
        }
        Some((0, e)) if e != 0 => return Some(Mismatch::InvalidEip1559ParamsCombination),
        Some((0, 0)) => {
            let params = config.chain_op_config.post_canyon_params();
            (params.elasticity_multiplier, params.max_change_denominator)
        }
        Some((ae, ad)) => (ae.into(), ad.into()),
    };
    let extra_data = &block.header.extra_data;
    let decoded: Result<(u32, u32, Option<u64>), EIP1559ParamError> =
        if config.is_feature_active_cascading(BaseFeature::MinBaseFee, timestamp) {
            JovianExtraData::decode(extra_data).map(|(be, bd, mbf)| (be, bd, Some(mbf)))
        } else if config.is_feature_active_cascading(BaseFeature::DynamicBaseFeeParameters, timestamp)
        {
            HoloceneExtraData::decode(extra_data).map(|(be, bd)| (be, bd, None))
        } else {
            return Some(Mismatch::MissingBlockEip1559);
        };
    let (be, bd, block_mbf): (u128, u128, Option<u64>) = match decoded {
        Ok((be, bd, mbf)) => (be.into(), bd.into(), mbf),
        Err(EIP1559ParamError::NoEIP1559Params) => return Some(Mismatch::MissingBlockEip1559),
        Err(EIP1559ParamError::InvalidVersion(_)) => return Some(Mismatch::InvalidExtraDataVersion),
        Err(_) => return Some(Mismatch::UnknownExtraDataDecodingError),
    };
    if ae != be || ad != bd {
        return Some(Mismatch::Eip1559Parameters(
            BaseFeeParams { max_change_denominator: ad, elasticity_multiplier: ae },
            BaseFeeParams { max_change_denominator: bd, elasticity_multiplier: be },
        ));
    }
    if let Some(block_mbf) = block_mbf {
        let Some(attr_mbf) = attributes.attributes.min_base_fee else {
            return Some(Mismatch::MissingAttributesMinBaseFee);
        };
        if attr_mbf != block_mbf {
            return Some(Mismatch::MinBaseFee(attr_mbf, block_mbf));
        }
    }
    None
}
