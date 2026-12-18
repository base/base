import Mempool.Pool.Invariants

/-!
# What Ready promises the builder

1. `ready_jointly_funded`: the Ready transactions charging an account can all be paid from its
   balance together, not only one at a time.
2. `ready_first` and `ready_succ`: a lane's first Ready transaction sits at the lane's next
   nonce, and each next one at the nonce after, so Ready transactions of a lane leave no gap.
3. `woken_after_prefix`: a transaction the build wakes, taken as Ready, still stands below every
   earlier transaction of its lane, so the build reaches it after them.
-/

namespace Mempool

/-! ## 1. Joint funding -/

theorem fundsFirst_total (es : List Entry) (u e : Entry) :
    fundsFirst es u e = true ∨ fundsFirst es e u = true := by
  simp only [fundsFirst, Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, beq_iff_eq]
  omega

theorem fundsFirst_trans (es : List Entry) {a b c : Entry} (hab : fundsFirst es a b = true)
    (hbc : fundsFirst es b c = true) : fundsFirst es a c = true := by
  simp only [fundsFirst, Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, beq_iff_eq] at *
  omega

/-- A nonempty list has a last element in funding order. -/
theorem exists_last_funded (es : List Entry) :
    ∀ (L : List Entry), L ≠ [] → ∃ m ∈ L, ∀ r ∈ L, fundsFirst es r m = true
  | [], h => absurd rfl h
  | [e], _ => ⟨e, by simp, fun r hr => by
      simp only [List.mem_singleton] at hr; subst hr; simp [fundsFirst]⟩
  | e :: f :: rest, _ => by
    obtain ⟨m, hm, hmax⟩ := exists_last_funded es (f :: rest) (by simp)
    rcases fundsFirst_total es e m with h | h
    · exact ⟨m, List.mem_cons_of_mem _ hm, fun r hr => by
        rcases List.mem_cons.mp hr with rfl | hr
        · exact h
        · exact hmax r hr⟩
    · exact ⟨e, by simp, fun r hr => by
        rcases List.mem_cons.mp hr with rfl | hr
        · simp [fundsFirst]
        · exact fundsFirst_trans es (hmax r hr) h⟩

theorem filter_sublist_of_imp {α : Type} {P Q : α → Bool} :
    ∀ {l : List α}, (∀ a ∈ l, P a = true → Q a = true) → (l.filter P).Sublist (l.filter Q)
  | [], _ => by simp
  | a :: l, h => by
    have ih := filter_sublist_of_imp (l := l) (fun b hb => h b (List.mem_cons_of_mem _ hb))
    simp only [List.filter_cons]
    by_cases hp : P a = true
    · simp only [hp, h a (by simp) hp, ↓reduceIte]
      exact ih.cons_cons a
    · simp only [hp, Bool.false_eq_true, ↓reduceIte]
      split
      · exact ih.cons a
      · exact ih

