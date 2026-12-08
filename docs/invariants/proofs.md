# Proofs Invariants

Core security and soundness invariants for Base's TEE and ZK proving stack, enclave registration, and dispute validation.

## Input and witness integrity

1. **Authenticated, complete hash-addressed inputs.** A proof may use externally supplied hash-addressed data only after verifying it matches the requested commitment. Missing required witness inputs must fail closed rather than changing derivation or execution.
2. **KZG-verified blobs.** Every blob used in a proof must match the blob commitment referenced on the committed L1 chain.
3. **Canonical L1 and L2 ancestry.** Historical L1 and L2 data used by a proof must belong to the ancestry of the committed L1 head and the L2 head already established by the proof.
4. **Block data and output roots.** Historical transactions, receipts, state, storage, and code must match the commitments in the block they belong to. For each new block, the transaction root must cover the derived transactions in order, and the state and receipt roots must reflect executing those transactions. The output root must bind the block hash, the state root, and the storage root of the L2 message passer.

## State transition and proof soundness

5. **Agreed starting block.** A proof must start from the L2 block identified by its agreed starting output root.
6. **Final output commitment.** A range proof succeeds only after reaching the claimed L2 block height and verifying that the executed output root matches the claimed output root.
7. **Complete range coverage.** Starting from the block after the agreed L2 block, a range proof must cover consecutive blocks across one or more full sampling intervals and commit the executed intermediate output root at the end of every interval, including the final block.
8. **Trusted static chain rules.** For a fixed Base chain, a proof must derive and execute under that chain's trusted static L1 and rollup rules. Untrusted inputs can never substitute different rules.
9. **Committed upgrade schedule.** The proof must use the upgrade schedule the verifier accepts for the chosen L2 block, which cannot precede the end of the proven range. The commitment records activation times in registration order through the last registered upgrade active at that block, including unscheduled entries in that prefix, and is empty if no registered upgrade is active. An activation supplied by the witness must not change the result unless the commitment covers it.
10. **Complete active-rule support.** A proof can establish a state transition only if its proving program implements every protocol rule active for that transition.

## Proof commitments, aggregation, and verifier authority

11. **Complete proof binding.** A transition statement binds its L1 head, start and end L2 heights and output roots, ordered intermediate output roots, chain-config commitment, and upgrade-schedule commitment. A game-facing proof also binds the designated submitter and the proving-program identity accepted by the verifier.
12. **Verifier authority.** The game must verify the proof against the statement it expects for this claim or checkpoint, using a proving program it accepts. For an enclave proof, it must also authorize the designated proposer and verify the signature of a signer registered for the image it accepts.
13. **Non-empty, authorized ZK aggregation.** A recursive ZK aggregate proof must verify one or more range proofs under the same range-program key and bind that key for authorization by the claim verifier.
14. **Contiguous aggregate transitions.** Each range must start at the height and output root where the previous range ended, and all ranges must share the same chain-config commitment, upgrade-schedule commitment, and sampling interval. The aggregate must bind the start of the first range, the end of the last range, and every sampled root in range order.
15. **Aggregate L1 ancestry.** Each range proof must use either the aggregate proof's L1 head or an ancestor of that head.

## Enclave attestation and registration

16. **Enclave key confinement.** The private key authorized to sign enclave proofs must be generated and used inside the attested enclave boundary and never leave it.
17. **Authenticated enclave attestation.** Signer registration requires authentic evidence binding the proof-signing public key to a non-debug enclave measurement, signed through a certificate chain valid at the attested time and rooted in the protocol-trusted hardware authority.
18. **Fresh, signer-bound registration.** Signer registration derives the signer strictly from the attested public key and accepts only attestations whose timestamp sits within the registry's validity window. An automated registrar must also bind each attestation to its target registry and signer.
19. **Authenticated, fail-closed revocation.** Registration must reject revoked credentials and fail closed whenever required revocation status cannot be authenticated.

## Dispute validation and anchor progression

20. **Independent dispute evaluation.** Before challenging or nullifying a checkpoint claim, a challenger must compute the expected output root for that height from its trusted canonical L2 view independently of the disputed claim.
21. **Proofs for disputed checkpoints.** A dispute proof must cover the game's segment ending at the targeted checkpoint. A ZK proof can challenge an enclave proposal by proving a different output root there. Nullifying a proposal proof requires a proof of the same type showing a different root, while nullifying a fraudulent challenge requires a ZK proof showing the proposed root at the challenged checkpoint.
22. **Nullified verifiers.** Once a verifier is nullified, no game that uses it may accept another proof through it.
23. **Finalized, strictly advancing dispute anchor.** A dispute-game output may advance the trusted anchor only to a strictly higher L2 height after its claim prevails, the game is final, and the registry still accepts that game.
