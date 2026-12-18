# EIP-8141 frame transactions on the local HA devnet

This Python 3.9+ harness checks Ethereum Hegota devnet-0 transaction hashes
and signs type `0x06` RLP envelopes with Foundry `cast` (tested with 1.5.1).
It needs no Python packages. From the repository root:

```sh
# Offline: check all five fixtures, then generate and sign test cases.
python3 etc/scripts/devnet/frames/frames.py --fuzz 10 --seed 8141

# On a fresh stack, run the second command before block 200 to test both sides.
L2_BASE_ZENITH_BLOCK=200 just devnet up zenith
python3 etc/scripts/devnet/frames/frames.py --send --activation-block 200 --fuzz 10 --seed 8141

# Alternatively, on a disposable HA devnet already past Zenith:
python3 etc/scripts/devnet/frames/frames.py --send --fuzz 10 --seed 8141
```

`--send` uses only the builder at `127.0.0.1:7545`, chain ID `84538453`.
Reserve the funded public Anvil account 5 for this run. It pays fees for
zero-value calls to account 6; both should be ordinary accounts without code.
The script starts at the pending nonce, checks rejection of reserved nonce
keys, reserved flags, an unterminated atomic batch and an incorrect proof,
then checks a single call and a three-call atomic batch. Each extra fuzz round
pairs one invalid mutation with a valid batch varying call count and calldata
around RLP length boundaries. Replay with the same seed, Python version and
starting nonce. Rejections check RPC error codes, not exact client messages;
inspect printed messages to rule out unrelated pool errors. For an explicit
stale-head rejection of a valid case, the script retries the identical bytes
at most twice after checking the hash is absent and the nonce is unchanged.

For each accepted transaction the script checks the RPC hash against the
signature and witness commitment, waits up to 60 seconds for a receipt,
checks sender, payer, type and all statuses, then checks the hash at the
reported block index. This verifies inclusion, not finality. After a timeout
look up the printed hash before resubmitting.

## Check canonical batcher delivery

After Zenith activates on `just devnet up zenith`, run the following against
`base-builder` (7545) and the canonical `base-client` validator (8545):

```sh
python3 -B etc/scripts/devnet/frames/frames.py --send --safe-port 8545
```

`--safe-port` waits up to six minutes per accepted transaction for the validator's
safe head to reach its block, then compares the block hash and transaction at the
reported index. This checks L1-backed derivation, not L1 finality. Omit the flag
on L1-free snapshots. The same option works with `sphincs.py` below.

## leanSPHINCS account authentication

On a disposable local Zenith builder (chain 84538453), run from the repository root:

```sh
cargo build --locked -p base-common-evm2 --example lean_sphincs_frame
python3 -B etc/scripts/devnet/frames/sphincs.py --port 7545
```

The public Anvil account 5 deploys the test account with 1 test ETH. All keys
are public fixtures; never fund them on a public network. Pass `--account 0x...`
to reuse a deployment on the same chain. The script checks its runtime bytecode.

The type `0x06` transaction uses a PROOF frame targeting `0x81a3`, with a
36-byte public key and a 5,646-byte leanSPHINCS signature over the signing hash
padded with four zero bytes. The account's VERIFY frame requires `HASCLAIM`
for this verifier, the pinned public key hash and `TXPARAM(8)` before approving
execution and payment. The SEND frame makes a zero-value call to account 6.
The script checks rejection of a corrupted signature and a different signing
key, then checks the valid receipt, sender, payer and block inclusion. This
uses the native signature verifier, not an aggregate proof or DA compression.

## Ethereum acceptance fixtures

Run all 79 EIP-8141 `transaction_tests` from the public [Hegotá devnet v0.1.0 release](https://github.com/ethereum/execution-specs/releases/tag/tests-hegota-devnet%40v0.1.0):

```sh
etc/scripts/devnet/frames/acceptance.sh
```

The first run downloads the 1.86 GB release to `${XDG_CACHE_HOME:-$HOME/.cache}/base/`.
Set `EEST_ARCHIVE` to an existing archive to avoid downloading it. The script checks
the release SHA-256 before extracting just the frame tests. It requires Bash, curl,
shasum, tar and the workspace Rust toolchain. No devnet or funded account is needed.

These cases check canonical Base decoding and the pool's structural validation,
including proof ordering, expiry, batching and gas caps. For valid cases the runner
checks sender, transaction hash, intrinsic gas and byte-for-byte re-encoding.
Of 23 structurally valid cases, 20 must convert to pooled transactions and the
three blob-bearing hash vectors must not, because Base doesn't support blobs.
For the 56 invalid cases the runner checks rejection, not the exact exception class.
This does not execute contracts or verify proofs. Use `frames.py --send` above for
live pool admission and block inclusion.

## References

- `crates/common/consensus/tests/fixtures/eip8141.json` is unchanged from [ethereum/execution-specs,
  devnets/hegota/0](https://github.com/ethereum/execution-specs/blob/f3ca78c8393dc172aa26a4bce905dd209c48f240/tests/bogota/eip8141_frame_transactions/transaction_hash_vectors.json).
  These hash-only fixtures are never submitted.
- Signed cases follow Reth's `crates/ethereum/node/tests/e2e/frame_transactions.rs`,
  [Alloy's signing and transaction hashes](https://github.com/Rimeeeeee/alloy/blob/d5c05b5ad6db86a38604eff0a8d9728b2ef75411/crates/consensus/src/transaction/eip8141.rs)
  and [the pinned verifier and flag constants](https://github.com/Rimeeeeee/eips/blob/dc2aebc693a67edd80999ce21ef22b5667625330/crates/eip8141/src/constants.rs).
  The proof commits to `[claim, proof_length]` when signing, but carries
  `claim || parity || r || s` on the wire. The transaction ID is not the
  Keccak hash of the raw envelope.
