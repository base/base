import Mempool.Selection

/-!
# A product spec for lane heads with several predicate conditions

An independent spec, not a model of the Rust code. It fixes candidates that are eligible but for
their predicate conditions (`cs i` for candidate `i`) and states when a selection may pick one,
against a naive oracle that checks every condition of the candidate at every selection.

Scope: conditions as plain key tests, and a trace of writes and selections within one build.
Lanes, nonce order, gas and size budgets are out of scope: a selection of `i` is a point where the
build would take `i` if its conditions hold, so a lane's next nonce selected only after its
predecessor, or a budget cutoff, only changes which selections the trace contains, and the
theorems hold for any trace. Each build starts from `fresh`, every watch queued; nothing carries
across builds. `Mempool/Selection.lean` models the first offer of a woken head; rearming after a
rejection is specified here, and that model does not refine this spec.

Each candidate keeps one watch: `queued`, or one of its conditions that fails (the blocker). A
write queues the candidate when it writes the blocker's key and the blocker now holds; any other
write leaves the watch as it is. A queued watch may not hold (a later write can make a condition
fail: a false wake), so a selection of a queued candidate scans its conditions in order, stops at
the first that fails and rearms on it, or picks the candidate if none fails. A rejection always
leaves a blocker, so a false wake lasts until the next selection of that candidate at most
(`reject_rearms`).

Writes come from committed batches: a simulated batch is applied provisionally and kept only when
the executor keeps it; nothing is checked halfway through a batch (`run`). This does not prove the
executor reports the right outcome or that the builder visits a candidate.

Proved, for any trace:
- at every selection the strategy answers as the oracle (`answers_eq_oracle`), for every candidate
  at once, however many watch the same key, whatever the order of each one's conditions
  (`answers_perm`); a selection of one candidate changes no other answer (`select_inert`);
- after any prefix, once a candidate's conditions all hold its watch is queued and a selection
  picks it (`available`); in particular a queued candidate whose condition turns false and then
  true again is picked (`restored`);
- a new build answers as `fresh` from any sound watches, whatever an earlier build left
  (`rebuild_indep`);
- with batches, every check answers as the oracle on the kept writes alone (`run_exact`), an
  excluded simulation has no effect (`excluded_inert`), and availability holds after any steps
  (`run_available`).
These are statements about answers, not cost.
-/

namespace Mempool.Selection.Eligibility

/-- The value of each key after the writes so far. -/
abbrev Vals := Key → Nat

/-- The values after writing `v` to `k`. -/
def upd (val : Vals) (k : Key) (v : Nat) : Vals := fun k' => if k' = k then v else val k'

def holdsAt (val : Vals) (c : Condition) : Bool := c.holds (val c.key)

/-- The naive oracle: every condition holds. -/
def oracle (cs : List Condition) (val : Vals) : Bool := cs.all (holdsAt val)

/-- `queued`: no condition is known to fail, so a selection checks them. `blocked c`: `c` fails. -/
inductive Watch where
  | queued
  | blocked (c : Condition)
  deriving DecidableEq, Repr

/-- A scan in order: `queued`, or the first condition that fails. -/
def firstFail (cs : List Condition) (val : Vals) : Watch :=
  match cs.find? (fun c => !holdsAt val c) with
  | none => .queued
  | some c => .blocked c

/-- The watch after a write to `k` that left the values `val`: queued once the blocker holds. -/
def wake (val : Vals) (k : Key) : Watch → Watch
  | .queued => .queued
  | .blocked c => if c.key = k ∧ holdsAt val c = true then .queued else .blocked c

/-- A selection: whether the candidate is picked, and its watch after. A queued candidate is
scanned, which gives both; a blocked one is not picked. -/
def select (cs : List Condition) (val : Vals) : Watch → Bool × Watch
  | .queued =>
    match firstFail cs val with
    | .queued => (true, .queued)
    | .blocked c => (false, .blocked c)
  | .blocked c => (false, .blocked c)

/-- What a watch claims: a blocker is a condition of the candidate that fails. -/
def Sound (cs : List Condition) (val : Vals) : Watch → Prop
  | .queued => True
  | .blocked c => c ∈ cs ∧ holdsAt val c = false

