//! The chain a node runs: Base mainnet, Base Sepolia, or a geth-style genesis file with Base's
//! extensions (the format base-reth takes as `--chain`, see
//! `crates/common/rpc-types/src/genesis.rs` and `crates/execution/chainspec/src/spec.rs`).

use std::{collections::BTreeMap, sync::Arc};

use alloy_consensus::{EMPTY_ROOT_HASH, Header, constants::EMPTY_WITHDRAWALS};
use alloy_eips::{eip1559::INITIAL_BASE_FEE, eip7685::EMPTY_REQUESTS_HASH};
use alloy_genesis::{ChainConfig, Genesis as GethGenesis};
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256, b256, keccak256};
use base_common_consensus::Predeploys;
use base_common_genesis::{
    BaseFeature, BaseUpgrade, BaseUpgradeConfig, FeeConfig, UpgradeActivation, UpgradeConfig,
};
use base_tiger_evm::ChainSpec;
use serde::Deserialize;

use crate::witness::{GenesisAccount, build_state, storage_root};

/// Base fee parameters of chains whose genesis has no `optimism` section (Ethereum's).
const ETHEREUM_FEE_CONFIG: FeeConfig =
    FeeConfig { eip1559_elasticity: 2, eip1559_denominator: 8, eip1559_denominator_canyon: 8 };

/// A chain's parameters and genesis block.
#[derive(Debug, Clone)]
pub struct Genesis {
    /// Execution and validation parameters.
    pub chain: ChainSpec,
    /// The genesis header.
    pub header: Header,
    /// The genesis block hash (Base mainnet and Sepolia have legacy hashes that differ from
    /// the header's own).
    pub hash: B256,
    /// The genesis state, when known. Built-in chains carry none: a node joins them from a
    /// datadir or a stateless start, never by replaying from genesis.
    pub alloc: Option<Arc<BTreeMap<Address, GenesisAccount>>>,
    /// The genesis file's `config` section, as `debug_chainConfig` starts from it.
    pub config: ChainConfig,
}

/// Base's fields in a genesis file's `config`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseConfig {
    regolith_time: Option<u64>,
    canyon_time: Option<u64>,
    ecotone_time: Option<u64>,
    fjord_time: Option<u64>,
    granite_time: Option<u64>,
    holocene_time: Option<u64>,
    isthmus_time: Option<u64>,
    jovian_time: Option<u64>,
    #[serde(default)]
    base: BaseUpgradeConfig,
    activation_admin_address: Option<Address>,
    block_time: Option<u64>,
    optimism: Option<FeeInfo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeeInfo {
    eip1559_elasticity: Option<u64>,
    eip1559_denominator: Option<u64>,
    eip1559_denominator_canyon: Option<u64>,
}

impl Genesis {
    /// The `config` section of base-reth's bundled Base mainnet genesis file.
    const BASE_MAINNET_CONFIG: &str = r#"{"chainId":8453,"homesteadBlock":0,"eip150Block":0,"eip155Block":0,"eip158Block":0,"byzantiumBlock":0,"constantinopleBlock":0,"petersburgBlock":0,"istanbulBlock":0,"muirGlacierBlock":0,"berlinBlock":0,"londonBlock":0,"arrowGlacierBlock":0,"grayGlacierBlock":0,"mergeNetsplitBlock":0,"bedrockBlock":0,"regolithTime":1686789347,"terminalTotalDifficulty":0,"terminalTotalDifficultyPassed":true,"optimism":{"eip1559Elasticity":6,"eip1559Denominator":50}}"#;
    /// The `config` section of base-reth's bundled Base Sepolia genesis file.
    const BASE_SEPOLIA_CONFIG: &str = r#"{"chainId":84532,"homesteadBlock":0,"eip150Block":0,"eip155Block":0,"eip158Block":0,"byzantiumBlock":0,"constantinopleBlock":0,"petersburgBlock":0,"istanbulBlock":0,"muirGlacierBlock":0,"berlinBlock":0,"londonBlock":0,"arrowGlacierBlock":0,"grayGlacierBlock":0,"mergeNetsplitBlock":0,"bedrockBlock":0,"regolithTime":1695768288,"terminalTotalDifficulty":0,"terminalTotalDifficultyPassed":true,"optimism":{"eip1559Elasticity":10,"eip1559Denominator":50}}"#;
    /// Base mainnet's legacy genesis hash.
    const BASE_MAINNET_HASH: B256 =
        b256!("f712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd");
    /// Base Sepolia's legacy genesis hash.
    const BASE_SEPOLIA_HASH: B256 =
        b256!("0dcc9e089e30b90ddfc55be9a37dd15bc551aeee999d2e2b51414c54eaf934e4");

