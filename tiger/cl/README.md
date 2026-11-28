# base-tiger-cl

The tiger consensus layer (CL): a Base consensus node embedded in the `tiger` binary, so one
process is a complete Base node. It derives the safe chain from L1 (calldata and blobs), follows
unsafe blocks over the Base mainnet libp2p gossip network, serves the node RPC methods
(`optimism_syncStatus`, `optimism_outputAtBlock`, `optimism_rollupConfig`, ...), and drives
tiger's execution layer in-process through the `Engine` trait, with no HTTP or JWT on that path.
Its behavior is base-consensus's (base/base `crates/consensus/*`, `bin/consensus`).

The node package (`base-tiger`) depends on this crate and implements `Engine` for its `Node`;
this crate never depends on the node package.
