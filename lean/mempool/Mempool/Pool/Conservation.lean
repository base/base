import Mempool.Pool.Invariants

/-!
# What leaves the pool, and what the wake index files

1. `apply_conservation`: nothing leaves the pool silently. For every input, the hashes the pool
   holds after it and those it reports removed are, as a multiset, those it held before and the
   newcomer an admission added. The actor rechecks or undoes each removal by its reason, so a
   transaction missing from both lists would be lost without a trace.
2. `rewind_no_included`: rewinding a block reports no transaction as included, so the actor
   never undoes an inclusion while moving away from the block that made it.
3. `wake_complete`: filing a wakeable transaction under an unmet condition misses no wake. Any
   state where all its conditions hold flips that condition, so the value of its key differs,
   and a build that writes the key to reach that state visits it. The proof holds for any unmet
   condition on a state key. That the pool picks the first one, as the Rust index does, is
   checked by the differential test, not proved here.
4. `wakeable_eligible`: a transaction that is its lane's first Parked one, in order, behind a
   Ready lane prefix, waiting only on conditions, each unmet one a predicate on a state key, is
   wakeable, filed under one of its unmet predicate conditions. The hypotheses read the pool and
   the state alone: no earlier build's report can keep such a transaction out of the index.
-/

namespace Mempool

open List

/-! ## 1. Conservation -/

/-- The hash an input adds to the pool: an admission's newcomer, when the pool held no
transaction with its hash and held it. -/
def admitted (p : Pool) : Input → Option Admission → List Nat
  | .admit t _, some .held => if p.txs.any (fun e => e.hash == t.hash) then [] else [t.hash]
  | _, _ => []

theorem removeWhere_perm (es : List Entry) (r : Entry → Option Removal) :
    ((removeWhere es r).1.map Entry.hash ++ (removeWhere es r).2.map Prod.fst).Perm
      (es.map Entry.hash) := by
  induction es with
  | nil => simp [removeWhere]
  | cons e rest ih =>
    simp only [removeWhere] at ih ⊢
    cases h : r e with
    | none =>
      simp only [List.filter_cons, h, Option.isNone_none, ↓reduceIte, List.filterMap_cons,
        List.map_cons, List.cons_append]
      exact ih.cons _
    | some why =>
      simp only [List.filter_cons, h, Option.isNone_some, Bool.false_eq_true, ↓reduceIte,
        List.filterMap_cons, Option.map_some, List.map_cons]
      exact perm_middle.trans (ih.cons _)

/-- Two removal stages in a row conserve what one conserves. -/
theorem perm_stages {a b c r₁ r₂ : List Nat} (h₁ : (b ++ r₁).Perm a) (h₂ : (c ++ r₂).Perm b) :
    (c ++ (r₁ ++ r₂)).Perm a := by
  have : (c ++ (r₁ ++ r₂)).Perm (c ++ r₂ ++ r₁) := by
    rw [List.append_assoc]
    exact (perm_append_comm).append_left c
  exact this.trans ((h₂.append_right r₁).trans h₁)

theorem envStage_perm (old : Env) (w : World) (es : List Entry) :
    ((envStage old w es).1.map Entry.hash ++ (envStage old w es).2.map Prod.fst).Perm
      (es.map Entry.hash) := by
  simp only [envStage, List.map_append]
  exact perm_stages (removeWhere_perm _ _) (removeWhere_perm _ _)

theorem step_perm (old new : World) (ext : Bool) (inc on : List Nat) (es : List Entry) :
    ((step old new ext inc on es).1.map Entry.hash ++
      (step old new ext inc on es).2.map Prod.fst).Perm (es.map Entry.hash) := by
  simp only [step, List.map_append]
  exact perm_stages (perm_stages (removeWhere_perm _ _) (removeWhere_perm _ _))
    (envStage_perm _ _ _)


/-! ### Admission: the victims are distinct pooled hashes -/

/-- The victims and the replaced transaction name distinct pooled transactions. -/
def Ctx.Distinct (x : Ctx) (vs : List Nat) : Prop :=
  (vs ++ x.replaced.toList).Nodup ∧ ∀ h ∈ vs, h ∈ x.es.map Entry.hash

