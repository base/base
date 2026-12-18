import Mempool.Selection
import Mempool.Actor.Proofs

/-!
# What the builder's pick from the mempool guarantees

On the model of `Mempool/Selection.lean`, over any sequence of pops, skips and writes:

- S1 `pop_best`: when the view is sorted best first (`readyList_sorted`), a pop returns a
  candidate that stands no lower than any candidate left, Ready or woken.
- S1b `pop_conserves`: the candidates outside the skipped lanes before a pop are, up to order,
  what it returns and those outside the skipped lanes after it, and it returns none exactly when
  every candidate left is in a skipped lane.
- S2 `skip_closed`: once a lane is skipped, no later pop returns it.
- S3 `wake_sound`: a write queues only records filed under its key, set by the view's sequence,
  in the wake index at the view's parent, whose condition fails before the write and holds after
  it, outside the skipped lanes.
- S4 `wake_once`: no record is queued twice, however often the block moves its key back and
  forth.
- S5 `wake_complete_run`: a record whose condition fails at the parent and holds on the value
  the block's writes leave in its key, in a lane never skipped, is queued, when the read table is
  at the view's parent. With `wake_complete`, which shows that a wakeable transaction is filed
  under a condition its key must move to satisfy, this gives: a wakeable transaction whose
  conditions all hold once the block's writes are done is woken once, unless its lane is
  skipped. Being woken is not being included: it is popped once nothing better is left, and the
  build checks its conditions then, so a later write may still falsify them.
- S6 `lane_order_run`: with the view's lane order and one wakeable per lane among the records set
  by the view's sequence, nothing left in the selection, or woken later, in the lane of a popped
  candidate has a lower nonce. `ofView_laneOrder` derives that order for an actor's view against
  any later wake index, and `view_lane_order_run` states S6 for a build's view of a reachable
  actor, given distinct hashes in the wake index copied.
- S7 `unwritten_unchanged`: a key the block did not write holds its parent value. So
  `explains_complete`: a funds or nonce failure an earlier write caused is explained, never
  rejected for good, and `conditions_hold_exact`: reading only the written keys gives the truth
  of the conditions on the block's whole state.
-/

namespace Mempool

namespace Selection

open List

/-! ## The best woken record -/

theorem best_none {bf : Nat} {l : List Record} (h : best bf l = none) : l = [] := by
  cases l with
  | nil => rfl
  | cons r rest =>
    simp only [best] at h
    split at h <;> (try split at h) <;> simp at h

theorem Standing.lt_asymm {a b : Standing} (h : a.lt b) : ¬ b.lt a := by
  rcases Standing.not_lt_total a b with h' | h'
  · exact h'
  · exact absurd h h'

