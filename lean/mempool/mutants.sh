#!/usr/bin/env bash
# Measures the reach of the differential test and of the proofs. Each mutant of the model below
# changes one rule the pool implements. A `test` mutant must be told apart from the Rust pool by
# the random cases of `tests/lean_model.rs` (not the pinned ones): one that survives means the
# generators no longer reach that rule. A `proof` mutant must break a proof: one that survives
# means no theorem depends on that rule. A `both` mutant must do both. Run by check.sh after the
# model passes.
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Model.lean that must
# occur exactly once, and its replacement.
mutants=(
  test "scan ignores lane suffixes"
  "x.scan rest (budget - 1 - more) vs'"
  "x.scan rest (budget - 1) vs'"
  test "scan refuses on a long suffix"
  "if budget - 1 < more then x.scan rest (budget - 1) vs"
  "if budget - 1 < more then .error none"
  test "min tip one too low"
  "let needed := (x.st e).rank + 1"
  "let needed := (x.st e).rank"
  test "min tip ignores readiness"
  "if (x.st e).ready == x.sN.ready && decide"
  "if decide"
  test "min tip ignores the fee cap"
  "decide (x.w.env.baseFee ≤ x.t.maxFee) &&"
  "true &&"
  test "min tip ignores the newcomer's lane"
  "earlier.all (fun u => decide (needed ≤ (x.st u).rank))"
  "true"
  test "cap victim in the newcomer's lane first"
  "(!oa && ob) || (oa == ob"
  "(oa && !ob) || (oa == ob"
  test "promise counts the replaced transaction"
  "  | some r => p.txs.filter (fun e => e.hash != r.hash)"
  "  | some r => p.txs"
  test "wake ignores false wakes"
  "else if e.falseWake || waits es w e != ⟨false, false, true⟩ then none"
  "else if waits es w e != ⟨false, false, true⟩ then none"
  both "wake ignores the lane before"
  "else if !(laneOf es e).all (fun u => !decide (u.nonce < e.nonce) || ready es w u) then none"
  "else if false then none"
  test "channel lane reads the account nonce"
  "  | .channel storageSlot => some (w.value (.storage storageSlot))"
  "  | .channel _ => some (w.account e.tx.sender).nonce"
  test "field read ignores the mask"
  "x / 2 ^ f.offset % 2 ^ f.width"
  "x"
  test "rewind ignores code changes"
  "if (old.account e.tx.sender).code != (new.account e.tx.sender).code then some .recheck"
  "if extend && (old.account e.tx.sender).code != (new.account e.tx.sender).code then some .recheck"
  both "scan walks the highest first"
  "(fun a b => !decide ((x.st b).lt (x.st a)))"
  "(fun a b => !decide ((x.st a).lt (x.st b)))"
  both "le form off by one"
  "| .le => if v ≥ max then .const true else .test (.below (v + 1))"
  "| .le => if v ≥ max then .const true else .test (.below v)"
  both "expiry one value early"
  "| .below t, x => decide (t ≤ x)"
  "| .below t, x => decide (t ≤ x + 1)"
  both "equality on a growing value not split"
  "let parts := if c.op == .eq && c.key.monotone then"
  "let parts := if false then"
  both "gapped transactions still count in cumulative funding"
  "u.tx.accounts.contains a && contiguous es w u && fundsFirst es u e"
  "u.tx.accounts.contains a && fundsFirst es u e"
  both "funding leaves out the charge itself"
  "(arrival es u == arrival es e && decide (u.nonce ≤ e.nonce))"
  "(arrival es u == arrival es e && decide (u.nonce < e.nonce))"
  both "lane order allows a gap"
  "| some n => e.nonce == n + ((laneOf es e).filter (fun u => decide (u.nonce < e.nonce))).length"
  "| some n => decide (n + ((laneOf es e).filter (fun u => decide (u.nonce < e.nonce))).length ≤ e.nonce)"
  both "block keeps consumed replay slots"
  "replaySlotConsumed new e.tx ||"
  "false ||"
  both "eviction leaves the lane suffix"
  "vs ++ ((x.es.filter (fun u => u.lane == v.lane && decide (v.nonce ≤ u.nonce)"
  "vs ++ ((x.es.filter (fun u => u.lane == v.lane && decide (v.nonce = u.nonce)"
  proof "refusal advances the arrival counter"
  "let refuse (a : Admission) := (a, p, ([] : Removed))"
  "let refuse (a : Admission) := (a, { p with nextSeq := p.nextSeq + 1 }, ([] : Removed))"
  test "an always-true predicate is charged nothing"
  "(t.predicates.map (fun p => max 1 (p.conditions.getD []).length)).sum"
  "(t.predicates.map (fun p => (p.conditions.getD []).length)).sum"
  test "flips reads a not-below test strictly"
  "| .notBelow t, x => decide (t ≤ x)"
  "| .notBelow t, x => decide (t < x)"
  test "rank terms not clamped"
  "def ownCap (e : Entry) : Nat := min e.tx.maxFee rankLimit + coinbasePerGas e.tx"
  "def ownCap (e : Entry) : Nat := e.tx.maxFee + coinbasePerGas e.tx"
  both "removal forgets what it removed"
  "(es.filter (fun e => (reason e).isNone), es.filterMap (fun e => (reason e).map (e.hash, ·)))"
  "(es.filter (fun e => (reason e).isNone), [])"
  test "wake files the last unmet condition"
  "then unmet.head?.map (·.1)"
  "then unmet.getLast?.map (·.1)"
  test "resync keeps the pool"
  "| .resync w => ({ s with world := w, pool := {} }, none, s.pool.txs.map (·.hash, .resync))"
  "| .resync w => ({ s with world := w }, none, [])"
)

