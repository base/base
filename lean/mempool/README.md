# Lean model of the mempool

This directory holds a naive Lean 4 model of the `base-mempool` pool state machine
(`crates/execution/mempool`), proofs of its main invariants, and the model as a JSON process.
`Mempool/Pool.lean` recomputes every derived value from a flat list of transactions, on lanes
that are account nonce sequences, nonce channels (whose next nonce is a storage word) or one-time
ids. A transaction holds its encoding and 480 bytes per predicate condition, at least one per
predicate, as in `Facts::new`.

Funding counts only the charges of transactions with no nonce gap ahead of them in their lane
(`contiguous`), as the pool does. The proofs, 36 theorems listed in `AxiomCheck.lean`, by file:

- `Mempool/Pool/Invariants.lean`: lane order, one transaction per replay slot, budgets within
  limits, no account charged by more transactions than its cap, eviction of strictly lower
  transactions only, and that a refusal changes nothing.
- `Mempool/Pool/Promise.lean`: an admitted newcomer gets the standing eviction compared against, and
  an eviction takes the rest of the victim's lane with it.
- `Mempool/Pool/MinTip.lean`: a pool-full refusal's min tip is a lower bound on what admits.
- `Mempool/Pool/Liveness.lean`: a newcomer that passes the checks is held when a victim below it,
  outside its lane, frees enough room and is within reach of the scan.
- `Mempool/Pool/Meaning.lean`: a predicate's conditions hold exactly when the predicate as signed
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
- `Mempool/Actor/Proofs.lean`, on the model of the pool actor in `Mempool/Actor.lean`: a sync to
  a new head loses no transaction without a trace (each is pooled, queued for a recheck, kept by
  a block of the ring, aged past the ring's depth, or removed for good by a rewind, never as an
  inclusion), and a lost walk queues all of them for a recheck. A build's wakes are consistent
  with its view: after any messages, a transaction a wake of that build returns has its earlier
  lane members in the view, up to replacements on the same replay slot, each standing above it.
  A view lists its Ready transactions best first, the ring holds between one and 65 blocks, a
  report from a build on a parent the pool left changes nothing, and a batch checked at a head
  the pool left goes back to the check queue whole.
- `Mempool/Selection/Proofs.lean`, on the model of the builder's pick in
  `Mempool/Selection.lean`: a pop returns the best candidate left, a skipped lane stays out, a
  write queues only records its key's condition flips to true, set by the view's sequence, no
  record is queued twice, a chain of writes that makes a filed condition true queues its record
  when the read table is at the view's parent (with `wake_complete`, a wakeable transaction
  whose conditions hold at the end of the block is woken once unless its lane is skipped), each
  lane comes out in nonce order, and a key the block did not write holds its parent value, so
  `explains_evm_failure` explains every funds or nonce failure an earlier write caused and
  `conditions_hold` reads the block's state exactly.

