import Mempool.Pool

/-!
# Invariants of the pool model

1. `lane_order`: within a lane, a later transaction stands strictly below an earlier one, and
   Ready is a prefix of the lane (`ready_prefix`). The builder reads Ready transactions best
   first, so it is offered every lane in nonce order (txpool invariant 6).
2. `run_inv`: in every state reachable from an empty pool, through any inputs and any chain
   states (blocks, rewinds, environments), at most one transaction holds each replay slot,
   hashes are unique, each budget's count and bytes are within its limits (invariants 5
   and 8), and no account is charged by more transactions than its cap.
3. `admit_evicts_lower`: every transaction an admission evicts, lane suffixes included, stands
   strictly below the newcomer.
4. `admit_refusal_unchanged`: an admission that does not hold the newcomer changes nothing,
   whatever the reason, a check made at another head included (invariant 11).
-/

namespace Mempool

/-! ## Folds -/

section Folds
variable {α : Type} (f : α → Nat)

theorem foldl_min_le_init (x : Nat) (L : List α) : L.foldl (fun m u => min m (f u)) x ≤ x := by
  induction L generalizing x with
  | nil => simp
  | cons u L ih => exact Nat.le_trans (ih _) (Nat.min_le_left _ _)

theorem foldl_min_le_mem (x : Nat) (L : List α) (u : α) (hu : u ∈ L) :
    L.foldl (fun m u => min m (f u)) x ≤ f u := by
  induction L generalizing x with
  | nil => simp at hu
  | cons v L ih =>
    rcases List.mem_cons.mp hu with rfl | hu
    · exact Nat.le_trans (foldl_min_le_init f _ L) (Nat.min_le_right _ _)
    · exact ih _ hu

theorem le_foldl_min (x z : Nat) (L : List α) (hx : z ≤ x) (hL : ∀ u ∈ L, z ≤ f u) :
    z ≤ L.foldl (fun m u => min m (f u)) x := by
  induction L generalizing x with
  | nil => simpa
  | cons v L ih =>
    exact ih _ (Nat.le_min.mpr ⟨hx, hL v (by simp)⟩) (fun u hu => hL u (by simp [hu]))

theorem le_foldl_max_init (x : Nat) (L : List α) : x ≤ L.foldl (fun m u => max m (f u)) x := by
  induction L generalizing x with
  | nil => simp
  | cons u L ih => exact Nat.le_trans (Nat.le_max_left _ _) (ih _)

theorem le_foldl_max_mem (x : Nat) (L : List α) (u : α) (hu : u ∈ L) :
    f u ≤ L.foldl (fun m u => max m (f u)) x := by
  induction L generalizing x with
  | nil => simp at hu
  | cons v L ih =>
    rcases List.mem_cons.mp hu with rfl | hu
    · exact Nat.le_trans (Nat.le_max_right _ _) (le_foldl_max_init f _ L)
    · exact ih _ hu

theorem foldl_max_le (x z : Nat) (L : List α) (hx : x ≤ z) (hL : ∀ u ∈ L, f u ≤ z) :
    L.foldl (fun m u => max m (f u)) x ≤ z := by
  induction L generalizing x with
  | nil => simpa
  | cons v L ih =>
    exact ih _ (Nat.max_le.mpr ⟨hx, hL v (by simp)⟩) (fun u hu => hL u (by simp [hu]))

end Folds

/-! ## 1. Lane order -/

section Lane
variable {es : List Entry} {w : World} {a b : Entry}

