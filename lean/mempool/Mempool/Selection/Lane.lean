import Mempool.Selection.Eligibility

/-!
# Lane order on top of the eligibility spec

An independent spec for one account (address 0), with candidates at nonces below `L`. `head`
is its next nonce. A kept attempt reports its final committed nonce, at least the routine increment
even on a kept revert, and more when the included head itself consumes further nonces in the same
commit (EIP-7702 self-authorization). An external commit can instead consume any number of nonces
without offering a candidate. Both commit the final nonce and the rest of the batch together, before
the next check. Successors made stale by a jump are rejected as non-head attempts.

`stepS` checks only the head through its `Eligibility` watch. `stepO` scans all its conditions.
From sound watches the decisions, values and head agree for every history (`lane_eq_oracle`).
Inclusions are strictly ordered but may have gaps (`lane_order`). Rejected attempts can be
erased without changing any other decision or the final values and head (`rejected_inert`).

Verdicts and committed effects are inputs. This does not model arrivals, drops, skips, order
across lanes or cost, prove Rust correspondence, or guarantee that a head is offered.
-/

namespace Mempool.Selection.Lane

open Mempool.Selection.Eligibility
open Mempool.Selection.Eligibility.Commit (Writes writes)

/-- Executor verdict if checked, also used for the actual decision (failed checks reject). -/
inductive Verdict where
  | kept | rejected
  deriving DecidableEq

/-- `external n xs` reports the new account nonce (unchanged for unrelated writes). `attempt j v n xs`
reports the final nonce `n` if included; anything below `j + 1` means the routine increment. -/
inductive Step where
  | external (n : Nat) (xs : Writes)
  | attempt (j : Nat) (verdict : Verdict) (n : Nat) (xs : Writes)

/-- The final account nonce is authoritative over any intermediate writes. -/
def effects (n : Nat) (xs : Writes) := writes (xs ++ [(.nonce 0, n)])

/-- The strategy's state: values, one watch per candidate, and the head. -/
structure St where
  val : Vals
  ws : Watches
  head : Nat

/-- The oracle's state: values and the head. -/
structure OSt where
  val : Vals
  head : Nat

def St.proj (s : St) : OSt := ⟨s.val, s.head⟩

/-- The strategy checks only the head. A held follower is not checked. -/
def stepS (L : Nat) (cs : Conds) (s : St) : Step → Option (Nat × Verdict) × St
  | .external n xs =>
    let head := max s.head n
    let r := reach cs s.val s.ws (effects head xs)
    (none, ⟨r.1, r.2, head⟩)
  | .attempt j verdict n xs =>
    if j = s.head ∧ s.head < L then
      let check := select (cs j) s.val (s.ws j)
      let ws := setW s.ws j check.2
      if check.1 = true ∧ verdict = .kept then
        let head := max (s.head + 1) n
        let r := reach cs s.val ws (effects head xs)
        (some (j, .kept), ⟨r.1, r.2, head⟩)
      else (some (j, .rejected), ⟨s.val, ws, s.head⟩)
    else (some (j, .rejected), s)

/-- The oracle checks all conditions on a head attempt, never on external commits. -/
def stepO (L : Nat) (cs : Conds) (o : OSt) : Step → Option (Nat × Verdict) × OSt
  | .external n xs => (none, ⟨vals o.val (effects (max o.head n) xs), max o.head n⟩)
  | .attempt j verdict n xs =>
    if j = o.head ∧ o.head < L ∧ oracle (cs j) o.val = true ∧ verdict = .kept then
      (some (j, .kept), ⟨vals o.val (effects (max (o.head + 1) n) xs), max (o.head + 1) n⟩)
    else (some (j, .rejected), o)

/-- The decisions of a history and the state after it. -/
def trace {σ : Type} (f : σ → Step → Option (Nat × Verdict) × σ) :
    σ → List Step → List (Nat × Verdict) × σ
  | s, [] => ([], s)
  | s, e :: es => ((f s e).1.toList ++ (trace f (f s e).2 es).1, (trace f (f s e).2 es).2)

/-- The included candidates, in order. -/
def included (out : List (Nat × Verdict)) : List Nat := (out.filter (·.2 == .kept)).map (·.1)


