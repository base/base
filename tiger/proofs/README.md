# `base-tiger-proofs`

The tiger client's proofs history (historical trie index): every version of the trie nodes and
hashed state over a retention window, so the node serves `eth_getProof` and
`debug_executionWitness` for past blocks without reverting the state from the change sets. It is
base-reth's proofs-history extension (`--proofs-history`, base/base `crates/execution/trie`) in
the same on-disk format: base-reth's RocksDB backend (`--proofs-history.db=rocksdb`, the backend
Base's "Archive + Proofs" snapshots ship), read and written byte for byte, so tiger opens a
base-reth `proofs/` directory as it is, and base-reth opens tiger's. base-reth's MDBX backend is
not supported.

- `src/store.rs`: the column families, key and value encodings, `BlockChangeSet` (bincode), and
  the writes: appending blocks, unwinding, pruning to the window, and initializing from a
  datadir's state.
- `src/proof.rs`: versioned cursors at one block over a RocksDB snapshot, and account and storage
  proofs over them with the node's trie walker (`base-tiger-trie`).

The node (`node/src/proofs.rs`) appends each persistence batch before the datadir commits it,
unwinds after the datadir unwinds, and on startup unwinds blocks the datadir does not hold, so
the history never holds a block the datadir does not, and never lacks one it does.

`compare.py` checks a tiger node against a base-reth node, both with `--proofs-history`:
byte-identical `eth_getProof` answers and matching `debug_executionWitness` sets at blocks spread
over the window both hold, with each node's latency.
