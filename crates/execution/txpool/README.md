# `base-execution-txpool`

Transaction pool for Base.

## Overview

Extends Reth's transaction pool with Base-specific validation and ordering for the Base node.
`BaseTransactionValidator` enforces L1 data fee checks and Base-specific validity rules.
`BaseOrdering` and `TimestampOrdering` provide customizable transaction prioritization strategies.
Also includes a `BuilderApiImpl` for builder-specific pool management.

### Pluggable builder wire format

`ValidatedTransaction<E>` is the payload of `base_insertValidatedTransaction`, the endpoint mempool
nodes use to forward transactions to a builder. `E` carries additional wire fields and defaults to
`NoExtensions`, which encodes to exactly the same bytes as a struct without the field at all — so
the default is wire-compatible in both directions with peers that predate the parameter.
`SendRawTransactionValidityOptions` is the user-facing form of the predicates, the second
parameter of `base_sendRawTransactionValidity`, shared by every server of that method.

Downstream node builds substitute their own payload by implementing
`ValidatedTransactionExtensions<T>`, then registering the generic monomorphizations:

```rust,ignore
use base_execution_txpool::{
    BuilderApiImpl, BuilderApiServer, DEFAULT_MAX_VALIDITY_PREDICATES, ExtensionError,
    ValidatedTransactionExtensions,
};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct MyExtensions {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    my_field: Option<u64>,
}

impl ValidatedTransactionExtensions<MyPooledTx> for MyExtensions {
    fn extract(tx: &ValidPoolTransaction<MyPooledTx>) -> Self { /* ... */ }
    fn apply(self, tx: MyPooledTx) -> Result<MyPooledTx, ExtensionError> { /* ... */ }
}

// Builder (ingress) side, in place of the stock `BuilderApiExtension`:
let api = BuilderApiImpl::<_, MyExtensions>::with_extensions(pool, true, DEFAULT_MAX_VALIDITY_PREDICATES);
modules.merge_configured(api.into_rpc())?;

// Mempool (egress) forwarding is provided by `base-tx-forwarding`.
```

Extension payloads must serialize as a JSON map (a braced struct, not a unit struct) and must avoid
`u128`/`i128` fields, which `serde_json` cannot represent through `#[serde(flatten)]`.

### The new mempool on the builder RPC

`BuilderApiImpl::with_mempool` takes the new mempool (`base-mempool-actor`) in its mode. In
`Shadow` this pool still answers every insert, and a `ShadowBatch` submits the same
transactions to the mempool on a task of its own, so an insert never waits on it, and counts
each pair of answers in `ShadowMetrics::shadow_verdicts` (`mempool_shadow_verdicts`): the
answer of this pool (`accepted`, which includes one it already held, or `rejected`) and the
mempool's (`held`, `not_now`, `final`). What the RPC's own checks refuse (decoding,
extensions, signature policy) reaches neither pool, so the mempool does not get it either. In `On` the mempool answers instead: `null`
for a transaction it holds, a duplicate included, otherwise an error with its reason; metering,
transaction events and metrics stay as they are. `ValidatedTransactionExtensions::mempool_validity`
gives the mempool the predicates and signature a payload carries.

`base_insertValidatedTransactionsV2(txs, gap)` answers only in `On`, with an `InsertResponse`:
`leader`, whether this copy's sequencer leads as the leadership probe last read it
(`with_leader`), and one `WireVerdict` per transaction, `{"status": "held"}`, or `notNow` or
`final` with its `reason`. What the RPC's own checks refuse is `final`. It waits for room in
the mempool's checks instead of answering busy, so its caller's requests in flight are the
back-pressure. An empty batch answers only `leader`. In `Off` and `Shadow` it answers `-32002`:
this pool has no verdict classes. `gap: true` says the caller lost transactions for this copy
since its last delivered batch; the copy then asks for a reload of its peers' pools
(`Mempool::ask_reload`), and so it does when it answers a transaction `notNow` for a reason of
its own (busy, a failed state read, a head that kept moving), which no caller resends to a copy
that does not lead.

