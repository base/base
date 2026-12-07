# `base-proposer`

TEE-based output proposer for Base.

## Architecture

The proposer reads L2, rollup, and L1 state, requests a TEE-signed proposal,
verifies the output root locally, then submits through
`DisputeGameFactory.createWithInitData()` for onchain verification.

### Game Tracking and Parent Selection

`recover_latest_state()` walks forward from the anchor root read from
`AnchorStateRegistry`. The parent starts as the anchor game, or the registry
address as a sentinel when no anchor game exists. Recovery resumes from a cached
tip only after confirming the anchor snapshot still anchors the cached chain
(either unchanged or advanced along the verified chain) and the cached tip game
still resolves to the same proxy address in `DisputeGameFactory`.

For each next expected proposal block, it builds the deterministic game key
from canonical roots fetched from the rollup node, then calls
`DisputeGameFactory.games(game_type, root_claim, extra_data)`. It follows matching
games regardless of proposer, stopping at the first missing game, a block the
rollup node does not have yet, or before exceeding `finalized_head`.

The pipeline caches the anchor, the verified post-anchor game chain, and the
tip's lookup key in `ProofRecoveryCache` across ticks. Every tick reads the
current anchor snapshot and verifies any cached tip game directly via
`DisputeGameFactory.games()`. When `AnchorStateRegistry` advances along the
cached chain, recovery trims the prefix (or resets directly to the anchor if it
reached the cached tip) and resumes from the verified tip in O(1) RPCs. If the
anchor diverges from the cached chain or a pre-finality L1 reorg orphans or
replaces the cached tip, the cache is invalidated and recovery restarts from the
anchor. If a transient RPC error interrupts a multi-game walk mid-way, verified
progress is retained in the cache while returning an error so the next tick
resumes from the last verified game without acting on partial state. When the
verified tip has no further targets within `finalized_head`, the walk ends
without refetching intermediate output roots.
