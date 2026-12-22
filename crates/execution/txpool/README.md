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
to have verified it. It also revalidates forwarded block-number validity bounds
against the builder's own next block target, rejecting already-expired bounds
before pool admission. The default 60-second upper window is enforced at raw
ingress when a canonical header exists; a builder applies no upper window.
Plain transactions need no extra signature.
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
drop pending validity transactions.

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
pending validity transaction stays queued in reth until the nonce gap closes.
`best_transactions` merges the three stores by priority but never yields a
sender's nonce `n + 1` before `n`: a validity head continuing a standard run waits
until the merge has yielded the transaction before it. Only the builder's parking
snapshot (`best_transactions_with_attributes_and_parking`) bridges standard
transactions queued right behind a validity run and releases them once that run
has been yielded. When those descendants are in the builder's pool, a
predicate-delayed validity head does not keep them out of the same block after
the builder has evaluated its predicates. Plain `best_transactions` snapshots,
which forwarding readers use, leave those queued runs out: a forwarding node
cannot evaluate validity predicates, so its full reads do not yield the run or
resend it on every standard resend window. Forwarded standard descendants behind
an unevaluated validity head therefore wait until canonical state promotes them
or the head is replaced, so they cannot join the head's block, unless they
reached the builder another way: direct builder ingress, or an announcement
queued while they were pending before a cross-store replacement. Such an
announcement can still forward a transaction once after it is demoted; later
plain snapshots omit it. The lanes that straddle stores are indexed incrementally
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

### Resubmitting a removed validity transaction

The pool remembers the hash of a validity transaction that the chain or the node operator removed
from the validity pool: one that a block mined, one that a canonical state change invalidated, one
removed explicitly, and every validity transaction flushed after a reorg or a gap in the
canonical-state feed (`InvalidationCause`). Dropping a transaction on its own (expiry, replacement,
capacity eviction) does not make the pool remember it.

The pool also records validity transactions it still holds when a canonical update does not
directly follow the last block the pool saw: the update advances the chain by several blocks at
once, or by one block onto a parent the pool did not see. It records each of them as possibly
mined by the blocks it did not see and keeps it in the pool. One that was not mined and later
leaves the pool, including by expiry, replacement or capacity eviction, stays remembered, and its
resubmission follows the rules below. The pool forgets it once finality has reached both the
update's last block and the transaction's validity bound. If that block turns out not to be
canonical, the hash has no such time limit, like one remembered after a feed gap.

While a hash is remembered, the identical transaction is readmitted only when its sender signed
the predicates it carries:

- **Sender-signed predicates.** The resubmission is readmitted, subject to the usual validation.
  A client that signs its predicates (see "Signed validity predicates" above) can resend the same
  transaction and sidecar after a flush and needs nothing else.
- **Unsigned predicates.** The resubmission is refused with `validity transaction resubmission
  requires a sender signature`, whatever `--validity-signature-mode` is set to. The sender has to
  sign the predicates, or sign a new transaction.
- **No predicates.** The resubmission is refused with `validity transaction resubmission
  refused`.

A transaction the validity pool still holds is not a resubmission. Sending it again reports that
it is already imported, whether or not the pool also remembers its hash.

`ValidityReadmissionGuard` holds the hashes in memory, in capped tiers; a full tier demotes or
evicts its oldest entries. A hash is forgotten once its mined block is final, or once finality
reaches the transaction's validity bound. Hashes remembered after a feed gap have no such time
limit, because the pool cannot tell which of them the skipped blocks mined: they stay until they
are seen mined or their tier's cap evicts them.

### Dormant, eligible and ready validity transactions

The validity pool is built to hold millions of validity transactions while a build costs what
changed and what it includes, not the pool size. Every validity transaction that could execute
next (a nonce-free transaction, or the root of a lane anchored at canonical state) is in one of
three states relative to the dormancy tip, the block the pool's knowledge refers to:

- **dormant**: known to fail a predicate on the tip, indexed by the state location blocking it;
- **eligible**: known to satisfy every predicate on the tip at the next height, indexed by every
  location its predicates read;
- **unknown**: neither yet, queued for the classifier.

Builds see eligible and unknown transactions through the ready index and dormant ones only when
something may satisfy them again. The build loop still checks every predicate before inclusion:
an eligible transaction is taken without re-evaluating its predicates only when the block has
not written any location they read.

- **One tip-scoped index.** `begin_dormancy_build` hands at most one build at a time a
  `DormancyBuild`, the owning build. Its snapshot leaves out dormant transactions with the rest
  of their lane. It still walks the lanes that share a nonce space with a standard store to
  collect the standard transactions bridged behind them; that cost for mixed lanes is a known
  gap. Every other snapshot offers them: a build started while another owns the index, a build
  before the Denim network upgrade, a build at a base fee the pool has not seen, and RPC and
  forwarding readers. Pending and queued counts and lane events do not change.
- **Ready index.** The owning build's snapshot walks the validity pool's ready runs from a
  persistent priority index (`ReadyIndex`), so taking it costs nothing per transaction. Heads
  are placed by the pool's base fee in an uncapped tier keyed by bid and a capped tier keyed by
  fee cap, which orders `max_fee - base_fee`. A base fee change moves only the heads whose tier
  it changes while they can pay it, so the keys stay exact priorities. A head the base fee
  prices out stays put: the uncapped tier is split by fee cap band, and the walk leaves out
  bands, and heads, below the base fee, so a base fee swinging across a fee cap many heads share
  moves none of them. Each tier is split into gas buckets, and the walk drops buckets the
  block's remaining gas cannot fit, and fee caps below the base fee.
