#!/usr/bin/env bash
# Builds the Lean model of the mempool and its proofs, checks that the proofs use no `sorry` and
# no axiom beyond Lean's standard ones, replays them through the kernel, and runs the
# differential tests of the Rust pool, the Rust pool actor, the builder's selection and the ingress
# against the models, then checks that the tests tell mutants of the models apart from the Rust
# code, or a proof breaks on them (mutants-pool.sh, mutants-actor.sh, mutants-selection.sh,
# mutants-ingress.sh). Needs `lake` (elan) and `cargo`.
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
if [ "$(grep -c 'depends on axioms: \[.*\]$' <<<"$axioms")" -ne "$expected" ]; then
  echo "error: unexpected #print axioms output" >&2
  exit 1
fi
extra=$(sed -n 's/.*depends on axioms: \[\(.*\)\]$/\1/p' <<<"$axioms" | tr ',' '\n' | tr -d ' ' |
  grep -vxE 'propext|Classical.choice|Quot.sound' || true)
if [ -n "$extra" ]; then
  echo "error: proofs depend on axioms: $extra" >&2
  exit 1
fi

lake env leanchecker Mempool.Pool
lake env leanchecker Mempool.Pool.Invariants
lake env leanchecker Mempool.Pool.MinTip
lake env leanchecker Mempool.Pool.Promise
lake env leanchecker Mempool.Pool.Liveness
lake env leanchecker Mempool.Pool.Meaning
lake env leanchecker Mempool.Pool.Ready
lake env leanchecker Mempool.Pool.Fresh
lake env leanchecker Mempool.Pool.Gapped
lake env leanchecker Mempool.Pool.Conservation
lake env leanchecker Mempool.Actor
lake env leanchecker Mempool.Actor.Proofs
lake env leanchecker Mempool.Selection
lake env leanchecker Mempool.Selection.Proofs
lake env leanchecker Mempool.Ingress
lake env leanchecker Mempool.Ingress.Proofs

MEMPOOL_LEAN_MODEL="$PWD/.lake/build/bin/mempool-model" \
  cargo test --manifest-path ../../Cargo.toml -p base-mempool \
  --test lean_model -- --ignored
MEMPOOL_LEAN_MODEL="$PWD/.lake/build/bin/mempool-model" \
  cargo test --manifest-path ../../Cargo.toml -p base-mempool-actor \
  --test lean_actor -- --ignored
MEMPOOL_LEAN_MODEL="$PWD/.lake/build/bin/mempool-model" \
  cargo test --manifest-path ../../Cargo.toml -p base-execution-payload-builder \
  --test mempool_selection -- --ignored
MEMPOOL_LEAN_MODEL="$PWD/.lake/build/bin/mempool-model" \
  cargo test --manifest-path ../../Cargo.toml -p base-mempool-ingress \
  --test lean_ingress -- --ignored

./mutants-pool.sh
./mutants-actor.sh
./mutants-selection.sh
./mutants-ingress.sh