`base_mempoolSnapshot(after, limit)` serves a page of the mempool, in `Shadow` and `On`, once
it is loaded (`Mempool::is_loaded`), to a starting copy that loads it: the transactions of the
senders above `after`, by sender, each sender's in admission order, as
`ValidatedTransaction<TransactionValidity>` (`TransactionValidity::from(&Validity)` is the
inverse of `mempool_validity`), whole senders until at least `limit` transactions (at most
`MAX_SNAPSHOT_PAGE`) or `MAX_SNAPSHOT_PAGE_BYTES` of encodings (far below the cap reth
puts on a response), and `next`, where the next page starts. Off or not loaded yet, it answers
`-32002`, so a starting copy never loads another starting one, itself included. It hands out
the whole pool: this API must only be reachable by the other copies and their forwarders.

In `On` this pool is closed: `BaseTransactionValidator::with_closed` refuses every transaction
with `BaseTxPoolError::Closed`, "this node's transaction pool is closed; it builds from base-mempool", so a
transaction sent straight to the node is never left in a pool that does not build.

### Signed validity predicates

`TransactionValidity` carries off-chain predicates separately from the signed Ethereum
transaction. The transaction signature alone does **not** authorize those predicates.
Anyone holding the raw transaction can otherwise add a state predicate that delays
inclusion until their front-run has changed a pool's reserves. This can aid a sandwich
within the user's on-chain slippage limit; it does not change their signed calldata.

Use the shared `--validity-signature-mode off|verify-if-present|required` option
on forwarding ingress nodes and builders. It defaults to `off`: unsigned and signed
predicates are accepted without signature verification. Supplied signatures, even invalid
ones, are preserved for forwarding; malformed wire encodings and invalid predicate
parameters are still rejected. On builders the mode covers both
`base_sendRawTransactionValidity` and `base_insertValidatedTransaction`.

In `off` mode, nodes accept signed clients during rollout, but do not authenticate them.
Deploy `verify-if-present` to **every** ingress and builder so raw ingress verifies supplied signatures
while continuing to accept unsigned predicates. Migrate wallets and load clients to
signing, observe signed/unsigned admission counters, then switch the fleet to `required`.
At raw ingress, `required` rejects any non-empty predicate batch without valid sender
authorization. Builder insertion checks signature presence only and trusts the forwarder
to have verified it. Plain transactions need no extra signature.
Query nodes proxy sidecars unchanged and leave policy to the upstream sequencer.

**Off and optional verification modes are compatibility stages, not sandwich protection.**
As long as unsigned predicates are accepted, an intermediary can remove a
signature and submit different unsigned predicates. Do not claim protection
until **every forwarding ingress node** and each builder's raw ingress runs `required`,
each builder's insert policy requires signatures, and `base_insertValidatedTransaction`
is reachable only by trusted forwarders. A `required` builder alone is not protection:
an `off` forwarder can pass through a dummy signature and modified predicates, which
the builder's presence-only check will accept. Mixed-mode deployments are rollout
stages, not an authorization guarantee.

#### Wallet signing contract

Sign the EIP-712 digest returned by `ValidityAuthorization::signing_hash` using
`eth_signTypedData_v4` (not `personal_sign`). Submit the signature as
`validity_signature` alongside `validity` in the RPC options or builder payload.
It uses Alloy's signature JSON object (`r`, `s`, and `yParity` hex quantities).
The domain is `{ name: "Base Transaction Validity", version: "1", chainId }`;
`chainId` is the transaction's chain ID. There is no verifying contract.

```text
ValidityPredicate(uint8 kind,uint8 operator,address account,uint256 slot,uint256 mask,uint256 value)
ValidityAuthorization(bytes32 transactionHash,ValidityPredicate[] validity)
```

`transactionHash` hashes the complete signed EIP-2718 transaction envelope.
`kind` is balance = 0, storage = 1, block number = 2, flashblock index = 3, nonce = 4.
Flashblock-index predicates still decode but are rejected at ingress: Base no longer
builds flashblocks.
`operator` is `<` = 0, `<=` = 1, `=` = 2, `!=` = 3, `>` = 4, `>=` = 5.
Balance and nonce predicates use `account`; storage uses `account`, `slot`, and `mask`.
Nonce predicates read the account's protocol nonce, not a Base transaction channel nonce.
Unused fields are zero; omitted storage masks become `U256::MAX`.
`ValidityPredicateKind` and `ValidityOperator` define these explicit wire IDs.
All fields participate in each predicate's EIP-712 struct hash. Sort the typed
predicates by their struct hashes in ascending byte order before signing;
`ValidityAuthorization::canonical_predicates` builds this wallet-facing array.
Retain duplicates. Conjunction permutations produce the same digest; adding,
removing, or changing a predicate changes it. Evaluation uses its independent
cheap-first ordering and does not affect the signing contract.

