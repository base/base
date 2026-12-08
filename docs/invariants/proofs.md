# Proofs Invariants

Core security and soundness invariants for Base's TEE and ZK proving stack, enclave registration, and dispute validation.

## Input and witness integrity

1. **Authenticated hash-addressed inputs.** An accepted proof must authenticate every externally supplied, content-addressed input on which its result depends against the requested commitment.
2. **KZG-verified blobs.** Every blob used in a proof must match the blob commitment identified by its reference on the committed L1 chain.
3. **Canonical L1 and L2 ancestry.** Historical L1 and L2 data used by a proof must belong to the ancestry of the committed L1 head and the L2 head already established by the proof.
4. **Block-bound witness and execution commitments.** Historical transactions, receipts, account state, storage, and code read from a witness must authenticate against the commitments of the block they represent; commitments for newly derived blocks must be computed from their execution.

## State transition and proof soundness

5. **Agreed starting block.** A proof must start from the L2 block identified by its agreed starting output root.
6. **Final output commitment.** A range proof completes only after reaching the claimed L2 block height and verifying that the executed output root matches the claimed output root.
7. **Forward block progression.** A range proof proves at least one consecutive L2 block beyond the agreed starting block height.
8. **Intermediate checkpoint fidelity.** A range proof covers one or more complete checkpoint intervals and commits the output root actually reached at every checkpoint boundary, including the final block.
9. **Trusted chain rules.** For a fixed Base chain, a proof must execute under that chain's trusted static L1 and rollup rules, with variable upgrade activations bound by the accepted schedule commitment; untrusted inputs cannot substitute those rules.
10. **Committed upgrade schedule.** A proof must commit to the activation schedule of every registered protocol upgrade through the last upgrade active at its pinned block (covering at least its ending block), and no upgrade outside that commitment may affect derivation or execution.
11. **No proving under unsupported rules.** A proof cannot establish a transition for which its proving program does not implement every active protocol rule.

## Proof commitments, aggregation, and verifier authority

12. **Complete proof binding.** A transition statement binds its L1 head, start and end L2 heights and output roots, ordered checkpoint roots, chain-configuration commitment, and upgrade-schedule commitment; a game-facing proof also binds the designated submitter and the proving-program identity accepted by the verifier.
13. **Verifier authority.** A proof can authorize a claim only if the verifier accepts its proving program for that claim and, for an enclave proof, its signer is authorized for the attested enclave image.
14. **Non-empty, authorized ZK aggregation.** A recursive ZK aggregate proof must verify one or more constituent range proofs under the same range-program key and bind that key for authorization by the claim verifier.
15. **Contiguous aggregate transitions.** Constituent ZK range proofs in an aggregate must chain strictly end-to-end with matching L2 heights and output roots, and must share the same chain-configuration commitment, upgrade-schedule commitment, and checkpoint interval.
16. **Aggregate L1 ancestry.** Every constituent proof's L1 head must lie in the canonical ancestry of the aggregate proof's L1 head.

## Enclave attestation and registration

17. **Enclave key confinement.** The private key authorized to sign enclave proofs must be generated and used inside the attested isolation boundary and never leave it.
18. **Bound enclave image and public key.** An attestation used to register a proof signer must bind the proof-signing public key and the measured enclave image in the same authenticated evidence.
19. **Verified attestation and certificate chain.** Signer registration requires authentic evidence of a non-debug enclave measurement signed through a certification path valid at the attested time and rooted in the protocol-trusted hardware authority.
20. **Fresh, signer-bound registration.** Signer registration must derive the signer strictly from the attested public key and accept only attestations whose timestamp falls within the registry's validity window; an automated registrar must also bind each attestation to its target registry and signer.
21. **Authenticated, fail-closed revocation.** Registration must reject revoked credentials and fail closed whenever required revocation status cannot be authenticated.

## Dispute validation and anchor progression

22. **Independent dispute evaluation.** Before challenging or nullifying a checkpoint claim, a challenger must determine the expected output root for that height from its trusted canonical L2 view independently of the disputed claim.
23. **Proof-backed dispute actions.** A challenge or nullification takes effect only with an authorized proof at the targeted checkpoint that contradicts the disputed proof: a different output root to challenge or nullify a proposal, or the proposed output root to nullify a fraudulent challenge.
24. **Finalized, strictly advancing dispute anchor.** A dispute-game output may advance the trusted anchor only to a strictly higher L2 height after its claim prevails, the game is final, and the registry still accepts that game.