theorem lanePrefix_sub (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    ∀ u ∈ lanePrefix es a, u ∈ lanePrefix es b := by
  intro u hu
  simp only [lanePrefix, List.mem_filter, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hu ⊢
  exact ⟨hu.1, hu.2.1.trans hlane, Nat.le_trans hu.2.2 hn⟩

theorem mem_lanePrefix (ha : a ∈ es) (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    a ∈ lanePrefix es b := by
  simp [lanePrefix, ha, hlane, hn]

/-- Ready is a prefix of every lane. -/
theorem ready_prefix (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce)
    (hb : ready es w b = true) : ready es w a = true := by
  simp only [ready, List.all_eq_true] at hb ⊢
  exact fun u hu => hb u (lanePrefix_sub hlane hn u hu)

/-- Direct score of one transaction at this base fee, using the pool's fee clamps. -/
def paymentAt (baseFee : Nat) (e : Entry) : Int :=
  min (↑(min e.tx.maxPriorityFeePerGas rankLimit) : Int)
    ((↑(min e.tx.maxFeePerGas rankLimit) : Int) - baseFee) + coinbaseTipPerGas e.tx

/-- Caching two minima for a lane gives the same rank at every base fee as pricing
    each transaction separately, even when different transactions set the two minima. -/
theorem rank_eq_prefix_min (es : List Entry) (baseFee : Nat) (e : Entry) :
    rank es baseFee e = (lanePrefix es e).foldl
      (fun score u => min score (paymentAt baseFee u)) (paymentAt baseFee e) := by
  have price (u : Entry) : paymentAt baseFee u =
      min (ownFlatRank u : Int) ((ownSqueezedRankOffset u : Int) - baseFee) := by
    unfold paymentAt ownFlatRank ownSqueezedRankOffset
    omega
  unfold rank flatRank squeezedRankOffset
  rw [price e]
  generalize ownFlatRank e = flat, ownSqueezedRankOffset e = offset
  induction lanePrefix es e generalizing flat offset with
  | nil => rfl
  | cons u us ih =>
    simp only [List.foldl_cons, ih, price u]
    congr 1
    omega

theorem flatRank_mono (ha : a ∈ es) (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    flatRank es b ≤ flatRank es a :=
  le_foldl_min _ _ _ _ (foldl_min_le_mem _ _ _ _ (mem_lanePrefix ha hlane hn))
    (fun u hu => foldl_min_le_mem _ _ _ _ (lanePrefix_sub hlane hn u hu))

theorem squeezedRankOffset_mono (ha : a ∈ es) (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    squeezedRankOffset es b ≤ squeezedRankOffset es a :=
  le_foldl_min _ _ _ _ (foldl_min_le_mem _ _ _ _ (mem_lanePrefix ha hlane hn))
    (fun u hu => foldl_min_le_mem _ _ _ _ (lanePrefix_sub hlane hn u hu))

theorem arrival_mono (ha : a ∈ es) (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    arrival es a ≤ arrival es b :=
  foldl_max_le _ _ _ _ (le_foldl_max_mem (·.seq) _ _ _ (mem_lanePrefix ha hlane hn))
    (fun u hu => le_foldl_max_mem (·.seq) _ _ _ (lanePrefix_sub hlane hn u hu))

end Lane

/-- `b` stands no higher than `a` in every component of the standing. -/
def Standing.below (b a : Standing) : Prop :=
  (b.ready = true → a.ready = true) ∧ b.rank ≤ a.rank ∧ a.arrival ≤ b.arrival ∧ a.nonce ≤ b.nonce

theorem Standing.lt_of_below_of_lt {a b s : Standing} (hb : b.below a) (h : a.lt s) : b.lt s := by
  obtain ⟨hr, hk, harr, hno⟩ := hb
  unfold Standing.lt at *
  cases hbr : b.ready <;> cases har : a.ready <;> cases hs : s.ready <;> simp_all <;> omega

theorem Standing.lt_of_below {a b : Standing} (hb : b.below a) (hn : a.nonce < b.nonce) :
    b.lt a := by
  obtain ⟨hr, hk, harr, _⟩ := hb
  unfold Standing.lt
  cases hbr : b.ready <;> cases har : a.ready <;> simp_all <;> omega

theorem standing_below {es : List Entry} {w : World} {a b : Entry} (ha : a ∈ es)
    (hlane : a.lane = b.lane) (hn : a.nonce ≤ b.nonce) :
    (standing es w b).below (standing es w a) := by
  have h1 := flatRank_mono ha hlane hn
  have h2 := squeezedRankOffset_mono ha hlane hn
  refine ⟨ready_prefix hlane hn, ?_, arrival_mono ha hlane hn, hn⟩
  simp only [standing, rank]
  omega

/-- **Lane order.** A later transaction of a lane stands strictly below an earlier one, whatever
their statuses, fees and arrivals. -/
theorem lane_order {es : List Entry} {w : World} {a b : Entry} (ha : a ∈ es)
    (hlane : a.lane = b.lane) (hn : a.nonce < b.nonce) :
    (standing es w b).lt (standing es w a) :=
  Standing.lt_of_below (standing_below ha hlane (Nat.le_of_lt hn)) hn

/-! ## 2. One transaction per replay slot, and budgets within their limits -/

/-- The invariant of every reachable pool, on its transactions. -/
def TxInv (c : Config) (ts : List Tx) : Prop :=
  (ts.map Tx.hash).Nodup ∧
  ts.Pairwise (fun a b => sameReplaySlot a b = false) ∧
  (∀ v, (ts.filter (·.validity == v)).length ≤ c.maxCount v ∧
    ((ts.filter (·.validity == v)).map Tx.poolSize).sum ≤ c.maxBytes v) ∧
  ∀ a, (ts.filter (·.accounts.contains a)).length ≤ c.maxAccount

def Inv (s : State) : Prop := TxInv s.config (s.pool.txs.map Entry.tx)

theorem sum_le_of_sublist {l₁ l₂ : List Nat} (h : l₁.Sublist l₂) : l₁.sum ≤ l₂.sum := by
  induction h with
  | slnil => simp
  | cons a _ ih => simp; omega
  | cons_cons a _ ih => simp; omega

theorem TxInv.sublist {c : Config} {ts ts' : List Tx} (h : TxInv c ts) (hs : ts'.Sublist ts) :
    TxInv c ts' :=
  ⟨h.1.sublist (hs.map _), h.2.1.sublist hs, fun v =>
    ⟨Nat.le_trans (hs.filter _).length_le (h.2.2.1 v).1,
     Nat.le_trans (sum_le_of_sublist ((hs.filter _).map _)) (h.2.2.1 v).2⟩,
   fun a => Nat.le_trans (hs.filter _).length_le (h.2.2.2 a)⟩

theorem length_filter_le_of_imp {α : Type} {p q : α → Bool} :
    ∀ (l : List α), (∀ y ∈ l, q y = true → p y = true) →
      (l.filter q).length ≤ (l.filter p).length
  | [], _ => by simp
  | y :: l, h => by
    have ih := length_filter_le_of_imp l (fun z hz => h z (List.mem_cons_of_mem _ hz))
    have hy := h y (by simp)
    simp only [List.filter_cons]
    cases hq : q y <;> cases hp : p y <;> simp_all <;> omega

theorem length_filter_lt_of_imp {α : Type} {p q : α → Bool} :
    ∀ (l : List α), (∀ y ∈ l, q y = true → p y = true) → ∀ z ∈ l, p z = true → q z = false →
      (l.filter q).length < (l.filter p).length
  | [], _, _, hz, _, _ => by simp at hz
  | y :: l, h, z, hz, hpz, hqz => by
    have hle := length_filter_le_of_imp l (fun u hu => h u (List.mem_cons_of_mem _ hu))
    have hy := h y (by simp)
    simp only [List.filter_cons]
    rcases List.mem_cons.mp hz with rfl | hz
    · simp only [hpz, hqz]
      simp
      omega
    · have ih := length_filter_lt_of_imp l (fun u hu => h u (List.mem_cons_of_mem _ hu)) z hz hpz hqz
      cases hq : q y <;> cases hp : p y <;> simp_all <;> omega

theorem pairwise_ne {α : Type} {R : α → α → Prop} {l : List α} (h : l.Pairwise R) {a b : α}
    (ha : a ∈ l) (hb : b ∈ l) (hab : a ≠ b) : R a b ∨ R b a := by
  induction h with
  | nil => simp at ha
  | @cons x l hr _ ih =>
    rcases List.mem_cons.mp ha with rfl | ha' <;> rcases List.mem_cons.mp hb with rfl | hb'
    · exact absurd rfl hab
    · exact Or.inl (hr _ hb')
    · exact Or.inr (hr _ ha')
    · exact ih ha' hb'

theorem sameReplaySlot_iff {a b : Tx} : sameReplaySlot a b = true ↔ a.lane = b.lane ∧ a.nonce = b.nonce := by
  simp [sameReplaySlot]

theorem Ctx.scan_fits (x : Ctx) :
    ∀ (l : List Entry) (n : Nat) (vs vs' : List Nat), x.scan l n vs = .ok vs' → x.fits vs' = true
  | [], _, _, _, h => by simp [Ctx.scan] at h
  | e :: rest, n, vs, vs', h => by
    unfold Ctx.scan at h
    split at h
    · simp at h
    split at h
    · simp at h
    split at h
    · exact x.scan_fits rest _ _ _ h
    dsimp only at h
    split at h
    · exact x.scan_fits rest _ _ _ h
    split at h
    · simp at h; subst h; assumption
    · exact x.scan_fits rest _ _ _ h

theorem Ctx.makeRoom_fits (x : Ctx) {vs vs' : List Nat} (h : x.makeRoom vs = .ok vs') :
    x.fits vs' = true := by
  unfold Ctx.makeRoom at h
  split at h
  · simp at h; subst h; assumption
  · exact x.scan_fits _ _ _ _ h

theorem Ctx.room_fits (x : Ctx) {vs : List Nat} (h : x.room = .ok vs) : x.fits vs = true := by
  unfold Ctx.room at h
  split at h
  · simp at h
  split at h
  · simp at h
  simp at h
  subst h
  exact x.makeRoom_fits (by assumption)

theorem Ctx.pick_mem (x : Ctx) (l : List Entry) {v : Entry} (h : x.pick l = some v) : v ∈ l := by
  suffices ∀ acc, l.foldl (fun acc e => match acc with
      | none => some e
      | some b => if x.better e b then some e else some b) acc = some v → acc = some v ∨ v ∈ l by
    rcases this none h with h | h
    · cases h
    · exact h
  clear h
  induction l with
  | nil => exact fun acc h => Or.inl h
  | cons e rest ih =>
    intro acc h
    rw [List.foldl_cons] at h
    rcases ih _ h with h | h
    · cases acc with
      | none => simp at h; subst h; simp
      | some b =>
        simp only at h
        split at h
        · simp at h; subst h; simp
        · simp at h; subst h; exact Or.inl rfl
    · exact Or.inr (List.mem_cons_of_mem _ h)

/-- The transactions charging `a` that the victims `vs` leave in the pool. -/
def Ctx.charging (x : Ctx) (a : Addr) (vs : List Nat) : List Entry :=
  x.es.filter (fun e => e.tx.accounts.contains a && !x.freed vs e.hash)

theorem Ctx.freed_mono (x : Ctx) {vs vs' : List Nat} (h : ∀ g ∈ vs, g ∈ vs') {k : Nat}
    (hk : x.freed vs k = true) : x.freed vs' k = true := by
  simp only [Ctx.freed, Bool.or_eq_true, List.contains_iff_mem] at hk ⊢
  rcases hk with hk | hk
  · exact Or.inl hk
  · exact Or.inr (h _ hk)

theorem Ctx.charging_mono (x : Ctx) (a : Addr) {vs vs' : List Nat} (h : ∀ g ∈ vs, g ∈ vs') :
    (x.charging a vs').length ≤ (x.charging a vs).length := by
  refine length_filter_le_of_imp _ (fun e _ he => ?_)
  simp only [Bool.and_eq_true, Bool.not_eq_true'] at he ⊢
  refine ⟨he.1, ?_⟩
  cases hf : x.freed vs e.hash
  · rfl
  · rw [x.freed_mono h hf] at he
    exact absurd he.2 (by simp)

theorem Ctx.evict_mono (x : Ctx) (v : Entry) (vs : List Nat) : ∀ g ∈ vs, g ∈ x.evict v vs :=
  fun _ hg => List.mem_append_left _ hg

theorem Ctx.scan_mono (x : Ctx) :
    ∀ (l : List Entry) (n : Nat) (vs vs' : List Nat), x.scan l n vs = .ok vs' → ∀ g ∈ vs, g ∈ vs'
  | [], _, _, _, h => by simp [Ctx.scan] at h
  | e :: rest, n, vs, vs', h => by
    unfold Ctx.scan at h
    split at h
    · simp at h
    split at h
    · simp at h
    split at h
    · exact x.scan_mono rest _ _ _ h
    dsimp only at h
    split at h
    · exact x.scan_mono rest _ _ _ h
    split at h
    · simp at h; subst h; exact x.evict_mono _ _
    · exact fun g hg => x.scan_mono rest _ _ _ h g (x.evict_mono _ _ g hg)

theorem Ctx.makeRoom_mono (x : Ctx) {vs vs' : List Nat} (h : x.makeRoom vs = .ok vs') :
    ∀ g ∈ vs, g ∈ vs' := by
  unfold Ctx.makeRoom at h
  split at h
  · simp at h; subst h; exact fun _ hg => hg
  · exact x.scan_mono _ _ _ _ h

/-- At each account it walks, the cap eviction leaves room for the newcomer: with fewer
transactions charging an account than the cap, nothing is evicted for it, and at the cap it
evicts a transaction charging it. -/
theorem Ctx.capEvict_cap (x : Ctx)
    (hcap : ∀ a, (x.es.filter (fun e => e.tx.accounts.contains a)).length ≤ x.c.maxAccount) :
    ∀ (accts : List Addr) (vs vs' : List Nat), x.capEvict accts vs = .ok vs' →
      (∀ g ∈ vs, g ∈ vs') ∧ ∀ a ∈ accts, (x.charging a vs').length + 1 ≤ x.c.maxAccount
  | [], vs, vs', h => by
    simp [Ctx.capEvict] at h; subst h; exact ⟨fun _ hg => hg, by simp⟩
  | a :: rest, vs, vs', h => by
    unfold Ctx.capEvict at h
    dsimp only at h
    split at h
    · rename_i hlt
      obtain ⟨hsub, hrest⟩ := x.capEvict_cap hcap rest _ _ h
      refine ⟨hsub, fun b hb => ?_⟩
      rcases List.mem_cons.mp hb with rfl | hb
      · have := x.charging_mono b hsub
        simp only [Ctx.charging] at this ⊢
        omega
      · exact hrest b hb
    split at h
    · simp at h
    split at h
    · simp at h
    rename_i v hpick
    have hv := x.pick_mem _ hpick
    simp only [List.mem_filter, Bool.and_eq_true, Bool.not_eq_true'] at hv
    obtain ⟨hsub, hrest⟩ := x.capEvict_cap hcap rest _ _ h
    refine ⟨fun g hg => hsub g (x.evict_mono _ _ g hg), fun b hb => ?_⟩
    rcases List.mem_cons.mp hb with rfl | hb
    · have hvin : v.hash ∈ vs' := hsub _ (by
        simp only [Ctx.evict, List.mem_append, List.mem_map, List.mem_filter, Bool.and_eq_true,
          beq_iff_eq, decide_eq_true_eq, Bool.not_eq_true']
        exact Or.inr ⟨v, ⟨hv.1.1, ⟨⟨rfl, Nat.le_refl _⟩, hv.1.2.2⟩⟩, rfl⟩)
      have h1 : (x.charging b vs').length < (x.charging b vs).length := by
        refine length_filter_lt_of_imp _ (fun e _ he => ?_) v hv.1.1 ?_ ?_
        · simp only [Bool.and_eq_true, Bool.not_eq_true'] at he ⊢
          refine ⟨he.1, ?_⟩
          cases hf : x.freed vs e.hash
          · rfl
          · rw [x.freed_mono (fun g hg => hsub g (x.evict_mono _ _ g hg)) hf] at he
            exact absurd he.2 (by simp)
        · simp only [Bool.and_eq_true, Bool.not_eq_true']
          exact ⟨hv.1.2.1, hv.1.2.2⟩
        · simp [Ctx.freed, hvin]
      have h2 : (x.charging b vs).length ≤
          (x.es.filter (fun e => e.tx.accounts.contains b)).length :=
        length_filter_le_of_imp _ (fun e _ he => by
          simp only [Bool.and_eq_true] at he
          exact he.1)
      have := hcap b
      omega
    · exact hrest b hb

/-- An admission leaves room under the cap of every account the newcomer charges. -/
theorem Ctx.room_cap (x : Ctx) (hinv : TxInv x.c (x.es.map Entry.tx)) {vs : List Nat}
    (h : x.room = .ok vs) : ∀ a ∈ x.t.accounts, (x.charging a vs).length + 1 ≤ x.c.maxAccount := by
  have hcap : ∀ a, (x.es.filter (fun e => e.tx.accounts.contains a)).length ≤ x.c.maxAccount := by
    intro a
    have := hinv.2.2.2 a
    rw [List.filter_map, List.length_map] at this
    exact this
  unfold Ctx.room at h
  split at h
  · simp at h
  rename_i vs₀ hcapE
  split at h
  · simp at h
  simp at h
  subst h
  obtain ⟨-, hroom⟩ := x.capEvict_cap hcap _ _ _ hcapE
  intro a ha
  have := x.charging_mono a (x.makeRoom_mono (by assumption))
  have := hroom a ha
  omega

/-- What admission adds keeps the invariant: the newcomer's hash is new, the transaction holding
its replay slot is removed, its budget fits once the victims leave, and so does the cap of every
account it charges. -/
theorem held_inv (x : Ctx) (vs : List Nat) (n : Nat) (h : TxInv x.c (x.es.map Entry.tx))
    (hnew : ∀ e ∈ x.es, ¬ (e.hash == x.t.hash) = true)
    (hrep : x.replaced = (x.es.find? (fun e => sameReplaySlot e.tx x.t)).map (fun e : Entry => e.hash))
    (hfits : x.fits vs = true)
    (hacct : ∀ a ∈ x.t.accounts, (x.charging a vs).length + 1 ≤ x.c.maxAccount) :
TxInv x.c ((x.es.filter (fun e : Entry => !x.freed vs e.hash) ++ [(⟨x.t, n⟩ : Entry)]).map
      Entry.tx) := by
  obtain ⟨hnodup, hpair, hbud, hcap⟩ := h
  have hsub : ((x.es.filter (fun e => !x.freed vs e.hash)).map Entry.tx).Sublist
      (x.es.map Entry.tx) := List.filter_sublist.map _
  refine ⟨?_, ?_, ?_, ?_⟩
  · rw [List.map_append, List.map_append, List.nodup_append]
    refine ⟨hnodup.sublist (hsub.map _), by simp, ?_⟩
    intro a ha b hb
    simp only [List.map_map, List.mem_map, List.mem_filter, Function.comp] at ha
    obtain ⟨e, ⟨he, _⟩, rfl⟩ := ha
    simp only [List.map_cons, List.map_nil, List.mem_singleton] at hb
    subst hb
    have := hnew e he
    simp only [Entry.hash, beq_iff_eq] at this
    exact this
  · rw [List.map_append, List.pairwise_append]
    refine ⟨hpair.sublist hsub, by simp, ?_⟩
    intro a ha b hb
    simp only [List.map_cons, List.map_nil, List.mem_singleton] at hb
    subst hb
    simp only [List.mem_map, List.mem_filter] at ha
    obtain ⟨e, ⟨he, hfree⟩, rfl⟩ := ha
    cases hs : sameReplaySlot e.tx x.t
    · rfl
    exfalso
    cases hf : x.es.find? (fun e => sameReplaySlot e.tx x.t) with
    | none => exact (List.find?_eq_none.mp hf e he) hs
    | some r =>
      have hr := List.mem_of_find?_eq_some hf
      have hrs := List.find?_some hf
      rw [hf] at hrep
      have hne : r ≠ e := by
        rintro rfl
        have : x.freed vs r.hash = true := by simp [Ctx.freed, hrep, Entry.hash]
        rw [this] at hfree
        contradiction
      rw [List.pairwise_map] at hpair
      rw [sameReplaySlot_iff] at hs hrs
      have hre : sameReplaySlot r.tx e.tx = true := sameReplaySlot_iff.mpr
        ⟨hrs.1.trans hs.1.symm, hrs.2.trans hs.2.symm⟩
      have her : sameReplaySlot e.tx r.tx = true := sameReplaySlot_iff.mpr
        ⟨hs.1.trans hrs.1.symm, hs.2.trans hrs.2.symm⟩
      rcases pairwise_ne hpair hr he hne with h | h
      · rw [hre] at h; contradiction
      · rw [her] at h; contradiction
  · intro v
    simp only [Ctx.fits, Bool.and_eq_true, Ctx.held] at hfits
    rw [List.map_append, List.filter_append]
    by_cases hv : x.t.validity = v
    · subst hv
      have hheld : (List.map Entry.tx (List.filter (fun e => !x.freed vs e.hash) x.es)).filter
          (·.validity == x.t.validity) =
          (x.es.filter (fun e => e.tx.validity == x.t.validity && !x.freed vs e.hash)).map
            Entry.tx := by
        rw [List.filter_map, List.filter_filter]
        rfl
      rw [hheld]
      simp only [List.map_cons, List.map_nil, List.filter_cons, beq_self_eq_true, ↓reduceIte,
        List.filter_nil, List.length_append, List.length_map, List.length_cons, List.length_nil,
        List.map_append, List.map_map, List.sum_append, List.sum_cons, List.sum_nil]
      exact ⟨by have := of_decide_eq_true hfits.1; omega, of_decide_eq_true hfits.2⟩
    · have hnil : List.filter (·.validity == v) [x.t] = [] := by simp [hv]
      simp only [List.map_cons, List.map_nil] at hnil ⊢
      rw [hnil, List.append_nil]
      exact ⟨Nat.le_trans (hsub.filter _).length_le (hbud v).1,
        Nat.le_trans (sum_le_of_sublist ((hsub.filter _).map _)) (hbud v).2⟩
  · intro a
    rw [List.map_append, List.filter_append, List.length_append, List.filter_map,
      List.length_map, List.filter_filter]
    have hleft : (x.es.filter (fun e => (e.tx.accounts.contains a && !x.freed vs e.hash))).length
        = (x.charging a vs).length := rfl
    by_cases ha : a ∈ x.t.accounts
    · have := hacct a ha
      have hn : ([(⟨x.t, n⟩ : Entry)].map Entry.tx).filter (·.accounts.contains a) = [x.t] := by
        simp [ha]
      rw [hn]
      simp only [Function.comp_def, List.length_singleton] at hleft ⊢
      omega
    · have hn : ([(⟨x.t, n⟩ : Entry)].map Entry.tx).filter (·.accounts.contains a) = [] := by
        simp [ha]
      rw [hn]
      have h1 : (x.charging a vs).length ≤ (x.es.filter (fun e => e.tx.accounts.contains a)).length :=
        length_filter_le_of_imp _ (fun e _ he => by
          simp only [Bool.and_eq_true] at he
          exact he.1)
      have h2 := hcap a
      rw [List.filter_map, List.length_map] at h2
      simp only [Function.comp_def, List.length_nil] at hleft h1 h2 ⊢
      omega

theorem admit_inv (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool)
    (h : TxInv c (p.txs.map Entry.tx)) :
    TxInv c ((admit c w p t stale).2.1.txs.map Entry.tx) := by
  unfold admit
  dsimp only
  split
  · exact h
  rename_i hnone
  repeat (first
    | exact h
    | exact held_inv (admitCtx c w p t) _ _ h (List.find?_eq_none.mp hnone) rfl
        (Ctx.room_fits _ (by assumption)) (Ctx.room_cap _ h (by assumption))
    | split
    | dsimp only)

theorem removeWhere_sublist (es : List Entry) (r : Entry → Option Removal) :
    (removeWhere es r).1.Sublist es := List.filter_sublist

theorem envStage_sublist (old : Env) (w : World) (es : List Entry) :
    (envStage old w es).1.Sublist es := by
  simp only [envStage, removeWhere]
  exact List.filter_sublist.trans List.filter_sublist

theorem step_sublist (old new : World) (ext : Bool) (inc on : List Nat) (es : List Entry) :
    (step old new ext inc on es).1.Sublist es := by
  simp only [step, removeWhere]
  exact (envStage_sublist _ _ _).trans (List.filter_sublist.trans List.filter_sublist)


/-- Every input keeps the invariant, whatever the chain state it carries. -/
theorem apply_inv (s : State) (i : Input) (h : Inv s) : Inv (s.apply i).1 := by
  unfold Inv at *
  cases i with
  | admit t stale =>
    simp only [State.apply]
    exact admit_inv _ _ _ _ _ h
  | step w ext inc on =>
    simp only [State.apply]
    exact h.sublist ((step_sublist _ _ _ _ _ _).map _)
  | env e =>
    simp only [State.apply]
    exact h.sublist ((envStage_sublist _ _ _).map _)
  | reject hash =>
    simp only [State.apply, State.withTxs]
    exact h.sublist ((removeWhere_sublist _ _).map _)
  | resync w =>
    simp only [State.apply]
    exact ⟨by simp, by simp, fun v => by simp, fun a => by simp⟩

/-- **One transaction per replay slot, budgets within limits.** From an empty pool, any sequence
of admissions, blocks, rewinds, environments, rejections and resyncs keeps every
replay slot held at most once, hashes unique, every budget within its count and byte limits,
and every account charged by at most `maxAccount` transactions. -/
theorem run_inv (c : Config) (w : World) (inputs : List Input) :
    Inv (inputs.foldl (fun s i => (s.apply i).1) { config := c, world := w }) := by
  suffices ∀ s : State, Inv s → Inv (inputs.foldl (fun s i => (s.apply i).1) s) from
    this _ ⟨by simp, by simp, fun v => by simp, fun a => by simp⟩
  induction inputs with
  | nil => exact fun _ h => h
  | cons i rest ih => exact fun s h => ih _ (apply_inv s i h)

theorem eviction_suffix {es : List Entry} {w : World} {a b : Entry} {s : Eviction}
    (ha : a ∈ es) (hl : a.lane = b.lane) (hn : a.nonce ≤ b.nonce)
    (h : (eviction es w a).lt s) : (eviction es w b).lt s := by
  have hi : inBlock es w b = true → inBlock es w a = true := by
    simp only [inBlock, List.all_eq_true]
    exact fun hb u hu => hb u (lanePrefix_sub hl hn u hu)
  have ht : (eviction es w b).tier ≤ (eviction es w a).tier := by
    have hr := ready_prefix (es := es) (w := w) hl hn
    simp only [Eviction.tier, eviction, standing]
    grind
  obtain ⟨_, hk, harr, hno⟩ := standing_below (w := w) ha hl hn
  unfold Eviction.lt at *
  simp only [eviction] at h ht ⊢
  omega

/-! ## 3. Eviction takes only transactions below the newcomer -/

/-- Every hash in `vs` names a pooled transaction strictly below the newcomer. -/
def Ctx.Good (x : Ctx) (vs : List Nat) : Prop :=
  ∀ h ∈ vs, ∃ e ∈ x.es, e.hash = h ∧ (x.st e).lt x.sN

theorem Ctx.good_evict (x : Ctx) {v : Entry} {vs : List Nat} (hv : v ∈ x.es)
    (hlt : (x.st v).lt x.sN) (hg : x.Good vs) : x.Good (x.evict v vs) := by
  intro h hh
  simp only [Ctx.evict, List.mem_append, List.mem_map, List.mem_filter] at hh
  rcases hh with hh | ⟨u, ⟨hu, hcond⟩, rfl⟩
  · exact hg h hh
  · simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hcond
    exact ⟨u, hu, rfl,
      eviction_suffix hv hcond.1.1.symm hcond.1.2 hlt⟩

theorem Ctx.capEvict_good (x : Ctx) :
    ∀ (accts : List Addr) (vs vs' : List Nat), x.Good vs → x.capEvict accts vs = .ok vs' →
      x.Good vs'
  | [], vs, vs', hg, h => by simp [Ctx.capEvict] at h; subst h; exact hg
  | a :: rest, vs, vs', hg, h => by
    unfold Ctx.capEvict at h
    dsimp only at h
    split at h
    · exact x.capEvict_good rest _ _ hg h
    split at h
    · simp at h
    rename_i hready
    split at h
    · simp at h
    rename_i v hpick
    have hv := x.pick_mem _ hpick
    simp only [List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true] at hv
    have hlt : (x.st v).lt x.sN := by
      left
      have hr : x.sN.ready = true := by simpa using hready
      simp [Eviction.tier, hv.2, hr] <;> split <;> decide
    exact x.capEvict_good rest _ _ (x.good_evict hv.1.1 hlt hg) h

theorem Ctx.scan_good (x : Ctx) :
    ∀ (l : List Entry) (n : Nat) (vs vs' : List Nat), (∀ e ∈ l, e ∈ x.es) → x.Good vs →
      x.scan l n vs = .ok vs' → x.Good vs'
  | [], _, _, _, _, _, h => by simp [Ctx.scan] at h
  | e :: rest, n, vs, vs', hl, hg, h => by
    have hrest : ∀ u ∈ rest, u ∈ x.es := fun u hu => hl u (List.mem_cons_of_mem _ hu)
    unfold Ctx.scan at h
    split at h
    · simp at h
    split at h
    · simp at h
    rename_i hlt0
    have hlt : (x.st e).lt x.sN := by simpa using hlt0
    split at h
    · exact x.scan_good rest _ _ _ hrest hg h
    dsimp only at h
    split at h
    · exact x.scan_good rest _ _ _ hrest hg h
    have hg' := x.good_evict (hl e (by simp)) hlt hg
    split at h
    · simp at h; subst h; exact hg'
    · exact x.scan_good rest _ _ _ hrest hg' h

theorem Ctx.makeRoom_good (x : Ctx) {vs vs' : List Nat} (hg : x.Good vs)
    (h : x.makeRoom vs = .ok vs') : x.Good vs' := by
  unfold Ctx.makeRoom at h
  split at h
  · simp at h; subst h; exact hg
  · refine x.scan_good _ _ _ _ ?_ hg h
    intro e he
    exact (List.mem_filter.mp (List.mem_mergeSort.mp he)).1

theorem replaced_only (o : Option Entry) :
    ∀ y ∈ (o.map (fun e => (e.hash, Removal.replaced))).toList, y.2 = Removal.replaced := by
  cases o <;> simp

theorem Ctx.room_good (x : Ctx) {vs : List Nat} (h : x.room = .ok vs) : x.Good vs := by
  unfold Ctx.room at h
  split at h
  · simp at h
  rename_i hcap
  split at h
  · simp at h
  simp at h
  subst h
  exact x.makeRoom_good (x.capEvict_good _ _ _ (by simp [Ctx.Good]) hcap) (by assumption)

theorem Ctx.held_evicted (x : Ctx) {vs : List Nat} {L : Removed}
    {hv : Nat} (hroom : x.room = .ok vs)
    (hL : ∀ y ∈ L, y.2 = Removal.replaced)
    (hmem : (hv, Removal.evicted) ∈ vs.map (fun h : Nat => (h, Removal.evicted)) ++ L) :
    ∃ e ∈ x.es, e.hash = hv ∧ (x.st e).lt x.sN := by
  rcases List.mem_append.mp hmem with hm | hm
  · simp only [List.mem_map, Prod.mk.injEq] at hm
    obtain ⟨_, hh, rfl, -⟩ := hm
    exact x.room_good hroom _ hh
  · have := hL _ hm
    simp at this

/-- **Eviction only takes lower transactions.** Every transaction an admission evicts, at an
account's cap or for room in a budget, lane suffixes included, stood strictly below the newcomer
before the admission. -/
theorem admit_evicts_lower (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool) :
    ∀ hv, (hv, Removal.evicted) ∈ (admit c w p t stale).2.2 →
      ∃ e ∈ p.txs, e.hash = hv ∧ (eviction p.txs w e).lt (newcomerStanding p w t) := by
  unfold admit
  dsimp only
  repeat (first
    | focus (intro hv hmem; simp at hmem; done)
    | focus (intro hv hmem
             exact Ctx.held_evicted (admitCtx c w p t) ‹_› (replaced_only _) hmem)
    | split
    | dsimp only)

/-! ## 4. A refusal changes nothing -/

/-- **A refusal changes nothing.** An admission that does not hold the newcomer (stale check,
consumed replay slot, expiry, funds, price, account cap, pool room) leaves the pool as it was and
removes nothing. -/
theorem admit_refusal_unchanged (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool)
    (h : (admit c w p t stale).1 ≠ .held) : (admit c w p t stale).2 = (p, []) := by
  revert h
  unfold admit
  dsimp only
  repeat (first
    | focus (intro h; rfl)
    | focus (intro h; exact absurd rfl h)
    | split
    | dsimp only)

end Mempool
