# Lean model of the mempool

This directory holds naive Lean 4 models of four parts of the new mempool, proofs of their main
invariants, and the models as a JSON process: the pool state machine (`base-mempool`,
`crates/execution/mempool`), the pool actor (`crates/execution/mempool-actor`), the builder's pick
from the mempool (`MempoolSelection`, `crates/execution/payload/src/mempool.rs`) and the
stateless ingress (`crates/execution/mempool-ingress`).
`Mempool/Pool.lean` recomputes every derived value from a flat list of transactions, on lanes
that are account nonce sequences, nonce channels (whose next nonce is a storage word) or one-time
ids. A transaction holds its encoding and 480 bytes per predicate condition, at least one per
predicate, as in `Facts::new`.

A transaction reserves funds only when its lane through that nonce has no gap, all fixed
block conditions hold, and each charge fits its account on its own. State predicates can still
become true during execution. A transaction without a gap must cover its own cost on top of
prior reservations. `AxiomCheck.lean` checks the main theorems below.

- `Mempool/Pool/Invariants.lean`: lane order, one transaction per replay slot, budgets within
  limits, no account charged by more transactions than its cap, eviction of strictly lower
  transactions only, and that a refusal changes nothing. `rank_eq_prefix_min` shows that the
  two cached fee terms give the same rank at any base fee as pricing each transaction in the
  lane prefix separately and taking the minimum.
- `Mempool/Pool/Promise.lean`: an admitted newcomer gets the standing eviction compared against, and
  an eviction takes the rest of the victim's lane with it.
- `Mempool/Pool/MinCoinbasePayment.lean`: a pool-full refusal's minimum coinbase payment per gas is a lower bound on what admits.
- `Mempool/Pool/Liveness.lean`: a newcomer that passes the checks is held when a victim below it,
  outside its lane or later in it for a Ready newcomer, frees enough room and is within reach
  of the scan. `EvictionCases` checks that a freed suffix costs no further steps and that a
  gap filler pays for each still-held successor even across budgets.
- The admission theorems of `Promise.lean`, `MinCoinbasePayment.lean` and `Liveness.lean` (`admit_promise`,
  `evict_closed`, `pool_full_minCoinbasePaymentPerGas` and `admit_liveness`) take a newcomer checked at the pool's
  head (`stale := false`). An admission checked at a head the pool left is covered by the
  differential test only.
- `Mempool/Pool/Meaning.lean`: a predicate's conditions hold exactly when the submitted predicate
  holds, an expired condition never holds again, and no condition on a growing value is an
  equality.
- `Mempool/Pool/Ready.lean`: the Ready transactions charging an account fit its balance together, a
  lane's Ready transactions sit at consecutive nonces from its next nonce, and a woken
  transaction comes after its lane's earlier ones.
- `Mempool/Pool/Fresh.lean`: after any inputs, no pooled transaction has a consumed account nonce or
  nonce channel position, or an expired condition.
- `Mempool/Pool/Gapped.lean`: after any inputs, a transaction behind a nonce gap never waits for
  funds, and every other transaction waits for funds exactly as it would without it, so a
  gapped transaction never holds the balance of an account it charges.
- `Mempool/Pool/Conservation.lean`: nothing leaves the pool silently, since after every input the
  hashes held and the hashes reported removed are those held before and the newcomer added, and
  a wakeable transaction filed under an unmet condition misses no wake, since every state where
  its conditions hold flips that condition. That the pool files the first unmet one is checked by
  the differential test, not proved. A rewind reports no transaction as included.
- `Mempool/Actor/Proofs.lean`, on the model of the pool actor in `Mempool/Actor.lean`: a sync reaches the target
  and preserves parent links in the ring. A sync loses no transaction without a trace (each is pooled, queued for a recheck, kept by
  a block of the ring, aged past the ring's depth or trimmed past `retainCap`, or removed for
  good by a block rewound or applied, never as an inclusion), and a lost walk queues all of them
  for a recheck. A build's wakes are consistent with its view: after any messages, a transaction
  a wake of that build returns has its earlier lane members in the view, up to replacements on
  the same replay slot, each standing above it. A view lists its Ready transactions best first.
  `view_successors_iff` characterizes the view's successors after a wakeable head: no missing nonce,
  every intervening transaction funded and waiting at most on state predicates. This covers
  the actor's offer, not the builder's subsequent execution. In addition,
  the actor indexes a Parked lane head waiting only on state predicates (`wake_eligible`),
  the ring holds between one and 65 blocks, the included transactions it keeps hold at most
  `retainCap` bytes (`ring_retained_bounded`), a report from a build on a parent the pool left
  changes nothing, and a batch checked at a head the pool left goes back to the check queue
  whole. At the current head, the actor submits every successful recheck to admission once,
  in the order observed by the driver. Every submission gets one verdict per transaction, even in a batch mixing fast-path
  hits, check refusals and pool admissions (`submit_verdicts`).
