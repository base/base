import Mempool.Actor
import Mempool.Pool.Conservation
import Mempool.Pool.Fresh
import Mempool.Pool.Gapped
import Mempool.Pool.Liveness
import Mempool.Pool.Ready

/-!
# What the actor guarantees

1. `sync_conservation`: moving the pool to a new head loses no transaction without a trace.
   Every transaction pooled, or included by a block of the ring and kept there, before the move
   is, after it, pooled, queued for a recheck, kept by a block of the ring, kept by a ring entry
   aged past the ring's depth or trimmed past `retainCap`, or removed for good by a block rewound
   or applied, only for a consumed replay slot or an expiry. When the walk is lost, every one of
   them is queued for a recheck.
2. `view_wake_consistency`: a build's wakes are consistent with its view. Take any build's view
   and any messages after it. Every record a wake of that build returns names a transaction
   whose lane prefix in the pool, as it is then, is in the view, up to replacements on the same
   replay slot, and every one of those view transactions stands strictly above the woken one.
   So a build that merges woken transactions into its view reaches each lane in nonce order.
3. `readyList_sorted`: a view lists its Ready transactions best first.
4. `ring_bounded`: the ring holds between one and `reorgDepth + 1` blocks.
5. `ring_retained_bounded`: the transactions the ring keeps for a reorg hold at most
   `retainCap` bytes, the pool's two budgets.
6. `report_stale_noop` and `rechecked_stale_preserves_inflight`: a report from a build on a
   parent the pool left changes nothing, and a batch checked at a head the pool left goes back
   to the check queue whole.
7. `submit_verdicts`: the actor returns one verdict for each submission, including batches
   that mix fast-path hits, check refusals and admissions.
8. `walk_path`, `walk_joins`, `sync_head`, `sync_reaches_target`, `ring_linked`, `chain_step_head`
   and `build_step_head`: `walk` returns a parent-child linked path from the fork in the ring to
   `target` whenever it joins, and always joins when such a path within `reorgDepth` is held by the
   chain; `sync` always reaches `target.hash` (and `target` itself on a good actor), preserves the
   parent-child continuity of the ring, and updates the pool's state and read table head whenever
   moving to a new head.
9. `wake_eligible`: in every reachable actor, a pooled transaction that is Parked, in order,
   behind a Ready lane prefix, and waits only on unmet predicates on state keys has a wake record
   under one of them. It reads the current pool and state alone, so no earlier build's report,
   at this head or another, keeps it out of the index.
-/

namespace Mempool

open List

/-! ## Removed transactions -/

theorem mem_removedTxs {es : List Entry} {r : Removed} {e : Entry} (he : e ∈ es)
    (hr : e.hash ∈ r.map Prod.fst) : ∃ why, (e.tx, why) ∈ removedTxs es r ∧ (e.hash, why) ∈ r := by
  obtain ⟨⟨h, why⟩, hmem, hh⟩ := List.mem_map.mp hr
  simp only at hh
  subst hh
  cases hf : r.find? (·.1 == e.hash) with
  | none => exact absurd (List.find?_eq_none.mp hf _ hmem) (by simp)
  | some x =>
    have hx := List.find?_some hf
    simp only [beq_iff_eq] at hx
    refine ⟨x.2, List.mem_filterMap.mpr ⟨e, he, by simp [hf]⟩, ?_⟩
    have := List.mem_of_find?_eq_some hf
    rw [← hx]
    exact this

theorem removedTxs_reason {es : List Entry} {r : Removed} {t : Tx} {why : Removal}
    (h : (t, why) ∈ removedTxs es r) : ∃ x, (x, why) ∈ r := by
  obtain ⟨e, _, he⟩ := List.mem_filterMap.mp h
  cases hf : r.find? (·.1 == e.hash) with
  | none => simp [hf] at he
  | some y =>
    simp only [hf, Option.map_some, Option.some.injEq, Prod.mk.injEq] at he
    exact ⟨y.1, he.2 ▸ List.mem_of_find?_eq_some hf⟩

theorem step_reasons (old new : World) (ext : Bool) (inc on : List Nat) (es : List Entry) :
    ∀ y ∈ (step old new ext inc on es).2,
      y.2 = .included ∨ y.2 = .replaySlotConsumed ∨ y.2 = .recheck ∨ y.2 = .expired := by
  intro y hy
  simp only [step, envStage, removeWhere, List.mem_append, List.mem_filterMap] at hy
  rcases hy with (⟨e, _, he⟩ | ⟨e, _, he⟩) | (⟨e, _, he⟩ | ⟨e, _, he⟩) <;>
    (obtain ⟨r, hr, rfl⟩ := Option.map_eq_some_iff.mp he
     revert hr
     split <;> intro hr <;> simp at hr <;> (try obtain ⟨-, hr⟩ := hr) <;> (try subst hr) <;>
       (try split) <;> simp)

/-- Whether a transaction is still in the actor's records: pooled, queued for a recheck, or
included by a block of the ring. -/
def Actor.Kept (A : Actor) (x : Nat) : Prop :=
  x ∈ A.s.pool.txs.map Entry.hash ∨ x ∈ A.rechecks.map Tx.hash ∨
    x ∈ (A.ring.flatMap Applied.included).map Tx.hash

namespace Actor

theorem feed_eq (A : Actor) (seq : Nat) (i : Input) :
    A.feed seq i = ({ A with s := (A.s.apply i).1, wake := refresh A.wake (A.s.apply i).1 seq },
      (A.s.apply i).2.1, removedTxs A.s.pool.txs (A.s.apply i).2.2) := rfl

theorem applyAll_one (A : Actor) (head : Nat) (i : Input) :
    A.applyAll head [i] =
      ({ A with s := (A.s.apply i).1, wake := refresh A.wake (A.s.apply i).1 (A.seq + 1),
                tableHead := head, seq := A.seq + 1 },
        [(A.s.apply i).2.1], removedTxs A.s.pool.txs (A.s.apply i).2.2) := by
  simp [applyAll, feedAll, feed_eq]

theorem react_eq (A : Actor) (gone : List (Tx × Removal)) :
    A.react gone = ({ A with rechecks := A.rechecks ++
        (gone.filter (fun (_, why) => why == .recheck || why == .resync)).map (·.1) },
      gone.filter (fun (_, why) => why == .included),
      gone.filter (fun (_, why) => !(why == .included || why == .recheck || why == .resync))) :=
  rfl

