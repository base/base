import Mempool.Pool.Fresh
import Mempool.Pool.Promise

/-!
# A transaction behind a nonce gap holds no funds

`gapped_never_starves`: in every reachable pool, a transaction with a nonce gap ahead of it in
its lane never waits for funds, and holding it never changes whether any other transaction
waits for funds: each waits for funds exactly as it would in the same pool without it. So one
signed transaction that cannot execute, such as nonce 1 of an account without nonce 0, cannot
hold the balance of an account it charges ahead of transactions that can run.
-/

namespace Mempool

/-- The number of transactions of `e`'s lane below nonce `k`. -/
def below (es : List Entry) (e : Entry) (k : Nat) : Nat :=
  ((laneOf es e).filter (fun u => decide (u.nonce < k))).length

theorem contiguous_iff {es : List Entry} {w : World} {e : Entry} {n : Nat}
    (hn : nextNonce w e = some n) : contiguous es w e = true ↔ e.nonce = n + below es e e.nonce := by
  simp [contiguous, hn, below]

theorem nextNonce_lane {w : World} {a b : Entry} (h : a.lane = b.lane) :
    nextNonce w a = nextNonce w b := by
  simp only [nextNonce, h]

theorem laneOf_lane {es : List Entry} {a b : Entry} (h : a.lane = b.lane) :
    laneOf es a = laneOf es b := by
  simp only [laneOf, h]

/-- A transaction whose replay slot is not consumed is at or above its lane's next nonce. -/
theorem le_nonce_of_fresh {w : World} {e : Entry} {n : Nat} (hn : nextNonce w e = some n)
    (hf : replaySlotConsumed w e.tx = false) : n ≤ e.nonce := by
  simp only [nextNonce, Entry.lane, Tx.lane] at hn
  simp only [replaySlotConsumed] at hf
  simp only [Entry.nonce, Tx.nonce]
  split at hn <;> split at hf <;> simp_all <;> omega

theorem below_succ (L : List Entry) (k : Nat) :
    (L.filter (fun u => decide (u.nonce < k + 1))).length =
      (L.filter (fun u => decide (u.nonce < k))).length + (L.filter (fun u => u.nonce == k)).length := by
  induction L with
  | nil => simp
  | cons u L ih =>
    by_cases h1 : u.nonce < k
    · have h2 : u.nonce < k + 1 := by omega
      have h3 : u.nonce ≠ k := by omega
      simp only [List.filter_cons, decide_eq_true h1, decide_eq_true h2,
        beq_eq_false_iff_ne.mpr h3, ↓reduceIte, Bool.false_eq_true, List.length_cons, ih]
      omega
    · by_cases h3 : u.nonce = k
      · have h2 : u.nonce < k + 1 := by omega
        simp only [List.filter_cons, decide_eq_false h1, decide_eq_true h2, beq_iff_eq.mpr h3,
          ↓reduceIte, Bool.false_eq_true, List.length_cons, ih]
        omega
      · have h2 : ¬ u.nonce < k + 1 := by omega
        simp only [List.filter_cons, decide_eq_false h1, decide_eq_false h2,
          beq_eq_false_iff_ne.mpr h3, ↓reduceIte, Bool.false_eq_true, ih]

/-- With no two transactions on one replay slot, a lane holds at most one transaction per
nonce. -/
theorem lane_at_most_one {es : List Entry}
    (hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false)) (e : Entry) (k : Nat) :
    ((laneOf es e).filter (fun u => u.nonce == k)).length ≤ 1 := by
  induction es with
  | nil => simp [laneOf]
  | cons a es ih =>
    rw [List.pairwise_cons] at hslots
    have ih := ih hslots.2
    by_cases ha : a.lane = e.lane ∧ a.nonce = k
    · have hnone : (laneOf es e).filter (fun u => u.nonce == k) = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro u hu hk
        simp only [laneOf, List.mem_filter, beq_iff_eq] at hu hk
        have := hslots.1 u hu.1
        rw [sameReplaySlot_iff.mpr ⟨ha.1.trans hu.2.symm, ha.2.trans hk.symm⟩] at this
        contradiction
      simp only [laneOf, List.filter_cons, ha.1, ha.2, beq_self_eq_true, ↓reduceIte,
        List.length_cons] at hnone ⊢
      simp [hnone]
    · have : (laneOf (a :: es) e).filter (fun u => u.nonce == k) =
          (laneOf es e).filter (fun u => u.nonce == k) := by
        simp only [laneOf, List.filter_cons]
        by_cases hl : a.lane = e.lane
        · have hk : a.nonce ≠ k := fun hk => ha ⟨hl, hk⟩
          simp [hl, hk]
        · simp [hl]
      rw [this]
      exact ih

