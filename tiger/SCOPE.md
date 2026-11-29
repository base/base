# Tiger client scope

This document says what the tiger client, a Base execution client written without reth or revm,
does and does not do. The rule: tiger implements what a Base operator's follower or RPC node
(`base-reth-node` driven by `base-consensus`) actually runs, with the same results, and leaves
the rest out. "Same results" means the same blocks accepted and rejected, the same state roots,
receipts and headers, and the same JSON-RPC answers for the methods listed below.

The specification is the base/base code: `crates/common/evm2` and `crates/common/evm` for
execution, `crates/execution/consensus` for header and block rules, `crates/execution/payload`
for block building, `crates/execution/rpc` and reth for JSON-RPC, and `crates/consensus/engine`
for how the consensus node drives the execution layer.

## In scope

### Block execution, every Base fork from genesis

- Chains: Base mainnet (8453) and Base Sepolia (84532), plus a custom genesis file (devnets and
  the state fuzzer's synthetic chain).
- Forks Bedrock through Everest, decided by block number and timestamp exactly as on mainnet.
  Everest follows main's definition (its activation times are wired in when they land on main).
- EVM: evm2 with the Base spec mapping (`MERGE` .. `OSAKA`).
- Transactions: legacy, EIP-2930, EIP-1559, EIP-7702 (from Isthmus), deposits (`0x7e`, Regolith
  rules: mint, nonce, failed deposits, system-tx rejection), and from Everest Base transactions
  (`0x79`) with 2D nonces, EIP-8430 intrinsic gas and gas-limit billing. Blob transactions are
  rejected.
- Fees: L1 data fee (Bedrock, Ecotone, Fjord FastLZ), operator fee (Isthmus, Jovian scaling),
  fee vault distribution, Azul transaction gas limit cap.
- Block rules: deposit gas accounting, Jovian DA footprint (`blobGasUsed`), Isthmus
  withdrawals root (the `L2ToL1MessagePasser` storage root), Isthmus empty requests hash.
- System calls: EIP-4788 beacon roots (Ecotone), EIP-2935 history storage (Isthmus).
- Upgrade transitions done by the execution layer: the Canyon create2 deployer, the Denim
  `BaseTime` predeploy. (Ecotone/Fjord/Isthmus/Jovian upgrade transactions are deposits the
  consensus node puts in the block; they need nothing special.)
- Precompiles: the Ethereum set for each spec, RIP-7212 P256 (Fjord, repriced at Azul), the
  Granite/Isthmus/Jovian input caps, and the Base native precompiles: activation registry,
  B20 asset, stablecoin, factory and policy (Beryl, v2 at Cobalt, v3 at Denim), transaction
  context and nonce manager (Cobalt), and Everest's precompile changes (native nonce manager).

### Block validation and import (Engine API)

- Header checks against the parent from `crates/execution/consensus`: timestamps (Denim
  subsecond schedule), EIP-1559 base fee with Holocene/Jovian extra-data parameters and minimum
  base fee, extra data format, blob fields, requests hash, withdrawals, ommers, nonce.
- Post-execution checks: gas used, receipts root, bloom, state root, DA footprint, withdrawals
  root.
- Engine API on the auth port with JWT (HS256, ±60 s `iat`), over HTTP:
  `engine_newPayloadV2/V3/V4`, `engine_forkchoiceUpdatedV1/V2/V3` (V3 with null attributes at any
  timestamp), `engine_getPayloadV2/V3/V4/V5`, `engine_exchangeCapabilities`,
  `engine_getClientVersionV1`, `engine_getPayloadBodiesByHashV1/ByRangeV1`. Statuses as the
  consensus node expects them: `VALID`, `INVALID` with `latestValidHash`, `SYNCING` for an
  unknown parent, `ACCEPTED` for a valid side block, `-38002` for an invalid forkchoice state.
- The `eth_*` reads the consensus node makes on the auth port: `eth_getBlockByNumber`,
  `eth_getBlockByHash` (full transactions), `eth_getProof`, `eth_chainId`, `eth_blockNumber`.
- Payload building from attributes with `noTxPool` (the consensus node's consolidation fallback,
  and devnet sequencing): attribute transactions only, `gasLimit`, `eip1559Params`,
  `minBaseFee`, extra data encoding, payload id exactly as base-reth computes it, build once.

### State, persistence, reorgs

- base-reth's on-disk format, both ways: tiger opens an existing base-reth datadir or snapshot,
  and base-reth reads what tiger writes. MDBX tables and their encodings, static files (headers,
  transactions, receipts, senders, change sets), trie and hashed-state tables, history indices,
  and the metadata reth checks, matching base/reth at the root workspace's pin
  (`2b20e42de9c42b51ea0fb56599fda3c2f22640ef`). The reth code this needs (libmdbx bindings and C
  sources, table definitions, codecs, static-file format) is copied into tiger, never depended
  on; README.md records each copied file's source and upstream commit.
- Crash safety is tested, not assumed: an env-driven fault layer under the store's file I/O
  (torn writes, lost unsynced writes) for the fuzzer's reopen checks.
- Merkle Patricia trie with stored nodes, updated incrementally per block; the same trie code
  computes roots over a stateless witness (the adapter) and over the database (the node).
- Side blocks validated against any known parent; forkchoice to a different branch unwinds the
  persisted chain with change sets and applies the new branch; restarts reopen the same state.
- Persistence off the import path, as in base-reth's engine tree: a full node keeps validated
  canonical blocks in memory, merged into one in-memory state that reads check before the
  datadir, and a persistence thread commits them in batches (`--engine.persistence-threshold`,
  default 70, and `--engine.memory-block-buffer-target`, default 5) without holding the engine
  or chain lock; the Engine API waits once 160 blocks beyond the buffer target are unpersisted.
  A crash reopens at the last batch and the consensus node sends the rest again. A stateless
  node commits each canonical block at once (its proofs are fetched at the stored tip).
- History: state at any past block for `eth_call`, `eth_getBalance` and friends, and
  `eth_getProof` at past blocks (base-reth's default is an archive node; pruning is out).
  A datadir base-reth pruned (`--full`) opens as it is: tiger does not prune further and writes
  no senders segment where reth wrote none (`sender_recovery = "full"`; senders are recovered
  from signatures). Blocks below the first stored body and state below the history prune
  checkpoint answer reth's `4444 pruned history unavailable`, never a value.

### Ways to start a node

- **Genesis**, fed over the Engine API (devnets and the fuzz harness), from a built-in chain or
  a genesis file whose genesis block may have a nonzero number.
- **Existing database**: tiger's own datadir, or a base-reth datadir or snapshot (same format).
- **Stateless start** at a recent block with no state. For each block tiger fetches
  `debug_executionWitness` from a configured upstream base-reth RPC, verifies every node by hash
  against the parent state root (so the upstream can withhold data but not inject state),
  executes, checks the post-state root and receipts, and persists the witness nodes and the
  values the block touched. State fills in only this way, block by block: there is no background
  backfill to a complete state (snap is not supported on Base), so a stateless node keeps its
  upstream. The store holds a partial state with a record of which parts are known; a missing
  account, slot or node is a distinct outcome, never a silent zero. Execution treats it as an
  incomplete witness (refetch, then stop). RPC state reads (`eth_getBalance`, `getCode`,
  `getStorageAt`, `getTransactionCount`, `getProof`, `call`, `estimateGas`) that touch
  unknown state answer from a verified upstream `eth_getProof` at the same block (each proof
  checked against tiger's own state root) when one is configured, and otherwise return the
  "state not local" JSON-RPC error (see the JSON-RPC section). History, receipts and archive queries begin at the start
  block. A partial datadir is tiger-only.
- **Archive proofs before Denim**: no endpoint serves witnesses or proofs for Base mainnet before
  about block 57.11M (Denim), and none is coming. Pre-Denim eras are checked through synthetic
  pre-state built from traces (the fuzzer's `witness.root`), and a stateless start is only
  possible from Denim on.

### Networking and EL sync

Peer-to-peer sync as base-reth does it, so a node catches up much faster than through the
Engine API alone: node discovery (the protocol versions and Base identity base-reth uses),
RLPx, the eth wire protocol (status with Base's fork id, header, body and receipt download and
serving, and the transaction announcements the protocol requires, without a mempool), backfill
of a forkchoice to an unknown head, and execution of the downloaded blocks, as base-reth does
(pipeline backfill for gaps over 32 blocks, engine-tree downloads below). No snap sync: Base does
not support it, so tiger neither syncs state over snap nor serves it. Details: the "Networking and
EL sync" section below.

### JSON-RPC (HTTP on the RPC port)

The methods the RPC and state fuzzers compare, with base-reth's answers:

- `eth_`: `chainId`, `blockNumber`, `syncing`, `gasPrice`, `maxPriorityFeePerGas`,
  `blobBaseFee`, `feeHistory`, `getBlockByNumber/ByHash`, `getBlockReceipts`,
  `getBlockTransactionCountByNumber/ByHash`, `getUncleCountByBlockNumber/ByHash`,
  `getUncleByBlock*AndIndex`, `getTransactionByHash`, `getTransactionByBlock*AndIndex`,
  `getRawTransactionByHash`, `getRawTransactionByBlock*AndIndex`, `getTransactionReceipt`,
  `getTransactionBySenderAndNonce`, `getBalance`, `getCode`, `getStorageAt`,
  `getTransactionCount`, `getProof`, `call`, `estimateGas`, `createAccessList`, `simulateV1`,
  `getLogs`, `newFilter`, `newBlockFilter`, `getFilterChanges`, `getFilterLogs`,
  `uninstallFilter`, `config`, `sendRawTransaction` (forwarded to the sequencer).
- Everest: `eth_getTransactionCount` with a nonce key, `eth_call`/`eth_estimateGas` for Base
  transactions, `payer_getTerms`, `payer_sendTransaction` (forwarded).
- Base fields in responses: receipt `l1Fee`/`l1GasPrice`/`l1GasUsed`/scalars/operator fee
  fields/`daFootprintGasScalar`, deposit fields, Denim `timestampMs`.
- `debug_`: `getRawHeader`, `getRawBlock`, `getRawTransaction`, `getRawReceipts`, and
  `traceBlock`, `traceBlockByNumber/ByHash`, `traceTransaction`, `traceCall` (with state and
  block overrides and `txIndex`) and `traceCallMany` with every built-in geth tracer (the struct
  logger, `callTracer`, `prestateTracer`, `4byteTracer`, `noopTracer`, `flatCallTracer`,
  `muxTracer`).
- `trace_`: `block`, `transaction`, `get`, `filter` (at most 100 blocks apart, as base-reth),
  `call`, `callMany`, `rawTransaction`, `replayTransaction` and `replayBlockTransactions` (parity
  traces, `vmTrace` and `stateDiff`).
- `debug_executionWitness` and `debug_executionWitnessByBlockHash` (legacy mode) for the last
  `--rpc.witness-blocks` blocks imported (default 128, while `debug` is selected): the witness is
  built in the background from the keys each block's validation read (about 1 MB per mainnet
  block, so about 130 MB at the default). Older blocks are executed again on their parent's
  state, proven from the proofs history with `--proofs-history` (see below), otherwise from the
  datadir reverted to the parent as base-reth without it does: correct at any depth, slower the
  deeper.
- `net_version`, `web3_clientVersion`, `rpc_modules`.

### Proofs history (`--proofs-history`)

base-reth's proofs-history extension: every version of the trie nodes and hashed state over a
retention window (`--proofs-history.window`, default 6,480,000 blocks), so `eth_getProof` and
`debug_executionWitness` answer for past blocks without reverting the state. Tiger keeps it in
base-reth's RocksDB format (`--proofs-history.db=rocksdb`, the backend of Base's "Archive +
Proofs" snapshots) at `--proofs-history.storage-path`, so either client opens the other's
directory; base-reth's MDBX backend is refused. An empty directory is initialized from the
datadir's state, as base-reth's `proofs init`. As in base-reth: `eth_getProof` refuses more than
1,024 keys and answers -32603 `no state found for block number N` below the window, and
`debug_proofsSyncStatus` reports the window. Accepted difference: base-reth's history can lag
its head and then refuses the newest blocks; tiger's ends at the persisted tip and the blocks
above it, in memory, are proven from the node's state. Wipes of stored storage are not recorded,
as in base-reth (none can happen on Base since Cancun). The history never changes the datadir.
A reorg it cannot follow (one forking below its earliest block) clears it, and it answers `no
state found` until the next start; base-reth leaves such a history in place and refuses it while
its head is not canonical. Tiger-only, so that no reorg or crash keeps the node from starting:
opening initializes a history that does not end at the datadir tip (behind it, off its branch,
or starting above it) from the datadir's state at the tip, where base-reth needs an operator to
run `proofs init` again; base-reth's ExEx instead re-executes the blocks a lagging history
misses.

Tiger-only error: on a stateless node, a state read it cannot serve answers code **-32020**
with a message starting `state not local` (then `: ` and the detail). It means the state is not
in the partial datadir and no upstream is configured, the upstream call failed, or the upstream's
answer did not verify against tiger's state root; retrying later or against a full node can
succeed. base-reth never returns -32020, and a full node never does either.

### Differential testing

- `tiger diff-adapter`: the protocol in `etc/tools/diff-fuzz/PROTOCOL.md` (build, validate,
  systemConfig) and `TRIE_PROTOCOL.md` (trie), with optional coverage, so every fuzz mode can
  compare tiger with base-reth. Build and validate run on the node's own block execution and
  trie code; trie mode runs the node's trie over its own database.
- The node itself runs under the RPC and state fuzzers (`base-diff-fuzz rpc` / `state`).

## Networking and EL sync

What base-reth does, checked in base/base (`crates/execution/node/src/node.rs`,
`crates/common/chains/src/config.rs`) and reth at base/reth `2b20e42`, and what tiger does
(`net/`, crate `base-tiger-net`).

### base-reth

- **Discovery**: discv5 only, with protocol id `basev0` instead of `discv5`. discv4 is off
  unless `--rollup.discovery.v4`; DNS discovery is not used. The ENR carries the fork id under
  key `opel` as `[ForkId]`; discovered records with an `eth2` key (consensus nodes) are dropped.
- **Bootnodes**: `bootnodes.execution` in the chain config; mainnet and Sepolia list the same
  10 enodes (ports 30301 and 9200). The fork id keeps the chains apart.
- **Wire protocols**: RLPx with Snappy, eth/66 to eth/71 offered (tiger negotiates eth/69).
  Transaction gossip is off (`tx_gossip_disabled`), but announcements must still be accepted.
  Requests are served up to 1024 headers, bodies or receipts, with a 2 MiB soft size limit.
- **Sync**: base-reth does not snap sync. A forkchoice to an unknown head returns `SYNCING`.
  If the gap exceeds the backfill threshold (32 blocks), the staged pipeline backfills:
  headers downloaded in reverse from the target, then bodies, then execution and the other
  stages. Smaller gaps are downloaded block by block by the engine tree.
- **Snap**: no snap/1 server. snap/2 (EIP-8189) is served only with `--snap.v2`, which is off
  by default, and Base does not run it.
- `--dev` does not mine (the runner calls `.launch()`), so local tests drive blocks over the
  Engine API.

### Tiger

- discv5 with `basev0`, the `opel` fork id in its own ENR, FINDNODE lookups, and the `eth2`
  filter. No discv4, no DNS discovery.
- RLPx: EIP-8 ECIES handshake, frame codec, Snappy. Writes its own Snappy.
- eth/69 (eth/68 as fallback): Status with Base's fork id (EIP-2124 validation), headers,
  bodies and receipts both ways, with base-reth's serving limits. Transaction announcements are
  read and ignored; PooledTransactions requests get an empty answer.
- Peers: at most 100 outbound and 30 inbound, trusted peers always dialed and never banned,
  request timeouts, reputation, and a one-hour ban for invalid responses or another chain.
- Backfill: `headers_back` from a target hash, then `bodies` validated against the headers,
  spread over peers. The node's sync driver executes them, as base-reth's pipeline and engine
  tree do. State comes only from executing blocks (or, in a stateless start, from per-block
  witnesses); there is no background state download.
- Node flags (mapped onto `NetworkConfig`): `--port`, `--discovery.v5.port`,
  `--disable-discovery`, `--bootnodes`, `--trusted-peers`, max peer counts, `--p2p-secret-key`.

Left out: snap sync (client and server, any version), discv4, DNS discovery, eth/70 and eth/71,
transaction gossip, and NAT traversal (UPnP). The external IP comes from configuration.

## Left out

- **The mempool.** Peer transaction gossip is off on Base, and RPC nodes forward
  `eth_sendRawTransaction` to the sequencer. Tiger forwards and keeps no pool, so `txpool_*`
  answers as base-reth's empty pool does, and pending-block contents from local transactions and
  builder forwarding
  (`--enable-tx-forwarding`, `base_insertValidatedTransaction`) are out.
- **Sequencer-side building from a pool**, `miner_*`, flashblocks (removed from base/base).
- **Optional base-reth extensions**: metering (`base_meter*`), `debug_executePayload` of the
  proofs-history extension, shadow
  indexer, transaction event journal, upgrade-signal contract reading, validity
  (`base_sendRawTransactionValidity`), `base_transactionStatus` (proxied to the sequencer in
  base-reth; can be added as a proxy).
- **Transaction gossip** (off on Base) beyond what the eth protocol requires.
- **Pruning**, WebSocket and IPC transports, `eth_subscribe`, JS tracers, metrics.
- **Ethereum L1 behavior** that Base never activates (blob transactions, PoW, pre-merge rules).

### Out of scope RPC methods

base-reth serves these (except where noted); tiger answers -32601 "Method not found".

- **Go-runtime and geth-database internals** (`debug_gcStats`, `memStats`, `setGCPercent`,
  `freeOSMemory`, `chaindb*`, `dbAncient*`, `dbGet`, `setTrieFlushInterval`, `printBlock`,
  `seedHash`): stubs or geth storage details with no meaning for a Rust client's datadir.
- **Mining work** (`eth_getWork`, `submitWork`, `submitHashrate`): proof of work never runs on Base.
- **`debug_setHead`, `debug_standardTrace*ToFile`, the bad-block methods, `eth_callBundle`**:
  operator and searcher tools that write files or rewind the node, not read-only RPC.
- **Block access lists** (`eth_getBlockAccessListBy*`): nothing produces them before Glamsterdam.
- **Txpool mutation** (`admin_clearTxpool`, `txpool_dropTransaction`,
  `txpool_dropSenderTransactions`; base-reth serves only the first): tiger keeps no pool.
- **Peer bans** (`admin_ban`, `admin_unban`; base-reth serves neither): no ban list in tiger's
  network.
- **State dumps and introspection** (`debug_accountRange`, `accountAt`, `accountInfoAt`,
  `dumpBlock`, `intermediateRoots`, `stateRootWithUpdates`, `preimage`, `getAccessibleState`,
  `executePayload`): full-state walks or execution hooks no Base consumer calls.
- **Pending-pool and signing extras** (`eth_newPendingTransactionFilter`, `pendingTransactions`,
  `fillTransaction`, `getMultiProof`, `capabilities`, `baseFee`, `signTypedData`): pool, wallet
  or nonstandard queries with no use on a pool-less, keyless Base RPC node.

### Accepted differences

- **Free-form error text.** The wording of an Engine API `validationError` is out of scope: it
  is free-form text that no consensus client parses. `status` and `latestValidHash` must match
  base-reth, and every `INVALID` answer must carry a non-empty `validationError`. The same holds
  for other free-form error text whose JSON-RPC code and outcome already match base-reth's,
  unless a client relies on the text.

- **Witness `codes`.** `debug_executionWitness` codes compare as a set. base-reth may list one
  code twice; tiger lists each code once, since consumers key codes by hash. Tiger may also
  include the one-byte stub code `0xef` that base-reth leaves out (W7: evm2's block code cache
  hides which load it served), only when the witness is still sufficient both ways. Any other
  missing or extra code is a difference.

- **Sequencer failure messages.** When forwarding `eth_sendRawTransaction` or
  `base_transactionStatus` fails (the sequencer is unreachable, answers non-JSON or a non-2xx
  status without a JSON-RPC error, or returns a JSON-RPC error to `base_transactionStatus`),
  tiger answers with the same error codes as base-reth, but not the same messages: base-reth's
  come from alloy's and jsonrpsee's transport errors and Debug output.

- **`admin_*` peer-parameter errors.** base-reth parses enode URLs with the `url` crate; tiger
  keeps no such dependency and parses them itself (`node/src/rpc/admin.rs`). It gives
  base-reth's message for a missing scheme ("relative URL without a base"), a URL without
  `//`, an empty host, a host that is not an IP address, a missing or invalid port, a bad
  discovery port and a bad node id; other malformed URLs, and malformed ENRs, get different
  messages with the same code (-32602). `admin_peers` lists only the negotiated `eth/` version
  under `caps`. Static peers (`admin_addPeer`) keep the normal ban length, which reth shortens
  for them.

- **`debug_codeByHash` and base-reth's persistence timing.** base-reth finds code from its
  in-memory blocks up to the requested block and from its database, which holds the code of
  every persisted block, later ones included. Tiger answers any code it holds, as if every
  block were persisted, so it can answer code from a later block base-reth still holds in
  memory. The empty code (`0xc5d2…a470`) follows the same rule: a block carries it once it
  creates an account, and base-reth's storage v2 persists it with the block's other contracts,
  so tiger answers `0x` once any canonical block has created an account with empty code.
- **`movePrecompileToAddress` of a Base native precompile at a fixed address**
  (`eth_simulateV1`): base-reth moves it; tiger answers "account … is not a precompile". Moving
  a B-20 token does nothing on both, since base-reth's dynamic lookup keeps serving it.
- **A 7702 delegation on a precompile address** (fuzz finding R7). base-reth (revm) checks for a
  precompile at the call's original address first, so the precompile runs; tiger keeps evm2's
  behavior, which resolves the delegation first and runs the delegate's code, in every call path.
  No account can carry a delegation at a precompile address on chain, so only RPC state
  overrides (`eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`) reach it.
  Simulate findings 0acf85961b2c, 73ac127045ed, 7d8f0a3aa6ad and a288ae70320b are this case.
- **A CREATE onto an account that has storage but no code and nonce 0** (simulate finding
  3ae7155fe7fe), which only a state override can set up. base-reth (revm) reads every slot of an
  account created in the transaction as zero and wipes its storage on commit; evm2 keeps the
  existing slots, so gas and results can differ. No real Base chain can reach this state: an
  account with storage always has code or a nonce, and either makes the CREATE collide.
- **`trace_filter` from below the datadir's first block** (a non-zero genesis or first block):
  tiger traces the requested blocks it holds and skips the rest, while base-reth drops blocks
  inconsistently there, sometimes all of them.
- **A value transfer that overflows the recipient's balance** (fuzz finding R11). base-reth
  (revm) fails the transfer with `OverflowPayment`: a top-level call answers -32003 "EVM error:
  OverflowPayment", and an inner CALL fails. Tiger keeps evm2's `State::transfer`, which
  saturates the recipient's balance at 2^256−1 and succeeds. No real balance comes near 2^256,
  so only RPC state overrides (`eth_call`, `eth_estimateGas`, `eth_createAccessList`) reach it;
  matching base-reth would need a change to evm2.
- **A stateless node cannot wipe storage it does not hold** (fuzz finding S2). When a block
  deletes an account whose storage is not empty, a partial datadir cannot record the slots the
  wipe removes, so that block can never commit. The stateless node exits with `tiger: fatal:
  committing block … state not held locally: storage of … wiped by block …` and tells the
  operator to restart from a full datadir, instead of retrying (a full node is unaffected). On
  Base only a genesis allocation can be an empty account that holds storage (storage needs
  code, and EIP-6780, EIP-7610 and the nonce bump of a 7702 authorization rule out the other
  ways), and neither Base mainnet's genesis nor Base Sepolia's has one, so only synthetic chains
  reach it. Checked with `jq` over `crates/common/chains/res/genesis/base.json` (2,064
  allocations, 2,049 with storage) and `sepolia_base.json` (2,322 allocations, 2,049 with
  storage): no allocation in either holds storage without code.

## Dependencies

evm2 (with evm2-inspectors for the access-list inspector and the RPC tracers), alloy types, RLP and trie primitives, serde/serde_json
for JSON-RPC, and the engine-neutral base crates whose trees hold no reth or revm
(`base-common-consensus`, `-genesis`, `-l1-fees`, `-flz`, `-base-tx`, `-evm2`, `-rpc-types`,
`-rpc-types-engine`), small crypto crates for networking, and reth code copied (not depended
on) for the database format. No reth crate anywhere. No async runtime, HTTP framework or CLI
framework: tiger writes its own small HTTP server, JWT check, networking and argument parsing.
README.md lists every dependency with its reason.
