# `base-consensus-node`

<a href="https://crates.io/crates/base-consensus-node"><img src="https://img.shields.io/crates/v/base-consensus-node.svg" alt="base-consensus-node crate"></a>
<a href="https://specs.base.org"><img src="https://img.shields.io/badge/Docs-854a15?style=flat&labelColor=1C2C2E&color=BEC5C9&logo=mdBook&logoColor=BEC5C9" alt="Docs" /></a>

An implementation of the Base [RollupNode][rn-spec] service.

[rn-spec]: https://specs.base.org/protocol/consensus

## Overview

This crate wires together every subsystem of the Base consensus node into a single runnable service. It owns no domain logic itself — derivation lives in `base-consensus-derive`, engine state management lives in `base-consensus-engine`, peer-to-peer gossip lives in `base-consensus-gossip`, and so on. What this crate provides is the composition layer: it constructs each subsystem as an independent async actor, opens the typed channels between them, and manages the shared lifetime of all actors through a single `CancellationToken`.

The entry point for most callers is `RollupNodeBuilder`, which accepts the required configuration for each subsystem and produces a `RollupNode` whose `start()` method blocks until the process receives SIGINT or SIGTERM or until any actor exits with an error.

## Actor Model

The service is built around a strict actor model. Each actor is a struct that implements the `NodeActor` trait, which has a single async method `start(self, context: Self::StartData) -> Result<(), Self::Error>`. Actors do not share mutable state. Instead, all cross-actor communication happens through typed channels: `tokio::sync::mpsc` channels for requests and `tokio::sync::watch` channels for broadcast state. Every actor holds a `CancellationToken` cloned from the root token created at startup; when any actor exits with an error the token is cancelled, which causes all remaining actors to observe their cancellation futures and exit cleanly.

The `spawn_and_wait!` macro in `service/util.rs` is the mechanism that brings all actors up together. It spawns each actor onto a `tokio::task::JoinSet`, then drives a `select!` loop that listens simultaneously for OS shutdown signals and for the first task to complete. On either event it cancels the token and then waits for remaining tasks to drain. Errors from individual tasks are formatted and returned as `Err(String)` from the top-level `start()` method.

## Service Variants

The crate exposes two top-level service types: `RollupNode` and `FollowNode`.

`RollupNode` is the full consensus node. It runs the complete L1 derivation pipeline, participates in the P2P network, and optionally runs the sequencer. It is constructed through `RollupNodeBuilder`, which requires a `RollupConfig`, an `L1ConfigBuilder`, a boolean for whether to trust the L2 RPC, an `EngineConfig` carrying the L2 engine RPC URL and JWT secret, and a `NetworkConfig`. Optional extensions include an RPC server (`RpcBuilder`), sequencer behavior (`SequencerConfig`), a persistent safe-head database path, and a finalized block poll interval override.

`FollowNode` is a stripped-down variant that does not run derivation at all. It inserts the payloads of a source L2 node into the local execution engine in order, optionally gated on proofs progress, and promotes the source's safe and finalized heads once their hashes match local blocks. It optionally serves RPC through `FollowRpcActor`. It is used in contexts where a node needs to track the canonical chain without performing the full derivation computation.

## `RollupNode` Mode

`RollupNode` is mode-aware. The mode is stored in `EngineConfig::mode` as the `NodeMode` enum with two variants: `Validator` and `Sequencer`. In `Validator` mode the engine bootstraps by seeding state from the execution layer's existing head, signals the derivation pipeline, and waits for derivation to drive safe-head updates. In `Sequencer` mode the engine bootstraps differently — either with a conductor-follower probe using zeroed safe/finalized heads, or as an active sequencer that probes with real heads or resets at genesis — and additionally publishes an `unsafe_head_tx` watch channel that the sequencer actor reads to know the current building parent.

## Construction and Startup Sequence

When `RollupNodeBuilder::build()` is called, it constructs the `L1Config` (containing a `OnlineBeaconClient`, an Alloy `RootProvider` for L1, and consensus parameters), and connects to the L2 execution layer via `BaseEngineClient`. The result is a `RollupNode` with all configuration resolved but no actors running yet.

Calling `RollupNode::start()` begins the actor wiring phase. The sequence is deterministic:

