import Mempool.Model

/-!
# What a predicate means, and expiry

The pool never evaluates a predicate as the sender signed it. It stores the predicate's
conditions, in normal form (`Predicate.conditions`), and tests those. This file states what the
predicate means directly (`Predicate.eval`: the field read, compared with the value by the
operator) and proves the two agree.

1. `conditions_iff_eval`: on any 256-bit value, the conditions of a predicate all hold exactly
   when the predicate holds, and a predicate with no conditions (`none`) never holds. Each
   condition reads the predicate's key and field.
2. `expired_final`: a condition of a transaction that has expired fails at every later value of
   its key, so removing the transaction loses nothing. It rests on
   `allConditions_monotone_full`: a condition on a value that only grows reads the whole value.
3. `no_equal_on_monotone`: no condition on a value that only grows is an equality. A growing
   value can jump over the expected one without the equality ever flipping, and the pool finds
   expired transactions through flips.
-/

namespace Mempool

def Op.eval : Op → Nat → Nat → Bool
  | .lt, x, v => decide (x < v)
  | .le, x, v => decide (x ≤ v)
  | .eq, x, v => x == v
  | .ne, x, v => x != v
  | .gt, x, v => decide (v < x)
  | .ge, x, v => decide (v ≤ x)

/-- The predicate as signed: the field of the value, compared with the value by the operator. -/
def Predicate.eval (p : Predicate) (x : Nat) : Bool := p.op.eval (p.field.read x) p.value

/-- A field of a 256-bit word is at most the field's largest value. -/
theorem Field.read_le_max (f : Field) {x : Nat} (hx : x < 2 ^ 256) : f.read x ≤ f.max := by
  unfold Field.read Field.max
  split
  · rename_i h
    have : f = Field.full := by simpa using h
    subst this
    simp only [Field.full]
    omega
  · have := Nat.mod_lt (x / 2 ^ f.offset) (Nat.two_pow_pos f.width)
    omega