/-- Between nonces `a` and `a + d`, a lane holds at most `d` transactions. -/
theorem below_add_le {es : List Entry}
    (hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false)) (e : Entry) (a : Nat) :
    ∀ d, below es e (a + d) ≤ below es e a + d
  | 0 => by simp
  | d + 1 => by
    have ih := below_add_le hslots e a d
    have h1 := below_succ (laneOf es e) (a + d)
    have h2 := lane_at_most_one hslots e (a + d)
    simp only [below] at ih ⊢
    rw [← Nat.add_assoc, h1]
    omega

/-- No transaction of a lane whose transactions are all fresh is below its next nonce. -/
theorem below_next {es : List Entry} {w : World} {e : Entry} {n : Nat}
    (hfresh : ∀ u ∈ es, replaySlotConsumed w u.tx = false) (hn : nextNonce w e = some n) :
    below es e n = 0 := by
  simp only [below, List.length_eq_zero_iff, List.filter_eq_nil_iff, decide_eq_true_eq, Nat.not_lt]
  intro u hu
  simp only [laneOf, List.mem_filter, beq_iff_eq] at hu
  exact le_nonce_of_fresh ((nextNonce_lane hu.2).trans hn) (hfresh u hu.1)

/-- In a pool with one transaction per replay slot, all fresh, the transactions before one with
no gap ahead have no gap ahead either. -/
theorem contiguous_before {es : List Entry} {w : World} {g u : Entry}
    (hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false))
    (hfresh : ∀ u ∈ es, replaySlotConsumed w u.tx = false) (hg : g ∈ es)
    (hu : contiguous es w u = true) (hl : g.lane = u.lane) (hn : g.nonce ≤ u.nonce) :
    contiguous es w g = true := by
  cases hnext : nextNonce w u with
  | none => simp [contiguous, nextNonce_lane hl, hnext]
  | some n =>
    have hgn : nextNonce w g = some n := (nextNonce_lane hl).trans hnext
    rw [contiguous_iff hgn]
    rw [contiguous_iff hnext] at hu
    have hge := le_nonce_of_fresh hgn (hfresh g hg)
    have h0 := below_next (e := g) hfresh hgn
    have hup := below_add_le hslots g n (g.nonce - n)
    have hgu := below_add_le hslots g g.nonce (u.nonce - g.nonce)
    rw [h0, Nat.add_sub_cancel' hge] at hup
    rw [Nat.add_sub_cancel' hn] at hgu
    simp only [below, laneOf_lane hl] at hu hup hgu ⊢
    omega

section Drop

variable {es : List Entry} {w : World} {g : Entry}

/-- The pool without `g`. -/
def without (es : List Entry) (g : Entry) : List Entry := es.filter (fun u => u.hash != g.hash)

/-- What a pool holding a gapped `g` must satisfy, as every reachable pool does. -/
structure GapHeld (es : List Entry) (w : World) (g : Entry) : Prop where
  nodup : (es.map Entry.hash).Nodup
  slots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false)
  fresh : ∀ u ∈ es, replaySlotConsumed w u.tx = false
  mem : g ∈ es
  gapped : contiguous es w g = false

theorem GapHeld.eq_g (h : GapHeld es w g) {u : Entry} (hu : u ∈ es) (hh : u.hash = g.hash) :
    u = g := Ctx.eq_of_hash h.nodup hu h.mem hh

/-- `g` is in the lane prefix of no transaction with no gap ahead. -/
theorem GapHeld.not_before (h : GapHeld es w g) {u : Entry} (hu : contiguous es w u = true) :
    ¬ (g.lane = u.lane ∧ g.nonce ≤ u.nonce) := fun hb => by
  have := contiguous_before h.slots h.fresh h.mem hu hb.1 hb.2
  rw [h.gapped] at this
  contradiction

/-- Dropping `g` leaves every filter that `g` fails unchanged. -/
theorem GapHeld.filter_without (h : GapHeld es w g) (P : Entry → Bool) (hP : P g = false) :
    (without es g).filter P = es.filter P := by
  rw [without, List.filter_filter]
  apply List.filter_congr
  intro u hu
  by_cases hh : u.hash = g.hash
  · rw [h.eq_g hu hh, hP]; simp
  · simp [hh]

/-- Dropping `g` leaves whether a transaction has a gap ahead unchanged. -/
theorem GapHeld.contiguous_without (h : GapHeld es w g) (u : Entry) :
    contiguous (without es g) w u = contiguous es w u := by
  cases hnext : nextNonce w u with
  | none => simp [contiguous, hnext]
  | some n =>
    have hlane : laneOf (without es g) u = (laneOf es u).filter (fun v => v.hash != g.hash) := by
      simp only [laneOf, without, List.filter_filter, Bool.and_comm]
    by_cases hb : g.lane = u.lane ∧ g.nonce < u.nonce
    · -- `g` is before `u`: `u` has a gap ahead in both, and one transaction fewer before it
      -- without `g`.
      have hu : contiguous es w u = false := by
        cases hc : contiguous es w u
        · rfl
        · exact absurd ⟨hb.1, Nat.le_of_lt hb.2⟩ (h.not_before hc)
      rw [hu]
      have hle := below_add_le h.slots u n (u.nonce - n)
      rw [below_next h.fresh hnext] at hle
      have hlt : ((laneOf (without es g) u).filter (fun v => decide (v.nonce < u.nonce))).length <
          below es u u.nonce := by
        rw [hlane, List.filter_filter]
        have : (laneOf es u).filter (fun v => decide (v.nonce < u.nonce) && (v.hash != g.hash)) =
            ((laneOf es u).filter (fun v => decide (v.nonce < u.nonce))).filter
              (fun v => v.hash != g.hash) := by
          rw [List.filter_filter]
          apply List.filter_congr
          intro v _
          exact Bool.and_comm _ _
        rw [this, below]
        apply List.length_filter_lt_length_iff_exists.mpr
        exact ⟨g, by simp [laneOf, h.mem, hb.1, hb.2], by simp⟩
      cases hc : contiguous (without es g) w u
      · rfl
      · exfalso
        rw [contiguous_iff hnext] at hc
        simp only [below] at hc hlt hle
        by_cases hge : n ≤ u.nonce
        · rw [Nat.add_sub_cancel' hge] at hle
          omega
        · omega
    · have : (laneOf (without es g) u).filter (fun v => decide (v.nonce < u.nonce)) =
          (laneOf es u).filter (fun v => decide (v.nonce < u.nonce)) := by
        simp only [laneOf]
        rw [List.filter_filter, List.filter_filter, h.filter_without]
        simp only [Bool.and_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not]
        by_cases hl : g.lane = u.lane
        · exact Or.inl (fun hn => hb ⟨hl, hn⟩)
        · exact Or.inr hl
      simp only [contiguous, hnext, this]

/-- Dropping `g` leaves the arrival of a transaction with no gap ahead unchanged. -/
theorem GapHeld.arrival_without (h : GapHeld es w g) {u : Entry}
    (hu : contiguous es w u = true) : arrival (without es g) u = arrival es u := by
  have : lanePrefix (without es g) u = lanePrefix es u := by
    unfold lanePrefix
    apply h.filter_without
    simp only [Bool.and_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not]
    by_cases hl : g.lane = u.lane
    · exact Or.inr (fun hn => h.not_before hu ⟨hl, hn⟩)
    · exact Or.inl hl
  unfold arrival
  rw [this]

/-- Dropping `g` leaves what an account must cover for a transaction with no gap ahead
unchanged. -/
theorem GapHeld.fundSum_without (h : GapHeld es w g) (a : Addr) {e : Entry}
    (he : contiguous es w e = true) : fundSum (without es g) w a e = fundSum es w a e := by
  unfold fundSum
  congr 2
  rw [without, List.filter_filter, ← without]
  apply List.filter_congr
  intro u hu
  by_cases hh : u.hash = g.hash
  · rw [h.eq_g hu hh, h.gapped]
    simp
  · simp only [h.contiguous_without]
    cases hc : contiguous es w u
    · simp
    · simp [fundsFirst, h.arrival_without hc, h.arrival_without he, hh]

/-- **Held, a gapped transaction changes no one's funding.** It never waits for funds itself, and
every other transaction waits for funds exactly as it would without it. -/
theorem GapHeld.funds (h : GapHeld es w g) :
    (waits es w g).funds = false ∧
      ∀ e ∈ es, e.hash ≠ g.hash → (waits es w e).funds = (waits (without es g) w e).funds := by
  refine ⟨by simp [waits, h.gapped], fun e _ _ => ?_⟩
  simp only [waits, h.contiguous_without]
  cases hc : contiguous es w e
  · rfl
  · simp only [Bool.true_and, h.fundSum_without _ hc]

end Drop

/-- **A gapped transaction never starves the ones that can run.** In every state reachable from
an empty pool, a pooled transaction with a nonce gap ahead of it in its lane never waits for
funds, and every other pooled transaction waits for funds exactly as it would in the same pool
without it: adding or holding a gapped transaction never makes one with no gap ahead short of
funds. -/
theorem gapped_never_starves (c : Config) (w : World) (inputs : List Input) {s : State}
    (hs : s = inputs.foldl (fun s i => (s.apply i).1) { config := c, world := w }) {g : Entry}
    (hg : g ∈ s.pool.txs) (hgap : contiguous s.pool.txs s.world g = false) :
    (waits s.pool.txs s.world g).funds = false ∧
      ∀ e ∈ s.pool.txs, e.hash ≠ g.hash →
        (waits s.pool.txs s.world e).funds = (waits (without s.pool.txs g) s.world e).funds := by
  subst hs
  have hinv := run_inv c w inputs
  have hfresh := run_fresh c w inputs
  exact GapHeld.funds
    { nodup := by have := hinv.1; rw [List.map_map] at this; exact this
      slots := List.pairwise_map.mp hinv.2.1
      fresh := fun u hu => (hfresh u hu).1
      mem := hg
      gapped := hgap }

end Mempool
