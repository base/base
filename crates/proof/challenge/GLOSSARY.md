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
Recovering a deterministic prover session so the challenger can submit a fresh `proveBlockRange` request for the same `session_id`. A dispute attempt resets each retry-exhausted failed prover session at most once (`RESOURCE_EXHAUSTED`, checked with `get_proof`, deleted with `expected_status: Failed` and `expected_generation`, never deleting a cancelled session) and gets one corrupt-session reset for a `Succeeded` ZK response whose payload fails local decoding or is absent (`result: None`, deleted with `expected_status: Succeeded` and `expected_generation`). A session another challenger already requeued, replaced, or finished is replayed instead of deleted. If the replacement ZK session also returns an undecodable or absent `Succeeded` payload and the game is still unresolved onchain, the attempt drops into retry backoff.
_Avoid_: Retry

**Proof source**:
The kind of proof a dispute attempt is currently getting: a TEE attestation or a ZK proof.
_Avoid_: Proof kind, proof type

**ZK fallback**:
The switch of a dispute attempt from a TEE proof source to a ZK proof source after the TEE proof fails or its dispute transaction is rejected.
_Avoid_: Retry

**Retry backoff**:
The per-game capped exponential cooldown recorded in `DisputeProofManager` after a dispute attempt drops on `RetriesExhausted` or repeated corrupt `Succeeded` ZK payloads. While the cooldown is active, the driver skips the game without keeping an active attempt, so `BondManager` is not starved. After the cooldown expires, the driver revalidates the game and runs a zero-retry probe (retrying TEE-first when applicable, and still allowing one corrupt-session reset if a cached `Succeeded` ZK session is corrupt); repeated exhaustions double the cooldown up to `MAX_RETRY_BACKOFF` for retry exhaustion, or from `INITIAL_CORRUPT_ZK_BACKOFF` up to `MAX_CORRUPT_ZK_BACKOFF` for repeated corrupt `Succeeded` ZK payloads.
