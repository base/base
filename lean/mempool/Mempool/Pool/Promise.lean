import Mempool.Pool.Invariants

/-!
# The newcomer's promised standing

Admission compares every victim with the standing the newcomer is promised before any eviction
(`newcomerStanding`). `admit_promise`: once admitted, the newcomer has that rank, arrival and
nonce, and is Ready if it was promised Ready. Evictions can only free funds, so a newcomer
promised Parked may end up Ready: the promise never overstates the newcomer, which is what makes
"evict only below the newcomer" (`admit_evicts_lower`) hold for the standing it actually gets.
-/

namespace Mempool

/-! ## Readiness only depends on the lane prefix and the funding before it -/

/-- `v` is a later transaction of `z`'s lane. -/
def later (z v : Entry) : Bool := v.lane == z.lane && decide (z.nonce < v.nonce)

theorem fundsFirst_later {L : List Entry} {u v : Entry} (hu : u ∈ L) (hl : u.lane = v.lane)
    (hn : u.nonce < v.nonce) : fundsFirst L v u = false := by
  have := arrival_mono (es := L) hu hl (Nat.le_of_lt hn)
  simp only [fundsFirst, Bool.or_eq_false_iff, decide_eq_false_iff_not, Bool.and_eq_false_iff,
    beq_eq_false_iff_ne]
  omega

