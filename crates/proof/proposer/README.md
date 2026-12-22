# `base-proposer`

TEE-based L2 output proposer for Base. Reads L1, L2, and rollup state, requests TEE proofs from the prover service, validates output roots against the canonical chain, and submits dispute games onchain through `DisputeGameFactory` and `AggregateVerifier` (across both pre- and post-Denim network upgrade proposal cadences).

## Architecture

`ProposerService` wires the RPC clients (`L1Client`, `L2Client`, `RollupClient`, `ProofRequesterClient`), onchain contract clients, optional L1 transaction manager and balance monitor, health server, optional admin RPC server, and `ProvingPipeline`.

### Proving Pipeline

`ProvingPipeline` runs a single `recovery_loop` coordinator alongside concurrent `ProofDispatcher` and `ProofCollector` loops per session:

- **Recovery (`ProofRecovery`)**: `recover_latest_state()` walks forward from the `AnchorStateRegistry` snapshot (starting from the anchor game, or the registry address as the parent sentinel when no anchor game exists yet). For each expected target block, it computes the deterministic game key from canonical rollup roots and calls `DisputeGameFactory.games(game_type, root_claim, extra_data)`. It follows matching games regardless of proposer, stopping at the first missing game, an unavailable rollup block, or `finalized_head`. The pipeline caches the walked game chain and the tip's lookup `extraData` across ticks, aligning the cached chain to the current anchor snapshot (pruning finalized games as the anchor advances along the cached branch) and verifying that the cached tip game still resolves to the same address onchain before resuming from the cached tip. If an L1 reorg or off-branch anchor update invalidates the cache, recovery restarts from the anchor.
- **Interval resolution (`IntervalResolver`)**: resolves `block_interval` and `intermediate_block_interval` per game starting block from `DisputeGameFactory.gameImpls` and `AggregateVerifier`. Per-block resolution handles cadence changes at the Denim network upgrade activation block and verifier implementation upgrades without restarting.
- **Dispatching (`ProofDispatcher`)**: advances an in-memory `DispatcherCursor` ahead of submission up to `finalized_head` (bounded to `--max-in-flight-proofs` ranges ahead of the confirmed tip, refilling immediately as `ProofCollector` advances), building `ProofRequest`s from finalized L1/L2/rollup headers and dispatching them to the prover service.
- **Collection (`ProofCollector`)**: polls the prover service in order for proofs up to the dispatched frontier and hands ready proofs to `ProofSubmitter`, restarting both loops from a fresh recovery walk whenever onchain state diverges. Uncaught panics in any pipeline loop trigger service shutdown immediately (draining any in-flight L1 transaction via `SimpleTxManager::close()`) and exit with an error.
- **Validation and submission (`ProofSubmitter`, `OutputProposer`)**: performs just-in-time validation of the target and intermediate output roots against fresh canonical rollup outputs, then either creates a new dispute game via `DisputeGameFactory.createWithInitData` (`ProposalSubmitter`) or attaches the proof to an existing matching game via `AggregateVerifier.verifyProposalProof`. Read RPCs respect cancellation immediately while in-flight L1 transactions settle through `SimpleTxManager` (which owns `tx_send_timeout` and is closed on process shutdown via `SimpleTxManager::close()`). Permanent submission rejections (invalid signer, invalid proof, stale L1 origin, invalid parent game) discard and delete the stale proof request so it is re-proved. A stale L1 origin (`L1OriginTooOld`) batch-deletes every TEE proof request of this proposer at or above the failing target whose L1 origin is close to leaving the EIP-2935 window (`prover_deleteStaleTeeProofs`), so the backlog is re-proved in one wave. Single-request deletes carry the status and generation observed when polling, so a request that was requeued or completed in the meantime is kept.

### Dry-Run Mode

With `--dry-run`, `ProposerService` uses `DryRunProposer` in place of `ProposalSubmitter`: recovery, proof dispatching, and proof collection run normally with `Address::ZERO` as the proposer address (keeping dry-run proof sessions separate from live proposers) without requiring signer or transaction-manager configuration and without submitting L1 transactions.

### Health Probes and Admin RPC

- **Health server (`HealthServer`)**: binds eagerly at startup before starting the proposer driver and serves `GET /healthz` (liveness) and `GET /readyz` (readiness). An unexpected health server exit cancels and stops the service.
- **Admin RPC (`ProposerAdminApiServerImpl`)**: optional JSON-RPC server (`--rpc.enable-admin`) exposing `admin_startProposer`, `admin_stopProposer`, and `admin_proposerRunning` to control the proposer driver at runtime. `admin_stopProposer` waits for any in-flight L1 transaction to settle before returning (bounded by a required non-zero `--tx-manager.tx-send-timeout`, leaving `SimpleTxManager` open for `admin_startProposer`; process shutdown closes `SimpleTxManager` to interrupt in-flight waits) and is safe to retry if a client times out.
