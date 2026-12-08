# Transaction Manager Invariants

Core security, financial-protection, nonce-safety, confirmation-soundness, and liveness invariants for Base's L1 transaction manager managing EIP-1559 and blob submissions for a single signing account on one L1 chain.

## Chain binding, signer integrity, and transaction validity

1. **Chain binding.** Before accepting any submission, the manager must verify that its L1 endpoint reports the configured chain ID, and must bind that chain ID into every signed transaction.
2. **Signer integrity.** A transaction may be published only if its signature authorizes the intended transaction for the configured sender; whenever signing is delegated, the manager must verify that the signed payload matches the exact requested transaction and recovers to the configured sender before broadcasting.
3. **Credential hygiene.** Private key material and credential-bearing endpoint details must never be disclosed in logs, diagnostics, or returned errors.
4. **Immutable caller intent across versions.** Every signed version—initial or replacement—must preserve the caller's exact destination (or contract creation), value, calldata, and ordered blobs; replacements may alter only fee parameters and gas limit among the transaction's signed fields.
5. **Blob structural validity.** A blob transaction without a recipient or with more blobs than the supported per-transaction limit must be rejected before signing without consuming a nonce.
6. **Blob commitment and proof integrity.** Every blob transaction's signed blob references and accompanying cryptographic commitments and proofs must match the caller's exact blobs in order; failure to construct them rejects the submission before signing.
7. **Pre-sign simulation.** Every transaction version, replacements included, must undergo gas estimation against current L1 state before signing; a version whose estimation fails or reverts must never be signed.
8. **Monotonic gas allowance.** Every signed version's gas limit must be at least the greater of the L1 estimate and any caller-supplied gas floor, and a replacement must never reduce the previous version's gas limit.

## Nonce ownership and recovery

9. **Exclusive nonce ownership.** A sender nonce belongs to at most one live submission at a time, nonce allocation must never wrap on overflow, and every retry or replacement of a submission must reuse that exact nonce.
10. **Order-preserving pipeline allocation.** For submissions admitted sequentially to a pipelined queue, nonce allocation must follow admission order regardless of the order in which preparation or publication completes.
11. **Irreversibility of potentially broadcast nonces.** A nonce may be recycled for another submission only when no version carrying it could have reached the L1 network; an accepted broadcast, an already-known mempool response, or an unanswered or cancelled broadcast where bytes may have left must treat that nonce as live and never recycle it for another submission.
12. **Gap-free recovery of unpublished nonces.** Whenever a submission fails before any version could have reached the network—and the nonce is not reported as already consumed on L1—its nonce must be released and reissued lowest-nonce-first before any higher fresh nonce so failed submissions cannot strand later ones.
13. **Safe nonce resynchronization.** When local nonce state resynchronizes against L1, a stale account-nonce observation must never overwrite newer resynchronized state, fresh allocation must never rewind below nonces held by unfinished or potentially broadcast submissions, and recycled nonces below the resynchronized account nonce must not be reissued.

## Fee protection and replacement pricing

14. **Execution fee-cap dominance and headroom.** When signing any transaction, its maximum execution fee per gas must be at least its priority fee cap, and execution and blob fee caps must be priced with safety headroom for increases above their observed base fees using overflow-safe arithmetic that never wraps around.
15. **Ordinary transaction fee ceiling.** Every newly priced regular transaction or replacement whose proposed execution fee cap exceeds the configured low-fee activation threshold must remain within the operator's configured multiple of the raw network-suggested fee cap evaluated before applying local floors or earlier bids.
16. **Blob priority-fee ceiling.** Every newly signed blob transaction's execution priority fee cap must never exceed the configured per-blob ceiling multiplied by its blob count.
17. **Bounded blob-fee carryover.** Where per-blob priority fees are carried across submissions, the carried value must stay within its configured bounds, rise only after a higher-priced replacement may have been published, and update upon confirmation from the priority fee cap of the version that actually landed rather than a superseded attempt.
18. **Valid replacement pricing.** Every newly priced replacement must meet the applicable L1 mempool replacement increase over the preceding version across all required fee dimensions (priority fee and execution fee cap, plus blob fee cap for blob transactions).
19. **Periodic resubmission and ceiling fallback.** While a potentially published submission remains unconfirmed and no version is observed on chain, the manager must periodically attempt resubmission until confirmation or termination; when a fee ceiling prevents pricing a higher replacement, it must keep rebroadcasting the last potentially published version unchanged rather than aborting.

## Broadcast identity, confirmation soundness, and reorganization recovery

20. **Self-derived transaction identity.** A version's transaction identifier is the locally computed hash of that version's signed consensus encoding (excluding any blob sidecar); neither an endpoint response nor an earlier version's hash may substitute for it.
21. **Complete multi-version tracking.** While a submission remains pending, every version that may have reached the network must continue to be monitored alongside later replacements until one version confirms or the submission terminates.
22. **Canonical, depth-verified confirmation.** A submission may be reported confirmed only with a receipt for one of its tracked transaction hashes in the canonical L1 block at that receipt's height, buried under at least the configured positive confirmation depth counting the inclusion block itself.
23. **Execution-status-neutral confirmation.** Confirmation reports canonical inclusion, not execution success, and must preserve the on-chain execution status unaltered.
24. **Inclusion pause and reorganization recovery.** While any tracked version is observed in a canonical block awaiting confirmation depth, the manager must suspend new fee bumps and nonce-too-low aborts, and a failed receipt query alone must not clear observed inclusion; if the last observed inclusion disappears due to a chain reorganization, earlier nonce-too-low evidence must reset and normal resubmission must resume.

## Failure discipline, liveness, and shutdown

25. **Pre-broadcast definitive failure.** Before any version may have reached the network, definitive preparation or publication failures (such as insufficient funds, failed simulation, fee-ceiling breach, or a nonce-too-low rejection) end the submission, and an expired mempool deadline stops further publication attempts; failure to price or simulate a later replacement must not invalidate an earlier potentially published version.
26. **Post-broadcast safe-abort discipline.** Once any version may have reached the network, the mempool deadline must not abort the submission, and nonce-too-low rejections may abort it only when no version is observed included and the configured rejection threshold has been reached across an interval longer than one receipt check.
27. **Unanswered-broadcast restraint.** A missing publication answer is never a fee rejection: any immediate retry must resend the exact same signed bytes, and the version must be tracked as potentially published and eligible only for ordinary receipt monitoring and later scheduled replacement.
28. **Safe startup configuration.** Before accepting submissions, the manager must reject settings that invalidate confirmation, pricing, or retry safeguards—including non-positive confirmation depths or required intervals, inverted fee bounds, or a nonce-too-low abort window not exceeding one receipt-check interval.
29. **Bounded network calls and send deadlines.** Every outbound L1 or remote-signer request must enforce a finite timeout, and any enabled overall send deadline must bound the submission rather than restarting on retries.
30. **Clean shutdown.** After shutdown, the manager must reject new submissions without consuming a nonce, terminate pending sends without starting new work, and stop ongoing receipt monitoring.
31. **Failure does not imply non-execution.** Once a version may have reached the network, a timeout, shutdown, or other submission error is not evidence that the transaction did not or will not execute on L1.
