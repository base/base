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
if [ "$(grep -Ec '(depends on axioms: \[.*\]|does not depend on any axioms)$' <<<"$axioms")" -ne "$expected" ]; then
  echo "error: unexpected #print axioms output" >&2
  exit 1
fi
extra=$(sed -n 's/.*depends on axioms: \[\(.*\)\]$/\1/p' <<<"$axioms" | tr ',' '\n' | tr -d ' ' |
  grep -vxE 'propext|Classical.choice|Quot.sound' || true)
if [ -n "$extra" ]; then
  echo "error: proofs depend on axioms: $extra" >&2
  exit 1
fi

# leanchecker replays every built module under this prefix.
lake env leanchecker Mempool

# Include both the model comparisons and the standalone Rust properties.
MEMPOOL_LEAN_MODEL="$PWD/.lake/build/bin/mempool-model" \
  cargo test --locked --manifest-path ../../Cargo.toml \
  -p base-mempool -p base-mempool-actor -p base-execution-payload-builder \
  -p base-mempool-ingress -p base-mempool-check \
  --test lean_model --test lean_actor --test mempool_selection --test lean_ingress \
  --test evm_agreement --test panic_freedom -- --include-ignored

./mutants-pool.sh
./mutants-actor.sh
./mutants-selection.sh
./mutants-ingress.sh
