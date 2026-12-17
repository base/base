import Mempool.Pool.Invariants

/-!
# The pool holds nothing the chain has made impossible

`run_fresh`: in every state reachable from an empty pool, through any inputs and any chain
states (blocks, rewinds, environments), no pooled transaction has a replay slot the chain has
consumed (an account nonce or nonce channel position below the lane's next nonce), and none has
an expired condition. Both would make it impossible to include. One-time ids are not covered:
the pool does not track which ones the chain consumed, the check does.
-/

namespace Mempool

/-- Every pooled transaction can still be included as far as replay slots and expiry go. -/
def Fresh (s : State) : Prop :=
  ∀ e ∈ s.pool.txs, replaySlotConsumed s.world e.tx = false ∧ expiredAt s.world e.tx = false

theorem admit_fresh (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool) :
    ∀ e ∈ (admit c w p t stale).2.1.txs, e ∈ p.txs ∨
      (e.tx = t ∧ replaySlotConsumed w t = false ∧ expiredAt w t = false) := by
  unfold admit
  dsimp only
  split
  · exact fun e he => Or.inl he
  split
  · exact fun e he => Or.inl he
  split
  · exact fun e he => Or.inl he
  rename_i hc
  split
  · exact fun e he => Or.inl he
  rename_i hx
  split
  · exact fun e he => Or.inl he
  split
  · exact fun e he => Or.inl he
  split
  · exact fun e he => Or.inl he
  · intro e he
    rcases List.mem_append.mp he with he | he
    · exact Or.inl (List.mem_filter.mp he).1
    · simp only [List.mem_singleton] at he
      subst he
      exact Or.inr ⟨rfl, by simpa using hc, by simpa using hx⟩

theorem envStage_fresh (old : Env) (w : World) (es : List Entry) :
    ∀ e ∈ (envStage old w es).1, e ∈ es ∧ expiredAt w e.tx = false := by
  intro e he
  simp only [envStage, removeWhere, List.mem_filter] at he
  obtain ⟨⟨hes, hexp⟩, -⟩ := he
  refine ⟨hes, ?_⟩
  cases h : expiredAt w e.tx
  · rfl
  · simp [h] at hexp

theorem step_fresh (old new : World) (ext : Bool) (inc on : List Nat) (es : List Entry) :
    ∀ e ∈ (step old new ext inc on es).1,
      replaySlotConsumed new e.tx = false ∧ expiredAt new e.tx = false := by
  intro e he
  obtain ⟨he, hexp⟩ := envStage_fresh _ _ _ e he
  refine ⟨?_, hexp⟩
  simp only [List.mem_filter] at he
  obtain ⟨⟨_, hcons⟩, -⟩ := he
  cases h : replaySlotConsumed new e.tx
  · rfl
  · simp [h] at hcons

/-- The environment of the next block does not change which replay slots are consumed. -/
theorem replaySlotConsumed_env (w : World) (env : Env) (t : Tx) :
    replaySlotConsumed { w with env } t = replaySlotConsumed w t := by
  unfold replaySlotConsumed LaneKey.nextNonce
  cases t.lane <;> rfl

theorem fresh_of_sub {s s' : State} (h : Fresh s) (hw : s'.world = s.world)
    (hsub : ∀ e ∈ s'.pool.txs, ∃ e' ∈ s.pool.txs, e'.tx = e.tx) : Fresh s' := by
  intro e he
  obtain ⟨e', he', htx⟩ := hsub e he
  rw [hw, ← htx]
  exact h e' he'

theorem settle_sub (s : State) : ∀ e ∈ s.settle.pool.txs, ∃ e' ∈ s.pool.txs, e'.tx = e.tx := by
  intro e he
  simp only [State.settle, List.mem_map] at he
  obtain ⟨e', he', rfl⟩ := he
  exact ⟨e', he', rfl⟩

theorem fresh_settle {s : State} (h : Fresh s) : Fresh s.settle :=
  fresh_of_sub h rfl (settle_sub s)

/-- Every input keeps the pool fresh, whatever the chain state it carries. -/
theorem apply_fresh (s : State) (i : Input) (h : Fresh s) : Fresh (s.apply i).1 := by
  cases i with
  | admit t stale =>
    apply fresh_settle
    intro e he
    rcases admit_fresh s.config s.world s.pool t stale e he with he | ⟨htx, hc, hx⟩
    · exact h e he
    · rw [htx]; exact ⟨hc, hx⟩
  | step w ext inc on =>
    apply fresh_settle
    exact step_fresh _ _ _ _ _ _
  | env env =>
    apply fresh_settle
    intro e he
    obtain ⟨hes, hexp⟩ := envStage_fresh _ _ _ e he
    refine ⟨?_, hexp⟩
    show replaySlotConsumed { s.world with env } e.tx = false
    rw [replaySlotConsumed_env]
    exact (h e hes).1
  | falseWake hash =>
    apply fresh_settle
    refine fresh_of_sub h rfl (fun e he => ?_)
    simp only [State.withTxs, List.mem_map] at he
    obtain ⟨e', he', rfl⟩ := he
    exact ⟨e', he', by split <;> rfl⟩
  | reject hash =>
    apply fresh_settle
    refine fresh_of_sub h rfl (fun e he => ⟨e, ?_, rfl⟩)
    exact (removeWhere_sublist _ _).subset he
  | resync w => intro e he; simp [State.apply] at he

/-- **The pool stays fresh.** From an empty pool, after any sequence of admissions, blocks,
rewinds, environments, false wakes, rejections and resyncs, no pooled transaction has a consumed account
nonce or nonce channel position, and none has an expired condition. -/
theorem run_fresh (c : Config) (w : World) (inputs : List Input) :
    Fresh (inputs.foldl (fun s i => (s.apply i).1) { config := c, world := w }) := by
  suffices ∀ s : State, Fresh s → Fresh (inputs.foldl (fun s i => (s.apply i).1) s) from
    this _ (fun e he => by simp at he)
  induction inputs with
  | nil => exact fun _ h => h
  | cons i rest ih => exact fun s h => ih _ (apply_fresh s i h)

end Mempool
