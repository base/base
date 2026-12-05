# Proofs Invariants

Security and soundness invariants for the Base proofs stack, covering stateless proving, chain configuration and upgrade schedules, proof binding and aggregation, enclave identity and registration, dispute game proposing and challenging, and proof history.

## Authenticated inputs and stateless execution

1. **Typed preimage verification.** Before execution starts, the TEE and ZK proof programs recompute the typed preimage key for every Keccak- or SHA-addressed witness value and reject any mismatch.
2. **Authenticated blob commitments.** In the TEE and ZK proof programs, every blob reaching derivation must match the KZG commitment behind its requested L1 versioned hash.
3. **Bounded history lookups.** Numbered L1 and L2 history lookups never read above the committed L1 head or the current L2 safe head.
4. **Hash-linked history data.** Transactions and receipts are authenticated through their header trie roots, and L2 account state, storage, and code are authenticated through their Merkle roots or content hashes.
5. **No silent defaults on missing ZK witness data.** Inside the ZK guest, requesting any missing non-local preimage aborts execution rather than substituting an empty value.
6. **Agreed starting state.** Derivation starts from the L2 block hash committed by the agreed output root, never a separately supplied starting block hash.
7. **Exact claim verification.** A proof succeeds only if derivation reaches the exact claimed L2 block number and recomputes the exact claimed output root. Running out of L1 data earlier never produces a valid proof.
8. **Output root commitment.** An L2 output root commits to the executed block's state root, the L2-to-L1 message passer's storage root, and the block hash in the protocol's versioned encoding.
9. **Positive whole-interval checkpoints.** A proven range must span a positive whole multiple of a non-zero checkpoint interval. Intermediate output roots are computed from execution at each boundary, ending at the claimed root.
10. **Narrow deposit-only fallback.** Where deposit-only recovery is active, only per-transaction invalidity (transaction recovery, unsupported type, block gas limit, or execution validation) permits a deposits-only retry. On an eligible failure, derivation flushes the failed channel and retries the payload from the same safe head with only its deposits; if that retry fails, proving aborts.

## Chain configuration and upgrade schedule

11. **Known chain identity.** Unknown L2 chain IDs are rejected, and the witness configuration must match the requested chain ID.
12. **Compiled-in chain rules outside devnet.** Outside devnet, L1 and static rollup rules come from compiled-in definitions. Only contract-governed upgrade activation times within that configuration are read from the witness.
13. **Pinned upgrade schedule commitment.** The block pinning the upgrade schedule cannot precede the claimed block. The schedule commitment binds, in registration order, every contract-governed upgrade up to the last one active at the pinning block, and all later upgrades are cleared before execution.
14. **Unsupported upgrades rejected at claim.** Proving rejects any claim where an explicitly excluded upgrade or an upgrade unsupported by the current build is active by the claimed block.
15. **Missing activation admin fails closed.** Any upgrade retained in the pinned schedule that requires a precompile activation admin fails closed if the chain has none compiled in.

## Proof statement binding and aggregation

16. **Complete proof statement binding.** Every TEE proof signature and ZK aggregate binds the proposer or prover address, L1 head hash, starting and ending L2 block numbers and output roots, ordered intermediate roots, protocol chain-configuration commitment, enclave image hash or range verification key, and schedule commitment.
17. **Single-key ZK aggregation.** A ZK aggregate verifies at least one range proof and checks every constituent range under one committed range verification key.
18. **Contiguous aggregated ranges.** Adjacent ranges in a ZK aggregate meet at the exact same L2 block number and output root. All ranges share the same configuration commitment, schedule commitment, and checkpoint interval.
19. **Single-chain L1 heads across aggregated ranges.** Every range proof's L1 head in a ZK aggregate must lie on a single parent-linked L1 header chain ending at the aggregate's committed L1 head.
20. **Supported on-chain ZK dispute encoding.** For ZK disputes, submission encoding accepts only an unwrapped PLONK receipt with a non-empty, decodable proof payload, rejecting mock proofs and enclave-wrapped receipts.

## Enclave identity, attestation, and signer registration

21. **Hardware-rooted enclave key confinement.** In hardware enclave mode, the enclave requires its hardware security module and generates its signing private key internally without import or export.
22. **Bound enclave image and public key.** Enclave attestations carry the proof-signing public key, and signed proof statements bind the hash of the hardware-measured enclave image.
23. **Verified attestation certificate chain.** Signer registration requires a non-debug attestation signed by the leaf of a certificate chain rooted in the pinned AWS Nitro certificate. At the attested second, the chain must satisfy issuer linkage, CA and leaf roles, path-length limits, and certificate validity, with only the trust anchor self-issued.
24. **Bound, fresh signer registration.** The registrar derives the signer address from the attested public key and binds the attestation nonce to that signer and target registry. Attestations dated in the future or past the maximum age at whole-second precision cannot register a signer.
25. **Fail-closed revocation checks.** Registration stops on any on-chain certificate revocation, confirmed hit on an enabled revocation list, or failed check against an enabled revocation list.
26. **Authenticated revocation and deregistration.** Before revoking a certificate or deregistering a signer on confirmed revocation, the registrar authenticates the full signed attestation against the pinned root.

## Dispute game proposing, challenging, and proof history

27. **Finalized proposal targets.** New proof requests target L2 blocks at or below the finalized L2 head using a finalized L1 head that matches the L1 RPC header and is at or above the finalized L2 origin.
28. **Uncached proposal root verification.** Before submitting a proposal, the proposer checks the on-chain game interval for the starting block and re-checks the final root and every intermediate root uncached against its own node.
29. **Matching L1 head when attaching to a game.** Attaching a proof to an existing game requires the game and the proof to share the same L1 head.
30. **Consistent challenger evidence.** For each checkpoint examined, the challenger recomputes the L2 header hash and verifies the message-passer account proof against that header's state root. Missing or inconsistent evidence defers validation without raising a dispute or marking the game valid.
31. **First divergent checkpoint.** A proposal dispute targets the first checkpoint whose root disagrees with the challenger's recomputation.
32. **Verified dispute counter-evidence.** A TEE counter-proof is accepted only if its output root matches the challenger's recomputed root. A ZK challenge is nullified only when recomputation reproduces the original challenged checkpoint root.
33. **Fresh dispute preconditions.** Before submitting any dispute transaction, the challenger re-checks that the game is still in progress and that the intended action still applies.
34. **Finalized-only validation cache.** A valid-roots verdict is cached only if the game's end block was already finalized before validation began. That cache never suppresses checks for a fraudulent ZK challenge.
35. **Strictly advancing eligible anchor.** The challenger requests an anchor update only for a strictly higher, defender-won, finalized, respected, non-blacklisted, non-retired game while the registry is unpaused.
36. **Immutable typed proof job results.** A proof job has at most one active lease holder; renewals and first completions require the current worker identity and unexpired lease token, results must match the requested proof type, and a completed job's result cannot be overwritten.
37. **Fork-consistent proof history and preserved reverts.** Chain replacements in persistent proof history must share the old branch's fork point, reverted execution data is discarded, and overlapping reverts or later forward sync requests never erase the earliest pending revert height.