/-- One step input absorbed: the ring stays, the rechecks only grow, and each pooled
transaction stays, is queued for a recheck, is in what the step included, or is in what it
removed for good, for a consumed replay slot or an expiry. A rewind includes nothing. -/
theorem absorb_step (A : Actor) (head : Nat) (w : World) (ext : Bool) (inc on : List Nat) :
    let (A', _, undone, dropped) := A.absorb head [.step w ext inc on]
    A'.ring = A.ring ∧ (∃ more, A'.rechecks = A.rechecks ++ more) ∧
    (∀ x ∈ A.s.pool.txs.map Entry.hash, x ∈ A'.s.pool.txs.map Entry.hash ∨
      x ∈ A'.rechecks.map Tx.hash ∨ (∃ g ∈ undone, g.1.hash = x) ∨ ∃ g ∈ dropped, g.1.hash = x) ∧
    (ext = false → undone = []) ∧
    (∀ g ∈ dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired) ∧ A'.s.world = w := by
  simp only [absorb, applyAll_one, react_eq]
  refine ⟨trivial, ⟨_, rfl⟩, ?_, ?_, ?_, rfl⟩
  · intro x hx
    have hperm := step_perm A.s.world w ext inc on A.s.pool.txs
    have hmem : x ∈ (Mempool.step A.s.world w ext inc on A.s.pool.txs).1.map Entry.hash ++
        (Mempool.step A.s.world w ext inc on A.s.pool.txs).2.map Prod.fst := hperm.symm.mem_iff.mp hx
    rcases List.mem_append.mp hmem with h | h
    · left
      simp only [State.apply]
      exact h
    · right
      obtain ⟨e, he, rfl⟩ := List.mem_map.mp hx
      obtain ⟨why, hin, -⟩ := mem_removedTxs he h
      simp only [State.apply] at hin ⊢
      by_cases hr : why = .recheck ∨ why = .resync
      · left
        refine List.mem_map.mpr ⟨e.tx, List.mem_append_right _
          (List.mem_map.mpr ⟨(e.tx, why), List.mem_filter.mpr ⟨hin, ?_⟩, rfl⟩), rfl⟩
        rcases hr with rfl | rfl <;> rfl
      · right
        by_cases hi : why = .included
        · subst hi
          exact Or.inl ⟨(e.tx, .included), List.mem_filter.mpr ⟨hin, rfl⟩, rfl⟩
        · refine Or.inr ⟨(e.tx, why), List.mem_filter.mpr ⟨hin, ?_⟩, rfl⟩
          cases why <;> simp_all
  · intro hext
    subst hext
    refine List.filter_eq_nil_iff.mpr fun ⟨t, why⟩ hg => ?_
    obtain ⟨x, hx⟩ := removedTxs_reason hg
    simp only [State.apply] at hx
    have := rewind_no_included _ _ _ _ _ _ hx
    simpa using this
  · intro ⟨t, why⟩ hg
    obtain ⟨hin, hw⟩ := List.mem_filter.mp hg
    obtain ⟨x, hx⟩ := removedTxs_reason hin
    simp only [State.apply] at hx
    rcases step_reasons _ _ _ _ _ _ _ hx with h | h | h | h <;> simp_all

theorem mem_ring {ring : List Applied} {x : Nat} :
    x ∈ (ring.flatMap Applied.included).map Tx.hash ↔ ∃ a ∈ ring, x ∈ a.included.map Tx.hash := by
  simp only [List.mem_map, List.mem_flatMap]
  constructor
  · rintro ⟨t, ⟨a, ha, ht⟩, rfl⟩
    exact ⟨a, ha, t, ht, rfl⟩
  · rintro ⟨a, ha, t, ht, rfl⟩
    exact ⟨t, ⟨a, ha, ht⟩, rfl⟩

theorem mem_rechecks_append {l more : List Tx} {x : Nat} (h : x ∈ l.map Tx.hash) :
    x ∈ (l ++ more).map Tx.hash := by
  rw [List.map_append]
  exact List.mem_append_left _ h

/-- Rewinding the head block: what it included and the ring kept is queued for a recheck, and
what the rewind removes for good is for a consumed replay slot or an expiry. -/
theorem rewind_kept {A A' : Actor} {dropped : List (Tx × Removal)}
    (h : A.rewind = (A', dropped)) :
    (∀ x, A.Kept x → A'.Kept x ∨ x ∈ dropped.map (·.1.hash)) ∧
      (∀ g ∈ dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired) := by
  unfold rewind at h
  split at h
  · rename_i parent abandoned _ hlast
    obtain ⟨R, hR⟩ := List.getLast?_eq_some_iff.mp hlast
    have hdrop : A.ring.dropLast = R := by rw [hR, List.dropLast_concat]
    have hab := absorb_step { A with ring := A.ring.dropLast } parent.block.hash parent.block.world
      false [] []
    rcases hA : ({ A with ring := A.ring.dropLast } : Actor).absorb parent.block.hash
      [.step parent.block.world false [] []] with ⟨A2, as, und, dr⟩
    dsimp only at h
    rw [hA] at hab h
    simp only [Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    obtain ⟨hring, ⟨more, hmore⟩, hpool, hund, hinc, -⟩ := hab
    have hund := hund rfl
    refine ⟨?_, hinc⟩
    intro x hx
    rcases hx with hx | hx | hx
    · rcases hpool x hx with h | h | ⟨g, hg, rfl⟩ | ⟨g, hg, rfl⟩
      · exact Or.inl (Or.inl h)
      · exact Or.inl (Or.inr (Or.inl (mem_rechecks_append h)))
      · rw [hund] at hg
        exact absurd hg List.not_mem_nil
      · exact Or.inr (List.mem_map_of_mem hg)
    · refine Or.inl (Or.inr (Or.inl (mem_rechecks_append ?_)))
      rw [hmore]
      exact mem_rechecks_append hx
    · obtain ⟨a, ha, hx⟩ := mem_ring.mp hx
      rw [hR] at ha
      rcases List.mem_append.mp ha with ha | ha
      · refine Or.inl (Or.inr (Or.inr (mem_ring.mpr ⟨a, ?_, hx⟩)))
        rw [hring, hdrop]
        exact ha
      · simp only [List.mem_singleton] at ha
        subst ha
        refine Or.inl (Or.inr (Or.inl ?_))
        rw [List.map_append]
        exact List.mem_append_right _ hx
  · simp only [Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    exact ⟨fun x hx => Or.inl hx, by simp⟩

theorem rewinds_kept : ∀ (n : Nat) {A A' : Actor} {dropped : List (Tx × Removal)},
    rewinds n A = (A', dropped) →
    (∀ x, A.Kept x → A'.Kept x ∨ x ∈ dropped.map (·.1.hash)) ∧
      (∀ g ∈ dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired)
  | 0, A, A', dropped, h => by
    simp only [rewinds, Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    simp
  | n + 1, A, A', dropped, h => by
    simp only [rewinds] at h
    rcases hr : A.rewind with ⟨A1, d1⟩
    rcases hrs : rewinds n A1 with ⟨A2, d2⟩
    rw [hr, hrs] at h
    simp only [Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    have h1 := rewind_kept hr
    have h2 := rewinds_kept n hrs
    refine ⟨fun x hx => ?_, fun g hg => ?_⟩
    · rcases h1.1 x hx with h | h
      · rcases h2.1 x h with h | h
        · exact Or.inl h
        · exact Or.inr (by rw [List.map_append]; exact List.mem_append_right _ h)
      · exact Or.inr (by rw [List.map_append]; exact List.mem_append_left _ h)
    · rcases List.mem_append.mp hg with hg | hg
      · exact h1.2 g hg
      · exact h2.2 g hg

theorem age_kept : ∀ (l : List Applied) {x : Nat}, x ∈ (l.flatMap Applied.included).map Tx.hash →
    x ∈ ((age l).1.flatMap Applied.included).map Tx.hash ∨ x ∈ (age l).2.map Tx.hash
  | [], _, h => by simp at h
  | oldest :: rest, x, h => by
    simp only [age]
    split
    · simp only [List.flatMap_cons, List.map_append, List.mem_append] at h
      exact h.elim Or.inr Or.inl
    · exact Or.inl h

/-- Dropping the oldest entry past the depth from a ring at most one past it: a ring of entries
of the old one, between one and `reorgDepth + 1` long, with the same last entry. -/
theorem age_props : ∀ (l : List Applied), l ≠ [] → l.length ≤ reorgDepth + 2 →
    (∀ a ∈ (age l).1, a ∈ l) ∧ 1 ≤ (age l).1.length ∧ (age l).1.length ≤ reorgDepth + 1 ∧
      (age l).1.getLast? = l.getLast?
  | [], h, _ => absurd rfl h
  | oldest :: rest, _, hlen => by
    simp only [age]
    split
    · rename_i hgt
      dsimp only
      simp only [List.length_cons] at hgt hlen
      have hne : rest ≠ [] := by
        intro h
        subst h
        simp [reorgDepth] at hgt
      refine ⟨fun a ha => List.mem_cons_of_mem _ ha, by omega, by omega, ?_⟩
      cases rest with
      | nil => exact absurd rfl hne
      | cons a l => simp [List.getLast?_cons_cons]
    · rename_i hle
      dsimp only
      simp only [List.length_cons] at hle
      refine ⟨fun a ha => ha, ?_, ?_, rfl⟩ <;> simp only [List.length_cons] <;> omega

theorem trimRetained_kept (cap : Nat) : ∀ (ring : List Applied) {x : Nat},
    x ∈ (ring.flatMap Applied.included).map Tx.hash →
    x ∈ ((trimRetained cap ring).1.flatMap Applied.included).map Tx.hash ∨
      x ∈ (trimRetained cap ring).2.map Tx.hash
  | [], _, h => by simp at h
  | a :: rest, x, h => by
    have ih := @trimRetained_kept cap rest x
    rcases ht : trimRetained cap rest with ⟨r, t⟩
    rw [ht] at ih
    dsimp only at ih
    simp only [trimRetained, ht]
    split
    · exact Or.inl h
    · simp only [List.flatMap_cons, List.map_append, List.mem_append] at h ⊢
      rcases h with h | h
      · exact Or.inr (Or.inl h)
      · rcases ih h with h | h
        · exact Or.inl (Or.inr h)
        · exact Or.inr (Or.inr h)

/-- A trim keeps the ring's blocks and leaves it within `cap` bytes of included transactions. -/
theorem trimRetained_props (cap : Nat) : ∀ ring : List Applied,
    (trimRetained cap ring).1.map Applied.block = ring.map Applied.block ∧
      retainedBytes (trimRetained cap ring).1 ≤ cap
  | [] => by simp [trimRetained, retainedBytes]
  | a :: rest => by
    have ih := trimRetained_props cap rest
    rcases ht : trimRetained cap rest with ⟨r, t⟩
    rw [ht] at ih
    dsimp only at ih
    simp only [trimRetained, ht]
    split
    · exact ⟨rfl, by assumption⟩
    · refine ⟨by simp [ih.1], ?_⟩
      simpa [retainedBytes, appliedBytes] using ih.2

theorem retain_kept (cap : Nat) (ring : List Applied) (a : Applied) {x : Nat}
    (h : x ∈ ((ring ++ [a]).flatMap Applied.included).map Tx.hash) :
    x ∈ ((retain cap ring a).1.flatMap Applied.included).map Tx.hash ∨
      x ∈ (retain cap ring a).2.map Tx.hash := by
  have h1 := age_kept (ring ++ [a]) h
  rcases ha : age (ring ++ [a]) with ⟨P, aged⟩
  rw [ha] at h1
  dsimp only at h1
  rcases ht : trimRetained cap P with ⟨R, t⟩
  simp only [retain, ha, ht, List.map_append, List.mem_append]
  rcases h1 with h1 | h1
  · have h2 := trimRetained_kept cap P h1
    rw [ht] at h2
    exact h2.elim Or.inl (fun h => Or.inr (Or.inr h))
  · exact Or.inr (Or.inl h1)

/-- Keeping a block on a ring within its depth: the ring's blocks come from the old ring and the
new entry, the new entry's block is last, the ring stays within its depth and within `cap`
bytes of included transactions. -/
theorem retain_props (cap : Nat) (ring : List Applied) (a : Applied)
    (hlen : ring.length ≤ reorgDepth + 1) :
    let R := (retain cap ring a).1
    (∀ a' ∈ R, ∃ a0 ∈ ring ++ [a], a0.block = a'.block) ∧ 1 ≤ R.length ∧
      R.length ≤ reorgDepth + 1 ∧ R.getLast?.map Applied.block = some a.block ∧
      retainedBytes R ≤ cap := by
  have h1 := age_props (ring ++ [a]) (by simp) (by simp; omega)
  rcases ha : age (ring ++ [a]) with ⟨P, aged⟩
  rw [ha] at h1
  dsimp only at h1
  obtain ⟨hmem, hl1, hl2, hlast⟩ := h1
  have h2 := trimRetained_props cap P
  rcases ht : trimRetained cap P with ⟨R, t⟩
  rw [ht] at h2
  dsimp only at h2
  obtain ⟨hblocks, hcap⟩ := h2
  simp only [retain, ha, ht]
  have hlenR : R.length = P.length := by
    have := congrArg List.length hblocks
    simpa using this
  refine ⟨fun a' ha' => ?_, by omega, by omega, ?_, hcap⟩
  · have : a'.block ∈ P.map Applied.block := by
      rw [← hblocks]
      exact List.mem_map_of_mem ha'
    obtain ⟨a0, h0, he⟩ := List.mem_map.mp this
    exact ⟨a0, hmem a0 h0, he⟩
  · rw [← List.getLast?_map, hblocks, List.getLast?_map, hlast]
    simp

/-- Applying a block: what it included and a reorg would recheck is kept in the ring, unless the
ring ages it out past its depth or trims it past `retainCap`, and what it removed for good is for
a consumed replay slot or an expiry. -/
theorem extend_kept {A A' : Actor} {b : Block} {aged : List Tx} {dropped : List (Tx × Removal)}
    (h : A.extend b = (A', aged, dropped)) :
    (∀ x, A.Kept x → A'.Kept x ∨ x ∈ aged.map Tx.hash ∨ x ∈ dropped.map (·.1.hash)) ∧
      ∀ g ∈ dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired := by
  unfold extend at h
  dsimp only at h
  have hab := absorb_step A b.hash b.world true b.included b.oneTimeIds
  rcases hA : A.absorb b.hash [.step b.world true b.included b.oneTimeIds] with ⟨A2, as, und, dr⟩
  rw [hA] at hab h
  obtain ⟨hring, ⟨more, hmore⟩, hpool, -, hdr, -⟩ := hab
  dsimp only at h
  simp only [Prod.mk.injEq] at h
  obtain ⟨rfl, rfl, rfl⟩ := h
  refine ⟨?_, hdr⟩
  have hin : ∀ x, x ∈ ((A2.ring ++ [(⟨b, und.map (·.1)⟩ : Applied)]).flatMap Applied.included).map
      Tx.hash → ({ A2 with ring := (retain (retainCap A2.s.config) A2.ring
        ⟨b, und.map (·.1)⟩).1 } : Actor).Kept x ∨
        x ∈ (retain (retainCap A2.s.config) A2.ring ⟨b, und.map (·.1)⟩).2.map Tx.hash ∨
        x ∈ dr.map (·.1.hash) := by
    intro x hx
    rcases retain_kept (retainCap A2.s.config) A2.ring ⟨b, und.map (·.1)⟩ hx with h | h
    · exact Or.inl (Or.inr (Or.inr h))
    · exact Or.inr (Or.inl h)
  intro x hx
  rcases hx with hx | hx | hx
  · rcases hpool x hx with h | h | ⟨g, hg, rfl⟩ | ⟨g, hg, rfl⟩
    · exact Or.inl (Or.inl h)
    · exact Or.inl (Or.inr (Or.inl h))
    · refine hin _ (mem_ring.mpr ⟨(⟨b, und.map (·.1)⟩ : Applied), by simp, ?_⟩)
      simp only [List.map_map]
      exact List.mem_map_of_mem hg
    · exact Or.inr (Or.inr (List.mem_map_of_mem hg))
  · refine Or.inl (Or.inr (Or.inl ?_))
    rw [hmore]
    exact mem_rechecks_append hx
  · refine hin x ?_
    rw [hring, List.flatMap_append, List.map_append]
    exact List.mem_append_left _ hx

theorem extendAll_kept : ∀ (blocks : List Block) {A A' : Actor} {aged : List Tx}
    {dropped : List (Tx × Removal)}, extendAll blocks A = (A', aged, dropped) →
    (∀ x, A.Kept x → A'.Kept x ∨ x ∈ aged.map Tx.hash ∨ x ∈ dropped.map (·.1.hash)) ∧
      ∀ g ∈ dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired
  | [], A, A', aged, dropped, h => by
    simp only [extendAll, Prod.mk.injEq] at h
    obtain ⟨rfl, rfl, rfl⟩ := h
    simp
  | b :: rest, A, A', aged, dropped, h => by
    simp only [extendAll] at h
    rcases he : A.extend b with ⟨A1, a1, d1⟩
    rcases hr : extendAll rest A1 with ⟨A2, a2, d2⟩
    rw [he, hr] at h
    simp only [Prod.mk.injEq] at h
    obtain ⟨rfl, rfl, rfl⟩ := h
    have h1 := extend_kept he
    have h2 := extendAll_kept rest hr
    refine ⟨fun x hx => ?_, fun g hg => ?_⟩
    · simp only [List.map_append, List.mem_append]
      rcases h1.1 x hx with h | h | h
      · rcases h2.1 x h with h | h | h
        · exact Or.inl h
        · exact Or.inr (Or.inl (Or.inr h))
        · exact Or.inr (Or.inr (Or.inr h))
      · exact Or.inr (Or.inl (Or.inl h))
      · exact Or.inr (Or.inr (Or.inl h))
    · rcases List.mem_append.mp hg with hg | hg
      · exact h1.2 g hg
      · exact h2.2 g hg

end Actor

/-- **A sync loses nothing without a trace.** Moving the pool to `target`, every transaction
pooled or included by a block of the ring and kept there before is, after it, pooled, queued for
a recheck, kept by a block of the ring, in `gone.aged` (kept by a ring entry aged past
`reorgDepth` or trimmed past `retainCap`), or in `gone.dropped` (removed for good by a block
rewound or applied, and then only for a consumed replay slot or an expiry: never for an inclusion,
a recheck or a resync). When the walk to `target` is lost, every one of them is queued for a
recheck. -/
theorem sync_conservation (bs : Blocks) (c : Chain) (A : Actor) (target : Block) :
    let (A', gone) := A.sync bs c target
    (∀ x ∈ A.s.pool.txs.map Entry.hash ++ (A.ring.flatMap Applied.included).map Tx.hash,
      A'.Kept x ∨ x ∈ gone.aged.map Tx.hash ∨ x ∈ gone.dropped.map (·.1.hash)) ∧
    (∀ g ∈ gone.dropped, g.2 = .replaySlotConsumed ∨ g.2 = .expired) ∧
    (Actor.walk bs c A.ring reorgDepth target.hash (some target) [] = none →
      ∀ x ∈ A.s.pool.txs.map Entry.hash ++ (A.ring.flatMap Applied.included).map Tx.hash,
        x ∈ A'.rechecks.map Tx.hash) := by
  have hsrc : ∀ x ∈ A.s.pool.txs.map Entry.hash ++ (A.ring.flatMap Applied.included).map Tx.hash,
      A.Kept x := by
    intro x hx
    rcases List.mem_append.mp hx with h | h
    · exact Or.inl h
    · exact Or.inr (Or.inr h)
  rcases hs : A.sync bs c target with ⟨A', gone⟩
  dsimp only
  unfold Actor.sync at hs
  split at hs
  · rename_i fork blocks hwalk
    rcases hr : Actor.rewinds (A.ring.length - (fork + 1)) A with ⟨A1, d⟩
    rcases he : Actor.extendAll blocks.reverse A1 with ⟨A2, aged, d'⟩
    rw [hr] at hs
    dsimp only at hs
    rw [he] at hs
    simp only [Prod.mk.injEq] at hs
    obtain ⟨rfl, rfl⟩ := hs
    have h1 := Actor.rewinds_kept _ hr
    have h2 := Actor.extendAll_kept _ he
    refine ⟨fun x hx => ?_, fun g hg => ?_, fun hnone => by simp [hwalk] at hnone⟩
    · simp only [List.map_append, List.mem_append]
      rcases h1.1 x (hsrc x hx) with h | h
      · rcases h2.1 x h with h | h | h
        · exact Or.inl h
        · exact Or.inr (Or.inl h)
        · exact Or.inr (Or.inr (Or.inr h))
      · exact Or.inr (Or.inr (Or.inl h))
    · rcases List.mem_append.mp hg with hg | hg
      · exact h1.2 g hg
      · exact h2.2 g hg
  · simp only [Actor.absorb, Actor.applyAll_one, Actor.react_eq, State.apply, Prod.mk.injEq] at hs
    obtain ⟨rfl, rfl⟩ := hs
    have hall : ∀ x ∈ A.s.pool.txs.map Entry.hash ++ (A.ring.flatMap Applied.included).map Tx.hash,
        x ∈ (A.rechecks ++ A.ring.flatMap Applied.included ++
          ((removedTxs A.s.pool.txs (A.s.pool.txs.map (·.hash, Removal.resync))).filter
            (fun (_, why) => why == .recheck || why == .resync)).map (·.1)).map Tx.hash := by
      intro x hx
      rw [List.map_append, List.map_append]
      rcases List.mem_append.mp hx with h | h
      · refine List.mem_append_right _ ?_
        obtain ⟨e, he, rfl⟩ := List.mem_map.mp h
        have hr0 : e.hash ∈ (A.s.pool.txs.map (·.hash, Removal.resync)).map Prod.fst := by
          simpa [List.map_map, Function.comp_def] using h
        obtain ⟨why, hin, hr⟩ := mem_removedTxs he hr0
        have : why = .resync := by
          obtain ⟨u, _, hu⟩ := List.mem_map.mp hr
          simp only [Prod.mk.injEq] at hu
          exact hu.2.symm
        subst this
        exact List.mem_map.mpr ⟨e.tx, List.mem_map.mpr ⟨(e.tx, .resync), by simp [hin], rfl⟩, rfl⟩
      · exact List.mem_append_left _ (List.mem_append_right _ h)
    exact ⟨fun x hx => Or.inl (Or.inr (Or.inl (hall x hx))), by simp, fun _ => hall⟩


/-! ## The wake index and the views -/

/-- Record `r` describes pooled transaction `e` of `s`: its hash, lane, nonce, the condition it
is filed under, and its terms. -/
def Matches (s : State) (e : Entry) (r : Record) : Prop :=
  r.hash = e.hash ∧ r.lane = e.lane ∧ r.nonce = e.nonce ∧
    wakeable s.pool.txs s.world e = some r.waitsOn ∧
    r.terms = (flatRank s.pool.txs e, squeezedRankOffset s.pool.txs e, arrival s.pool.txs e)

theorem refresh_matches (old : List Record) (s : State) (seq : Nat) :
    ∀ r ∈ refresh old s seq, ∃ e ∈ s.pool.txs, Matches s e r := by
  intro r hr
  simp only [refresh, List.mem_filterMap, Option.map_eq_some_iff] at hr
  obtain ⟨e, he, c, hc, hr⟩ := hr
  refine ⟨e, he, ?_⟩
  split at hr
  · rename_i o _
    split at hr
    · rename_i hsame
      subst hr
      simp only [Record.same, recordOf, Bool.and_eq_true, beq_iff_eq] at hsame
      obtain ⟨⟨⟨⟨⟨h1, h2⟩, h3⟩, h4⟩, h5⟩, -⟩ := hsame
      exact ⟨h1, of_decide_eq_true h2, h3, (of_decide_eq_true h4) ▸ hc, of_decide_eq_true h5⟩
    · subst hr
      exact ⟨rfl, rfl, rfl, hc, rfl⟩
  · subst hr
    exact ⟨rfl, rfl, rfl, hc, rfl⟩

theorem refresh_old (old : List Record) (s : State) (seq : Nat) :
    ∀ r ∈ refresh old s seq, r ∈ old ∨ r.setSeq = seq := by
  intro r hr
  simp only [refresh, List.mem_filterMap, Option.map_eq_some_iff] at hr
  obtain ⟨e, _, c, _, hr⟩ := hr
  split at hr
  · rename_i o ho
    split at hr
    · subst hr
      exact Or.inl (List.mem_of_find?_eq_some ho)
    · subst hr
      exact Or.inr rfl
  · subst hr
    exact Or.inr rfl

/-- Every pooled transaction wakeable in `s` has a record of `wake` filed under its condition. -/
def WakeComplete (s : State) (wake : List Record) : Prop :=
  ∀ e ∈ s.pool.txs, ∀ c, wakeable s.pool.txs s.world e = some c →
    ∃ r ∈ wake, r.hash = e.hash ∧ r.waitsOn = c

theorem refresh_complete (old : List Record) (s : State) (seq : Nat) :
    WakeComplete s (refresh old s seq) := by
  intro e he c hc
  have hr : ∀ r : Record, (match old.find? (fun o => o.hash == e.hash) with
      | some o => if o.same (recordOf s e c seq) then o else recordOf s e c seq
      | none => recordOf s e c seq) = r → r.hash = e.hash ∧ r.waitsOn = c := by
    intro r hr
    split at hr
    · rename_i o ho
      split at hr
      · rename_i hsame
        subst hr
        simp only [Record.same, recordOf, Bool.and_eq_true, beq_iff_eq] at hsame
        exact ⟨hsame.1.1.1.1.1, of_decide_eq_true hsame.1.1.2⟩
      · subst hr; exact ⟨rfl, rfl⟩
    · subst hr; exact ⟨rfl, rfl⟩
  refine ⟨_, List.mem_filterMap.mpr ⟨e, he, by rw [hc]; rfl⟩, hr _ rfl⟩

/-- What every reachable actor satisfies of its pool and its wake index. -/
structure Actor.Core (A : Actor) : Prop where
  inv : Inv A.s
  fresh : Fresh A.s
  records : ∀ r ∈ A.wake, ∃ e ∈ A.s.pool.txs, Matches A.s e r
  seqs : ∀ r ∈ A.wake, r.setSeq ≤ A.seq
  unique : (A.wake.map Record.hash).Nodup
  complete : WakeComplete A.s A.wake

/-! ## Chain continuity and following -/

/-- Adjacent blocks in oldest-first order link each child to its parent's hash, matching
`Pool::extend`'s parent-child adjacency requirement. -/
def ChainLinked : List Block → Prop
  | [] | [_] => True
  | a :: b :: rest => b.parent = a.hash ∧ ChainLinked (b :: rest)

theorem ChainLinked.tail : ∀ {l : List Block}, ChainLinked l → ChainLinked l.tail
  | [], _ => trivial
  | [_], _ => trivial
  | _ :: _ :: _, h => h.2

theorem ChainLinked.take : ∀ (n : Nat) {l : List Block}, ChainLinked l → ChainLinked (l.take n)
  | 0, _, _ => trivial
  | _ + 1, [], _ => trivial
  | _ + 1, [_], _ => by simp [ChainLinked]
  | 1, _ :: _ :: _, _ => trivial
  | n + 2, a :: b :: rest, h => ⟨h.1, ChainLinked.take (n + 1) h.2⟩

theorem ChainLinked.drop : ∀ (n : Nat) {l : List Block}, ChainLinked l → ChainLinked (l.drop n)
  | 0, _, h => h
  | _ + 1, [], _ => trivial
  | n + 1, _ :: _, h => ChainLinked.drop n (ChainLinked.tail h)

theorem ChainLinked.dropLast {l : List Block} (h : ChainLinked l) : ChainLinked l.dropLast := by
  rw [List.dropLast_eq_take]
  exact h.take _

theorem ChainLinked.cons_of_head {a : Block} : ∀ {l : List Block}, ChainLinked l →
    (∀ b, l.head? = some b → b.parent = a.hash) → ChainLinked (a :: l)
  | [], _, _ => trivial
  | b :: _, h, hhead => ⟨hhead b rfl, h⟩

theorem ChainLinked.append_singleton : ∀ {l : List Block} {b : Block}, ChainLinked l →
    (∀ last, l.getLast? = some last → b.parent = last.hash) → ChainLinked (l ++ [b])
  | [], _, _, _ => trivial
  | [_], _, _, hlast => ⟨hlast _ rfl, trivial⟩
  | _ :: c :: rest, b, h, hlast => by
    refine ⟨h.1, ChainLinked.append_singleton h.2 fun last hl => hlast last ?_⟩
    simpa [List.getLast?_cons_cons] using hl

theorem ChainLinked.of_append_singleton : ∀ {l : List Block} {b : Block}, ChainLinked (l ++ [b]) →
    ChainLinked l ∧ ∀ last, l.getLast? = some last → b.parent = last.hash
  | [], _, _ => ⟨trivial, by simp⟩
  | [_], _, h => ⟨trivial, fun last hl => by simp at hl; subst hl; exact h.1⟩
  | _ :: c :: rest, b, h => by
    have ih := ChainLinked.of_append_singleton (by simpa using h.2 : ChainLinked ((c :: rest) ++ [b]))
    refine ⟨⟨h.1, ih.1⟩, fun last hl => ih.2 last ?_⟩
    simpa [List.getLast?_cons_cons] using hl

/-- What every reachable actor satisfies, the chain it follows included: the read table names
the pool's head once it holds a record, each block of the ring is the block its hash names, the
ring holds between one and `reorgDepth + 1` blocks and at most `retainCap` bytes of included
transactions, and the pool's state is the state after the ring's last block. -/
structure Actor.Good (bs : Blocks) (A : Actor) : Prop extends A.Core where
  table : A.wake = [] ∨ A.tableHead = A.head
  ring : ∀ a ∈ A.ring, bs a.block.hash = some a.block
  ringLen : 1 ≤ A.ring.length ∧ A.ring.length ≤ reorgDepth + 1
  linked : ChainLinked (A.ring.map Applied.block)
  retained : retainedBytes A.ring ≤ retainCap A.s.config
  last : ∃ a, A.ring.getLast? = some a ∧ A.s.world.accounts = a.block.world.accounts ∧
    A.s.world.storage = a.block.world.storage

/-- `B` comes after `A`: the read table's sequence only grows, a record of `B` set by `A`'s
sequence is a record of `A`, and the pool's configuration stays. -/
def Actor.Persist (A B : Actor) : Prop :=
  A.seq ≤ B.seq ∧ (∀ r ∈ B.wake, r.setSeq ≤ A.seq → r ∈ A.wake) ∧ B.s.config = A.s.config

namespace Actor

theorem Persist.refl (A : Actor) : A.Persist A := ⟨Nat.le_refl _, fun _ h _ => h, rfl⟩

theorem Persist.trans {A B C : Actor} (h₁ : A.Persist B) (h₂ : B.Persist C) : A.Persist C :=
  ⟨Nat.le_trans h₁.1 h₂.1, fun r hr hs => h₁.2.1 r (h₂.2.1 r hr (Nat.le_trans hs h₁.1)) hs,
    h₂.2.2.trans h₁.2.2⟩

theorem apply_config (s : State) (i : Input) : (s.apply i).1.config = s.config := by
  cases i <;> simp [State.apply, State.withTxs]

/-- An input leaves the accounts and storage as they were, unless it moves to another state. -/
def _root_.Mempool.Input.keepsState : Input → Bool
  | .step .. | .resync _ => false
  | _ => true

theorem apply_world (s : State) (i : Input) :
    (i.keepsState = true → (s.apply i).1.world.accounts = s.world.accounts ∧
      (s.apply i).1.world.storage = s.world.storage) ∧
    (∀ w ext inc on, i = .step w ext inc on → (s.apply i).1.world = w) ∧
    (∀ w, i = .resync w → (s.apply i).1.world = w) := by
  cases i <;> simp [Input.keepsState, State.apply, State.withTxs] <;>
    intros <;> simp_all

theorem feedAll_spec (seq : Nat) : ∀ (is : List Input) (A : Actor),
    let A' := (feedAll seq A is).1
    A'.ring = A.ring ∧ A'.rechecks = A.rechecks ∧ A'.inflight = A.inflight ∧
    A'.tableHead = A.tableHead ∧ A'.seq = A.seq ∧
    (Inv A.s → Inv A'.s) ∧ (Fresh A.s → Fresh A'.s) ∧
    ((∀ r ∈ A.wake, ∃ e ∈ A.s.pool.txs, Matches A.s e r) →
      ∀ r ∈ A'.wake, ∃ e ∈ A'.s.pool.txs, Matches A'.s e r) ∧
    (∀ r ∈ A'.wake, r ∈ A.wake ∨ r.setSeq = seq) ∧
    ((∀ i ∈ is, i.keepsState = true) → A'.s.world.accounts = A.s.world.accounts ∧
      A'.s.world.storage = A.s.world.storage) ∧ A'.s.config = A.s.config ∧
    (WakeComplete A.s A.wake → WakeComplete A'.s A'.wake)
  | [], A => by simp [feedAll]; exact fun r hr => Or.inl hr
  | i :: is, A => by
    have ih := feedAll_spec seq is (A.feed seq i).1
    simp only [feedAll]
    rcases hf : feedAll seq (A.feed seq i).1 is with ⟨A', as, gs⟩
    rw [hf] at ih
    simp only [feed_eq] at ih ⊢
    obtain ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12⟩ := ih
    refine ⟨h1, h2, h3, h4, h5, fun h => h6 (apply_inv _ _ h), fun h => h7 (apply_fresh _ _ h),
      fun _ => h8 (refresh_matches _ _ _), fun r hr => ?_, fun hk => ?_, h11.trans (apply_config _ _),
      fun _ => h12 (refresh_complete _ _ _)⟩
    · rcases h9 r hr with h | h
      · exact refresh_old _ _ _ r h
      · exact Or.inr h
    · obtain ⟨a1, a2⟩ := h10 (fun j hj => hk j (List.mem_cons_of_mem _ hj))
      obtain ⟨b1, b2⟩ := (apply_world A.s i).1 (hk i (by simp))
      exact ⟨a1.trans b1, a2.trans b2⟩

theorem refresh_unique (old : List Record) (s : State) (seq : Nat) (h : Inv s) :
    ((refresh old s seq).map Record.hash).Nodup := by
  have hp := List.pairwise_map.mp (List.pairwise_map.mp h.1)
  unfold refresh
  apply List.pairwise_map.mpr
  refine hp.filterMap _ ?_
  intro a b hab x hx y hy
  have hash : ∀ e : Entry, ∀ r : Record, ((wakeable s.pool.txs s.world e).map fun c =>
      let fresh := recordOf s e c seq
      match old.find? (fun o => o.hash == e.hash) with
      | some o => if o.same fresh then o else fresh
      | none => fresh) = some r → r.hash = e.hash := by
    intro e r hr
    obtain ⟨c, _, hr⟩ := Option.map_eq_some_iff.mp hr
    dsimp only at hr
    split at hr
    · rename_i o ho
      split at hr
      · subst r; have eq := List.find?_some ho; exact beq_iff_eq.mp eq
      · subst r; rfl
    · subst r; rfl
  change x.hash ≠ y.hash
  rw [hash a x hx, hash b y hy]
  exact hab

theorem feedAll_unique (seq : Nat) (is : List Input) (A : Actor) (hinv : Inv A.s)
    (hu : (A.wake.map Record.hash).Nodup) :
    ((feedAll seq A is).1.wake.map Record.hash).Nodup := by
  induction is generalizing A with
  | nil => exact hu
  | cons i is ih =>
    have hi := apply_inv A.s i hinv
    have h := ih (A.feed seq i).1 hi (refresh_unique _ _ _ hi)
    simpa only [feedAll] using h

theorem applyAll_spec (A : Actor) (head : Nat) (is : List Input) (hA : A.Core) :
    let A' := (A.applyAll head is).1
    A'.Core ∧ A.Persist A' ∧ A'.ring = A.ring ∧ A'.tableHead = head ∧
    A'.rechecks = A.rechecks ∧ A'.inflight = A.inflight ∧
    ((∀ i ∈ is, i.keepsState = true) → A'.s.world.accounts = A.s.world.accounts ∧
      A'.s.world.storage = A.s.world.storage) := by
  have hu := feedAll_unique (A.seq + 1) is A hA.inv hA.unique
  have h := feedAll_spec (A.seq + 1) is A
  simp only [applyAll]
  rcases hf : feedAll (A.seq + 1) A is with ⟨A', as, gs⟩
  rw [hf] at h hu
  obtain ⟨h1, h2, h3, _, h5, h6, h7, h8, h9, h10, h11, h12⟩ := h
  dsimp only
  refine ⟨⟨h6 hA.inv, h7 hA.fresh, h8 hA.records, fun r hr => ?_, hu, h12 hA.complete⟩,
    ⟨Nat.le_succ _, fun r hr hs => ?_, h11⟩, h1, trivial, h2, h3, h10⟩
  · rcases h9 r hr with h | h
    · exact Nat.le_trans (hA.seqs r h) (Nat.le_succ _)
    · exact Nat.le_of_eq h
  · rcases h9 r hr with h | h
    · exact h
    · exact absurd hs (by omega)

theorem absorb_spec (A : Actor) (head : Nat) (is : List Input) (hA : A.Core) :
    let A' := (A.absorb head is).1
    A'.Core ∧ A.Persist A' ∧ A'.ring = A.ring ∧ A'.tableHead = head ∧
    A'.inflight = A.inflight ∧
    ((∀ i ∈ is, i.keepsState = true) → A'.s.world.accounts = A.s.world.accounts ∧
      A'.s.world.storage = A.s.world.storage) := by
  have h := applyAll_spec A head is hA
  simp only [absorb]
  rcases ha : A.applyAll head is with ⟨A', as, gs⟩
  rw [ha] at h
  dsimp only at h
  obtain ⟨h1, h2, h3, h4, _, h6, h7⟩ := h
  exact ⟨⟨h1.inv, h1.fresh, h1.records, h1.seqs, h1.unique, h1.complete⟩, h2, h3, h4, h6, h7⟩

theorem absorb_world (A : Actor) (head : Nat) (i : Input) :
    (A.absorb head [i]).1.s.world = (A.s.apply i).1.world := by
  simp [absorb, applyAll_one, react_eq]

theorem absorb_tableHead (A : Actor) (head : Nat) (i : Input) :
    (A.absorb head [i]).1.tableHead = head := by
  simp [absorb, applyAll_one, react_eq]

end Actor


namespace Actor

theorem Core.of_eq {A B : Actor} (h : A.Core) (hs : B.s = A.s) (hw : B.wake = A.wake)
    (hq : B.seq = A.seq) : B.Core := by
  obtain ⟨h1, h2, h3, h4, hu, hc⟩ := h
  refine ⟨hs ▸ h1, hs ▸ h2, ?_, ?_, hw ▸ hu, ?_⟩
  · rw [hw, hs]; exact h3
  · rw [hw, hq]; exact h4
  · rw [hw, hs]; exact hc

theorem Persist.of_eq {A B C : Actor} (h : A.Persist B) (hw : C.wake = B.wake)
    (hq : C.seq = B.seq) (hc : C.s.config = B.s.config) : A.Persist C := by
  obtain ⟨h1, h2, h3⟩ := h
  exact ⟨hq ▸ h1, fun r hr hs => h2 r (hw ▸ hr) hs, hc.trans h3⟩

theorem head_eq {A : Actor} {a : Applied} (h : A.ring.getLast? = some a) : A.head = a.block.hash := by
  simp [head, h]

/-- Inputs that keep the state, recorded at the pool's head, then the rechecks handed over: what
builds, reports, submissions and rechecked batches do. -/
theorem absorb_flush_good {bs : Blocks} {A : Actor} (hA : A.Good bs) (is : List Input)
    (hk : ∀ i ∈ is, i.keepsState = true) :
    ((A.absorb A.head is).1.flush).Good bs ∧ A.Persist (A.absorb A.head is).1.flush := by
  obtain ⟨h1, h2, h3, h4, h5, h6⟩ := absorb_spec A A.head is hA.toCore
  obtain ⟨a, ha, hacc, hsto⟩ := hA.last
  obtain ⟨w1, w2⟩ := h6 hk
  have hflush : ∀ B : Actor, B.flush.s = B.s ∧ B.flush.wake = B.wake ∧ B.flush.seq = B.seq ∧
      B.flush.ring = B.ring ∧ B.flush.tableHead = B.tableHead := by
    intro B
    unfold flush
    split <;> simp
  obtain ⟨f1, f2, f3, f4, f5⟩ := hflush (A.absorb A.head is).1
  generalize (A.absorb A.head is).1 = B at *
  refine ⟨⟨h1.of_eq f1 f2 f3, Or.inr ?_, ?_, ?_, ?_, ?_, a, ?_, ?_, ?_⟩,
    h2.of_eq f2 f3 (by rw [f1])⟩
  · rw [f5, h4]
    simp only [head, f4, h3]
  · rw [f4, h3]; exact hA.ring
  · rw [f4, h3]; exact hA.ringLen
  · rw [f4, h3]; exact hA.linked
  · rw [f4, h3, f1, h2.2.2]; exact hA.retained
  · rw [f4, h3]; exact ha
  · rw [f1, w1]; exact hacc
  · rw [f1, w2]; exact hsto

theorem flush_good {bs : Blocks} {A : Actor} (hA : A.Good bs) : A.flush.Good bs ∧ A.Persist A.flush := by
  unfold flush
  split
  · exact ⟨hA, Persist.refl A⟩
  · exact ⟨⟨⟨hA.inv, hA.fresh, hA.records, hA.seqs, hA.unique, hA.complete⟩, by simpa [head] using hA.table, hA.ring,
      hA.ringLen, hA.linked, hA.retained, by simpa using hA.last⟩, Persist.refl A⟩

theorem rewind_good {bs : Blocks} {A : Actor} (hA : A.Good bs) :
    A.rewind.1.Good bs ∧ A.Persist A.rewind.1 := by
  unfold rewind
  split
  · rename_i parent abandoned hpar hlast
    obtain ⟨R, hR⟩ := List.getLast?_eq_some_iff.mp hlast
    have hdrop : A.ring.dropLast = R := by rw [hR, List.dropLast_concat]
    rw [hdrop] at hpar
    have hcore : ({ A with ring := A.ring.dropLast } : Actor).Core :=
      hA.toCore.of_eq rfl rfl rfl
    have hw := absorb_world { A with ring := A.ring.dropLast } parent.block.hash
      (.step parent.block.world false [] [])
    obtain ⟨h1, h2, h3, h4, -, -⟩ := absorb_spec { A with ring := A.ring.dropLast }
      parent.block.hash [.step parent.block.world false [] []] hcore
    rcases hab : ({ A with ring := A.ring.dropLast } : Actor).absorb parent.block.hash
      [.step parent.block.world false [] []] with ⟨A2, as, und, dropped⟩
    dsimp only
    rw [hab] at hw h1 h2 h3 h4 ⊢
    simp only at h3 h4 hw ⊢
    rw [(apply_world _ _).2.1 _ _ _ _ rfl] at hw
    have hpm : parent ∈ R := List.mem_of_getLast? hpar
    refine ⟨⟨h1.of_eq rfl rfl rfl, Or.inr ?_, ?_, ?_, ?_, ?_, parent, ?_, ?_, ?_⟩,
      (Persist.of_eq (h2.of_eq rfl rfl rfl) rfl rfl rfl)⟩
    · simp only [head, h3, h4, hdrop, hpar, Option.map_some, Option.getD_some]
    · intro a ha
      simp only [h3, hdrop] at ha
      exact hA.ring a (by rw [hR]; exact List.mem_append_left _ ha)
    · simp only [h3, hdrop]
      have hlen := hA.ringLen
      rw [hR] at hlen
      simp only [List.length_append, List.length_singleton] at hlen
      have hpos : 1 ≤ R.length := by
        cases R with
        | nil => simp at hpar
        | cons _ _ => simp
      omega
    · rw [h3, List.map_dropLast]
      exact hA.linked.dropLast
    · have hr := hA.retained
      have hc : A2.s.config = A.s.config := h2.2.2
      rw [hR] at hr
      simp only [h3, hdrop, hc]
      simp only [retainedBytes, List.map_append, List.sum_append] at hr ⊢
      omega
    · simp only [h3, hdrop, hpar]
    · simp [hw]
    · simp [hw]
  · exact ⟨hA, Persist.refl A⟩

theorem rewinds_good {bs : Blocks} : ∀ (n : Nat) {A : Actor}, A.Good bs →
    (rewinds n A).1.Good bs ∧ A.Persist (rewinds n A).1
  | 0, A, hA => ⟨hA, Persist.refl A⟩
  | n + 1, A, hA => by
    simp only [rewinds]
    have h1 := rewind_good hA
    rcases hr : A.rewind with ⟨A1, d1⟩
    rw [hr] at h1
    have h2 := rewinds_good n h1.1
    rcases hrs : rewinds n A1 with ⟨A2, d2⟩
    rw [hrs] at h2
    exact ⟨h2.1, h1.2.trans h2.2⟩

theorem ringIndex_some {ring : List Applied} {h fork : Nat}
    (hf : ringIndex ring h = some fork) :
    ∃ a, ring[fork]? = some a ∧ a.block.hash = h ∧ fork < ring.length := by
  unfold ringIndex at hf
  obtain ⟨⟨a, i⟩, hlast, rfl⟩ := Option.map_eq_some_iff.mp hf
  have hmem := List.mem_of_getLast? hlast
  simp only [List.mem_filter, beq_iff_eq] at hmem
  obtain ⟨hzip, hhash⟩ := hmem
  have ⟨hlt, hget⟩ := List.mem_zipIdx' hzip
  exact ⟨a, List.getElem?_eq_some_iff.mpr ⟨hlt, hget.symm⟩, hhash, hlt⟩

theorem ringIndex_none {ring : List Applied} {h : Nat} (hf : ringIndex ring h = none) :
    ∀ a ∈ ring, a.block.hash ≠ h := by
  intro a ha hhash
  unfold ringIndex at hf
  simp only [Option.map_eq_none_iff, List.getLast?_eq_none_iff, List.filter_eq_nil_iff,
    beq_iff_eq] at hf
  obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp ha
  have hzip : (ring[i], i) ∈ ring.zipIdx := by
    have hi' : i < ring.zipIdx.length := by simpa using hi
    have hmem : ring.zipIdx[i]'hi' ∈ ring.zipIdx := List.getElem_mem hi'
    simpa using hmem
  exact hf (ring[i], i) hzip hhash

theorem rewind_ring {A : Actor} (h : 2 ≤ A.ring.length) : A.rewind.1.ring = A.ring.dropLast := by
  unfold rewind
  have hne : A.ring ≠ [] := by intro he; simp [he] at h
  have hdne : A.ring.dropLast ≠ [] := by
    intro he
    have := congrArg List.length he
    simp only [List.length_dropLast, List.length_nil] at this
    omega
  cases hlast : A.ring.getLast? with
  | none => exact absurd (List.getLast?_eq_none_iff.mp hlast) hne
  | some abandoned =>
    cases hpar : A.ring.dropLast.getLast? with
    | none => exact absurd (List.getLast?_eq_none_iff.mp hpar) hdne
    | some parent => simp [absorb, applyAll_one, react_eq]

theorem rewind_world_tableHead {A : Actor} {parent : Applied}
    (hpar : A.ring.dropLast.getLast? = some parent) :
    A.rewind.1.s.world = parent.block.world ∧ A.rewind.1.tableHead = parent.block.hash := by
  have hne : A.ring ≠ [] := by intro he; simp [he] at hpar
  cases hlast : A.ring.getLast? with
  | none => exact absurd (List.getLast?_eq_none_iff.mp hlast) hne
  | some abandoned =>
    simp only [rewind, hpar, hlast]
    have hw := absorb_world { A with ring := A.ring.dropLast } parent.block.hash
      (.step parent.block.world false [] [])
    have ht := absorb_tableHead { A with ring := A.ring.dropLast } parent.block.hash
      (.step parent.block.world false [] [])
    rw [(apply_world _ _).2.1 _ _ _ _ rfl] at hw
    exact ⟨hw, ht⟩

theorem rewinds_ring : ∀ (n : Nat) {A : Actor}, n < A.ring.length →
    (rewinds n A).1.ring = A.ring.take (A.ring.length - n)
  | 0, A, _ => by simp [rewinds]
  | n + 1, A, hlt => by
    simp only [rewinds]
    have hr : A.rewind.1.ring = A.ring.dropLast := rewind_ring (by omega)
    have ih := rewinds_ring n (A := A.rewind.1) (by rw [hr, List.length_dropLast]; omega)
    rw [ih, hr, List.length_dropLast, List.dropLast_eq_take, List.take_take]
    congr 1
    omega

theorem rewinds_world_tableHead : ∀ (n : Nat) {A : Actor}, 1 ≤ n → n < A.ring.length →
    ∀ a, (rewinds n A).1.ring.getLast? = some a →
      (rewinds n A).1.s.world = a.block.world ∧ (rewinds n A).1.tableHead = a.block.hash
  | 0, _, h1, _, _, _ => by omega
  | 1, A, _, hlt, a, ha => by
    simp only [rewinds] at ha ⊢
    have hr : A.rewind.1.ring = A.ring.dropLast := rewind_ring (by omega)
    rw [hr] at ha
    exact rewind_world_tableHead ha
  | n + 2, A, _, hlt, a, ha => by
    simp only [rewinds] at ha ⊢
    have hr : A.rewind.1.ring = A.ring.dropLast := rewind_ring (by omega)
    exact rewinds_world_tableHead (n + 1) (by omega) (by rw [hr, List.length_dropLast]; omega) a ha

theorem retain_map_block (cap : Nat) (ring : List Applied) (a : Applied)
    (hlen : ring.length ≤ reorgDepth + 1) :
    (retain cap ring a).1.map Applied.block =
      let full := ring.map Applied.block ++ [a.block]
      full.drop (full.length - (reorgDepth + 1)) := by
  rcases ha : age (ring ++ [a]) with ⟨P, aged⟩
  rcases ht : trimRetained cap P with ⟨R, trimmed⟩
  have htrim := (trimRetained_props cap P).1
  rw [ht] at htrim
  dsimp only at htrim ⊢
  simp only [retain, ha, ht]
  rw [htrim]
  cases ring with
  | nil => simp [age, reorgDepth] at ha; obtain ⟨rfl, -⟩ := ha; simp [reorgDepth]
  | cons oldest rest =>
    simp only [List.cons_append, age] at ha
    split at ha
    · rename_i hgt
      simp only [Prod.mk.injEq] at ha
      obtain ⟨rfl, -⟩ := ha
      simp only [List.length_cons, List.length_append, List.length_nil] at hgt hlen ⊢
      have heq : (rest.length + 1 + 1) - (reorgDepth + 1) = 1 := by omega
      simp [heq]
    · rename_i hle
      simp only [Prod.mk.injEq] at ha
      obtain ⟨rfl, -⟩ := ha
      simp only [List.length_cons, List.length_append, List.length_nil] at hle ⊢
      have heq : (rest.length + 1 + 1) - (reorgDepth + 1) = 0 := by omega
      simp [heq]

theorem retain_getLast? (cap : Nat) (ring : List Applied) (a : Applied) :
    (retain cap ring a).1.getLast?.map Applied.block = some a.block := by
  rcases ha : age (ring ++ [a]) with ⟨P, aged⟩
  rcases ht : trimRetained cap P with ⟨R, trimmed⟩
  have htrim := (trimRetained_props cap P).1
  rw [ht] at htrim
  dsimp only at htrim ⊢
  simp only [retain, ha, ht]
  rw [← List.getLast?_map, htrim, List.getLast?_map]
  cases ring with
  | nil => simp [age, reorgDepth] at ha; obtain ⟨rfl, -⟩ := ha; simp
  | cons oldest rest =>
    simp only [List.cons_append, age] at ha
    split at ha <;> simp only [Prod.mk.injEq] at ha <;> obtain ⟨rfl, -⟩ := ha
    · simp
    · have hgl : (oldest :: (rest ++ [a])).getLast? = some a := by
        simpa using (List.getLast?_concat (l := oldest :: rest) (a := a))
      simp [hgl]

theorem retain_linked (cap : Nat) (ring : List Applied) (a : Applied)
    (hlink : ChainLinked (ring.map Applied.block))
    (hjoin : ∀ last, ring.getLast? = some last → a.block.parent = last.block.hash) :
    ChainLinked ((retain cap ring a).1.map Applied.block) := by
  have hfull : ChainLinked ((ring ++ [a]).map Applied.block) := by
    rw [List.map_append, List.map_singleton]
    refine ChainLinked.append_singleton hlink fun last hl => ?_
    rw [List.getLast?_map] at hl
    obtain ⟨u, hu, rfl⟩ := Option.map_eq_some_iff.mp hl
    exact hjoin u hu
  rcases ha : age (ring ++ [a]) with ⟨P, aged⟩
  rcases ht : trimRetained cap P with ⟨R, trimmed⟩
  have htrim := (trimRetained_props cap P).1
  rw [ht] at htrim
  dsimp only at htrim ⊢
  simp only [retain, ha, ht]
  rw [htrim]
  cases hring : ring ++ [a] with
  | nil => simp at hring
  | cons oldest rest =>
    rw [hring] at ha hfull
    simp only [age] at ha
    split at ha <;> simp only [Prod.mk.injEq] at ha <;> obtain ⟨rfl, -⟩ := ha
    · exact ChainLinked.tail hfull
    · exact hfull

theorem extend_head (A : Actor) (b : Block) :
    (A.extend b).1.ring.getLast?.map Applied.block = some b ∧ (A.extend b).1.head = b.hash := by
  unfold extend
  have hlast := retain_getLast? (retainCap (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.s.config)
    (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.ring
    ⟨b, (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).2.2.1.map (·.1)⟩
  refine ⟨hlast, ?_⟩
  simp only [head]
  cases hg : (retain (retainCap (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.s.config)
    (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.ring
    ⟨b, (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).2.2.1.map (·.1)⟩).1.getLast? with
  | none => simp [hg] at hlast
  | some u => simp only [hg, Option.map_some, Option.some.injEq] at hlast; simp [hlast]

theorem extend_world_tableHead (A : Actor) (b : Block) :
    (A.extend b).1.s.world = b.world ∧ (A.extend b).1.tableHead = b.hash := by
  unfold extend
  have hw := absorb_world A b.hash (.step b.world true b.included b.oneTimeIds)
  have ht := absorb_tableHead A b.hash (.step b.world true b.included b.oneTimeIds)
  rw [(apply_world _ _).2.1 _ _ _ _ rfl] at hw
  exact ⟨hw, ht⟩

theorem extend_linked (A : Actor) (b : Block) (hlink : ChainLinked (A.ring.map Applied.block))
    (hjoin : ∀ last, A.ring.getLast? = some last → b.parent = last.block.hash) :
    ChainLinked ((A.extend b).1.ring.map Applied.block) := by
  unfold extend
  have hring : (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.ring = A.ring := by
    simp [absorb, applyAll_one, react_eq]
  dsimp only
  rw [hring]
  exact retain_linked _ A.ring _ hlink hjoin

theorem extend_map_block (A : Actor) (b : Block) (hlen : A.ring.length ≤ reorgDepth + 1) :
    (A.extend b).1.ring.map Applied.block =
      let full := A.ring.map Applied.block ++ [b]
      full.drop (full.length - (reorgDepth + 1)) := by
  unfold extend
  have hring : (A.absorb b.hash [.step b.world true b.included b.oneTimeIds]).1.ring = A.ring := by
    simp [absorb, applyAll_one, react_eq]
  dsimp only
  rw [hring]
  exact retain_map_block _ A.ring _ hlen

theorem extendAll_ring : ∀ (blocks : List Block) (A : Actor) (b0 : Block),
    A.ring.getLast?.map Applied.block = some b0 →
    (extendAll blocks A).1.ring.getLast?.map Applied.block = (b0 :: blocks).getLast? ∧
    (ChainLinked (A.ring.map Applied.block) → ChainLinked (b0 :: blocks) →
      ChainLinked ((extendAll blocks A).1.ring.map Applied.block))
  | [], A, b0, hlast => by
    simp only [extendAll, List.getLast?_singleton]
    exact ⟨hlast, fun h _ => h⟩
  | b :: rest, A, b0, hlast => by
    simp only [extendAll]
    have hh := (extend_head A b).1
    have ih := extendAll_ring rest (A.extend b).1 b hh
    refine ⟨by simpa [List.getLast?_cons_cons] using ih.1, fun hA hlink => ?_⟩
    have hjoin : ∀ last, A.ring.getLast? = some last → b.parent = last.block.hash := by
      intro last hl
      rw [hl] at hlast
      simp only [Option.map_some, Option.some.injEq] at hlast
      rw [hlast]
      exact hlink.1
    exact ih.2 (extend_linked A b hA hjoin) hlink.2

theorem extendAll_world_tableHead : ∀ (blocks : List Block) (A : Actor) (last : Block),
    blocks.getLast? = some last →
    (extendAll blocks A).1.s.world = last.world ∧ (extendAll blocks A).1.tableHead = last.hash
  | [], _, _, h => by simp at h
  | [b], A, last, h => by
    simp only [List.getLast?_singleton, Option.some.injEq] at h
    subst h
    simpa [extendAll] using extend_world_tableHead A b
  | b :: b' :: rest, A, last, h => by
    simp only [extendAll]
    simp only [List.getLast?_cons_cons] at h
    exact extendAll_world_tableHead (b' :: rest) (A.extend b).1 last h

theorem extendAll_map_block : ∀ (blocks : List Block) (A : Actor),
    A.ring.length ≤ reorgDepth + 1 →
    (extendAll blocks A).1.ring.map Applied.block =
      let full := A.ring.map Applied.block ++ blocks
      full.drop (full.length - (reorgDepth + 1))
  | [], A, hlen => by
    have h0 : A.ring.length - (reorgDepth + 1) = 0 := by omega
    simp [extendAll, h0]
  | b :: rest, A, hlen => by
    simp only [extendAll]
    have hm1 := extend_map_block A b hlen
    have hlen1 : (A.extend b).1.ring.length ≤ reorgDepth + 1 := by
      have := congrArg List.length hm1
      simp only [List.length_map, List.length_drop, List.length_append, List.length_singleton] at this
      omega
    have ih := extendAll_map_block rest (A.extend b).1 hlen1
    rw [ih, hm1]
    generalize hL : A.ring.map Applied.block ++ [b] = L
    have hd : L.length - (reorgDepth + 1) ≤ L.length := Nat.sub_le _ _
    have hlen_rhs : (L.drop (L.length - (reorgDepth + 1)) ++ rest).length =
        (L.drop (L.length - (reorgDepth + 1))).length + rest.length := by simp
    have happ : L.drop (L.length - (reorgDepth + 1)) ++ rest =
        (L ++ rest).drop (L.length - (reorgDepth + 1)) := by
      rw [List.drop_append_of_le_length hd]
    dsimp only
    rw [hlen_rhs, happ, List.drop_drop]
    have hLlen : L.length = A.ring.length + 1 := by rw [← hL]; simp
    have hsum : ((L.drop (L.length - (reorgDepth + 1))).length + rest.length - (reorgDepth + 1)) +
        (L.length - (reorgDepth + 1)) =
        (A.ring.map Applied.block ++ b :: rest).length - (reorgDepth + 1) := by
      simp only [List.length_drop, List.length_append, List.length_map, List.length_cons]
      omega
    have hlist : L ++ rest = A.ring.map Applied.block ++ b :: rest := by rw [← hL]; simp
    rw [Nat.add_comm, hsum, hlist]

theorem extend_good {bs : Blocks} {A : Actor} {b : Block} (hA : A.Good bs)
    (hb : bs b.hash = some b) (hpar : b.parent = A.head) :
    (A.extend b).1.Good bs ∧ A.Persist (A.extend b).1 := by
  have hw := absorb_world A b.hash (.step b.world true b.included b.oneTimeIds)
  obtain ⟨h1, h2, h3, h4, -, -⟩ :=
    absorb_spec A b.hash [.step b.world true b.included b.oneTimeIds] hA.toCore
  unfold extend
  rcases hab : A.absorb b.hash [.step b.world true b.included b.oneTimeIds] with
    ⟨A2, as, und, dr⟩
  rw [hab] at hw h1 h2 h3 h4
  simp only at h3 h4 hw
  rw [(apply_world _ _).2.1 _ _ _ _ rfl] at hw
  dsimp only
  have hok : ∀ a ∈ A2.ring ++ [(⟨b, und.map (·.1)⟩ : Applied)], bs a.block.hash = some a.block := by
    intro a ha
    rcases List.mem_append.mp ha with ha | ha
    · exact hA.ring a (h3 ▸ ha)
    · simp only [List.mem_singleton] at ha
      subst ha
      exact hb
  obtain ⟨hmem, hl1, hl2, hlast, hcap⟩ := retain_props (retainCap A2.s.config) A2.ring
    ⟨b, und.map (·.1)⟩ (h3 ▸ hA.ringLen.2)
  have hlinked : ChainLinked ((retain (retainCap A2.s.config) A2.ring ⟨b, und.map (·.1)⟩).1.map Applied.block) := by
    refine retain_linked _ _ _ (h3 ▸ hA.linked) fun last hl => ?_
    rw [h3] at hl
    rw [hpar, head_eq hl]
  generalize (retain (retainCap A2.s.config) A2.ring ⟨b, und.map (·.1)⟩).1 = R at *
  obtain ⟨a, ha, hab⟩ : ∃ a, R.getLast? = some a ∧ a.block = b := by
    cases h : R.getLast? with
    | none => simp [h] at hlast
    | some a => simp only [h, Option.map_some, Option.some.injEq] at hlast; exact ⟨a, rfl, hlast⟩
  refine ⟨⟨h1.of_eq rfl rfl rfl, Or.inr ?_, ?_, ⟨hl1, hl2⟩, hlinked, hcap, a, ha, ?_, ?_⟩,
    h2.of_eq rfl rfl rfl⟩
  · simp [head, ha, hab, h4]
  · intro a' ha'
    obtain ⟨a0, h0, he⟩ := hmem a' ha'
    rw [← he]
    exact hok a0 h0
  · simp [hw, hab]
  · simp [hw, hab]

theorem extendAll_good {bs : Blocks} : ∀ (blocks : List Block) {A : Actor}, A.Good bs →
    (∀ b ∈ blocks, bs b.hash = some b) →
    (∀ last, A.ring.getLast? = some last → ChainLinked (last.block :: blocks)) →
    (extendAll blocks A).1.Good bs ∧ A.Persist (extendAll blocks A).1
  | [], A, hA, _, _ => ⟨hA, Persist.refl A⟩
  | b :: rest, A, hA, hb, hlink => by
    simp only [extendAll]
    obtain ⟨last, hlast, -, -⟩ := hA.last
    have hcl := hlink last hlast
    have hpar : b.parent = A.head := by rw [head_eq hlast]; exact hcl.1
    have h1 := extend_good hA (hb b (by simp)) hpar
    have hhead := (extend_head A b).1
    rcases he : A.extend b with ⟨A1, a1⟩
    rw [he] at h1 hhead
    have h2 := extendAll_good rest h1.1 (fun b' hb' => hb b' (List.mem_cons_of_mem _ hb')) fun l hl => by
      rw [hl] at hhead
      simp only [Option.map_some, Option.some.injEq] at hhead
      rw [hhead]
      exact hcl.2
    rcases hr : extendAll rest A1 with ⟨A2, a2⟩
    rw [hr] at h2
    exact ⟨h2.1, h1.2.trans h2.2⟩

theorem walk_blocks {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h) (c : Chain)
    (ring : List Applied) : ∀ (fuel h : Nat) (next : Option Block) (blocks : List Block)
      {fork : Nat} {out : List Block},
      walk bs c ring fuel h next blocks = some (fork, out) →
      (∀ b ∈ blocks, bs b.hash = some b) → (∀ b, next = some b → bs b.hash = some b) →
      ∀ b ∈ out, bs b.hash = some b
  | fuel, h, next, blocks, fork, out, hw, hblocks, hnext => by
    unfold walk at hw
    split at hw
    · simp only [Option.some.injEq, Prod.mk.injEq] at hw
      obtain ⟨-, rfl⟩ := hw
      exact hblocks
    · split at hw
      · simp at hw
      · rename_i fuel
        split at hw
        · simp at hw
        · rename_i b hb
          refine walk_blocks hbs c ring fuel _ _ _ hw ?_ (by simp)
          intro b' hb'
          rcases List.mem_append.mp hb' with hb' | hb'
          · exact hblocks b' hb'
          · simp only [List.mem_singleton] at hb'
            subst hb'
            cases hn : next with
            | some n =>
              rw [hn] at hb
              simp only [HOrElse.hOrElse, OrElse.orElse, Option.orElse, Option.some.injEq] at hb
              subst hb
              exact hnext _ hn
            | none =>
              rw [hn] at hb
              simp only [HOrElse.hOrElse, OrElse.orElse, Option.orElse, Chain.block] at hb
              split at hb
              · rw [hbs _ _ hb]; exact hb
              · simp at hb

private theorem walk_path_aux {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    (c : Chain) (ring : List Applied) (target : Block) :
    ∀ (fuel h : Nat) (next : Option Block) (blocks : List Block) {fork : Nat} {out : List Block},
      walk bs c ring fuel h next blocks = some (fork, out) →
      (∀ b, next = some b → b.hash = h) →
      ChainLinked blocks.reverse →
      (∀ last, blocks.getLast? = some last → last.parent = h) →
      ((blocks = [] ∧ h = target.hash ∧ next = some target) ∨ blocks.head? = some target) →
      (∀ b ∈ blocks, ∀ r ∈ ring, r.block.hash ≠ b.hash) →
      ∃ a, ring[fork]? = some a ∧
        ChainLinked (a.block :: out.reverse) ∧
        ((out = [] ∧ a.block.hash = target.hash) ∨ out.reverse.getLast? = some target) ∧
        (∀ b ∈ out, ∀ r ∈ ring, r.block.hash ≠ b.hash) ∧
        out.length ≤ blocks.length + fuel
  | fuel, h, next, blocks, fork, out, hw, hnext, hlink, htip, hstart, hdisj => by
    unfold walk at hw
    split at hw
    · rename_i fork' hidx
      simp only [Option.some.injEq, Prod.mk.injEq] at hw
      obtain ⟨rfl, rfl⟩ := hw
      obtain ⟨a, hget, hah, _⟩ := ringIndex_some hidx
      refine ⟨a, hget, ?_, ?_, hdisj, Nat.le_add_right _ _⟩
      · refine ChainLinked.cons_of_head hlink fun b hb => ?_
        rw [List.head?_reverse] at hb
        rw [hah]
        exact htip b hb
      · rcases hstart with ⟨rfl, hh, -⟩ | hhead
        · exact Or.inl ⟨rfl, hah.trans hh⟩
        · exact Or.inr (by rw [List.getLast?_reverse]; exact hhead)
    · rename_i hidx
      have hnone := ringIndex_none hidx
      split at hw
      · simp at hw
      · rename_i fuel'
        split at hw
        · simp at hw
        · rename_i b hb
          have hbh : b.hash = h := by
            cases hn : next with
            | some n =>
              rw [hn] at hb
              simp only [HOrElse.hOrElse, OrElse.orElse, Option.orElse, Option.some.injEq] at hb
              subst hb
              exact hnext _ hn
            | none =>
              rw [hn] at hb
              simp only [HOrElse.hOrElse, OrElse.orElse, Option.orElse, Chain.block] at hb
              split at hb
              · exact hbs _ _ hb
              · simp at hb
          have hlink' : ChainLinked (blocks ++ [b]).reverse := by
            rw [List.reverse_append, List.reverse_singleton, List.singleton_append]
            refine ChainLinked.cons_of_head hlink fun last hl => ?_
            rw [List.head?_reverse] at hl
            rw [hbh]
            exact htip last hl
          have htip' : ∀ last, (blocks ++ [b]).getLast? = some last → last.parent = b.parent := by
            intro last hl
            simp only [List.getLast?_concat, Option.some.injEq] at hl
            subst hl
            rfl
          have hstart' : ((blocks ++ [b] = [] ∧ b.parent = target.hash ∧ none = some target) ∨
              (blocks ++ [b]).head? = some target) := by
            right
            rcases hstart with ⟨rfl, -, hnt⟩ | hhead
            · rw [hnt] at hb
              simp only [HOrElse.hOrElse, OrElse.orElse, Option.orElse, Option.some.injEq] at hb
              subst hb
              rfl
            · cases blocks with
              | nil => simp at hhead
              | cons x xs => simpa using hhead
          have hdisj' : ∀ b' ∈ blocks ++ [b], ∀ r ∈ ring, r.block.hash ≠ b'.hash := by
            intro b' hb' r hr
            rcases List.mem_append.mp hb' with hb' | hb'
            · exact hdisj b' hb' r hr
            · simp only [List.mem_singleton] at hb'
              subst hb'
              rw [hbh]
              exact hnone r hr
          obtain ⟨a, h1, h2, h3, h4, h5⟩ :=
            walk_path_aux hbs c ring target fuel' b.parent none (blocks ++ [b]) hw (by simp)
              hlink' htip' hstart' hdisj'
          refine ⟨a, h1, h2, h3, h4, ?_⟩
          simp only [List.length_append, List.length_singleton] at h5
          omega

private def RevPath (ring : List Applied) : Nat → List Block → Prop
  | h, [] => ∃ a ∈ ring, a.block.hash = h
  | h, b :: rest => b.hash = h ∧ RevPath ring b.parent rest

private theorem revPath_of_chainLinked_rev {ring : List Applied} {a : Applied} (ha : a ∈ ring) :
    ∀ (revPath : List Block) {h : Nat},
      ChainLinked (a.block :: revPath.reverse) →
      ((revPath = [] ∧ a.block.hash = h) ∨ ∃ last, revPath.reverse.getLast? = some last ∧ last.hash = h) →
      RevPath ring h revPath
  | [], h, _, hbase => by
    rcases hbase with ⟨-, rfl⟩ | ⟨_, hl, -⟩
    · exact ⟨a, ha, rfl⟩
    · simp at hl
  | b :: rest, h, hlink, hbase => by
    have hbh : b.hash = h := by
      rcases hbase with ⟨hni, -⟩ | ⟨last, hl, hlh⟩
      · simp at hni
      · simp only [List.reverse_cons, List.getLast?_concat, Option.some.injEq] at hl
        subst hl
        exact hlh
    have hcl : ChainLinked ((a.block :: rest.reverse) ++ [b]) := by simpa using hlink
    obtain ⟨hinit, hlast⟩ := ChainLinked.of_append_singleton hcl
    refine ⟨hbh, revPath_of_chainLinked_rev ha rest hinit ?_⟩
    cases hrest : rest.reverse with
    | nil =>
      have hrnil : rest = [] := by simpa using congrArg List.reverse hrest
      exact Or.inl ⟨hrnil, (hlast a.block (by simp [hrest])).symm⟩
    | cons x xs =>
      cases hl : (x :: xs).getLast? with
      | none => exact absurd (List.getLast?_eq_none_iff.mp hl) (by simp)
      | some last =>
        refine Or.inr ⟨last, rfl, (hlast last ?_).symm⟩
        rw [hrest]
        simpa [List.getLast?_cons_cons] using hl

private theorem revPath_of_chainLinked {ring : List Applied} {a : Applied} (ha : a ∈ ring)
    (path : List Block) {h : Nat} (hlink : ChainLinked (a.block :: path))
    (hbase : (path = [] ∧ a.block.hash = h) ∨ ∃ last, path.getLast? = some last ∧ last.hash = h) :
    RevPath ring h path.reverse := by
  refine revPath_of_chainLinked_rev ha path.reverse (by simpa using hlink) ?_
  rcases hbase with ⟨rfl, hh⟩ | ⟨last, hl, hh⟩
  · exact Or.inl ⟨rfl, hh⟩
  · exact Or.inr ⟨last, by simpa using hl, hh⟩

private theorem walk_joins_aux {bs : Blocks} (c : Chain) (ring : List Applied) :
    ∀ (revPath : List Block) (fuel h : Nat) (next : Option Block) (acc : List Block),
      revPath.length ≤ fuel →
      RevPath ring h revPath →
      (∀ b rest, revPath = b :: rest →
        (next = some b ∨ (next = none ∧ c.block bs h = some b)) ∧
        ∀ x ∈ rest, c.block bs x.hash = some x) →
      ∃ fork out, walk bs c ring fuel h next acc = some (fork, out) ∧
        out.length ≤ acc.length + revPath.length
  | [], fuel, h, next, acc, _, hrev, _ => by
    obtain ⟨a, ha, rfl⟩ := hrev
    unfold walk
    cases hidx : ringIndex ring a.block.hash with
    | some fork => exact ⟨fork, acc, rfl, by omega⟩
    | none => exact absurd rfl (ringIndex_none hidx a ha)
  | b :: rest, fuel, h, next, acc, hfuel, hrev, hhold => by
    obtain ⟨hbh, hrest⟩ := hrev
    obtain ⟨hfirst, hrestHold⟩ := hhold b rest rfl
    unfold walk
    cases hidx : ringIndex ring h with
    | some fork => exact ⟨fork, acc, rfl, by simp⟩
    | none =>
      cases fuel with
      | zero => simp at hfuel
      | succ fuel' =>
        have hstep : (next <|> c.block bs h) = some b := by
          rcases hfirst with rfl | ⟨rfl, hc⟩ <;> simp [HOrElse.hOrElse, OrElse.orElse, Option.orElse, *]
        rw [hstep]
        have hnextHold : ∀ b' rest', rest = b' :: rest' →
            ((none : Option Block) = some b' ∨ ((none : Option Block) = none ∧ c.block bs b.parent = some b')) ∧
            ∀ x ∈ rest', c.block bs x.hash = some x := by
          intro b' rest' hrestEq
          subst hrestEq
          refine ⟨Or.inr ⟨rfl, ?_⟩, fun x hx => hrestHold x (List.mem_cons_of_mem _ hx)⟩
          rw [← hrest.1]
          exact hrestHold b' (by simp)
        obtain ⟨fork, out, hw, hlen⟩ :=
          walk_joins_aux c ring rest fuel' b.parent none (acc ++ [b]) (by simp at hfuel; omega) hrest hnextHold
        refine ⟨fork, out, hw, ?_⟩
        simp only [List.length_append, List.length_cons, List.length_nil] at hlen ⊢
        omega


theorem sync_good {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h) {A : Actor}
    (hA : A.Good bs) (c : Chain) {target : Block} (ht : bs target.hash = some target) :
    (A.sync bs c target).1.Good bs ∧ A.Persist (A.sync bs c target).1 := by
  unfold sync
  split
  · rename_i fork blocks hwalk
    have hblocks := walk_blocks hbs c A.ring _ _ _ _ hwalk (by simp)
      (fun b hb => by simp only [Option.some.injEq] at hb; subst hb; exact ht)
    have h1 := rewinds_good (A.ring.length - (fork + 1)) hA
    rcases hr : rewinds (A.ring.length - (fork + 1)) A with ⟨A1, d⟩
    rw [hr] at h1
    obtain ⟨a, ha, hlink, -, -, -⟩ := walk_path_aux hbs c A.ring target _ _ _ _ hwalk
      (fun b hb => by simp only [Option.some.injEq] at hb; subst hb; rfl) trivial (by simp)
      (Or.inl ⟨rfl, rfl, rfl⟩) (by simp)
    have hfork : fork < A.ring.length := by
      cases hlt : decide (fork < A.ring.length) with
      | true => exact of_decide_eq_true hlt
      | false => simp [List.getElem?_eq_none (by simp at hlt; omega : A.ring.length ≤ fork)] at ha
    have hring1 : A1.ring = A.ring.take (fork + 1) := by
      have := rewinds_ring (A.ring.length - (fork + 1)) (A := A) (by omega)
      rw [hr] at this
      have heq : A.ring.length - (A.ring.length - (fork + 1)) = fork + 1 := by omega
      rwa [heq] at this
    have hlast1 : A1.ring.getLast? = some a := by
      rw [hring1, List.take_add_one, ha]
      simp
    have h2 := extendAll_good blocks.reverse h1.1 (fun b hb => hblocks b (List.mem_reverse.mp hb)) fun l hl => by
      rw [hlast1, Option.some.injEq] at hl
      subst hl
      exact hlink
    rcases he : extendAll blocks.reverse A1 with ⟨A2, aged⟩
    rw [he] at h2
    dsimp only
    rw [he]
    exact ⟨h2.1, h1.2.trans h2.2⟩
  · let A1 : Actor := { A with rechecks := A.rechecks ++ A.ring.flatMap Applied.included, ring := [] }
    have hcore : A1.Core := hA.toCore.of_eq rfl rfl rfl
    have hw := absorb_world A1 target.hash (.resync target.world)
    obtain ⟨h1, h2, h3, h4, -, -⟩ := absorb_spec A1 target.hash [.resync target.world] hcore
    rcases hab : A1.absorb target.hash [.resync target.world] with ⟨A2, as, und, dr⟩
    dsimp only
    rw [hab] at hw h1 h2 h3 h4 ⊢
    simp only at h3 h4 hw ⊢
    rw [(apply_world _ _).2.2 _ rfl] at hw
    refine ⟨⟨h1.of_eq rfl rfl rfl, Or.inr ?_, ?_, by simp [reorgDepth], trivial,
      by simp [retainedBytes, appliedBytes], ⟨target, []⟩, rfl, ?_, ?_⟩,
      (Persist.of_eq (h2.of_eq rfl rfl rfl) rfl rfl rfl)⟩
    · simp [head, h4]
    · intro a ha
      simp only [List.mem_singleton] at ha
      subst ha
      exact ht
    · simp [hw]
    · simp [hw]

end Actor


namespace Actor

theorem good_inflight {bs : Blocks} {A : Actor} (hA : A.Good bs) (l : List (List Tx)) :
    ({ A with inflight := l } : Actor).Good bs :=
  ⟨⟨hA.inv, hA.fresh, hA.records, hA.seqs, hA.unique, hA.complete⟩, hA.table, hA.ring, hA.ringLen,
    hA.linked, hA.retained, hA.last⟩

theorem block_named {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h) {c : Chain}
    {h : Nat} {b : Block} (hb : c.block bs h = some b) : bs b.hash = some b := by
  simp only [Chain.block] at hb
  split at hb
  · rw [hbs _ _ hb]; exact hb
  · simp at hb

/-- Every message keeps an actor good, and comes after it. -/
theorem step_good {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h) {A : Actor}
    (hA : A.Good bs) (m : Msg) : (A.step bs m).1.Good bs ∧ A.Persist (A.step bs m).1 := by
  cases m with
  | chain c =>
    simp only [step]
    split
    · exact ⟨hA, Persist.refl A⟩
    · split
      · rename_i b hb
        have h1 := sync_good hbs hA c (block_named hbs hb)
        have h2 := flush_good h1.1
        exact ⟨h2.1, h1.2.trans h2.2⟩
      · exact ⟨hA, Persist.refl A⟩
  | build c p ts bf =>
    simp only [step]
    have hmoved : ∀ A0, (if A.head == p then some A else (c.block bs p).map (fun b => (A.sync bs c b).1)) =
        some A0 → A0.Good bs ∧ A.Persist A0 := by
      intro A0 h
      split at h
      · simp only [Option.some.injEq] at h
        subst h
        exact ⟨hA, Persist.refl A⟩
      · cases hb : c.block bs p with
        | none => simp [hb] at h
        | some b =>
          simp only [hb, Option.map_some, Option.some.injEq] at h
          subst h
          exact sync_good hbs hA c (block_named hbs hb)
    split
    · exact ⟨hA, Persist.refl A⟩
    · rename_i A0 hA0
      obtain ⟨g0, p0⟩ := hmoved A0 hA0
      have h := absorb_flush_good g0 [.env { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }]
        (by simp [Input.keepsState])
      rcases hab : A0.absorb A0.head [.env { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }] with
        ⟨B, as, und, dr⟩
      rw [hab] at h
      exact ⟨h.1, p0.trans h.2⟩
  | report p rejected =>
    simp only [step]
    split
    · exact ⟨hA, Persist.refl A⟩
    · have h := absorb_flush_good hA (rejected.map .reject)
        (by intro i hi; simp only [List.mem_map] at hi; obtain ⟨_, _, rfl⟩ := hi; rfl)
      simpa using h
  | submit txs =>
    simp only [step]
    split
    · exact ⟨hA, Persist.refl A⟩
    · generalize ((txs.zip _).filterMap _) = passing
      have h := absorb_flush_good hA (passing.map (.admit · false))
        (by intro i hi; simp only [List.mem_map] at hi; obtain ⟨_, _, rfl⟩ := hi; rfl)
      rcases hab : A.absorb A.head (passing.map (.admit · false)) with ⟨B, as, und, dr⟩
      rw [hab] at h
      exact h
  | rechecked atHead index order =>
    simp only [step]
    split
    · exact ⟨hA, Persist.refl A⟩
    · rename_i batch _
      let rest := A.inflight.eraseIdx index
      split
      · exact ⟨good_inflight hA _, Persist.refl A⟩
      · have hA' := good_inflight hA rest
        generalize (checkedBatch _ _ _) = ordered
        have h := absorb_flush_good hA' (ordered.map (.admit · false))
          (by intro i hi; simp only [List.mem_map] at hi; obtain ⟨_, _, rfl⟩ := hi; rfl)
        rcases hab : ({ A with inflight := rest } : Actor).absorb A.head
          (ordered.map (.admit · false)) with ⟨B, as, und, dr⟩
        have hh : ({ A with inflight := rest } : Actor).head = A.head := rfl
        rw [hh, hab] at h
        exact h

theorem run_good {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h) :
    ∀ (ms : List Msg) {A : Actor}, A.Good bs → (A.run bs ms).Good bs ∧ A.Persist (A.run bs ms)
  | [], A, hA => ⟨hA, Persist.refl A⟩
  | m :: ms, A, hA => by
    have h1 := step_good hbs hA m
    have h2 := run_good hbs ms h1.1
    exact ⟨h2.1, h1.2.trans h2.2⟩

theorem init_good {bs : Blocks} (c : Config) {start : Block} (hstart : bs start.hash = some start) :
    (init c start).Good bs :=
  ⟨⟨⟨by simp [init], by simp [init], fun v => by simp [init], fun a => by simp [init]⟩, fun e he => by simp [init] at he,
    fun r hr => by simp [init] at hr, fun r hr => by simp [init] at hr, by simp [init],
    fun e he => by simp [init] at he⟩,
    Or.inl rfl, fun a ha => by simp only [init, List.mem_singleton] at ha; subst ha; exact hstart,
    by simp [init, reorgDepth], trivial, by simp [init, retainedBytes, appliedBytes], ⟨start, []⟩,
    by simp [init], rfl, rfl⟩

/-- What a build's view is: the pool's head, the read table's sequence, the environment and
the Ready transactions and successors, once the actor handled the build. -/
theorem build_view {bs : Blocks} {A A' : Actor} {c : Chain} {p ts bf : Nat} {v : View}
    (h : A.step bs (.build c p ts bf) = (A', .view (some v))) :
    v.parent = A'.head ∧ v.seq = A'.seq ∧ v.env = A'.s.world.env ∧ v.txs = readyList A'.s ∧
    v.successors = successorList A'.s := by
  simp only [step] at h
  split at h
  · simp at h
  · rename_i A0 _
    rcases hab : A0.absorb A0.head [.env { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }] with
      ⟨B, as, und, dr⟩
    rw [hab] at h
    simp only [Prod.mk.injEq, Answer.view.injEq, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    unfold flush
    split <;> simp [head]

end Actor

/-! ### The lane of a woken transaction -/

theorem nextNonce_congr {w w' : World} (ha : w.accounts = w'.accounts) (hs : w.storage = w'.storage)
    (e : Entry) : nextNonce w e = nextNonce w' e := by
  simp only [nextNonce, LaneKey.nextNonce, World.account, World.value, ha, hs]

theorem nonce_of_no_next {w : World} {e : Entry} (h : nextNonce w e = none) : e.nonce = 0 := by
  cases hr : e.tx.replaySlot <;> simp_all [nextNonce, LaneKey.nextNonce, Entry.lane, Tx.lane, Entry.nonce, Tx.nonce]

theorem wakeable_prefix_ready {es : List Entry} {w : World} {e u : Entry} {c : Condition}
    (h : wakeable es w e = some c) (hu : u ∈ es) (hl : u.lane = e.lane) (hn : u.nonce < e.nonce) :
    ready es w u = true := by
  unfold wakeable at h
  split at h
  · simp at h
  split at h
  · simp at h
  rename_i hall
  simp only [Bool.not_eq_true', Bool.not_eq_false] at hall
  have := List.all_eq_true.mp hall u (by simp [laneOf, hu, hl])
  simpa [hn] using this

theorem wakeable_contiguous {es : List Entry} {w : World} {e : Entry} {c : Condition}
    (h : wakeable es w e = some c) : contiguous es w e = true := by
  unfold wakeable at h
  split at h
  · simp at h
  · rename_i hc
    simp only [Bool.or_eq_true, Bool.not_eq_true', not_or] at hc
    simpa using hc.2

/-- A transaction with no nonce gap ahead has a transaction of its lane at every nonce from the
lane's next nonce up to its own. -/
theorem exists_at_nonce {es : List Entry} {w : World} {e : Entry} {n m : Nat}
    (hslots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false))
    (hfresh : ∀ u ∈ es, replaySlotConsumed w u.tx = false) (he : contiguous es w e = true)
    (hn : nextNonce w e = some n) (hm : n ≤ m) (hm' : m < e.nonce) :
    ∃ u ∈ es, u.lane = e.lane ∧ u.nonce = m := by
  apply Classical.byContradiction
  intro hno
  have hnil : ((laneOf es e).filter (fun u => u.nonce == m)).length = 0 := by
    simp only [List.length_eq_zero_iff, List.filter_eq_nil_iff, beq_iff_eq]
    intro u hu hum
    simp only [laneOf, List.mem_filter, beq_iff_eq] at hu
    exact hno ⟨u, hu.1, hu.2, hum⟩
  have hsucc := below_succ (laneOf es e) m
  have h0 := below_next (e := e) hfresh hn
  have hup := below_add_le hslots e n (m - n)
  have htop := below_add_le hslots e (m + 1) (e.nonce - (m + 1))
  rw [contiguous_iff hn] at he
  rw [h0, Nat.add_sub_cancel' hm] at hup
  rw [Nat.add_sub_cancel' (by omega : m + 1 ≤ e.nonce)] at htop
  simp only [below] at hup htop he
  omega

/-- Every reachable build returns exactly the funded, state-only continuation of a wakeable
head, with every intervening nonce present and the candidate's own conditions. -/
theorem view_successors_iff (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h)
    (cfg : Config) {start : Block} (hstart : bs start.hash = some start) (before : List Msg)
    {A : Actor} {ch : Chain} {p ts bf : Nat} {v : View}
    (hv : ((Actor.init cfg start).run bs before).step bs (.build ch p ts bf) = (A, .view (some v)))
    (x : Tx × Standing × List Bool) :
    let es := A.s.pool.txs
    let w := A.s.world
    x ∈ v.successors ↔ ∃ e ∈ es,
      (e.tx, Standing.mk true (rank es w.env.baseFeePerGas e) (arrival es e) e.nonce,
        (live w e).map (fun y => !y.2.2)) = x ∧
      ∃ h ∈ es, h.lane = e.lane ∧ h.nonce < e.nonce ∧ (∃ c, wakeable es w h = some c) ∧
      (∀ m, h.nonce < m → m < e.nonce → ∃ u ∈ es, u.lane = e.lane ∧ u.nonce = m) ∧
      ∀ u ∈ es, u.lane = e.lane → h.nonce < u.nonce → u.nonce ≤ e.nonce →
        contiguous es w u = true ∧
        (∀ a ∈ u.tx.accounts, fundSum es w a u ≤ (w.account a).balance) ∧
        ∀ y ∈ live w u, y.2.2 = true ∨ y.2.1 = .predicate ∧ y.1.key.isState = true := by
  intro es w
  have g := Actor.step_good hbs (Actor.run_good hbs before (Actor.init_good cfg hstart)).1 (.build ch p ts bf)
  rw [hv] at g
  have slots : es.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false) := List.pairwise_map.mp g.1.inv.2.1
  have fresh : ∀ u ∈ es, replaySlotConsumed w u.tx = false := fun u hu => (g.1.fresh u hu).1
  rw [(Actor.build_view hv).2.2.2.2]
  simp only [successorList, List.mem_map, List.mem_filter, successor, Bool.and_eq_true,
    List.any_eq_true, laneOf, beq_iff_eq, decide_eq_true_eq, Option.isSome_iff_exists,
    List.all_eq_true, Bool.or_eq_true, Bool.not_eq_true']
  constructor
  · rintro ⟨e, ⟨he, ce, h, ⟨hh, hl⟩, ⟨lt, hw⟩, hall⟩, rfl⟩
    refine ⟨e, he, rfl, h, hh, hl, lt, hw, ?_, ?_⟩
    · intro m hm hm'
      cases hn : nextNonce w e with
      | none => have := nonce_of_no_next hn; omega
      | some n =>
        have := le_nonce_of_fresh ((nextNonce_lane hl).trans hn) (fresh h hh)
        exact exists_at_nonce slots fresh ce hn (by omega) hm'
    · intro u hu ul lo hi
      have cu := contiguous_before slots fresh hu ce ul hi
      obtain ⟨hf, hc⟩ := (hall u (mem_lanePrefix hu ul hi)).resolve_left (by omega)
      refine ⟨cu, ?_, hc⟩
      change (waits es w u).funds = false at hf
      simpa [waits, cu] using hf
  · rintro ⟨e, he, rfl, h, hh, hl, lt, hw, -, hall⟩
    refine ⟨e, ⟨he, (hall e he rfl lt (by omega)).1, h, ⟨hh, hl⟩, ⟨lt, hw⟩, ?_⟩, rfl⟩
    intro u hu
    simp only [lanePrefix, List.mem_filter, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hu
    by_cases lo : u.nonce ≤ h.nonce
    · exact Or.inl lo
    obtain ⟨cu, hf, hc⟩ := hall u hu.1 hu.2.1 (by omega) hu.2.2
    refine Or.inr ⟨?_, hc⟩
    change (waits es w u).funds = false
    simpa [waits, cu] using hf

/-- **A build's wakes are consistent with its view.** Take any reachable actor, a build it
answers with view `v`, and any messages after it. Every record a wake of that build returns, on
any key and any write, names a transaction whose earlier lane members in the pool as it is then
each have a transaction on the same replay slot in `v`, and each of those stands strictly above
the woken transaction taken as Ready. So a build that merges woken transactions into its view by
standing reaches each lane in nonce order, with every transaction ahead of a woken one. -/
theorem view_wake_consistency (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h)
    (cfg : Config) {start : Block} (hstart : bs start.hash = some start) (before : List Msg)
    {A : Actor} {ch : Chain} {p ts bf : Nat} {v : View}
    (hv : ((Actor.init cfg start).run bs before).step bs (.build ch p ts bf) = (A, .view (some v)))
    (after : List Msg) (k : Key) (old new : Nat) :
    ∀ r ∈ (A.run bs after).wakeAt k v.parent v.seq old new,
      ∀ u ∈ (A.run bs after).s.pool.txs, u.lane = r.lane → u.nonce < r.nonce →
        ∃ c ∈ v.txs, sameReplaySlot c.1 u.tx = true ∧ (r.standing v.env.baseFeePerGas).lt c.2 := by
  have g0 := (Actor.run_good hbs before (Actor.init_good cfg hstart)).1
  have g1 := Actor.step_good hbs g0 (.build ch p ts bf)
  rw [hv] at g1
  have g1 := g1.1
  obtain ⟨vpar, vseq, venv, vtxs, -⟩ := Actor.build_view hv
  obtain ⟨g2, pers⟩ := Actor.run_good hbs after g1
  generalize A.run bs after = B at g2 pers ⊢
  intro r hr u hu hl hn
  -- The record is in the table at the view's parent, set by the view's sequence.
  simp only [Actor.wakeAt] at hr
  split at hr
  · simp at hr
  rename_i htable
  simp only [bne_iff_ne, ne_eq, Decidable.not_not] at htable
  simp only [List.mem_filter, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hr
  obtain ⟨hrB, ⟨⟨-, hset⟩, -⟩, -⟩ := hr
  have hrA : r ∈ A.wake := pers.2.1 r hrB (vseq ▸ hset)
  obtain ⟨e₁, -, -, h2, h3, h4, h5⟩ := g1.records r hrA
  -- Both pools are at the view's parent, so their lanes start at the same nonces.
  have hhead : B.head = A.head := by
    rcases g2.table with hnil | ht
    · exact absurd hrB (by rw [hnil]; exact List.not_mem_nil)
    · rw [← ht, htable, vpar]
  obtain ⟨a₁, ha₁, acc₁, sto₁⟩ := g1.last
  obtain ⟨a₂, ha₂, acc₂, sto₂⟩ := g2.last
  have hblock : a₂.block = a₁.block := by
    have e1 := g1.ring a₁ (List.mem_of_getLast? ha₁)
    have e2 := g2.ring a₂ (List.mem_of_getLast? ha₂)
    rw [Actor.head_eq ha₁, Actor.head_eq ha₂] at hhead
    rw [hhead, e1] at e2
    exact (Option.some.inj e2).symm
  have hnext : ∀ x, nextNonce B.s.world x = nextNonce A.s.world x :=
    nextNonce_congr (by rw [acc₂, acc₁, hblock]) (by rw [sto₂, sto₁, hblock])
  have hcont₁ := wakeable_contiguous h4
  cases hnx : nextNonce A.s.world e₁ with
  | none =>
    have := nonce_of_no_next hnx
    omega
  | some n =>
    -- `u` is at or above the lane's next nonce, which is `e₁`'s.
    have hnu : nextNonce B.s.world u = some n := by
      rw [hnext, nextNonce_lane (hl.trans h2), hnx]
    have hge := le_nonce_of_fresh hnu (g2.fresh u hu).1
    have hslots₁ : A.s.pool.txs.Pairwise (fun a b => sameReplaySlot a.tx b.tx = false) :=
      List.pairwise_map.mp g1.inv.2.1
    have hfresh₁ : ∀ x ∈ A.s.pool.txs, replaySlotConsumed A.s.world x.tx = false :=
      fun x hx => (g1.fresh x hx).1
    obtain ⟨u₁, hu₁, hl₁, hn₁⟩ :=
      exists_at_nonce hslots₁ hfresh₁ hcont₁ hnx hge (by rw [← h3]; exact hn)
    have hready := wakeable_prefix_ready h4 hu₁ hl₁ (by omega)
    refine ⟨(u₁.tx, standing A.s.pool.txs A.s.world u₁), ?_, ?_, ?_⟩
    · rw [vtxs]
      simp only [readyList, List.mem_map]
      exact ⟨u₁, List.mem_mergeSort.mpr (List.mem_filter.mpr ⟨hu₁, hready⟩), rfl⟩
    · exact sameReplaySlot_iff.mpr ⟨hl₁.trans (h2.symm.trans hl.symm), hn₁⟩
    · have hw := woken_after_prefix (by rw [h4]; rfl) hu₁ hl₁ (by omega)
      have : r.standing v.env.baseFeePerGas =
          ({ standing A.s.pool.txs A.s.world e₁ with ready := true } : Standing) := by
        simp only [Record.standing, h5, h3, venv, standing, rank]
      rw [this]
      exact hw

/-- **A view is sorted best first.** The Ready transactions a build gets come in an order where no
transaction stands strictly below one after it, so a build that takes them in order takes the
best one left at each step. -/
theorem readyList_sorted (s : State) : (readyList s).Pairwise (fun a b => ¬ a.2.lt b.2) := by
  simp only [readyList]
  rw [List.pairwise_map]
  refine (List.pairwise_mergeSort ?_ ?_ _).imp ?_
  · intro a b c hab hbc
    simp only [Bool.not_eq_true', decide_eq_false_iff_not] at *
    exact Standing.not_lt_trans hbc hab
  · intro a b
    simp only [Bool.or_eq_true, Bool.not_eq_true', decide_eq_false_iff_not]
    exact (Standing.not_lt_total _ _).symm
  · intro a b h
    simpa using h

/-- **The ring stays within its depth.** In every reachable actor the ring of applied blocks
holds at least the head's block and at most `reorgDepth + 1` blocks, whatever the chain does. -/
theorem ring_bounded (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h) (cfg : Config)
    {start : Block} (hstart : bs start.hash = some start) (ms : List Msg) :
    1 ≤ ((Actor.init cfg start).run bs ms).ring.length ∧
      ((Actor.init cfg start).run bs ms).ring.length ≤ reorgDepth + 1 :=
  (Actor.run_good hbs ms (Actor.init_good cfg hstart)).1.ringLen

/-- **The ring keeps a bounded memory.** In every reachable actor the transactions the ring keeps
for a reorg to recheck hold at most `retainCap` bytes in the pool, the pool's two budgets,
however many blocks of the ring are full of pool transactions. -/
theorem ring_retained_bounded (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h)
    (cfg : Config) {start : Block} (hstart : bs start.hash = some start) (ms : List Msg) :
    retainedBytes ((Actor.init cfg start).run bs ms).ring ≤ retainCap cfg := by
  have h := Actor.run_good hbs ms (Actor.init_good cfg hstart)
  have hr := h.1.retained
  rwa [h.2.2.2] at hr

/-- **A successful walk yields a linked path from the fork in the ring to `target`.**
When `walk` joins the ring at `fork` with `blocks` (newest first): `ring[fork]? = some a` for the
fork block `a`; `a.block :: blocks.reverse` is parent-child linked; the path ends at `target.hash`
(with `blocks.reverse.getLast? = some target` whenever `blocks ≠ []`); no block in `blocks` was
already in `ring`; and `blocks.length ≤ fuel`. -/
theorem walk_path {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    (c : Chain) (ring : List Applied) (fuel : Nat) (target : Block)
    {fork : Nat} {blocks : List Block}
    (hw : Actor.walk bs c ring fuel target.hash (some target) [] = some (fork, blocks)) :
    ∃ a, ring[fork]? = some a ∧
      ChainLinked (a.block :: blocks.reverse) ∧
      ((blocks = [] ∧ a.block.hash = target.hash) ∨ blocks.reverse.getLast? = some target) ∧
      (∀ b ∈ blocks, ∀ r ∈ ring, r.block.hash ≠ b.hash) ∧
      blocks.length ≤ fuel := by
  simpa using Actor.walk_path_aux hbs c ring target fuel target.hash (some target) [] hw
    (fun b hb => by simp only [Option.some.injEq] at hb; subst hb; rfl) trivial (by simp)
    (Or.inl ⟨rfl, rfl, rfl⟩) (by simp)

/-- **A walk within `fuel` of the ring always joins instead of resyncing.** If `target` is reached
from some block `a ∈ ring` by a parent-child linked path of length at most `fuel` whose blocks
before `target` are held by `c`, then `walk` returns `some (fork, blocks)` with at most that many
blocks. -/
theorem walk_joins {bs : Blocks} (c : Chain) (ring : List Applied) (fuel : Nat) (target : Block)
    {a : Applied} (ha : a ∈ ring) (path : List Block)
    (hlink : ChainLinked (a.block :: path))
    (hend : (path = [] ∧ a.block.hash = target.hash) ∨ path.getLast? = some target)
    (hhold : ∀ b ∈ path.dropLast, c.block bs b.hash = some b)
    (hlen : path.length ≤ fuel) :
    ∃ fork blocks, Actor.walk bs c ring fuel target.hash (some target) [] = some (fork, blocks) ∧
      blocks.length ≤ path.length := by
  have hrev : Actor.RevPath ring target.hash path.reverse := by
    refine Actor.revPath_of_chainLinked ha path hlink ?_
    rcases hend with h | h
    · exact Or.inl h
    · exact Or.inr ⟨target, h, rfl⟩
  have hmatch : ∀ b rest, path.reverse = b :: rest →
      ((some target : Option Block) = some b ∨ ((some target : Option Block) = none ∧ c.block bs target.hash = some b)) ∧
      ∀ x ∈ rest, c.block bs x.hash = some x := by
    intro b rest hrevPath
    have hpath : path = rest.reverse ++ [b] := by
      have := congrArg List.reverse hrevPath
      simpa using this
    have hlast : b = target := by
      rcases hend with ⟨hni, -⟩ | hl
      · rw [hni] at hrevPath; simp at hrevPath
      · rw [hpath] at hl; simpa using hl
    subst hlast
    refine ⟨Or.inl rfl, fun x hx => hhold x ?_⟩
    rw [hpath, List.dropLast_concat]
    exact List.mem_reverse.mpr hx
  obtain ⟨fork, blocks, hw, hl⟩ := Actor.walk_joins_aux c ring path.reverse fuel target.hash
    (some target) [] (by simpa using hlen) hrev hmatch
  exact ⟨fork, blocks, hw, by simpa using hl⟩

/-- **A sync always reaches `target.hash`.** Whether `walk` joins the ring (rewinding to the fork
and applying the missing blocks oldest first) or falls back to a resync, the actor's head after
`sync` is `target.hash`. -/
theorem sync_head {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    (c : Chain) (A : Actor) (target : Block) :
    (A.sync bs c target).1.head = target.hash := by
  unfold Actor.sync
  split
  · rename_i fork blocks hwalk
    obtain ⟨a, ha, -, hend, -, -⟩ := walk_path hbs c A.ring reorgDepth target hwalk
    have hfork : fork < A.ring.length := (List.getElem?_eq_some_iff.mp ha).1
    have hring1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring = A.ring.take (fork + 1) := by
      have := Actor.rewinds_ring (A.ring.length - (fork + 1)) (A := A) (by omega)
      have heq : A.ring.length - (A.ring.length - (fork + 1)) = fork + 1 := by omega
      rwa [heq] at this
    have hlast1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring.getLast?.map Applied.block = some a.block := by
      rw [hring1, List.take_add_one, ha]
      simp
    have hlast2 := (Actor.extendAll_ring blocks.reverse (Actor.rewinds (A.ring.length - (fork + 1)) A).1 a.block hlast1).1
    dsimp only
    simp only [Actor.head]
    have hfin : ((a.block :: blocks.reverse).getLast?).map Block.hash = some target.hash := by
      rcases hend with ⟨rfl, hh⟩ | hl
      · simp [hh]
      · cases hrev : blocks.reverse with
        | nil => simp [hrev] at hl
        | cons x xs => rw [hrev] at hl; simp [List.getLast?_cons_cons, hl]
    have : ((Actor.extendAll blocks.reverse (Actor.rewinds (A.ring.length - (fork + 1)) A).1).1.ring.getLast?.map Applied.block).map Block.hash = some target.hash := by
      rw [hlast2, hfin]
    simpa [Option.map_map, Function.comp_def] using congrArg (·.getD 0) this
  · simp [Actor.head]

/-- **A sync preserves parent-child continuity of the ring.** -/
theorem sync_ring_linked {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    (c : Chain) (A : Actor) (target : Block) (hlink : ChainLinked (A.ring.map Applied.block)) :
    ChainLinked ((A.sync bs c target).1.ring.map Applied.block) := by
  unfold Actor.sync
  split
  · rename_i fork blocks hwalk
    obtain ⟨a, ha, hpath, -, -, -⟩ := walk_path hbs c A.ring reorgDepth target hwalk
    have hfork : fork < A.ring.length := (List.getElem?_eq_some_iff.mp ha).1
    have hring1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring = A.ring.take (fork + 1) := by
      have := Actor.rewinds_ring (A.ring.length - (fork + 1)) (A := A) (by omega)
      have heq : A.ring.length - (A.ring.length - (fork + 1)) = fork + 1 := by omega
      rwa [heq] at this
    have hlast1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring.getLast?.map Applied.block = some a.block := by
      rw [hring1, List.take_add_one, ha]
      simp
    have hlink1 : ChainLinked ((Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring.map Applied.block) := by
      rw [hring1, List.map_take]
      exact hlink.take _
    exact (Actor.extendAll_ring blocks.reverse (Actor.rewinds (A.ring.length - (fork + 1)) A).1 a.block hlast1).2 hlink1 hpath
  · exact trivial

/-- **On a good actor, `sync` reaches `target` itself with a continuous ring.** Specifically:
- the head is `target.hash` and the ring's last block is `target`;
- the ring is parent-child linked;
- whenever `A.head ≠ target.hash`, the pool's state becomes `target.world` and the read table's head
  becomes `target.hash`;
- when `walk` joins at `(fork, blocks)`, the new ring's blocks are the suffix of length at most
  `reorgDepth + 1` of `A.ring.take (fork + 1)` followed by `blocks.reverse`. -/
theorem sync_reaches_target {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    {A : Actor} (hA : A.Good bs) (c : Chain) {target : Block} (ht : bs target.hash = some target) :
    let A' := (A.sync bs c target).1
    A'.head = target.hash ∧
    A'.ring.getLast?.map Applied.block = some target ∧
    ChainLinked (A'.ring.map Applied.block) ∧
    (A.head ≠ target.hash → A'.s.world = target.world ∧ A'.tableHead = target.hash) ∧
    (∀ fork blocks, Actor.walk bs c A.ring reorgDepth target.hash (some target) [] = some (fork, blocks) →
      A'.ring.map Applied.block =
        let full := (A.ring.take (fork + 1)).map Applied.block ++ blocks.reverse
        full.drop (full.length - (reorgDepth + 1))) := by
  refine ⟨sync_head hbs c A target, ?_, sync_ring_linked hbs c A target hA.linked, ?_, ?_⟩
  · have hgood := (Actor.sync_good hbs hA c ht).1
    have hhead := sync_head hbs c A target
    obtain ⟨a, ha, -, -⟩ := hgood.last
    have hah : a.block.hash = target.hash := by rw [← Actor.head_eq ha, hhead]
    have hba := hgood.ring a (List.mem_of_getLast? ha)
    rw [hah, ht] at hba
    have hab : a.block = target := Option.some.inj hba.symm
    simp [ha, hab]
  · intro hne
    unfold Actor.sync
    split
    · rename_i fork blocks hwalk
      obtain ⟨a, ha, -, hend, -, -⟩ := walk_path hbs c A.ring reorgDepth target hwalk
      have hfork : fork < A.ring.length := (List.getElem?_eq_some_iff.mp ha).1
      have hring1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring = A.ring.take (fork + 1) := by
        have := Actor.rewinds_ring (A.ring.length - (fork + 1)) (A := A) (by omega)
        have heq : A.ring.length - (A.ring.length - (fork + 1)) = fork + 1 := by omega
        rwa [heq] at this
      have hlast1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring.getLast? = some a := by
        rw [hring1, List.take_add_one, ha]
        simp
      rcases hend with ⟨rfl, hah⟩ | hl
      · have hab : a.block = target := by
          have hba := hA.ring a (List.mem_of_getElem? ha)
          rw [hah, ht] at hba
          exact Option.some.inj hba.symm
        have hstep : 1 ≤ A.ring.length - (fork + 1) := by
          rcases Nat.eq_zero_or_pos (A.ring.length - (fork + 1)) with h0 | hpos
          · exfalso
            have heq : fork = A.ring.length - 1 := by omega
            have hgl : A.ring.getLast? = some a := by
              rw [List.getLast?_eq_getElem?, ← heq, ha]
            exact hne (by rw [Actor.head_eq hgl, hah])
          · exact hpos
        have hwt := Actor.rewinds_world_tableHead (A.ring.length - (fork + 1)) hstep (by omega) a hlast1
        simpa [Actor.extendAll, hab] using hwt
      · exact Actor.extendAll_world_tableHead blocks.reverse _ target hl
    · simp [Actor.absorb, Actor.applyAll_one, Actor.react_eq, State.apply]
  · intro fork blocks hwalk
    simp only [Actor.sync, hwalk]
    have hfork : fork < A.ring.length := by
      obtain ⟨a, ha, -, -, -, -⟩ := walk_path hbs c A.ring reorgDepth target hwalk
      exact (List.getElem?_eq_some_iff.mp ha).1
    have hring1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring = A.ring.take (fork + 1) := by
      have := Actor.rewinds_ring (A.ring.length - (fork + 1)) (A := A) (by omega)
      have heq : A.ring.length - (A.ring.length - (fork + 1)) = fork + 1 := by omega
      rwa [heq] at this
    have hlen1 : (Actor.rewinds (A.ring.length - (fork + 1)) A).1.ring.length ≤ reorgDepth + 1 := by
      rw [hring1, List.length_take]
      have := hA.ringLen.2
      omega
    have hmap := Actor.extendAll_map_block blocks.reverse (Actor.rewinds (A.ring.length - (fork + 1)) A).1 hlen1
    simpa [hring1] using hmap

/-- **The ring stays parent-child linked.** In every reachable actor, adjacent blocks of the ring
satisfy `child.parent = parent.hash`. -/
theorem ring_linked (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h) (cfg : Config)
    {start : Block} (hstart : bs start.hash = some start) (ms : List Msg) :
    ChainLinked (((Actor.init cfg start).run bs ms).ring.map Applied.block) :=
  (Actor.run_good hbs ms (Actor.init_good cfg hstart)).1.linked

/-- **A `chain` message whose canonical head is held moves the actor to that head.** -/
theorem chain_step_head {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    (A : Actor) (c : Chain) {b : Block} (hb : c.block bs c.head = some b) :
    (A.step bs (.chain c)).1.head = c.head := by
  simp only [Actor.step]
  split
  · rename_i heq
    simp only [beq_iff_eq] at heq
    exact heq.symm
  · rw [hb]
    have hbh : b.hash = c.head := by
      simp only [Chain.block] at hb
      split at hb
      · exact hbs _ _ hb
      · simp at hb
    have hflush : ∀ B : Actor, B.flush.head = B.head := by
      intro B; unfold Actor.flush; split <;> rfl
    rw [hflush, sync_head hbs c A b, hbh]

/-- **A `build` message that returns a view is at that build's parent.** -/
theorem build_step_head {bs : Blocks} (hbs : ∀ h b, bs h = some b → b.hash = h)
    {A A' : Actor} {c : Chain} {p ts bf : Nat} {v : View}
    (h : A.step bs (.build c p ts bf) = (A', .view (some v))) :
    A'.head = p ∧ v.parent = p := by
  obtain ⟨vpar, -, -, -⟩ := Actor.build_view h
  simp only [Actor.step] at h
  split at h
  · simp at h
  · rename_i A0 hA0
    have hA0head : A0.head = p := by
      split at hA0
      · rename_i heq
        simp only [beq_iff_eq] at heq
        simp only [Option.some.injEq] at hA0
        subst hA0
        exact heq
      · cases hb : c.block bs p with
        | none => simp [hb] at hA0
        | some b =>
          simp only [hb, Option.map_some, Option.some.injEq] at hA0
          subst hA0
          have hbh : b.hash = p := by
            simp only [Chain.block] at hb
            split at hb
            · exact hbs _ _ hb
            · simp at hb
          rw [sync_head hbs c A b, hbh]
    have hA'head : A'.head = A0.head := by
      rcases hab : A0.absorb A0.head [.env { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }] with ⟨B, as, und, dr⟩
      rw [hab] at h
      simp only [Prod.mk.injEq] at h
      obtain ⟨rfl, -⟩ := h
      have hflush : ∀ X : Actor, X.flush.head = X.head := by intro X; unfold Actor.flush; split <;> rfl
      have hring : B.ring = A0.ring := by
        have := congrArg (·.1.ring) hab
        simpa [Actor.absorb, Actor.applyAll_one, Actor.react_eq] using this.symm
      rw [hflush]
      simp only [Actor.head, hring]
    exact ⟨hA'head.trans hA0head, vpar.trans (hA'head.trans hA0head)⟩

/-- **A stale report changes nothing.** A report from a build on a parent other than the pool's
head leaves the actor as it was: what that build rejected was judged against a state the pool no
longer holds. -/
theorem report_stale_noop (bs : Blocks) (A : Actor) {p : Nat} (hp : p ≠ A.head)
    (rejected : List Nat) : (A.step bs (.report p rejected)).1 = A := by
  simp [Actor.step, hp]

/-- Splitting worker jobs neither loses nor duplicates transactions, even across job boundaries. -/
theorem recheck_batches (xs : List Tx) :
    (Actor.batches xs).flatten = xs ∧
    ∀ b ∈ Actor.batches xs, 0 < b.length ∧ b.length ≤ 100 := by
  induction xs using Actor.batches.induct with
  | case1 => simp [Actor.batches]
  | case2 xs h ih =>
    rw [Actor.batches, dite_eq_right h]
    have := List.length_pos_iff.mpr h
    refine ⟨by simp [ih.1], ?_⟩
    intro b hb
    rcases List.mem_cons.mp hb with rfl | ht
    · simp only [List.length_take]; omega
    · exact ih.2 b ht

/-- **A stale recheck keeps its batch.** A batch a worker checked at a head the pool has left
goes back to the end of the check queue, and nothing else changes: none of its transactions is
lost and none is admitted on a verdict made at another head. -/
theorem rechecked_stale_preserves_inflight (bs : Blocks) (A : Actor) {batch : List Tx}
    {before after : List (List Tx)} (hq : A.inflight = before ++ batch :: after) {atHead : Nat}
    (hh : atHead ≠ A.head) (order : List Nat) :
    (A.step bs (.rechecked atHead before.length order)).1 =
      { A with inflight := before ++ after ++ [batch] } := by
  simp [Actor.step, hq, hh, List.eraseIdx_append_of_length_le]

/-- A check at the current head cannot give a stale admission. -/
theorem admit_current (c : Config) (w : World) (p : Pool) (t : Tx) :
    (admit c w p t false).1 ≠ .stale := by
  unfold admit
  dsimp only
  split <;> simp only [Bool.false_eq_true, ↓reduceIte]
  all_goals repeat first | contradiction | split | simp

/-- A block bound is in range exactly through the last block allowed at either cadence. -/
theorem expiry_window (next last interval : Nat) (h : interval = 2000 ∨ interval = 200) :
    last ≤ next + maxExpiryBlocks interval ↔ (last - next) * interval ≤ 60000 := by
  rcases h with rfl | rfl <;> unfold maxExpiryBlocks <;> omega

/-- Each current recheck hands exactly the successful occurrences to admission. The driver
may observe a different order, but cannot add, drop or reuse a transaction. -/
theorem rechecked_current (bs : Blocks) (A : Actor) {batch : List Tx} {index : Nat}
    (hq : A.inflight[index]? = some batch) (order : List Nat) :
    ∃ ts : List Tx, ts.Perm (batch.filter fun t => (checkTx A.headWorld t).isNone) ∧
      A.step bs (.rechecked A.head index order) =
        ((({ A with inflight := A.inflight.eraseIdx index } : Actor).absorb A.head
          (ts.map (.admit · false))).1.flush, .passed (ts.map (·.hash))) := by
  refine ⟨Actor.checkedBatch A.headWorld batch order, List.mergeSort_perm _ _, ?_⟩
  simp [Actor.step, hq]

/-- Only the transactions with no answer yet consume admissions, one each. -/
theorem mergeVerdicts_length (seq : Nat) (A : Actor) (txs : List Tx) (f : Tx → Option Verdict) :
    let checked := txs.map f
    let passing := (txs.zip checked).filterMap (fun (t, v) => if v.isNone then some t else none)
    (mergeVerdicts checked (Actor.feedAll seq A (passing.map (.admit · false))).2.1).length =
      txs.length := by
  induction txs generalizing A with
  | nil => rfl
  | cons t ts ih =>
    cases hf : f t with
    | some v => simpa [hf, mergeVerdicts] using ih A
    | none =>
      have hn := admit_current A.s.config A.s.world A.s.pool t
      cases ha : (admit A.s.config A.s.world A.s.pool t false).1 <;>
        simp [hf, Actor.feedAll, Actor.feed, State.apply, ha, mergeVerdicts] <;>
        first | exact absurd ha hn
              | simpa [Actor.feed, State.apply] using ih (A.feed seq (.admit t false)).1

/-- **A reachable actor files every eligible transaction, whatever was reported.** Take any actor
reached from `init` by any messages, builds and their reports at this head or earlier ones
included. A pooled transaction that is Parked, in order, behind a Ready lane prefix, and waits
only on conditions, each unmet one a predicate on a state key, has a record in the wake index
filed under one of its unmet predicate conditions. The hypotheses read the pool and the state
now: a build that woke the transaction and found its conditions false leaves no mark that keeps
it out. -/
theorem wake_eligible (bs : Blocks) (hbs : ∀ h b, bs h = some b → b.hash = h) (cfg : Config)
    {start : Block} (hstart : bs start.hash = some start) (ms : List Msg) {A : Actor}
    (hA : A = (Actor.init cfg start).run bs ms) {e : Entry} (he : e ∈ A.s.pool.txs)
    (hready : ready A.s.pool.txs A.s.world e = false)
    (hcont : contiguous A.s.pool.txs A.s.world e = true)
    (hprefix : ∀ u ∈ laneOf A.s.pool.txs e, u.nonce < e.nonce → ready A.s.pool.txs A.s.world u = true)
    (hwaits : waits A.s.pool.txs A.s.world e = ⟨false, false, true⟩)
    (hunmet : ∀ x ∈ live A.s.world e, x.2.2 = false → x.2.1 = .predicate ∧ x.1.key.isState = true) :
    ∃ r ∈ A.wake, r.hash = e.hash ∧ (r.waitsOn, .predicate, false) ∈ live A.s.world e := by
  have hcore := (Actor.run_good hbs ms (Actor.init_good cfg hstart)).1.toCore
  rw [← hA] at hcore
  obtain ⟨c, hc, hl⟩ := wakeable_eligible hready hcont hprefix hwaits hunmet
  obtain ⟨r, hr, h1, h2⟩ := hcore.complete e he c hc
  exact ⟨r, hr, h1, h2 ▸ hl⟩

/-- **One verdict per submitted transaction.** In particular, there is no missing or stale
admission in `mergeVerdicts` when the check and pool share a head. -/
theorem submit_verdicts (bs : Blocks) (A : Actor) (txs : List Tx) :
    ∃ vs, (A.step bs (.submit txs)).2 = .verdicts vs ∧ vs.length = txs.length := by
  simp only [Actor.step]
  generalize hf : A.precheck = f
  have h := mergeVerdicts_length (A.seq + 1) A txs f
  dsimp only at h
  split
  · rename_i he
    simp only [List.isEmpty_iff] at he
    rw [he] at h
    exact ⟨_, rfl, h⟩
  · exact ⟨_, rfl, h⟩

end Mempool
