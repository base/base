#!/usr/bin/env bash
# Measures the reach of the differential test and of the proofs. Each mutant of the model below
# changes one rule the pool implements. A `test` mutant must be told apart from the Rust pool by
# the random cases of `tests/lean_model.rs` (not the pinned ones): one that survives means the
# generators no longer reach that rule. A `proof` mutant must break a proof: one that survives
# means no theorem depends on that rule. A `both` mutant must do both. Run by check.sh after the
# model passes, in parallel (see mutants-lib.sh).
set -euo pipefail
cd "$(dirname "$0")"

# Each mutant: its kind (test, proof or both), a name, then a text of Mempool/Pool.lean that must
# occur exactly once, and its replacement.
mutants=(
  test "scan ignores lane suffixes"
  "x.scan rest (budget - 1 - more) vs'"
  "x.scan rest (budget - 1) vs'"
  test "scan refuses on a long suffix"
  "if budget - 1 < more then x.scan rest (budget - 1) vs"
  "if budget - 1 < more then .error none"
  test "min coinbase payment per gas one too low"
  "let needed := (x.st e).rank + 1"
  "let needed := (x.st e).rank"
  test "min coinbase payment per gas ignores readiness"
  "if (x.st e).ready == x.sN.ready && decide"
  "if decide"
  test "min coinbase payment per gas ignores the max fee"
  "decide (x.w.env.baseFeePerGas ≤ x.t.maxFeePerGas) &&"
  "true &&"
  test "min coinbase payment per gas ignores the newcomer's lane"
  "earlier.all (fun u => decide (needed ≤ (x.st u).rank))"
  "true"
  both "account cap admits one more"
  "if named.length < x.c.maxAccount then x.capEvict rest vs"
  "if named.length ≤ x.c.maxAccount then x.capEvict rest vs"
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
  "abbrev nextNonce (w : World) (e : Entry) : Option Nat := e.lane.nextNonce w"
  "abbrev nextNonce (w : World) (e : Entry) : Option Nat :=
    match e.lane with
    | .channel _ => some (w.account e.tx.sender).nonce
    | _ => e.lane.nextNonce w"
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
  both "rank terms not clamped"
  "def ownSqueezedRankOffset (e : Entry) : Nat := min e.tx.maxFeePerGas rankLimit + coinbaseTipPerGas e.tx"
  "def ownSqueezedRankOffset (e : Entry) : Nat := e.tx.maxFeePerGas + coinbaseTipPerGas e.tx"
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

model=Pool.lean
crate=base-mempool
test=lean_model
filter=matches_lean_model
cases=1024
work=.lake/mutants
source ./mutants-lib.sh