Raw ingress reuses the recovered envelope sender to verify sidecar signatures
and rejects high-s signatures. Only sender-address secp256k1
authorization is supported; contract wallets without that key cannot use
signed sidecars. Deposits and unprotected legacy transactions
have no chain-bound signing domain and cannot authorize signed predicates.
Shadow-only predicate injection is incompatible with signature enforcement.
Predicates remain builder-side metadata, not on-chain consensus rules: a holder
can still strip the entire sidecar and submit the underlying plain transaction.
This feature prevents unauthorized predicate attachment, not all sandwich attacks.

`ValidityAuthorization::validate_recovered` reuses the sender already recovered at raw
ingress, including the builder's own `base_sendRawTransactionValidity` endpoint.
`base_insertValidatedTransaction` trusts forwarding mempool nodes to verify signatures
and only checks the local mode against signature presence. It does not recover either
the envelope sender or the sidecar signer again; restrict this endpoint to trusted forwarders.
Generic extension attachment does not take a validity-specific mode or enforce signature policy.
`with_validity(TransactionValidity)` attaches the sidecar without signature verification.
Raw ingress calls `validate_recovered` before attachment; the trusted builder insert
path attaches directly, then checks the local signature-presence policy.

`txpool.validity_signature.rejected{site,reason}` records bounded rejection reasons
at `ingress` and `builder`, independently of generic extension errors.
`txpool.validity_signature.accepted{site,signature}` separates signed and unsigned
sidecars to help operators assess migration readiness. RPC signature errors carry
the same stable rejection reason in their `data` field.

### Validity pool

`BaseTransactionPool` keeps three stores behind one `TransactionPool` surface:
the reth `Pool` for standard transactions, the Base transaction sidecar for finite
2D-nonce channels and nonce-free transactions, and a validity pool for every
transaction that carries validity predicates (conditional transactions), whatever
its envelope type. Validity transactions rest in the pool until a predicate on hot
state flips or their block deadline passes, so the validity pool has
its own count, size and per-sender caps and evicts only among validity
transactions. A burst of conditional transactions therefore cannot push standard
user transactions out of reth's pending subpool, and reth's own eviction cannot
drop resting validity transactions.

Delegation and validity predicates do not mix. The validator rejects a
transaction with validity predicates that is an EIP-7702 transaction, carries a
Base transaction delegation entry, or comes from a delegated sender, and a state diff that
changes an account's code drops that account's validity transactions. The
validity pool therefore never needs reth's in-flight limits for delegated
accounts and pending authorizations, which apply only inside reth. A Base transaction
delegation always uses the protocol nonce, so it lands in reth, which counts its
sender as a pending authority, as for an EIP-7702 authorization.

`PoolStore::of` picks the store. A nonce slot `(sender, nonce key, nonce)`, or a
nonce-free replay id, is held by at most one store at a time: a newcomer bound for
another store replaces the incumbent under the usual price-bump rule and the
incumbent's listeners see `Replaced`. Account semantics span the stores: a
validity transaction right behind reth's or the sidecar's pending run is pending
(`LaneCursor::next_nonce` follows that run), while a standard transaction behind a
resting validity transaction stays queued in reth until the nonce gap closes.
`best_transactions` merges the three stores by priority but never yields a
sender's nonce `n + 1` before `n`: a validity head continuing a standard run waits
until the merge has yielded the transaction before it, and standard transactions
queued right behind a validity run are released by the merge once that run has
been yielded, so a predicate-delayed transaction does not keep its descendants out
of the same block. The lanes that straddle stores are indexed incrementally
(`TwoDNoncePool::lanes_ahead_of_state`, `shared_lanes_pending_end`), so building
the iterator costs those lanes plus each store's own snapshot, not the pool sizes;
`benches/best_transactions.rs` measures it on a large pool.

Capacity defaults to reth's pending subpool limit (`--txpool.pending-max-count`,
`--txpool.pending-max-size`, `--txpool.max-account-slots`) and is overridable with
`--rollup.validity-pool-max-count`, `--rollup.validity-pool-max-size` (megabytes)
and `--rollup.validity-pool-max-account-slots`; see `ValidityPoolLimits`.
Occupancy is published as `txpool.validity.pool_transactions` and
`txpool.validity.pool_bytes`, evictions as `txpool.validity.evicted`, and
replacements that crossed a store boundary as
`txpool.validity.cross_store_replaced{direction}`.

