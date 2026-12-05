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
tip when the anchor snapshot is unchanged, factory `game_count` has not
decreased, and the cached tip game still resolves to the same address onchain.

For each next expected proposal block, it builds the deterministic game key
from canonical roots fetched from the rollup node, then calls
`DisputeGameFactory.games(game_type, root_claim, extra_data)`. It follows matching
games regardless of proposer, stopping at the first missing game, a block the
rollup node does not have yet, or before exceeding `finalized_head`.

The pipeline caches `{game_count, anchor, state, tip_lookup}` across ticks. On
each tick, recovery verifies `game_count`, the anchor snapshot, and that the
cached tip game still resolves to the same address onchain before resuming from
the cached tip, restarting from the anchor if an L1 reorg or anchor update
invalidated it. If recovery fails, the tick is skipped and retried on the next
one.