work=.lake/mutants
rm -rf "$work"
mkdir -p "$work/test/Mempool" "$work/proof"
cp lakefile.toml lean-toolchain lake-manifest.json Main.lean "$work/test/"
# The test mutant builds only the executable, which reads the models alone.
cp Mempool/Actor.lean "$work/test/Mempool/"
printf 'import Mempool.Model\nimport Mempool.Actor\n' > "$work/test/Mempool.lean"
cp -R lakefile.toml lean-toolchain lake-manifest.json Main.lean Mempool.lean Mempool "$work/proof/"
cp Mempool/Model.lean "$work/Model.lean.orig"
trap 'rm -rf "$work"' EXIT

survivors=0
for ((i = 0; i < ${#mutants[@]}; i += 4)); do
  kind=${mutants[i]}
  name=${mutants[i + 1]}
  for dir in test proof; do
    MUTANT_TEXT=${mutants[i + 2]} MUTANT_REPLACEMENT=${mutants[i + 3]} \
      python3 - "$work/Model.lean.orig" "$work/$dir/Mempool/Model.lean" <<'PY'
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
    # A failing case is not shrunk, and failure persistence is off: a mutant's failures are not
    # saved as regression cases of the real model, and no saved case is replayed. A fixed seed
    # and more cases make the measure the same on every run, so the gate never flakes.
    if PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 PROPTEST_MAX_SHRINK_ITERS=0 PROPTEST_RNG_SEED=6763 \
      PROPTEST_CASES=1024 MEMPOOL_LEAN_MODEL="$PWD/$work/test/.lake/build/bin/mempool-model" \
      cargo test -q --manifest-path ../../Cargo.toml -p base-mempool \
      --test lean_model -- --ignored matches_lean_model >/dev/null 2>&1; then
      echo "SURVIVED the test: $name"
      survivors=$((survivors + 1))
    else
      echo "killed by the test: $name"
    fi
  fi
done
if [ "$survivors" -ne 0 ]; then
  echo "error: $survivors mutant(s) of the model survived" >&2
  exit 1
fi
