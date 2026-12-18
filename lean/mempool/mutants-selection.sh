#!/usr/bin/env bash
# Measures the reach of the selection's differential test and of its proofs. Each mutant of the
# selection model below changes one rule `MempoolSelection` implements. A `test` mutant must be
# told apart from the real selection by the random cases of
# `crates/execution/payload/tests/mempool_selection.rs`, a `proof` mutant must break a proof,
# and a `both` mutant must do both. Run by check.sh after the model passes, in parallel (see
# mutants-lib.sh).
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Selection.lean that
# must occur exactly once, and its replacement.
mutants=(
  proof "a selection stops before looking at candidates"
  "popAux (s.ready.length + s.woken.length) s"
  "popAux 0 s"
  both "a pop returns a woken record of a skipped lane"
  "if s.skipped.contains c.lane then popAux fuel s' else (s', some c)"
  "if s.skipped.contains c.lane && !c.woken then popAux fuel s' else (s', some c)"
  both "a wake ignores the view's sequence"
  "r.waitsOn.key == k && decide (r.setSeq ≤ s.seq)"
  "r.waitsOn.key == k"
  both "a wake does not consume what it returns"
  "some (copy.filter (fun r => !hit old new r))"
  "some copy"
  both "a wake returns a condition that still fails"
  "!r.waitsOn.holds old && r.waitsOn.holds new"
  "!r.waitsOn.holds old"
  both "a lack of funds ignores the payer's balance"
  "s.written (.balance sender) || s.written (.balance payer) ||"
  "s.written (.balance sender) ||"
)

model=Selection.lean
crate=base-execution-payload-builder
test=mempool_selection
filter=selection_matches_lean_model
cases=256
work=.lake/mutants-selection
source ./mutants-lib.sh
