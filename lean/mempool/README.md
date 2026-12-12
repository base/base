# Lean model of the mempool

This directory holds a naive Lean 4 model of the `base-mempool` pool state machine
(`crates/execution/mempool`), proofs of its main invariants, and the model as a JSON process.
`Mempool/Model.lean` recomputes every derived value from a flat list of transactions, on lanes
that are account nonce sequences, nonce channels (whose next nonce is a storage word) or one-time
ids. A transaction holds its encoding and 480 bytes per predicate condition, at least one per
predicate, as in `Facts::new`.

Funding counts only the charges of transactions with no nonce gap ahead of them in their lane
(`contiguous`), as the pool does. The proofs, 23 theorems listed in `AxiomCheck.lean`, by file:

- `Mempool/Invariants.lean`: lane order, one transaction per replay slot, budgets within
  limits, eviction of strictly lower transactions only, and that a refusal changes nothing.
- `Mempool/Promise.lean`: an admitted newcomer gets the standing eviction compared against, and
  an eviction takes the rest of the victim's lane with it.
- `Mempool/MinTip.lean`: a pool-full refusal's min tip is a lower bound on what admits.
- `Mempool/Liveness.lean`: a newcomer that passes the checks is held when a victim below it,
  outside its lane, frees enough room and is within reach of the scan.
- `Mempool/Meaning.lean`: a predicate's conditions hold exactly when the predicate as signed
  holds, an expired condition never holds again, and no condition on a growing value is an
  equality.
- `Mempool/Ready.lean`: the Ready transactions charging an account fit its balance together, a
  lane's Ready transactions sit at consecutive nonces from its next nonce, and a woken
  transaction comes after its lane's earlier ones.
- `Mempool/Fresh.lean`: after any inputs, no pooled transaction has a consumed account nonce or
  nonce channel position, or an expired condition.
- `Mempool/Gapped.lean`: after any inputs, a transaction behind a nonce gap never waits for
  funds, and every other transaction waits for funds exactly as it would without it, so a
  gapped transaction never holds the balance of an account it charges.
- `Mempool/Conservation.lean`: nothing leaves the pool silently, since after every input the
  hashes held and the hashes reported removed are those held before and the newcomer added, and
  a wakeable transaction filed under its first unmet condition misses no wake, since every state
  where its conditions hold flips that condition. A rewind reports no transaction as included.
- `Mempool/ActorProofs.lean`, on the model of the pool actor in `Mempool/Actor.lean`: a sync to
  a new head loses no transaction without a trace (each is pooled, queued for a recheck, kept by
  a block of the ring, aged past the ring's depth, or removed for good by a rewind, never as an
  inclusion), and a lost walk queues all of them for a recheck. A build's wakes are consistent
  with its view: after any messages, a transaction a wake of that build returns has its earlier
  lane members in the view, up to replacements on the same replay slot, each standing above it.

`Mempool/Actor.lean` models `crates/execution/mempool-actor` as a pure, sequential state
machine: the pool, the ring of its last 65 blocks, the read table's head, sequence and wake index,
and the rechecks it hands to the workers, driven by chain changes, builds, reports, submissions
(with the read table's fast path) and rechecked batches. The proofs quantify over every message
sequence, which covers every order the mailbox's priorities and the workers' timing produce.

`Main.lean` answers one JSON input per line, and `crates/execution/mempool/tests/lean_model.rs`
drives the Rust pool and this model through the same random inputs and compares them. Some
inputs sit at the edges of the values the model covers: fees around and above the rank clamp
(`2^120`) and at the `u128` limit, where a replacement's fee bump saturates as in the pool, a gas
limit of one, and a nonce one below the largest. `U256` and `u64` saturation stays out of the
model. A second command, `flips`, answers which conditions change truth between two values of
their key, by definition, which the test compares with `Thresholds::flips` on fields at the
edges of the word and values at the edges of fields.
`./check.sh` builds everything, rejects `sorry` and non-standard axioms, replays the proofs
with `leanchecker`, runs that differential test, and runs `mutants.sh`: mutants of the model
that the test's random cases must tell apart from the Rust pool, or that must break a proof, so
the reach of both stays measured. It needs `lake` (via elan) and `cargo`.

`crates/execution/mempool-actor/tests/lean_actor.rs` starts a real mempool with one check
worker on a test chain and drives it and the actor model through the same random runs: signed
submissions, resubmissions on the fast path, blocks, reorgs, lost walks, rechecks checked at a
head the pool left, builds and reports. After each step it compares verdicts, build views, the
wakes of the last view, the read table (`get`, `by_sender`, `page`, `len`, `head`), and the
actor's own audit. `mutants-actor.sh` measures it, and the actor proofs, with mutants of
`Mempool/Actor.lean`. The same file pins what the model leaves out: a check made stale by a
moving head, a check that panics, and a node that panics serving state, which stops the pool.
