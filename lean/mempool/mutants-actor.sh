#!/usr/bin/env bash
# Measures the reach of the actor's differential test and of its proofs. Each mutant of the actor
# model below changes one rule the actor implements. A `test` mutant must be told apart from the
# real actor by the runs of `crates/execution/mempool-actor/tests/lean_actor.rs` the filter names,
# random and pinned: one that survives means the runs no longer reach that rule. A `proof` mutant
# must break a proof, and a `both` mutant must do both. Run by check.sh after the model passes, in
# parallel (see mutants-lib.sh).
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Actor.lean that must
# occur exactly once, and its replacement.
mutants=(
  both "a build omits every eligible successor"
  "(es.filter (successor es s.world)).map"
  "(es.filter (fun _ => false)).map"
  proof "a fork applies the newest block first"
  "extendAll blocks.reverse A"
  "extendAll blocks A"
  proof "a recheck omits the first successful transaction"
  "let ordered := checkedBatch A.headWorld batch order"
  "let ordered := (checkedBatch A.headWorld batch order).drop 1"
  proof "the validity horizon assumes two-second blocks"
  "(60000 + intervalMs - 1) / intervalMs"
  "30"
  proof "a worker boundary loses a transaction"
  "xs.take 100 :: batches (xs.drop 100)"
  "xs.take 99 :: batches (xs.drop 100)"
  both "wakes ignore the view's sequence"
  "r.waitsOn.key == k && decide (r.setSeq ≤ seq) && !r.waitsOn.holds old"
  "r.waitsOn.key == k && !r.waitsOn.holds old"
  both "a report from a parent the pool left is filed"
  "if p != A.head || rejected.isEmpty then (A, .none) else"
  "if rejected.isEmpty then (A, .none) else"
  proof "a report clears the wake index"
  "    let (A, _, _, _) := A.absorb A.head (rejected.map .reject)
    (A.flush, .none)"
  "    let (A, _, _, _) := A.absorb A.head (rejected.map .reject)
    ({ A.flush with wake := [] }, .none)"
  both "a rewind forgets what the abandoned block included"
  "({ A with rechecks := A.rechecks ++ abandoned.included }, dropped)"
  "(A, dropped)"
  both "a lost walk keeps the ring"
  "    let A := { A with rechecks := A.rechecks ++ A.ring.flatMap Applied.included, ring := [] }
    let (A, _, _, _) := A.absorb target.hash [.resync target.world]
    ({ A with ring := [⟨target, []⟩] }, {})"
  "    let (A, _, _, _) := A.absorb target.hash [.resync target.world]
    ({ A with ring := A.ring ++ [⟨target, []⟩] }, {})"
  test "the view's sequence is read before the build's environment is recorded"
  "let v : View := ⟨A.head, A.seq, A.s.world.env, readyList A.s, successorList A.s⟩"
  "let v : View := ⟨A.head, A0.seq, A.s.world.env, readyList A.s, successorList A.s⟩"
  both "a batch checked at a head the pool left is dropped"
  "({ A with inflight := rest ++ [batch] }, .passed [])"
  "({ A with inflight := rest }, .passed [])"
  both "an expired transaction is kept in the ring"
  "let undone := gone.filter (fun (_, why) => why == .included)"
  "let undone := gone.filter (fun (_, why) => why == .included || why == .expired)"
  both "the ring does not trim past retainCap"
  "  let (ring, trimmed) := trimRetained cap ring
"
  "  let trimmed : List Tx := []
"
  test "a build keeps the parent's base fee"
  "let env := { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }"
  "let env := { A0.headWorld.env with timestamp := ts }"
)

model=Actor.lean
crate=base-mempool-actor
test=lean_actor
filter=actor_matches_lean_model
cases=128
work=.lake/mutants-actor
source ./mutants-lib.sh