/-- A constant normal form is the predicate's value on every field value in range. -/
theorem form_const {p : Predicate} {b : Bool} {y : Nat} (hy : y ≤ p.field.max)
    (h : p.form = .const b) : p.op.eval y p.value = b := by
  unfold Predicate.form at h
  cases hop : p.op <;> simp only [hop] at h <;> (repeat' split at h) <;> simp_all [Op.eval] <;>
    omega

/-- A test normal form holds exactly when the predicate holds. -/
theorem form_test {p : Predicate} {t : Test} (y : Nat) (h : p.form = .test t) :
    t.holds y = p.op.eval y p.value := by
  unfold Predicate.form at h
  cases hop : p.op <;> simp only [hop] at h <;> (repeat' split at h) <;> simp_all [Op.eval] <;>
    (subst h; simp [Test.holds]) <;> omega

/-- Ends a case on one field value: turns Boolean comparisons into propositions for `omega`. -/
local macro "close" : tactic => `(tactic| (
  (try simp only [decide_eq_true_eq, decide_eq_false_iff_not, beq_iff_eq, bne_iff_ne, ne_eq]
    at *)
  (try rw [Bool.eq_iff_iff])
  (try simp only [decide_eq_true_eq, beq_iff_eq, bne_iff_ne, ne_eq, Bool.not_eq_true',
    Bool.and_eq_true])
  omega))

/-- **The normal form means what the sender signed.** On a 256-bit value, a predicate with no
conditions never holds, and otherwise its conditions all hold exactly when it holds. Each
condition reads the predicate's key and field. -/
theorem conditions_iff_eval (p : Predicate) {x : Nat} (hx : x < 2 ^ 256) :
    match p.conditions with
    | none => p.eval x = false
    | some cs => cs.all (·.holds x) = p.eval x ∧ ∀ q ∈ cs, q.key = p.key ∧ q.field = p.field := by
  have hy := p.field.read_le_max hx
  unfold Predicate.conditions
  by_cases hsplit : (p.op == .eq && p.key.monotone) = true
  · -- An equality on a growing value stands for `>=` and `<=`.
    have hop : p.op = .eq := by simp only [Bool.and_eq_true, beq_iff_eq] at hsplit; exact hsplit.1
    simp only [hsplit, ↓reduceIte, List.foldr_cons, List.foldr_nil]
    have cge : ∀ b, ({ subject := p.subject, op := .ge, value := p.value } : Predicate).form =
        .const b → decide (p.value ≤ p.field.read x) = b :=
      fun _ h => form_const (p := { subject := p.subject, op := .ge, value := p.value }) hy h
    have cle : ∀ b, ({ subject := p.subject, op := .le, value := p.value } : Predicate).form =
        .const b → decide (p.field.read x ≤ p.value) = b :=
      fun _ h => form_const (p := { subject := p.subject, op := .le, value := p.value }) hy h
    have tge : ∀ t, ({ subject := p.subject, op := .ge, value := p.value } : Predicate).form =
        .test t → t.holds (p.field.read x) = decide (p.value ≤ p.field.read x) :=
      fun _ h => form_test _ h
    have tle : ∀ t, ({ subject := p.subject, op := .le, value := p.value } : Predicate).form =
        .test t → t.holds (p.field.read x) = decide (p.field.read x ≤ p.value) :=
      fun _ h => form_test _ h
    simp only [Predicate.eval, hop, Op.eval]
    cases h1 : ({ subject := p.subject, op := .le, value := p.value } : Predicate).form with
    | const b1 =>
      have e1 := cle b1 h1
      cases h2 : ({ subject := p.subject, op := .ge, value := p.value } : Predicate).form with
      | const b2 =>
        have e2 := cge b2 h2
        cases b1 <;> cases b2 <;> simp_all <;> close
      | test t2 =>
        have e2 := tge t2 h2
        cases b1 <;> simp_all [Condition.holds]
        all_goals close
    | test t1 =>
      have e1 := tle t1 h1
      cases h2 : ({ subject := p.subject, op := .ge, value := p.value } : Predicate).form with
      | const b2 =>
        have e2 := cge b2 h2
        cases b2 <;> simp_all [Condition.holds] <;> close
      | test t2 =>
        have e2 := tge t2 h2
        simp_all [Condition.holds]
        close
  · simp only [hsplit, Bool.false_eq_true, ↓reduceIte, List.foldr_cons, List.foldr_nil]
    cases h1 : p.form with
    | const b =>
      have := form_const hy h1
      cases b <;> simp_all [Predicate.eval]
    | test t =>
      have := form_test (p.field.read x) h1
      simp_all [Predicate.eval, Condition.holds]

/-- A condition of a predicate reads the predicate's key and field, and its test is the normal
form of the predicate or, for an equality on a growing value, of its `>=` or `<=` half. -/
theorem mem_conditions {p : Predicate} {cs : List Condition} {q : Condition}
    (h : p.conditions = some cs) (hq : q ∈ cs) :
    q.key = p.key ∧ q.field = p.field ∧
      (if p.op == .eq && p.key.monotone then
        ({ p with op := .ge } : Predicate).form = .test q.test ∨
          ({ p with op := .le } : Predicate).form = .test q.test
      else p.form = .test q.test) := by
  unfold Predicate.conditions at h
  by_cases hs : (p.op == .eq && p.key.monotone) = true
  · simp only [hs, ↓reduceIte, List.foldr_cons, List.foldr_nil] at h ⊢
    cases h1 : ({ p with op := .le } : Predicate).form with
    | const b1 =>
      cases b1 <;> cases h2 : ({ p with op := .ge } : Predicate).form with
      | const b2 => cases b2 <;> simp_all
      | test t2 => simp_all <;> (obtain rfl := h; simp_all)
    | test t1 =>
      cases h2 : ({ p with op := .ge } : Predicate).form with
      | const b2 => cases b2 <;> simp_all <;> (obtain rfl := h; simp_all)
      | test t2 =>
        simp only [h1, h2, Option.some.injEq] at h
        subst h
        rcases List.mem_cons.mp hq with rfl | hq
        · simp
        · simp at hq; subst hq; simp
  · simp only [hs, Bool.false_eq_true, ↓reduceIte, List.foldr_cons, List.foldr_nil] at h ⊢
    cases h1 : p.form with
    | const b => cases b <;> simp_all
    | test t => simp_all <;> (obtain rfl := h; simp_all)

/-- Only the normal form of an equality is an equality test. -/
theorem form_equal {p : Predicate} {v : Nat} (h : p.form = .test (.equal v)) : p.op = .eq := by
  unfold Predicate.form at h
  cases hop : p.op <;> simp only [hop] at h <;> (repeat' split at h) <;> simp_all

/-- Every condition of a transaction on a value that only grows (the block number, the
timestamp of its window) reads the whole value. -/
theorem allConditions_monotone_full (t : Tx) :
    ∀ qk ∈ t.allConditions, qk.1.key.monotone = true → qk.1.field = Field.full := by
  intro qk hqk hm
  simp only [Tx.allConditions, List.mem_append, List.mem_singleton, List.mem_map] at hqk
  rcases hqk with ((rfl | hw) | hw) | ⟨q, hq, rfl⟩
  · rfl
  · split at hw <;> simp_all
  · split at hw <;> simp_all
  · simp only [Tx.conditions, List.mem_flatMap] at hq
    obtain ⟨p, -, hq⟩ := hq
    cases hc : p.conditions with
    | none => simp [hc] at hq
    | some cs =>
      rw [hc, Option.getD_some] at hq
      obtain ⟨hk, hf, -⟩ := mem_conditions hc hq
      simp only at hm ⊢
      rw [hf]
      rw [hk] at hm
      cases hs : p.subject <;> simp_all [Predicate.key, Predicate.field, Subject.key, Subject.field,
        Key.monotone]

/-- **No equality on a growing value.** No condition of a transaction on a value that only grows
tests equality. -/
theorem no_equal_on_monotone (t : Tx) :
    ∀ qk ∈ t.allConditions, qk.1.key.monotone = true → ∀ v, qk.1.test ≠ .equal v := by
  intro qk hqk hm v hv
  simp only [Tx.allConditions, List.mem_append, List.mem_singleton, List.mem_map] at hqk
  rcases hqk with ((rfl | hw) | hw) | ⟨q, hq, rfl⟩
  · simp at hv
  · split at hw <;> simp_all
  · split at hw <;> simp_all
  · simp only [Tx.conditions, List.mem_flatMap] at hq
    obtain ⟨p, -, hq⟩ := hq
    cases hc : p.conditions with
    | none => simp [hc] at hq
    | some cs =>
      rw [hc, Option.getD_some] at hq
      obtain ⟨hk, -, hform⟩ := mem_conditions hc hq
      simp only at hm hv
      rw [hk] at hm
      rw [hv] at hform
      split at hform
      · rcases hform with h | h <;> exact absurd (form_equal h) (by simp)
      · rename_i hs
        have := form_equal hform
        simp_all

/-- A condition on a value that only grows, reading the whole value, that has expired at `x`
fails at every later value. -/
theorem Condition.expired_final {c : Condition} {x y : Nat}
    (hf : c.key.monotone = true → c.field = Field.full) (h : c.expired x = true) (hxy : x ≤ y) :
    c.holds y = false := by
  simp only [Condition.expired, Bool.and_eq_true] at h
  have hfull := hf h.1
  simp only [Condition.holds, hfull, Field.read, beq_self_eq_true, ↓reduceIte] at h ⊢
  have h2 := h.2
  cases ht : c.test <;> simp_all [Test.failsFrom, Test.holds] <;> omega

/-- **Expiry is final.** A condition of a transaction that has expired at value `x` of its key
fails at every later value, so a transaction removed as expired could never have been
included. -/
theorem expired_final (t : Tx) {x y : Nat} :
    ∀ qk ∈ t.allConditions, qk.1.expired x = true → x ≤ y → qk.1.holds y = false :=
  fun qk hqk h hxy => Condition.expired_final (allConditions_monotone_full t qk hqk) h hxy

end Mempool
