# Frame signature aggregation and L1-only derivation

On the local Zenith devnet (chain `84538453`, default `base` feature `devnet-pq`), the batcher replaces detached leanSPHINCS signatures with one leanVM proof per PQ-bearing channel. ECDSA, legacy inline witnesses and L1 deposits keep their existing paths. This is an experimental consensus change, not a public network format.

**Requirement:** Given prior state and published L1 data, a fresh node must be able to derive, execute, prove and continue processing forced deposits. No L2 peers, external signature archive or live sequencer may be required after publication.

## Sign the compact transaction

```text
canonical type 0x06, detached PROOF target 0x81a3
PROOF data    = keccak256(pk)[32] || zero[32]
claim         = (pk[36], tx.signature_hash()[32] || zero[4])
record        = pk[36] || signature[5646]
RPC (N = 1)   = "PQS1" || record || canonical transaction
RPC (N ≥ 2)   = "PQS2" || u16be(N) || record × N || canonical transaction
```

Scan the leading PROOF frames in order. Each detached leanSPHINCS frame contributes one record. Inline proofs consume none. For example, `[PQ(A), ECDSA, PQ(B), VERIFY, SEND]` has two records, A then B. Both keys sign the same `tx.signature_hash()`; the ECDSA witness stays inline and execution checks it separately. Duplicate detached keys within a transaction are invalid.

The zero word selects the implicit transaction signing hash. The wallet signs with **zero witness length**. This changes the signing hash and transaction ID relative to an inline signature; the batcher cannot strip an already sequenced witness. [Ingress](crates/consensus/protocol/src/sidecars.rs) verifies every detached signature and persists the concatenated records as one bundle under the canonical transaction ID in the execution node’s `pq-sidecars.redb`. Only the canonical bytes enter the pool, block, transaction trie, fee calculation and RPC history.

## Sidecars before publication

- **CL gossip.** Local Zenith V4 sends `snappy(PQB1 || u32be(inner_length) || signed V4 envelope || records)` in one message. Each detached frame contributes one original key and signature in body order. The sender never waits for leanVM or substitutes an aggregate. Without all records it cannot gossip the compact block. Peers check the signed block and every record before marking it seen. Ordinary blocks have no attachment.
- **EL sync.** Canonical bodies contain the compact claims and inline witnesses, not the detached records. A body alone does not authorize PQ execution. A node that derived a block from L1 can execute it without signatures, but needs the originals to gossip it as unsafe.
- **Retrieval.** `eth_getPqSidecarsByBlockHash(hash)` resolves membership from the local execution body. It returns ordered `[txHash, bundle]` pairs, `[]` for a known block without compact transactions, or `null` for an unknown block or incomplete set. The batcher fetches only affected block hashes from the leader, up to 32 concurrent requests per channel, and independently verifies each record. There is no shared volume.
- **Optional backfill.** A node missing a set can take a peer’s RPC result and call `admin_importPqSidecars(hash, pairs)` locally. Import checks the exact IDs, positions, lengths and signatures against a known block. It changes no canonical bytes. Safe replay never calls either method. Historical recovery is explicit RPC, not automatic peer discovery.
- **Lifetime.** Each unified node retains records through finality plus 256 L2 blocks. The pruner removes IDs from finalized canonical bodies, not by wall clock. Rejected, orphan-only and late backfilled records still need garbage collection. The local database is process-scoped; separate CL/EL processes are not supported.

## Publish and derive

```text
channel entry = RLP byte string(0x7c || block_count[1] || RLP(SingleBatch) × block_count || pk[36] × N || leanVM proof)
```

1. The [batcher](crates/batcher/encoder/src/channel.rs) scans the ordered body excluding deposits. Compact transactions must be non-blob. The target and cap count detached frames, not transactions. Ordinary blocks stream normally until the first compact transaction. From that block on, the channel buffers whole blocks, including intervening empty or ordinary blocks. It closes at 2,048 claims (soft target), 255 buffered blocks, the existing size limits, an explicit flush or the L1 deadline. A block that would exceed the 4,096-claim group cap starts a new channel. A background worker loads and validates detached signatures in parallel, collects them in block, transaction and frame order, then proves the sorted set of 1–4,096 unique claims with leanVM protocol 6. Each transaction is limited to 256 detached claims. The experimental prover uses log inverse rate 3 through 256 claims, 2 through 1,024, and 1 above that. Missing witnesses or proving errors stop publication; no unproved fallback. Ordinary blocks need no proof.
2. [Derivation](crates/consensus/protocol/src/pq.rs) requires the group to be the final entry, decodes the indicated number of self-delimiting batches, counts detached PROOF frames, consumes one key per detached frame in the same order, and treats the rest as the proof (≤512 KiB). It checks each key hash and reconstructs the sorted claims. A bad proof invalidates the full group before any of its blocks can be returned. After verification the reader queues the original singles in order for normal per-block validation. Earlier single-block `0x7b` entries remain readable. Ordinary batches cannot carry compact transactions, even on a warm node.
3. [Authorization](crates/common/consensus/src/pq.rs) binds successful verification to exact compact transaction IDs in process memory. The proof establishes signature validity, **not** ordering or account approval. The ordered body fixes positions. [Execution](crates/common/evm2/src/handler.rs) checks authorization before exposing the native claim; account VERIFY, payment, nonce and SEND still run. L1 deposits are derived separately and need no aggregate.

