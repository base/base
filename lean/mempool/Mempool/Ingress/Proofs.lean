import Mempool.Ingress

/-!
# What the ingress guarantees

On the model of `Mempool/Ingress.lean`, over every sequence of submissions, refusals, calls,
answers and timeouts (`Reach`):

- I1 `verdict_once`: a verdict, once given, never changes.
- I2 `verdict_source`: a leader's verdict for a submission is the verdict at its item's place in
  the answer of a replica that may lead, answered as the leader and gave a verdict per item. A
  refusal at the ingress comes from the check alone and touches no replica.
- I3 `shadow_inert`: a replica that may not lead never holds a reply sender, never becomes the
  read target, and its answers give no verdict.
- I4 `no_leader_exact`: a submission with no other verdict is unknown with no leader exactly when
  no replica holds a reply sender for it.
- I5 `bytes_exact`: an outbox counts the bytes of the items not delivered, within its bound.
- I6 `fifo_conservation`: the items an outbox took are delivered in order, each at most once,
  and a submission a replica misses sets its gap flag.
- I7 `gap_never_lost`: a replica that missed something has its gap flag set, or in flight in a
  call started after the miss, and only a successful call that carried the flag clears the debt.
- I8 `read_target`: reads go to a replica that may lead, answered as the leader and has not
  failed since. Other replicas' answers and failures, and its own answers without leading, leave
  the target where it is.
- I9 `split_bounded`: a call carries at most `MAX_BATCH_TXS` items, within `MAX_MESSAGE_BYTES`
  unless it carries a single item.
- L1 `resolve_bound`: a waiting submission resolves within a bounded number of completed calls
  of the replicas holding it, whatever their answers.
- L2 `gap_delivered`: a replica that owes the gap flag owes nothing once its call in flight and
  one more call both succeed.
-/

namespace Mempool

namespace Ingress

open List

/-! ## Lists of items -/

theorem sizes_append : ∀ (a b : List Item), sizes (a ++ b) = sizes a + sizes b
  | [], b => by simp [sizes]
  | it :: a, b => by simp [sizes, sizes_append a b]; omega

theorem takeMore_append : ∀ (bytes count : Nat) (l : List Item),
    (takeMore bytes count l).1 ++ (takeMore bytes count l).2 = l
  | _, _, [] => rfl
  | bytes, count, it :: rest => by
    simp only [takeMore]
    split
    · have := takeMore_append (bytes + 1 + it.size) (count + 1) rest
      simpa using this
    · rfl

theorem split_append (l : List Item) : (split l).1 ++ (split l).2 = l := by
  cases l with
  | nil => rfl
  | cons first rest =>
    have := takeMore_append (CALL_BYTES + first.size) 1 rest
    simpa [split] using this

theorem split_ne_nil {it : Item} {l : List Item} : (split (it :: l)).1 ≠ [] := by
  simp [split]

/-- The bytes of a call carrying `batch`: `CALL_BYTES`, its items, and a comma between two. -/
def callBytes (batch : List Item) : Nat := CALL_BYTES + sizes batch + (batch.length - 1)

theorem takeMore_bounded : ∀ (bytes count : Nat) (l : List Item), count ≤ MAX_BATCH_TXS →
    count + (takeMore bytes count l).1.length ≤ MAX_BATCH_TXS ∧
      ((takeMore bytes count l).1 = [] ∨
        bytes + sizes (takeMore bytes count l).1 + (takeMore bytes count l).1.length ≤
          MAX_MESSAGE_BYTES)
  | _, _, [], h => by simpa [takeMore] using h
  | bytes, count, it :: rest, h => by
    simp only [takeMore]
    split
    · next hc =>
      have ih := takeMore_bounded (bytes + 1 + it.size) (count + 1) rest (by omega)
      refine ⟨by simp; omega, Or.inr ?_⟩
      rcases ih.2 with hb | hb
      · simp [hb, sizes]; omega
      · simp [sizes]; omega
    · simpa using h

/-- I9 `split_bounded`: a batch has at most `MAX_BATCH_TXS` items, and its call stays within
`MAX_MESSAGE_BYTES` unless it is a single item, which is always taken. -/
theorem split_bounded (l : List Item) :
    (split l).1.length ≤ MAX_BATCH_TXS ∧
      ((split l).1.length = 1 ∨ callBytes (split l).1 ≤ MAX_MESSAGE_BYTES) := by
  cases l with
  | nil => simp [split, callBytes, sizes, MAX_BATCH_TXS, CALL_BYTES, MAX_MESSAGE_BYTES]
  | cons first rest =>
    have h := takeMore_bounded (CALL_BYTES + first.size) 1 rest (by simp [MAX_BATCH_TXS])
    refine ⟨by simp [split]; omega, ?_⟩
    rcases h.2 with hb | hb
    · left
      simp [split, hb]
    · right
      simp [split, callBytes, sizes]
      omega

/-! ## The invariant -/

/-- What holds of every replica of a reachable ingress, with `subs` the submissions made. -/
structure RepInv (cap : Nat) (subs : List Nat) (r : Rep) : Prop where
  used : r.used = sizes r.items
  bound : r.used ≤ cap
  fifo : r.done ++ r.items = r.log
  nodup : (r.log.map (·.sub)).Nodup
  logSubs : ∀ it ∈ r.log, it.sub ∈ subs
  reply : ∀ it ∈ r.items, it.reply = r.mayLead
  owedNext : r.owedNext = true → r.gap = true
  owedInflight : r.owedInflight = true → ∃ c, r.inflight = some c ∧ c.gapSent = true

/-- The invariant, but for the submissions waiting with no reply sender left, which `settle`
resolves. -/
structure Pre (s : Ing) : Prop where
  rep : ∀ i, RepInv s.cap s.subs (s.rep i)
  holders : ∀ h i, s.holders h i = s.holds i h
  leader : ∀ i, s.leader = some i → i < s.n ∧ (s.rep i).mayLead = true ∧ (s.rep i).led = true
  fresh : ∀ h, h ∉ s.subs → s.verdict h = none
  noLeader : ∀ h, s.verdict h = some .noLeader → ∀ i, s.holders h i = false

/-- What holds of every reachable ingress. -/
structure Inv (s : Ing) : Prop extends Pre s where
  pending : ∀ h ∈ s.subs, s.verdict h = none → ∃ i, s.holders h i = true

theorem RepInv.mono {cap : Nat} {subs : List Nat} {r : Rep} (hr : RepInv cap subs r) (h : Nat) :
    RepInv cap (h :: subs) r :=
  { hr with logSubs := fun it hit => List.mem_cons_of_mem _ (hr.logSubs it hit) }

theorem RepInv.items_sub {cap : Nat} {subs : List Nat} {r : Rep} (hr : RepInv cap subs r)
    {it : Item} (hit : it ∈ r.items) : it.sub ∈ subs :=
  hr.logSubs it (hr.fifo ▸ List.mem_append_right _ hit)

theorem RepInv.items_nodup {cap : Nat} {subs : List Nat} {r : Rep} (hr : RepInv cap subs r) :
    (r.items.map (·.sub)).Nodup := by
  have h := hr.nodup
  rw [← hr.fifo, List.map_append, List.nodup_append] at h
  exact h.2.1

theorem RepInv.send {cap : Nat} {subs : List Nat} {r : Rep} (hr : RepInv cap subs r) {h size : Nat}
    (hh : h ∉ subs) : RepInv cap (h :: subs) (send cap r ⟨h, size, r.mayLead⟩) := by
  unfold Ingress.send
  split
  · rename_i hfit
    have hlog : h ∉ r.log.map (·.sub) := by
      intro hm
      obtain ⟨it, hit, rfl⟩ := List.mem_map.1 hm
      exact hh (hr.logSubs it hit)
    have hitems : ({ r with outbox := r.outbox ++ [⟨h, size, r.mayLead⟩],
                            used := r.used + size,
                            log := r.log ++ [⟨h, size, r.mayLead⟩] } : Rep).items =
        r.items ++ [⟨h, size, r.mayLead⟩] := by
      simp [Rep.items, Rep.batch]
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, hr.owedNext, hr.owedInflight⟩
    · rw [hitems, sizes_append, ← hr.used]
      simp [sizes]
    · simpa using hfit
    · rw [hitems, ← List.append_assoc, hr.fifo]
    · simp only [List.map_append, List.map_cons, List.map_nil]
      rw [List.nodup_append]
      refine ⟨hr.nodup, by simp, ?_⟩
      intro a ha b hb
      simp at hb
      subst hb
      intro hab
      exact hlog (hab ▸ ha)
    · intro it hit
      simp only [List.mem_append, List.mem_singleton] at hit
      rcases hit with hit | rfl
      · exact List.mem_cons_of_mem _ (hr.logSubs it hit)
      · exact List.mem_cons_self
    · intro it hit
      rw [hitems] at hit
      simp only [List.mem_append, List.mem_singleton] at hit
      rcases hit with hit | rfl
      · exact hr.reply it hit
      · rfl
  · exact { (hr.mono h) with owedNext := fun _ => rfl, reply := hr.reply }