First, a root `CancellationToken` is created. If a safe-head database path was provided, a `SafeDB` backed by redb is opened; otherwise a `DisabledSafeDB` is used.

Second, the core channels are created. There is one `mpsc` channel of capacity 1024 for `DerivationActorRequest`, one of capacity 1024 for `EngineActorRequest`, and one `watch` channel for the unsafe L2 head (`L2BlockInfo`).

Third, the engine actor is constructed. It wraps a `BaseEngineClient` together with an `Engine` task queue, an `EngineProcessor` that holds the bootstrap logic and main processing loop, and an `EngineRpcProcessor` that handles concurrent RPC queries behind a semaphore of size 16. The engine actor receives on its `mpsc::Receiver<EngineActorRequest>` and routes each request either to the processing task or to the RPC task based on the request variant.

Fourth, the derivation actor is created: a `DerivationActor` wrapping an `OnlinePipeline` from `base-consensus-derive`. It communicates to the engine through a `QueuedDerivationEngineClient` that wraps `mpsc::Sender<EngineActorRequest>`.

Fifth, `NetworkActor::new()` starts the libp2p gossipsub swarm, fills any zero TCP port in the local ENR with the bound port without changing the IP, and starts discv5 discovery. It returns the actor and a `NetworkInboundData` struct containing the sender halves of four channels: the `signer` channel (capacity 16) for updating the unsafe block signer address, the `p2p_rpc` channel (capacity 1024) for P2P RPC requests, the `admin_rpc` channel (capacity 1024) for network admin queries, and the `gossip_payload_tx` channel (capacity 256) for payloads the sequencer wants to gossip.

Sixth, the L1 watcher actor is created. It receives three `BlockStream` instances — one polling `eth_getBlockByNumber("latest")` at a 4-second interval and two polling `eth_getBlockByNumber("safe")` and `eth_getBlockByNumber("finalized")` at the configurable finalized poll interval — publishes the latest, safe, and finalized L1 blocks on `watch` channels, and receives an `Arc<AtomicU64>` shared with the `ConfDepthProvider` so that the derivation pipeline knows the L1 head without polling again. When a new L1 head arrives, the watcher applies the `verifier_l1_confs` offset, fetches the delayed block by number, and forwards it to the derivation actor. It also fetches `SystemConfigLog` events from the L1 system config address on each head update, extracting any `UnsafeBlockSigner` update and forwarding the new signer address to the network actor's `signer` channel. A separate `L1WatcherQueryProcessor` answers `L1WatcherQueries` from the RPC layer using those `watch` channels.

Seventh, if the node is in sequencer mode, the sequencer actor is created. It receives the `watch::Receiver<L2BlockInfo>` for the unsafe head, a `QueuedUnsafePayloadGossipClient` wrapping `gossip_payload_tx`, a `PayloadBuilder` carrying the `L1OriginSelector` and `StatefulAttributesBuilder`, an optional `ConductorClient`, and a `RecoveryModeGuard` (an `Arc<AtomicBool>` shared between the actor and the builder). An `mpsc` channel of capacity 1024 is created for `SequencerAdminQuery` messages; the sender half is returned as a `QueuedSequencerAdminAPIClient` for use by the RPC actor.

Eighth, if an `RpcBuilder` was provided, the RPC actor is created. It wraps a `QueuedEngineRpcClient`, an optional `QueuedSequencerAdminAPIClient`, and the `Arc<dyn SafeDBReader>`. The `RpcContext` passed at startup carries the sender halves of the p2p RPC, network admin, and L1 watcher query channels.

Finally, `spawn_and_wait!` spawns all constructed actors onto the `JoinSet` and enters the shutdown monitoring loop.

## Engine Actor

The engine actor is the hub of the service. All other actors that need to affect the L2 execution layer send requests to it. It owns the `Engine` struct from `base-consensus-engine`, which maintains the task queue and the `EngineState` watch channel. The actor's main loop receives `EngineActorRequest` variants and routes them:

`BuildRequest` carries a `PayloadId` response channel and is forwarded to the processing task, which calls `engine_api::forkchoice_updated` with the payload attributes to begin block building and returns the resulting `PayloadId`.

`GetPayloadRequest` carries attributes and a result channel; the processing task calls `engine_api::get_payload` and returns the sealed `BaseExecutionPayloadEnvelope`.

