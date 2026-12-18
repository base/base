# PQ proof-frame aggregation (PQA1)

This experimental specification tests replacing leanSPHINCS signatures in EIP-8141 PROOF frames with a single leanVM proof for data availability. It is an offline experiment, not a new transaction type or an activated Base batch format. ECDSA, deposits and other transactions stay on their existing paths.

## What is proved

For every compact record, a valid leanSPHINCS signature exists under the supplied public key for that transaction's signing hash. The receiver reconstructs the expected claims from the records alone. No claim list from the prover is trusted. This **does not prove** account approval, execution, the original witness digest, transaction order, or a signed transaction trie root.

PQA1 pins leanVM `c61a17c4349fc810cb3715cf6d7ae71a871da365`, aggregation protocol 6, the unified guest, and the native aggregate verifier. The reference prover uses `StableProver`, `OutputClaims::All`, log inverse rate 1, no children, no XMSS and no LeanDA matrix. A different verifier or signature encoding requires a new version.

## Eligibility and encoding

1. Start with a valid, non-blob type `0x06` transaction for the configured chain. Require exactly one PROOF, first, with explicit target `0x00000000000000000000000000000000000081a3`. Only the implicit transaction message is supported. Keep explicit messages, mixed proofs and other verifiers in ordinary batches. Never aggregate arbitrary calldata.
2. The original proof data is `keccak256(pk)[32] || zero[32] || pk[36] || signature[5646]`. Check the key hash and verify the signature on the 36-byte message `tx.signature_hash()[32] || zero[4]`. Use the transaction's EIP-8141 signing hash, **not** its transaction ID. It signs the 64-byte claim and proof length 5,682, not the proof bytes.
3. Remove just the 5,646 signature bytes. Re-encode the record with the type byte and canonical transaction RLP, updating enclosing lengths. The first frame's data is now exactly 100 bytes. It is **not** a normal signed transaction and must not be submitted to an existing transaction pool or engine.
4. Keep records in execution order. The uncompressed experimental container uses unsigned big-endian integers, no padding, and exactly the following fields:

```text
ASCII "PQA1" | count:u16 | (length:u32 | compact_record[length]) * count
             | proof_length:u32 | AggregateProof.to_bytes()[proof_length]
```

Use 1–256 records and at most 524,288 proof bytes. Reject truncation, trailing data, malformed lengths, unsupported versions, and invalid records. Enforce enclosing channel, decompression, transaction and block limits before allocation in any network implementation. This tool only reads a pinned local fixture.

## Receiver

Decode each record exactly and enforce eligibility. Temporarily restore the omitted length for structural validation and signing-hash calculation. Zero fill is a hashing convenience **only**: never execute these bytes, hash them as an original transaction or charge fees on them. Recompute each `(LeanSphincsPublicKey, message)` pair. Sort using the pinned leanVM claim ordering and reject duplicates rather than silently merging them. Require `AggregateProof::from_bytes(proof).verify(expected)` with exactly those claims, empty XMSS and no DA root. Any failure rejects the entire compact group. Do not retry with an unverified claim or use local peer availability to decide validity.

The proof is a set proof. Permuting the records still verifies. The outer batch must therefore fix block boundaries and ordered transaction positions independently. Only after successful verification may the execution path credit the corresponding `HASCLAIM(0x81a3, keccak256(pk), signing_hash)` at its original position. Run VERIFY, approval, payment, nonce, gas, and SEND rules normally. Never treat a proved signature as blanket account authorization.

## L1-only devnet

The [live design](../../../FRAMES_DESIGN.md) differs from the offline PQA1
benchmark. On local chain 84538453 after Zenith the default `base` build
uses `0x7c || block_count[1] || RLP(SingleBatch) × block_count || pk[36] × N || proof`. Transactions are
signed with empty witnesses for detached frames before sequencing. `N` counts
detached frames in block, transaction and frame order, not transactions. Use
`aggregate.py --mixed` to exercise two detached frames separated by an inline
ECDSA proof in the second transaction. No individual detached
signatures are published on L1. The batcher retrieves sidecars from the execution
RPC by block hash, not a shared directory. To also check gossip, include `base-rpc`
in the overlay startup command and set `PQ_PEER_PORT=8645` when running
`aggregate.py`. Add `--backfill` to test explicit admin import **after** safe
replay, including rejection of corrupted, incomplete and reversed sidecars. Never use this experimental format on public networks.

Run from the repo root with a fresh, empty `.devnet`, Podman-backed Docker
Compose with `!override` support and the public test accounts only:

