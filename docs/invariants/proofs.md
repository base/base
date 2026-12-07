# Proofs Invariants

Core security and soundness invariants for Base's TEE and ZK proving stack, enclave registration, and dispute validation.

## Input and witness integrity

1. **Authenticated hash-addressed inputs.** A proof may use externally supplied hash-addressed data only after authenticating it against the commitment requested by the proof.
2. **KZG-verified blobs.** Every blob used in a proof must match the blob commitment identified by its reference on the committed L1 chain.
3. **Canonical L1 and L2 ancestry.** Historical L1 and L2 data used by a proof must belong to the ancestry of the committed L1 head and the L2 head already established by the proof.
4. **Block-bound state and history.** Transactions, receipts, account state, storage, and code used by a proof must authenticate to the corresponding commitments of the block whose contents they represent.

## State transition and proof soundness

5. **Agreed starting block.** A proof must start from the L2 block identified by its agreed starting output root.
6. **Final output commitment.** A range proof completes only after reaching the claimed L2 block height and verifying that the executed output root matches the claimed output root.
7. **Strict forward progression.** A range proof requires the claimed L2 block number to exceed the agreed starting block number, and its derived blocks must advance monotonically in height and timestamp.
8. **Intermediate checkpoint fidelity.** A range proof covers one or more complete checkpoint intervals and commits the output root actually reached at every checkpoint boundary, including the final block.
9. **Trusted chain rules.** A proof for a Base chain must execute under that chain's trusted L1 and rollup rules; untrusted inputs cannot replace them.
10. **Committed upgrade schedule.** A proof's upgrade-schedule commitment must cover its ending block and bind the registered upgrade prefix, including unscheduled entries, through the last upgrade active at the pin, and entries outside that prefix cannot affect execution.
11. **No proving under unsupported rules.** A proof cannot establish a transition for which its proving program does not implement every active protocol rule.

## Proof commitments, aggregation, and verifier authority

12. **Complete proof binding.** The authenticated proof statement binds the designated proposer, L1 head, start and end L2 heights and output roots, ordered checkpoint roots, chain rules, upgrade schedule, and proving program.
13. **Verifier authority.** A proof can authorize a claim only if the verifier accepts its proving program for that claim and, for an enclave proof, its signer is authorized for the attested enclave image.
14. **Non-empty, authorized aggregation.** An aggregate proof must verify one or more constituent range proofs, all under the verification key authorized for its proof statement.
15. **Contiguous aggregate transitions.** Constituent proofs in an aggregate must chain strictly end-to-end with matching starting and ending blocks, output roots, proposer, and chain configuration.
16. **Aggregate L1 ancestry.** Every constituent proof's L1 head must lie in the canonical ancestry of the aggregate proof's L1 head.

## Enclave attestation and registration

17. **Enclave key confinement.** The private key authorized to sign enclave proofs must be generated and used inside the attested isolation boundary and never leave it.
18. **Bound enclave image and public key.** An enclave attestation binds the proof-signing public key to the measured enclave image.
19. **Verified attestation and certificate chain.** Signer registration requires authentic evidence of a non-debug enclave measurement signed through a certification path valid at the attested time and rooted in the protocol-trusted hardware authority.
20. **Fresh, domain-bound registration.** Signer registration must bind a fresh, non-future attestation to the target registry and to the signer derived from its attested public key.
21. **Authenticated, fail-closed revocation.** Registration must reject revoked credentials and fail closed whenever required revocation status cannot be authenticated.

## Dispute validation and anchor progression

22. **Independently authenticated dispute claims.** A dispute action asserting or challenging a checkpoint root must be supported by an output root independently authenticated for that canonical L2 block.
23. **Finalized, strictly advancing dispute anchor.** A dispute-game output may advance the trusted anchor only to a strictly higher L2 height after its claim prevails, the game is final, and the registry still accepts that game.
