#!/usr/bin/env bash
# Builds the Lean model of the mempool and its proofs, checks that the proofs use no `sorry` and
# no axiom beyond Lean's standard ones, and replays them through the kernel. Needs `lake` (elan).
set -euo pipefail
cd "$(dirname "$0")"

lake build

if grep -rnwE 'sorry|axiom|admit_proof|implemented_by|extern' Mempool.lean Mempool; then
  echo "error: forbidden construct in the proofs" >&2
  exit 1
fi

axioms=$(lake env lean AxiomCheck.lean)
echo "$axioms"
expected=$(grep -c '^#print axioms' AxiomCheck.lean)
if [ "$(grep -c 'depends on axioms' <<<"$axioms")" -ne "$expected" ]; then
  echo "error: unexpected #print axioms output" >&2
  exit 1
fi
extra=$(sed -n 's/.*depends on axioms: \[\(.*\)\]$/\1/p' <<<"$axioms" | tr ',' '\n' | tr -d ' ' |
  grep -vxE 'propext|Classical.choice|Quot.sound' || true)
if [ -n "$extra" ]; then
  echo "error: proofs depend on axioms: $extra" >&2
  exit 1
fi

lake env leanchecker Mempool.Model
lake env leanchecker Mempool.Invariants
lake env leanchecker Mempool.MinTip
lake env leanchecker Mempool.Promise
lake env leanchecker Mempool.Liveness
lake env leanchecker Mempool.Meaning
lake env leanchecker Mempool.Ready
lake env leanchecker Mempool.Fresh
lake env leanchecker Mempool.Gapped