```sh
cargo test --locked -p base-protocol -p base-batcher-encoder
cargo build --locked -p base-common-evm2 --example lean_sphincs_frame
just devnet build-image setup-devnet
just devnet build-image base dev
pq_compose() {
  docker compose --env-file etc/docker/devnet-env -f etc/docker/docker-compose.yml \
    -f etc/docker/docker-compose.pq-l1-only.yml "$@"
}
L2_BASE_EVEREST_BLOCK=100 L2_BASE_ZENITH_BLOCK=100 BASE_NODE_VERIFIER_L1_CONFS=1 \
  pq_compose up -d --no-build base-batcher base-client l1-el l1-cl l1-vc
# After the sequencer passes block 100:
python3 -B etc/scripts/devnet/frames/aggregate.py --save .devnet/pq.json
pq_compose stop base-builder base-batcher base-client
# Start with an unused directory instead of deleting the original DB.
cat > .devnet/replay.yml <<'YAML'
services:
  base-client:
    volumes:
      - ${DEVNET_ROOT:-../../.devnet}/l2/replay:/data
YAML
L2_BASE_EVEREST_BLOCK=100 L2_BASE_ZENITH_BLOCK=100 BASE_NODE_VERIFIER_L1_CONFS=1 \
  pq_compose -f .devnet/replay.yml up -d --no-deps --no-build base-client
# Once the validator RPC is ready:
python3 -B etc/scripts/devnet/frames/aggregate.py --replay .devnet/pq.json
```

The overlay separates the validator from the L2 bootnodes and sequencer.
It sets `BASE_DEVNET_L1_ONLY=1` on the validator only. With the devnet feature
and local chain ID, this asks the EL to validate its own head at bootstrap
instead of waiting for an unsafe payload from gossip. It does not mark a
head safe by fiat; the existing initial reset and L1 pipeline still run.
The check submits two pre-signed accounts together, checks both transaction receipts on the validator against the sequencer block,
and requires matching
batcher and verifier log entries. If the transactions straddle a block
boundary, the check fails rather than counting two separate proofs.

## Local range proving

**Status:** Native capture is supported. SP1 currently stops in the leanVM compiler; see the [plan](../../../FRAMES_DESIGN.md#sp1-plan).

Use the local Zenith/Everest co-activation schedule. This guest commits to a
separate devnet schedule ID; its key is not the deployed production key.
Set `BLOCK` to the L2 height printed by `--replay`, and `HEAD` to an L1
block hash after the batch was published. The witness host uses only L1 and
the replayed validator. The final command uses files only; omit the output
proof path to execute the guest without proving.

```sh
cargo run --locked -p base-proof-zk-witness --features base-proof/devnet-pq \
  --example compact -- .devnet "$BLOCK" "$HEAD"
# In a fresh process, with all nodes stopped, omit HEAD to replay the file natively.
cargo run --locked -p base-proof-zk-witness --features base-proof/devnet-pq \
  --example compact -- .devnet "$BLOCK"
# SP1 integration target (not yet passing):
just succinct build-pq-range-elf
cargo run --locked --release -p base-proof-zk-backend --example compact_range -- \
  crates/proof/zk/programs/succinct/elf/range-pq-elf \
  ".devnet/range/$BLOCK.rkyv" ".devnet/range/$BLOCK.proof"
```

## Reproduce the offline PQA1 benchmark

```sh
RUSTFLAGS='-C target-cpu=native' cargo run --locked --release -p base-frame-aggregation -- 1 8 32 48 64 128 256
```

The first transaction is the original [Zenith block 946 fixture](../../../crates/batcher/encoder/tests/encoder/fixtures/zenith-block.json), ID `0xa1dd34af61d725f5f379f68b98aad8544efce482fa48476c61b00825c1b90b3c`. The remaining records are generated with consecutive nonces and signed using the same public devnet test seed. They are not mined transactions. The program checks the original ID and every native signature, proves, serializes, decodes and verifies the aggregate, then checks negative cases and the set-order property. A failed assertion exits nonzero.

Timings use four prover threads and one sample per argument. The first proof includes cold setup. Proving excludes transaction generation, signing, prechecking and serialization. Verification includes container parsing, claim reconstruction and native proof verification. `raw_br` measures Brotli-9 over concatenated full transaction envelopes; `packed_br` measures Brotli-9 over the complete PQA1 container including the proof. Positive `saved_br` means fewer compressed bytes. Neither includes outer block metadata, channel framing, streaming flushes or blob padding. These are not mainnet fee estimates.

## Local measurements

Four-thread stable prover, release build with native CPU features. These are individual warm samples from `49 50 51 52 56 64 128 256` (49 was cold). Sizes in bytes include the aggregate in the compact column. The proof column alone is uncompressed.

| Claims | Prove ms | Verify ms | Proof | Full Brotli | Compact Brotli | Saved |
|---:|---:|---:|---:|---:|---:|---:|
| 50 | 505.157 | 5.932 | 275984 | 272767 | 274229 | -1462 |
| 51 | 508.623 | 6.067 | 275728 | 277437 | 273889 | 3548 |
| 64 | 588.240 | 6.131 | 277664 | 347705 | 275709 | 71996 |
| 128 | 1178.075 | 6.525 | 293680 | 690641 | 292818 | 397823 |
| 256 | 2431.195 | 6.430 | 305584 | 1364619 | 305151 | 1059468 |

The observed crossover between 50 and 51 is not a protocol threshold. Proof sizes can jump with trace shape. Repeated keys and calls favor compression, and a byte saving need not remove a blob. A reasonable next trial is 128 claims per group, comparing actual packed channels with and without aggregation under a deadline.

Both sweeps checked that wrong chain, missing records, changed nonce, mismatching key hash, truncated container and a bit flip in the serialized proof fail verification. Multi-record groups also rejected a duplicated record and accepted a permutation as expected for a set proof. The prototype does not submit these groups on-chain.
