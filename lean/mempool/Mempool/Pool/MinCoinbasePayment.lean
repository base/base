import Mempool.Pool.Promise

/-!
# A pool-full refusal's minimum coinbase payment per gas is a lower bound

`pool_full_minCoinbasePaymentPerGas`: when the pool refuses a newcomer because its budget is full
and names a minimum coinbase payment per gas `m`
(`PoolRefusal::PoolFull { min_coinbase_payment_per_gas: Some(m) }`), every transaction for the same
replay slot, with the same accounts, budget, size and readiness, that ranks below `m` is refused
too.

The pool names no minimum coinbase payment per gas when the newcomer's max fee is below the base
fee. That rule is what makes the bound sound with no assumption on `m`
(`minCoinbasePaymentPerGas_nonneg`): with its max fee at the base fee, the newcomer ranks at least 0
unless an earlier transaction of its lane ranks lower, and then no bound is named either. Before the
rule, a bound below 0 was reported as `Some(0)`, and a newcomer of negative rank could pass the
transaction the scan stopped at.
-/

namespace Mempool

namespace Ctx

/-- `x'` is `x` for another newcomer that agrees on everything eviction reads but its rank. -/
structure Twin (x x' : Ctx) : Prop where
  c : x'.c = x.c
  es : x'.es = x.es
  w : x'.w = x.w
  replaced : x'.replaced = x.replaced
  lane : x'.t.lane = x.t.lane
  accounts : x'.t.accounts = x.t.accounts
  validity : x'.t.validity = x.t.validity
  poolSize : x'.t.poolSize = x.t.poolSize
  ready : x'.sN.ready = x.sN.ready

variable {x x' : Ctx}

theorem Twin.st (h : x.Twin x') (e : Entry) : x'.st e = x.st e := by
  simp [Ctx.st, h.es, h.w]

theorem Twin.freed (h : x.Twin x') : x'.freed = x.freed := by
  funext vs n; simp [Ctx.freed, h.replaced]

theorem Twin.evict (h : x.Twin x') : x'.evict = x.evict := by
  funext v vs; simp [Ctx.evict, h.es, h.freed]

theorem Twin.fits (h : x.Twin x') : x'.fits = x.fits := by
  funext vs; unfold Ctx.fits Ctx.held; rw [h.c, h.es, h.freed, h.validity, h.poolSize]

theorem Twin.pick (h : x.Twin x') : x'.pick = x.pick := by
  funext l; simp [Ctx.pick, Ctx.better, h.lane, h.st]

/-- At the accounts' caps, eviction reads only the newcomer's readiness. -/
theorem Twin.capEvict (h : x.Twin x') :
    ∀ (accts : List Addr) (vs : List Nat), x'.capEvict accts vs = x.capEvict accts vs
  | [], _ => rfl
  | a :: rest, vs => by
    simp only [Ctx.capEvict, h.es, h.freed, h.c, h.ready, h.pick, h.st, h.evict]
    split <;> try rfl
    · exact h.capEvict rest vs
    split <;> try rfl
    split <;> try rfl
    exact h.capEvict rest _

/-- A newcomer ranked below a minimum coinbase payment per gas named at a transaction of rank at
least 0, with the readiness the bound was named for, and newer than that transaction, does not stand
above it. -/
theorem Twin.minCoinbasePaymentPerGas_blocks (h : x.Twin x') {e : Entry} {m : Nat}
    (hfl : x.minCoinbasePaymentPerGas e = some m)
    (hpos : 0 ≤ (x.st e).rank) (hrank : x'.sN.rank < m)
    (harr : (x.st e).arrival < x'.sN.arrival) : ¬ (x.st e).lt x'.sN := by
  unfold Ctx.minCoinbasePaymentPerGas at hfl
  dsimp only at hfl
  split at hfl
  · rename_i hc
    simp only [Option.some.injEq] at hfl
    have hm : (m : Int) = (x.st e).rank + 1 := by
      rw [← hfl, Int.natAbs_of_nonneg (by omega)]
    simp only [Bool.and_eq_true, beq_iff_eq] at hc
    have hready := hc.1.1
    rw [← h.ready] at hready
    intro hlt
    unfold Standing.lt at hlt
    rw [hready] at hlt
    rcases hlt with ⟨h1, h2⟩ | ⟨-, h3⟩
    · rw [h1] at h2; contradiction
    · omega
  · simp at hfl

/-- A newcomer ranked below the minimum coinbase payment per gas where a scan stopped, and newer
than every pooled transaction, stops there too or sooner. -/
theorem Twin.scan (h : x.Twin x') {m : Nat}
    (hpos : ∀ e ∈ x.es, ¬ (x.st e).lt x.sN → x.minCoinbasePaymentPerGas e = some m →
      0 ≤ (x.st e).rank)
    (hrank : x'.sN.rank < m)
    (hnew : ∀ e ∈ x.es, (x.st e).arrival < x'.sN.arrival) :
    ∀ (l : List Entry) (b : Nat) (vs : List Nat), (∀ e ∈ l, e ∈ x.es) →
      x.scan l b vs = .error (some m) → ∃ o, x'.scan l b vs = .error o
  | [], _, _, _, _ => ⟨none, rfl⟩
  | e :: rest, b, vs, hl, hs => by
    have hrest : ∀ u ∈ rest, u ∈ x.es := fun u hu => hl u (List.mem_cons_of_mem _ hu)
    have he := hl e (by simp)
    unfold Ctx.scan at hs ⊢
    rw [h.st, h.freed, h.lane, h.es, h.evict, h.fits]
    by_cases hb : b = 0
    · exact ⟨none, by simp [hb]⟩
    simp only [hb, ↓reduceIte] at hs ⊢
    by_cases hlt' : ¬ (x.st e).lt x'.sN
    · exact ⟨x'.minCoinbasePaymentPerGas e, by simp [hlt']⟩
    rw [Classical.not_not] at hlt'
    by_cases hlt : ¬ (x.st e).lt x.sN
    · simp only [hlt, decide_false, Bool.not_false, ↓reduceIte, Except.error.injEq] at hs
      exact absurd hlt' (h.minCoinbasePaymentPerGas_blocks hs (hpos e he hlt hs) hrank (hnew e he))
    rw [Classical.not_not] at hlt
    simp only [hlt, hlt', decide_true, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hs ⊢
    split
    · rename_i hskip
      simp only [hskip, ↓reduceIte] at hs
      exact h.scan hpos hrank hnew _ _ _ hrest hs
    rename_i hskip
    simp only [hskip, Bool.false_eq_true, ↓reduceIte] at hs ⊢
    split
    · rename_i hmore
      simp only [hmore, ↓reduceIte] at hs
      exact h.scan hpos hrank hnew _ _ _ hrest hs
    rename_i hmore
    simp only [hmore, ↓reduceIte] at hs ⊢
    split
    · rename_i hfit; simp [hfit] at hs
    rename_i hfit
    simp only [hfit, Bool.false_eq_true, ↓reduceIte] at hs ⊢
    exact h.scan hpos hrank hnew _ _ _ hrest hs

theorem Twin.room (h : x.Twin x') {m : Nat}
    (hpos : ∀ e ∈ x.es, ¬ (x.st e).lt x.sN → x.minCoinbasePaymentPerGas e = some m →
      0 ≤ (x.st e).rank)
    (hrank : x'.sN.rank < m)
    (hnew : ∀ e ∈ x.es, (x.st e).arrival < x'.sN.arrival)
    (hr : x.room = .error (.poolFull (some m))) : ∃ r, x'.room = .error r := by
  unfold Ctx.room Ctx.makeRoom at hr ⊢
  simp only [h.accounts, h.capEvict, h.fits, h.es, h.validity, h.st, h.c]
  cases hcap : x.capEvict x.t.accounts [] with
  | error r => exact ⟨r, rfl⟩
  | ok vs =>
    simp only [hcap] at hr ⊢
    by_cases hfit : x.fits vs = true
    · simp [hfit] at hr
    simp only [hfit, Bool.false_eq_true, ↓reduceIte] at hr ⊢
    cases hs : x.scan ((x.es.filter (fun e => e.tx.validity == x.t.validity)).mergeSort
        (fun a b => !decide ((x.st b).lt (x.st a)))) x.c.maxScan vs with
    | ok => simp [hs] at hr
    | error o =>
      simp only [hs, Except.error.injEq, PoolRefusal.poolFull.injEq] at hr
      subst hr
      obtain ⟨o', ho⟩ := h.scan hpos hrank hnew _ _ _
        (fun e he => (List.mem_filter.mp (List.mem_mergeSort.mp he)).1) hs
      exact ⟨_, by rw [ho]⟩

end Ctx

theorem admit_poolFull {c : Config} {w : World} {p : Pool} {t : Tx} {s : Bool} {o : Option Nat}
    (h : (admit c w p t s).1 = .refused (.poolFull o)) :
    (admitCtx c w p t).room = .error (.poolFull o) := by
  unfold admit at h
  dsimp only at h
  repeat (first
    | focus (simp at h; done)
    | focus (simp only [Admission.refused.injEq] at h; subst h; assumption)
    | split at h
    | dsimp only at h)

theorem admit_held {c : Config} {w : World} {p : Pool} {t : Tx} {s : Bool}
    (h : (admit c w p t s).1 = .held) :
    (∃ e ∈ p.txs, e.hash = t.hash) ∨ ∃ vs, (admitCtx c w p t).room = .ok vs := by
  unfold admit at h
  dsimp only at h
  split at h
  · rename_i e he
    have := List.find?_some he
    simp only [beq_iff_eq] at this
    exact Or.inl ⟨e, List.mem_of_find?_eq_some he, this⟩
  repeat (first
    | focus (simp at h; done)
    | (exact Or.inr ⟨_, by assumption⟩)
    | split at h
    | dsimp only at h)

/-- The newcomer arrives after every pooled transaction. -/
theorem arrival_lt_newcomer {p : Pool} {w : World} {t : Tx}
    (hseq : ∀ e ∈ p.txs, e.seq < p.nextSeq) :
    ∀ e ∈ p.txs, arrival p.txs e < (newcomerStanding p w t).arrival := by
  intro e he
  have hle : arrival p.txs e ≤ p.nextSeq - 1 := by
    refine foldl_max_le _ _ _ _ (by have := hseq e he; omega) (fun u hu => ?_)
    have := hseq u (List.mem_filter.mp hu).1
    omega
  have hge : p.nextSeq ≤ (newcomerStanding p w t).arrival := le_foldl_max_init (fun u : Entry => u.seq) _ _
  have := hseq e he
  omega

/-- Every pooled transaction arrived before the next one. -/
def SeqInv (p : Pool) : Prop := ∀ e ∈ p.txs, e.seq < p.nextSeq

theorem admit_seq (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool) (h : SeqInv p) :
    SeqInv (admit c w p t stale).2.1 := by
  unfold admit
  dsimp only
  repeat (first
    | exact h
    | focus (intro e he
             simp only [List.mem_append, List.mem_filter, List.mem_singleton] at he
             rcases he with ⟨he, -⟩ | rfl
             · exact Nat.lt_succ_of_lt (h e he)
             · exact Nat.lt_succ_self _)
    | split
    | dsimp only)

theorem settle_seq (s : State) (h : SeqInv s.pool) : SeqInv s.settle.pool := by
  intro e he
  simp only [State.settle, List.mem_map] at he
  obtain ⟨u, hu, rfl⟩ := he
  exact h u hu

/-- Every pooled transaction arrived before the next one, after any inputs. -/
theorem run_seq (c : Config) (w : World) (inputs : List Input) :
    SeqInv (inputs.foldl (fun (s : State) i => (s.apply i).1) { config := c, world := w }).pool := by
  suffices ∀ s : State, SeqInv s.pool → SeqInv (inputs.foldl (fun s i => (s.apply i).1) s).pool
    from this _ (by simp [SeqInv])
  induction inputs with
  | nil => exact fun _ h => h
  | cons i rest ih =>
    refine fun s h => ih _ ?_
    have sub : ∀ txs : List Entry, txs.Sublist s.pool.txs →
        SeqInv { s.pool with txs } := fun txs hs e he => h e (hs.subset he)
    cases i with
    | admit t stale => exact settle_seq _ (admit_seq _ _ _ _ _ h)
    | step w ext inc on => exact settle_seq _ (sub _ (step_sublist _ _ _ _ _ _))
    | env e => exact settle_seq _ (sub _ (envStage_sublist _ _ _))
    | falseWake hash =>
      refine settle_seq _ (fun e he => ?_)
      simp only [State.withTxs, List.mem_map] at he
      obtain ⟨u, hu, rfl⟩ := he
      split <;> exact h u hu
    | reject hash => exact settle_seq _ (sub _ (removeWhere_sublist _ _))
    | resync w => intro e he; simp [State.apply] at he

theorem foldl_min_attained {α : Type} (f : α → Nat) (x : Nat) (L : List α) :
    L.foldl (fun m u => min m (f u)) x = x ∨ ∃ u ∈ L, L.foldl (fun m u => min m (f u)) x = f u := by
  induction L generalizing x with
  | nil => exact Or.inl rfl
  | cons v L ih =>
    rcases ih (min x (f v)) with h | ⟨u, hu, h⟩
    · rw [List.foldl_cons, h]
      rcases Nat.le_total x (f v) with hle | hle
      · exact Or.inl (Nat.min_eq_left hle)
      · exact Or.inr ⟨v, by simp, Nat.min_eq_right hle⟩
    · exact Or.inr ⟨u, List.mem_cons_of_mem _ hu, h⟩

/-- No pooled transaction but the replaced one holds the newcomer's replay slot. -/
theorem Ctx.Wf.not_sameReplaySlot {x : Ctx} (hw : x.Wf) {v : Entry} (hv : v ∈ x.rest) :
    sameReplaySlot v.tx x.t = false := by
  simp only [Ctx.rest, List.mem_filter, Bool.not_eq_eq_eq_not, Bool.not_true,
    beq_eq_false_iff_ne] at hv
  cases hs : sameReplaySlot v.tx x.t
  · rfl
  exfalso
  cases hf : x.es.find? (fun e => sameReplaySlot e.tx x.t) with
  | none => exact absurd hs (by simpa using List.find?_eq_none.mp hf v hv.1)
  | some r =>
    have hr := List.mem_of_find?_eq_some hf
    have hrs := List.find?_some hf
    by_cases hrv : r = v
    · subst hrv
      exact hv.2 (by simp [hw.replaced, hf])
    · rw [sameReplaySlot_iff] at hs hrs
      have h1 : sameReplaySlot r.tx v.tx = true := sameReplaySlot_iff.mpr
        ⟨hrs.1.trans hs.1.symm, hrs.2.trans hs.2.symm⟩
      have h2 : sameReplaySlot v.tx r.tx = true := sameReplaySlot_iff.mpr
        ⟨hs.1.trans hrs.1.symm, hs.2.trans hrs.2.symm⟩
      rcases pairwise_ne hw.replaySlots hr hv.1 hrv with h | h
      · rw [h1] at h; contradiction
      · rw [h2] at h; contradiction

/-- A minimum coinbase payment per gas is only named at a transaction of rank at least 0, so it is
one above that rank. The newcomer, its max fee at the base fee, ranks at least 0 unless an earlier
transaction of its lane ranks no higher than it, and the bound exceeds the newcomer's rank and not
that one's. -/
theorem Ctx.Wf.minCoinbasePaymentPerGas_nonneg {x : Ctx} (hw : x.Wf) {n : Entry} (hn : n.tx = x.t)
    (hsN : x.sN = standing (x.rest ++ [n]) x.w n) (hbase : x.w.env.baseFeePerGas ≤ rankLimit)
    {m : Nat} : ∀ e ∈ x.es, ¬ (x.st e).lt x.sN → x.minCoinbasePaymentPerGas e = some m →
      0 ≤ (x.st e).rank := by
  intro e _ hnlt hfl
  unfold Ctx.minCoinbasePaymentPerGas at hfl
  dsimp only at hfl
  split at hfl
  case isFalse => simp at hfl
  rename_i hc
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq, List.all_eq_true] at hc
  obtain ⟨⟨hready, hfee⟩, hall⟩ := hc
  -- The transaction the scan stopped at ranks at least as the newcomer.
  have hge : x.sN.rank ≤ (x.st e).rank :=
    Int.not_lt.mp fun hlt => hnlt (Or.inr ⟨hready, Or.inl hlt⟩)
  have hnl : n.lane = x.t.lane := by simp [Entry.lane, hn]
  have hnn : n.nonce = x.t.nonce := by simp [Entry.nonce, hn]
  -- The newcomer's own squeezed rank offset is at least the base fee.
  have hcap : (x.w.env.baseFeePerGas : Int) ≤ ownSqueezedRankOffset n := by
    simp only [ownSqueezedRankOffset, hn]
    have : x.w.env.baseFeePerGas ≤ min x.t.maxFeePerGas rankLimit := Nat.le_min.mpr ⟨hfee, hbase⟩
    omega
  -- So the newcomer ranks at least 0, or at least as an earlier transaction of its lane.
  have key : 0 ≤ x.sN.rank ∨ ∃ v ∈ x.es.filter (fun u => u.lane == x.t.lane &&
      decide (u.nonce < x.t.nonce)), (x.st v).rank ≤ x.sN.rank := by
    rw [hsN]
    simp only [standing, rank, flatRank, squeezedRankOffset]
    rcases foldl_min_attained ownSqueezedRankOffset (ownSqueezedRankOffset n)
        (lanePrefix (x.rest ++ [n]) n) with hc | ⟨v, hv, hc⟩
    · left; rw [hc]; omega
    simp only [lanePrefix, List.mem_filter, List.mem_append, List.mem_singleton,
      Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hv
    rcases hv.1 with hr | hvn'
    case inr => subst hvn'; left; rw [hc]; omega
    -- An earlier transaction: not the replaced one, so below the newcomer's nonce.
    have hl : v.lane = x.t.lane := hv.2.1.trans hnl
    have hvn : v.nonce < x.t.nonce := by
      have hns := hw.not_sameReplaySlot hr
      rcases Nat.lt_or_eq_of_le (hnn ▸ hv.2.2) with hlt | heq
      · exact hlt
      · have := (sameReplaySlot_iff (a := v.tx) (b := x.t)).mpr ⟨hl, heq⟩
        rw [this] at hns
        contradiction
    have hmem : v ∈ x.es.filter (fun u => u.lane == x.t.lane && decide (u.nonce < x.t.nonce)) := by
      simp only [Ctx.rest, List.mem_filter] at hr
      simp [hr.1, hl, hvn]
    have hle := foldl_min_le_init ownSqueezedRankOffset (ownSqueezedRankOffset v) (lanePrefix x.es v)
    have hvr : (x.st v).rank ≤ (ownSqueezedRankOffset v : Int) - x.w.env.baseFeePerGas := by
      simp only [Ctx.st, standing, rank, squeezedRankOffset]
      omega
    rw [hc]
    by_cases hTC : (((lanePrefix (x.rest ++ [n]) n).foldl (fun m u => min m (ownFlatRank u))
        (ownFlatRank n) : Nat) : Int) ≤ (ownSqueezedRankOffset v : Int) - x.w.env.baseFeePerGas
    · left; omega
    · exact Or.inr ⟨v, hmem, by omega⟩
  rcases key with hk | ⟨v, hv, hk⟩
  · omega
  · have := hall v hv
    omega

/-- **A pool-full refusal's minimum coinbase payment per gas is a lower bound.** When a newcomer is
refused for a full budget with a minimum coinbase payment per gas `m`, a transaction for the same
replay slot, with the same accounts, budget, size and readiness, that ranks below `m`, is refused
too. The base fee is bounded as Rust's `u64` is. -/
theorem pool_full_minCoinbasePaymentPerGas {c : Config} {w : World} {p : Pool} {t t' : Tx} {m : Nat}
    (hinv : TxInv c (p.txs.map Entry.tx)) (hseq : SeqInv p)
    (hbase : w.env.baseFeePerGas ≤ rankLimit)
    (hfull : (admit c w p t false).1 = .refused (.poolFull (some m)))
    (hfresh : ∀ e ∈ p.txs, e.hash ≠ t'.hash)
    (hreplaySlot : t'.replaySlot = t.replaySlot) (hsender : t'.sender = t.sender)
    (hpayer : t'.payer = t.payer) (hval : t'.validity = t.validity)
    (hsize : t'.poolSize = t.poolSize)
    (hready : (newcomerStanding p w t').ready = (newcomerStanding p w t).ready)
    (hrank : (newcomerStanding p w t').rank < m) :
    (admit c w p t' false).1 ≠ .held := by
  have hlane : t'.lane = t.lane := by simp [Tx.lane, hreplaySlot, hsender]
  have hsame : ∀ u : Tx, sameReplaySlot u t' = sameReplaySlot u t := by
    intro u; simp [sameReplaySlot, hlane, Tx.nonce, hreplaySlot]
  have htwin : (admitCtx c w p t).Twin (admitCtx c w p t') :=
    { c := rfl, es := rfl, w := rfl
      replaced := by simp [admitCtx, hsame]
      lane := hlane
      accounts := by simp [admitCtx, Tx.accounts, hsender, hpayer]
      validity := hval, poolSize := hsize, ready := hready }
  obtain ⟨r, hr⟩ := htwin.room (Ctx.Wf.minCoinbasePaymentPerGas_nonneg (x := admitCtx c w p t)
    (n := ⟨t, p.nextSeq, false⟩) (admitCtx_wf hinv) rfl admitCtx_sN hbase)
    hrank (arrival_lt_newcomer hseq) (admit_poolFull hfull)
  intro hheld
  rcases admit_held hheld with ⟨e, he, hh⟩ | ⟨vs, hvs⟩
  · exact hfresh e he hh
  · rw [hr] at hvs; cases hvs

end Mempool