    /// The chain named by `--chain`: `base`, `base-sepolia`, or a path to a genesis file, with
    /// `activations` (an L1 upgrade-signal schedule read at startup) applied over its upgrades.
    pub fn load(chain: &str, activations: &[(BaseUpgrade, UpgradeActivation)]) -> Result<Self, String> {
        match chain {
            "base" | "base-mainnet" => {
                Self::built_in(ChainSpec::base_mainnet(), Self::BASE_MAINNET_HASH, Self::BASE_MAINNET_CONFIG, activations)
            }
            "base-sepolia" => Self::built_in(ChainSpec::base_sepolia(), Self::BASE_SEPOLIA_HASH, Self::BASE_SEPOLIA_CONFIG, activations),
            path => {
                let json = std::fs::read_to_string(path)
                    .map_err(|error| format!("reading genesis {path}: {error}"))?;
                Self::parse(&json, activations)
            }
        }
    }

    /// A built-in chain. Its genesis header is a stub under the legacy hash, which `activations`
    /// leave unchanged: no upgrade is active at either chain's genesis.
    fn built_in(
        mut chain: ChainSpec,
        hash: B256,
        config: &str,
        activations: &[(BaseUpgrade, UpgradeActivation)],
    ) -> Result<Self, String> {
        Self::apply_activations(&mut chain, activations)?;
        let header = Header {
            number: chain.genesis_number,
            timestamp: chain.genesis_timestamp,
            ..Header::default()
        };
        let config = serde_json::from_str(config).expect("built-in genesis config parses");
        Ok(Self { chain, header, hash, alloc: None, config })
    }

    /// Applies an L1 upgrade-signal schedule to `chain`'s upgrades, as base-reth's
    /// `UpgradeActivationSink for BaseChainSpec`: only execution upgrades enter its fork
    /// schedule, so contract-only ones (Delta, PectraBlobSchedule, Zenith) keep the chain's own
    /// times, and a Beryl schedule needs a non-zero activation admin.
    fn apply_activations(
        chain: &mut ChainSpec,
        activations: &[(BaseUpgrade, UpgradeActivation)],
    ) -> Result<(), String> {
        let check = |chain: &ChainSpec| {
            if chain.upgrades.base.beryl.is_some() && chain.activation_admin.is_none_or(|admin| admin.is_zero()) {
                return Err(format!("Beryl-enabled chain {} needs a non-zero activationAdminAddress", chain.chain_id));
            }
            Ok(())
        };
        // base-reth checks the chain spec when it builds it and again after each activation.
        check(chain)?;
        for (upgrade, activation) in activations.iter().filter(|(upgrade, _)| upgrade.is_execution()) {
            chain.upgrades.set_activation(*upgrade, *activation);
            check(chain)?;
        }
        Ok(())
    }

    /// Parses a genesis file with `activations` applied, building its chain spec and genesis
    /// header as base-reth does (the header after `refresh_genesis_header`).
    pub fn parse(json: &str, activations: &[(BaseUpgrade, UpgradeActivation)]) -> Result<Self, String> {
        let genesis: GethGenesis =
            serde_json::from_str(json).map_err(|error| format!("parsing genesis: {error}"))?;
        let config: BaseConfig = genesis
            .config
            .extra_fields
            .deserialize_as()
            .map_err(|error| format!("parsing genesis config: {error}"))?;
        let fee_config = match config.optimism {
            Some(FeeInfo {
                eip1559_elasticity: Some(elasticity),
                eip1559_denominator: Some(denominator),
                eip1559_denominator_canyon,
            }) => FeeConfig {
                eip1559_elasticity: elasticity,
                eip1559_denominator: denominator,
                eip1559_denominator_canyon: eip1559_denominator_canyon.unwrap_or(denominator),
            },
            _ => ETHEREUM_FEE_CONFIG,
        };
        let upgrades = UpgradeConfig {
            regolith_time: config.regolith_time,
            canyon_time: config.canyon_time,
            delta_time: None,
            ecotone_time: config.ecotone_time,
            fjord_time: config.fjord_time,
            granite_time: config.granite_time,
            holocene_time: config.holocene_time,
            pectra_blob_schedule_time: None,
            isthmus_time: config.isthmus_time,
            jovian_time: config.jovian_time,
            base: config.base,
        };
        let mut chain = ChainSpec {
            chain_id: genesis.config.chain_id,
            upgrades,
            fee_config,
            genesis_number: genesis.number.unwrap_or_default(),
            genesis_timestamp: genesis.timestamp,
            block_time: config.block_time.unwrap_or_default(),
            activation_admin: config.activation_admin_address,
        };
        Self::apply_activations(&mut chain, activations)?;
        if genesis.config.london_block != Some(0) {
            return Err("only chains with London at genesis are supported".into());
        }

        let alloc: BTreeMap<Address, GenesisAccount> = genesis
            .alloc
            .iter()
            .map(|(address, account)| {
                let code = account.code.clone().unwrap_or_default();
                let storage = account
                    .storage
                    .iter()
                    .flatten()
                    .filter(|(_, value)| !value.is_zero())
                    .map(|(slot, value)| (U256::from_be_bytes(slot.0), U256::from_be_bytes(value.0)))
                    .collect();
                let code_hash = if code.is_empty() { KECCAK256_EMPTY } else { keccak256(&code) };
                let account = GenesisAccount {
                    nonce: account.nonce.unwrap_or_default(),
                    balance: account.balance,
                    code_hash,
                    code,
                    storage,
                };
                (*address, account)
            })
            .collect();
        let state = build_state(&alloc);
        let header = Self::header(&genesis, &chain, &alloc, state);
        let hash = header.hash_slow();
        Ok(Self { chain, header, hash, alloc: Some(Arc::new(alloc)), config: genesis.config.clone() })
    }