`ProcessUnsafeL2BlockRequest` is fire-and-forget. It takes a `BaseExecutionPayloadEnvelope` received from the P2P network or from the sequencer's insert step, calls `engine_api::new_payload`, then calls `engine_api::forkchoice_updated` to make the block the new unsafe head.

`ProcessDerivedAttributesRequest` takes the `AttributesWithParent` the derivation actor derived and enqueues a `ConsolidateTask`, which makes the matching unsafe block safe or builds the block from the attributes, and the resulting safe head is sent back to the derivation actor via the `QueuedEngineDerivationClient`.

`ResetRequest` triggers a full engine reset: the processing task calls the reset procedure on the `Engine`, clears in-flight state, and sends a `ResetSignal` to the derivation actor so the pipeline rewinds to the last safe head.

Engine RPC queries are handled by a separate `EngineRpcProcessor` task on a dedicated bounded channel. It handles `EngineQueries` variants — `Config`, `State`, `OutputAtBlock`, `TaskQueueLength`, `QueueLengthReceiver`, `StateReceiver` — all of which read from the engine's watch channels or perform point-in-time queries without affecting processing state.

At startup, validators call `bootstrap_validator()`, which seeds only `unsafe_head` from the execution layer without sending a forkchoice update. Gossip payloads drive `newPayload` and forkchoice updates; a `Valid` forkchoice response sets `el_sync_finished`, after which the processor notifies derivation. Active sequencers call `bootstrap_active_sequencer()`, which resets the engine at genesis or probes it with real safe/finalized heads. Regular conductor followers call `bootstrap_conductor_follower()`, which probes with zeroed safe/finalized heads.

Isolated sequencers use the validator bootstrap and gossip insertion path during startup. The EL fetches missing ancestors from its peers, without waiting for safe derivation to reach a buffered payload window. While catching up, isolated nodes re-send an FCU every probe interval to the latest observed canonical gossip head (never local latest) until it is `Valid`; probing stops once that target is confirmed, resumes if newer gossip moves the target, and stops on activation. Private sequencing starts only after EL sync has finished and the engine unsafe head matches the latest observed canonical gossip by number and hash. Activation preserves that canonical parent rather than resetting it and clears pending canonical tasks. Once isolated mode is active, canonical unsafe payloads, derived attributes, finalized updates, admin payloads, and derivation resets remain ignored. Regular conductor followers and shadow sequencers retain their bootstrap probes and ordered canonical payload buffer.

After bootstrap, the processing loop drains the engine task queue on every iteration before waiting for the next request. Drain errors are classified by severity: `Critical` errors halt the actor, `Reset` errors trigger a pipeline reset, `Flush` errors flush invalid payloads from the queue, and `Temporary` errors are logged and retried.

## Derivation Actor

The derivation actor drives the `OnlinePipeline` from `base-consensus-derive` and translates its output into engine requests. Its `DerivationStateMachine` gates pipeline steps on EL sync and successful resets.

The initial state is `AwaitingELSyncCompletion`. The actor waits in this state until the engine sends a `ProcessEngineSyncCompletionRequest` via `QueuedEngineDerivationClient::notify_sync_completed()`, at which point the state transitions to `Deriving`.

In `Deriving` the actor calls `pipeline.step()` in a loop. On `PreparedAttributes` the actor transitions to `AwaitingSafeHeadConfirmation`, enqueues the attributes in the `L2Finalizer`, records the L1 inclusion block as `pending_derived_from`, and sends a `ProcessDerivedAttributesRequest` to the engine. It continues on `NotEnoughData` and waits for L1 data on EOF. A reorg triggers an engine reset request and moves the actor to `AwaitingSignal`. Holocene activation uses an activation signal instead.

An engine reset blocks stepping until the pipeline accepts the reset head. If EL sync is also pending, the actor enters `AwaitingSignalAndELSync` and waits for both in either order. Temporary failures retry the same head. A reset error requests a fresh head from the engine. Both paths wait 100 ms initially and double the delay up to 10 seconds. A critical failure stops the actor.

The first step that needs an engine reset requests it immediately. If replay requests another reset, the actor uses the same backoff even when the pipeline accepted the reset signal. Replaying earlier L1 origins can lead back to the same missing receipts. The actor clears this backoff when it produces attributes or yields to wait for more data.