## Validation and limits

In the mixed test, block 587 contained two transactions with three detached claims and one inline ECDSA proof. A 34-block channel carried a 217,176-byte proof. A fresh peerless validator reproduced the block without signatures after the other L2 services stopped.

The connected peer imported block 529 as unsafe and served both sidecars before the aggregate was posted. The isolated validator reached safe head 616 with no sidecars. Corrupt, reversed and incomplete imports failed; valid backfill preserved the block. A second run from an empty database with all other L2 services stopped reproduced `0x91e083b05bf0632281637cfc128a915603d9e6ae992968f23c4a07fc850d53c1` from L1 alone, including the transaction and receipt roots, state root, raw transactions and receipts.

Use the [isolated replay setup](etc/tools/frame-aggregation/README.md#l1-only-devnet) and [two-account test](etc/scripts/devnet/frames/aggregate.py). Stop the sequencer and batcher after publication, replay into a new peerless database, compare raw transactions, block hash, roots, receipts and fees, then test a portal deposit. Separately capture the range witness and generate and verify an SP1 proof; native replay alone does not demonstrate ZK proving.

- Before grouping, one two-transaction run omitted 11,292 signature bytes but added 72 key bytes and a 206,896-byte proof before compression. Signature omission is **not** a net DA saving at this size.
- The unified CL/EL shares verified IDs. Two channels can prepare proofs concurrently and finalize in order. The process serializes leanVM aggregation because the prover shares a thread pool. Explicit flush allows up to 180 seconds per job. A reset discards the result but cannot cancel an already running prover. This is not production admission or resource control.
- Forced inclusion here means the existing L1 portal deposit, not direct forced submission of a detached type `0x06` transaction.

## Historical cross-block devnet measurements

See [performance results](FRAMES_PERFORMANCE.md) for the larger aggregates and 21-blob builder cap.

[Load sweep](etc/scripts/devnet/frames/README.md#compact-pq-load-sweep): 60 seconds per rate, release batcher, debug nodes, eight pending blob transactions, nine blobs per L1 block. The peerless validator matched all 4,200 sequencer receipts. Drain is time after sending stopped until the last loaded block was observed safe, not a sustained throughput guarantee.

| PQ TPS | Transactions | Channel proofs | Proof bytes | Drain |
|---:|---:|---:|---:|---:|
| 10 | 600 | 5 | 1,464,976 | 52.19 s |
| 20 | 1,200 | 10 | 2,888,400 | 72.43 s |
| 40 | 2,400 | 19 | 5,594,744 | 57.73 s |

At 40 TPS, proofs plus 86,400 key bytes replaced 13,550,400 signature bytes (58.1% less before compression). This compares authentication data only, not total blob cost. Offline native replay also validated block 410 inside a 50-block, 100-claim group in a separate run.

Measurements predate the sidecar transport. A 12-account 80 TPS run stopped at `eth_sendRawTransaction` with `EIP-8141 public mempool policy: validation prefix execution failed`. That is an admission failure, not a measured leanVM throughput limit. With 24 accounts all 4,800 receipts eventually matched, but 555 missed the 120-second safety deadline.

## SP1 plan

The proof host captured block 558 from the peerless validator. With every node stopped, a fresh native process verified the archived preimages, blobs and two-claim leanVM aggregate and reproduced the same output root. The RISC-V range ELF builds, but **SP1 proving is not working yet**. The pinned leanVM `unified_guest()` compiles its program at verification time. SP1 v6.10.0 reports an empty value for `DBG_PLACEHOLDERS`, so the compiler attempts an unsupported file write. A dry run that panics is not a proof.

1. Add an upstream verifier-only API to prepare the fixed program on the build host. Embed the prepared bytecode and its Fiat–Shamir IV in the guest, not in untrusted witness inputs. Compare against the pinned native compiler. Keep the statement, execution proof and deferred bytecode checks inside SP1.
2. Run the [archived witness](etc/tools/frame-aggregation/README.md#local-range-proving) offline. Require success, compare public outputs with native replay, reject mutated keys/proofs, and measure cycles and peak memory. If verification is too expensive, evaluate a separate recursively verified proof bound to the same ordered batch and claims.
3. Generate and verify a range proof before integrating its key and devnet schedule ID into proof aggregation. Zenith must co-activate with Everest in this guest. Production keys and the contract-backed schedule stay unchanged.