theorem firstFail_sound (cs : List Condition) (val : Vals) : Sound cs val (firstFail cs val) := by
  unfold firstFail
  split
  · trivial
  · rename_i c h
    exact ⟨List.mem_of_find?_eq_some h, by simpa using List.find?_some h⟩

theorem firstFail_eq_queued (cs : List Condition) (val : Vals) :
    firstFail cs val = .queued ↔ oracle cs val = true := by
  unfold firstFail oracle
  split
  · rename_i h
    simp only [true_iff, List.all_eq_true]
    intro c hc
    simpa using List.find?_eq_none.mp h c hc
  · rename_i c h
    simp only [reduceCtorEq, false_iff, Bool.not_eq_true, List.all_eq_false]
    exact ⟨c, List.mem_of_find?_eq_some h, by simpa using List.find?_some h⟩

/-- A selection of a queued candidate answers as the oracle and rearms on the first failing
condition. -/
theorem select_queued (cs : List Condition) (val : Vals) :
    select cs val .queued = (oracle cs val, firstFail cs val) := by
  have h := firstFail_eq_queued cs val
  simp only [select]
  split <;> rename_i heq <;> simp_all

/-- A rejection leaves a blocker: a false wake does not outlive the selection that sees it. -/
theorem reject_rearms {cs : List Condition} {val : Vals} {w : Watch}
    (h : (select cs val w).1 = false) : ∃ c, (select cs val w).2 = .blocked c := by
  cases w with
  | queued =>
    simp only [select] at h ⊢
    split at h <;> simp_all
  | blocked c => exact ⟨c, rfl⟩

theorem oracle_false {cs : List Condition} {val : Vals} {c : Condition}
    (h : Sound cs val (.blocked c)) : oracle cs val = false := by
  have := h.2
  simp only [oracle, List.all_eq_false]
  exact ⟨c, h.1, by simp [this]⟩

/-- After any write, a blocker still fails. -/
theorem wake_sound {cs : List Condition} {val : Vals} {w : Watch} (hw : Sound cs val w) (k : Key)
    (v : Nat) : Sound cs (upd val k v) (wake (upd val k v) k w) := by
  cases w with
  | queued => trivial
  | blocked c =>
    simp only [wake]
    split
    · trivial
    · rename_i h
      refine ⟨hw.1, ?_⟩
      by_cases hk : c.key = k
      · simpa [hk] using h
      · simpa [holdsAt, upd, hk] using hw.2

/-- A write that leaves the blocker false keeps the watch. -/
theorem wake_stays {val : Vals} {c : Condition} (k : Key) (h : holdsAt val c = false) :
    wake val k (.blocked c) = .blocked c := by
  simp [wake, h]

theorem select_sound {cs : List Condition} {val : Vals} {w : Watch} (hw : Sound cs val w) :
    (select cs val w).1 = oracle cs val ∧ Sound cs val (select cs val w).2 := by
  cases w with
  | queued => rw [select_queued]; exact ⟨rfl, firstFail_sound cs val⟩
  | blocked c => exact ⟨(oracle_false hw).symm, hw⟩

/-! ## Traces of one build -/

/-- Candidate `i`'s conditions. -/
abbrev Conds := Nat → List Condition

/-- Candidate `i`'s watch. -/
abbrev Watches := Nat → Watch

/-- Every watch queued: the start of a build. -/
def fresh : Watches := fun _ => .queued

def setW (ws : Watches) (i : Nat) (w : Watch) : Watches := fun j => if j = i then w else ws j

inductive Ev where
  | write (k : Key) (v : Nat)
  | select (i : Nat)

/-- The answers of the strategy's selections over a trace. -/
def answers (cs : Conds) : Vals → Watches → List Ev → List Bool
  | _, _, [] => []
  | val, ws, .write k v :: evs =>
    answers cs (upd val k v) (fun i => wake (upd val k v) k (ws i)) evs
  | val, ws, .select i :: evs =>
    (select (cs i) val (ws i)).1 :: answers cs val (setW ws i (select (cs i) val (ws i)).2) evs