The actor checks for cancellation first, then handles inbound requests before a due retry so a newer reset can supersede it. If the engine advances the safe head during a temporary failure, the pipeline retries from that head at the original deadline. Engine reset requests from both steps and retries use the same backoff when the engine defers for EL sync or reports a transient forkchoice read failure (kept retryable by the engine for up to 5 minutes). Other engine failures stop derivation.

An engine reset immediately truncates orphaned `SafeDB` entries through `safe_head_reset` before signaling the pipeline. The `derivation_pending_reset_attempts` gauge counts scheduled retries and returns to zero on success. If the engine confirms in-flight work after the pipeline reaches EOF, derivation resumes from the confirmed head.

The `AwaitingSafeHeadConfirmation` state persists until the engine actor confirms the attributes by calling back through `QueuedEngineDerivationClient::send_new_engine_safe_head()`. That call generates a `ProcessEngineSafeHeadUpdateRequest`, which records the new safe head in the `SafeDB` (paired with the L1 block from `pending_derived_from`) and transitions back to `Deriving` to produce the next batch of attributes.

The `L2Finalizer` struct tracks finalization by maintaining a `BTreeMap<u64, u64>` from L1 block number to the highest L2 block number derived in that epoch. When the L1 watcher reports a new finalized L1 block, the actor calls `L2Finalizer::try_finalize_next()`, which scans the map for all entries at or below the finalized L1 number, drains them, and returns the highest L2 block number. That number is forwarded to the engine as a `ProcessFinalizedL2BlockNumberRequest`.

## Sequencer Actor

The sequencer actor builds and seals L2 blocks. It polls cancellation first. While a seal step is pending, read-only admin queries are answered without replacing its future. A ready step takes priority over those reads. Mutating admin commands still use the normal command path. It does not start another seal until local insertion and gossip handoff have both completed.

The ticker fires every `rollup_config.block_time` seconds (default two seconds) and is wall-clock synchronized. After each successful seal the next seal target is provisionally scheduled for `UNIX_EPOCH + (sealed_block_timestamp + block_time) * 1s - last_seal_duration`. Here `last_seal_duration` measures only the Engine `getPayload` wait; conductor commit, gossip, and insertion happen afterward in the separate seal pipeline. Once insertion is acknowledged, that provisional target is replaced with the inserted parent's timestamp so an early next build is deferred until then. On-time and late builds remain immediately runnable; after the child build starts, its seal target is scheduled using the existing `last_seal_duration` adjustment.

The build-seal cycle works as follows. On each tick, if an inserted parent is queued and its timestamp has arrived, the sequencer starts the child build on that exact parent. If there is instead a payload handle from a previous `start_build_block` call, the sequencer calls `get_sealed_payload` to retrieve the finalized `BaseExecutionPayloadEnvelope` from the engine. If the unsafe head has advanced past the handle's parent, the stale build is discarded and a fresh build is started. If the seal succeeds, a `PayloadSealer` is constructed to drive commit and local insertion. The acknowledged inserted head is then queued as the next build parent.

The `PayloadSealer` commits the payload to the conductor when configured, then asks the engine to insert it and waits for the acknowledged head. After commit the actor polls one pending gossip send ahead of insertion. A full network queue delays that send, but not insertion or the stop response. The actor keeps the pending payload in order and does not start a new seal until the send completes. A closed queue is reported to the supervisor after local insertion finishes. Node shutdown cancels any send that is still pending. Shadow and isolated payloads skip commit and gossip.

Commit and insertion errors retry with exponential backoff from 10 ms to 50 ms. `stop_sequencer` waits for local insertion, except that it drops a seal when the conductor definitively refuses the commit and no earlier attempt may have succeeded. An ambiguous or interrupted attempt keeps the stop pending even if the conductor refuses a later retry.

Parallel to the seal pipeline, the `PayloadBuilder` drives the next block's preparation. `build()` reads the current unsafe head from the watch channel via `engine_client.get_unsafe_head()` and delegates to `build_on(parent)`. Inside `build_on`, the `L1OriginSelector` determines the next L1 epoch: it consults its cached current and next L1 origins, advances to the next epoch if the L2 timestamp has caught up, and respects `max_sequencer_drift` to decide when empty blocks must be produced because the next L1 block is unavailable. The origin selector is wrapped in `DelayedL1OriginSelectorProvider`, which gates block-number lookups to only return blocks at or below `l1_head - l1_conf_delay`. After origin selection, `StatefulAttributesBuilder::prepare_payload_attributes()` from `base-consensus-derive` produces the `BasePayloadAttributes`, the `PoolActivation` check determines whether to include transactions from the mempool or produce an empty block (recovery mode, sequencer drift, or upgrade activation blocks all force empty blocks), and `start_build_block()` sends a `BuildRequest` to the engine actor and returns the `PayloadId`.