/-- The best record is one of them, the others are the rest, and none of them stands strictly
above it. -/
theorem best_spec {bf : Nat} :
    ∀ {l : List Record} {m : Record} {others : List Record}, best bf l = some (m, others) →
      (m :: others).Perm l ∧ ∀ x ∈ others, ¬ (m.standing bf).lt (x.standing bf)
  | [], _, _, h => by simp [best] at h
  | r :: rest, m, others, h => by
    simp only [best] at h
    split at h
    · rename_i hnone
      simp only [Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl⟩ := h
      rw [best_none hnone]
      simp
    · rename_i m' others' hsome
      obtain ⟨hperm, hle⟩ := best_spec hsome
      split at h
      · rename_i hlt
        simp only [Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl⟩ := h
        refine ⟨(List.Perm.swap _ _ _).trans (hperm.cons r), ?_⟩
        intro x hx
        rcases List.mem_cons.mp hx with rfl | hx
        · exact Standing.lt_asymm (of_decide_eq_true hlt)
        · exact hle x hx
      · rename_i hlt
        simp only [Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl⟩ := h
        refine ⟨List.Perm.refl _, ?_⟩
        intro x hx
        have hx' : x ∈ m' :: others' := hperm.mem_iff.mpr hx
        have hrm : ¬ (r.standing bf).lt (m'.standing bf) := by simpa using hlt
        rcases List.mem_cons.mp hx' with rfl | hx'
        · exact hrm
        · exact Standing.not_lt_trans (hle x hx') hrm

/-! ## Invariants of every reachable selection -/

/-- What every selection reached from `start` satisfies, given a wake index with unique hashes.
- `table`: what is left of a key's copy is records of the index filed under it, set by the
  view's sequence.
- `queued`: a queued record is of the index, set by the view's sequence, and gone from its
  key's copy.
- `woken`: the woken records not popped yet were queued, once each. -/
structure Inv (s : Sel) : Prop where
  index : (s.index.map (·.hash)).Nodup
  table : ∀ k rs, s.table k = some rs →
    rs.Sublist s.index ∧ ∀ r ∈ rs, r.waitsOn.key = k ∧ r.setSeq ≤ s.seq
  queued : ∀ q ∈ s.queued, q ∈ s.index ∧ q.setSeq ≤ s.seq ∧
    ∃ rs, s.table q.waitsOn.key = some rs ∧ q.hash ∉ rs.map (·.hash)
  queuedNodup : (s.queued.map (·.hash)).Nodup
  wokenQueued : ∀ r ∈ s.woken, r ∈ s.queued
  wokenNodup : (s.woken.map (·.hash)).Nodup

theorem inv_start {bf seq : Nat} {l1 : List Nat} {ready : List Cand} {index : List Record}
    (h : (index.map (·.hash)).Nodup) : Inv (start bf seq l1 ready index) :=
  ⟨h, by simp [start], by simp [start], by simp [start], by simp [start], by simp [start]⟩

theorem eq_of_hash {l : List Record} (h : (l.map (·.hash)).Nodup) {a b : Record} (ha : a ∈ l)
    (hb : b ∈ l) (hh : a.hash = b.hash) : a = b := by
  induction l with
  | nil => simp at ha
  | cons x rest ih =>
    rw [List.map_cons, List.nodup_cons] at h
    rcases List.mem_cons.mp ha with hax | ha' <;> rcases List.mem_cons.mp hb with hbx | hb'
    · rw [hax, hbx]
    · rw [hax] at hh
      exact absurd (List.mem_map.mpr ⟨b, hb', hh.symm⟩) h.1
    · rw [hbx] at hh
      exact absurd (List.mem_map.mpr ⟨a, ha', hh⟩) h.1
    · exact ih h.2 ha' hb'

theorem copy_spec {s : Sel} (hs : Inv s) (k : Key) :
    (s.copy k).Sublist s.index ∧ ∀ r ∈ s.copy k, r.waitsOn.key = k ∧ r.setSeq ≤ s.seq := by
  unfold Sel.copy
  split
  · rename_i rs h
    exact hs.table k rs h
  · refine ⟨List.filter_sublist, fun r hr => ?_⟩
    simp only [List.mem_filter, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hr
    exact hr.2

/-- Nothing left to wake under a key was queued. -/
theorem copy_fresh {s : Sel} (hs : Inv s) {k : Key} {r : Record} (hr : r ∈ s.copy k) :
    r.hash ∉ s.queued.map (·.hash) := by
  intro hq
  obtain ⟨q, hq, hqr⟩ := List.mem_map.mp hq
  obtain ⟨hsub, hkey⟩ := copy_spec hs k
  obtain ⟨hqi, -, rs, hrs, hnot⟩ := hs.queued q hq
  have : q = r := eq_of_hash hs.index hqi (hsub.subset hr) hqr
  subst this
  rw [(hkey q hr).1] at hrs
  unfold Sel.copy at hr
  rw [hrs] at hr
  exact hnot (List.mem_map.mpr ⟨q, hr, rfl⟩)

theorem nodup_map_sublist {l l' : List Record} (h : (l.map (·.hash)).Nodup) (hs : l'.Sublist l) :
    (l'.map (·.hash)).Nodup := h.sublist (hs.map _)

theorem wake_inv {s : Sel} (hs : Inv s) (k : Key) (old new : Nat) : Inv (s.wake k old new) := by
  unfold Sel.wake
  split
  · exact hs
  dsimp only
  obtain ⟨hsub, hkey⟩ := copy_spec hs k
  have hqsub : ((s.copy k).filter (Sel.hit old new)).filter
      (fun r => !s.skipped.contains r.lane) |>.Sublist (s.copy k) :=
    List.filter_sublist.trans List.filter_sublist
  have hqmem : ∀ r ∈ ((s.copy k).filter (Sel.hit old new)).filter
      (fun r => !s.skipped.contains r.lane), r ∈ s.copy k ∧ Sel.hit old new r = true := by
    intro r hr
    simp only [List.mem_filter] at hr
    exact ⟨hr.1.1, hr.1.2⟩
  generalize ((s.copy k).filter (Sel.hit old new)).filter
      (fun r => !s.skipped.contains r.lane) = queue at hqsub hqmem
  have hqnodup : (queue.map (·.hash)).Nodup :=
    nodup_map_sublist hs.index (hqsub.trans hsub)
  have hdisj : ∀ r ∈ queue, r.hash ∉ s.queued.map (·.hash) :=
    fun r hr => copy_fresh hs (hqmem r hr).1
  -- Nothing left in the copy shares a hash with what the write queued.
  have hleft : ∀ q ∈ queue, q.hash ∉ ((s.copy k).filter (fun r => !Sel.hit old new r)).map
      (·.hash) := by
    intro q hq hm
    obtain ⟨r, hr, hrq⟩ := List.mem_map.mp hm
    simp only [List.mem_filter, Bool.not_eq_true'] at hr
    have : r = q := eq_of_hash hs.index (hsub.subset hr.1) (hsub.subset (hqmem q hq).1) hrq
    subst this
    rw [(hqmem r hq).2] at hr
    exact absurd hr.2 (by simp)
  refine ⟨hs.index, ?_, ?_, ?_, ?_, ?_⟩
  · intro k' rs h
    simp only at h
    split at h
    · rename_i hk
      subst hk
      simp only [Option.some.injEq] at h
      subst h
      refine ⟨List.filter_sublist.trans hsub, fun r hr => hkey r (List.mem_filter.mp hr).1⟩
    · exact hs.table k' rs h
  · intro q hq
    simp only
    rcases List.mem_append.mp hq with hq | hq
    · obtain ⟨hqi, hqs, rs, hrs, hnot⟩ := hs.queued q hq
      refine ⟨hqi, hqs, ?_⟩
      split
      · rename_i hk
        refine ⟨_, rfl, fun hm => ?_⟩
        obtain ⟨r, hr, hrq⟩ := List.mem_map.mp hm
        exact copy_fresh hs (List.mem_filter.mp hr).1 (List.mem_map.mpr ⟨q, hq, hrq.symm⟩)
      · exact ⟨rs, hrs, hnot⟩
    · have hc := (hqmem q hq).1
      refine ⟨hsub.subset hc, (hkey q hc).2, ?_⟩
      rw [ite_eq_left_of_eq_true _ _ (eq_true (hkey q hc).1)]
      exact ⟨_, rfl, hleft q hq⟩
  · simp only [List.map_append, List.nodup_append]
    refine ⟨hs.queuedNodup, hqnodup, ?_⟩
    intro a ha b hb hab
    obtain ⟨r, hr, rfl⟩ := List.mem_map.mp hb
    exact hdisj r hr (hab ▸ ha)
  · intro r hr
    rcases List.mem_append.mp hr with hr | hr
    · exact List.mem_append_left _ (hs.wokenQueued r hr)
    · exact List.mem_append_right _ hr
  · simp only [List.map_append, List.nodup_append]
    refine ⟨hs.wokenNodup, hqnodup, ?_⟩
    intro a ha b hb hab
    obtain ⟨r, hr, rfl⟩ := List.mem_map.mp hb
    obtain ⟨w, hw, rfl⟩ := List.mem_map.mp ha
    exact hdisj r hr (List.mem_map.mpr ⟨w, hs.wokenQueued w hw, hab⟩)

theorem skip_inv {s : Sel} (hs : Inv s) (l : LaneKey) : Inv (s.skip l) :=
  ⟨hs.index, hs.table, hs.queued, hs.queuedNodup, hs.wokenQueued, hs.wokenNodup⟩

theorem inv_woken {s : Sel} (hs : Inv s) {others : List Record}
    (hsub : ∀ r ∈ others, r ∈ s.woken) (hnd : (others.map (·.hash)).Nodup) :
    Inv { s with woken := others } :=
  ⟨hs.index, hs.table, hs.queued, hs.queuedNodup, fun r hr => hs.wokenQueued r (hsub r hr), hnd⟩

theorem inv_ready {s : Sel} (hs : Inv s) (ready : List Cand) : Inv { s with ready } :=
  ⟨hs.index, hs.table, hs.queued, hs.queuedNodup, hs.wokenQueued, hs.wokenNodup⟩

theorem popAux_succ (fuel : Nat) (s : Sel) : s.popAux (fuel + 1) =
    match s.next with
    | none => (s, none)
    | some (s', c) => if s.skipped.contains c.lane then s'.popAux fuel else (s', some c) := rfl

/-- The next candidate is the best woken record, ahead of the next Ready one, or the next Ready
one, ahead of every woken record. -/
theorem next_cases {s s' : Sel} {c : Popped} (h : s.next = some (s', c)) :
    (∃ r others, best s.baseFeePerGas s.woken = some (r, others) ∧
      (∀ y ∈ s.ready.head?, y.standing.lt (r.standing s.baseFeePerGas)) ∧
      s' = { s with woken := others } ∧
      c = ⟨r.hash, r.lane, r.nonce, r.standing s.baseFeePerGas, true⟩) ∨
    (∃ y rest, s.ready = y :: rest ∧
      (∀ r others, best s.baseFeePerGas s.woken = some (r, others) →
        ¬ y.standing.lt (r.standing s.baseFeePerGas)) ∧
      s' = { s with ready := rest } ∧ c = ⟨y.hash, y.lane, y.nonce, y.standing, false⟩) := by
  unfold Sel.next at h
  split at h
  · rename_i hw
    cases hb : best s.baseFeePerGas s.woken with
    | none => simp [hb] at h
    | some p =>
      obtain ⟨r, others⟩ := p
      simp only [hb, Option.map_some, Option.some.injEq, Prod.mk.injEq] at h
      refine Or.inl ⟨r, others, rfl, ?_, h.1.symm, h.2.symm⟩
      intro y hy
      unfold Sel.wokenFirst at hw
      rw [hb, hy] at hw
      simpa using hw
  · rename_i hw
    split at h
    · simp at h
    · rename_i y rest hr
      simp only [Option.some.injEq, Prod.mk.injEq] at h
      refine Or.inr ⟨y, rest, hr, ?_, h.1.symm, h.2.symm⟩
      intro r others hb
      unfold Sel.wokenFirst at hw
      rw [hb, hr] at hw
      simpa using hw

/-- What taking a candidate keeps: the parts of the state it does not touch, a suffix of the
Ready list, and some of the woken records, without the one taken. -/
theorem next_fields {s s' : Sel} {c : Popped} (h : s.next = some (s', c)) :
    s'.baseFeePerGas = s.baseFeePerGas ∧ s'.seq = s.seq ∧ s'.index = s.index ∧ s'.l1Slots = s.l1Slots ∧
      s'.table = s.table ∧ s'.skipped = s.skipped ∧ s'.queued = s.queued ∧
      s'.ready <:+ s.ready ∧ (∀ r ∈ s'.woken, r ∈ s.woken) := by
  rcases next_cases h with ⟨r, others, hb, -, rfl, -⟩ | ⟨y, rest, hr, -, rfl, -⟩
  · obtain ⟨hperm, -⟩ := best_spec hb
    exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.suffix_refl _,
      fun x hx => hperm.subset (List.mem_cons_of_mem _ hx)⟩
  · exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, by rw [hr]; exact List.suffix_cons _ _,
      fun x hx => hx⟩

theorem next_inv {s s' : Sel} {c : Popped} (hs : Inv s) (h : s.next = some (s', c)) : Inv s' := by
  rcases next_cases h with ⟨r, others, hb, -, rfl, -⟩ | ⟨y, rest, -, -, rfl, -⟩
  · obtain ⟨hperm, -⟩ := best_spec hb
    exact inv_woken hs (fun x hx => hperm.subset (List.mem_cons_of_mem _ hx))
      (List.nodup_cons.mp ((hperm.map _).nodup_iff.mpr hs.wokenNodup)).2
  · exact inv_ready hs rest

theorem popAux_fields : ∀ (fuel : Nat) (s : Sel),
    let s' := (s.popAux fuel).1
    s'.baseFeePerGas = s.baseFeePerGas ∧ s'.seq = s.seq ∧ s'.index = s.index ∧ s'.l1Slots = s.l1Slots ∧
      s'.table = s.table ∧ s'.skipped = s.skipped ∧ s'.queued = s.queued ∧
      s'.ready <:+ s.ready ∧ (∀ r ∈ s'.woken, r ∈ s.woken)
  | 0, s => ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.suffix_refl _, fun _ h => h⟩
  | fuel + 1, s => by
    rw [popAux_succ]
    cases hn : s.next with
    | none => exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.suffix_refl _, fun _ h => h⟩
    | some q =>
      obtain ⟨s', c⟩ := q
      obtain ⟨f1, f2, f3, f4, f5, f6, f7, f8, f9⟩ := next_fields hn
      dsimp only
      split
      · obtain ⟨g1, g2, g3, g4, g5, g6, g7, g8, g9⟩ := popAux_fields fuel s'
        exact ⟨g1.trans f1, g2.trans f2, g3.trans f3, g4.trans f4, g5.trans f5, g6.trans f6,
          g7.trans f7, g8.trans f8, fun x hx => f9 x (g9 x hx)⟩
      · exact ⟨f1, f2, f3, f4, f5, f6, f7, f8, f9⟩

theorem popAux_inv : ∀ (fuel : Nat) {s : Sel}, Inv s → Inv (s.popAux fuel).1
  | 0, _, hs => hs
  | fuel + 1, s, hs => by
    rw [popAux_succ]
    cases hn : s.next with
    | none => exact hs
    | some q =>
      obtain ⟨s', c⟩ := q
      dsimp only
      split
      · exact popAux_inv fuel (next_inv hs hn)
      · exact next_inv hs hn

/-- What a pop keeps: the invariant, the parts of the state it does not touch, a suffix of the
Ready list, and some of the woken records. -/
theorem popAux_spec (fuel : Nat) {s : Sel} (hs : Inv s) :
    let s' := (s.popAux fuel).1
    Inv s' ∧ s'.baseFeePerGas = s.baseFeePerGas ∧ s'.seq = s.seq ∧ s'.index = s.index ∧
      s'.l1Slots = s.l1Slots ∧ s'.table = s.table ∧ s'.skipped = s.skipped ∧
      s'.queued = s.queued ∧ s'.ready <:+ s.ready ∧ (∀ r ∈ s'.woken, r ∈ s.woken) :=
  ⟨popAux_inv fuel hs, popAux_fields fuel s⟩

theorem step_inv {s : Sel} (hs : Inv s) (op : Op) : Inv (s.step op).1 := by
  cases op with
  | pop => exact (popAux_spec _ hs).1
  | skip l => exact skip_inv hs l
  | wake k old new => exact wake_inv hs k old new

theorem run_inv : ∀ (ops : List Op) {s : Sel}, Inv s → Inv (run s ops).1
  | [], _, hs => hs
  | op :: ops, s, hs => by
    simp only [run]
    exact run_inv ops (step_inv hs op)

/-! ## S1. A pop returns the best candidate left -/

/-- The Ready list is best first. -/
def Sorted (s : Sel) : Prop := s.ready.Pairwise (fun a b => ¬ a.standing.lt b.standing)

theorem sorted_tail {s : Sel} {y : Cand} {rest : List Cand} (hsort : Sorted s)
    (hr : s.ready = y :: rest) : Sorted { s with ready := rest } := by
  have := hsort
  unfold Sorted at this ⊢
  rw [hr] at this
  exact (List.pairwise_cons.mp this).2

/-- The candidate taken stands no lower than any candidate left. -/
theorem next_best {s s' : Sel} {c : Popped} (hsort : Sorted s) (h : s.next = some (s', c)) :
    (∀ x ∈ s'.ready, ¬ c.standing.lt x.standing) ∧
    (∀ r ∈ s'.woken, ¬ c.standing.lt (r.standing s.baseFeePerGas)) ∧ Sorted s' := by
  rcases next_cases h with ⟨r, others, hb, hfirst, rfl, rfl⟩ | ⟨y, rest, hr, hfirst, rfl, rfl⟩
  · obtain ⟨-, hle⟩ := best_spec hb
    refine ⟨?_, hle, hsort⟩
    intro x hx hcx
    -- The woken record stands above the next Ready candidate, which stands no lower than the
    -- rest.
    cases hr : s.ready with
    | nil => simp only [hr] at hx; simp at hx
    | cons y rest =>
      simp only [hr] at hx
      have hy := hfirst y (by simp [hr])
      rcases List.mem_cons.mp hx with hxy | hx
      · subst hxy
        exact Standing.lt_asymm hy hcx
      · have hyx : ¬ y.standing.lt x.standing := by
          have := hsort
          unfold Sorted at this
          rw [hr] at this
          exact (List.pairwise_cons.mp this).1 x hx
        exact hyx (Standing.lt_of_not_lt_of_lt (Standing.lt_asymm hy) hcx)
  · refine ⟨?_, ?_, sorted_tail hsort hr⟩
    · have := hsort
      unfold Sorted at this
      rw [hr] at this
      exact (List.pairwise_cons.mp this).1
    · -- No woken record stands above the next Ready candidate.
      intro x hx
      cases hb : best s.baseFeePerGas s.woken with
      | none => rw [best_none hb] at hx; simp at hx
      | some p =>
        obtain ⟨m, others⟩ := p
        obtain ⟨hperm, hle⟩ := best_spec hb
        have hym := hfirst m others hb
        rcases List.mem_cons.mp (hperm.mem_iff.mpr hx) with hxm | hx'
        · subst hxm
          exact hym
        · exact Standing.not_lt_trans (hle x hx') hym

/-- What a pop returns stands no lower than any candidate left, and is outside the skipped
lanes. -/
theorem popAux_best : ∀ (fuel : Nat) {s : Sel} {c : Popped}, Sorted s →
    (s.popAux fuel).2 = some c →
    c.lane ∉ s.skipped ∧
    (∀ x ∈ (s.popAux fuel).1.ready, ¬ c.standing.lt x.standing) ∧
    (∀ r ∈ (s.popAux fuel).1.woken, ¬ c.standing.lt (r.standing s.baseFeePerGas))
  | 0, _, _, _, h => by simp [Sel.popAux] at h
  | fuel + 1, s, c, hsort, h => by
    rw [popAux_succ] at h ⊢
    cases hn : s.next with
    | none => simp [hn] at h
    | some q =>
      obtain ⟨s', c'⟩ := q
      simp only [hn] at h ⊢
      obtain ⟨f1, -, -, -, -, f6, -⟩ := next_fields hn
      obtain ⟨b1, b2, b3⟩ := next_best hsort hn
      split at h
      · rename_i hsk
        obtain ⟨h1, h2, h3⟩ := popAux_best fuel b3 h
        rw [ite_eq_left_of_eq_true _ _ (eq_true hsk)]
        exact ⟨f6 ▸ h1, h2, f1 ▸ h3⟩
      · rename_i hsk
        simp only [Option.some.injEq] at h
        subst h
        rw [ite_eq_right_of_eq_false _ _ (eq_false hsk)]
        exact ⟨by simpa using hsk, b1, b2⟩

/-- **S1. A pop returns the best candidate left.** When the Ready list is best first, as a view
is (`readyList_sorted`), a pop returns a candidate outside the skipped lanes that stands no
lower than any candidate left, Ready or woken. -/
theorem pop_best {s : Sel} {c : Popped} (hsort : Sorted s) (h : s.pop.2 = some c) :
    c.lane ∉ s.skipped ∧ (∀ x ∈ s.pop.1.ready, ¬ c.standing.lt x.standing) ∧
      (∀ r ∈ s.pop.1.woken, ¬ c.standing.lt (r.standing s.baseFeePerGas)) :=
  popAux_best _ hsort h

theorem step_sorted {s : Sel} (hs : Inv s) (hsort : Sorted s) (op : Op) : Sorted (s.step op).1 := by
  cases op with
  | pop => exact hsort.sublist (popAux_spec _ hs).2.2.2.2.2.2.2.2.1.sublist
  | skip l => exact hsort
  | wake k old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split
    · exact hsort
    · exact hsort

theorem run_sorted : ∀ (ops : List Op) {s : Sel}, Inv s → Sorted s → Sorted (run s ops).1
  | [], _, _, h => h
  | op :: ops, s, hs, h => by
    simp only [run]
    exact run_sorted ops (step_inv hs op) (step_sorted hs h op)

/-- A view is sorted best first, so a selection of it is. -/
theorem ofView_sorted (A : Actor) (v : View) (bf : Nat) (l1 : List Nat)
    (h : v.txs.Pairwise (fun a b => ¬ a.2.lt b.2)) : Sorted (ofView A v bf l1) := by
  unfold Sorted ofView start
  exact List.pairwise_map.mpr h

/-! ## S2. A skipped lane stays out -/

theorem step_skipped {s : Sel} (op : Op) : ∀ l ∈ s.skipped, l ∈ (s.step op).1.skipped := by
  intro l hl
  cases op with
  | pop =>
    show l ∈ (s.popAux (s.ready.length + s.woken.length)).1.skipped
    rw [(popAux_fields _ s).2.2.2.2.2.1]
    exact hl
  | skip l' => exact List.mem_cons_of_mem _ hl
  | wake k old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split <;> exact hl

theorem popAux_lane : ∀ (fuel : Nat) {s : Sel} {c : Popped}, (s.popAux fuel).2 = some c →
    c.lane ∉ s.skipped
  | 0, _, _, h => by simp [Sel.popAux] at h
  | fuel + 1, s, c, h => by
    rw [popAux_succ] at h
    cases hn : s.next with
    | none => simp [hn] at h
    | some q =>
      obtain ⟨s', c'⟩ := q
      simp only [hn] at h
      split at h
      · exact (next_fields hn).2.2.2.2.2.1 ▸ popAux_lane fuel h
      · rename_i hsk
        simp only [Option.some.injEq] at h
        subst h
        simpa using hsk

theorem step_pop_lane {s : Sel} {op : Op} {c : Popped} (h : (s.step op).2 = some c) :
    c.lane ∉ s.skipped := by
  cases op with
  | pop => exact popAux_lane _ h
  | skip _ => simp [Sel.step] at h
  | wake _ _ _ => simp [Sel.step] at h

theorem run_skip_closed : ∀ (ops : List Op) {s : Sel} {l : LaneKey}, Inv s → l ∈ s.skipped →
    ∀ c ∈ (run s ops).2, c.lane ≠ l
  | [], _, _, _, _ => by simp [run]
  | op :: ops, s, l, hs, hl => by
    simp only [run]
    intro c hc
    rcases List.mem_append.mp hc with hc | hc
    · have := step_pop_lane (Option.mem_toList.mp hc)
      exact fun heq => this (heq ▸ hl)
    · exact run_skip_closed ops (step_inv hs op) (step_skipped op l hl) c hc

/-- **S2. A skipped lane stays out.** After `skip l`, whatever operations follow, no pop returns
a candidate of lane `l`. -/
theorem skip_closed {s : Sel} (hs : Inv s) (l : LaneKey) (ops : List Op) :
    ∀ c ∈ (run (s.skip l) ops).2, c.lane ≠ l :=
  run_skip_closed ops (skip_inv hs l) (List.mem_cons_self ..)

/-! ## S1b. A pop loses no candidate outside the skipped lanes -/

/-- Every candidate left in the selection, as `pop` would return it: the Ready ones, then the
woken ones at their standing. -/
def Sel.cands (s : Sel) : List Popped :=
  s.ready.map (fun c => ⟨c.hash, c.lane, c.nonce, c.standing, false⟩) ++
    s.woken.map (fun r => ⟨r.hash, r.lane, r.nonce, r.standing s.baseFeePerGas, true⟩)

/-- Taking a candidate removes exactly it. -/
theorem next_perm {s s' : Sel} {c : Popped} (h : s.next = some (s', c)) :
    s.cands.Perm (c :: s'.cands) := by
  rcases next_cases h with ⟨r, others, hb, -, rfl, rfl⟩ | ⟨y, rest, hr, -, rfl, rfl⟩
  · obtain ⟨hperm, -⟩ := best_spec hb
    exact ((hperm.symm.map _).append_left _).trans List.perm_middle
  · simp only [Sel.cands, hr, List.map_cons, List.cons_append]
    exact List.Perm.refl _

/-- Nothing is taken only when nothing is left. -/
theorem next_none {s : Sel} (h : s.next = none) : s.cands = [] := by
  unfold Sel.next at h
  split at h
  · rename_i hw
    have hb : best s.baseFeePerGas s.woken = none := Option.map_eq_none_iff.mp h
    unfold Sel.wokenFirst at hw
    rw [hb] at hw
    cases s.ready.head? <;> simp at hw
  · rename_i hw
    split at h
    · rename_i hr
      cases hb : best s.baseFeePerGas s.woken with
      | none => simp [Sel.cands, hr, best_none hb]
      | some p =>
        unfold Sel.wokenFirst at hw
        rw [hb, hr] at hw
        simp at hw
    · simp at h

theorem popAux_conserve (sk : List LaneKey) : ∀ (fuel : Nat) (s : Sel), s.skipped = sk →
    s.cands.length ≤ fuel →
    (s.cands.filter (fun c => !sk.contains c.lane)).Perm
      ((s.popAux fuel).2.toList ++ (s.popAux fuel).1.cands.filter (fun c => !sk.contains c.lane)) ∧
    ((s.popAux fuel).2 = none → (s.popAux fuel).1.cands = [])
  | 0, s, _, hl => by
    have h0 : s.cands = [] := List.eq_nil_of_length_eq_zero (Nat.le_zero.mp hl)
    simp [Sel.popAux, h0]
  | fuel + 1, s, hsk, hl => by
    rw [popAux_succ]
    cases hn : s.next with
    | none => simp [next_none hn]
    | some q =>
      obtain ⟨s', c⟩ := q
      have hp := next_perm hn
      have hsk' : s'.skipped = sk := (next_fields hn).2.2.2.2.2.1.trans hsk
      have hlen : s'.cands.length ≤ fuel := by
        have := hp.length_eq
        simp only [List.length_cons] at this
        omega
      dsimp only
      by_cases hc : s.skipped.contains c.lane = true
      · rw [ite_eq_left_of_eq_true _ _ (eq_true hc)]
        obtain ⟨ih1, ih2⟩ := popAux_conserve sk fuel s' hsk' hlen
        refine ⟨(hp.filter _).trans ?_, ih2⟩
        rw [List.filter_cons_of_neg (by simpa [← hsk] using hc)]
        exact ih1
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hc)]
        refine ⟨(hp.filter _).trans ?_, fun h => absurd h (by simp)⟩
        rw [List.filter_cons_of_pos (by simpa [← hsk] using hc)]
        exact List.Perm.refl _

/-- **S1b. A pop loses no candidate outside the skipped lanes.** The candidates outside the
skipped lanes before a pop are, up to order, what it returns and those outside the skipped lanes
left after it: a pop takes one candidate, or none, and drops only candidates of skipped lanes. It
returns none exactly when every candidate is in a skipped lane. With `pop_best`, a pop returns the
best candidate outside the skipped lanes. -/
theorem pop_conserves (s : Sel) :
    (s.cands.filter (fun c => !s.skipped.contains c.lane)).Perm
      (s.pop.2.toList ++ s.pop.1.cands.filter (fun c => !s.skipped.contains c.lane)) ∧
    (s.pop.2 = none ↔ ∀ c ∈ s.cands, c.lane ∈ s.skipped) := by
  have hlen : s.cands.length ≤ s.ready.length + s.woken.length := by simp [Sel.cands]
  obtain ⟨hperm, hnone⟩ := popAux_conserve s.skipped _ s rfl hlen
  refine ⟨hperm, fun h => ?_, fun h => ?_⟩
  · have hp : (s.cands.filter (fun c => !s.skipped.contains c.lane)).Perm [] := by
      have := hnone h
      simp only [Sel.pop] at h this ⊢
      rw [h, this] at hperm
      simpa using hperm
    intro c hc
    have := List.perm_nil.mp hp
    have hf := List.filter_eq_nil_iff.mp this c hc
    simpa using hf
  · have hf : s.cands.filter (fun c => !s.skipped.contains c.lane) = [] :=
      List.filter_eq_nil_iff.mpr fun c hc => by simpa using h c hc
    rw [hf] at hperm
    have := List.nil_perm.mp hperm
    cases hpop : s.pop.2 with
    | none => rfl
    | some c =>
      simp only [Sel.pop] at hpop
      simp [hpop] at this

/-! ## S3. A write queues only what it makes true -/

/-- **S3. A write queues only what it makes true.** A record a write to `k` from `old` to `new`
queues is in the wake index at the view's parent, filed under `k`, set by the view's sequence,
outside the skipped lanes, and its condition fails at `old` and holds at `new`. -/
theorem wake_sound {s : Sel} (hs : Inv s) (k : Key) (old new : Nat) :
    ∀ r ∈ (s.wake k old new).woken, r ∈ s.woken ∨
      (r ∈ s.index ∧ r.waitsOn.key = k ∧ r.setSeq ≤ s.seq ∧ r.lane ∉ s.skipped ∧
        r.waitsOn.holds old = false ∧ r.waitsOn.holds new = true) := by
  intro r hr
  unfold Sel.wake at hr
  split at hr
  · exact Or.inl hr
  simp only [List.mem_append] at hr
  rcases hr with hr | hr
  · exact Or.inl hr
  · right
    simp only [List.mem_filter, Sel.hit, Bool.and_eq_true, Bool.not_eq_true'] at hr
    obtain ⟨⟨hc, hold, hnew⟩, hsk⟩ := hr
    obtain ⟨hsub, hkey⟩ := copy_spec hs k
    exact ⟨hsub.subset hc, (hkey r hc).1, (hkey r hc).2, by simpa using hsk, hold, hnew⟩

/-! ## S4. No record is queued twice -/

/-- **S4. No record is queued twice.** From the start of a block, whatever operations follow,
every record the selection ever queued is queued once, and the woken records not popped yet are
among them. A key moved from A to B, back to A and to B again wakes a record once. -/
theorem wake_once {bf seq : Nat} {l1 : List Nat} {ready : List Cand} {index : List Record}
    (h : (index.map (·.hash)).Nodup) (ops : List Op) :
    let s := (run (start bf seq l1 ready index) ops).1
    (s.queued.map (·.hash)).Nodup ∧ ∀ r ∈ s.woken, r ∈ s.queued := by
  have hs := run_inv ops (inv_start (bf := bf) (seq := seq) (l1 := l1) (ready := ready) h)
  exact ⟨hs.queuedNodup, hs.wokenQueued⟩

/-! ## S5. A write chain that makes a condition true wakes its record -/

theorem step_index (s : Sel) (op : Op) : (s.step op).1.index = s.index ∧
    (s.step op).1.seq = s.seq ∧ (s.step op).1.baseFeePerGas = s.baseFeePerGas ∧
    (s.step op).1.l1Slots = s.l1Slots := by
  cases op with
  | pop =>
    obtain ⟨f1, f2, f3, f4, -⟩ := popAux_fields _ s
    exact ⟨f3, f2, f1, f4⟩
  | skip l => exact ⟨rfl, rfl, rfl, rfl⟩
  | wake k old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split <;> exact ⟨rfl, rfl, rfl, rfl⟩

theorem step_queued_mono (s : Sel) (op : Op) : ∀ q ∈ s.queued, q ∈ (s.step op).1.queued := by
  intro q hq
  cases op with
  | pop =>
    show q ∈ (s.popAux (s.ready.length + s.woken.length)).1.queued
    rw [(popAux_fields _ s).2.2.2.2.2.2.1]
    exact hq
  | skip l => exact hq
  | wake k old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split
    · exact hq
    · exact List.mem_append_left _ hq

theorem step_table (s : Sel) (op : Op) (k : Key) (hk : ∀ old new, op ≠ .wake k old new) :
    (s.step op).1.table k = s.table k := by
  cases op with
  | pop => exact congrFun (popAux_fields _ s).2.2.2.2.1 k
  | skip l => rfl
  | wake k' old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split
    · rfl
    · simp only
      have hne : k ≠ k' := by
        rintro rfl
        exact hk old new rfl
      rw [ite_eq_right_of_eq_false _ _ (eq_false hne)]

/-- The record `r` is queued, or it is still to be woken under its key and its condition fails
on the key's value `v`. -/
def Pending (s : Sel) (r : Record) (v : Nat) : Prop :=
  r ∈ s.queued ∨ ((s.table r.waitsOn.key = none ∨ ∃ rs, s.table r.waitsOn.key = some rs ∧ r ∈ rs) ∧
    r.waitsOn.holds v = false)

theorem run_pending : ∀ (ops : List Op) {s : Sel} {r : Record} {v : Nat}, Inv s →
    r ∈ s.index → r.setSeq ≤ s.seq → r.lane ∉ s.skipped → (∀ op ∈ ops, op ≠ .skip r.lane) →
    Consistent r.waitsOn.key v ops → Pending s r v →
    Pending (run s ops).1 r (final r.waitsOn.key v ops)
  | [], _, _, _, _, _, _, _, _, _, hp => hp
  | op :: ops, s, r, v, hs, hri, hrs, hsk, hops, hcons, hp => by
    simp only [run]
    have hstep := step_index s op
    have hs' := step_inv hs op
    have hnext : ∀ v', Consistent r.waitsOn.key v' ops → Pending (s.step op).1 r v' →
        Pending (run (s.step op).1 ops).1 r (final r.waitsOn.key v' ops) := by
      intro v' hc hp'
      refine run_pending ops hs' (hstep.1 ▸ hri) (hstep.2.1 ▸ hrs) ?_
        (fun o ho => hops o (List.mem_cons_of_mem _ ho)) hc hp'
      cases op with
      | skip l =>
        have : l ≠ r.lane := fun h => hops (.skip l) (List.mem_cons_self ..) (h ▸ rfl)
        simp only [Sel.step, Sel.skip, List.mem_cons, not_or]
        exact ⟨fun h => this h.symm, hsk⟩
      | pop =>
        show r.lane ∉ (s.popAux (s.ready.length + s.woken.length)).1.skipped
        rw [(popAux_fields _ s).2.2.2.2.2.1]
        exact hsk
      | wake k old new =>
        simp only [Sel.step]
        unfold Sel.wake
        split <;> exact hsk
    cases op with
    | pop =>
      refine hnext v hcons ?_
      rcases hp with hq | ⟨ht, hh⟩
      · exact Or.inl (step_queued_mono s .pop r hq)
      · exact Or.inr ⟨by rw [step_table s .pop _ (fun _ _ h => nomatch h)]; exact ht, hh⟩
    | skip l =>
      refine hnext v hcons ?_
      exact hp
    | wake k old new =>
      simp only [Consistent] at hcons
      obtain ⟨hold, hcons⟩ := hcons
      refine hnext _ hcons ?_
      by_cases hk : k = r.waitsOn.key
      · subst hk
        rw [ite_eq_left_of_eq_true _ _ (eq_true rfl)]
        have hov := hold rfl
        simp only [Sel.step]
        unfold Sel.wake
        split
        · rename_i heq
          rw [← heq, hov]
          exact hp
        dsimp only
        rcases hp with hq | ⟨ht, hh⟩
        · exact Or.inl (List.mem_append_left _ hq)
        -- `r` is in the copy: queued if the write makes its condition true, left in it if not.
        have hc : r ∈ s.copy r.waitsOn.key := by
          unfold Sel.copy
          rcases ht with ht | ⟨rs, ht, hr⟩
          · rw [ht]
            simp [hri, hrs]
          · rw [ht]; exact hr
        cases hn : r.waitsOn.holds new
        · refine Or.inr ⟨Or.inr ⟨(s.copy r.waitsOn.key).filter (fun x => !Sel.hit old new x),
            by simp, ?_⟩, hn⟩
          simp [List.mem_filter, hc, Sel.hit, hn]
        · refine Or.inl (List.mem_append_right _ ?_)
          simp [List.mem_filter, Sel.hit, hov, hh, hn, hc, hsk]
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hk)]
        rcases hp with hq | ⟨ht, hh⟩
        · exact Or.inl (step_queued_mono s _ r hq)
        · refine Or.inr ⟨?_, hh⟩
          rw [step_table s _ _ (fun o n h => by cases h; exact hk rfl)]
          exact ht

/-- **S5. A write chain that makes a condition true wakes its record.** Take the selection of a
view whose parent is the read table's head, so it wakes from the actor's records. Take a record
of the actor, filed under `k` and set by the view's sequence, whose condition fails on the
parent's value `v` of `k`, in a lane no operation skips. If the block's writes to `k` form a
chain from `v` (each write's old value is what the last one left) and the condition holds on the
value they leave, the selection queued the record. With `wake_complete`, which files a wakeable
transaction under a condition whose key the block must move to make its conditions hold, this
means a wakeable transaction whose conditions all hold at the end of the block is woken, once
(`wake_once`), unless its lane is skipped. It is then popped once nothing better is left, and the
build checks its conditions at that point. -/
theorem wake_complete_run (A : Actor) (v : View) (bf : Nat) (l1 : List Nat)
    (hidx : (A.wake.map (·.hash)).Nodup) (htable : A.tableHead = v.parent)
    {r : Record} (hr : r ∈ A.wake) (hseq : r.setSeq ≤ v.seq) {parentValue : Nat}
    (hfail : r.waitsOn.holds parentValue = false) (ops : List Op)
    (hskip : ∀ op ∈ ops, op ≠ .skip r.lane) (hcons : Consistent r.waitsOn.key parentValue ops)
    (hholds : r.waitsOn.holds (final r.waitsOn.key parentValue ops) = true) :
    r ∈ (run (ofView A v bf l1) ops).1.queued := by
  have hs : Inv (ofView A v bf l1) := by
    unfold ofView
    rw [ite_eq_left_of_eq_true _ _ (eq_true htable)]
    exact inv_start hidx
  have hri : r ∈ (ofView A v bf l1).index := by simp [ofView, start, htable, hr]
  have hp := run_pending ops hs hri hseq (by simp [ofView, start]) hskip hcons
    (Or.inr ⟨Or.inl rfl, hfail⟩)
  rcases hp with hq | ⟨-, hh⟩
  · exact hq
  · rw [hholds] at hh
    exact absurd hh (by simp)

/-! ## S6. Each lane comes out in nonce order -/

/-- The order a view and the actor's wake index give each lane: the view lists a lane in nonce
order, every Ready transaction of a lane with a wake record is before it and stands above it, and
the index holds one record per lane. The last two are only asked of the records a wake can return,
those set by the view's sequence: the index the selection copies may also hold records set after
the view, such as a later replacement of a Ready transaction of the view, for which neither holds
and which no wake returns. `ofView_laneOrder` derives it for an actor's view. -/
structure LaneOrder (s : Sel) : Prop where
  ready : s.ready.Pairwise (fun x y => x.lane = y.lane → x.nonce < y.nonce)
  before : ∀ x ∈ s.ready, ∀ r ∈ s.index, r.setSeq ≤ s.seq → x.lane = r.lane →
    x.nonce < r.nonce ∧ (r.standing s.baseFeePerGas).lt x.standing
  oneLane : ∀ a ∈ s.index, ∀ b ∈ s.index, a.setSeq ≤ s.seq → b.setSeq ≤ s.seq →
    a.lane = b.lane → a.hash = b.hash

theorem laneOrder_sub {s s' : Sel} (h : LaneOrder s) (hr : s'.ready <:+ s.ready)
    (hi : s'.index = s.index) (hb : s'.baseFeePerGas = s.baseFeePerGas) (hq : s'.seq = s.seq) :
    LaneOrder s' :=
  ⟨h.ready.sublist hr.sublist,
   fun x hx r hrr hrs hl => hb ▸ h.before x (hr.subset hx) r (hi ▸ hrr) (hq ▸ hrs) hl,
   fun a ha b hb' has hbs hl => h.oneLane a (hi ▸ ha) b (hi ▸ hb') (hq ▸ has) (hq ▸ hbs) hl⟩

theorem step_laneOrder {s : Sel} (hs : Inv s) (h : LaneOrder s) (op : Op) :
    LaneOrder (s.step op).1 := by
  cases op with
  | pop =>
    obtain ⟨-, hb, hq, hi, -, -, -, -, hr, -⟩ := popAux_spec _ hs
    exact laneOrder_sub h hr hi hb hq
  | skip l => exact ⟨h.ready, h.before, h.oneLane⟩
  | wake k old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split
    · exact h
    · exact ⟨h.ready, h.before, h.oneLane⟩

theorem run_laneOrder : ∀ (ops : List Op) {s : Sel}, Inv s → LaneOrder s →
    LaneOrder (run s ops).1
  | [], _, _, h => h
  | op :: ops, s, hs, h => by
    simp only [run]
    exact run_laneOrder ops (step_inv hs op) (step_laneOrder hs h op)

theorem lane_eq {s : Sel} (hs : Inv s) (h : LaneOrder s) {a b : Record} (ha : a ∈ s.index)
    (hb : b ∈ s.index) (has : a.setSeq ≤ s.seq) (hbs : b.setSeq ≤ s.seq) (hl : a.lane = b.lane) :
    a = b :=
  eq_of_hash hs.index ha hb (h.oneLane a ha b hb has hbs hl)

theorem queued_index {s : Sel} (hs : Inv s) {r : Record} (hr : r ∈ s.woken) : r ∈ s.index :=
  (hs.queued r (hs.wokenQueued r hr)).1

theorem queued_seq {s : Sel} (hs : Inv s) {r : Record} (hr : r ∈ s.woken) : r.setSeq ≤ s.seq :=
  (hs.queued r (hs.wokenQueued r hr)).2.1

/-- The candidate taken has a lower nonce than anything of its lane left in the selection or
still to be woken. -/
theorem next_lane_order {s s' : Sel} {c : Popped} (hs : Inv s) (hsort : Sorted s)
    (hlo : LaneOrder s) (h : s.next = some (s', c)) :
    (∀ x ∈ s'.ready, x.lane = c.lane → c.nonce < x.nonce) ∧
    (∀ r ∈ s'.woken, r.lane = c.lane → c.nonce < r.nonce) ∧
    (∀ r ∈ s.index, r.setSeq ≤ s.seq → r.lane = c.lane → r ∉ s'.queued → c.nonce < r.nonce) := by
  have hbest := next_best hsort h
  rcases next_cases h with ⟨r0, others, hb, -, rfl, rfl⟩ | ⟨y, rest, hr, -, rfl, rfl⟩
  · obtain ⟨hperm, -⟩ := best_spec hb
    have hr0w : r0 ∈ s.woken := hperm.subset (List.mem_cons_self ..)
    have hr0 : r0 ∈ s.index := queued_index hs hr0w
    have hr0s : r0.setSeq ≤ s.seq := queued_seq hs hr0w
    refine ⟨?_, ?_, ?_⟩
    · -- A Ready transaction of the woken record's lane stands above it, so none is left.
      intro x hx hl
      exact absurd ((hlo.before x hx r0 hr0 hr0s hl).2) (hbest.1 x hx)
    · -- The only record of its lane is the one popped, queued once.
      intro r hr hl
      have hrw : r ∈ s.woken := hperm.subset (List.mem_cons_of_mem _ hr)
      have := lane_eq hs hlo (queued_index hs hrw) hr0 (queued_seq hs hrw) hr0s hl
      subst this
      have := (List.nodup_cons.mp ((hperm.map _).nodup_iff.mpr hs.wokenNodup)).1
      exact absurd (List.mem_map.mpr ⟨r, hr, rfl⟩) this
    · intro r hr hrs hl hq
      have := lane_eq hs hlo hr hr0 hrs hr0s hl
      subst this
      exact absurd (hs.wokenQueued r hr0w) hq
  · have hy : y ∈ s.ready := by rw [hr]; exact List.mem_cons_self ..
    refine ⟨?_, ?_, ?_⟩
    · have := hlo.ready
      rw [hr] at this
      exact fun x hx hl => (List.pairwise_cons.mp this).1 x hx hl.symm
    · exact fun r hr' hl =>
        (hlo.before y hy r (queued_index hs hr') (queued_seq hs hr') hl.symm).1
    · exact fun r hr' hrs hl _ => (hlo.before y hy r hr' hrs hl.symm).1

theorem next_laneOrder {s s' : Sel} {c : Popped} (hlo : LaneOrder s)
    (h : s.next = some (s', c)) : LaneOrder s' := by
  obtain ⟨f1, f2, f3, -, -, -, -, f8, -⟩ := next_fields h
  exact laneOrder_sub hlo f8 f3 f1 f2

/-- What a pop returns has a lower nonce than anything of its lane left in the selection or
still to be woken. -/
theorem popAux_lane_order : ∀ (fuel : Nat) {s : Sel} {c : Popped}, Inv s → Sorted s →
    LaneOrder s → (s.popAux fuel).2 = some c →
    (∀ x ∈ (s.popAux fuel).1.ready, x.lane = c.lane → c.nonce < x.nonce) ∧
    (∀ r ∈ (s.popAux fuel).1.woken, r.lane = c.lane → c.nonce < r.nonce) ∧
    (∀ r ∈ s.index, r.setSeq ≤ s.seq → r.lane = c.lane → r ∉ (s.popAux fuel).1.queued →
      c.nonce < r.nonce)
  | 0, _, _, _, _, _, h => by simp [Sel.popAux] at h
  | fuel + 1, s, c, hs, hsort, hlo, h => by
    rw [popAux_succ] at h ⊢
    cases hn : s.next with
    | none => simp [hn] at h
    | some q =>
      obtain ⟨s', c'⟩ := q
      simp only [hn] at h ⊢
      obtain ⟨-, f2, f3, -, -, -, -, -, -⟩ := next_fields hn
      split at h
      · rename_i hsk
        rw [ite_eq_left_of_eq_true _ _ (eq_true hsk)]
        have := popAux_lane_order fuel (next_inv hs hn) (next_best hsort hn).2.2
          (next_laneOrder hlo hn) h
        exact ⟨this.1, this.2.1, fun r hr hrs => this.2.2 r (f3 ▸ hr) (f2 ▸ hrs)⟩
      · rename_i hsk
        simp only [Option.some.injEq] at h
        subst h
        rw [ite_eq_right_of_eq_false _ _ (eq_false hsk)]
        exact next_lane_order hs hsort hlo hn

/-- **S6. Each lane comes out in nonce order.** Take a selection whose view lists each lane in
nonce order, with every Ready transaction of a lane before and above the lane's wake record set by
the view's sequence, and one such record per lane, as an actor's view and wake index are
(`ofView_laneOrder`). After any operations, what a pop returns has a lower nonce than everything
of its lane left in the selection, Ready or woken, and than every record of its lane set by the
view's sequence and not queued yet. So each lane is popped in increasing nonce order, a woken
transaction after the Ready ones of its lane. `view_lane_order_run` states it for a build's view
of a reachable actor. -/
theorem lane_order_run {s₀ : Sel} (hs : Inv s₀) (hsort : Sorted s₀) (hlo : LaneOrder s₀)
    (ops : List Op) {c : Popped} :
    let s := (run s₀ ops).1
    s.pop.2 = some c →
    (∀ x ∈ s.pop.1.ready, x.lane = c.lane → c.nonce < x.nonce) ∧
    (∀ r ∈ s.pop.1.woken, r.lane = c.lane → c.nonce < r.nonce) ∧
    (∀ r ∈ s.index, r.setSeq ≤ s.seq → r.lane = c.lane → r ∉ s.pop.1.queued →
      c.nonce < r.nonce) :=
  popAux_lane_order _ (run_inv ops hs) (run_sorted ops hs hsort) (run_laneOrder ops hs hlo)

/-! ### The lane order of an actor's view -/

theorem wakeable_not_ready {es : List Entry} {w : World} {e : Entry} {c : Condition}
    (h : wakeable es w e = some c) : ready es w e = false := by
  unfold wakeable at h
  split at h
  · simp at h
  · rename_i hc
    simp only [Bool.or_eq_true, Bool.not_eq_true', not_or] at hc
    simpa using hc.1

theorem sameReplaySlot_symm {a b : Entry} (h : sameReplaySlot a.tx b.tx = false) :
    sameReplaySlot b.tx a.tx = false := by
  cases hb : sameReplaySlot b.tx a.tx
  · rfl
  · obtain ⟨h1, h2⟩ := sameReplaySlot_iff.mp hb
    rw [sameReplaySlot_iff.mpr ⟨h1.symm, h2.symm⟩] at h
    exact absurd h (by simp)

/-- **The lane order of an actor's view.** Take the actor `A` that answered a build with view `v`,
reachable (`Actor.Core`), and any later actor `B` (`Actor.Persist`), whose wake index the
selection copies, at the view's base fee. The selection has the view's lane order: the view lists
each lane in nonce order, every record of `B` set by the view's sequence is a record of `A` filed
for the first Parked transaction of its lane, after and below each Ready transaction of that lane,
and there is one per lane. A record of `B` set after the view need not be: a replacement of the
Ready transaction at the record's nonce, or of the record itself, can be set after the view. -/
theorem ofView_laneOrder {A B : Actor} {v : View} (l1 : List Nat) (hA : A.Core)
    (hseq : v.seq = A.seq) (henv : v.env = A.s.world.env) (htxs : v.txs = readyList A.s)
    (hp : A.Persist B) : LaneOrder (ofView B v v.env.baseFeePerGas l1) := by
  have hslots : A.s.pool.txs.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false) :=
    List.pairwise_map.mp hA.inv.2.1
  -- The view's Ready transactions: a sorted permutation of the pool's Ready ones.
  generalize hL : (A.s.pool.txs.filter (ready A.s.pool.txs A.s.world)).mergeSort
    (fun a b => !decide ((standing A.s.pool.txs A.s.world a).lt
      (standing A.s.pool.txs A.s.world b))) = L
  have hsorted := readyList_sorted A.s
  simp only [readyList, hL, List.pairwise_map] at hsorted
  have hmemL : ∀ u ∈ L, u ∈ A.s.pool.txs ∧ ready A.s.pool.txs A.s.world u = true := by
    intro u hu
    rw [← hL] at hu
    exact List.mem_filter.mp (List.mem_mergeSort.mp hu)
  have hslotsL : L.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false) := by
    rw [← hL]
    exact (hslots.filter _).perm (List.mergeSort_perm _ _).symm
      (fun h => sameReplaySlot_symm h)
  have hready : (ofView B v v.env.baseFeePerGas l1).ready =
      L.map (fun e => (⟨e.tx.hash, e.tx.lane, e.tx.nonce, standing A.s.pool.txs A.s.world e⟩ : Cand)) := by
    simp only [ofView, start, htxs, readyList, hL, List.map_map]
    rfl
  -- Every record a wake can return is a record of `A`, of a wakeable pooled transaction.
  have hrec : ∀ r ∈ (ofView B v v.env.baseFeePerGas l1).index,
      r.setSeq ≤ (ofView B v v.env.baseFeePerGas l1).seq →
      ∃ e ∈ A.s.pool.txs, Matches A.s e r := by
    intro r hr hrs
    simp only [ofView, start] at hr hrs
    split at hr
    · exact hA.records r (hp.2.1 r hr (hseq ▸ hrs))
    · simp at hr
  refine ⟨?_, ?_, ?_⟩
  · rw [hready, List.pairwise_map]
    refine (hsorted.and hslotsL).imp_of_mem fun {a b} ha hb hab hl => ?_
    obtain ⟨hst, hsl⟩ := hab
    rcases Nat.lt_trichotomy a.tx.nonce b.tx.nonce with h | h | h
    · exact h
    · exact absurd (sameReplaySlot_iff.mpr ⟨hl, h⟩) (by rw [hsl]; simp)
    · exact absurd (lane_order (w := A.s.world) (hmemL b hb).1 hl.symm h) hst
  · intro x hx r hr hrs hl
    rw [hready] at hx
    obtain ⟨u, hu, rfl⟩ := List.mem_map.mp hx
    obtain ⟨hu, hur⟩ := hmemL u hu
    obtain ⟨e, -, -, h2, h3, h4, h5⟩ := hrec r hr hrs
    have hle : u.lane = e.lane := hl.trans h2
    have hn : u.nonce < e.nonce := by
      apply Classical.byContradiction
      intro hn
      have := ready_prefix (w := A.s.world) (es := A.s.pool.txs) hle.symm (by omega) hur
      rw [wakeable_not_ready h4] at this
      exact absurd this (by simp)
    refine ⟨by rw [h3]; exact hn, ?_⟩
    have hw := woken_after_prefix (by rw [h4]; rfl) hu hle hn
    have : r.standing (ofView B v v.env.baseFeePerGas l1).baseFeePerGas =
        ({ standing A.s.pool.txs A.s.world e with ready := true } : Standing) := by
      simp only [ofView, start, Record.standing, h5, h3, henv, standing, rank]
    rw [this]
    exact hw
  · intro a ha b hb has hbs hl
    obtain ⟨ea, hea, a1, a2, a3, a4, -⟩ := hrec a ha has
    obtain ⟨eb, heb, b1, b2, b3, b4, -⟩ := hrec b hb hbs
    have hle : ea.lane = eb.lane := a2.symm.trans (hl.trans b2)
    have heq : ea = eb := by
      rcases Nat.lt_trichotomy ea.nonce eb.nonce with h | h | h
      · have := wakeable_prefix_ready b4 hea hle h
        rw [wakeable_not_ready a4] at this
        exact absurd this (by simp)
      · apply Classical.byContradiction
        intro hne
        have hs := sameReplaySlot_iff.mpr (show ea.tx.lane = eb.tx.lane ∧ ea.tx.nonce = eb.tx.nonce
          from ⟨hle, h⟩)
        rcases pairwise_ne hslots hea heb hne with h' | h'
        · rw [hs] at h'; exact absurd h' (by simp)
        · rw [sameReplaySlot_iff.mpr ⟨hle.symm, h.symm⟩] at h'; exact absurd h' (by simp)
      · have := wakeable_prefix_ready a4 heb hle.symm h
        rw [wakeable_not_ready b4] at this
        exact absurd this (by simp)
    rw [a1, b1, heq]

/-- **Each lane of a build's view comes out in nonce order.** Take a build's view `v` of a
reachable actor, the selection of it at the view's base fee, waking from the actor after any later
messages, and any operations. What a pop returns has a lower nonce than everything of its lane
left in the selection, Ready or woken, and than every record of its lane set by the view's
sequence and not queued yet. -/
theorem view_lane_order_run (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h)
    (cfg : Config) {start : Block} (hstart : bs start.hash = some start) (before : List Msg)
    {A : Actor} {ch : Chain} {p ts bf : Nat} {v : View}
    (hv : ((Actor.init cfg start).run bs before).step bs (.build ch p ts bf) = (A, .view (some v)))
    (after : List Msg) (l1 : List Nat)
    (ops : List Op) {c : Popped} :
    let s := (run (ofView (A.run bs after) v v.env.baseFeePerGas l1) ops).1
    s.pop.2 = some c →
    (∀ x ∈ s.pop.1.ready, x.lane = c.lane → c.nonce < x.nonce) ∧
    (∀ r ∈ s.pop.1.woken, r.lane = c.lane → c.nonce < r.nonce) ∧
    (∀ r ∈ s.index, r.setSeq ≤ s.seq → r.lane = c.lane → r ∉ s.pop.1.queued →
      c.nonce < r.nonce) := by
  have g0 := (Actor.run_good hbs before (Actor.init_good cfg hstart)).1
  have g1 := Actor.step_good hbs g0 (.build ch p ts bf)
  rw [hv] at g1
  obtain ⟨-, vseq, venv, vtxs, -⟩ := Actor.build_view hv
  obtain ⟨g2, pers⟩ := Actor.run_good hbs after g1.1
  have hs : Inv (ofView (A.run bs after) v v.env.baseFeePerGas l1) := by
    unfold ofView
    split
    · exact inv_start g2.unique
    · exact inv_start List.nodup_nil
  have hsort : Sorted (ofView (A.run bs after) v v.env.baseFeePerGas l1) :=
    ofView_sorted _ _ _ _ (vtxs ▸ readyList_sorted _)
  exact lane_order_run hs hsort (ofView_laneOrder l1 g1.1.toCore vseq venv vtxs pers) ops

/-! ## S7. A key the block did not write holds its parent value -/

theorem step_written (s : Sel) (op : Op) (k : Key) (h : s.table k ≠ none) :
    (s.step op).1.table k ≠ none := by
  cases op with
  | pop => rw [step_table s .pop k (fun _ _ h => nomatch h)]; exact h
  | skip l => exact h
  | wake k' old new =>
    simp only [Sel.step]
    unfold Sel.wake
    split
    · exact h
    · simp only
      split
      · simp
      · exact h

theorem run_written : ∀ (ops : List Op) {s : Sel} (k : Key), s.table k ≠ none →
    (run s ops).1.table k ≠ none
  | [], _, _, h => h
  | op :: ops, s, k, h => by
    simp only [run]
    exact run_written ops k (step_written s op k h)

/-- **S7. A key the block did not write holds its parent value.** If the writes to `k` form a
chain from its parent value `v` and the selection holds no copy for `k`, the block left `k` at
`v`: every write to it kept the value. -/
theorem unwritten_unchanged : ∀ (ops : List Op) {s : Sel} {k : Key} {v : Nat},
    s.table k = none → Consistent k v ops → (run s ops).1.table k = none → final k v ops = v
  | [], _, _, _, _, _, _ => rfl
  | op :: ops, s, k, v, h0, hcons, hend => by
    simp only [run] at hend
    cases op with
    | pop =>
      exact unwritten_unchanged ops (by rw [step_table s .pop k (fun _ _ h => nomatch h)]; exact h0)
        hcons hend
    | skip l => exact unwritten_unchanged ops (s := s.skip l) h0 hcons hend
    | wake k' old new =>
      simp only [Consistent] at hcons
      simp only [final]
      by_cases hk : k' = k
      · subst hk
        have hov := hcons.1 rfl
        subst hov
        by_cases hon : old = new
        · subst hon
          simp only [ite_true] at hcons ⊢
          refine unwritten_unchanged ops ?_ hcons.2 hend
          simp only [Sel.step, Sel.wake, ite_true]
          exact h0
        · exfalso
          refine run_written ops k' ?_ hend
          simp [Sel.step, Sel.wake, hon]
      · simp only [hk, ite_false] at hcons ⊢
        refine unwritten_unchanged ops ?_ hcons.2 hend
        rw [step_table s _ k (fun o n h => by cases h; exact hk rfl)]
        exact h0

/-- **A failure an earlier write caused is explained.** Take a block whose writes form a chain
from the parent's values on every key. A lack of funds whose sender's or payer's balance, or an
L1 fee parameter, the block changed, and a nonce too low whose sender's nonce it changed, are
explained, so the build skips the transaction for this block and never rejects it for good. -/
theorem explains_complete {bf seq : Nat} {l1 : List Nat} {ready : List Cand}
    {index : List Record} (parent : Key → Nat) (ops : List Op)
    (hcons : ∀ k, Consistent k (parent k) ops) (sender payer : Addr) :
    let s := (run (start bf seq l1 ready index) ops).1
    let changed (k : Key) := final k (parent k) ops ≠ parent k
    ((changed (.balance sender) ∨ changed (.balance payer) ∨ ∃ x ∈ l1, changed (.storage x)) →
      s.explains 0 sender payer = true) ∧
    (changed (.nonce sender) → s.explains 1 sender payer = true) := by
  intro s changed
  have hl1 : s.l1Slots = l1 := by
    have : ∀ (ops : List Op) (s : Sel), (run s ops).1.l1Slots = s.l1Slots := by
      intro ops
      induction ops with
      | nil => intro s; rfl
      | cons op ops ih => intro s; simp only [run]; rw [ih, (step_index s op).2.2.2]
    exact this ops _
  -- A changed key is written.
  have hw : ∀ k, changed k → s.written k = true := by
    intro k hc
    simp only [Sel.written, Option.isSome_iff_ne_none]
    intro hn
    exact hc (unwritten_unchanged ops rfl (hcons k) hn)
  refine ⟨fun h => ?_, fun h => ?_⟩
  · simp only [Sel.explains, Bool.or_eq_true, List.any_eq_true, hl1]
    rcases h with h | h | ⟨x, hx, h⟩
    · exact Or.inl (Or.inl (hw _ h))
    · exact Or.inl (Or.inr (hw _ h))
    · exact Or.inr ⟨x, hx, hw _ h⟩
  · simp only [Sel.explains]
    exact hw _ h

/-- **Reading only the written keys is exact.** Take a block whose writes form a chain from the
parent's values on every key, and conditions on state keys, each with its truth at the parent.
Reading the block's state only on the keys it wrote gives whether every condition holds on the
block's whole state. -/
theorem conditions_hold_exact {bf seq : Nat} {l1 : List Nat} {ready : List Cand}
    {index : List Record} (parent : Key → Nat) (ops : List Op)
    (hcons : ∀ k, Consistent k (parent k) ops) (conditions : List (Condition × Bool))
    (hconds : ∀ p ∈ conditions, p.1.key.isState = true ∧ p.2 = p.1.holds (parent p.1.key)) :
    (run (start bf seq l1 ready index) ops).1.conditionsHold conditions
        (fun k => final k (parent k) ops) =
      conditions.all (fun p => p.1.holds (final p.1.key (parent p.1.key) ops)) := by
  unfold Sel.conditionsHold
  induction conditions with
  | nil => rfl
  | cons p rest ih =>
    simp only [List.all_cons]
    rw [ih (fun q hq => hconds q (List.mem_cons_of_mem _ hq))]
    obtain ⟨hstate, hpar⟩ := hconds p (List.mem_cons_self ..)
    obtain ⟨c, b⟩ := p
    simp only at hstate hpar ⊢
    congr 1
    split
    · simp
    · rename_i hw
      simp only [Sel.written, Option.isSome_iff_ne_none, ne_eq, Decidable.not_not] at hw
      rw [hpar, unwritten_unchanged ops rfl (hcons _) hw]

end Selection

end Mempool