/-- The values and the watches after a trace. -/
def reach (cs : Conds) : Vals → Watches → List Ev → Vals × Watches
  | val, ws, [] => (val, ws)
  | val, ws, .write k v :: evs =>
    reach cs (upd val k v) (fun i => wake (upd val k v) k (ws i)) evs
  | val, ws, .select i :: evs => reach cs val (setW ws i (select (cs i) val (ws i)).2) evs

/-- The values after a trace. -/
def vals : Vals → List Ev → Vals
  | val, [] => val
  | val, .write k v :: evs => vals (upd val k v) evs
  | val, .select _ :: evs => vals val evs

/-- The oracle's answers over a trace. -/
def oracleTrace (cs : Conds) : Vals → List Ev → List Bool
  | _, [] => []
  | val, .write k v :: evs => oracleTrace cs (upd val k v) evs
  | val, .select i :: evs => oracle (cs i) val :: oracleTrace cs val evs

def AllSound (cs : Conds) (val : Vals) (ws : Watches) : Prop := ∀ i, Sound (cs i) val (ws i)

theorem fresh_sound (cs : Conds) (val : Vals) : AllSound cs val fresh := fun _ => trivial

theorem setW_sound {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws) (i : Nat) :
    AllSound cs val (setW ws i (select (cs i) val (ws i)).2) := by
  intro j
  simp only [setW]
  split
  · subst j; exact (select_sound (h _)).2
  · exact h j

/-- From any sound watches, every selection of any trace answers as the oracle. -/
theorem answers_sound (cs : Conds) : ∀ (evs : List Ev) {val : Vals} {ws : Watches},
    AllSound cs val ws → answers cs val ws evs = oracleTrace cs val evs
  | [], _, _, _ => rfl
  | .write k v :: evs, _, _, h => answers_sound cs evs (fun i => wake_sound (h i) k v)
  | .select i :: evs, _, _, h => by
    simp only [answers, oracleTrace, (select_sound (h i)).1, answers_sound cs evs (setW_sound h i)]

theorem answers_eq_oracle (cs : Conds) (val : Vals) (evs : List Ev) :
    answers cs val fresh evs = oracleTrace cs val evs :=
  answers_sound cs evs (fresh_sound cs val)

/-- A new build at the values `val` answers as `fresh` from any sound watches: what an earlier
build left does not matter. -/
theorem rebuild_indep {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws)
    (evs : List Ev) : answers cs val ws evs = answers cs val fresh evs := by
  rw [answers_sound cs evs h, answers_eq_oracle]

theorem reach_sound (cs : Conds) : ∀ (evs : List Ev) {val : Vals} {ws : Watches},
    AllSound cs val ws → AllSound cs (reach cs val ws evs).1 (reach cs val ws evs).2
  | [], _, _, h => h
  | .write k v :: evs, _, _, h => reach_sound cs evs (fun i => wake_sound (h i) k v)
  | .select i :: evs, _, _, h => reach_sound cs evs (setW_sound h i)

/-- After any trace from sound watches, once candidate `i`'s conditions all hold its watch is
queued and a selection picks it. -/
theorem available {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws)
    (evs : List Ev) (i : Nat) (ho : oracle (cs i) (reach cs val ws evs).1 = true) :
    (reach cs val ws evs).2 i = .queued ∧
      (select (cs i) (reach cs val ws evs).1 ((reach cs val ws evs).2 i)).1 = true := by
  have hs := reach_sound cs evs h i
  revert hs ho
  cases (reach cs val ws evs).2 i with
  | queued => intro ho _; exact ⟨rfl, by rw [select_queued]; exact ho⟩
  | blocked c => intro ho hs; simp [oracle_false hs] at ho

theorem oracleTrace_perm {cs cs' : Conds} (h : ∀ i, (cs i).Perm (cs' i)) :
    ∀ (evs : List Ev) (val : Vals), oracleTrace cs val evs = oracleTrace cs' val evs
  | [], _ => rfl
  | .write k v :: evs, val => oracleTrace_perm h evs (upd val k v)
  | .select i :: evs, val => by
    have : oracle (cs i) val = oracle (cs' i) val := by
      rw [oracle, oracle, Bool.eq_iff_iff, List.all_eq_true, List.all_eq_true]
      simp only [(h i).mem_iff]
    simp only [oracleTrace, this, oracleTrace_perm h evs val]

/-- The answers do not depend on the order of each candidate's conditions. -/
theorem answers_perm {cs cs' : Conds} (h : ∀ i, (cs i).Perm (cs' i)) (val : Vals)
    (evs : List Ev) : answers cs val fresh evs = answers cs' val fresh evs := by
  rw [answers_eq_oracle, answers_eq_oracle, oracleTrace_perm h]