The `RecoveryModeGuard` is an `Arc<AtomicBool>` shared between the sequencer actor and the payload builder. Setting recovery mode via the admin API writes to the atomic, and the builder reads it on every build attempt. When recovery mode is true, `PoolActivation::is_enabled()` returns false and empty blocks are produced.

## Network Actor

The network actor manages the libp2p gossipsub swarm and the discv5 discovery daemon. It exposes four inbound channels to the rest of the service. Other actors send payloads to `gossip_payload_tx` (capacity 256) when they want blocks propagated, send address updates to `signer` (capacity 16) when the unsafe block signer changes, send P2P RPC queries to `p2p_rpc` (capacity 1024), and send admin queries to `admin_rpc` (capacity 1024).

The `GossipTransport` trait abstracts the transport backend. The production implementation is `NetworkHandler`, which wraps a `GossipDriver<ConnectionGater>` (the libp2p swarm), a `Discv5Handler`, an `mpsc::Receiver<Enr>` from discovery, a `watch::Sender<Address>` for the signer broadcast, and optionally a `BlockSignerHandler`. The `NetworkHandler::publish()` method signs the payload, constructs a `NetworkPayloadEnvelope`, and publishes it to the correct gossipsub topic based on the payload timestamp relative to upgrade activation. `NetworkHandler::next_unsafe_block()` runs a `select!` that drains gossipsub events through `GossipDriver::handle_event()`, dials newly discovered peers from the ENR receiver, and periodically inspects peer scores to disconnect and ban peers below the configured ban threshold.

`NetworkBuilder::build()` produces a `NetworkDriver`. `NetworkDriver::start()` starts the libp2p swarm and fills a zero TCP port in the ENR with the bound port. It never copies the first listener IP into the ENR. Without a concrete advertised IP, the ENR starts with a specific listen IP or, on a wildcard bind, no IP until discv5 learns one from peers. The driver then starts discv5 and sets up the peer score interval before returning the `NetworkHandler`.

## L1 Watcher Actor

The L1 watcher actor is the service's source of truth for L1 chain state. It runs two concurrent streams: `head_stream` polls `eth_getBlockByNumber("latest")` every four seconds and `finalized_stream` polls `eth_getBlockByNumber("finalized")` at the interval configured in `L1Config`. Both streams are deduplicated — they only emit when the block changes.

On each new head, the watcher computes the confirmation-delayed block number as `head.number - verifier_l1_confs`. If the delayed number is reachable it fetches that block by number via `AlloyL1BlockFetcher::get_block()` and sends it to the derivation actor as a `ProcessL1HeadUpdateRequest`. It also broadcasts the real head through the `watch::Sender<Option<BlockInfo>>` and stores the real head number in the shared `Arc<AtomicU64>` so the `ConfDepthProvider` used by the derivation pipeline can gate its own L1 lookups. The derivation actor publishes the pipeline's L1 origin separately, and `optimism_syncStatus.current_l1` is served from that derivation-origin signal rather than from the raw L1 head.

Log fetching runs on the same head-update path. The watcher calls `AlloyL1BlockFetcher::get_logs()` with a filter for `SystemConfigLog` events from the rollup config's L1 system config address. If the logs contain a `SystemConfigUpdate::UnsafeBlockSigner` event it extracts the new signer address and sends it to the network actor via the `block_signer_sender` channel. The log fetch retries with exponential backoff from 50 ms up to 5 s until it succeeds or the node shuts down, so an L1 RPC outage pauses the watcher instead of stopping the node, and the watcher resumes within a few seconds of L1 recovering. While it waits, the watcher keeps publishing safe and finalized L1 blocks and holds the next head it sees. It abandons the current head only after L1 reports a different block at that height, meaning the head was reorged out and the RPC may never serve its logs. A canonical head is never skipped, because its logs may carry a signer update.

