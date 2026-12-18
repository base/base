use alloy_consensus::Header;
use alloy_eips::eip7825::MAX_TX_GAS_LIMIT_OSAKA;
use alloy_primitives::U256;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_evm2::{BaseEvmTypes, BaseSpecId};
use base_common_rpc_types_engine::ExecutionData;
use evm2::{Version, env::BlockEnv};
use reth_chainspec::EthChainSpec;

use crate::BaseNextBlockEnvAttributes;

/// Reth environment with Base fork identity and L1 fee data.
pub type BaseEvmEnv = reth_evm_ethereum::EthEvmEnv<BaseEvmTypes>;

/// Builds Base EVM environments from chain and payload metadata.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct BaseEvmEnvBuilder;

impl BaseEvmEnvBuilder {
    /// Builds the EVM version for a Base chain spec at `timestamp`.
    pub fn cfg_env(
        spec: BaseSpecId,
        timestamp: u64,
        chain_spec: &(impl Upgrades + EthChainSpec),
    ) -> Version {
        let mut version = Version::new(spec.into());
        version.chain_id = chain_spec.chain().id();
        #[cfg(feature = "devnet-pq")]
        if version.chain_id == base_common_consensus::PqAuth::CHAIN
            && spec.upgrade() == base_common_evm2::BaseUpgrade::Zenith
        {
            version.features.insert(evm2::EvmFeatures::FRAME_PROOF_PLACEHOLDERS);
        }
        if chain_spec.is_feature_active_at_timestamp(BaseFeature::TransactionGasLimitCap, timestamp)
        {
            version.tx_gas_limit_cap = MAX_TX_GAS_LIMIT_OSAKA;
        }
        version
    }
    /// Builds the environment for a Base header. All Base blocks are post-merge.
    pub fn evm_env(header: &Header, chain_spec: &(impl Upgrades + EthChainSpec)) -> BaseEvmEnv {
        let spec = BaseSpecId::from_header(chain_spec, header);
        let version = Self::cfg_env(spec, header.timestamp, chain_spec);
        let block = BlockEnv::<BaseEvmTypes> {
            number: U256::from(header.number),
            // Base slots follow L2 block numbers, including subsecond blocks.
            slot_num: U256::from(header.number),
            beneficiary: header.beneficiary,
            timestamp: U256::from(header.timestamp),
            prevrandao: header.mix_hash.into(),
            gas_limit: U256::from(header.gas_limit),
            basefee: U256::from(header.base_fee_per_gas.unwrap_or_default()),
            blob_basefee: U256::from(u8::from(spec.is_feature_enabled(BaseFeature::BlobHeader))),
            difficulty: U256::ZERO,
            ..Default::default()
        };
        BaseEvmEnv::new_with_version(spec, block, version)
    }
    /// Builds the environment for the next block given a parent header.
    pub fn next_evm_env(
        parent: &Header,
        attributes: &BaseNextBlockEnvAttributes,
        base_fee_per_gas: u64,
        chain_spec: &(impl Upgrades + EthChainSpec),
    ) -> BaseEvmEnv {
        Self::evm_env(
            &Header {
                number: parent.number.saturating_add(1),
                beneficiary: attributes.suggested_fee_recipient,
                timestamp: attributes.timestamp,
                mix_hash: attributes.prev_randao,
                gas_limit: attributes.gas_limit,
                base_fee_per_gas: Some(base_fee_per_gas),
                ..Default::default()
            },
            chain_spec,
        )
    }
    /// Builds the environment for engine payload execution.
    pub fn payload_evm_env(
        payload: &ExecutionData,
        chain_spec: &(impl Upgrades + EthChainSpec),
    ) -> BaseEvmEnv {
        let payload = payload.payload.as_v1();
        Self::evm_env(
            &Header {
                number: payload.block_number,
                beneficiary: payload.fee_recipient,
                timestamp: payload.timestamp,
                mix_hash: payload.prev_randao,
                gas_limit: payload.gas_limit,
                base_fee_per_gas: Some(payload.base_fee_per_gas.to()),
                ..Default::default()
            },
            chain_spec,
        )
    }
}
