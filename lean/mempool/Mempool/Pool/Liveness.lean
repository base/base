import Mempool.Pool.Promise

/-!
# Admission liveness

`admit_liveness`: a newcomer that passes admission's checks is held when the pool has a
victim for it. The victim is in the newcomer's budget, outside its lane or later in it for
a Ready newcomer. It stands strictly below the newcomer, and evicting it with the rest of its
lane frees enough room. The scan must also be able
to reach it: `work` counts one step for every transaction of the budget that does not stand
above the victim, plus the later members of its lane, and must not exceed the scan limit.

The bound counts more than the scan spends. The scan spends one step on each transaction it
looks at, freed ones and those of the newcomer's lane included, and the still-held suffix of the
victims it evicts. A victim whose suffix does not fit the scan left is passed over, so a long
lane ahead of the victim does not shield it.
-/

namespace Mempool

/-! ## Standing is a strict weak order -/

theorem Standing.lt_irrefl (a : Standing) : ¬ a.lt a := by
  unfold Standing.lt
  cases a.ready <;> simp <;> omega

/-- `b` does not stand above `a`, and `a` stands below `s`, so `b` stands below `s`. -/
theorem Standing.lt_of_not_lt_of_lt {a b s : Standing} (hba : ¬ a.lt b) (h : a.lt s) : b.lt s := by
  unfold Standing.lt at *
  cases ha : a.ready <;> cases hb : b.ready <;> cases hs : s.ready <;> simp_all <;> omega

theorem Standing.not_lt_trans {a b c : Standing} (hab : ¬ b.lt a) (hbc : ¬ c.lt b) : ¬ c.lt a := by
  unfold Standing.lt at *
  cases ha : a.ready <;> cases hb : b.ready <;> cases hc : c.ready <;> simp_all <;> omega

theorem Standing.not_lt_total (a b : Standing) : ¬ b.lt a ∨ ¬ a.lt b := by
  unfold Standing.lt
  cases ha : a.ready <;> cases hb : b.ready <;> simp_all <;> omega

theorem Eviction.lt_irrefl (a : Eviction) : ¬ a.lt a := by unfold Eviction.lt; omega

theorem Eviction.lt_of_not_lt_of_lt {a b s : Eviction} (hba : ¬ a.lt b) (h : a.lt s) : b.lt s := by
  unfold Eviction.lt at *; omega

theorem Eviction.not_lt_trans {a b c : Eviction} (hab : ¬ b.lt a) (hbc : ¬ c.lt b) : ¬ c.lt a := by
  unfold Eviction.lt at *; omega

theorem Eviction.not_lt_total (a b : Eviction) : ¬ b.lt a ∨ ¬ a.lt b := by
  unfold Eviction.lt; omega

namespace Ctx

variable {x : Ctx}

/-- The later members of `e`'s lane, which an eviction of `e` takes with it. -/
def more (x : Ctx) (e : Entry) : Nat :=
  (x.es.filter (fun u => u.lane == e.lane && decide (e.nonce < u.nonce))).length

theorem remaining_le (x : Ctx) (e : Entry) (vs : List Nat) : x.remaining e vs ≤ x.more e :=
  List.filter_sublist.length_le

/-- An upper bound on the scan work to reach `v` and evict it: one step for every transaction of
the newcomer's budget that does not stand above `v`, plus the later members of its lane. -/
def work (x : Ctx) (v : Entry) : Nat :=
  ((x.es.filter (fun e => e.tx.validity == x.t.validity && !decide ((x.st v).lt (x.st e)))).map
    (fun e => 1 + x.more e)).sum

