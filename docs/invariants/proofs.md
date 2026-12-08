# Proofs Invariants

Core security and soundness invariants for Base's TEE and ZK proving stack, enclave registration, and dispute validation.

## Input and witness integrity

1. **Authenticated, complete hash-addressed inputs.** An accepted proof must authenticate every externally supplied, content-addressed input on which its result depends against the requested commitment. Missing required witness inputs must fail closed rather than altering derivation or execution.
2. **KZG-verified blobs.** Every blob used in a proof must match the blob commitment identified by its reference on the committed L1 chain.
3. **Canonical L1 and L2 ancestry.** Historical L1 and L2 data used by a proof must belong to the ancestry of the committed L1 head and the L2 head already established by the proof.
4. **Block-bound witness and execution commitments.** Historical transactions, receipts, account state, storage, and code read from a witness must authenticate against the commitments of the block they represent. Commitments for newly derived blocks must be computed from their execution.

## State transition and proof soundness

5. **Agreed starting block.** A proof must start from the L2 block identified by its agreed starting output root.
6. **Final output commitment.** A range proof completes only after reaching the claimed L2 block height and verifying that the executed output root matches the claimed output root.
7. **Complete range coverage.** Starting with the block after the agreed L2 block, a range proof must cover consecutive blocks for one or more complete sampling intervals and commit the executed intermediate output root at the end of every interval, including the final block.
8. **Trusted static chain rules.** For a fixed Base chain, a proof must derive and execute under that chain's trusted static L1 and rollup rules. Untrusted inputs cannot substitute different rules.
9. **Committed upgrade schedule.** A proof must use the accepted schedule commitment for a pinned block at or beyond its ending block. That commitment binds every registered entry in registration order through the last upgrade active at the pinned block, including unscheduled entries inside that prefix, and no upgrade outside the commitment may affect derivation or execution.
10. **Complete active-rule support.** A proof establishes a transition only if its proving program implements every protocol rule active for that transition.

## Proof commitments, aggregation, and verifier authority

11. **Complete proof binding.** A transition statement binds its L1 head, start and end L2 heights and output roots, ordered intermediate output roots, chain-configuration commitment, and upgrade-schedule commitment. A game-facing proof also binds the designated submitter and the proving-program identity accepted by the verifier.
12. **Verifier authority.** A proof can authorize a claim only if the verifier accepts its proving program for that claim and, for an enclave proof, its signer is authorized for the attested enclave image.
13. **Non-empty, authorized ZK aggregation.** A recursive ZK aggregate proof must verify one or more constituent range proofs under the same range-program key and bind that key for authorization by the claim verifier.
14. **Contiguous aggregate transitions.** Constituent ZK range proofs in an aggregate must chain strictly end-to-end with matching L2 heights and output roots, and must share the same chain-configuration commitment, upgrade-schedule commitment, and intermediate-root sampling interval.
15. **Aggregate L1 ancestry.** Every constituent proof's L1 head must lie in the canonical ancestry of the aggregate proof's L1 head.

## Enclave attestation and registration

16. **Enclave key confinement.** The private key authorized to sign enclave proofs must be generated and used inside the attested isolation boundary and never leave it.
17. **Authenticated enclave attestation.** Signer registration requires authentic evidence binding the proof-signing public key to a non-debug enclave measurement, signed through a certification path valid at the attested time and rooted in the protocol-trusted hardware authority.
18. **Fresh, signer-bound registration.** Signer registration must derive the signer strictly from the attested public key and accept only attestations whose timestamp falls within the registry's validity window. An automated registrar must also bind each attestation to its target registry and signer.
19. **Authenticated, fail-closed revocation.** Registration must reject revoked credentials and fail closed whenever required revocation status cannot be authenticated.

## Dispute validation and anchor progression

20. **Independent dispute evaluation.** Before challenging or nullifying a checkpoint claim, a challenger must determine the expected output root for that height from its trusted canonical L2 view independently of the disputed claim.
21. **Proof-backed dispute actions.** A challenge or nullification takes effect only with an authorized proof at the targeted checkpoint that contradicts the disputed proof. Challenging or nullifying a proposal requires proving a different output root, while nullifying a fraudulent challenge requires proving the proposed output root.
22. **Finalized, strictly advancing dispute anchor.** A dispute-game output may advance the trusted anchor only to a strictly higher L2 height after its claim prevails, the game is final, and the registry still accepts that game.
