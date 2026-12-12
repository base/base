#!/usr/bin/env bash
# Measures the reach of the actor's differential test and of its proofs. Each mutant of the actor
# model below changes one rule the actor implements. A `test` mutant must be told apart from the
# real actor by the random runs of `crates/execution/mempool-actor/tests/lean_actor.rs`: one that
# survives means the runs no longer reach that rule. A `proof` mutant must break a proof, and a
# `both` mutant must do both. Run by check.sh after the model passes, in
# parallel (see mutants-lib.sh).
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Actor.lean that must
# occur exactly once, and its replacement.
mutants=(
  both "wakes ignore the view's sequence"
  "r.cond.key == k && decide (r.setSeq ≤ seq) && !r.cond.holds old"
  "r.cond.key == k && !r.cond.holds old"
  test "a report from a parent the pool left is filed"
  "if p != A.head || (rejected.isEmpty && falseWakes.isEmpty) then (A, .none) else"
  "if rejected.isEmpty && falseWakes.isEmpty then (A, .none) else"
  both "a rewind forgets what the abandoned block removed"
  "({ A with rechecks := A.rechecks ++ abandoned.removed }, dropped)"
  "(A, dropped)"
  both "a lost walk keeps the ring"
  "    let A := { A with rechecks := A.rechecks ++ A.ring.flatMap Applied.removed, ring := [] }
    let (A, _, _) := A.absorb target.hash [.resync target.world]
    ({ A with ring := [⟨target, []⟩] }, {})"
  "    let (A, _, _) := A.absorb target.hash [.resync target.world]
    ({ A with ring := A.ring ++ [⟨target, []⟩] }, {})"
  test "the view's sequence is read before the build's environment is recorded"
  "let v : View := ⟨A.head, A.seq, A.s.world.env, readyList A.s⟩"
  "let v : View := ⟨A.head, A0.seq, A.s.world.env, readyList A.s⟩"
  test "a batch checked at a head the pool left is dropped"
  "({ A with inflight := rest ++ [batch] }, .passed [])"
  "({ A with inflight := rest }, .passed [])"
)

model=Actor.lean
crate=base-mempool-actor
test=lean_actor
filter=actor_matches_lean_model
cases=128
work=.lake/mutants-actor
source ./mutants-lib.sh