theorem oracleTrace_append (cs : Conds) : ∀ (pre post : List Ev) (val : Vals),
    oracleTrace cs val (pre ++ post) = oracleTrace cs val pre ++ oracleTrace cs (vals val pre) post
  | [], _, _ => rfl
  | .write k v :: pre, post, val => oracleTrace_append cs pre post (upd val k v)
  | .select i :: pre, post, val => by
    simp only [List.cons_append, oracleTrace, vals, oracleTrace_append cs pre post val]

/-- Removing a predicate check and its answer leaves all other answers unchanged.
The trace keeps every write, including any committed effects of execution. -/
theorem select_inert {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws)
    (pre post : List Ev) (j : Nat) :
    (answers cs val ws (pre ++ .select j :: post)).eraseIdx (answers cs val ws pre).length =
      answers cs val ws (pre ++ post) := by
  simp only [answers_sound cs _ h, oracleTrace_append, oracleTrace]
  rw [List.eraseIdx_append_of_length_le (Nat.le_refl _), Nat.sub_self, List.eraseIdx_cons_zero]

/-! ## Committed batches -/

namespace Commit

abbrev Writes := List (Key × Nat)

/-- A simulated batch of writes, kept or excluded by the executor, or a check of a candidate. -/
inductive Step where
  | attempt (kept : Bool) (changes : Writes)
  | check (i : Nat)

def writes (xs : Writes) : List Ev := xs.map fun p => .write p.1 p.2

/-- The kept writes and the checks. -/
def history : List Step → List Ev
  | [] => []
  | .attempt true xs :: rest => writes xs ++ history rest
  | .attempt false _ :: rest => history rest
  | .check i :: rest => .select i :: history rest

/-- The values and watches after one step: a simulated batch moves both provisionally, and the
result replaces them only when the batch is kept. -/
def step (cs : Conds) (val : Vals) (ws : Watches) : Step → Vals × Watches
  | .attempt kept xs => if kept then reach cs val ws (writes xs) else (val, ws)
  | .check i => (val, setW ws i (select (cs i) val (ws i)).2)

/-- The checks' answers over the steps. -/
def run (cs : Conds) : Vals → Watches → List Step → List Bool
  | _, _, [] => []
  | val, ws, .attempt kept xs :: rest =>
    run cs (step cs val ws (.attempt kept xs)).1 (step cs val ws (.attempt kept xs)).2 rest
  | val, ws, .check i :: rest =>
    (select (cs i) val (ws i)).1 :: run cs val (step cs val ws (.check i)).2 rest

/-- The values and watches after the steps. -/
def after (cs : Conds) : Vals → Watches → List Step → Vals × Watches
  | val, ws, [] => (val, ws)
  | val, ws, s :: rest => after cs (step cs val ws s).1 (step cs val ws s).2 rest

theorem batch (cs : Conds) (xs : Writes) (tail : List Ev) (val : Vals) (ws : Watches) :
    answers cs val ws (writes xs ++ tail) =
      answers cs (reach cs val ws (writes xs)).1 (reach cs val ws (writes xs)).2 tail ∧
    reach cs val ws (writes xs ++ tail) =
      reach cs (reach cs val ws (writes xs)).1 (reach cs val ws (writes xs)).2 tail := by
  induction xs generalizing val ws with
  | nil => exact ⟨rfl, rfl⟩
  | cons p xs ih =>
    simp only [writes, List.map_cons, List.cons_append, reach, answers]
    exact ih _ _

theorem committed_only (cs : Conds) (steps : List Step) (val : Vals) (ws : Watches) :
    run cs val ws steps = answers cs val ws (history steps) ∧
      after cs val ws steps = reach cs val ws (history steps) := by
  induction steps generalizing val ws with
  | nil => exact ⟨rfl, rfl⟩
  | cons s rest ih =>
    cases s with
    | check i =>
      simp only [run, after, step, history, answers, reach]
      exact ⟨by rw [(ih _ _).1], (ih _ _).2⟩
    | attempt kept xs =>
      cases kept with
      | false => exact ih val ws
      | true =>
        simp only [run, after, step, history, ite_true, (batch cs xs _ val ws).1,
          (batch cs xs _ val ws).2]
        exact ih _ _

