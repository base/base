# Proofs Invariants

Security and soundness invariants for the Base proofs stack, covering TEE and ZK proving, enclave signer registration and revocation, dispute game proposing and challenging, and persistent proof history. Every PR is expected to preserve these properties.

## Forge a state transition with untrusted host data

1. **Authenticate host data before use.** Every hash-keyed preimage must match its key digest, and every blob must match the KZG commitment behind its batcher versioned hash before reaching derivation.
2. **Missing chain data aborts proving.** If the host omits or corrupts chain or state data needed for derivation or execution, proving must abort rather than drop a batch, discard a block, or fall back to deposits only.
3. **Prove only what derivation reached from the agreed state.** Execution must start from the agreed output root's block hash and emit a proof only if derivation advances at least one block and matches the exact claimed block and output root.
4. **No L1 data beyond the proof's L1 head.** Derivation may only read L1 blocks linked by parent hash back from the proof's L1 head.
5. **Host inputs cannot change chain rules.** Outside devnet, host inputs cannot alter compiled L1 parameters, L2 genesis, or static rollup rules, and every active contract upgrade must be supported and committed in the proof's schedule ID.
6. **Whole-interval checkpoints from execution.** A proof must cover a positive whole multiple of the request's checkpoint interval, with each intermediate root computed by the prover and the last equal to the claimed root.
7. **Full statement binding.** Every TEE proof signature and ZK aggregate commitment must bind the proposer or prover, L1 head hash, start and end blocks and roots, ordered intermediate roots, chain config hash, enclave image hash or range key, and schedule ID.
8. **Contiguous single-chain ZK aggregation.** An aggregate ZK proof must verify a non-empty contiguous chain of range proofs under one committed range key, sharing one config, schedule ID, and checkpoint interval, with every range's L1 head on one parent chain ending at the aggregate L1 head.

## Compromise or paralyze the TEE signer set

9. **Enclave key confinement.** In enclave mode, the signing key is created inside the enclave, cannot be imported or exported, and signs only journals from its own validated execution carrying its own PCR0 hash.
10. **Verified, bound, fresh signer registration.** A TEE signer may be registered only from a fresh, non-debug, strictly parsed attestation bound to that registry and signer, chaining to the pinned AWS Nitro root and passing revocation checks.
11. **Fail-closed, authenticated revocation.** Any on-chain revocation, failed revocation check, or failed enabled CRL check must block registration. Revoking a certificate or deregistering a signer for revocation requires a verified attestation and authenticated revocation evidence (on-chain state or a CA-signed CRL).
12. **Protect live TEE signers.** Orphan cleanup must never remove an active, pending, or grace-period signer, and must not run when discovery, key, or attestation fetching fails.

## Post bad roots, misdirect disputes, or corrupt finality

13. **Proposer verifies every prover output.** The proposer may target only finalized L2 blocks with the finalized L1 head, must re-check the target block, final root, and every intermediate root uncached against its own node before submitting, and must never attach a proof to a game with a different L1 head.
14. **Challenger acts only on verified evidence.** The challenger must recompute each expected root from a hash-verified L2 header and a state-proven message-passer storage root. On missing or unreadable L2 data it must defer rather than dispute or mark the game valid, cache valid verdicts only when the end block was finalized before checking, and never let that cache skip a fraudulent ZK challenge.
15. **Strictly advancing finalized anchor.** The challenger may advance the anchor only to a canonical, defender-won, anchor-finalized, eligible game strictly higher than the current anchor.

## Serve orphaned state from proof history

16. **Canonical proof history.** Persistent proof history may append only onto the stored tip by parent hash and must refuse to serve proofs when the stored tip or requested hash is non-canonical. A failed reorg unwind must never be marked complete while orphaned history remains.
