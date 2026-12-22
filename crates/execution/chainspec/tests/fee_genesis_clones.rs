//! Isolated allocator regression test, following rpc-types-engine's allocation harness.
//! The sentinel JSON string is owned by Genesis, so each deep clone allocates it once.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
};

use alloy_consensus::Header;
use alloy_eips::eip7840::BlobParams;
use alloy_genesis::GenesisAccount;
use alloy_primitives::Address;
use base_common_chains::ChainConfig;
use base_common_genesis::{BaseUpgrade, RuntimeUpgradeRegistry};
use base_execution_chainspec::BaseChainSpec;
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_ethereum_forks::{EthereumHardfork, ForkCondition};

thread_local! {
    static CLONES: Cell<usize> = const { Cell::new(0) };
}

/// Counts the uniquely sized owned genesis sentinel without cross-thread noise.
#[derive(Debug)]
pub struct GenesisCloneAllocator;
// SAFETY: allocation and deallocation are forwarded unchanged to System.
unsafe impl GlobalAlloc for GenesisCloneAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller supplies the valid layout forwarded to System.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && layout.size() == 65_537 {
            let _ = CLONES.try_with(|n| n.set(n.get() + 1));
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: caller supplies the original pointer and layout.
        unsafe { System.dealloc(ptr, layout) };
    }
}
#[global_allocator]
static ALLOCATOR: GenesisCloneAllocator = GenesisCloneAllocator;

/// Both startup and runtime fallback fee paths must avoid all genesis deep clones.
#[test]
fn fee_lookups_clone_genesis_exactly_zero_times() {
    let mut config = ChainConfig::mainnet().clone();
    config.chain_id = 9_117_002;
    config.beryl_timestamp = None;
    config.cobalt_timestamp = None;
    let mut spec = BaseChainSpec::try_from(&config).unwrap();
    spec.inner
        .genesis
        .config
        .extra_fields
        .insert("clone_sentinel".into(), serde_json::Value::String("x".repeat(65_537)));
    for i in 0..512u64 {
        spec.inner.genesis.alloc.insert(
            Address::from_word(alloy_primitives::B256::from(alloy_primitives::U256::from(i))),
            GenesisAccount::default(),
        );
    }
    CLONES.with(|n| n.set(0));
    black_box(spec.genesis().clone());
    assert_eq!(
        CLONES.with(Cell::get),
        1,
        "positive control: one genesis clone allocates exactly one sentinel"
    );
    let parent = Header {
        timestamp: 998,
        gas_limit: 30_000_000,
        gas_used: 25_000_000,
        base_fee_per_gas: Some(1_000_000_000),
        ..Default::default()
    };
    let mut counts = Vec::new();
    for runtime_override in [false, true] {
        if runtime_override {
            RuntimeUpgradeRegistry::set_activation_timestamp(
                config.chain_id,
                BaseUpgrade::Canyon,
                1000,
            );
        }
        for path in ["blob", "params", "next_fee"] {
            CLONES.with(|n| n.set(0));
            for _ in 0..1025 {
                match path {
                    "blob" => {
                        black_box(spec.blob_params_at_timestamp(1000));
                    }
                    "params" => {
                        black_box(spec.base_fee_params_at_timestamp(1000));
                    }
                    _ => {
                        black_box(spec.next_block_base_fee(&parent, 1000));
                    }
                }
            }
            counts.push(CLONES.with(Cell::get));
        }
    }
    assert_eq!(
        counts,
        [0, 0, 0, 0, 0, 0],
        "1025 lookups per path: startup blob/params/next_fee, then runtime blob/params/next_fee must each clone genesis zero times"
    );
    RuntimeUpgradeRegistry::clear_chain(config.chain_id);
}