/-- Every check answers as the oracle on the kept writes alone. -/
theorem run_exact {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws)
    (steps : List Step) : run cs val ws steps = oracleTrace cs val (history steps) := by
  rw [(committed_only cs steps val ws).1, answers_sound cs _ h]

/-- An excluded simulation has no effect on any later check. -/
theorem excluded_inert (cs : Conds) (val : Vals) (ws : Watches) (pre post : List Step)
    (xs : Writes) :
    run cs val ws (pre ++ .attempt false xs :: post) = run cs val ws (pre ++ post) := by
  rw [(committed_only cs _ val ws).1, (committed_only cs _ val ws).1]
  have he : history (pre ++ .attempt false xs :: post) = history (pre ++ post) := by
    induction pre with
    | nil => rfl
    | cons s rest ih =>
      cases s with
      | check => simp only [List.cons_append, history, ih]
      | attempt k ys => cases k <;> simp only [List.cons_append, history, ih]
  rw [he]

/-- After any steps, once candidate `i`'s conditions all hold at the committed values, its watch
is queued and a check picks it. -/
theorem run_available {cs : Conds} {val : Vals} {ws : Watches} (h : AllSound cs val ws)
    (steps : List Step) (i : Nat) (ho : oracle (cs i) (after cs val ws steps).1 = true) :
    (after cs val ws steps).2 i = .queued ∧
      (select (cs i) (after cs val ws steps).1 ((after cs val ws steps).2 i)).1 = true := by
  rw [(committed_only cs steps val ws).2] at ho ⊢
  exact available h _ i ho

end Commit

/-! ## Examples -/

/-- `storage slot = 1`. -/
def setTo1 (slot : Nat) : Condition := ⟨.storage slot, Field.full, .equal 1⟩

def zero : Vals := fun _ => 0

/-- Candidate 0 needs slots 1 and 2 set, candidate 1 needs slot 1 set. -/
def two : Conds := fun i => if i = 0 then [setTo1 1, setTo1 2] else [setTo1 1]

/-- A false wake: a write queues candidate 0, a write back leaves it queued though it fails, and
the next selection rejects it and rearms. -/
theorem queued_may_fail :
    (reach (fun _ => [setTo1 1]) zero fresh
        [.select 0, .write (.storage 1) 1, .write (.storage 1) 0]).2 0 = .queued ∧
    oracle [setTo1 1] (upd (upd zero (.storage 1) 1) (.storage 1) 0) = false ∧
    (reach (fun _ => [setTo1 1]) zero fresh
        [.select 0, .write (.storage 1) 1, .write (.storage 1) 0, .select 0]).2 0 =
      .blocked (setTo1 1) := by
  decide +kernel

/-- Restoration: after a false wake rearms candidate 1 on slot 1, setting it again picks it. -/
theorem restored :
    answers two zero fresh
      [.select 1, .write (.storage 1) 1, .write (.storage 1) 0, .select 1,
       .write (.storage 1) 1, .select 1] = [false, false, true] := by
  decide +kernel

/-- Both candidates watch slot 1 and both are queued by one write; candidate 0 is rejected on
slot 2, rearms on it, and is picked once slot 2 is set. -/
theorem second_condition :
    answers two zero fresh
      [.select 0, .select 1, .write (.storage 1) 1, .select 0, .select 1,
       .write (.storage 2) 1, .select 0] = [false, false, false, true, true] := by
  decide +kernel

/-- Two simulations clear slot 1 after it is set; only the kept one delays candidate 1. -/
theorem excluded_example :
    Commit.run two zero fresh
        [.attempt true [(.storage 1, 1)], .check 1, .attempt false [(.storage 1, 0)], .check 1,
         .attempt true [(.storage 1, 0)], .check 1, .attempt true [(.storage 1, 1)], .check 1] =
      [true, true, false, true] := by
  decide +kernel

end Mempool.Selection.Eligibility