A transaction the full pool discards on insert is rejected with reth's bare capacity error. A
submitter that wants to know why marks the transaction with
`BasePooledTransaction::with_pool_full_diagnosis`, as raw validity ingress does: the pool then
works out the fee that would have admitted the transaction or the blocker no fee of its own can
lift, and returns it as a `ValidityPoolFullReason` inside the pool error
(`ValidityPoolFullReason::from_pool_error`). The diagnosis re-derives the eviction order without
mutating the pool, walking only the transactions the newcomer would have to displace. It runs
after the insert has notified its listeners and released the node-wide admission lock, under a read
guard downgraded from the insert's write guard: the pool state it explains cannot change underneath
it, readers such as the builder's best-transactions snapshot are not blocked, and other admissions
and pool maintenance wait only if they need to write the validity pool. Those writers still wait for
it, which is why raw ingress enables it only on nodes that do not build blocks. Builder inserts never opt in and pay nothing
for it. `benches/validity_pool_full.rs` measures a rejection with and without it, and what a
concurrent reader pays while rejections are diagnosed.

### Dormant validity transactions

The native block builder parks a validity transaction whose predicate fails. Rather than offer
it to every later build, the validity pool keeps it dormant: out of the builder's
best-transactions snapshot until a write or a block height can satisfy it, so a build costs the
ready transactions, not the waiting ones. The build loop still evaluates every predicate before
inclusion; dormancy only decides what the build sees.

This applies under `--rollup.validity-dormancy pool`. The default, `resting`, keeps the native
builder's own resting set, which carries parked transactions between the blocks it builds, and the
pool never hands out its index. A `pool` build that does not get the index, because another build
owns it, carries the resting set as under `resting`. The resting set is removed once `pool` is
rolled out.

- **One tip-scoped index.** The validity pool keeps one predicate index of dormant transactions,
  keyed by the state location that blocks each, and a tip: the last block this node sealed.
  Every dormant transaction fails its predicate on top of the tip. Only a nonce-free transaction
  or the root of a lane anchored at canonical state can be dormant.
- **Only the owning build skips them.** `begin_dormancy_build` hands at most one build at a time a
  `DormancyBuild`. That build's snapshot leaves out dormant nonce-free transactions and every lane
  whose root is dormant, with the rest of the lane, without walking them. It still walks the
  lanes that share a nonce space with a standard store, dormant ones included, to collect the
  standard transactions bridged behind them; that cost for mixed lanes is a known gap. Every other
  snapshot offers them: a build started while another owns the index, a build before the Denim
  network upgrade, and RPC and forwarding readers. Pending and queued counts and lane events do
  not change.
- **Park.** A transaction still parked on a failed predicate when the owning build stops
  selecting becomes dormant when the build seals, under that predicate, and the sealed block
  becomes the tip.
- **Wake by state.** A commit in the owning build wakes the dormant transactions whose blocking
  location it wrote; each rejoins the running build at its priority, followed by the rest of its
  lane as the pool holds it then, including successors admitted or replaced after the build's
  snapshot. The writes made before selection (system calls, deposits) wake at build start.
- **Wake by block number.** A block-number blocker wakes at the first block that satisfies it.
- **Discard.** Every dormant transaction becomes ready again when a build starts on a parent other
  than the tip, when the owning build ends without sealing, and on a reorg or a canonical block at
  or past the tip's height that is not the tip. A reorg onto the tip keeps the index. A discard
  while a build owns the index only forgets the tip: that build still wakes what it left out, and
  its seal makes its own parks dormant, not what it carried from before the discard.
- **Removal.** Removing, replacing, evicting or mining a dormant transaction, or anything else
  that changes its lane's root, drops it from the index.

`txpool.validity.dormant_transactions` gauges the index after each seal or discard, and
`txpool.validity.dormancy_discards` counts discards of a non-empty index.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-execution-txpool = { workspace = true }
```

```rust,ignore
use base_execution_txpool::{BaseOrdering, BaseTransactionPool, BaseTransactionValidator};

let pool = Pool::new(
    BaseTransactionValidator::new(client, evm),
    BaseOrdering::default(),
    config,
);
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