theorem trace_append {σ : Type} (f : σ → Step → Option (Nat × Verdict) × σ) :
    ∀ (s : σ) (a b : List Step), trace f s (a ++ b) =
      ((trace f s a).1 ++ (trace f (trace f s a).2 b).1, (trace f (trace f s a).2 b).2)
  | _, [], _ => by simp [trace]
  | s, e :: a, b => by simp [trace, trace_append f (f s e).2 a b]

theorem reach_fst (cs : Conds) : ∀ (evs : List Ev) (val : Vals) (ws : Watches),
    (reach cs val ws evs).1 = vals val evs
  | [], _, _ => rfl
  | .write _ _ :: evs, _, _ => reach_fst cs evs _ _
  | .select _ :: evs, _, _ => reach_fst cs evs _ _

/-- One step: the strategy decides as the oracle, keeps its values and head, and keeps its watches
sound. -/
theorem stepS_sim (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws) (e : Step) :
    (stepS L cs s e).1 = (stepO L cs s.proj e).1 ∧ (stepS L cs s e).2.proj = (stepO L cs s.proj e).2 ∧
      AllSound cs (stepS L cs s e).2.val (stepS L cs s e).2.ws := by
  cases e with
  | external n xs =>
    exact ⟨rfl, congrArg (fun v => OSt.mk v (max s.head n)) (reach_fst cs _ _ _),
      reach_sound cs _ h⟩
  | attempt j verdict n xs =>
    by_cases hj : j = s.head ∧ s.head < L
    · obtain ⟨rfl, hlt⟩ := hj
      have hsel : (select (cs s.head) s.val (s.ws s.head)).1 = oracle (cs s.head) s.val :=
        (select_sound (h s.head)).1
      refine ⟨?_, ?_, ?_⟩ <;> cases ho : oracle (cs s.head) s.val <;> cases verdict <;>
        simp [stepS, stepO, St.proj, hlt, hsel, ho, reach_fst] <;>
        first
        | exact setW_sound h s.head
        | exact reach_sound cs _ (setW_sound h s.head)
        | (have := reach_sound cs (effects (max (s.head + 1) n) xs) (setW_sound h s.head)
           rwa [reach_fst] at this)
    · have : ¬ (j = s.head ∧ s.head < L ∧ oracle (cs j) s.val = true ∧ verdict = .kept) :=
        fun h' => hj ⟨h'.1, h'.2.1⟩
      simpa [stepS, stepO, St.proj, hj, this] using h

theorem trace_sim (L : Nat) (cs : Conds) : ∀ (es : List Step) (s : St),
    AllSound cs s.val s.ws →
      (trace (stepS L cs) s es).1 = (trace (stepO L cs) s.proj es).1 ∧
      (trace (stepS L cs) s es).2.proj = (trace (stepO L cs) s.proj es).2 ∧
      AllSound cs (trace (stepS L cs) s es).2.val (trace (stepS L cs) s es).2.ws
  | [], _, h => ⟨rfl, rfl, h⟩
  | e :: es, s, h => by
    obtain ⟨h1, h2, h3⟩ := stepS_sim L cs s h e
    obtain ⟨i1, i2, i3⟩ := trace_sim L cs es _ h3
    simp only [trace, h1, i1, i2, i3, ← h2, and_self]

