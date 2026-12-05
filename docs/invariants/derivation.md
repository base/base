# Derivation Invariants

Core security, authenticity, determinism, and censorship-resistance invariants for Base's L1-to-L2 derivation pipeline, covering L1 ancestry, batcher and blob authenticity, channel bounds, batch timing and liveness, deposit authority, and deterministic payload construction.

## L1 ancestry and input authenticity

1. **Contiguous L1 traversal.** Forward derivation accepts the next L1 block only if its parent hash matches the current L1 origin.
2. **Epoch linkage on payload construction.** Staying in the same L1 epoch requires exact L1 origin hash equality, while advancing to a new epoch requires the new L1 header's parent hash to match the L2 parent's L1 origin hash.
3. **Authorized batcher transactions.** Batch data comes only from supported calls to the configured batch inbox matching the effective batcher address filter (an operator sender override never alters derived system configuration); calldata requires successful signer recovery, while blob transport treats an unrecoverable sender as zero.
4. **In-block system configuration precedence.** Without a local sender override, batch filtering uses the batcher address after valid system-configuration updates from the same L1 block have been applied.
5. **Contract-authenticated system configuration updates.** Outside protocol-scheduled upgrade adjustments, receipt-driven system configuration updates come only from matching events emitted by the configured L1 system-config contract in non-reverted receipts, applied in log order.
6. **Activation-gated blob sourcing.** Before blob activation, derivation uses calldata; from activation onward, eligible blob transactions contribute only their referenced blobs in L1 order and never their calldata, while eligible non-blob transactions still contribute calldata.
7. **Exact blob availability and integrity.** Derivation requires one hash-verified blob per reference in order; a missing or mismatched blob is never silently skipped or treated as an undecodable blob.

## Channel integrity and resource bounds

8. **Unambiguous, complete channels.** A channel contributes only the complete, frame-number-ordered sequence for one channel ID from its first frame through its unique closing frame; duplicate or out-of-range frames cannot contribute extra data.
9. **Timeout-bounded channels.** Every channel expires once the L1 origin advances more than the active channel timeout past the L1 block where the channel opened; later frames never extend that deadline.
10. **Strict single-channel ordering.** Once strict channel ordering is active, at most one channel is assembled at a time from strictly consecutive frames.
11. **Bounded retained channel buffer.** Retained channel data must fit within the active channel-buffer limit.
12. **Active codecs and bounded decompression.** Only enabled compression codecs may supply batch data, and decompressed output is capped at the active per-channel limit.

## Batch validity, timing, and censorship resistance

13. **Deterministic L2 timestamp schedule.** Every derived L2 block's timestamp is fixed by its block number and the rollup schedule rather than sequencer choice.
14. **Strict safe-head linkage.** Every derived block builds directly on the verified current L2 safe head.
15. **Monotonic canonical L1 origins.** Each derived block's L1 origin equals the safe head's origin or advances by exactly one canonical L1 block, retaining its parent's exact L1 origin across subsecond blocks in the same whole second.
16. **L1-to-L2 time monotonicity.** No derived L2 block timestamp may precede its L1 origin's timestamp.
17. **Bounded sequencer drift.** Past the active maximum sequencer drift from its L1 origin, no newly derived block may contain sequencer transactions.
18. **Sequencing-window enforcement.** No batch included on L1 after its starting epoch's sequencing window expires can be accepted.
19. **Censorship-resistant liveness.** Once a sequencing window closes with no eligible or undecided batch and the next origin is known, derivation progresses without sequencer cooperation by producing blocks without sequencer transactions as needed to cover each epoch and respect L1 time.
20. **Batch transaction admissibility.** Batch validation rejects empty entries, deposits, and premature use of authorization-list or native Base transactions; singular batches also omit user transactions on the designated empty transition block.

## Deposit authority and deterministic payloads

21. **Contract-authenticated user deposits.** User deposits come only from matching events emitted by the configured L1 deposit contract in non-reverted receipts, included in L1 log order only in the first L2 block of their epoch; an undecodable deposit log halts derivation rather than being silently dropped.
22. **Canonical payload ordering and mempool exclusion.** Derived payloads never include mempool transactions and order L1 attributes, subsecond block-time deposit when active, epoch user deposits, protocol upgrade deposits on activation blocks, and then sequencer batch transactions.
23. **Deterministic payload attributes from L1 and system configuration.** Randomness, fee recipient, gas limit, base-fee parameters, activation-gated beacon root, and empty withdrawals (once active) come solely from protocol rules, the L1 origin header, and the L1-derived system configuration, never from batcher data.
