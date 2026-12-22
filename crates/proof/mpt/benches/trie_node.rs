//! Benchmarks for the [`TrieNode`].

use std::{collections::BTreeMap, hint::black_box};

use alloy_primitives::{B256, Bytes, keccak256};
use alloy_rlp::Decodable;
use alloy_trie::{HashBuilder, Nibbles, proof::ProofRetainer};
use base_proof_mpt::{NoopTrieProvider, TrieNode, TrieProvider};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IteratorRandom};

/// A [`TrieProvider`] holding the RLP preimage of every node of a trie, like the preimage oracle
/// during proof execution. Each fetch decodes the node.
#[derive(Debug)]
pub struct PreimageProvider(BTreeMap<B256, Bytes>);

impl TrieProvider for PreimageProvider {
    type Error = alloy_rlp::Error;

    fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
        TrieNode::decode(&mut self.0[&key].as_ref())
    }
}

/// Builds a trie of `count` random 64 byte values, returning its root, its keys, and a provider
/// holding the preimage of every node.
fn blinded_trie(rng: &mut StdRng, count: usize) -> (B256, Vec<Nibbles>, PreimageProvider) {
    let entries = (0..count)
        .map(|_| (keccak256(rng.random::<[u8; 32]>()), Bytes::from(rng.random::<[u8; 64]>())))
        .collect::<BTreeMap<_, _>>();
    let keys = entries.keys().map(Nibbles::unpack).collect::<Vec<_>>();

    let mut builder = HashBuilder::default().with_proof_retainer(ProofRetainer::new(keys.clone()));
    for (key, value) in &entries {
        builder.add_leaf(Nibbles::unpack(key), value);
    }
    let root = builder.root();
    let preimages = builder
        .take_proof_nodes()
        .into_inner()
        .into_values()
        .map(|node| (keccak256(&node), node))
        .collect();
    (root, keys, PreimageProvider(preimages))
}

fn trie(c: &mut Criterion) {
    let mut g = c.benchmark_group("execution");
    g.sample_size(10);

    // Use pseudo-randomness for reproducibility. Both the key set and the deleted /
    // retrieved subsets are drawn from this seeded generator so a base-vs-head
    // comparison exercises the identical workload on each side.
    let mut rng = StdRng::seed_from_u64(42);

    g.bench_function("Insertion - 4096 nodes", |b| {
        let keys = (0..2usize.pow(12))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();

        b.iter(|| {
            let mut trie = TrieNode::Empty;
            for key in &keys {
                trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
            }
        });
    });

    g.bench_function("Insertion - 65,536 nodes", |b| {
        let keys = (0..2usize.pow(16))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();

        b.iter(|| {
            let mut trie = TrieNode::Empty;
            for key in &keys {
                trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
            }
        });
    });

    g.bench_function("Delete 16 nodes - 4096 nodes", |b| {
        let keys = (0..2usize.pow(12))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let keys_to_delete = keys.iter().copied().choose_multiple(&mut rng, 16);

        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        // Clone the populated trie in the setup closure so the deep-clone cost is
        // excluded from the measured deletion work.
        b.iter_batched(
            || trie.clone(),
            |mut trie| {
                for key in &keys_to_delete {
                    trie.delete(key, &NoopTrieProvider).unwrap();
                }
            },
            BatchSize::LargeInput,
        );
    });

    g.bench_function("Delete 16 nodes - 65,536 nodes", |b| {
        let keys = (0..2usize.pow(16))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let keys_to_delete = keys.iter().copied().choose_multiple(&mut rng, 16);

        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        b.iter_batched(
            || trie.clone(),
            |mut trie| {
                for key in &keys_to_delete {
                    trie.delete(key, &NoopTrieProvider).unwrap();
                }
            },
            BatchSize::LargeInput,
        );
    });

    g.bench_function("Open 1024 nodes - 4096 nodes", |b| {
        let keys = (0..2usize.pow(12))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let keys_to_retrieve = keys.iter().copied().choose_multiple(&mut rng, 1024);

        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        b.iter(|| {
            for key in &keys_to_retrieve {
                black_box(trie.open(key, &NoopTrieProvider).unwrap());
            }
        });
    });

    g.bench_function("Open 1024 nodes - 65,536 nodes", |b| {
        let keys = (0..2usize.pow(16))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let keys_to_retrieve = keys.iter().copied().choose_multiple(&mut rng, 1024);

        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        b.iter(|| {
            for key in &keys_to_retrieve {
                black_box(trie.open(key, &NoopTrieProvider).unwrap());
            }
        });
    });

    g.bench_function("Compute root, fully open trie - 4096 nodes", |b| {
        let keys = (0..2usize.pow(12))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        // `blind` takes `&self` and returns the root hash, so no clone is needed;
        // black-box the result so the computation is not optimized away.
        b.iter(|| {
            black_box(trie.blind());
        });
    });

    g.bench_function("Compute root, fully open trie - 65,536 nodes", |b| {
        let keys = (0..2usize.pow(16))
            .map(|_| Nibbles::unpack(rng.random::<[u8; 32]>()))
            .collect::<Vec<_>>();
        let mut trie = TrieNode::Empty;
        for key in &keys {
            trie.insert(key, key.to_vec().into(), &NoopTrieProvider).unwrap();
        }

        b.iter(|| {
            black_box(trie.blind());
        });
    });

    // Proof execution reads accounts and storage slots through a blinded root, updates a few of
    // them, then seals the trie to get the new root.
    for count in [2usize.pow(12), 2usize.pow(16)] {
        let (root, keys, provider) = blinded_trie(&mut rng, count);
        let keys_to_read = keys.iter().copied().choose_multiple(&mut rng, 256);
        let keys_to_update = keys_to_read.iter().take(16).copied().collect::<Vec<_>>();
        let keys_to_read_only = keys.iter().copied().choose_multiple(&mut rng, 1024);

        g.bench_function(format!("Blinded trie, open 256, update 16, seal - {count} nodes"), |b| {
            b.iter(|| {
                let mut trie = TrieNode::new_blinded(root);
                for key in &keys_to_read {
                    black_box(trie.open(key, &provider).unwrap());
                }
                for key in &keys_to_update {
                    trie.insert(key, Bytes::from_static(&[0xAB; 64]), &provider).unwrap();
                }
                black_box(trie.blind());
            });
        });

        g.bench_function(format!("Blinded trie, open 1024, seal - {count} nodes"), |b| {
            b.iter(|| {
                let mut trie = TrieNode::new_blinded(root);
                for key in &keys_to_read_only {
                    black_box(trie.open(key, &provider).unwrap());
                }
                black_box(trie.blind());
            });
        });
    }
}

criterion_group! {
    name = trie_benches;
    config = Criterion::default();
    targets = trie
}
criterion_main!(trie_benches);