theorem contiguous_of_prefix {L L' : List Entry} {w : World} {z : Entry}
    (h : lanePrefix L' z = lanePrefix L z) : contiguous L' w z = contiguous L w z := by
  have below : ∀ L : List Entry, (laneOf L z).filter (fun u => decide (u.nonce < z.nonce)) =
      (lanePrefix L z).filter (fun u => decide (u.nonce < z.nonce)) := by
    intro L
    simp only [laneOf, lanePrefix, List.filter_filter]
    apply List.filter_congr
    intro u _
    by_cases h1 : u.nonce < z.nonce <;> simp [h1] <;> omega
  simp only [contiguous, below, h]

variable {L1 L0 : List Entry} {w : World} {z : Entry}

/-- `L1` agrees with `L0` on `z`'s lane prefix and on what funds before it: apart from later
transactions of `z`'s lane, it is a sublist of `L0` whose lane prefixes are those of `L0`. -/
structure Agrees (L1 L0 : List Entry) (z : Entry) : Prop where
  sub : (L1.filter (fun v => !later z v)).Sublist (L0.filter (fun v => !later z v))
  prefixes : ∀ v ∈ L1, later z v = false → lanePrefix L1 v = lanePrefix L0 v
  mem : z ∈ L1

theorem Agrees.fundSum_le (h : Agrees L1 L0 z) (w : World) (a : Addr) {u : Entry}
    (hu1 : u ∈ L1) (hu0 : u ∈ L0) (hl : u.lane = z.lane) (hn : u.nonce ≤ z.nonce) :
    fundSum L1 w a u ≤ fundSum L0 w a u := by
  have hlu : later z u = false := by simp [later]; omega
  have harr : arrival L1 u = arrival L0 u := by unfold arrival; rw [h.prefixes u hu1 hlu]
  have drop : ∀ L : List Entry, u ∈ L → L.filter (fun v => v.tx.accounts.contains a &&
      contiguous L w v && fundsFirst L v u) = (L.filter (fun v => !later z v)).filter
        (fun v => v.tx.accounts.contains a && contiguous L w v && fundsFirst L v u) := by
    intro L huL
    rw [List.filter_filter]
    apply List.filter_congr
    intro v _
    cases hv : later z v
    · simp
    · simp only [later, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hv
      simp [fundsFirst_later huL (hl.trans hv.1.symm) (by omega)]
  unfold fundSum
  rw [drop L1 hu1, drop L0 hu0]
  have hcongr : (L1.filter (fun v => !later z v)).filter
      (fun v => v.tx.accounts.contains a && contiguous L1 w v && fundsFirst L1 v u) =
      (L1.filter (fun v => !later z v)).filter
      (fun v => v.tx.accounts.contains a && contiguous L0 w v && fundsFirst L0 v u) := by
    apply List.filter_congr
    intro v hv
    simp only [List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true] at hv
    have hav : arrival L1 v = arrival L0 v := by unfold arrival; rw [h.prefixes v hv.1 hv.2]
    simp only [fundsFirst, hav, harr, contiguous_of_prefix (w := w) (h.prefixes v hv.1 hv.2)]
  rw [hcongr]
  exact sum_le_of_sublist ((h.sub.filter _).map _)

/-- A transaction Ready in `L0` is Ready in a list that agrees with `L0` on it. -/
theorem Agrees.ready (h : Agrees L1 L0 z) (h0 : ready L0 w z = true) : ready L1 w z = true := by
  have hz : later z z = false := by simp [later]
  have hpz := h.prefixes z h.mem hz
  unfold Mempool.ready at h0 ⊢
  rw [hpz]
  simp only [List.all_eq_true] at h0 ⊢
  intro u hu
  have hu1 : u ∈ lanePrefix L1 z := hpz ▸ hu
  simp only [lanePrefix, List.mem_filter, Bool.and_eq_true, beq_iff_eq,
    decide_eq_true_eq] at hu hu1
  have hlu : later z u = false := by simp [later]; omega
  have hio := contiguous_of_prefix (w := w) (h.prefixes u hu1.1 hlu)
  have := h0 u (by simp [lanePrefix, hu.1, hu.2.1, hu.2.2])
  simp only [Bool.and_eq_true] at this
  have hc0 := this.2
  have hc1 : contiguous L1 w u = true := hio.trans hc0
  simp only [Waits.none, waits, hc0, hc1, Bool.true_and, Bool.and_eq_true, Bool.not_eq_eq_eq_not,
    Bool.not_true, List.any_eq_false, and_true] at this ⊢
  refine ⟨⟨this.1.1, fun a ha => ?_⟩, this.2⟩
  have h1 := this.1.2 a ha
  have h2 := h.fundSum_le w a hu1.1 hu.1 hu.2.1 hu.2.2
  simp only [decide_eq_true_eq] at h1 ⊢
  omega

/-! ## What admission removes -/

namespace Ctx

/-- The pool the newcomer is promised a standing in, before it joins: without the transaction
it replaces. -/
def rest (x : Ctx) : List Entry := x.es.filter (fun e => !(x.replaced == some e.hash))

/-- What admission reads holds in every reachable pool. -/
structure Wf (x : Ctx) : Prop where
  nodup : (x.es.map Entry.hash).Nodup
  replaySlots : x.es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false)
  replaced : x.replaced = (x.es.find? (fun e => sameReplaySlot e.tx x.t)).map (·.hash)

variable {x : Ctx}

theorem eq_of_hash {es : List Entry} (h : (es.map Entry.hash).Nodup) {a b : Entry} (ha : a ∈ es)
    (hb : b ∈ es) (hab : a.hash = b.hash) : a = b := by
  induction es with
  | nil => simp at ha
  | cons e es ih =>
    simp only [List.map_cons, List.nodup_cons, List.mem_map, not_exists, not_and] at h
    rcases List.mem_cons.mp ha with ha' | ha' <;> rcases List.mem_cons.mp hb with hb' | hb'
    · rw [ha', hb']
    · rw [ha'] at hab; exact absurd hab.symm (h.1 b hb')
    · rw [hb'] at hab; exact absurd hab (h.1 a ha')
    · exact ih h.2 ha' hb'

/-- Filtering out the replaced transaction changes nothing a filter false on it reads. -/
theorem Wf.rest_filter (hw : x.Wf) (P : Entry → Bool)
    (hP : ∀ r ∈ x.es, sameReplaySlot r.tx x.t = true → P r = false) :
    x.rest.filter P = x.es.filter P := by
  unfold rest
  rw [List.filter_filter]
  apply List.filter_congr
  intro e he
  cases hr : x.replaced == some e.hash
  · simp
  · rw [hw.replaced] at hr
    cases hf : x.es.find? (fun e => sameReplaySlot e.tx x.t) with
    | none => simp [hf] at hr
    | some r =>
      simp only [hf, Option.map_some, beq_iff_eq, Option.some.injEq] at hr
      have hs := List.find?_some hf
      have := eq_of_hash hw.nodup (List.mem_of_find?_eq_some hf) he hr
      subst this
      simp [hP _ he hs]

/-- A victim not in the newcomer's lane prefix. -/
def away (x : Ctx) (v : Entry) : Prop := v.lane ≠ x.t.lane ∨ x.t.nonce < v.nonce

theorem freed_iff {vs : List Nat} {h : Nat} :
    x.freed vs h = true ↔ x.replaced = some h ∨ h ∈ vs := by
  simp [Ctx.freed]

theorem mem_evict {v : Entry} {vs : List Nat} {h : Nat} :
    h ∈ x.evict v vs ↔ h ∈ vs ∨ ∃ u ∈ x.es, (u.lane = v.lane ∧ v.nonce ≤ u.nonce) ∧
      x.freed vs u.hash = false ∧ u.hash = h := by
  simp [Ctx.evict, and_assoc]

/-- Victims are outside the newcomer's lane prefix, and each takes the rest of its lane. -/
structure Victims (x : Ctx) (vs : List Nat) : Prop where
  away : ∀ v ∈ x.es, v.hash ∈ vs → x.away v
  closed : ∀ v ∈ x.es, v.hash ∈ vs → ∀ u ∈ x.es, u.lane = v.lane → v.nonce ≤ u.nonce →
    x.freed vs u.hash = true

theorem Victims.evict (hw : x.Wf) {vs : List Nat} (h : x.Victims vs) {v : Entry}
    (hv : x.away v) : x.Victims (x.evict v vs) := by
  have hfreed : ∀ h, x.freed vs h = true → x.freed (x.evict v vs) h = true := by
    intro h hh
    rw [freed_iff] at hh ⊢
    rw [mem_evict]
    rcases hh with hh | hh
    · exact Or.inl hh
    · exact Or.inr (Or.inl hh)
  have new : ∀ s ∈ x.es, s.hash ∈ x.evict v vs → s.hash ∈ vs ∨
      (s.lane = v.lane ∧ v.nonce ≤ s.nonce) := by
    intro s hs hc
    rcases mem_evict.mp hc with hc | ⟨s', hs', hl, -, hh⟩
    · exact Or.inl hc
    · have := eq_of_hash hw.nodup hs' hs hh
      subst this
      exact Or.inr hl
  refine ⟨fun s hs hc => ?_, fun s hs hc u hu hl hn => ?_⟩
  · rcases new s hs hc with hc | ⟨hl, hn⟩
    · exact h.away s hs hc
    · simp only [Ctx.away] at hv ⊢
      rw [hl]
      rcases hv with hv | hv
      · exact Or.inl hv
      · exact Or.inr (by omega)
  · rcases new s hs hc with hc | ⟨hl', hn'⟩
    · exact hfreed _ (h.closed s hs hc u hu hl hn)
    · cases hu' : x.freed vs u.hash
      · rw [freed_iff, mem_evict]
        exact Or.inr (Or.inr ⟨u, hu, ⟨hl.trans hl', by omega⟩, hu', rfl⟩)
      · exact hfreed _ hu'

/-- The scan only takes transactions outside the newcomer's lane. -/
theorem Victims.scan (hw : x.Wf) :
    ∀ (l : List Entry) (b : Nat) (vs vs' : List Nat), (∀ e ∈ l, e ∈ x.es) → x.Victims vs →
      x.scan l b vs = .ok vs' → x.Victims vs'
  | [], _, _, _, _, _, h => by simp [Ctx.scan] at h
  | e :: rest, b, vs, vs', hl, hv, h => by
    have hrest : ∀ u ∈ rest, u ∈ x.es := fun u hu => hl u (List.mem_cons_of_mem _ hu)
    unfold Ctx.scan at h
    split at h
    · simp at h
    split at h
    · simp at h
    split at h
    · exact Victims.scan hw rest _ _ _ hrest hv h
    rename_i hskip
    have ha : x.away e := by
      left
      simp only [Bool.or_eq_true, beq_iff_eq, not_or] at hskip
      exact hskip.2
    dsimp only at h
    split at h
    · exact Victims.scan hw rest _ _ _ hrest hv h
    split at h
    · simp at h; subst h; exact hv.evict hw ha
    · exact Victims.scan hw rest _ _ _ hrest (hv.evict hw ha) h

/-- The lane prefix of a transaction below the newcomer's nonce, or in another lane, is the same
in the pool and in the pool the newcomer is promised a standing in. -/
theorem Wf.lanePrefix_rest (hw : x.Wf) {n : Entry} (hn : n.tx = x.t) {v : Entry}
    (hv : v.lane = x.t.lane → v.nonce < x.t.nonce) :
    lanePrefix (x.rest ++ [n]) v = lanePrefix x.es v := by
  have out : ∀ u : Entry, sameReplaySlot u.tx x.t = true →
      (u.lane == v.lane && decide (u.nonce ≤ v.nonce)) = false := by
    intro u hu
    rw [sameReplaySlot_iff] at hu
    by_cases hl : u.lane = v.lane
    · have := hv (hl.symm.trans hu.1)
      have e2 : v.nonce < u.nonce := by show v.nonce < u.tx.nonce; omega
      simp [hl, Nat.not_le.mpr e2]
    · simp [hl]
  unfold lanePrefix
  rw [List.filter_append, hw.rest_filter _ (fun u _ hu => out u hu)]
  have : n.tx.lane = x.t.lane ∧ n.tx.nonce = x.t.nonce := by rw [hn]; exact ⟨rfl, rfl⟩
  simp [out n (sameReplaySlot_iff.mpr this)]

/-- At an account's cap, a victim is Parked and the newcomer Ready, so the victim is not in the
newcomer's lane prefix: that prefix is Ready. -/
theorem Wf.away_of_parked (hw : x.Wf) {n : Entry} (hn : n.tx = x.t)
    (hsN : x.sN = standing (x.rest ++ [n]) x.w n) {vs : List Nat} {v : Entry} (hv : v ∈ x.es)
    (hfree : x.freed vs v.hash = false) (hparked : (x.st v).ready = false)
    (hready : x.sN.ready = true) : x.away v := by
  unfold away
  refine Classical.byContradiction fun hcon => ?_
  simp only [not_or, Classical.not_not, Nat.not_lt] at hcon
  obtain ⟨hl, hle⟩ := hcon
  rcases Nat.lt_or_eq_of_le hle with hlt | heq
  · -- Ready in the promised pool, so Ready in the pool.
    have hnl : n.lane = x.t.lane := by simp [Entry.lane, hn]
    have hnn : n.nonce = x.t.nonce := by simp [Entry.nonce, hn]
    have h0 : ready (x.rest ++ [n]) x.w v = true := by
      rw [hsN] at hready
      exact ready_prefix (hl.trans hnl.symm) (by omega) hready
    have hlater : ∀ u : Entry, sameReplaySlot u.tx x.t = true → later v u = true := by
      intro u hu
      rw [sameReplaySlot_iff] at hu
      have e1 : u.lane = v.lane := hu.1.trans hl.symm
      have e2 : v.nonce < u.nonce := by show v.nonce < u.tx.nonce; omega
      simp [later, e1, e2]
    have agrees : Agrees x.es (x.rest ++ [n]) v :=
      { sub := by
          rw [← hw.rest_filter _ (fun u _ hu => by simp [hlater u hu]), List.filter_append]
          exact List.sublist_append_left _ _
        prefixes := by
          intro u _ hu
          refine (hw.lanePrefix_rest hn (fun hul => ?_)).symm
          simp only [later, Bool.and_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not,
            Nat.not_lt] at hu
          rcases hu with hu | hu
          · exact absurd (hul.trans hl.symm) hu
          · omega
        mem := hv }
    have := agrees.ready h0
    simp only [Ctx.st, standing] at hparked
    rw [this] at hparked
    contradiction
  · -- The same replay slot as the newcomer: it is the replaced transaction, which is freed.
    have hs : sameReplaySlot v.tx x.t = true := sameReplaySlot_iff.mpr ⟨hl, heq⟩
    cases hf : x.es.find? (fun e => sameReplaySlot e.tx x.t) with
    | none => exact absurd hs (by simpa using List.find?_eq_none.mp hf v hv)
    | some r =>
      have hr := List.mem_of_find?_eq_some hf
      have hrs := List.find?_some hf
      by_cases hrv : r = v
      · subst hrv
        have : x.freed vs r.hash = true := by simp [Ctx.freed, hw.replaced, hf]
        rw [this] at hfree
        contradiction
      · rw [sameReplaySlot_iff] at hs hrs
        have h1 : sameReplaySlot r.tx v.tx = true := sameReplaySlot_iff.mpr
          ⟨hrs.1.trans hs.1.symm, hrs.2.trans hs.2.symm⟩
        have h2 : sameReplaySlot v.tx r.tx = true := sameReplaySlot_iff.mpr
          ⟨hs.1.trans hrs.1.symm, hs.2.trans hrs.2.symm⟩
        rcases pairwise_ne hw.replaySlots hr hv hrv with h | h
        · rw [h1] at h; contradiction
        · rw [h2] at h; contradiction

theorem Victims.capEvict (hw : x.Wf) {n : Entry} (hn : n.tx = x.t)
    (hsN : x.sN = standing (x.rest ++ [n]) x.w n) :
    ∀ (accts : List Addr) (vs vs' : List Nat), x.Victims vs → x.capEvict accts vs = .ok vs' →
      x.Victims vs'
  | [], vs, vs', hv, h => by simp [Ctx.capEvict] at h; subst h; exact hv
  | a :: rest, vs, vs', hv, h => by
    unfold Ctx.capEvict at h
    dsimp only at h
    split at h
    · exact Victims.capEvict hw hn hsN rest _ _ hv h
    split at h
    · simp at h
    rename_i hready
    split at h
    · simp at h
    rename_i v hpick
    have hm := x.pick_mem _ hpick
    simp only [List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true, Bool.and_eq_true] at hm
    have ha := hw.away_of_parked hn hsN hm.1.1 (by simpa using hm.1.2.2) hm.2
      (by simpa using hready)
    exact Victims.capEvict hw hn hsN rest _ _ (hv.evict hw ha) h

theorem Victims.room (hw : x.Wf) {n : Entry} (hn : n.tx = x.t)
    (hsN : x.sN = standing (x.rest ++ [n]) x.w n) {vs : List Nat} (h : x.room = .ok vs) :
    x.Victims vs := by
  unfold Ctx.room at h
  split at h
  · simp at h
  rename_i vs₀ hcap
  have h₀ := Victims.capEvict hw hn hsN _ _ _ ⟨by simp, by simp⟩ hcap
  split at h
  · simp at h
  simp only [Except.ok.injEq] at h
  subst h
  rename_i hroom
  unfold Ctx.makeRoom at hroom
  split at hroom
  · simp only [Except.ok.injEq] at hroom; subst hroom; exact h₀
  · exact Victims.scan hw _ _ _ _
      (fun e he => (List.mem_filter.mp (List.mem_mergeSort.mp he)).1) h₀ hroom

end Ctx

theorem admit_ok {c : Config} {w : World} {p : Pool} {t : Tx} {s : Bool}
    (hnew : ∀ e ∈ p.txs, e.hash ≠ t.hash) (h : (admit c w p t s).1 = .held) :
    ∃ vs, (admitCtx c w p t).room = .ok vs ∧ (admit c w p t s).2.1.txs =
      p.txs.filter (fun e => !(admitCtx c w p t).freed vs e.hash) ++ [⟨t, p.nextSeq, false⟩] ∧
      (admit c w p t s).2.2 = vs.map (·, Removal.evicted) ++
        ((p.txs.find? (fun e => sameReplaySlot e.tx t)).map (·.hash, Removal.replaced)).toList := by
  suffices ∀ r, admit c w p t s = r → r.1 = .held → ∃ vs, (admitCtx c w p t).room = .ok vs ∧
      r.2.1.txs = p.txs.filter (fun e => !(admitCtx c w p t).freed vs e.hash) ++
        [⟨t, p.nextSeq, false⟩] ∧
      r.2.2 = vs.map (·, Removal.evicted) ++
        ((p.txs.find? (fun e => sameReplaySlot e.tx t)).map (·.hash, Removal.replaced)).toList from
    this _ rfl h
  intro r hr hh
  unfold admit at hr
  dsimp only at hr
  split at hr
  · rename_i e he
    have := List.find?_some he
    simp only [beq_iff_eq] at this
    exact absurd this (hnew e (List.mem_of_find?_eq_some he))
  repeat (first
    | focus (subst hr; simp at hh; done)
    | focus (subst hr; exact ⟨_, by assumption, rfl, rfl⟩)
    | split at hr
    | dsimp only at hr)

theorem admitCtx_wf {c : Config} {w : World} {p : Pool} {t : Tx}
    (h : TxInv c (p.txs.map Entry.tx)) : (admitCtx c w p t).Wf :=
  { nodup := by have := h.1; rw [List.map_map] at this; exact this
    replaySlots := List.pairwise_map.mp h.2.1
    replaced := rfl }

/-- The newcomer's promised standing is its standing in the pool without the transaction it
replaces. -/
theorem admitCtx_sN {c : Config} {w : World} {p : Pool} {t : Tx} :
    (admitCtx c w p t).sN =
      standing ((admitCtx c w p t).rest ++ [⟨t, p.nextSeq, false⟩]) w ⟨t, p.nextSeq, false⟩ := by
  simp only [admitCtx, newcomerStanding, Ctx.rest]
  cases p.txs.find? (fun e => sameReplaySlot e.tx t) with
  | none =>
    have : p.txs.filter (fun e => !((none : Option Nat) == some e.hash)) = p.txs :=
      List.filter_eq_self.mpr (fun e _ => by simp)
    simp only [Option.map_none, this]
  | some r =>
    simp only [Option.map_some]
    congr 2
    apply List.filter_congr
    intro e _
    by_cases he : e.hash = r.hash
    · simp [bne, he]
    · have h1 : (e.hash == r.hash) = false := by simpa using he
      have h2 : (some r.hash == some e.hash) = false := by simpa using Ne.symm he
      rw [bne, h1, h2]

/-- **The promise holds.** An admitted newcomer has the rank, arrival and nonce it was promised
before any eviction, and is Ready if it was promised Ready. -/
theorem admit_promise (c : Config) (w : World) (p : Pool) (t : Tx)
    (h : TxInv c (p.txs.map Entry.tx)) (hnew : ∀ e ∈ p.txs, e.hash ≠ t.hash)
    (hheld : (admit c w p t false).1 = .held) :
    let s := standing (admit c w p t false).2.1.txs w ⟨t, p.nextSeq, false⟩
    s = { newcomerStanding p w t with ready := s.ready } ∧
      ((newcomerStanding p w t).ready = true → s.ready = true) := by
  intro s
  let x := admitCtx c w p t
  let n : Entry := ⟨t, p.nextSeq, false⟩
  have hw : x.Wf := admitCtx_wf h
  have hsN : x.sN = standing (x.rest ++ [n]) x.w n := admitCtx_sN
  obtain ⟨vs, hroom, htxs, -⟩ := admit_ok hnew hheld
  have hv := Ctx.Victims.room hw (n := n) rfl hsN hroom
  have hkept : p.txs.filter (fun e => !x.freed vs e.hash) =
      x.rest.filter (fun e => !vs.contains e.hash) := by
    simp only [Ctx.rest, List.filter_filter]
    apply List.filter_congr
    intro e _
    simp only [Ctx.freed, Bool.not_or, x]
    exact Bool.and_comm _ _
  have hrest : ∀ u ∈ x.rest, u ∈ x.es ∧ x.replaced ≠ some u.hash := by
    intro u hu
    simp only [Ctx.rest, List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true,
      beq_eq_false_iff_ne] at hu
    exact hu
  -- Keeping every transaction a lane prefix reads keeps that lane prefix.
  have keep : ∀ v : Entry, (∀ u ∈ x.rest, u.lane = v.lane → u.nonce ≤ v.nonce →
      vs.contains u.hash = false) →
      lanePrefix (x.rest.filter (fun e => !vs.contains e.hash) ++ [n]) v =
        lanePrefix (x.rest ++ [n]) v := by
    intro v hk
    simp only [lanePrefix, List.filter_append, List.filter_filter]
    congr 1
    apply List.filter_congr
    intro u hu
    cases hp : (u.lane == v.lane && decide (u.nonce ≤ v.nonce))
    · simp
    · simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hp
      have := hk u hu hp.1 hp.2
      simp only [Bool.eq_false_iff] at this
      simpa using fun hm => this (by simpa using hm)
  have hpre : ∀ v ∈ x.rest.filter (fun e => !vs.contains e.hash) ++ [n],
      lanePrefix (x.rest.filter (fun e => !vs.contains e.hash) ++ [n]) v =
        lanePrefix (x.rest ++ [n]) v := by
    intro v hmem
    apply keep
    intro u hu hl hn
    cases hc : vs.contains u.hash
    · rfl
    exfalso
    rcases List.mem_append.mp hmem with hm | hm
    · -- A victim's lane suffix is freed with it, so a kept transaction has no victim before it.
      simp only [List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true] at hm
      have := hv.closed u (hrest u hu).1 (by simpa using hc) v (hrest v hm.1).1 hl.symm hn
      rw [Ctx.freed_iff] at this
      rcases this with h1 | h1
      · exact (hrest v hm.1).2 h1
      · simp [h1] at hm
    · -- A victim is outside the newcomer's lane prefix.
      simp only [List.mem_singleton] at hm
      subst hm
      rcases hv.away u (hrest u hu).1 (by simpa using hc) with h1 | h1
      · exact h1 hl
      · exact absurd hn (Nat.not_le.mpr h1)
  have agrees : Agrees (x.rest.filter (fun e => !vs.contains e.hash) ++ [n]) (x.rest ++ [n]) n :=
    { sub := (List.filter_sublist.append_right [n]).filter _
      prefixes := fun v hv _ => hpre v hv
      mem := by simp }
  have hs : s = standing (x.rest.filter (fun e => !vs.contains e.hash) ++ [n]) w n := by
    simp only [s, htxs]
    exact congrArg (fun L => standing (L ++ [n]) w n) hkept
  have hN : newcomerStanding p w t = standing (x.rest ++ [n]) w n := hsN
  have hpn := hpre n (by simp)
  refine ⟨?_, fun hr => ?_⟩
  · rw [hs, hN]
    simp only [standing, rank, flatRank, squeezedRankOffset, arrival, hpn]
  · rw [hs]
    rw [hN] at hr
    exact agrees.ready hr

/-- **Eviction opens no gap.** When an admission evicts a transaction, every later transaction
of its lane leaves the pool with it. -/
theorem evict_closed (c : Config) (w : World) (p : Pool) (t : Tx)
    (h : TxInv c (p.txs.map Entry.tx)) (hnew : ∀ e ∈ p.txs, e.hash ≠ t.hash)
    (hheld : (admit c w p t false).1 = .held) {v u : Entry} (hv : v ∈ p.txs)
    (hev : (v.hash, Removal.evicted) ∈ (admit c w p t false).2.2) (hu : u ∈ p.txs)
    (hl : u.lane = v.lane) (hn : v.nonce ≤ u.nonce) : u ∉ (admit c w p t false).2.1.txs := by
  let x := admitCtx c w p t
  have hw : x.Wf := admitCtx_wf h
  obtain ⟨vs, hroom, htxs, hrem⟩ := admit_ok hnew hheld
  have hvic := Ctx.Victims.room hw (n := ⟨t, p.nextSeq, false⟩) rfl admitCtx_sN hroom
  have hvs : v.hash ∈ vs := by
    rw [hrem] at hev
    rcases List.mem_append.mp hev with hm | hm
    · simp only [List.mem_map, Prod.mk.injEq] at hm
      obtain ⟨_, hh, rfl, -⟩ := hm
      exact hh
    · have := replaced_only _ _ hm
      simp at this
  have hfreed : x.freed vs u.hash = true := hvic.closed v hv hvs u hu hl hn
  rw [htxs]
  intro hmem
  rcases List.mem_append.mp hmem with hm | hm
  · have := (List.mem_filter.mp hm).2
    simp only [x] at hfreed
    rw [hfreed] at this
    contradiction
  · simp only [List.mem_singleton] at hm
    exact hnew u hu (by rw [hm]; rfl)

end Mempool