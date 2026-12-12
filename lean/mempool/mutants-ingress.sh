#!/usr/bin/env bash
# Measures the reach of the ingress's differential test and of its proofs. Each mutant of the
# ingress model below changes one rule `base-mempool-ingress` implements. A `test` mutant must be
# told apart from the real ingress by the cases of
# `crates/execution/mempool-ingress/tests/lean_ingress.rs`, a `proof` mutant must break a proof,
# and a `both` mutant must do both. Run by check.sh after the model passes, in parallel (see
# mutants-lib.sh).
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Ingress.lean that
# must occur exactly once, and its replacement.
mutants=(
  both "a replica that may not lead answers as the leader"
  "if r.mayLead && l then"
  "if l then"
  both "a failed ping forgets the gap flag it carried"
  "r.gap || (c.gapSent || !c.batch.isEmpty)"
  "r.gap || !c.batch.isEmpty"
  both "a failure clears the read target of another replica"
  "leader := if s.leader = some i then none else s.leader"
  "leader := none"
  both "an answer without leading clears the read target"
  "else { s' with holders := s.drop i c }"
  "else { s' with holders := s.drop i c, leader := if l then s.leader else none }"
  both "a full outbox does not set the gap flag"
  "{ r with gap := true, owedNext := true }"
  "{ r with owedNext := true }"
  both "an answer without leading keeps its reply senders"
  "else { s' with holders := s.drop i c }"
  "else s'"
)

model=Ingress.lean
crate=base-mempool-ingress
test=lean_ingress
filter=ingress_matches_lean_model
cases=64
work=.lake/mutants-ingress
source ./mutants-lib.sh
