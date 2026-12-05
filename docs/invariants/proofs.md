# Proofs Invariants

Core security and soundness invariants for the Base proofs stack, covering stateless proving, chain configuration and upgrade schedules, proof binding and aggregation, enclave trust boundaries, and dispute game validation.

## Authenticated inputs and stateless execution

1. **Typed preimage verification.** TEE and ZK execution reject any retained hash-addressed witness value whose digest does not match its typed Keccak or SHA key.
2. **Authenticated blob commitments.** In the TEE and ZK proof programs, every blob reaching derivation must match the KZG commitment behind its requested L1 versioned hash.
3. **Bounded history lookups.** Numbered L1 and L2 history lookups never read above the committed L1 head or the current L2 safe head.
4. **Hash-linked history data.** Transactions and receipts are authenticated through their header trie roots, and L2 account state, storage, and code are authenticated through their Merkle roots or content hashes.
5. **No missing ZK witness preimages.** A ZK range proof cannot succeed if execution requests a non-local preimage absent from its witness.
6. **Agreed starting state.** Derivation starts from the L2 block hash committed by the agreed output root, never a separately supplied starting block hash.
7. **Exact claim verification.** A proof succeeds only if derivation reaches the exact claimed L2 block number and recomputes the exact claimed output root. Running out of L1 data earlier never produces a valid proof.
8. **Output root commitment.** An L2 output root commits to the executed block's state root, the L2-to-L1 message passer's storage root, and the block hash in the protocol's versioned encoding.
9. **Positive whole-interval checkpoints.** A proven range spans a positive whole number of non-zero checkpoint intervals, and every intermediate output root is recomputed from execution at its boundary, ending at the claimed root.
10. **Narrow deposit-only fallback.** Where deposits-only recovery is active, an eligible execution failure permits a deposits-only retry from the same safe head; the proof cannot succeed if that retry fails.

## Chain configuration and upgrade schedule

11. **Trusted chain rules outside local devnet.** Unsupported chain IDs are rejected, and outside the mutable local development network, the witness cannot override the chain's trusted L1 or static rollup rules, supplying only the contract-governed upgrade schedule within that configuration.
12. **Pinned upgrade schedule commitment.** The schedule pin cannot precede the claimed block and commits to the entire registration-order prefix through the last contract-governed upgrade active by the pin, including unscheduled entries; all later registration entries are cleared before execution.
13. **Unsupported upgrades rejected at claim.** Proving rejects any claim at which an upgrade unsupported by the proof program is active.

## Proof statement binding and aggregation

14. **Complete proof statement binding.** Every TEE signature and ZK aggregate binds the prover identity, L1 head hash, starting and ending L2 block numbers and output roots, ordered intermediate roots, chain-configuration commitment, program identity (enclave image hash or range verification key), and schedule commitment.
15. **Single-key ZK aggregation.** A ZK aggregate verifies at least one range proof and checks every constituent range under one committed range verification key.
16. **Contiguous aggregated ranges.** Adjacent ranges in a ZK aggregate meet at the exact same L2 block number and output root, and all ranges share the same configuration commitment, schedule commitment, and checkpoint interval.
17. **Single-chain L1 heads across aggregated ranges.** Every range proof's L1 head in a ZK aggregate must lie on a single parent-linked L1 header chain ending at the aggregate's committed L1 head.

## Enclave trust boundary and signer registration

18. **Hardware-rooted enclave key confinement.** In hardware enclave mode, the enclave requires its hardware security module and generates its signing private key internally without import or export.
19. **Bound enclave image and public key.** In hardware mode, enclave attestations carry the proof-signing public key and each signed proof binds the hash of the measured enclave image.
20. **Verified attestation certificate chain.** Signer registration requires a non-debug attestation whose certificate chain verifies to the pinned hardware-vendor root at the attested time, with only the trust anchor self-issued.
21. **Bound, fresh signer registration.** Registration derives the signer address from the attested public key, binds the attestation nonce to that signer and registry, and in whole seconds rejects attestations later than now or at or past the maximum age.
22. **Fail-closed revocation checks.** Registration rejects any on-chain revocation in the certificate chain and, when external revocation checks are enabled, rejects any revoked or unverifiable intermediate CA with a discovered distribution point.

## Dispute game validation

23. **Finalized proposer targets.** The proposer requests only finalized L2 targets, using a finalized L1 head whose number and hash match the L1 header and whose height covers the finalized L2 origin.
24. **Verified challenger evidence.** For each checkpoint it compares, the challenger recomputes the returned header's hash and verifies the message-passer account proof against that header's state root before using the resulting output root.
25. **Verified dispute counter-evidence.** The challenger uses a TEE counter-proof only when its output root matches the locally recomputed checkpoint root, and seeks to nullify a ZK challenge only when local recomputation agrees with the original on-chain checkpoint.