/-- A contiguous transaction waiting on nothing can pay every charge in isolation. -/
theorem independentlyPayable_of_nowait {es : List Entry} {w : World} {u : Entry}
    (hu : u ∈ es) (hc : contiguous es w u = true) (hw : (waits es w u).none = true) :
    independentlyPayable w u = true := by
  simp only [Waits.none, waits, hc, Bool.true_and, Bool.and_eq_true,
    Bool.not_eq_true', List.any_eq_false, decide_eq_true_eq, Nat.not_lt] at hw
  have fee := hw.1.1
  simp only [belowBaseFee, List.any_eq_false] at fee
  have fixed : (live w u).all (fun (c, _, holds) => holds || c.key.isState) = true := by
    apply List.all_eq_true.mpr
    rintro ⟨c, k, b⟩ h
    have h₁ := fee _ h
    have h₂ := hw.2 _ h
    cases k <;> cases b <;> simp_all
  simp only [independentlyPayable, fixed, Bool.true_and, Option.isNone_iff_eq_none,
    shortfall, List.find?_eq_none, decide_eq_true_eq, Nat.not_lt]
  intro a ha
  have sub : [u].Sublist (es.filter (countsFor es w a u)) := by
    simp [List.singleton_sublist, hu, countsFor, ha, hc, fundsFirst]
  have le := sum_le_of_sublist (sub.map (fun v => cost v.tx w.env a))
  exact Nat.le_trans (by simpa [fundSum] using le : cost u.tx w.env a ≤ fundSum es w a u) (hw.1.2 a ha)

/-- **Ready transactions are funded together.** For every account, the charges of all the Ready
transactions it pays for or sends add up to at most its balance. -/
theorem ready_jointly_funded (es : List Entry) (w : World) (a : Addr) :
    ((es.filter (fun e => ready es w e && e.tx.accounts.contains a)).map
      (fun e => cost e.tx w.env a)).sum ≤ (w.account a).balance := by
  by_cases hnil : es.filter (fun e => ready es w e && e.tx.accounts.contains a) = []
  · rw [hnil]; simp
  -- The last of them in funding order covers every charge funded before it, theirs included.
  obtain ⟨m, hm, hmax⟩ := exists_last_funded es _ hnil
  simp only [List.mem_filter, Bool.and_eq_true] at hm
  obtain ⟨hmes, hready, hacc⟩ := hm
  -- A Ready transaction has no nonce gap ahead, so its charges count.
  have hcont : ∀ u ∈ es, ready es w u = true → contiguous es w u = true := fun u hu hr => by
    have := List.all_eq_true.mp hr u (by simp [lanePrefix, hu])
    simp only [Bool.and_eq_true] at this
    exact this.2
  have hwaits : (waits es w m).none = true := by
    have := List.all_eq_true.mp hready m (by simp [lanePrefix, hmes])
    simp only [Bool.and_eq_true] at this
    exact this.1
  have hfund : fundSum es w a m ≤ (w.account a).balance := by
    simp only [Waits.none, waits, hcont m hmes hready, Bool.true_and, Bool.and_eq_true,
      Bool.not_eq_true', List.any_eq_false, decide_eq_true_eq, Nat.not_lt] at hwaits
    exact hwaits.1.2 a (by simpa using hacc)
  refine Nat.le_trans (sum_le_of_sublist (List.Sublist.map _ ?_)) hfund
  apply filter_sublist_of_imp
  intro u hu hp
  simp only [Bool.and_eq_true] at hp
  simp only [countsFor, Bool.and_eq_true, Bool.or_eq_true]
  refine ⟨⟨⟨by simpa using hp.2, hcont u hu hp.1⟩,
    hmax u (List.mem_filter.mpr ⟨hu, by simp only [hp.1, hp.2, Bool.and_self]⟩)⟩, Or.inr ?_⟩
  apply List.all_eq_true.mpr
  intro v hv
  have now := List.all_eq_true.mp hp.1 v hv
  simp only [Bool.and_eq_true] at now
  exact independentlyPayable_of_nowait (List.mem_filter.mp hv).1 now.2 now.1

/-! ## 2. No gap in a lane's Ready transactions -/

/-- **A lane's first Ready transaction is at its next nonce.** A Ready transaction with no
earlier transaction in its lane sits at the lane's next nonce. -/
theorem ready_first {es : List Entry} {w : World} {e : Entry} {n : Nat} (he : e ∈ es)
    (hr : ready es w e = true) (hn : nextNonce w e = some n)
    (hfirst : ∀ u ∈ es, u.lane = e.lane → e.nonce ≤ u.nonce) : e.nonce = n := by
  have := List.all_eq_true.mp hr e (by simp [lanePrefix, he])
  simp only [Bool.and_eq_true, contiguous, hn, beq_iff_eq] at this
  have hempty : (laneOf es e).filter (fun u => decide (u.nonce < e.nonce)) = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro u hu
    simp only [laneOf, List.mem_filter, beq_iff_eq] at hu
    have := hfirst u hu.1 hu.2
    simp only [decide_eq_true_eq]
    omega
  rw [hempty] at this
  simpa using this.2

theorem length_filter_lt_succ {L : List Entry} {a : Entry} {k : Nat}
    (hk : a.nonce < k) (hgap : ∀ u ∈ L, ¬ (a.nonce < u.nonce ∧ u.nonce < k)) :
    (L.filter (fun u => decide (u.nonce < k))).length =
      (L.filter (fun u => decide (u.nonce < a.nonce))).length +
        (L.filter (fun u => u.nonce == a.nonce)).length := by
  induction L with
  | nil => simp
  | cons u L ih =>
    have ih := ih (fun v hv => hgap v (List.mem_cons_of_mem _ hv))
    have hu := hgap u (by simp)
    by_cases h1 : u.nonce < a.nonce
    · have h2 : u.nonce < k := by omega
      have h3 : u.nonce ≠ a.nonce := by omega
      simp only [List.filter_cons, decide_eq_true h1, decide_eq_true h2,
        beq_eq_false_iff_ne.mpr h3, ↓reduceIte, Bool.false_eq_true, List.length_cons, ih]
      omega
    · by_cases h3 : u.nonce = a.nonce
      · have h2 : u.nonce < k := by omega
        simp only [List.filter_cons, decide_eq_false h1, decide_eq_true h2, beq_iff_eq.mpr h3,
          ↓reduceIte, Bool.false_eq_true, List.length_cons, ih]
        omega
      · have h2 : ¬ u.nonce < k := by omega
        simp only [List.filter_cons, decide_eq_false h1, decide_eq_false h2,
          beq_eq_false_iff_ne.mpr h3, ↓reduceIte, Bool.false_eq_true, ih]

/-- In a pool where no two transactions share a replay slot, a lane holds one transaction at
each nonce. -/
theorem lane_nonce_unique {es : List Entry}
    (hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false)) {a : Entry}
    (ha : a ∈ es) : ((laneOf es a).filter (fun u => u.nonce == a.nonce)).length = 1 := by
  have hl : (laneOf es a).filter (fun u => u.nonce == a.nonce) =
      es.filter (fun u => sameReplaySlot u.tx a.tx) := by
    simp only [laneOf, List.filter_filter]
    apply List.filter_congr
    intro u _
    simp only [sameReplaySlot, Entry.lane, Entry.nonce]
    exact Bool.and_comm _ _
  rw [hl]
  clear hl
  induction es with
  | nil => simp at ha
  | cons e es ih =>
    rw [List.pairwise_cons] at hslots
    rcases List.mem_cons.mp ha with rfl | ha
    · have hnone : es.filter (fun u => sameReplaySlot u.tx a.tx) = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro u hu hs
        have := hslots.1 u hu
        rw [sameReplaySlot_iff] at hs
        rw [sameReplaySlot_iff.mpr ⟨hs.1.symm, hs.2.symm⟩] at this
        contradiction
      rw [List.filter_cons_of_pos (by simp [sameReplaySlot]), hnone]
      rfl
    · have hne : sameReplaySlot e.tx a.tx = false := hslots.1 a ha
      simp only [List.filter_cons, hne, Bool.false_eq_true, ↓reduceIte]
      exact ih hslots.2 ha

/-- **No gap after a Ready transaction.** In a reachable pool, when `b` is Ready and `a` is the
transaction just before it in its lane, `b` sits at `a`'s nonce plus one. -/
theorem ready_succ {c : Config} {es : List Entry} {w : World} {a b : Entry}
    (hinv : TxInv c (es.map Entry.tx)) (ha : a ∈ es) (hb : b ∈ es) (hrb : ready es w b = true)
    (hl : a.lane = b.lane) (hn : a.nonce < b.nonce)
    (hgap : ∀ u ∈ es, u.lane = b.lane → ¬ (a.nonce < u.nonce ∧ u.nonce < b.nonce)) :
    b.nonce = a.nonce + 1 := by
  have hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false) :=
    List.pairwise_map.mp hinv.2.1
  have hra : ready es w a = true := ready_prefix hl (Nat.le_of_lt hn) hrb
  have hlaneOf : laneOf es a = laneOf es b := by simp [laneOf, hl]
  -- A one-time id lane has nonce 0 only, so it has a next nonce.
  obtain ⟨n, hnext⟩ : ∃ n, nextNonce w b = some n := by
    cases hk : b.lane with
    | nonce s => exact ⟨(w.account s).nonce, by simp [nextNonce, LaneKey.nextNonce, hk]⟩
    | channel s => exact ⟨w.value (.storage s), by simp [nextNonce, LaneKey.nextNonce, hk]⟩
    | oneTimeId i =>
      exfalso
      have hza : a.nonce = 0 := by
        simp only [Entry.lane, Tx.lane] at hk hl
        simp only [Entry.nonce, Tx.nonce]
        split <;> simp_all
      have hzb : b.nonce = 0 := by
        simp only [Entry.lane, Tx.lane] at hk
        simp only [Entry.nonce, Tx.nonce]
        split <;> simp_all
      omega
  have hnexta : nextNonce w a = some n := by
    simp only [nextNonce, Entry.lane] at hnext ⊢
    rw [show a.tx.lane = b.tx.lane from hl]
    exact hnext
  have ina := List.all_eq_true.mp hra a (by simp [lanePrefix, ha])
  have inb := List.all_eq_true.mp hrb b (by simp [lanePrefix, hb])
  simp only [Bool.and_eq_true, contiguous, beq_iff_eq, hnexta, hnext] at ina inb
  have hcount := length_filter_lt_succ (L := laneOf es b) hn (fun u hu => by
    simp only [laneOf, List.mem_filter, beq_iff_eq] at hu
    exact hgap u hu.1 hu.2)
  have hone := lane_nonce_unique hslots ha
  rw [hlaneOf] at hone ina
  omega

/-! ## 3. A woken transaction comes after its lane prefix -/

/-- **A woken transaction comes after its lane's earlier transactions.** When the build wakes a
transaction and takes it as Ready, it still stands strictly below every earlier transaction of
its lane, so the build never reaches it first. -/
theorem woken_after_prefix {es : List Entry} {w : World} {e u : Entry}
    (h : (wakeable es w e).isSome = true) (hu : u ∈ es) (hl : u.lane = e.lane)
    (hn : u.nonce < e.nonce) :
    ({ standing es w e with ready := true } : Standing).lt (standing es w u) := by
  have hready : ready es w u = true := by
    unfold wakeable at h
    split at h
    · simp at h
    split at h
    · simp at h
    rename_i hall
    simp only [Bool.not_eq_true', Bool.not_eq_false] at hall
    have := List.all_eq_true.mp hall u (by simp [laneOf, hu, hl])
    simpa [hn] using this
  obtain ⟨-, hk, harr, -⟩ := standing_below (w := w) hu hl (Nat.le_of_lt hn)
  unfold Standing.lt
  simp only [standing] at hk harr ⊢
  right
  refine ⟨hready.symm, ?_⟩
  omega

end Mempool