/// Compatibility guard, also passes with the old cloning implementation.
#[test]
fn runtime_blob_ladder_and_explicit_schedule_have_literal_outputs() {
    let mut config = ChainConfig::mainnet().clone();
    config.chain_id = 9_117_003;
    config.beryl_timestamp = None;
    config.cobalt_timestamp = None;
    let mut spec = BaseChainSpec::try_from(&config).unwrap();
    for fork in [EthereumHardfork::Cancun, EthereumHardfork::Prague, EthereumHardfork::Osaka] {
        spec.inner.hardforks.insert(fork, ForkCondition::Never);
    }
    for (upgrade, time) in
        [(BaseUpgrade::Ecotone, 100), (BaseUpgrade::Isthmus, 200), (BaseUpgrade::Azul, 300)]
    {
        RuntimeUpgradeRegistry::set_activation_timestamp(config.chain_id, upgrade, time);
    }
    // Explicit protocol values, not values obtained from the implementation under test.
    let cancun = BlobParams {
        target_blob_count: 3,
        max_blob_count: 6,
        update_fraction: 3_338_477,
        min_blob_fee: 1,
        max_blobs_per_tx: 6,
        blob_base_cost: 0,
    };
    let prague = BlobParams {
        target_blob_count: 6,
        max_blob_count: 9,
        update_fraction: 5_007_716,
        min_blob_fee: 1,
        max_blobs_per_tx: 9,
        blob_base_cost: 0,
    };
    let osaka = BlobParams {
        target_blob_count: 6,
        max_blob_count: 9,
        update_fraction: 5_007_716,
        min_blob_fee: 1,
        max_blobs_per_tx: 6,
        blob_base_cost: 8192,
    };
    assert_eq!(spec.blob_params_at_timestamp(99), None, "no blob fork before Ecotone");
    for (time, expected) in
        [(100, cancun), (199, cancun), (200, prague), (299, prague), (300, osaka)]
    {
        assert_eq!(
            spec.blob_params_at_timestamp(time),
            Some(expected),
            "literal runtime blob ladder at {time}"
        );
    }
    let explicit = BlobParams {
        target_blob_count: 2,
        max_blob_count: 4,
        update_fraction: 1234,
        min_blob_fee: 7,
        max_blobs_per_tx: 3,
        blob_base_cost: 99,
    };
    spec.inner.blob_params.scheduled = vec![(250, explicit)];
    assert_eq!(spec.blob_params_at_timestamp(249), Some(prague), "schedule not active early");
    assert_eq!(
        spec.blob_params_at_timestamp(250),
        Some(explicit),
        "explicit schedule active at boundary"
    );
    assert_eq!(
        spec.blob_params_at_timestamp(300),
        Some(explicit),
        "explicit schedule takes priority over Osaka"
    );
    spec.inner.blob_params.scheduled.clear();
    RuntimeUpgradeRegistry::clear_chain(config.chain_id);
    spec.set_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(0));
    spec.set_fork(BaseUpgrade::Ecotone, ForkCondition::Timestamp(0));
    RuntimeUpgradeRegistry::set_activation(
        config.chain_id,
        BaseUpgrade::Ecotone,
        base_common_genesis::UpgradeActivation::Never,
    );
    assert!(!spec.is_cancun_active_at_timestamp(100), "Never disables startup Cancun");
    assert!(
        !spec.runtime_overrides_preserve_activity_at(100),
        "Never differs from active startup schedule"
    );
    assert_eq!(
        spec.blob_params_at_timestamp(100),
        None,
        "Never removes blob params despite active startup fork"
    );
    spec.set_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(0));
    spec.set_fork(BaseUpgrade::Canyon, ForkCondition::Timestamp(0));
    RuntimeUpgradeRegistry::set_activation(
        config.chain_id,
        BaseUpgrade::Canyon,
        base_common_genesis::UpgradeActivation::Never,
    );
    let params = spec.base_fee_params_at_timestamp(100);
    assert_eq!(params.max_change_denominator, 50, "Never restores pre-Canyon denominator");
    assert_eq!(params.elasticity_multiplier, 6, "Never preserves mainnet elasticity");
    RuntimeUpgradeRegistry::clear_chain(config.chain_id);
}