    /// The genesis header (`reth_chainspec::make_genesis_header` plus Base's Isthmus
    /// withdrawals root).
    fn header(
        genesis: &GethGenesis,
        chain: &ChainSpec,
        alloc: &BTreeMap<Address, GenesisAccount>,
        state_root: B256,
    ) -> Header {
        let timestamp = genesis.timestamp;
        let cancun = chain.is_active(BaseFeature::BlobHeader, timestamp);
        // From Isthmus the withdrawals root is the message passer's storage root (the empty root
        // when it has no storage, the same value as before Isthmus).
        let withdrawals_root = if chain.is_active(BaseFeature::L2ToL1MessageRoot, timestamp) {
            Some(alloc.get(&Predeploys::L2_TO_L1_MESSAGE_PASSER).map_or(EMPTY_ROOT_HASH, |passer| {
                storage_root(&passer.storage)
            }))
        } else {
            chain.is_active(BaseFeature::Withdrawals, timestamp).then_some(EMPTY_WITHDRAWALS)
        };
        Header {
            number: genesis.number.unwrap_or_default(),
            parent_hash: genesis.parent_hash.unwrap_or_default(),
            gas_limit: genesis.gas_limit,
            difficulty: genesis.difficulty,
            nonce: genesis.nonce.into(),
            extra_data: genesis.extra_data.clone(),
            state_root,
            timestamp,
            mix_hash: genesis.mix_hash,
            beneficiary: genesis.coinbase,
            base_fee_per_gas: Some(genesis.base_fee_per_gas.map_or(INITIAL_BASE_FEE, |fee| fee as u64)),
            withdrawals_root,
            parent_beacon_block_root: cancun.then_some(B256::ZERO),
            blob_gas_used: cancun.then(|| genesis.blob_gas_used.unwrap_or(0)),
            excess_blob_gas: cancun.then(|| genesis.excess_blob_gas.unwrap_or(0)),
            requests_hash: chain
                .is_active(BaseFeature::EmptyRequestsHash, timestamp)
                .then_some(EMPTY_REQUESTS_HASH),
            ..Header::default()
        }
    }
}

/// The genesis allocation as the state changes of block zero.
pub fn genesis_changes(alloc: &BTreeMap<Address, GenesisAccount>) -> base_tiger_trie::BlockChanges {
    let mut changes = base_tiger_trie::BlockChanges::default();
    for (address, account) in alloc {
        let info = base_tiger_trie::AccountInfo {
            nonce: account.nonce,
            balance: account.balance,
            code_hash: account.code_hash,
        };
        changes.accounts.push((*address, Some(info)));
        changes.storage.extend(account.storage.iter().map(|(slot, value)| (*address, *slot, *value)));
        if !account.code.is_empty() {
            changes.codes.push((account.code_hash, account.code.clone()));
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use base_common_genesis::{BaseUpgrade, UpgradeActivation};

    use super::Genesis;
    use crate::rpc::test_utils::genesis;

    /// An L1 schedule applied at startup moves execution upgrades only and rebuilds the genesis
    /// header, as base-reth's chain spec sink and `refresh_genesis_header` do.
    #[test]
    fn startup_activations_move_execution_upgrades_and_rebuild_the_header() {
        let json = genesis().to_string();
        let plain = Genesis::parse(&json, &[]).unwrap();
        assert!(plain.header.parent_beacon_block_root.is_some());

        let at_genesis = [(BaseUpgrade::Ecotone, UpgradeActivation::Timestamp(0))];
        assert_eq!(Genesis::parse(&json, &at_genesis).unwrap().hash, plain.hash);

        let schedule = [
            (BaseUpgrade::Delta, UpgradeActivation::Timestamp(7)),
            (BaseUpgrade::Ecotone, UpgradeActivation::Timestamp(5)),
            (BaseUpgrade::Isthmus, UpgradeActivation::Never),
        ];
        let moved = Genesis::parse(&json, &schedule).unwrap();
        assert_eq!(moved.chain.upgrades.delta_time, None);
        assert_eq!(moved.chain.upgrades.ecotone_time, Some(5));
        assert_eq!(moved.chain.upgrades.isthmus_time, None);
        assert_eq!(moved.header.parent_beacon_block_root, None);
        assert_eq!(moved.header.requests_hash, None);
        assert_ne!(moved.hash, plain.hash);

        let beryl = [(BaseUpgrade::Beryl, UpgradeActivation::Timestamp(9))];
        assert!(Genesis::parse(&json, &beryl).unwrap_err().contains("activationAdminAddress"));
        assert!(Genesis::load("base", &beryl).is_ok());
    }
}