- **Classification.** A classifier thread (`spawn_validity_classifier`) evaluates unknown
  transactions on the tip in parallel and marks them dormant or eligible
  (`ValidityClassification`). Each tip move starts a classification generation; eligible
  transactions watching a location the move changed, or whose block-number bound it crosses,
  return to unknown. Results computed on an earlier tip are checked against the moves since
  before they apply. The classifier takes the pool's write lock in short holds, and only while
  no build owns the index.
- **Park.** A transaction still parked on a failed predicate when the owning build stops
  selecting becomes dormant when the build seals, under that predicate, and the sealed block
  becomes the tip. The seal applies on its own thread after the payload is ready; the next
  build, canonical advances and classifier batches wait for it.
- **Wake.** Waking never mutates the pool inside a build. A commit in the owning build offers the
  dormant transactions whose blocking location it wrote; each joins the build at its priority
  once nothing outranks it, and the rest of its lane, as the pool holds it then, is read when it
  commits. The writes made before selection, the block height, the sealed block's writes and
  canonical advances put what they may satisfy on a pending list. The owning build offers
  pending transactions the same way, and the classifier makes them ready in the background.
  Parking a pending transaction again, on a predicate it fails on the tip, takes it off the
  list.
- **Ordered offer.** A burst can leave hundreds of thousands pending, which a build would
  otherwise order on its own path. Once a build seals, the classifier orders the pending list
  at the next block's base fee, which the builder computes from the sealed block as the pool
  will once it is canonical (`WokenOffer`). The next build on that tip, base fee and priority
  epoch (which moves with any sender's tip backing) offers it and what was woken since, read
  from a log of pending wakes, and leaves out each root that stopped being pending or was
  offered already as it reaches it. The offer's heaps order only their best roots
  (`TopHeap`), and its roots are freed off the build's path.
- **One validity clock.** A build has one time budget for its work on validity transactions,
  `predicate_eval_hard_cutoff`, kept by a `ValidityClock` that the builder, its snapshot and the
  dormancy index share. Whatever does the work charges it: the snapshot charges the validity
  transactions it pulls from the pool, including the ones it sets aside for a predecessor in
  another store, and the woken transactions it moves into the build; the builder charges
  evaluating and parking them; and every wake is charged, starting with the wakes at build start.
  Work is charged once it is done and loops read the clock between batches, so a build overruns
  the budget by at most the piece of work or the batch that spends it, and by what the wakes at
  build start take beyond their share, described below. Once the clock is spent the snapshot
  pulls no more validity transactions, offers none, classified or woken ones included, and wakes
  no dormant one, so what is left in the pool costs the build nothing. Standard transactions are
  still offered, except one sequenced behind a validity transaction in its own lane, which waits
  with it for the next build. That includes a standard transaction behind a validity transaction
  that is already mined but still pooled; this is a known gap.
- **Wakes during a build are best-effort.** A commit wake stops when the clock allows no more, and
  a build with a spent clock skips it. The wakes at build start, which put what the height and
  the writes made before selection may satisfy on the pending list and then offer the pending
  list, are charged at most half of the time left. They run in batches of 64 and start no batch
  once that half has passed, so selection keeps the rest however many transactions are released
  at once. The time they take beyond their half, collecting the released transactions and
  finishing the batch in progress, is not charged. A build with no budget offers no pending wake.
  Nothing records a skipped or shortened wake.
- **Settle at seal.** A seal puts on the pending list every dormant transaction the sealed block's
  height or its net writes may satisfy, whether or not the build reached it, before it makes the
  build's parks dormant. Each entry left read no location the block changed, so it still fails on
  the new tip. A transaction satisfied after the clock was spent is therefore offered to the next
  build, one block late, and never stays dormant. The settlement is not charged to the clock; its
  duration and the number of transactions it added to the pending list are recorded.
- **Follow the canonical chain.** The canonical-state feed moves the tip along each committed
  segment or reorg (`DormancyAdvance`), with the values every changed account and slot has on
  the old and new tip. Dormant transactions whose blocking predicate those values can flip are
  woken; the rest still fail on the new tip because nothing they read changed. A reorg to a
  lower height also wakes transactions blocked on a block number they must differ from. An
  advance that does not start at the tip is ignored. While a build owns the index the advance
  still applies, and that build's seal then leaves its own parks ready.
- **Discard.** Every dormant transaction becomes ready again when a build starts on a parent
  other than the tip. Such a build first waits up to `DORMANCY_TIP_WAIT` for the feed to move the
  tip there, since reth sends a block's canonical state change before it starts the build on it.
  An abandoned build and a reorg onto the tip keep the index.
- **Removal.** Removing, replacing, evicting or mining a dormant transaction, or anything else
  that changes its lane's root, drops it from the index.

`txpool.validity.dormant_transactions` gauges the index, `txpool.validity.dormancy_pending_wakes`
the pending list, `txpool.validity.dormancy_discards` counts discards of a non-empty index,
`txpool.validity.dormancy_advances{outcome}` counts canonical moves, and
`txpool.validity.dormancy_tip_waits{outcome}` counts builds that waited for the tip. For each seal
that found the index non-empty, `txpool.validity.dormancy_settle_seconds` records how long it spent
settling it and `txpool.validity.dormancy_settle_wakes` how many transactions it added to the
pending list. The builder's
`validity_predicate_evaluations_total{outcome="classified"}` counts candidates taken on their
classification, and `validity_classification_checks_total{result}` the sample of those it evaluates
anyway; any `failed` is a wrong classification.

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