`Mempool/Actor.lean` models `crates/execution/mempool-actor` as a pure, sequential state
machine: the pool, the ring of its last 65 blocks, the read table's head, sequence and wake index,
and the rechecks it hands to the workers, driven by chain changes, builds, reports, submissions
(with the read table's fast path) and rechecked batches. The proofs quantify over every message
sequence, which covers every order the mailbox's priorities and the workers' timing produce.

`Mempool/Selection.lean` models `MempoolSelection` (`crates/execution/payload/src/mempool.rs`)
line for line: the view's Ready transactions merged with the woken ones by standing, at the
block's base fee, lanes skipped lazily, each key's records copied on its first write and
consumed as they wake, and the keys written read by `explains_evm_failure` and
`conditions_hold`. The EVM is left out: a write is a key with its old and new values.

`Main.lean` answers one JSON input per line, and `crates/execution/mempool/tests/lean_model.rs`
drives the Rust pool and this model through the same random inputs and compares them. Some
inputs sit at the edges of the values the model covers: fees around and above the rank clamp
(`2^120`) and at the `u128` limit, where a replacement's fee bump saturates as in the pool, a gas
limit of one, and a nonce one below the largest. `U256` and `u64` saturation stays out of the
model. A second command, `flips`, answers which conditions change truth between two values of
their key, by definition, which the test compares with `Thresholds::flips` on fields at the
edges of the word and values at the edges of fields.
`crates/execution/mempool-actor/tests/lean_actor.rs` starts a real mempool with one check
worker on a test chain and drives it and the actor model through the same random runs: signed
submissions, resubmissions on the fast path, blocks, reorgs, lost walks, rechecks checked at a
head the pool left, builds and reports. After each step it compares verdicts, build views, the
wakes of the last view, the read table (`get`, `by_sender`, `page`, `len`, `head`), and the
actor's own audit. The same file pins what the model leaves out: a check made stale by a moving
head, a check that panics, and a node that panics serving state, which stops the pool.
`crates/execution/payload/tests/mempool_selection.rs` runs its oracle cases through the
selection model too (`selection_matches_lean_model`): the model gets the view, the block's base
fee (one of two, on either side of a fee cap band), and the actor's wake records, those of a
lane submitted after the view included, set past the view's sequence. Then it gets every write,
skip and pop, and every `explains_evm_failure` and `conditions_hold` question, and the test
compares each answer with the real selection's.

## Mutants

`mutants-pool.sh` (30 mutants of `Mempool/Pool.lean`), `mutants-actor.sh` (6 mutants of
`Mempool/Actor.lean`) and `mutants-selection.sh` (5 mutants of `Mempool/Selection.lean`) each
change one rule of a model. A `test` mutant must be told apart from
the Rust code by the random cases of its differential test, a `proof` mutant must break a
proof, and a `both` mutant must do both, so the reach of the tests and of the proofs stays
measured. `mutants-lib.sh` builds each Rust test binary once, gives each mutant its own copy of
the project with the real model's build, so that only what the mutated file reaches is rebuilt,
runs each mutant's tests side by side until the first failure, and runs `MUTANT_JOBS` mutants at
once (3 by default, within the memory of a laptop or a CI runner). The results print in list
order, and the run fails if any mutant survives or cannot be measured.

## Beyond the models

Two property tests in the workspace suite check the code around the pool against oracles of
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
  refused by the EVM, and at the funds rule's edge Ethereum costs agree with the EVM to the wei.
  A final refusal stays final on every canonical extension of the chain, a refusal from the
  stateless rules is the same on any state, and the EVM refuses what an EVM rule refuses. One
  boundary is left out on purpose: above `2^128` wei, a balance no account holds, revm refuses
  for good a transaction whose gas limit times fee cap overflows a `u128`, which the check,
  saturating, would accept from an account holding `U256::MAX`.
- `crates/execution/mempool-check/tests/panic_freedom.rs` calls `Check::shape` and
  `Check::check`, with no `catch_unwind`, on arbitrary bytes, mutated valid encodings, extreme
  predicates, policies, heads and states.

## Running it

`./check.sh` builds everything, rejects `sorry` and non-standard axioms, replays the proofs of
all 14 modules with `leanchecker`, runs the three differential tests, and runs the three mutant
scripts.
It needs `lake` (via elan) and `cargo`, and takes about four and a half minutes on a 10-core
laptop once the Rust tests are built. The CI job `.depot/workflows/lean-mempool.yml` runs it,
then the three property tests above, on every change to the pool, the actor, the check, the
builder's selection, the EVM, the models, the manifests or the toolchain.

## Not covered

The ingress (`crates/execution/mempool-ingress`), its HTTP surface and its gap, leader and
verdict state machine, are not modeled or tested here. Neither is `RethBlock::convert` in
`crates/execution/mempool-reth`, which turns a block reth executed into the block the pool
follows. Saturation of 256-bit words, restart and the wake effect stream stay outside the Lean
models, and the actor's differential test runs one check worker, while its proofs cover every
order of messages.