/-- Freeing more leaves less in the budget. -/
theorem fits_mono {vs vs' : List Nat} (hsub : ∀ h, x.freed vs h = true → x.freed vs' h = true)
    (hf : x.fits vs = true) : x.fits vs' = true := by
  have hheld : x.held vs' = (x.held vs).filter (fun e => !x.freed vs' e.hash) := by
    simp only [Ctx.held, List.filter_filter]
    apply List.filter_congr
    intro e _
    cases h1 : x.freed vs' e.hash <;> cases h2 : x.freed vs e.hash <;> simp_all
  have hs : (x.held vs').Sublist (x.held vs) := by rw [hheld]; exact List.filter_sublist
  simp only [Ctx.fits, Bool.and_eq_true, decide_eq_true_eq] at hf ⊢
  exact ⟨Nat.le_trans (Nat.add_le_add_right hs.length_le _) hf.1,
    Nat.le_trans (Nat.add_le_add_right (sum_le_of_sublist (hs.map _)) _) hf.2⟩

theorem freed_evict_of_freed {v : Entry} {vs : List Nat} {h : Nat} (hh : x.freed vs h = true) :
    x.freed (x.evict v vs) h = true := by
  rw [freed_iff] at hh ⊢
  rw [mem_evict]
  rcases hh with hh | hh
  · exact Or.inl hh
  · exact Or.inr (Or.inl hh)

/-- Evicting `v` after freeing more frees more. -/
theorem freed_evict_mono {v : Entry} {vs vs' : List Nat}
    (hsub : ∀ h, x.freed vs h = true → x.freed vs' h = true) :
    ∀ h, x.freed (x.evict v vs) h = true → x.freed (x.evict v vs') h = true := by
  intro h hh
  rw [freed_iff, mem_evict] at hh
  rcases hh with hh | hh | ⟨u, hu, hl, -, rfl⟩
  · exact freed_evict_of_freed (hsub _ ((freed_iff).mpr (Or.inl hh)))
  · exact freed_evict_of_freed (hsub _ ((freed_iff).mpr (Or.inr hh)))
  · cases hf : x.freed vs' u.hash
    · rw [freed_iff, mem_evict]
      exact Or.inr (Or.inr ⟨u, hu, hl, hf, rfl⟩)
    · exact freed_evict_of_freed hf

/-- A transaction outside the newcomer's lane prefix is freed only as a victim, never as the replaced
transaction. -/
theorem Wf.mem_of_freed (hw : x.Wf) {v : Entry} {vs : List Nat} (hv : v ∈ x.es)
    (hl : x.away v) (hf : x.freed vs v.hash = true) : v.hash ∈ vs := by
  rcases freed_iff.mp hf with hr | hm
  · exfalso
    rw [hw.replaced] at hr
    cases hfind : x.es.find? (fun e => sameReplaySlot e.tx x.t) with
    | none => simp [hfind] at hr
    | some r =>
      simp only [hfind, Option.map_some, Option.some.injEq] at hr
      have := eq_of_hash hw.nodup (List.mem_of_find?_eq_some hfind) hv hr
      subst this
      have hs := List.find?_some hfind
      obtain ⟨hlane, hn⟩ := sameReplaySlot_iff.mp hs
      rcases hl with h | h
      · exact h hlane
      · exact (Nat.ne_of_lt h) hn.symm
  · exact hm

/-- The first freed successor ends the scan of an eligible victim's suffix. Even with mixed
budgets, no still-held transaction can follow it. -/
theorem Victims.suffix_cut (hw : x.Wf) {vs : List Nat} (h : x.Victims vs) {e v : Entry}
    (he : x.eligible e = true) (hv : v ∈ x.es) (hl : v.lane = e.lane)
    (hn : e.nonce < v.nonce) (hf : x.freed vs v.hash = true) :
    ∀ u ∈ x.es, u.lane = v.lane → v.nonce ≤ u.nonce → x.freed vs u.hash = true := by
  have ha : x.away v := by
    rcases eligible_away he with h | h
    · exact Or.inl (fun eq => h (hl.symm.trans eq))
    · exact Or.inr (Nat.lt_trans h hn)
  exact h.closed v hv (hw.mem_of_freed hv ha hf)

/-- The scan reaches `v` and evicts it, or makes room before. `pre` is what the scan looks at
before `v`, none of it standing above `v`, and the scan left covers each of them and `v` with
its lane suffix. -/
theorem scan_ok (hw : x.Wf) {v : Entry} (hv : v ∈ x.es) (hl : x.eligible v = true)
    (hlt : (x.st v).lt x.sN) {vs₀ : List Nat} (hfit : x.fits (x.evict v vs₀) = true) :
    ∀ (pre post : List Entry) (n : Nat) (vs : List Nat),
      (∀ e ∈ pre, e ∈ x.es) → (∀ e ∈ pre, ¬ (x.st v).lt (x.st e)) →
      ((pre ++ [v]).map (fun e => 1 + x.more e)).sum ≤ n → x.fits vs = false → x.Victims vs →
      (∀ h, x.freed vs₀ h = true → x.freed vs h = true) →
      ∃ vs', x.scan (pre ++ v :: post) n vs = .ok vs'
  | [], post, n, vs, _, _, hn, hnf, hvic, hsub => by
    simp only [List.nil_append, List.map_cons, List.map_nil, List.sum_cons, List.sum_nil] at hn ⊢
    unfold Ctx.scan
    simp only [show ¬ n = 0 by omega, hlt, decide_true, Bool.not_true, Bool.false_eq_true,
      ↓reduceIte]
    by_cases hfv : x.freed vs v.hash = true
    · -- `v` is freed with its lane suffix already, so the room was there before.
      exfalso
      have hcl := hvic.closed v hv (hw.mem_of_freed hv (eligible_away hl) hfv)
      have : x.fits vs = true := by
        refine fits_mono (fun h hh => ?_) hfit
        rw [freed_iff, mem_evict] at hh
        rcases hh with hh | hh | ⟨u, hu, ⟨hul, hun⟩, -, rfl⟩
        · exact hsub _ (freed_iff.mpr (Or.inl hh))
        · exact hsub _ (freed_iff.mpr (Or.inr hh))
        · exact hcl u hu hul hun
      rw [this] at hnf
      contradiction
    · rw [Bool.not_eq_true] at hfv
      simp only [hfv, hl, Bool.not_true, Bool.or_false, Bool.false_eq_true, ↓reduceIte]
      have hm : ¬ (n - 1 < x.remaining v vs) := by have := x.remaining_le v vs; omega
      simp only [hm, fits_mono (freed_evict_mono hsub) hfit, ↓reduceIte]
      exact ⟨_, rfl⟩
  | e :: pre, post, n, vs, hpre, hle, hn, hnf, hvic, hsub => by
    have he := hpre e (by simp)
    have hrest : ∀ u ∈ pre, u ∈ x.es := fun u hu => hpre u (by simp [hu])
    have hle' : ∀ u ∈ pre, ¬ (x.st v).lt (x.st u) := fun u hu => hle u (by simp [hu])
    have helt : (x.st e).lt x.sN := Eviction.lt_of_not_lt_of_lt (hle e (by simp)) hlt
    simp only [List.cons_append, List.map_cons, List.sum_cons] at hn ⊢
    unfold Ctx.scan
    simp only [show ¬ n = 0 by omega, helt, decide_true, Bool.not_true, Bool.false_eq_true,
      ↓reduceIte]
    split
    · exact scan_ok hw hv hl hlt hfit pre post _ vs hrest hle' (by omega) hnf hvic hsub
    rename_i hskip
    have ha : x.away e := eligible_away (by simp at hskip; exact hskip.2)
    have := x.remaining_le e vs
    have hm : ¬ (n - 1 < x.remaining e vs) := by omega
    simp only [hm, ↓reduceIte]
    split
    · exact ⟨_, rfl⟩
    rename_i hnf'
    exact scan_ok hw hv hl hlt hfit pre post _ _ hrest hle' (by omega)
      (by simpa using hnf') (hvic.evict hw ha) (fun h hh => freed_evict_of_freed (hsub h hh))

/-- The sort the scan walks: lowest first. -/
abbrev sortLe (x : Ctx) (a b : Entry) : Bool := !decide ((x.st b).lt (x.st a))

theorem sortLe_pairwise (l : List Entry) :
    (l.mergeSort x.sortLe).Pairwise (fun a b => x.sortLe a b = true) := by
  apply List.pairwise_mergeSort
  · intro a b c hab hbc
    simp only [Ctx.sortLe, Bool.not_eq_true', decide_eq_false_iff_not] at *
    exact Eviction.not_lt_trans hab hbc
  · intro a b
    simp only [Ctx.sortLe, Bool.or_eq_true, Bool.not_eq_true', decide_eq_false_iff_not]
    exact Eviction.not_lt_total _ _

/-- Room is made when the victim is reachable within the scan limit. -/
theorem makeRoom_ok (hw : x.Wf) {v : Entry} (hv : v ∈ x.es) (hb : v.tx.validity = x.t.validity)
    (hl : x.eligible v = true) (hlt : (x.st v).lt x.sN) {vs₀ : List Nat} (hvic : x.Victims vs₀)
    (hfit : x.fits (x.evict v vs₀) = true) (hwork : x.work v ≤ x.c.maxScan) :
    ∃ vs, x.makeRoom vs₀ = .ok vs := by
  unfold Ctx.makeRoom
  split
  · exact ⟨_, rfl⟩
  rename_i hnf
  let cands := (x.es.filter (fun e => e.tx.validity == x.t.validity)).mergeSort x.sortLe
  have hmem : ∀ e ∈ cands, e ∈ x.es ∧ e.tx.validity = x.t.validity := by
    intro e he
    have := List.mem_filter.mp (List.mem_mergeSort.mp he)
    simpa using this
  have hvc : v ∈ cands := List.mem_mergeSort.mpr (List.mem_filter.mpr ⟨hv, by simpa using hb⟩)
  obtain ⟨pre, post, hsplit⟩ := List.mem_iff_append.mp hvc
  have hsorted := sortLe_pairwise (x := x) (x.es.filter (fun e => e.tx.validity == x.t.validity))
  change cands.Pairwise _ at hsorted
  rw [hsplit, List.pairwise_append] at hsorted
  have hpre_le : ∀ e ∈ pre, ¬ (x.st v).lt (x.st e) := by
    intro e he
    have := hsorted.2.2 e he v (by simp)
    simpa [Ctx.sortLe] using this
  have hpre_mem : ∀ e ∈ pre, e ∈ x.es ∧ e.tx.validity = x.t.validity :=
    fun e he => hmem e (by rw [hsplit]; simp [he])
  -- What the scan looks at up to `v` is part of what `work` counts.
  let P : Entry → Bool := fun e => e.tx.validity == x.t.validity && !decide ((x.st v).lt (x.st e))
  have hsub : (pre ++ [v]).Sublist (cands.filter P) := by
    rw [hsplit, List.filter_append, List.filter_cons]
    have hpv : P v = true := by simp [P, hb, Eviction.lt_irrefl]
    have hpre : pre.filter P = pre := List.filter_eq_self.mpr (fun e he => by
      simp [P, (hpre_mem e he).2, hpre_le e he])
    rw [hpv, hpre]
    simp only [↓reduceIte]
    exact (List.Sublist.refl pre).append (List.cons_sublist_cons.mpr (List.nil_sublist _))
  have hperm : ((cands.filter P).map (fun e => 1 + x.more e)).Perm
      ((x.es.filter P).map (fun e => 1 + x.more e)) := by
    apply List.Perm.map
    have := (List.mergeSort_perm (x.es.filter (fun e => e.tx.validity == x.t.validity))
      x.sortLe).filter P
    rw [List.filter_filter] at this
    refine this.trans (List.Perm.of_eq (List.filter_congr (fun e _ => ?_)))
    simp only [P]
    cases e.tx.validity == x.t.validity <;> simp
  have hn : ((pre ++ [v]).map (fun e => 1 + x.more e)).sum ≤ x.c.maxScan := by
    refine Nat.le_trans (sum_le_of_sublist (hsub.map _)) ?_
    rw [List.Perm.sum_nat hperm]
    exact hwork
  have := scan_ok hw hv hl hlt hfit pre post x.c.maxScan vs₀ (fun e he => (hpre_mem e he).1)
    hpre_le hn (by simpa using hnf) hvic (fun _ h => h)
  rw [← hsplit] at this
  exact this

end Ctx

/-- The checks admission makes before it looks for room, all passed: the hash is new, the
replay slot is not consumed, no condition has expired, every account can pay the transaction's
charge, and a replacement raises the fees enough. -/
structure PassesChecks (c : Config) (w : World) (p : Pool) (t : Tx) : Prop where
  new : ∀ e ∈ p.txs, e.hash ≠ t.hash
  unconsumed : replaySlotConsumed w t = false
  unexpired : expiredAt w t = false
  funded : t.accounts.any (fun a => decide ((w.account a).balance < cost t w.env a)) = false
  priced : underpriced c p t = none

theorem admit_of_room {c : Config} {w : World} {p : Pool} {t : Tx} (hp : PassesChecks c w p t)
    {vs : List Nat} (hroom : (admitCtx c w p t).room = .ok vs) :
    (admit c w p t false).1 = .held := by
  unfold admit
  dsimp only
  split
  · rename_i e he
    have := List.find?_some he
    simp only [beq_iff_eq] at this
    exact absurd this (hp.new e (List.mem_of_find?_eq_some he))
  have hf : shortfall w t = none := by simpa [shortfall, List.find?_eq_none] using hp.funded
  simp only [Bool.false_eq_true, ↓reduceIte, hp.unconsumed, hp.unexpired, hf, hp.priced,
    hroom]

/-- **Admission liveness.** A newcomer that passes admission's checks is held when the
accounts' caps let it in (with victims `vs₀`, none when no account is at its cap) and the pool
has a victim `v` for it: in its budget, outside its lane or later in it for a Ready newcomer,
strictly below it, freeing enough room with its lane suffix, and reachable within the scan
limit (`Ctx.work`). -/
theorem admit_liveness {c : Config} {w : World} {p : Pool} {t : Tx}
    (hinv : TxInv c (p.txs.map Entry.tx)) (hp : PassesChecks c w p t) {vs₀ : List Nat}
    (hcap : (admitCtx c w p t).capEvict t.accounts [] = .ok vs₀) {v : Entry} (hv : v ∈ p.txs)
    (hb : v.tx.validity = t.validity)
    (hl : v.lane ≠ t.lane ∨ ((newcomerStanding p w t).ready = true ∧ t.nonce < v.nonce))
    (hlt : (eviction p.txs w v).lt (newcomerStanding p w t))
    (hfit : (admitCtx c w p t).fits ((admitCtx c w p t).evict v vs₀) = true)
    (hwork : (admitCtx c w p t).work v ≤ c.maxScan) :
    (admit c w p t false).1 = .held := by
  let x := admitCtx c w p t
  have hw : x.Wf := admitCtx_wf hinv
  have hvic : x.Victims vs₀ :=
    Ctx.Victims.capEvict hw (n := ⟨t, p.nextSeq⟩) rfl admitCtx_sN _ _ _ ⟨by simp, by simp⟩
      hcap
  obtain ⟨vs, hvs⟩ := Ctx.makeRoom_ok hw hv hb
    (by simpa [Ctx.eligible, x, admitCtx] using hl) hlt hvic hfit hwork
  refine admit_of_room hp (vs := vs) ?_
  show x.room = .ok vs
  unfold Ctx.room
  rw [show x.t.accounts = t.accounts from rfl, hcap]
  simp only [hvs]

namespace EvictionCases

private def world : World :=
  { accounts := [(1, { balance := 1000000000 }), (2, { balance := 1000000000 })],
    storage := [], env := ⟨1, 2000, 10, 0, 1, 0, 1, 0, 0⟩ }

private def tx (hash sender nonce : Nat) : Tx :=
  ⟨hash, sender, none, .nonce nonce, 100, 10, 21000, 0, 0, 100, 0, 0, none, []⟩

/-- Two Ready entries, two scan steps: the second eviction must not charge nonce 1 twice. -/
theorem freed_suffix :
    let p : Pool := ⟨[⟨tx 1 1 0, 0⟩, ⟨tx 2 1 1, 1⟩], 2⟩
    let t := { tx 3 2 0 with size := 200, maxPriorityFeePerGas := 20 }
    let r := admit ⟨100, 200, 100, 2000, 10, 10, 2⟩ world p t false
    r.1 = .held ∧ r.2.1.txs.map Entry.hash = [3] := by
  -- Expose the two-element sort to the kernel before computing admission.
  simp only [admit, Ctx.room, Ctx.makeRoom, admitCtx, List.filter_cons, List.filter_nil,
    Tx.validity, Tx.predicateConditions, tx, List.flatMap_nil, List.isEmpty_nil, Bool.not_true,
    beq_self_eq_true, ↓reduceIte, List.mergeSort_pair]
  decide +kernel

/-- A Ready gap filler can displace its own Parked successor at the budget limit. -/
theorem fill_gap :
    let p : Pool := ⟨[⟨tx 1 1 1, 0⟩], 1⟩
    let r := admit ⟨1, 200, 100, 2000, 10, 10, 1⟩ world p (tx 2 1 0) false
    r.1 = .held ∧ r.2.1.txs.map Entry.hash = [2] := by decide +kernel

/-- The validity successor needs no regular space but removing it still costs one step. -/
theorem mixed_gap :
    let tail := { tx 2 1 2 with predicates := [⟨.number, .ge, 1⟩] }
    let p : Pool := ⟨[⟨tx 1 1 1, 0⟩, ⟨tail, 1⟩], 2⟩
    let run := fun n => admit ⟨1, 200, 100, 2000, 10, 10, n⟩ world p (tx 3 1 0) false
    (run 1).1 = .refused (.poolFull none) ∧ (run 2).1 = .held ∧
      (run 2).2.1.txs.map Entry.hash = [3] := by decide +kernel

end EvictionCases

end Mempool