On each finalized block, the watcher sends the block directly to the derivation actor as a `ProcessFinalizedL1Block` without any confirmation delay.

The `L1WatcherQueryProcessor` runs as a separate actor that receives `L1WatcherQueries` from the RPC layer over an `mpsc::Receiver<L1WatcherQueries>` (capacity 1024). The two supported query types are `Config`, which returns the `RollupConfig`, and `L1State`, which assembles a point-in-time `L1State` struct from the derivation-origin `watch` channel and the latest, safe, and finalized L1 blocks published by the L1 watcher actor. Queries never call the L1 RPC, so `optimism_syncStatus` and `optimism_outputAtBlock` return the last known L1 state promptly even when L1 is unavailable.

## RPC Actor

The RPC actor wraps a `jsonrpsee` HTTP server and optionally a WebSocket server. It builds the server module set based on what was configured: `HealthzRpc` is always present, `P2pRpc` is included when a p2p channel sender is available, `AdminRpc` is included when a network admin channel sender is available, `RollupRpc` carries the engine RPC client and L1 watcher query client together with the `SafeDBReader`, `DevEngineRpc` is included in dev mode, and `WsRPC` is included when WebSocket is enabled.

`QueuedEngineRpcClient` implements the `EngineRpcClient` trait by sending `EngineRpcRequest` messages to the dedicated engine RPC queue and awaiting oneshot responses. Public RPC admission is bounded and fails fast with `ServerIsBusy` when the queue is full. The `EngineRpcProcessor` handles accepted queries concurrently behind the semaphore.

`QueuedSequencerAdminAPIClient` implements the `SequencerAdminAPIClient` trait by sending `SequencerAdminQuery` messages with oneshot response channels. The sequencer actor services these in the high-priority admin arm of its `select!` loop.

When `RpcBuilder::execution_forwarding_endpoint` is set, the `ExecutionForwarding` RPC middleware forwards every method the server does not serve to that HTTP endpoint of the execution client and returns its result or error as is.

The RPC actor monitors the server handle for unexpected stops. If the server stops before the cancellation token fires it can restart up to a configured number of times. After exhausting restarts it cancels the root token, which brings down the entire service.

## Channel Wiring Summary

The complete channel graph between actors is as follows. The L1 watcher actor writes new L1 heads and finalized L1 blocks to the derivation actor via `mpsc::Sender<DerivationActorRequest>` (capacity 1024). The L1 watcher actor also broadcasts the raw L1 head through `watch::Sender<Option<BlockInfo>>` to any subscribers (currently consumed by the sequencer's `ConfDepthProvider` indirectly via the shared atomic). The derivation actor writes derived attributes and finalized L2 block numbers to the engine actor via `mpsc::Sender<EngineActorRequest>` (capacity 1024). The engine actor notifies the derivation actor of safe-head updates and sync completion via `mpsc::Sender<DerivationActorRequest>` on the same channel (but from the opposite direction). The sequencer actor sends build requests, seal requests, get-payload requests, insert-unsafe requests, and reset requests to the engine actor via the same `mpsc::Sender<EngineActorRequest>`. The engine actor publishes the current unsafe head to the sequencer via `watch::Sender<L2BlockInfo>`. The network actor forwards inbound gossip payloads to the engine actor via `mpsc::Sender<EngineActorRequest>` through `QueuedNetworkEngineClient`. The sequencer actor sends payloads to gossip via `mpsc::Sender<BaseExecutionPayloadEnvelope>` (capacity 256) to the network actor's `publish_rx`. The L1 watcher actor sends signer address updates via `mpsc::Sender<Address>` (capacity 16) to the network actor's `signer` receiver. The RPC actor sends engine queries via `mpsc::Sender<EngineRpcRequest>` (capacity 1024) to the `EngineRpcProcessor` and sequencer admin queries via `mpsc::Sender<SequencerAdminQuery>` (capacity 1024). The RPC actor sends P2P RPC requests via `mpsc::Sender<P2pRpcRequest>` (capacity 1024) and network admin queries via `mpsc::Sender<NetworkAdminQuery>` (capacity 1024) to the network actor. The RPC actor sends `L1WatcherQueries` via `mpsc::Sender<L1WatcherQueries>` (capacity 1024) to the `L1WatcherQueryProcessor`.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