- `Mempool/Selection/Proofs.lean`, on the model of the builder's pick in
  `Mempool/Selection.lean`: a pop returns the best eligible candidate without losing or duplicating
  any others. It returns none exactly when no eligible candidate remains. A skipped lane stays out. A
  write queues only records its key's condition flips to true, set by the view's sequence, no
  record is queued twice, a chain of writes that makes a filed condition true queues its record
  when the read table is at the view's parent (with `wake_complete`, a wakeable transaction
  whose conditions hold at the end of the block is woken once unless its lane is skipped), each
  lane comes out in nonce order, and a key the block did not write holds its parent value, so
  `explains_evm_failure` explains every funds or nonce failure an earlier write caused and
  `conditions_hold` reads the block's state exactly.
- `Mempool/Ingress/Proofs.lean`, on the model of the ingress in `Mempool/Ingress.lean`: a verdict
  never changes once given, a leader's verdict is the one at the item's place in the answer of a
  replica that may lead and answered as the leader, a refusal at the ingress touches no replica,
  a shadow builder never holds a reply, leads or gives a verdict, a submission is unknown with no
  leader exactly when no replica holds its reply sender, outboxes count their bytes exactly and
  deliver in order at most once, a replica that missed something has its gap flag set or in
  flight in a call started after the miss, and reads go to a replica that may lead, answered as
  the leader and has not failed since, a target that other replicas' answers and failures leave
  in place. A batch has at most `MAX_BATCH_TXS` items and its call stays within
  `MAX_MESSAGE_BYTES` unless it is a single item (`split_bounded`). Two bounded liveness theorems: a waiting submission resolves within a bounded number
  of completed calls of the replicas holding it, and a replica that owes the gap flag delivers it
  in at most two successful calls.

