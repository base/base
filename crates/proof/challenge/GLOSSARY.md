# Challenger

The challenger is the offchain service that disputes invalid proposals in ZK/TEE dispute games. This glossary fixes the words used for its proof and dispute lifecycle.

## Language

**Dispute attempt**:
One game's effort to get a proof accepted onchain, from the first prover request until the game is disputed, dropped, or ignored. It may switch proof source (TEE, then ZK fallback) without becoming a new attempt.
_Avoid_: Proof session, pending proof

**Prover session**:
One proving job on the prover service, identified by its `session_id`. The challenger derives the `session_id` from the game, the disputed checkpoint index, the proof source, and the requester address the request carries (the SNARK `prover_address` or the TEE `proposer`), because the prover service refuses a reused `session_id` whose request names a different requester. A key rotation therefore starts new prover sessions. A dispute attempt starts a new prover session each time it reproves or falls back.
_Avoid_: Proof session, job

**Session reset**:
Recovering a prover session stuck on its deterministic `session_id`. Each dispute attempt has two independent per-attempt reset budgets: at most one reset for a retry-exhausted failed session (checked, deleted if failed and not cancelled, and resubmitted), and at most one guarded reset for a corrupt `Succeeded` ZK session whose payload is missing or undecodable (deleted with status and generation guards and resubmitted). A session another challenger already requeued, replaced, or finished is replayed instead of deleted, and a cancelled session is left cancelled and not resubmitted. A second corrupt `Succeeded` ZK payload within the same attempt ignores the game.
_Avoid_: Retry

**Proof source**:
The kind of proof a dispute attempt is currently getting: a TEE attestation or a ZK proof.
_Avoid_: Proof kind, proof type

**ZK fallback**:
The switch of a dispute attempt from a TEE proof source to a ZK proof source after the TEE proof fails or its dispute transaction is rejected.
_Avoid_: Retry

**Retry backoff**:
The per-game capped exponential cooldown recorded in `DisputeProofManager` after a dispute attempt drops on `RetriesExhausted`. While the cooldown is active, the driver skips the game without keeping an active attempt, so `BondManager` is not starved. After the cooldown expires, the driver revalidates the game and runs a single retry-free probe (retrying TEE-first when applicable); repeated exhaustions double the cooldown up to `MAX_RETRY_BACKOFF`.