/-- From any sound watches, the strategy decides every attempt of any history as the oracle and
ends in the same values and head. -/
theorem lane_eq_oracle (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (es : List Step) :
    (trace (stepS L cs) s es).1 = (trace (stepO L cs) s.proj es).1 ∧
      (trace (stepS L cs) s es).2.proj = (trace (stepO L cs) s.proj es).2 :=
  ⟨(trace_sim L cs es s h).1, (trace_sim L cs es s h).2.1⟩

theorem oracle_order (L : Nat) (cs : Conds) : ∀ (es : List Step) (o : OSt),
    let js := included (trace (stepO L cs) o es).1
    js.Pairwise (· < ·) ∧ ∀ j ∈ js, o.head ≤ j ∧ j < L
  | [], _ => by simp [trace, included]
  | .external n xs :: es, o => by
    obtain ⟨p, q⟩ := oracle_order L cs es ⟨vals o.val (effects (max o.head n) xs), max o.head n⟩
    exact ⟨p, fun j hj => ⟨Nat.le_trans (Nat.le_max_left _ _) (q j hj).1, (q j hj).2⟩⟩
  | .attempt j v m xs :: es, o => by
    simp only [trace, stepO]
    split
    · rename_i hc
      obtain ⟨rfl, hl, _⟩ := hc
      obtain ⟨p, q⟩ := oracle_order L cs es
        ⟨vals o.val (effects (max (o.head + 1) m) xs), max (o.head + 1) m⟩
      simp [included] at p q ⊢
      grind
    · simpa [included] using oracle_order L cs es o

theorem lane_order (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws) (es : List Step) :
    let js := included (trace (stepS L cs) s es).1
    js.Pairwise (· < ·) ∧ ∀ j ∈ js, s.head ≤ j ∧ j < L := by
  rw [(lane_eq_oracle L cs s h es).1]
  exact oracle_order L cs es s.proj

/-- Only a kept, eligible head can be included. -/
theorem inclusion_iff (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (j : Nat) (v : Verdict) (n : Nat) (xs : Writes) :
    (stepS L cs s (.attempt j v n xs)).1 = some (j, .kept) ↔
      j = s.head ∧ s.head < L ∧ oracle (cs j) s.val = true ∧ v = .kept := by
  rw [(stepS_sim L cs s h _).1]
  cases v <;> simp [stepO, St.proj] <;> split <;> rename_i hc <;> simp [hc]
  exact hc.1 ▸ hc.2.2

/-- No offer or predicate premise; only the external batch takes effect. -/
theorem external_effect (L : Nat) (cs : Conds) (s : St) (n : Nat) (xs : Writes) :
    let r := stepS L cs s (.external n xs)
    r.1 = none ∧ r.2.head = max s.head n ∧ r.2.val = vals s.val (effects (max s.head n) xs) :=
  ⟨rfl, rfl, reach_fst cs _ _ _⟩

/-- While the head's conditions fail, no attempt includes anything and the head stays. -/
theorem waiting_holds (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (hw : oracle (cs s.head) s.val = false) (j : Nat) (v : Verdict) (n : Nat) (xs : Writes) :
    (stepS L cs s (.attempt j v n xs)).1 = some (j, .rejected) ∧
      (stepS L cs s (.attempt j v n xs)).2.head = s.head := by
  obtain ⟨e1, e2, -⟩ := stepS_sim L cs s h (.attempt j v n xs)
  have hh := congrArg OSt.head e2
  have hc : ¬ (j = s.head ∧ s.head < L ∧ oracle (cs j) s.val = true ∧ v = .kept) := by
    rintro ⟨rfl, -, ho, -⟩
    simp [hw] at ho
  simp only [St.proj, stepO, hc, ite_false] at e1 hh
  exact ⟨e1, hh⟩

/-- Once the head's conditions hold, an accepted attempt of it includes it and the head moves to
its final committed nonce, at least the next one. -/
theorem head_available (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (hL : s.head < L) (ho : oracle (cs s.head) s.val = true) (n : Nat) (xs : Writes) :
    (stepS L cs s (.attempt s.head .kept n xs)).1 = some (s.head, .kept) ∧
      (stepS L cs s (.attempt s.head .kept n xs)).2.head = max (s.head + 1) n := by
  obtain ⟨e1, e2, -⟩ := stepS_sim L cs s h (.attempt s.head .kept n xs)
  have hh := congrArg OSt.head e2
  simp [St.proj, stepO, hL, ho] at e1 hh
  exact ⟨e1, hh⟩

theorem next_available (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (n : Nat) (hn : s.head ≤ n) (xs : Writes) (m : Nat) (ys : Writes) :
    (stepS L cs (stepS L cs s (.external n xs)).2 (.attempt n .kept m ys)).1 = some (n, .kept) ↔
      n < L ∧ oracle (cs n) (vals s.val (effects n xs)) = true := by
  rw [inclusion_iff L cs _ (stepS_sim L cs s h _).2.2]
  simp [stepS, reach_fst, Nat.max_eq_right hn]

theorem stepO_reject {L : Nat} {cs : Conds} {o : OSt} {e : Step} {j : Nat}
    (h : (stepO L cs o e).1 = some (j, .rejected)) : (stepO L cs o e).2 = o := by
  cases e <;> simp [stepO] at *
  split at h <;> rename_i hc <;> simp [hc] at h ⊢

/-- A rejected attempt, held, refused by its conditions or by the executor, can be erased: every
other decision, the final values and the final head stay the same. Watches may differ. -/
theorem rejected_inert (L : Nat) (cs : Conds) (s : St) (h : AllSound cs s.val s.ws)
    (pre post : List Step) (j : Nat) (v : Verdict) (n : Nat) (xs : Writes)
    (hrej : (stepS L cs (trace (stepS L cs) s pre).2 (.attempt j v n xs)).1 = some (j, .rejected)) :
    (trace (stepS L cs) s (pre ++ .attempt j v n xs :: post)).1.eraseIdx
        (trace (stepS L cs) s pre).1.length = (trace (stepS L cs) s (pre ++ post)).1 ∧
      (trace (stepS L cs) s (pre ++ .attempt j v n xs :: post)).2.proj =
        (trace (stepS L cs) s (pre ++ post)).2.proj := by
  obtain ⟨q1, q2, q3⟩ := trace_sim L cs pre s h
  have hr := (stepS_sim L cs _ q3 (.attempt j v n xs)).1
  rw [hrej, q2] at hr
  have hst := stepO_reject hr.symm
  rw [(lane_eq_oracle L cs s h (pre ++ .attempt j v n xs :: post)).1,
    (lane_eq_oracle L cs s h (pre ++ post)).1,
    (lane_eq_oracle L cs s h (pre ++ .attempt j v n xs :: post)).2,
    (lane_eq_oracle L cs s h (pre ++ post)).2, q1, trace_append, trace_append]
  simp only [trace, ← hr, Option.toList_some, List.singleton_append, hst]
  rw [List.eraseIdx_append_of_length_le (Nat.le_refl _), Nat.sub_self, List.eraseIdx_cons_zero]
  exact ⟨rfl, trivial⟩

/-! ## Example -/

/-- Candidate 0 needs slot 1 set and candidate 1 needs slot 2 set. Candidate 1 comes up first and
is held although its condition holds; candidate 0 is refused by its condition, then by the
executor, then included, and candidate 1 follows. -/
theorem held_then_follows :
    included (trace (stepS 2 (fun j => if j = 0 then [setTo1 1] else [setTo1 2]))
        ⟨zero, fresh, 0⟩
        [.external 0 [(.storage 2, 1)], .attempt 1 .kept 2 [], .attempt 0 .kept 1 [],
         .external 0 [(.storage 1, 1)],
         .attempt 0 .rejected 1 [], .attempt 1 .kept 2 [], .attempt 0 .kept 1 [],
         .attempt 1 .kept 2 []]).1 =
      [0, 1] := by
  decide +kernel

/-- Head 0 is never offered and its condition stays false. One external commit consumes
0 and 1 and satisfies 2's condition. The superseded 1 cannot undo that write. -/
theorem external_jump :
    included (trace (stepS 3 (fun j => if j = 0 then [setTo1 1] else [setTo1 2]))
        ⟨zero, fresh, 0⟩
        [.external 2 [(.storage 2, 1)], .attempt 1 .kept 2 [(.storage 2, 0)],
         .attempt 2 .kept 3 []]).1 = [2] := by
  decide +kernel

/-- Both conditions hold. Head 0 is included and self-authorizes, so its commit's final nonce is 2.
The stale successor 1 is rejected without effect, and 2 is included next. -/
theorem self_authorized_skip :
    let r := trace (stepS 3 (fun j => if j = 0 then [setTo1 1] else [setTo1 2]))
        ⟨zero, fresh, 0⟩
        [.external 0 [(.storage 1, 1), (.storage 2, 1)], .attempt 0 .kept 2 [],
         .attempt 1 .kept 2 [(.storage 2, 0)], .attempt 2 .kept 3 []]
    r.1 = [(0, .kept), (1, .rejected), (2, .kept)] ∧ included r.1 = [0, 2] ∧ r.2.head = 3 := by
  decide +kernel

end Mempool.Selection.Lane
