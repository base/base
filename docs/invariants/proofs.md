# Proofs Invariants

Security and soundness invariants for the Base proofs stack, covering stateless proving, chain configuration and upgrade schedules, proof binding and aggregation, enclave identity and registration, dispute game proposing and challenging, worker job ownership, and proof history.

## Authenticated inputs and stateless execution

1. **Hash-checked witness preimages.** Before execution starts, the TEE and ZK proof programs verify that every content-digest witness value hashes to its key.
2. **Authenticated blob commitments.** In the TEE and ZK proof programs, every blob reaching derivation must match the KZG commitment behind its requested L1 versioned hash.
3. **Bounded hash-linked history.** Numbered L1 and L2 history lookups never read above the committed L1 head or current L2 safe head. Transactions and receipts are authenticated through their header tries, and L2 state, storage, and code through their Merkle roots or content hashes.
4. **No silent defaults on missing ZK witness data.** Inside the ZK guest, requesting any missing non-local preimage aborts execution rather than substituting an empty value.
5. **Strict starting state and non-empty proven range.** Derivation starts from the L2 block hash committed by the agreed output root, never a separately supplied hash. A claim at or below that starting block is rejected.
6. **Exact claim verification.** A proof succeeds only if derivation reaches the exact claimed L2 block number and recomputes the exact claimed output root. Running out of L1 data earlier never produces a valid proof.
7. **Whole-interval execution checkpoints.** A proven range must cover a positive whole multiple of a non-zero checkpoint interval. Intermediate output roots are computed from execution at each interval boundary, ending at the claimed root.
8. **Narrow deposit-only fallback.** Where deposit-only recovery is active, only transaction-recovery, unsupported-transaction, block-gas-limit, or execution-validation failures permit a deposits-only retry. If that retry fails, proving aborts.

## Chain configuration and upgrade schedule

9. **Built-in chain rules outside devnet.** Unknown L2 chain IDs are rejected, and the witness configuration must match the requested chain ID. Outside devnet, L1 and static rollup rules come from compiled-in definitions; only contract-governed upgrade activation times are read from the witness.
10. **Pinned upgrade schedule commitment.** The block pinning the upgrade schedule cannot precede the claimed block. The schedule commitment hash-chains, in order, every contract-governed upgrade up to the last one active at the pinning block, and all later upgrades are cleared before execution.
11. **Fail-closed unsupported upgrades and missing authorities.** Proving rejects any claim where an explicitly excluded upgrade or an upgrade unsupported by the current build is active. Any upgrade retained in the pinned schedule that requires a precompile activation admin fails closed if none is compiled in for the chain.

## Proof statement binding and aggregation

12. **Complete proof statement binding.** Every TEE proof signature and ZK aggregate binds the proposer or prover address, L1 head hash, starting and ending L2 block numbers and output roots, ordered intermediate roots, chain configuration hash, enclave image hash or range verification key, and schedule commitment.
13. **Contiguous single-key ZK aggregation.** A ZK aggregate contains at least one range proof verified under one committed range verification key. Adjacent ranges meet at the exact same L2 block number and output root, sharing one configuration hash, schedule commitment, and checkpoint interval.
14. **Single-chain L1 heads across aggregated ranges.** Every range proof's L1 head in a ZK aggregate must lie on a single parent-linked L1 header chain ending at the aggregate's committed L1 head.
15. **Non-mock on-chain ZK proof encoding.** For ZK disputes, submission encoding accepts only an unwrapped, non-empty supported ZK proof receipt, rejecting mock proofs and enclave-wrapped receipts.

## Enclave identity, attestation, and signer lifecycle

16. **Hardware-rooted enclave key confinement.** In enclave mode, the enclave requires its hardware security module and generates its signing private key internally without import or export. Proofs bind the hardware-measured image hash, and attestations carry the corresponding signing public key.
17. **Strict attestation and certificate chain verification.** Signer registration requires a leaf-signed, non-debug attestation rooted in the pinned AWS Nitro certificate. The chain must satisfy issuer linkage, CA and leaf roles, path-length limits, no duplicate self-issued roots, and certificate validity at the attested second.
18. **Bound, fresh signer registration.** The registrar derives the signer address from the attested public key and binds the attestation nonce to that signer and target registry. The attested second must be neither stale nor in the future.
19. **Fail-closed revocation and authenticated deregistration.** Any on-chain certificate revocation, confirmed enabled revocation-list hit, or failed enabled revocation-list check blocks registration. On confirmed revocation, the registrar authenticates the full attestation against the pinned root before revoking a certificate or deregistering the signer.
20. **Live-signer proof routing.** When on-chain registration gating is enabled, proof routing dispatches only to enclaves whose signer is currently valid on-chain.
21. **Safe orphan signer cleanup.** Orphan signer cleanup runs only after a complete discovery cycle with zero unresolved instances. It never removes signers identified as active, in grace period, or pending registration.

## Dispute game proposing, challenging, and proof history

22. **Finalized proposal targets.** New proof requests target finalized L2 blocks using a finalized L1 head that matches the L1 RPC header and is at or above the finalized L2 origin.
23. **Uncached proposal root and game matching.** Before submitting a proposal, the proposer verifies the on-chain game interval and re-checks the final root and every intermediate root uncached against its own node. Attaching to an existing game also requires the game and proof to share the same L1 head.
24. **Self-verified challenger evidence.** For each checkpoint examined, the challenger derives the expected output root from a hash-verified L2 header and a state-proven message-passer account proof. Failure to obtain or verify that evidence defers validation rather than raising a dispute or marking the game valid.
25. **Targeted, verified dispute actions.** A proposal dispute targets the first checkpoint whose root disagrees with the challenger's recomputation, and a TEE counter-proof is accepted only if its output root matches that recomputed root. A ZK challenge is nullified only when the challenger reproduces the original checkpoint root, and every dispute submission re-checks that the game is still in progress and the action still applies.
26. **Finalized-only validation caching.** A game is cached as valid only once its end block is finalized on L2, and that cache never skips fraudulent-ZK-challenge checks.
27. **Strictly advancing eligible anchor.** The challenger requests an anchor update only for a strictly higher, defender-won, finalized, respected, non-blacklisted, non-retired game while the registry is unpaused.
28. **Single-owner proof jobs.** A proof job is leased to at most one worker at a time, and lease renewals and first completions require the active worker identity and an unexpired lease. Submitted results must match the requested proof type, and a completed job's result cannot be overwritten.
29. **Fork-consistent proof history and preserved reverts.** Persistent proof history requires matching fork points on chain replacements and discards cached execution data for reverted blocks. Overlapping reverts or later forward sync requests never erase the earliest pending revert height.
