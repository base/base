//! The conversion of a full block reth executed: 1,000 transfers from as many senders, whose
//! bundle changes each sender, a contract slot per transaction and the fee vaults, and lists
//! accounts the block loaded without changing.

use std::hint::black_box;

use alloy_primitives::{Address, B256, U256};
use base_execution_chainspec::BaseChainSpec;
use base_mempool_reth::{
    RethBlock,
    test_utils::{BundleEntry, TestBlocks},
};
use criterion::{Criterion, criterion_group, criterion_main};

const TXS: u64 = 1_000;
const LOADED: u64 = 500;
const CONTRACT: Address = Address::repeat_byte(0xc0);

fn address(index: u64) -> Address {
    Address::left_padding_from(&(index + 1).to_be_bytes())
}

fn bench_convert(c: &mut Criterion) {
    let deposit = TestBlocks::l1_info_tx(TestBlocks::l1_info(1).encode_calldata());
    let txs = core::iter::once((Address::ZERO, deposit))
        .chain((0..TXS).map(|i| (address(i), TestBlocks::transfer(0))))
        .collect();
    let block = TestBlocks::block(5, B256::repeat_byte(4), 1_000, txs);

    let entry = |address, before: (u64, u64), after: (u64, u64)| BundleEntry {
        address,
        before: Some(TestBlocks::info(before.0, before.1)),
        after: Some(TestBlocks::info(after.0, after.1)),
        slots: Vec::new(),
    };
    let senders = (0..TXS).map(|i| entry(address(i), (10_000, 0), (9_000, 1)));
    let loaded = (0..LOADED).map(|i| entry(address(TXS + i), (1, 1), (1, 1)));
    let vaults = (0..3).map(|i| entry(Address::repeat_byte(0xf0 + i), (0, 0), (TXS, 0)));
    let contract = BundleEntry {
        slots: (0..TXS).map(|i| (U256::from(i), U256::ZERO, U256::from(i + 1))).collect(),
        ..entry(CONTRACT, (0, 1), (0, 1))
    };
    let bundle =
        TestBlocks::bundle(senders.chain(loaded).chain(vaults).chain(core::iter::once(contract)));
    let spec = BaseChainSpec::devnet();

    c.bench_function("convert/1000_txs", |b| {
        b.iter(|| black_box(RethBlock::convert(&block, &bundle, &spec).unwrap()));
    });
}

criterion_group!(benches, bench_convert);
criterion_main!(benches);
