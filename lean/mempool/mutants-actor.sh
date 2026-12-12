#!/usr/bin/env bash
# Measures the reach of the actor's differential test and of its proofs. Each mutant of the actor
# model below changes one rule the actor implements. A `test` mutant must be told apart from the
# real actor by the random runs of `crates/execution/mempool-actor/tests/lean_actor.rs`: one that
# survives means the runs no longer reach that rule. A `proof` mutant must break a proof, and a
# `both` mutant must do both. Run by check.sh after the model passes.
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

work=.lake/mutants-actor
rm -rf "$work"
mkdir -p "$work/test/Mempool" "$work/proof"
cp lakefile.toml lean-toolchain lake-manifest.json Main.lean "$work/test/"
cp Mempool/Model.lean "$work/test/Mempool/"
# The test mutant builds only the executable, which reads the models alone.
printf 'import Mempool.Model\nimport Mempool.Actor\n' > "$work/test/Mempool.lean"
cp -R lakefile.toml lean-toolchain lake-manifest.json Main.lean Mempool.lean Mempool "$work/proof/"
cp Mempool/Actor.lean "$work/Actor.lean.orig"
trap 'rm -rf "$work"' EXIT

survivors=0
for ((i = 0; i < ${#mutants[@]}; i += 4)); do
  kind=${mutants[i]}
  name=${mutants[i + 1]}
  for dir in test proof; do
    MUTANT_TEXT=${mutants[i + 2]} MUTANT_REPLACEMENT=${mutants[i + 3]} \
      python3 - "$work/Actor.lean.orig" "$work/$dir/Mempool/Actor.lean" <<'PY'
import os, sys
src = open(sys.argv[1]).read()
text, replacement = os.environ["MUTANT_TEXT"], os.environ["MUTANT_REPLACEMENT"]
if src.count(text) != 1:
    sys.exit(f"mutant text found {src.count(text)} times: {text}")
open(sys.argv[2], "w").write(src.replace(text, replacement))
PY
  done
  if [ "$kind" != test ]; then
    if (cd "$work/proof" && lake build Mempool >/dev/null 2>&1); then
      echo "SURVIVED the proofs: $name"
      survivors=$((survivors + 1))
    else
      echo "killed by a proof: $name"
    fi
  fi
  if [ "$kind" != proof ]; then
    (cd "$work/test" && lake build mempool-model >/dev/null)
    # As in mutants.sh: no shrinking, no persisted failures, and a fixed seed, so the measure is
    # the same on every run.
    if PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 PROPTEST_MAX_SHRINK_ITERS=0 PROPTEST_RNG_SEED=6763 \
      PROPTEST_CASES=128 MEMPOOL_LEAN_MODEL="$PWD/$work/test/.lake/build/bin/mempool-model" \
      cargo test -q --manifest-path ../../Cargo.toml -p base-mempool-actor \
      --test lean_actor -- --ignored actor_matches_lean_model >/dev/null 2>&1; then
      echo "SURVIVED the test: $name"
      survivors=$((survivors + 1))
    else
      echo "killed by the test: $name"
    fi
  fi
done
if [ "$survivors" -ne 0 ]; then
  echo "error: $survivors mutant(s) of the actor model survived" >&2
  exit 1
fi
