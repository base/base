# Proofs Invariants

Normative end-to-end security and soundness invariants for Base's TEE and ZK proving stack, enclave registration, L1 verifier and registry rules, and dispute validation.

## Input and witness integrity

1. **Authenticated witness inputs**: Every externally supplied hash-addressed input that affects an accepted transition must match its requested commitment. Missing required data must make the transition unprovable rather than changing derivation or execution.
2. **Authenticated L1 blobs**: Each blob used in derivation must match the KZG commitment identified by its corresponding blob reference in the L1 transaction.
3. **Canonical chain ancestry**: Historical L1 and L2 inputs must come from the histories ending at the proof's L1 head and established L2 head, respectively. At game creation, the proof's L1 head must be authenticated against canonical L1 history. Each later proof submitted to the game must use the L1 head captured by the game.
4. **Block and output commitments**: Historical transactions, receipts, state, storage, and code must authenticate against the block they describe. A derived block must commit to the transactions executed, in order, and to their receipts and resulting state. Its output root must bind that block's hash, state root, and L2 message-passer storage root.

## State transition and proof soundness

5. **Agreed starting block**: A proof must start from the L2 block identified by its agreed starting output root.
6. **Final output commitment**: A block-range proof succeeds only after reaching the claimed L2 block height and verifying that the executed output root matches the claimed output root.
7. **Complete range coverage**: Starting from the block after the agreed L2 block, a block-range proof must cover consecutive blocks across one or more full sampling intervals and commit the executed intermediate output root at the end of every interval, including the final block.
8. **Trusted static chain rules**: A proof must reject unsupported chains. For a fixed Base chain, it must derive and execute under that chain's trusted static L1 and rollup rules, and untrusted inputs can never substitute different rules.
9. **Committed upgrade schedule**: A block-range proof must bind the upgrade schedule through at least its final block, and a game accepts only its own schedule commitment pinned at the game's ending block. Each proven block must follow the rules active for that block under that committed schedule, regardless of a later pin or uncommitted activation data in the witness.
10. **Consensus-equivalent transitions**: Every accepted transition must produce the result required by Base derivation and execution under the rules active for that block. If the prover cannot establish that result, it must not prove the transition.

## Proof commitments, aggregation, and verifier authority

11. **Complete proof binding**: A transition statement binds its L1 head, start and end L2 heights and output roots, ordered intermediate output roots, chain-config commitment, and upgrade-schedule commitment. A game-facing proof also binds the designated submitter and the proving-program identity accepted by the verifier.
12. **Verifier authority**: The game must verify the proof against the statement it expects for this claim or checkpoint, binding the designated submitter to the authenticated caller or game creator and using a proving program it accepts. For an enclave proof, it must also authorize that submitter and verify the signature of a signer registered for the image it accepts.
13. **Verified constituent ranges**: A ZK aggregate must contain at least one range and verify a proof for every included range against that range's public statement. All constituent proofs must use the same range-program key, which the aggregate must bind and the game must authorize.
14. **Contiguous aggregate transitions**: Each aggregated range must start at the height and output root where the previous range ended, and all ranges must share the same chain-config commitment, upgrade-schedule commitment, and sampling interval. The aggregate must bind the start of the first range, the end of the last range, and every sampled intermediate root in order.
15. **Aggregate L1 ancestry**: Each constituent range proof must use either the aggregate proof's L1 head or an ancestor of that head.

## Enclave attestation and registration

16. **Confined proof signing**: An attested enclave's proof-signing key must be generated and remain inside the enclave boundary. It may sign only proof statements that the enclave itself has validated and that identify its own measured image.
17. **Authenticated enclave attestation**: Signer registration requires authentic evidence binding the proof-signing public key to a non-debug enclave measurement, signed through a certificate chain rooted in the protocol-trusted hardware authority that is valid at the attested time and enforces CA and leaf roles, path-length constraints, and root-only self-issuance.
18. **Fresh, signer-bound registration**: Signer registration derives the signer strictly from the attested public key and accepts only attestations whose timestamp falls within the registry's validity window. Off-chain registration must also verify that the attestation nonce is bound to the target registry and signer.
19. **Authenticated revocation decisions**: Registration must reject revoked credentials and must not proceed if required revocation status is unknown or unauthenticated. Revoking a credential, or deregistering a signer on that basis, requires authenticated evidence of revocation attributable to that credential or signer.

## Dispute validation and anchor progression

20. **Independent evaluation of claims**: Before endorsing a proposal, the proposer must verify its final and intermediate roots against its trusted canonical L2 view. Before disputing a checkpoint, the challenger must establish the expected root at that height from its trusted canonical L2 view, independently of the disputed claim.
21. **No premature dispute clearance**: The challenger must not permanently clear a game as valid before its ending L2 block is finalized, must not treat missing canonical data or transient validation failures as valid, and must never let a prior valid-root clearance suppress nullification of a fraudulent challenge against that game.
22. **Proofs for disputed checkpoints**: A dispute proof must cover the game's segment ending at the targeted checkpoint. A ZK proof may challenge a TEE-only proposal by establishing a different root at that checkpoint. Nullifying an existing proposal proof requires a proof of the same type establishing a different root. Nullifying a ZK challenge requires a ZK proof establishing the proposed root at the challenged checkpoint.
23. **Verifier nullification**: Only a registered, respected game that is neither blacklisted nor retired may nullify its verifier after establishing conflicting proofs of that type. No game may accept a new proof through a nullified verifier or count an earlier proof from it toward a pending resolution.
24. **Game lineage and resolution**: A proposal must extend the registry's starting anchor or the ending height and root of an eligible parent game. A child claim cannot prevail unless its parent claim prevails. A claim can prevail only after the applicable dispute period, with enough distinct proof types still supporting it and no standing challenge.
25. **Finalized, strictly advancing dispute anchor**: A dispute-game output may advance the trusted anchor only to a strictly higher L2 height after its claim prevails, the game is final, and the registry still accepts that game.