theorem RepInv.start {cap : Nat} {subs : List Nat} {r : Rep} (hr : RepInv cap subs r)
    (hn : r.inflight = none) :
    RepInv cap subs { r with outbox := (split r.outbox).2,
                             inflight := some ⟨(split r.outbox).1, r.gap⟩, gap := false,
                             owedInflight := r.owedNext, owedNext := false } := by
  have hitems : r.items = r.outbox := by simp [Rep.items, Rep.batch, hn]
  have hitems' : ({ r with outbox := (split r.outbox).2,
                           inflight := some ⟨(split r.outbox).1, r.gap⟩, gap := false,
                           owedInflight := r.owedNext, owedNext := false } : Rep).items =
      r.outbox := by
    simp only [Rep.items, Rep.batch]
    exact split_append r.outbox
  refine ⟨?_, ?_, ?_, hr.nodup, hr.logSubs, ?_, (fun h => nomatch h), ?_⟩
  · rw [hitems', ← hitems]; exact hr.used
  · exact hr.bound
  · rw [hitems', ← hitems]; exact hr.fifo
  · intro it hit
    rw [hitems', ← hitems] at hit
    exact hr.reply it hit
  · intro h
    exact ⟨_, rfl, hr.owedNext h⟩

theorem RepInv.items_some {r : Rep} {c : Call} (hc : r.inflight = some c) :
    r.items = c.batch ++ r.outbox := by
  simp [Rep.items, Rep.batch, hc]

theorem RepInv.finish {cap : Nat} {subs : List Nat} {r : Rep} {c : Call} (hr : RepInv cap subs r)
    (hc : r.inflight = some c) (r' : Rep) (hout : r'.outbox = r.outbox)
    (hin : r'.inflight = none) (hused : r'.used = r.used - sizes c.batch)
    (hdone : r'.done = r.done ++ c.batch) (hlog : r'.log = r.log) (hml : r'.mayLead = r.mayLead)
    (hon : r'.owedNext = true → r'.gap = true) (hoi : r'.owedInflight = false) :
    RepInv cap subs r' := by
  have hitems := RepInv.items_some hc
  have hitems' : r'.items = r.outbox := by simp [Rep.items, Rep.batch, hin, hout]
  have hu := hr.used
  rw [hitems, sizes_append] at hu
  refine ⟨?_, ?_, ?_, hlog ▸ hr.nodup, hlog ▸ hr.logSubs, ?_, hon, by simp [hoi]⟩
  · rw [hitems', hused]; omega
  · rw [hused]; have := hr.bound; omega
  · rw [hitems', hdone, hlog, ← hr.fifo, hitems]; simp
  · intro it hit
    rw [hitems'] at hit
    rw [hml]
    exact hr.reply it (hitems ▸ List.mem_append_right _ hit)

/-! ## Each step keeps the invariant -/

namespace Ing

theorem holds_ge {s : Ing} {i h : Nat} (hi : ¬ i < s.n) : s.holds i h = false := by
  simp [holds, hi]

theorem settle_inv {s : Ing} (hs : Pre s) : Inv s.settle := by
  refine ⟨⟨hs.rep, hs.holders, hs.leader, ?_, ?_⟩, ?_⟩
  · intro h hh
    have hh' : h ∉ s.subs := hh
    simp [settle, hs.fresh h hh', hh']
  · intro h hv i
    simp only [settle] at hv ⊢
    split at hv
    · rename_i v hv'
      cases hv
      exact hs.noLeader h hv' i
    · split at hv
      · rename_i hall
        by_cases hi : i < s.n
        · exact hall.2 i hi
        · rw [hs.holders]; exact holds_ge hi
      · cases hv
  · intro h hh hv
    simp only [settle] at hv ⊢
    split at hv
    · cases hv
    · split at hv
      · cases hv
      · rename_i hall
        have : ¬ ∀ j, j < s.n → s.holders h j = false := fun h' => hall ⟨hh, h'⟩
        obtain ⟨j, hj⟩ := Classical.not_forall.1 this
        obtain ⟨_, hj⟩ := Classical.not_imp.1 hj
        exact ⟨j, by simpa using hj⟩

theorem init_inv (n cap : Nat) (mayLead : Nat → Bool) : Inv (init n cap mayLead) := by
  refine ⟨⟨fun i => ?_, ?_, ?_, ?_, ?_⟩, ?_⟩
  · refine ⟨rfl, Nat.zero_le _, rfl, List.nodup_nil, ?_, ?_, ?_, ?_⟩ <;> simp [init, Rep.items, Rep.batch]
  · intro h i; simp [init, holds, Rep.items, Rep.batch]
  · intro i h; simp [init] at h
  · intro h _; rfl
  · intro h hv; simp [init] at hv
  · intro h hh; simp [init] at hh

theorem send_items (cap : Nat) (r : Rep) (it : Item) :
    (send cap r it).items = if r.used + it.size ≤ cap then r.items ++ [it] else r.items := by
  unfold send
  split <;> simp [Rep.items, Rep.batch]

theorem send_mayLead (cap : Nat) (r : Rep) (it : Item) : (send cap r it).mayLead = r.mayLead := by
  unfold send; split <;> rfl

theorem send_led (cap : Nat) (r : Rep) (it : Item) : (send cap r it).led = r.led := by
  unfold send; split <;> rfl

theorem no_item_of_fresh {s : Ing} (hs : Pre s) {h : Nat} (hh : h ∉ s.subs) (j : Nat) :
    (s.rep j).items.any (fun it => it.sub == h && it.reply) = false := by
  rw [List.any_eq_false]
  intro it hit
  have := (hs.rep j).items_sub hit
  have hne : it.sub ≠ h := fun e => hh (e ▸ this)
  simp [hne]

theorem submit_inv {s : Ing} (hs : Inv s) (h size : Nat) : Inv (s.submit h size) := by
  unfold submit
  split
  · exact hs
  rename_i hh
  apply settle_inv
  refine ⟨fun j => ?_, fun h' j => ?_, fun i hi => ?_, fun h' hh' => ?_, fun h' hv i => ?_⟩
  · dsimp only
    split
    · exact (hs.rep j).send hh
    · exact (hs.rep j).mono h
  · simp only [holds]
    by_cases hj : j < s.n
    · simp only [hj, ↓reduceIte, decide_true, Bool.true_and, send_items]
      have hold := hs.holders h' j
      by_cases e : h' = h
      · subst e
        have hno := no_item_of_fresh hs.toPre hh j
        simp only [↓reduceIte, fits]
        split
        · rename_i hfit
          simp [List.any_append, hno, hfit]
        · rename_i hfit
          simp [hno, hfit]
      · simp only [e, ↓reduceIte, hold, holds, hj, decide_true, Bool.true_and]
        split
        · simp [List.any_append, Ne.symm e]
        · rfl
    · simp only [hj, ↓reduceIte, decide_false, Bool.false_and]
      split
      · rfl
      · rw [hs.holders]; exact holds_ge hj
  · obtain ⟨h1, h2, h3⟩ := hs.leader i hi
    refine ⟨h1, ?_, ?_⟩ <;> simp only [h1, ↓reduceIte, send_mayLead, send_led, h2, h3]
  · exact hs.fresh h' (fun m => hh' (List.mem_cons_of_mem _ m))
  · have hv' : s.verdict h' = some .noLeader := hv
    have hm : h' ∈ s.subs := Classical.byContradiction fun hn => by
      rw [hs.fresh h' hn] at hv'
      cases hv'
    have hne : h' ≠ h := fun e => hh (e ▸ hm)
    simp only [hne, ↓reduceIte]
    exact hs.noLeader h' hv' i

theorem refuse_inv {s : Ing} (hs : Inv s) (h : Nat) : Inv (s.refuse h) := by
  unfold refuse
  split
  · exact hs
  rename_i hh
  refine ⟨⟨fun j => (hs.rep j).mono h, hs.holders, hs.leader, fun h' hh' => ?_, fun h' hv i => ?_⟩,
    fun h' hh' hv => ?_⟩
  · have hne : h' ≠ h := fun e => hh' (e ▸ List.mem_cons_self)
    simp only [hne, ↓reduceIte]
    exact hs.fresh h' (fun m => hh' (List.mem_cons_of_mem _ m))
  · simp only at hv
    split at hv
    · cases hv
    · exact hs.noLeader h' hv i
  · simp only at hv
    split at hv
    · cases hv
    · rename_i hne
      rcases List.mem_cons.1 hh' with e | hm
      · exact absurd e hne
      · exact hs.pending h' hm hv

theorem tick_inv {s : Ing} (hs : Inv s) (h : Nat) : Inv (s.tick h) := by
  refine ⟨⟨hs.rep, hs.holders, hs.leader, fun h' hh' => ?_, fun h' hv i => ?_⟩,
    fun h' hh' hv => ?_⟩
  · simp only [tick]
    split
    · rename_i e; exact absurd (e.1 ▸ e.2.1) hh'
    · exact hs.fresh h' hh'
  · simp only [tick] at hv
    split at hv
    · cases hv
    · exact hs.noLeader h' hv i
  · simp only [tick] at hv
    split at hv
    · cases hv
    · exact hs.pending h' hh' hv

theorem setRep_holds (s : Ing) (i : Nat) (r : Rep) (j h : Nat) :
    (s.setRep i r).holds j h =
      if j = i then decide (i < s.n) && r.items.any (fun it => it.sub == h && it.reply)
      else s.holds j h := by
  by_cases e : j = i
  · subst e; simp only [holds, setRep, ↓reduceIte]; rfl
  · simp only [holds, setRep, e, ↓reduceIte]; rfl

theorem start_items {r : Rep} (hn : r.inflight = none) :
    ({ r with outbox := (split r.outbox).2,
              inflight := some ⟨(split r.outbox).1, r.gap⟩, gap := false,
              owedInflight := r.owedNext, owedNext := false } : Rep).items = r.items := by
  simp only [Rep.items, Rep.batch, hn, List.nil_append]
  exact split_append r.outbox

theorem start_inv {s : Ing} (hs : Inv s) (i : Nat) : Inv (s.start i) := by
  unfold start
  split
  · rename_i hi
    split
    · exact hs
    · rename_i hn
      refine ⟨⟨fun j => ?_, fun h j => ?_, fun j hj => ?_, hs.fresh, hs.noLeader⟩, hs.pending⟩
      · simp only [setRep]
        split
        · rename_i e; subst e; exact (hs.rep j).start hn
        · exact hs.rep j
      · show s.holders h j = _
        rw [setRep_holds, start_items hn, hs.holders]
        split
        · rename_i e; subst e; simp [holds, hi]
        · rfl
      · obtain ⟨h1, h2, h3⟩ := hs.leader j hj
        refine ⟨h1, ?_, ?_⟩ <;> simp only [setRep] <;> split <;>
          (try (rename_i e; subst e)) <;> assumption
  · exact hs

theorem pick_mem {h : Nat} : ∀ {b : List Item} {vs : List V} {v : V}, pick h b vs = some v →
    ∃ it ∈ b, it.sub = h ∧ it.reply = true
  | [], _, _, hp => by simp [pick] at hp
  | _ :: _, [], _, hp => by simp [pick] at hp
  | it :: b, w :: vs, v, hp => by
    simp only [pick] at hp
    split at hp
    · rename_i e; exact ⟨it, List.mem_cons_self, e⟩
    · obtain ⟨x, hx, e⟩ := pick_mem hp
      exact ⟨x, List.mem_cons_of_mem _ hx, e⟩

/-- Dropping the batch of replica `i` leaves exactly the reply senders of its outbox. -/
theorem drop_holds {s : Ing} (hs : Pre s) {i : Nat} {c : Call} (hc : (s.rep i).inflight = some c)
    (r' : Rep) (hitems : r'.items = (s.rep i).outbox) (h j : Nat) :
    s.drop i c h j = (s.setRep i r').holds j h := by
  rw [setRep_holds]
  simp only [drop]
  have hold := hs.holders h j
  split
  · rename_i e
    obtain ⟨rfl, hb⟩ := e
    simp only [↓reduceIte, hitems]
    have hnd := (hs.rep j).items_nodup
    rw [RepInv.items_some hc, List.map_append, List.nodup_append] at hnd
    obtain ⟨x, hx, ex⟩ := List.any_eq_true.1 hb
    have hxh : x.sub = h := by simpa using ex
    symm
    rw [Bool.and_eq_false_iff]
    right
    rw [List.any_eq_false]
    intro y hy
    have := hnd.2.2 x.sub (List.mem_map_of_mem hx) y.sub (List.mem_map_of_mem hy)
    simp only [Bool.and_eq_true, beq_iff_eq, not_and]
    intro e
    exact absurd (hxh.trans e.symm) this
  · rename_i e
    rw [hold]
    split
    · rename_i ej
      subst ej
      have hb : c.batch.any (fun it => it.sub == h) = false := by
        simpa using e
      simp only [holds, hitems, RepInv.items_some hc, List.any_append]
      have : c.batch.any (fun it => it.sub == h && it.reply) = false := by
        rw [List.any_eq_false] at hb ⊢
        intro x hx
        simp [hb x hx]
      simp [this]
    · rfl

theorem finish_items (r : Rep) (c : Call) : (r.finish c).items = r.outbox := by
  simp [Rep.finish, Rep.items, Rep.batch]

theorem answered_pre {s : Ing} (hs : Pre s) {i : Nat} (hi : i < s.n) {c : Call}
    (hc : (s.rep i).inflight = some c) (l : Bool) (vs : List V) : Pre (s.answered i c l vs) := by
  have hrep : ∀ j, RepInv s.cap s.subs
      ((s.setRep i { (s.rep i).finish c with
          led := (s.rep i).led || ((s.rep i).mayLead && l),
          owedNext := (s.rep i).owedNext || ((s.rep i).owedInflight && !c.gapSent),
          owedInflight := false }).rep j) := by
    intro j
    simp only [setRep]
    split
    · rename_i e; subst e
      refine (hs.rep j).finish hc _ rfl rfl rfl rfl rfl rfl ?_ rfl
      intro ho
      simp only [Rep.finish, Bool.or_eq_true, Bool.and_eq_true, Bool.not_eq_true'] at ho ⊢
      rcases ho with ho | ⟨ho, hg⟩
      · exact (hs.rep j).owedNext ho
      · obtain ⟨c', hc', hg'⟩ := (hs.rep j).owedInflight ho
        rw [hc] at hc'
        cases hc'
        rw [hg] at hg'
        cases hg'
    · exact hs.rep j
  have hhold : ∀ h j, s.drop i c h j = (s.setRep i { (s.rep i).finish c with
          led := (s.rep i).led || ((s.rep i).mayLead && l),
          owedNext := (s.rep i).owedNext || ((s.rep i).owedInflight && !c.gapSent),
          owedInflight := false }).holds j h :=
    drop_holds hs hc _ (finish_items _ c)
  unfold answered
  dsimp only
  split
  · rename_i hl
    have hml : (s.rep i).mayLead = true := by simp_all
    refine ⟨hrep, hhold, fun j hj => ?_, fun h hh => ?_, fun h hv j => ?_⟩
    · cases hj
      exact ⟨hi, by simp [setRep, Rep.finish, hml], by simp [setRep, Rep.finish, hl]⟩
    · simp only [hs.fresh h hh]
      cases hp : pick h c.batch vs with
      | none => rfl
      | some v =>
        obtain ⟨it, hit, rfl, _⟩ := pick_mem hp
        exact absurd ((hs.rep i).items_sub (RepInv.items_some hc ▸ List.mem_append_left _ hit)) hh
    · simp only at hv
      split at hv
      · rename_i v hv'
        cases hv
        simp only [drop]
        split
        · rfl
        · exact hs.noLeader h hv' j
      · cases hp : pick h c.batch vs <;> simp [hp] at hv
  · refine ⟨hrep, hhold, fun j hj => ?_, hs.fresh, fun h hv j => ?_⟩
    · obtain ⟨h1, h2, h3⟩ := hs.leader j hj
      refine ⟨h1, ?_, ?_⟩
      · simp only [setRep]; split
        · rename_i e; subst e; simpa [Rep.finish] using h2
        · exact h2
      · simp only [setRep]; split
        · rename_i e; subst e; simp [h3]
        · exact h3
    · simp only [drop]
      split
      · rfl
      · exact hs.noLeader h hv j

theorem failed_pre {s : Ing} (hs : Pre s) {i : Nat} {c : Call}
    (hc : (s.rep i).inflight = some c) : Pre (s.failed i c) := by
  unfold failed
  dsimp only
  refine ⟨fun j => ?_, drop_holds hs hc _ (finish_items _ c), fun j hj => ?_, hs.fresh,
    fun h hv j => ?_⟩
  · simp only [setRep]
    split
    · rename_i e; subst e
      refine (hs.rep j).finish hc _ rfl rfl rfl rfl rfl rfl ?_ rfl
      intro ho
      simp only [Bool.or_eq_true] at ho ⊢
      rcases ho with (ho | ho) | ho
      · exact Or.inl ((hs.rep j).owedNext ho)
      · obtain ⟨c', hc', hg'⟩ := (hs.rep j).owedInflight ho
        rw [hc] at hc'
        cases hc'
        exact Or.inr (Or.inl hg')
      · exact Or.inr (Or.inr ho)
    · exact hs.rep j
  · simp only at hj
    split at hj
    · cases hj
    · rename_i hne
      obtain ⟨h1, h2, h3⟩ := hs.leader j hj
      have : j ≠ i := fun e => hne (e ▸ hj)
      simp only [setRep, this, ↓reduceIte]
      exact ⟨h1, h2, h3⟩
  · simp only [drop]
    split
    · rfl
    · exact hs.noLeader h hv j

theorem reply_inv {s : Ing} (hs : Inv s) (i : Nat) (a : Answer) : Inv (s.reply i a) := by
  unfold reply
  split
  · rename_i hi
    split
    · exact hs
    · rename_i c hc
      apply settle_inv
      split
      · split
        · exact answered_pre hs.toPre hi hc _ _
        · exact failed_pre hs.toPre hc
      · exact failed_pre hs.toPre hc
  · exact hs

theorem step_inv {s : Ing} (hs : Inv s) : ∀ op, Inv (s.step op)
  | .submit h size => submit_inv hs h size
  | .refuse h => refuse_inv hs h
  | .start i => start_inv hs i
  | .reply i a => reply_inv hs i a
  | .tick h => tick_inv hs h

end Ing

theorem Reach.inv {s : Ing} (h : Reach s) : Inv s := by
  induction h with
  | init n cap mayLead => exact Ing.init_inv n cap mayLead
  | step op _ ih => exact Ing.step_inv ih op

/-! ## Verdicts -/

namespace Ing

theorem settle_some {s : Ing} {h : Nat} {v : Res} (hv : s.verdict h = some v) :
    s.settle.verdict h = some v := by
  simp [settle, hv]

theorem pick_spec {h : Nat} : ∀ {b : List Item} {vs : List V} {v : V}, pick h b vs = some v →
    ∃ (k : Nat) (it : Item), b[k]? = some it ∧ it.sub = h ∧ it.reply = true ∧ vs[k]? = some v
  | [], _, _, hp => by simp [pick] at hp
  | _ :: _, [], _, hp => by simp [pick] at hp
  | it :: b, w :: vs, v, hp => by
    simp only [pick] at hp
    split at hp
    · rename_i e
      cases hp
      exact ⟨0, it, rfl, e.1, e.2, rfl⟩
    · obtain ⟨k, x, hx, e⟩ := pick_spec hp
      exact ⟨k + 1, x, by simpa using hx, by simpa using e⟩

/-- Replica `i`'s answer `a` to its call `c`, before `settle`. -/
def after (s : Ing) (i : Nat) (c : Call) : Answer → Ing
  | .ok l vs => if vs.length = c.batch.length then s.answered i c l vs else s.failed i c
  | .fail => s.failed i c

/-- Whether answer `a` to call `c` comes from a leader: as many verdicts as items, from a
replica that may lead and answers as the leader. -/
def leadsWith (r : Rep) (c : Call) : Answer → Bool
  | .ok l vs => decide (vs.length = c.batch.length) && r.mayLead && l
  | .fail => false

theorem reply_eq {s : Ing} {i : Nat} {c : Call} (hi : i < s.n) (hc : (s.rep i).inflight = some c)
    (a : Answer) : s.reply i a = (s.after i c a).settle := by
  unfold reply
  simp only [hi, ↓reduceIte, hc]
  cases a <;> rfl

theorem after_verdict (s : Ing) (i : Nat) (c : Call) (a : Answer) (h : Nat) :
    (s.after i c a).verdict h =
      if leadsWith (s.rep i) c a then
        match s.verdict h with
        | some v => some v
        | none => match a with
          | .ok _ vs => (pick h c.batch vs).map .wire
          | .fail => none
      else s.verdict h := by
  cases a with
  | fail => simp [after, leadsWith, failed, setRep]
  | ok l vs =>
    by_cases hlen : vs.length = c.batch.length
    · simp only [after, leadsWith, hlen, ↓reduceIte, decide_true, Bool.true_and, answered]
      by_cases hl : (s.rep i).mayLead && l
      · simp only [hl, ↓reduceIte]
        cases s.verdict h <;> rfl
      · simp only [hl, ↓reduceIte, Bool.false_eq_true]; rfl
    · simp [after, leadsWith, hlen, failed, setRep]

end Ing

open Ing

/-- I1: a verdict, once given, never changes, so a submission resolves at most once. -/
theorem verdict_once {s : Ing} (hs : Reach s) {h : Nat} {v : Res} (hv : s.verdict h = some v)
    (op : Op) : (s.step op).verdict h = some v := by
  have hi := hs.inv
  cases op with
  | submit h' size =>
    simp only [step, submit]
    split
    · exact hv
    · exact settle_some hv
  | refuse h' =>
    simp only [step, refuse]
    split
    · exact hv
    · rename_i hn
      have hne : h ≠ h' := by
        intro e; subst e
        rw [hi.fresh h hn] at hv
        cases hv
      simp [hne, hv]
  | start i =>
    simp only [step, start]
    split
    · split
      · exact hv
      · exact hv
    · exact hv
  | reply i a =>
    simp only [step]
    by_cases hi' : i < s.n
    · cases hc : (s.rep i).inflight with
      | none => simp [reply, hi', hc, hv]
      | some c =>
        rw [reply_eq hi' hc]
        apply settle_some
        rw [after_verdict, hv]
        split <;> rfl
    · simp [reply, hi', hv]
  | tick h' =>
    simp only [step, tick]
    split
    · rename_i e
      rw [← e.1, hv] at e
      cases e.2.2
    · exact hv

/-- I2: a leader's verdict for `h` is the verdict, at the place of `h`'s item, of a call's
answer by a replica that may lead and answered as the leader, with a verdict for each item of
the batch. A refusal at the ingress comes only from the check and touches no replica. -/
theorem verdict_source (s : Ing) (op : Op) {h : Nat} (hn : s.verdict h = none) :
    (∀ v, (s.step op).verdict h = some (.wire v) →
      ∃ i c vs, op = .reply i (.ok true vs) ∧ i < s.n ∧ (s.rep i).mayLead = true ∧
        (s.rep i).inflight = some c ∧ vs.length = c.batch.length ∧
        ∃ (k : Nat) (it : Item), c.batch[k]? = some it ∧ it.sub = h ∧ it.reply = true ∧ vs[k]? = some v) ∧
    ((s.step op).verdict h = some .refusedAtIngress → op = .refuse h ∧ (s.step op).rep = s.rep) := by
  have settle_none : ∀ {t : Ing} {r : Res}, t.verdict h = none → t.settle.verdict h = some r →
      r = .noLeader := by
    intro t r ht hr
    simp only [settle, ht] at hr
    split at hr <;> cases hr
    rfl
  cases op with
  | submit h' size =>
    simp only [step, submit]
    split
    · simp [hn]
    · rename_i hh
      have hn' : ({ s with
          rep := fun j => if j < s.n then send s.cap (s.rep j) ⟨h', size, (s.rep j).mayLead⟩
            else s.rep j
          subs := h' :: s.subs
          holders := fun h'' j => if h'' = h' then decide (j < s.n) && (s.rep j).mayLead &&
            s.fits j size else s.holders h'' j } : Ing).verdict h = none := hn
      constructor
      · intro v hv; cases settle_none hn' hv
      · intro hv; cases settle_none hn' hv
  | refuse h' =>
    simp only [step, refuse]
    split
    · simp [hn]
    · by_cases e : h = h'
      · subst e; simp
      · simp [e, hn]
  | start i =>
    simp only [step, start]
    split
    · split <;> simp [setRep, hn]
    · simp [hn]
  | reply i a =>
    simp only [step]
    by_cases hi : i < s.n
    · cases hc : (s.rep i).inflight with
      | none => simp [reply, hi, hc, hn]
      | some c =>
        rw [reply_eq hi hc]
        have hv' : ∀ r, (s.after i c a).settle.verdict h = some r → r ≠ .noLeader →
            leadsWith (s.rep i) c a = true ∧ ∃ vs w, a = .ok true vs ∧
              pick h c.batch vs = some w ∧ r = .wire w := by
          intro r hr hne
          have hr' := hr
          simp only [settle] at hr'
          rw [after_verdict, hn] at hr'
          by_cases hl : leadsWith (s.rep i) c a = true
          · simp only [hl, ↓reduceIte] at hr'
            cases a with
            | fail => simp [leadsWith] at hl
            | ok l vs =>
              have hl' : (vs.length = c.batch.length ∧ (s.rep i).mayLead = true) ∧ l = true := by
                simpa [leadsWith] using hl
              obtain ⟨_, rfl⟩ := hl'
              simp only at hr'
              cases hp : pick h c.batch vs with
              | none =>
                simp only [hp, Option.map_none] at hr'
                split at hr' <;> cases hr'
                exact absurd rfl hne
              | some w =>
                simp only [hp, Option.map_some] at hr'
                cases hr'
                exact ⟨hl, vs, w, rfl, hp, rfl⟩
          · have hl2 : leadsWith (s.rep i) c a = false := by simpa using hl
            simp only [hl2, Bool.false_eq_true, ↓reduceIte] at hr'
            split at hr' <;> cases hr'
            exact absurd rfl hne
        constructor
        · intro v hv
          obtain ⟨hl, vs, w, rfl, hp, e⟩ := hv' _ hv (by simp)
          cases e
          have hlen : vs.length = c.batch.length ∧ (s.rep i).mayLead = true := by
            simpa [leadsWith] using hl
          obtain ⟨k, it, hk, e⟩ := pick_spec hp
          exact ⟨i, c, vs, rfl, hi, hlen.2, hc, hlen.1, k, it, hk, e⟩
        · intro hv
          obtain ⟨_, _, _, _, _, e⟩ := hv' _ hv (by simp)
          cases e
    · simp [reply, hi, hn]
  | tick h' =>
    simp only [step, tick]
    constructor
    · intro v hv; split at hv
      · cases hv
      · rw [hn] at hv; cases hv
    · intro hv; split at hv
      · cases hv
      · rw [hn] at hv; cases hv

namespace Ing

theorem after_n (s : Ing) (i : Nat) (c : Call) (a : Answer) : (s.after i c a).n = s.n := by
  cases a with
  | fail => rfl
  | ok l vs => simp only [after]; split <;> (try simp only [answered]; try split) <;> rfl

theorem after_subs (s : Ing) (i : Nat) (c : Call) (a : Answer) :
    (s.after i c a).subs = s.subs := by
  cases a with
  | fail => rfl
  | ok l vs => simp only [after]; split <;> (try simp only [answered]; try split) <;> rfl

theorem after_holders (s : Ing) (i : Nat) (c : Call) (a : Answer) :
    (s.after i c a).holders = s.drop i c := by
  cases a with
  | fail => rfl
  | ok l vs => simp only [after]; split <;> (try simp only [answered]; try split) <;> rfl

theorem after_rep_ne (s : Ing) {i j : Nat} (c : Call) (a : Answer) (hj : j ≠ i) :
    (s.after i c a).rep j = s.rep j := by
  cases a with
  | fail => simp [after, failed, setRep, hj]
  | ok l vs =>
    simp only [after]
    split
    · simp only [answered]; split <;> simp [setRep, hj]
    · simp [failed, setRep, hj]

/-- Whether answer `a` is a success: as many verdicts as the batch `c` has items. -/
def accepted (c : Call) : Answer → Bool
  | .ok _ vs => decide (vs.length = c.batch.length)
  | .fail => false

theorem after_leader (s : Ing) (i : Nat) (c : Call) (a : Answer) :
    (s.after i c a).leader =
      if leadsWith (s.rep i) c a then some i
      else if accepted c a then s.leader
      else if s.leader = some i then none else s.leader := by
  cases a with
  | fail => simp [after, leadsWith, accepted, failed, setRep]
  | ok l vs =>
    by_cases hlen : vs.length = c.batch.length
    · simp only [after, hlen, ↓reduceIte, leadsWith, accepted, decide_true, Bool.true_and,
        answered]
      split <;> rfl
    · simp [after, hlen, leadsWith, accepted, failed, setRep]

theorem after_rep_i (s : Ing) (i : Nat) (c : Call) (a : Answer) :
    (s.after i c a).rep i =
      if accepted c a then
        { (s.rep i).finish c with
          led := (s.rep i).led || leadsWith (s.rep i) c a,
          owedNext := (s.rep i).owedNext || ((s.rep i).owedInflight && !c.gapSent),
          owedInflight := false }
      else
        { (s.rep i).finish c with
          gap := (s.rep i).gap || (c.gapSent || !c.batch.isEmpty), led := false,
          owedNext := (s.rep i).owedNext || (s.rep i).owedInflight || !c.batch.isEmpty,
          owedInflight := false } := by
  cases a with
  | fail => simp [after, accepted, failed, setRep]
  | ok l vs =>
    by_cases hlen : vs.length = c.batch.length
    · simp only [after, hlen, ↓reduceIte, accepted, leadsWith, decide_true, Bool.true_and,
        answered]
      split <;> simp [setRep]
    · simp [after, hlen, accepted, failed, setRep]

end Ing

/-! ## The other replicas, the outbox bytes and the gap flag -/

/-- I3: a replica that may not lead never holds a reply sender, is never the read target, and
its answers, whatever they are, give no verdict. -/
theorem shadow_inert {s : Ing} (hs : Reach s) {i : Nat} (hml : (s.rep i).mayLead = false) :
    (∀ it ∈ (s.rep i).items, it.reply = false) ∧ (∀ h, s.holders h i = false) ∧
    s.leader ≠ some i ∧ ∀ a, (s.step (.reply i a)).verdict = s.verdict := by
  have hi := hs.inv
  have hitems : ∀ it ∈ (s.rep i).items, it.reply = false := fun it hit =>
    ((hi.rep i).reply it hit).trans hml
  have hhold : ∀ h, s.holders h i = false := by
    intro h
    rw [hi.holders, holds, Bool.and_eq_false_iff]
    right
    rw [List.any_eq_false]
    intro it hit
    simp [hitems it hit]
  refine ⟨hitems, hhold, fun e => ?_, fun a => ?_⟩
  · have := (hi.leader i e).2.1
    rw [hml] at this
    cases this
  · simp only [step]
    by_cases hin : i < s.n
    · cases hc : (s.rep i).inflight with
      | none => simp [reply, hin, hc]
      | some c =>
        rw [reply_eq hin hc]
        have hl : leadsWith (s.rep i) c a = false := by
          cases a <;> simp [leadsWith, hml]
        funext h
        simp only [settle]
        rw [after_verdict, hl]
        simp only [Bool.false_eq_true, ↓reduceIte]
        cases hv : s.verdict h with
        | some v => rfl
        | none =>
          simp only
          rw [after_subs, after_n, after_holders]
          split
          · rename_i hall
            obtain ⟨j, hj⟩ := hi.pending h hall.1 hv
            have hji : j ≠ i := fun e => by rw [e, hhold] at hj; cases hj
            have hjn : j < s.n := by
              rw [hi.holders] at hj
              simp only [holds, Bool.and_eq_true, decide_eq_true_eq] at hj
              exact hj.1
            have := hall.2 j hjn
            simp only [Ing.drop, hji, false_and, ↓reduceIte] at this
            rw [hj] at this
            cases this
          · rfl
    · simp [reply, hin]

/-- I4: a submission that got no other verdict is unknown with no leader exactly when no replica
holds a reply sender for it any more: each replica that may lead let it go, as its outbox was
full, its call failed, or it answered without leading. -/
theorem no_leader_exact {s : Ing} (hs : Reach s) {h : Nat} (hh : h ∈ s.subs)
    (hv : s.verdict h = none ∨ s.verdict h = some .noLeader) :
    s.verdict h = some .noLeader ↔ ∀ i, s.holds i h = false := by
  have hi := hs.inv
  constructor
  · intro e i
    rw [← hi.holders]
    exact hi.noLeader h e i
  · intro hall
    rcases hv with hv | hv
    · obtain ⟨i, hi'⟩ := hi.pending h hh hv
      rw [hi.holders, hall i] at hi'
      cases hi'
    · exact hv

/-- I5: the bytes a replica's outbox counts are those of the items it has not delivered, in its
outbox or in flight, and never more than its bound. -/
theorem bytes_exact {s : Ing} (hs : Reach s) (i : Nat) :
    (s.rep i).used = sizes (s.rep i).items ∧ (s.rep i).used ≤ s.cap :=
  ⟨(hs.inv.rep i).used, (hs.inv.rep i).bound⟩

/-- I6: every item a replica's outbox took is delivered in order, at most once: the items whose
call ended, the batch in flight and the outbox are, in this order, the items it took, each
submission at most once. A submission either goes at the end of an outbox, or the replica misses
it and its gap flag is set. -/
theorem fifo_conservation {s : Ing} (hs : Reach s) (i : Nat) :
    (s.rep i).done ++ (s.rep i).batch ++ (s.rep i).outbox = (s.rep i).log ∧
    ((s.rep i).log.map (·.sub)).Nodup ∧
    ∀ h size, h ∉ s.subs → i < s.n →
      let r := s.rep i
      let r' := (s.step (.submit h size)).rep i
      (r'.log = r.log ++ [⟨h, size, r.mayLead⟩] ∧ r'.outbox = r.outbox ++ [⟨h, size, r.mayLead⟩])
      ∨ (r'.log = r.log ∧ r'.outbox = r.outbox ∧ r'.gap = true) := by
  refine ⟨?_, (hs.inv.rep i).nodup, fun h size hh hin => ?_⟩
  · rw [List.append_assoc]; exact (hs.inv.rep i).fifo
  · simp only [step, submit, hh, ↓reduceIte, settle, hin]
    unfold send
    split
    · exact Or.inl ⟨rfl, rfl⟩
    · exact Or.inr ⟨rfl, rfl, rfl⟩

/-- I7: a replica that missed something (`owed`) has its gap flag set, or has the flag in
flight in the call that started after the miss. A full outbox and a failed call that carried a
batch make a replica owe the flag, and only an answer with a verdict per item to a call that
carried the flag clears what it owes. -/
theorem gap_never_lost {s : Ing} (hs : Reach s) (i : Nat) :
    ((s.rep i).owedNext = true → (s.rep i).gap = true) ∧
    ((s.rep i).owedInflight = true → ∃ c, (s.rep i).inflight = some c ∧ c.gapSent = true) ∧
    ((s.rep i).owed = true → (s.rep i).gap = true ∨
      ∃ c, (s.rep i).inflight = some c ∧ c.gapSent = true) ∧
    (∀ op, (s.rep i).owed = true → ((s.step op).rep i).owed = false →
      ∃ c l vs, op = .reply i (.ok l vs) ∧ (s.rep i).inflight = some c ∧
        vs.length = c.batch.length ∧ c.gapSent = true) := by
  have hi := hs.inv
  have hr := hi.rep i
  refine ⟨hr.owedNext, hr.owedInflight, fun ho => ?_, fun op ho ho' => ?_⟩
  · simp only [Rep.owed, Bool.or_eq_true] at ho
    rcases ho with ho | ho
    · exact Or.inl (hr.owedNext ho)
    · exact Or.inr (hr.owedInflight ho)
  · cases op with
    | submit h size =>
      simp only [step, submit] at ho'
      split at ho'
      · rw [ho] at ho'; cases ho'
      · simp only [settle] at ho'
        split at ho'
        · unfold send at ho'
          split at ho' <;> simp_all [Rep.owed]
        · rw [ho] at ho'; cases ho'
    | refuse h =>
      simp only [step, refuse] at ho'
      split at ho' <;> (rw [ho] at ho'; cases ho')
    | tick h =>
      simp only [step, tick] at ho'
      rw [ho] at ho'; cases ho'
    | start j =>
      simp only [step, start] at ho'
      split at ho'
      · split at ho'
        · rw [ho] at ho'; cases ho'
        · rename_i hn
          simp only [setRep] at ho'
          split at ho'
          · rename_i e
            subst e
            have hoi : (s.rep i).owedInflight = false := by
              cases hoi : (s.rep i).owedInflight
              · rfl
              · obtain ⟨c, hc, _⟩ := hr.owedInflight hoi
                rw [hn] at hc; cases hc
            simp only [Rep.owed, hoi, Bool.or_false] at ho
            simp [Rep.owed, ho] at ho'
          · rw [ho] at ho'; cases ho'
      · rw [ho] at ho'; cases ho'
    | reply j a =>
      simp only [step] at ho'
      by_cases hjn : j < s.n
      · cases hc : (s.rep j).inflight with
        | none => simp only [reply, hjn, hc, ↓reduceIte] at ho'; rw [ho] at ho'; cases ho'
        | some c =>
          rw [reply_eq hjn hc] at ho'
          simp only [settle] at ho'
          by_cases e : i = j
          · subst e
            rw [after_rep_i] at ho'
            split at ho'
            · rename_i hacc
              cases a with
              | fail => simp [accepted] at hacc
              | ok l vs =>
                have hoi : (s.rep i).owedInflight = true := by
                  cases hon : (s.rep i).owedNext <;> cases hoi : (s.rep i).owedInflight <;>
                    simp_all [Rep.owed]
                obtain ⟨c', hc', hg⟩ := hr.owedInflight hoi
                rw [hc] at hc'
                cases hc'
                exact ⟨c, l, vs, rfl, hc, by simpa [accepted] using hacc, hg⟩
            · simp only [Rep.owed, Bool.or_eq_false_iff] at ho' ho
              simp only [Bool.or_eq_true] at ho
              rcases ho with ho | ho
              · rw [ho] at ho'; simp at ho'
              · rw [ho] at ho'; simp at ho'
          · rw [after_rep_ne s c a e, ho] at ho'; cases ho'
      · simp only [reply, hjn, ↓reduceIte] at ho'; rw [ho] at ho'; cases ho'

/-! ## The read target -/

/-- I8: reads go to a replica that may lead, answered as the leader, and had no failed call
since. The target stays while other replicas answer without leading or fail, and while it
answers without leading itself: only a leader's answer moves it, and only its own failure clears
it. -/
theorem read_target {s : Ing} (hs : Reach s) :
    (∀ i, s.read = some i → i < s.n ∧ (s.rep i).mayLead = true ∧ (s.rep i).led = true) ∧
    (∀ j c a, (s.rep j).inflight = some c → j < s.n → leadsWith (s.rep j) c a = true →
      (s.step (.reply j a)).read = some j) ∧
    (∀ j c a, (s.rep j).inflight = some c → leadsWith (s.rep j) c a = false →
      accepted c a = true → (s.step (.reply j a)).read = s.read) ∧
    (∀ j c a, (s.rep j).inflight = some c → accepted c a = false → s.read ≠ some j →
      (s.step (.reply j a)).read = s.read) ∧
    (∀ j c a, (s.rep j).inflight = some c → j < s.n → accepted c a = false →
      s.read = some j → (s.step (.reply j a)).read = none) ∧
    (∀ op, (∀ j a, op ≠ .reply j a) → (s.step op).read = s.read) := by
  have hreply : ∀ j c a, (s.rep j).inflight = some c → j < s.n →
      (s.step (.reply j a)).read = (s.after j c a).leader := by
    intro j c a hc hj
    simp only [step, Ing.read, reply_eq hj hc]
    rfl
  refine ⟨hs.inv.leader, fun j c a hc hj hl => ?_, fun j c a hc hl hacc => ?_,
    fun j c a hc hacc hne => ?_, fun j c a hc hj hacc he => ?_, fun op hop => ?_⟩
  · rw [hreply j c a hc hj, after_leader, hl]; rfl
  · by_cases hj : j < s.n
    · rw [hreply j c a hc hj, after_leader, hl, hacc]; rfl
    · simp [step, reply, hj]
  · by_cases hj : j < s.n
    · rw [hreply j c a hc hj, after_leader]
      have hl : leadsWith (s.rep j) c a = false := by
        cases a <;> simp_all [leadsWith, accepted]
      simp only [hl, hacc, Bool.false_eq_true, ↓reduceIte]
      split
      · rename_i e; exact absurd e hne
      · rfl
    · simp [step, reply, hj]
  · rw [hreply j c a hc hj, after_leader]
    have hl : leadsWith (s.rep j) c a = false := by
      cases a <;> simp_all [leadsWith, accepted]
    simp only [hl, hacc, Bool.false_eq_true, ↓reduceIte]
    simp only [Ing.read] at he
    simp [he]
  · cases op with
    | submit h size => simp only [step, submit]; split <;> rfl
    | refuse h => simp only [step, refuse]; split <;> rfl
    | start i => simp only [step, start]; split <;> (try split) <;> rfl
    | tick h => rfl
    | reply j a => exact absurd rfl (hop j a)

/-! ## Bounded liveness -/

namespace Ing

/-- Replica `i`'s call in flight, if any, answered with a verdict per item (`f`) and the leader
bit `l`. -/
def finishOk (s : Ing) (i : Nat) (l : Bool) (f : Item → V) : Ing :=
  match (s.rep i).inflight with
  | none => s
  | some c => s.reply i (.ok l (c.batch.map f))

theorem finishOk_reach {s : Ing} (hs : Reach s) (i : Nat) (l : Bool) (f : Item → V) :
    Reach (s.finishOk i l f) := by
  unfold finishOk
  split
  · exact hs
  · exact Reach.step (.reply i (.ok l _)) hs

theorem finishOk_n (s : Ing) (i : Nat) (l : Bool) (f : Item → V) :
    (s.finishOk i l f).n = s.n := by
  unfold finishOk
  split
  · rfl
  · rename_i c hc
    by_cases hi : i < s.n
    · rw [reply_eq hi hc]; exact after_n _ _ _ _
    · simp [reply, hi]

theorem finishOk_idle {s : Ing} (hi : i < s.n) (l : Bool) (f : Item → V) :
    ((s.finishOk i l f).rep i).inflight = none := by
  unfold finishOk
  split
  · assumption
  · rename_i c hc
    rw [reply_eq hi hc]
    simp only [settle]
    rw [after_rep_i]
    split <;> rfl

end Ing

/-- L2: a replica that owes the gap flag owes it no more once its call in flight, if any, and one
more call (a ping when its outbox is empty) both got an answer with a verdict per item, with no
other step in between, so no new miss. -/
theorem gap_delivered {s : Ing} (hs : Reach s) {i : Nat} (hi : i < s.n) (l₁ l₂ : Bool)
    (f₁ f₂ : Item → V) :
    ((((s.finishOk i l₁ f₁).start i).finishOk i l₂ f₂).rep i).owed = false := by
  have hs1 := finishOk_reach hs i l₁ f₁
  have hidle := finishOk_idle (s := s) hi l₁ f₁
  have hn1 := finishOk_n s i l₁ f₁
  generalize s.finishOk i l₁ f₁ = s1 at hs1 hidle hn1
  have hr1 := hs1.inv.rep i
  have hi1 : i < s1.n := hn1 ▸ hi
  have hoi : (s1.rep i).owedInflight = false := by
    cases hoi : (s1.rep i).owedInflight
    · rfl
    · obtain ⟨c, hc, _⟩ := hr1.owedInflight hoi
      rw [hidle] at hc; cases hc
  have hstart : (s1.start i).rep i = { s1.rep i with
      outbox := (split (s1.rep i).outbox).2,
      inflight := some ⟨(split (s1.rep i).outbox).1, (s1.rep i).gap⟩, gap := false,
      owedInflight := (s1.rep i).owedNext, owedNext := false } := by
    simp [Ing.start, hi1, hidle, Ing.setRep]
  have hn2 : (s1.start i).n = s1.n := by
    simp only [Ing.start, hi1, ↓reduceIte, hidle]; rfl
  unfold Ing.finishOk
  rw [hstart]
  simp only
  rw [reply_eq (hn2 ▸ hi1) (by rw [hstart])]
  simp only [settle]
  rw [after_rep_i, hstart]
  simp only [accepted, List.length_map, decide_true, ↓reduceIte, Rep.owed, Bool.false_or,
    Bool.or_false]
  cases hon : (s1.rep i).owedNext
  · rfl
  · simp [hr1.owedNext hon]
/-- The place of submission `h`'s first item in a list, its length if none. -/
def idx (h : Nat) : List Item → Nat
  | [] => 0
  | it :: l => if it.sub = h then 0 else idx h l + 1

theorem idx_append_right {h : Nat} : ∀ {a : List Item} (b : List Item),
    a.any (fun it => it.sub == h) = true → idx h (a ++ b) = idx h a
  | [], _, ha => by simp at ha
  | it :: a, b, ha => by
    simp only [List.cons_append, idx]
    split
    · rfl
    · rename_i e
      have : a.any (fun it => it.sub == h) = true := by simpa [e] using ha
      rw [idx_append_right b this]

theorem idx_append_left {h : Nat} : ∀ {a : List Item} (b : List Item),
    a.any (fun it => it.sub == h) = false → idx h (a ++ b) = a.length + idx h b
  | [], _, _ => by simp
  | it :: a, b, ha => by
    have e : it.sub ≠ h := by
      intro e; simp [e] at ha
    have ha' : a.any (fun it => it.sub == h) = false := by simpa [e] using ha
    simp only [List.cons_append, idx, e, ↓reduceIte, List.length_cons, idx_append_left b ha']
    omega

/-- The calls a replica completes at most before it lets submission `h` go, with `batch` in
flight (when `busy`) and then `outbox`: the call carrying it, or the call in flight and then one
per item ahead of it, as each call takes at least one item. Zero when the replica holds no reply
sender of `h`. -/
def termOf (batch outbox : List Item) (busy : Bool) (h : Nat) : Nat :=
  if (batch ++ outbox).any (fun it => it.sub == h && it.reply) then
    if batch.any (fun it => it.sub == h) then 1
    else (if busy then 1 else 0) + idx h outbox + 1
  else 0

def Rep.term (r : Rep) (h : Nat) : Nat := termOf r.batch r.outbox r.inflight.isSome h

def sumTo (f : Nat → Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => sumTo f n + f n

/-- The calls the replicas holding submission `h` complete at most before it resolves. -/
def Ing.calls (s : Ing) (h : Nat) : Nat := sumTo (fun i => (s.rep i).term h) s.n

theorem sumTo_le {f g : Nat → Nat} : ∀ {n : Nat}, (∀ i, i < n → f i ≤ g i) →
    sumTo f n ≤ sumTo g n
  | 0, _ => Nat.le_refl _
  | n + 1, hle => by
    simp only [sumTo]
    have := sumTo_le (n := n) (fun i hi => hle i (by omega))
    have := hle n (by omega)
    omega

theorem sumTo_lt {f g : Nat → Nat} : ∀ {n : Nat}, (∀ i, i < n → f i ≤ g i) → ∀ j, j < n →
    f j < g j → sumTo f n < sumTo g n
  | 0, _, _, hj, _ => absurd hj (by omega)
  | n + 1, hle, j, hj, hlt => by
    simp only [sumTo]
    by_cases e : j = n
    · subst e
      have := sumTo_le (n := j) (fun i hi => hle i (by omega))
      omega
    · have := sumTo_lt (n := n) (fun i hi => hle i (by omega)) j (by omega) hlt
      have := hle n (by omega)
      omega

theorem sumTo_pos {f : Nat → Nat} : ∀ {n : Nat} (j : Nat), j < n → 0 < f j → 0 < sumTo f n
  | 0, _, hj, _ => absurd hj (by omega)
  | n + 1, j, hj, hpos => by
    simp only [sumTo]
    by_cases e : j = n
    · subst e; omega
    · have := sumTo_pos (n := n) j (by omega) hpos
      omega

theorem term_idle {r : Rep} (hn : r.inflight = none) (h : Nat) :
    r.term h = if r.outbox.any (fun it => it.sub == h && it.reply) then idx h r.outbox + 1
      else 0 := by
  simp [Rep.term, termOf, Rep.batch, hn]

theorem termOf_append {h : Nat} (b o : List Item) (busy : Bool) {it : Item} (hne : it.sub ≠ h) :
    termOf b (o ++ [it]) busy h = termOf b o busy h := by
  simp only [termOf]
  have hit : ([it] : List Item).any (fun it => it.sub == h && it.reply) = false := by
    simp [hne]
  rw [← List.append_assoc, List.any_append (xs := b ++ o), hit, Bool.or_false]
  by_cases hany : (b ++ o).any (fun it => it.sub == h && it.reply) = true
  · simp only [hany, ↓reduceIte]
    by_cases hb : b.any (fun it => it.sub == h) = true
    · simp only [hb, ↓reduceIte]
    · simp only [hb, Bool.false_eq_true, ↓reduceIte]
      have ho : o.any (fun it => it.sub == h) = true := by
        rw [List.any_append] at hany
        simp only [Bool.or_eq_true] at hany
        rcases hany with hany | hany
        · obtain ⟨x, hx, ex⟩ := List.any_eq_true.1 hany
          exact absurd (List.any_eq_true.2 ⟨x, hx, by simp_all⟩) hb
        · obtain ⟨x, hx, ex⟩ := List.any_eq_true.1 hany
          exact List.any_eq_true.2 ⟨x, hx, by simp_all⟩
      rw [idx_append_right _ ho]
  · simp only [hany, Bool.false_eq_true, ↓reduceIte]

theorem term_send {r : Rep} {cap h h' size : Nat} {ml : Bool} (hne : h' ≠ h) :
    (send cap r ⟨h', size, ml⟩).term h = r.term h := by
  unfold send
  split
  · simp only [Rep.term, Rep.batch]
    exact termOf_append _ _ _ hne
  · rfl

theorem term_start {r : Rep} (hn : r.inflight = none) (h : Nat) :
    ({ r with outbox := (split r.outbox).2,
              inflight := some ⟨(split r.outbox).1, r.gap⟩, gap := false,
              owedInflight := r.owedNext, owedNext := false } : Rep).term h ≤ r.term h := by
  rw [term_idle hn]
  simp only [Rep.term, termOf, Rep.batch, Option.isSome_some, ↓reduceIte, split_append]
  split
  · rename_i hany
    have hne : r.outbox ≠ [] := by intro e; rw [e] at hany; simp at hany
    split
    · omega
    · rename_i hb
      have hb' : (split r.outbox).1.any (fun it => it.sub == h) = false := by simpa using hb
      have := idx_append_left (split r.outbox).2 hb'
      rw [split_append] at this
      have hlen : 0 < (split r.outbox).1.length := by
        cases ho : r.outbox with
        | nil => exact absurd ho hne
        | cons x l =>
          have := split_ne_nil (it := x) (l := l)
          cases hs : (split (x :: l)).1 with
          | nil => exact absurd hs this
          | cons _ _ => simp
      omega
  · simp only [Nat.le_refl]

/-- After a call of `r` ends, its submissions hold no more calls, and one fewer when `r` held
`h`. -/
theorem term_finish {r r' : Rep} {c : Call} (hc : r.inflight = some c)
    (hnd : (r.items.map (·.sub)).Nodup) (hin : r'.inflight = none) (hout : r'.outbox = r.outbox)
    (h : Nat) :
    r'.term h ≤ r.term h ∧
      (r.items.any (fun it => it.sub == h && it.reply) = true → r'.term h < r.term h) := by
  rw [term_idle hin, hout]
  have hitems := RepInv.items_some hc
  simp only [Rep.term, termOf, Rep.batch, hc, Option.isSome_some, ↓reduceIte]
  rw [hitems]
  rw [hitems, List.map_append, List.nodup_append] at hnd
  by_cases hb : c.batch.any (fun it => it.sub == h)
  · have hout' : r.outbox.any (fun it => it.sub == h && it.reply) = false := by
      rw [List.any_eq_false]
      intro y hy
      obtain ⟨x, hx, ex⟩ := List.any_eq_true.1 hb
      have := hnd.2.2 x.sub (List.mem_map_of_mem hx) y.sub (List.mem_map_of_mem hy)
      simp only [beq_iff_eq] at ex
      simp only [Bool.and_eq_true, beq_iff_eq, not_and]
      intro e
      exact absurd (ex.trans e.symm) this
    simp only [hout', hb, Bool.false_eq_true, ↓reduceIte]
    constructor
    · omega
    · intro hany; simp only [hany, ↓reduceIte]; omega
  · have hbr : c.batch.any (fun it => it.sub == h && it.reply) = false := by
      rw [List.any_eq_false] at ⊢
      intro x hx
      have : (x.sub == h) = false := by
        cases e : (x.sub == h)
        · rfl
        · exact absurd (List.any_eq_true.2 ⟨x, hx, e⟩) hb
      simp [this]
    simp only [List.any_append, hbr, Bool.false_or, hb, Bool.false_eq_true, ↓reduceIte]
    constructor
    · split <;> omega
    · intro hany; simp only [hany, ↓reduceIte]; omega

theorem after_term {s : Ing} (hs : Pre s) {i : Nat} {c : Call}
    (hc : (s.rep i).inflight = some c) (a : Answer) (h : Nat) :
    ((s.after i c a).rep i).term h ≤ (s.rep i).term h ∧
      (s.holds i h = true → ((s.after i c a).rep i).term h < (s.rep i).term h) := by
  have hnd := (hs.rep i).items_nodup
  have hin : ((s.after i c a).rep i).inflight = none := by
    rw [after_rep_i]; split <;> rfl
  have hout : ((s.after i c a).rep i).outbox = (s.rep i).outbox := by
    rw [after_rep_i]; split <;> rfl
  obtain ⟨h1, h2⟩ := term_finish hc hnd hin hout h
  refine ⟨h1, fun hh => h2 ?_⟩
  simp only [Ing.holds, Bool.and_eq_true] at hh
  exact hh.2

/-- L1: a submission waiting for its verdict resolves within `calls` completed calls of the
replicas holding it, whatever their answers: it is waiting only while some replica holds it, so
`calls` is positive, no step raises `calls`, and every call a replica holding it completes
lowers it. Its timeout resolves it in any case. -/
theorem resolve_bound {s : Ing} (hs : Reach s) {h : Nat} (hh : h ∈ s.subs)
    (hn : s.verdict h = none) :
    0 < s.calls h ∧ (s.tick h).verdict h = some .timeout ∧
    ∀ op, (s.step op).calls h ≤ s.calls h ∧
      ∀ i a c, op = .reply i a → (s.rep i).inflight = some c → s.holds i h = true →
        (s.step op).calls h < s.calls h := by
  have hi := hs.inv
  refine ⟨?_, by simp [Ing.tick, hh, hn], fun op => ?_⟩
  · obtain ⟨j, hj⟩ := hi.pending h hh hn
    rw [hi.holders] at hj
    simp only [Ing.holds, Bool.and_eq_true, decide_eq_true_eq] at hj
    refine sumTo_pos j hj.1 ?_
    simp only [Rep.term, termOf]
    rw [← Rep.items, hj.2]
    simp only [↓reduceIte]
    split <;> omega
  cases op with
  | submit h' size =>
    simp only [Ing.step, Ing.submit]
    split
    · exact ⟨Nat.le_refl _, fun _ _ _ e => nomatch e⟩
    · rename_i hh'
      have hne : h' ≠ h := fun e => hh' (e ▸ hh)
      refine ⟨Nat.le_of_eq ?_, fun _ _ _ e => nomatch e⟩
      simp only [Ing.calls, Ing.settle]
      congr 1
      funext j
      split
      · exact term_send hne
      · rfl
  | refuse h' =>
    simp only [Ing.step, Ing.refuse]
    split <;> exact ⟨Nat.le_refl _, fun _ _ _ e => nomatch e⟩
  | tick h' => exact ⟨Nat.le_refl _, fun _ _ _ e => nomatch e⟩
  | start i =>
    refine ⟨?_, fun _ _ _ e => nomatch e⟩
    simp only [Ing.step, Ing.start]
    split
    · split
      · exact Nat.le_refl _
      · rename_i hin hn'
        simp only [Ing.calls, Ing.setRep]
        apply sumTo_le
        intro j _
        split
        · rename_i e; subst e; exact term_start hn' h
        · exact Nat.le_refl _
    · exact Nat.le_refl _
  | reply i a =>
    simp only [Ing.step]
    by_cases hin : i < s.n
    · cases hc : (s.rep i).inflight with
      | none =>
        simp only [Ing.reply, hin, hc, ↓reduceIte]
        refine ⟨Nat.le_refl _, fun i' a' c' e hc' _ => ?_⟩
        cases e
        rw [hc] at hc'; cases hc'
      | some c =>
        rw [reply_eq hin hc]
        have hle : ∀ j, j < s.n → ((s.after i c a).rep j).term h ≤ (s.rep j).term h := by
          intro j _
          by_cases e : j = i
          · subst e; exact (after_term hi.toPre hc a h).1
          · rw [after_rep_ne s c a e]; exact Nat.le_refl _
        have hcalls : (s.after i c a).settle.calls h =
            sumTo (fun j => ((s.after i c a).rep j).term h) s.n := by
          simp only [Ing.calls, Ing.settle, after_n]
        refine ⟨hcalls ▸ sumTo_le hle, fun i' a' c' e _ hhold => ?_⟩
        cases e
        rw [hcalls]
        exact sumTo_lt hle i hin ((after_term hi.toPre hc a h).2 hhold)
    · simp only [Ing.reply, hin, ↓reduceIte]
      refine ⟨Nat.le_refl _, fun i' a' c' e _ hhold => ?_⟩
      cases e
      simp [Ing.holds, hin] at hhold

end Ingress

end Mempool