theorem Ctx.distinct_evict (x : Ctx) (hes : (x.es.map Entry.hash).Nodup) (v : Entry)
    {vs : List Nat} (hd : x.Distinct vs) : x.Distinct (x.evict v vs) := by
  obtain ⟨hnd, hmem⟩ := hd
  let P := fun u : Entry => u.lane == v.lane && decide (v.nonce ≤ u.nonce) && !x.freed vs u.hash
  have hnew : ((x.es.filter P).map Entry.hash).Nodup := by
    exact hes.sublist (List.filter_sublist.map _)
  have hfree : ∀ h ∈ (x.es.filter P).map Entry.hash, x.freed vs h = false := by
    intro h hh
    simp only [List.mem_map, List.mem_filter, P, Bool.and_eq_true, Bool.not_eq_true'] at hh
    obtain ⟨u, ⟨_, _, hu⟩, rfl⟩ := hh
    exact hu
  refine ⟨?_, ?_⟩
  · simp only [Ctx.evict]
    rw [List.append_assoc, List.nodup_append, List.nodup_append]
    rw [List.nodup_append] at hnd
    refine ⟨hnd.1, ⟨hnew, hnd.2.1, ?_⟩, ?_⟩
    · intro a ha b hb hab
      subst hab
      have := hfree a ha
      cases hr : x.replaced <;> simp_all [Ctx.freed]
    · intro a ha b hb hab
      subst hab
      rcases List.mem_append.mp hb with hb | hb
      · have := hfree a hb
        simp_all [Ctx.freed]
      · exact hnd.2.2 a ha a hb rfl
  · intro h hh
    simp only [Ctx.evict, List.mem_append] at hh
    rcases hh with hh | hh
    · exact hmem h hh
    · simp only [List.mem_map, List.mem_filter] at hh ⊢
      obtain ⟨u, ⟨hu, _⟩, rfl⟩ := hh
      exact ⟨u, hu, rfl⟩

theorem Ctx.capEvict_distinct (x : Ctx) (hes : (x.es.map Entry.hash).Nodup) :
    ∀ (accts : List Addr) (vs vs' : List Nat), x.Distinct vs → x.capEvict accts vs = .ok vs' →
      x.Distinct vs'
  | [], vs, vs', hd, h => by simp [Ctx.capEvict] at h; subst h; exact hd
  | a :: rest, vs, vs', hd, h => by
    unfold Ctx.capEvict at h
    dsimp only at h
    split at h
    · exact x.capEvict_distinct hes rest _ _ hd h
    split at h
    · simp at h
    split at h
    · simp at h
    exact x.capEvict_distinct hes rest _ _ (x.distinct_evict hes _ hd) h

theorem Ctx.scan_distinct (x : Ctx) (hes : (x.es.map Entry.hash).Nodup) :
    ∀ (l : List Entry) (n : Nat) (vs vs' : List Nat), x.Distinct vs → x.scan l n vs = .ok vs' →
      x.Distinct vs'
  | [], _, _, _, _, h => by simp [Ctx.scan] at h
  | e :: rest, n, vs, vs', hd, h => by
    unfold Ctx.scan at h
    split at h
    · simp at h
    split at h
    · simp at h
    split at h
    · exact x.scan_distinct hes rest _ _ _ hd h
    dsimp only at h
    split at h
    · exact x.scan_distinct hes rest _ _ _ hd h
    have hd' := x.distinct_evict hes e hd
    split at h
    · simp at h; subst h; exact hd'
    · exact x.scan_distinct hes rest _ _ _ hd' h

theorem Ctx.room_distinct (x : Ctx) (hes : (x.es.map Entry.hash).Nodup)
    (hrep : (x.replaced.toList).Nodup) {vs : List Nat} (h : x.room = .ok vs) : x.Distinct vs := by
  unfold Ctx.room at h
  split at h
  · simp at h
  rename_i vs₀ hcap
  have hd₀ := x.capEvict_distinct hes _ _ _ ⟨by simpa using hrep, by simp⟩ hcap
  split at h
  · simp at h
  simp only [Except.ok.injEq] at h
  subst h
  rename_i hroom
  unfold Ctx.makeRoom at hroom
  split at hroom
  · simp at hroom; subst hroom; exact hd₀
  · exact x.scan_distinct hes _ _ _ _ hd₀ hroom

/-- The pooled hashes an admission keeps, with its victims and the replaced transaction, are the
pooled hashes. -/
theorem held_perm (x : Ctx) (hes : (x.es.map Entry.hash).Nodup)
    (hrep : ∀ h ∈ x.replaced.toList, h ∈ x.es.map Entry.hash) {vs : List Nat}
    (hd : x.Distinct vs) :
    ((x.es.filter (fun e => !x.freed vs e.hash)).map Entry.hash ++
      (vs ++ x.replaced.toList)).Perm (x.es.map Entry.hash) := by
  have hsplit := filter_append_perm (fun h => !x.freed vs h) (x.es.map Entry.hash)
  rw [List.filter_map, List.filter_map] at hsplit
  refine Perm.trans (Perm.append_left _ ?_) hsplit
  rw [← List.filter_map]
  refine (perm_ext_iff_of_nodup hd.1 (hes.sublist List.filter_sublist)).mpr ?_
  intro h
  simp only [List.mem_append, List.mem_filter, Bool.not_not, Ctx.freed, Bool.or_eq_true,
    beq_iff_eq, List.contains_iff_mem]
  constructor
  · rintro (hv | hr)
    · exact ⟨hd.2 h hv, Or.inr hv⟩
    · refine ⟨hrep h hr, Or.inl ?_⟩
      cases hx : x.replaced <;> simp_all
  · rintro ⟨_, hr | hv⟩
    · right; simp [hr]
    · left; exact hv

theorem admit_perm (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool)
    (hes : (p.txs.map Entry.hash).Nodup) :
    let (a, p', r) := admit c w p t stale
    (p'.txs.map Entry.hash ++ r.map Prod.fst).Perm
      (p.txs.map Entry.hash ++ admitted p (.admit t stale) (some a)) := by
  unfold admit
  dsimp only
  split
  · rename_i e he
    have hany : p.txs.any (fun e => e.hash == t.hash) = true :=
      List.any_eq_true.mpr ⟨e, List.mem_of_find?_eq_some he, by simpa using List.find?_some he⟩
    split <;> simp [admitted, hany]
  rename_i hnone
  have hany : p.txs.any (fun e => e.hash == t.hash) = false := by
    rw [Bool.eq_false_iff]
    intro h
    obtain ⟨e, he, heq⟩ := List.any_eq_true.mp h
    exact List.find?_eq_none.mp hnone e he heq
  repeat (first
    | focus (simp [admitted]; done)
    | split
    | dsimp only)
  rename_i vs hroom
  let x := admitCtx c w p t
  have hrep : ∀ h ∈ x.replaced.toList, h ∈ x.es.map Entry.hash := by
    intro h hh
    simp only [x, admitCtx, Option.mem_toList, Option.map_eq_some_iff] at hh
    obtain ⟨e, he, rfl⟩ := hh
    exact List.mem_map_of_mem (List.mem_of_find?_eq_some he)
  have hd := x.room_distinct hes (by cases x.replaced <;> simp) hroom
  have key := held_perm x hes hrep hd
  simp only [admitted, hany, Bool.false_eq_true, ↓reduceIte, List.map_append, List.map_map,
    Function.comp_def, List.map_cons, List.map_nil]
  have hr : (vs.map fun h => (h, Removal.evicted)).map Prod.fst ++
      ((p.txs.find? (fun e => sameReplaySlot e.tx t)).map
        (fun e => (e.hash, Removal.replaced))).toList.map Prod.fst = vs ++ x.replaced.toList := by
    simp only [x, admitCtx]
    cases p.txs.find? (fun e => sameReplaySlot e.tx t) <;> simp [List.map_map, Function.comp_def]
  simp only [List.map_map, Function.comp_def] at hr
  rw [List.append_assoc, hr]
  have : ((p.txs.filter fun e => !x.freed vs e.hash).map Entry.hash ++ [t.hash] ++
      (vs ++ x.replaced.toList)).Perm
      ((p.txs.filter fun e => !x.freed vs e.hash).map Entry.hash ++
        (vs ++ x.replaced.toList) ++ [t.hash]) := by
    rw [List.append_assoc, List.append_assoc]
    exact Perm.append_left _ perm_append_comm
  refine Perm.trans ?_ (this.trans (key.append_right _))
  simp [Entry.hash, x]

/-- **Nothing leaves the pool silently.** For every input to a pool whose hashes are unique, as
in every reachable state (`run_inv`), the hashes the pool holds after it and the hashes it reports
removed are, as a multiset, the hashes it held before and the newcomer an admission added. -/
theorem apply_conservation (s : State) (i : Input) (h : Inv s) :
    let (s', a, r) := s.apply i
    (s'.pool.txs.map Entry.hash ++ r.map Prod.fst).Perm
      (s.pool.txs.map Entry.hash ++ admitted s.pool i a) := by
  have hes : (s.pool.txs.map Entry.hash).Nodup := by
    have := h.1
    rw [List.map_map] at this
    exact this
  cases i with
  | admit t stale =>
    simp only [State.apply]
    exact admit_perm _ _ _ _ _ hes
  | step w ext inc on =>
    simp only [State.apply, admitted, List.append_nil]
    exact step_perm _ _ _ _ _ _
  | env e =>
    simp only [State.apply, admitted, List.append_nil]
    exact envStage_perm _ _ _
  | reject hash =>
    simp only [State.apply, State.withTxs, admitted, List.append_nil]
    exact removeWhere_perm _ _
  | resync w =>
    simp [State.apply, admitted, List.map_map, Function.comp_def]

/-! ## 2. A rewind includes nothing -/

/-- Rewinding a block reports no transaction as included. -/
theorem rewind_no_included (old new : World) (inc on : List Nat) (es : List Entry) :
    ∀ y ∈ (step old new false inc on es).2, y.2 ≠ .included := by
  intro y hy
  simp only [step, envStage, removeWhere, List.mem_append, List.mem_filterMap,
    Bool.false_and, Bool.false_eq_true, ↓reduceIte] at hy
  rcases hy with (⟨e, _, he⟩ | ⟨e, _, he⟩) | (⟨e, _, he⟩ | ⟨e, _, he⟩) <;>
    (obtain ⟨r, hr, rfl⟩ := Option.map_eq_some_iff.mp he
     revert hr
     split <;> intro hr <;> simp at hr <;> (try obtain ⟨-, hr⟩ := hr) <;> (try subst hr) <;> simp)

/-! ## 3. Wake completeness -/

/-- **Filing under an unmet condition misses no wake.** A wakeable transaction is filed under a
condition on a state key that fails now. In any state where all its conditions hold, that
condition holds, so the value of its key differs: a build whose writes reach such a state writes
that key, and the wake index visits the transaction. The last conjunct follows from the two
before it and is stated for use. Nothing here depends on which unmet condition is picked: that
the model files the first one, as the Rust index does, is a rule the differential test checks
(the mutant that files the last one is killed by the test alone). The run-level guarantee, that
the writes of a block that make the filed condition true queue the transaction, is
`Selection.wake_complete_run`. -/
theorem wake_complete {es : List Entry} {w w' : World} {e : Entry} {c : Condition}
    (h : wakeable es w e = some c) (hall : (live w' e).all (·.2.2) = true) :
    c.key.isState = true ∧ c.holds (w.value c.key) = false ∧ c.holds (w'.value c.key) = true ∧
      w.value c.key ≠ w'.value c.key := by
  unfold wakeable at h
  split at h
  · simp at h
  split at h
  · simp at h
  split at h
  · simp at h
  dsimp only at h
  split at h
  · rename_i hstate
    obtain ⟨⟨c', k, b⟩, hhead, rfl⟩ := Option.map_eq_some_iff.mp h
    have hmem : (c', k, b) ∈ (live w e).filter (fun (_, _, h) => !h) := List.mem_of_head? hhead
    have hst := List.all_eq_true.mp hstate _ hmem
    simp only [List.mem_filter, live, List.mem_map, Bool.not_eq_true'] at hmem
    obtain ⟨⟨⟨q, kq⟩, hq, hqeq⟩, hfalse⟩ := hmem
    simp only [Prod.mk.injEq] at hqeq
    obtain ⟨rfl, rfl, rfl⟩ := hqeq
    simp only [Bool.and_eq_true, beq_iff_eq] at hst
    have hw' := List.all_eq_true.mp hall (q, kq, q.holds (w'.value q.key))
      (List.mem_map.mpr ⟨(q, kq), hq, rfl⟩)
    simp only at hw' hfalse
    refine ⟨hst.2, hfalse, hw', fun heq => ?_⟩
    rw [heq, hw'] at hfalse
    contradiction
  · simp at h

/-! ## 4. Eligibility reads the current state alone -/

/-- **An otherwise eligible transaction is wakeable.** A Parked transaction in order, whose lane
prefix before it is Ready, that waits only on conditions, each unmet one a predicate on a state
key, is filed under one of its unmet predicate conditions. Every hypothesis is a property of the
pool and the state now: what a build at this head or an earlier one reported about it does not
enter. -/
theorem wakeable_eligible {es : List Entry} {w : World} {e : Entry}
    (hready : ready es w e = false) (hcont : contiguous es w e = true)
    (hprefix : ∀ u ∈ laneOf es e, u.nonce < e.nonce → ready es w u = true)
    (hwaits : waits es w e = ⟨false, false, true⟩)
    (hunmet : ∀ x ∈ live w e, x.2.2 = false → x.2.1 = .predicate ∧ x.1.key.isState = true) :
    ∃ c, wakeable es w e = some c ∧ (c, .predicate, false) ∈ live w e := by
  have hall : (laneOf es e).all (fun u => !decide (u.nonce < e.nonce) || ready es w u) = true := by
    rw [List.all_eq_true]
    intro u hu
    by_cases hn : u.nonce < e.nonce
    · simp [hprefix u hu hn]
    · simp [hn]
  have hcond := congrArg Waits.condition hwaits
  simp only [waits, List.any_eq_true] at hcond
  obtain ⟨x, hx, hxu⟩ := hcond
  have hx2 : x.2.2 = false := by simp at hxu; exact hxu.2
  unfold wakeable
  simp only [hready, hcont, hall, hwaits, Bool.not_true, Bool.or_false, Bool.false_eq_true,
    ite_false, bne_self_eq_false]
  generalize hf : (live w e).filter (fun (_, _, h) => !h) = unmet
  have hmem : ∀ y ∈ unmet, y ∈ live w e ∧ y.2.2 = false := by
    intro y hy
    rw [← hf] at hy
    simpa using List.mem_filter.mp hy
  have hst : unmet.all (fun (p, k, _) => k == .predicate && p.key.isState) = true := by
    rw [List.all_eq_true]
    intro y hy
    obtain ⟨hy, hy2⟩ := hmem y hy
    obtain ⟨h1, h2⟩ := hunmet y hy hy2
    simp [h1, h2]
  simp only [hst, ite_true]
  cases unmet with
  | nil =>
    have : x ∈ (live w e).filter (fun (_, _, h) => !h) := List.mem_filter.mpr ⟨hx, by simp [hx2]⟩
    rw [hf] at this
    simp at this
  | cons y ys =>
    obtain ⟨hy, hy2⟩ := hmem y (List.mem_cons_self ..)
    obtain ⟨h1, -⟩ := hunmet y hy hy2
    refine ⟨y.1, rfl, ?_⟩
    have : y = (y.1, .predicate, false) := by
      obtain ⟨a, b, c⟩ := y
      simp only at h1 hy2
      rw [h1, hy2]
    rw [← this]
    exact hy

end Mempool