`Mempool/Actor.lean` models `crates/execution/mempool-actor` as a pure, sequential state
machine: the pool, the ring of its last 65 blocks with the transactions each included, trimmed
from the oldest to the pool's two budgets as `Actor::retain` does, the read table's
head, sequence and wake index, and the rechecks it hands to the workers, driven by chain
changes, builds (at the builder's timestamp and base fee), reports, submissions (with the read
table's fast path) and rechecked batches. The actor splits rechecks into jobs of up to 100 transactions.
The model allows any outstanding job to finish next. The proofs cover message order at the actor,
not thread scheduling or progress of the workers.

`Mempool/Selection.lean` models the initial merge of Ready transactions and records woken
from the pool's index. Each record leaves that index at most once per build. A predicate that
fails at selection can put the transaction back on a different condition inside the build.
The first-offer model does not cover those retries.

`Mempool/Selection/Eligibility.lean` checks the retry policy against a full scan. A candidate
waits on one failing condition. Once it changes to true, the next check starts over and either
accepts the candidate or records the first condition that still fails. For any sequence of
writes and checks, the answers match evaluating all predicates, regardless of their order
(`answers_eq_oracle`, `answers_perm`). If all conditions hold the candidate cannot still be
blocked (`available`). A new build starting with any sound index answers as a fresh scan would
(`rebuild_indep`). Only retained transaction effects count, and no check observes half a batch
(`Commit.run_exact`, `Commit.excluded_inert`).

`Mempool/Selection/Lane.lean` independently models one account lane. Inclusions are strictly
ordered but can have gaps (`lane_order`). Only an eligible head with a kept verdict is included
(`inclusion_iff`); its commit advances the nonce even on a kept revert. A self-authorization can
consume additional nonces in that same commit (`self_authorized_skip`). Another transaction
can raise the nonce by one or more, e.g. via EIP-7702 authorizations, even if the head is never
offered and its conditions stay false. Only that external batch takes effect, without including
any superseded candidate (`external_effect`). The new head is checked against the resulting
values (`next_available`, `external_jump`). Rejection does not advance the lane (`rejected_inert`).
Verdicts and committed effects are inputs. This proves neither Rust correspondence nor heap progress.

`Mempool/Ingress.lean` models the ingress one step at a time: each replica's outbox bounded in
bytes, its batches split as `ReplicaTask::batch` splits them (at most `MAX_BATCH_TXS` items, and
the call within `MAX_MESSAGE_BYTES` counting `CALL_BYTES` and a comma per extra item), its one call
in flight, its gap flag, pings only once the outbox is empty, the read target with its compare and
swap, and each submission's reply senders and verdict. A fanout to every replica is one atomic
step, and the proved invariants hold per replica and per submission.

`Main.lean` answers one JSON input per line, and `crates/execution/mempool/tests/lean_model.rs`
drives the Rust pool and this model through the same random inputs and compares them. Some
inputs sit at the edges of the values the model covers: fees around and above the rank clamp
(`2^120`) and at the `u128` limit, where a replacement's fee bump saturates as in the pool, a gas
limit of one, and a nonce one below the largest. `U256` and `u64` saturation stays out of the
model. A second command, `flips`, answers which conditions change truth between two values of
their key, by definition, which the test compares with `Thresholds::flips` on fields at the
edges of the word and values at the edges of fields. The test also rebuilds the wake index from
each input's `Effects::wake` changes alone and compares it with the pool's full index.
The pool and actor tests compare refusal details too: the two nonces, expiry source (including
submitted predicate index), account and balance shortfall, both replacement fee floors, the
account limit and the optional minimum coinbase payment per gas. The actor distinguishes check refusals
from pool refusals and checks the tightest block bound and its predicate index.
`crates/execution/mempool-actor/tests/lean_actor.rs` starts a real mempool with one check
worker on a test chain and drives it and the actor model through the same random runs: signed
submissions, resubmissions on the fast path, blocks, reorgs, lost walks, rechecks checked at a
head the pool left, builds at the parent's base fee or another, and reports. Its pool budgets
set a retain cap of 7,400 bytes, the pool's two budgets, which random runs rarely pass before a
reorg, so the pinned run `actor_matches_lean_model_past_the_retain_cap` includes two blocks past
it: the ring trims one, and a lost walk reaches the trimmed block. After each step it compares
verdicts, build views, the wakes of the last view, the read table (`get`, `by_sender`, `page`,
`len`, `head`), and the actor's own audit. For the actor driver's account nonce lanes the view
comparison includes successor keys, hashes, standings and unmet masks. A pinned run enlarges
the pool to exercise a Ready prefix, a wakeable head and successors cut off first by a nonce
gap, then by a funding shortfall once the gap is filled.
The same file pins what the model leaves out: a check
made stale by a moving head, a check panic and a failed read in a batch with a successful
submission, and a node that panics serving state, which stops the pool. These give `Failed`,
not `Refused`, when the actor cannot decide. Its `check_queue_fairness_and_purge` property test
checks the queue against a model of its own: submissions and rechecks in order, a submission and
a recheck in turn while both wait, the submissions of callers that stopped waiting dropped by the
next submission, and nothing after `stop`.

`crates/execution/payload/tests/mempool_selection.rs` runs its oracle cases through the
selection model too (`selection_matches_lean_model`): the model gets the view, the block's base
fee (one of two, so woken standings cross between the flat and squeezed bands), and the actor's wake records, those of a
lane submitted after the view included, set past the view's sequence. Then it gets every write,
skip and pop, and every `explains_evm_failure` and `conditions_hold` question, and the test
compares each answer with the real selection's. A second set of traces exercises retries in
Rust. It checks each predicate decision against Lean and compares the next executable transaction
with a full scan, including predecessor constraints. These tests run without a time cutoff.

`crates/execution/mempool-ingress/tests/lean_ingress.rs` starts an ingress on mock replicas,
JSON-RPC servers that hand every call to the test and answer what it scripts, and drives it and
the ingress model through random runs of signed submissions, refusals by the check, answers (as
the leader or not, with too many verdicts, or an error) and forwarded reads. After each step it
compares every batch and its gap flag, every verdict, the read target and where reads go.
The model tracks the leader's `held`, `refused` or `failed` answer with an opaque tag for each
error. The test checks the full forwarded code, message and data. A `failed` verdict and a
missing leader reply both give an unknown result, but with distinct reasons.
On one thread the runs are deterministic: a test metrics recorder signals each call's end via
`ingress.batch_seconds`. Batches stay far below `MAX_MESSAGE_BYTES` there, so the byte limit of a
call is proved (`split_bounded`) but not tested. Two pinned runs, checked against the model too,
cover a failed ping that carries the gap flag and a submission whose wait times out.

## Mutants

`mutants-pool.sh` (30 mutants of `Mempool/Pool.lean`), `mutants-actor.sh` (15 mutants of
`Mempool/Actor.lean`), `mutants-selection.sh` (6 mutants of `Mempool/Selection.lean`) and
`mutants-ingress.sh` (6 mutants of `Mempool/Ingress.lean`) each change one rule of a model. Every mutant must still build as a model. A
`test` mutant must be told apart from the Rust code by the random cases of its differential test,
a `proof` mutant must break a proof, and a `both` mutant must do both, so the reach of the tests
and of the proofs stays measured. `mutants-lib.sh` builds each Rust test binary once, gives each
mutant its own copy of the project with the real model's build, so that only what the mutated file
reaches is rebuilt, runs each mutant's tests side by side until the first failure, and runs
`MUTANT_JOBS` mutants at once (3 by default, within the memory of a laptop or a CI runner). The
tests of `mutants-actor.sh` are the random cases of `actor_matches_lean_model` and the pinned runs
for the retain cap and for successors, and those of `mutants-ingress.sh` the random
cases of `ingress_matches_lean_model` and the pinned failed ping of
`ingress_matches_lean_model_ping`, since their filters name both. The results print in list order,
and the run fails if any mutant survives or cannot be measured.

## Beyond the models

Three property tests in the workspace suite check the code around the pool against oracles of
their own, with no model:

- `crates/execution/payload/tests/mempool_selection.rs` drives the builder's pick from the
  mempool (`MempoolSelection`) on a real mempool and random blocks against a naive oracle that
  keeps the whole state and rescans every pooled transaction on each write. It checks every pop,
  the conditions read on the block's state, nonce order within a lane with a woken transaction
  after its earlier lane members, skipped lanes, accounts created and destroyed in one
  transaction, keys moved back and forth, wakes never served past the view's sequence, and that
  `explains_evm_failure` explains every funds or nonce failure an earlier write of the block
  caused and nothing else, at two base fees. The same cases also drive the selection model,
  above.
- `crates/execution/mempool-check/tests/evm_agreement.rs` runs the check and the real Base EVM
  (the builder's block executor) on random signed transactions of every poolable type over
  random states. A transaction the check accepts and that is Ready in the next block is never
  rejected by the EVM, and at the funds rule's edge Ethereum costs agree with the EVM to the wei.
  With a fixed upgrade and policy, persistent rules (such as a consumed nonce) keep the
  transaction out on canonical extensions, stateless refusals are the same on any state, and
  corresponding EVM rejections agree. This is a property of those rules, not a prediction
  in the check's verdict. Head and block times carry millisecond parts, the block's written
  to the `BaseTime` predeploy as its metadata deposit would, and an executor error that is not
  a validation error fails the test. One
  boundary is left out on purpose: above `2^128` wei, a balance no account holds, revm rejects
  a transaction whose gas limit times max fee overflows a `u128`, which the check,
  saturating, would accept from an account holding `U256::MAX`.
- `crates/execution/mempool-check/tests/panic_freedom.rs` calls `Check::shape` and
  `Check::check`, with no `catch_unwind`, on arbitrary bytes, mutated valid encodings, extreme
  predicates, policies, heads and states.

## Running it

`./check.sh` builds the models, rejects `sorry` and non-standard axioms, and replays the
proofs with `leanchecker`. It runs the differential tests, the Rust properties for the actor,
selection and transaction checks, and the mutant scripts. The CI job
`.depot/workflows/lean-mempool.yml` runs the same command. It requires `lake` (via elan) and `cargo`.

## Not covered

The lane order proof starts from an actor build at the view's base fee. It uses one later
wake index for all keys. Rust reads each key on its first write, so the proof does not cover
reads of different keys across multiple index updates. The actor differential test uses
Ethereum transactions at Isthmus. A separate Rust test checks verdict positions with two
workers, a fast-path hit and a head change while one job is still running.

`crates/execution/mempool-reth`, the thin adapter whose `RethBlock::convert` turns a block reth
executed into the block the pool follows, is not modeled or tested here, nor is the ingress's own
JSON-RPC server (`server.rs`). The check's agreement with the EVM leaves out balances of `2^128`
wei and more, where revm rejects a payment that overflows a `u128`
(`OverflowPaymentInTransaction`). Saturation of 256-bit words and process restarts stay outside the Lean
models, and the wake effect stream is checked against the full index by the pool's differential
test only. The actor's differential test runs one check worker, while its
proofs allow batches to finish out of order. The ingress's differential runs never ping and never time
out, which two pinned runs cover, and its proofs take a fanout to every replica as one step.
