/-!
# A naive model of the `base-mempool` state machine

Every derived value of `crates/execution/mempool` (lane terms, funding, readiness, standing,
wakeable transactions, budget usage) is recomputed here from a flat list of pooled transactions
and the chain state, by its definition, with no index, no incremental update and no sorting
beyond what the rules name. The pool's inputs are modelled as plain values: a transaction comes
with its sender (no crypto), and the chain state a check or a block reads is an input (no EVM).

Out of this model: `U256` saturation and the saturation of a channel's word to 64 bits (numbers
are unbounded naturals, but a replacement's fee bump saturates at `feeLimit` as in the pool),
alerts on divergent reads, the wake effect stream (the wake index is compared as a set), and the
`Effects::moved` list (the driver derives it from statuses).
-/

namespace Mempool

/-- Fee terms are clamped to this bound before ranking (`MAX_RANK_TERM`). -/
def rankLimit : Nat := 2 ^ 120
/-- Bytes one condition of a predicate adds to a transaction's size (`CONDITION_BYTES`). -/
def conditionBytes : Nat := 480

abbrev Addr := Nat

/-- What inclusion consumes. -/
inductive ReplaySlot where
  | nonce (n : Nat)
  /-- Position `n` of the sequence whose next nonce is the value of storage slot `storageSlot`,
  such as a nonce channel. The storage slot commits to the sender, so it alone names the
  sequence. -/
  | channel (storageSlot n : Nat)
  | oneTimeId (id : Nat)
  deriving DecidableEq, Repr

/-- A lane: a sender's nonce sequence, the sequence stored at a storage slot, or one one-time id. -/
inductive LaneKey where
  | nonce (sender : Addr)
  | channel (storageSlot : Nat)
  | oneTimeId (id : Nat)
  deriving DecidableEq, Repr

/-- A value a condition reads. -/
inductive Key where
  | balance (a : Addr)
  | nonce (a : Addr)
  | storage (slot : Nat)
  | timestamp
  | number
  | baseFeePerGas
  deriving DecidableEq, Repr

/-- Values that never decrease while the chain extends. -/
def Key.monotone : Key → Bool
  | .timestamp | .number => true
  | _ => false

/-- Values of chain state, which a block's own writes can change. -/
def Key.isState : Key → Bool
  | .balance _ | .nonce _ | .storage _ => true
  | _ => false

/-- What a condition reads of its key's value: `width` bits from bit `offset`, as an unsigned
number. A storage predicate can read one bit or a run of whole bytes of its word. Every other key is read
whole. -/
structure Field where
  offset : Nat
  width : Nat
  deriving DecidableEq, Repr

/-- The whole 256-bit word. -/
def Field.full : Field := ⟨0, 256⟩

/-- Largest value the field holds, which bounds a condition's operand. -/
def Field.max (f : Field) : Nat := 2 ^ f.width - 1

/-- The field of `x`, shifted down to bit zero. The whole word is `x` itself. -/
def Field.read (f : Field) (x : Nat) : Nat :=
  if f == Field.full then x else x / 2 ^ f.offset % 2 ^ f.width

/-- A comparison in normal form. -/
inductive Test where
  | below (t : Nat)
  | notBelow (t : Nat)
  | equal (v : Nat)
  | notEqual (v : Nat)
  deriving DecidableEq, Repr

def Test.holds : Test → Nat → Bool
  | .below t, x => decide (x < t)
  | .notBelow t, x => decide (t ≤ x)
  | .equal v, x => x == v
  | .notEqual v, x => x != v

/-- Whether the test fails at `x` and at every larger value. -/
def Test.failsFrom : Test → Nat → Bool
  | .below t, x => decide (t ≤ x)
  | .equal v, x => decide (v < x)
  | _, _ => false

structure Condition where
  key : Key
  field : Field
  test : Test
  deriving DecidableEq, Repr

def Condition.holds (p : Condition) (x : Nat) : Bool := p.test.holds (p.field.read x)

/-- A failing test on a value that only grows can never hold again. -/
def Condition.expired (p : Condition) (x : Nat) : Bool :=
  p.key.monotone && p.test.failsFrom (p.field.read x)

inductive Op where
  | lt | le | eq | ne | gt | ge
  deriving DecidableEq, Repr

/-- What a predicate reads: an account's balance or nonce, one field of a storage slot, or the
next block's number. -/
inductive Subject where
  | balance (a : Addr)
  | nonce (a : Addr)
  | storage (slot : Nat) (field : Field)
  | number
  deriving DecidableEq, Repr

def Subject.key : Subject → Key
  | .balance a => .balance a
  | .nonce a => .nonce a
  | .storage slot _ => .storage slot
  | .number => .number

/-- The part of the value read: the whole value but for storage. -/
def Subject.field : Subject → Field
  | .storage _ f => f
  | _ => Field.full

/-- A predicate as submitted: `subject op value`. -/
structure Predicate where
  subject : Subject
  op : Op
  value : Nat
  deriving DecidableEq, Repr

abbrev Predicate.key (c : Predicate) : Key := c.subject.key
abbrev Predicate.field (c : Predicate) : Field := c.subject.field

inductive Form where
  | const (b : Bool)
  | test (t : Test)

/-- The predicate in normal form (`Predicate::form`). It is constant when no value of the field
can change its result. -/
def Predicate.form (c : Predicate) : Form :=
  let v := c.value
  let max := c.field.max
  match c.op with
  | .lt => if v > max then .const true else if v = 0 then .const false else .test (.below v)
  | .ne => if v > max then .const true else .test (.notEqual v)
  | .ge => if v > max then .const false else if v = 0 then .const true else .test (.notBelow v)
  | .eq => if v > max then .const false else .test (.equal v)
  | .le => if v ≥ max then .const true else .test (.below (v + 1))
  | .gt => if v ≥ max then .const false else .test (.notBelow (v + 1))

/-- The conditions a predicate stands for, `none` if it never holds (`Predicate::conditions`). An
equality on a growing value stands for `>=` and `<=`. -/
def Predicate.conditions (c : Predicate) : Option (List Condition) :=
  let parts := if c.op == .eq && c.key.monotone then [{ c with op := .ge }, { c with op := .le }]
    else [c]
  parts.foldr (fun part acc =>
    match part.form, acc with
    | .const false, _ => none
    | _, none => none
    | .const true, some l => some l
    | .test t, some l => some (⟨c.key, c.field, t⟩ :: l)) (some [])

/-- A transaction, reduced to what the pool reads. -/
structure Tx where
  hash : Nat
  sender : Addr
  payer : Option Addr
  replaySlot : ReplaySlot
  maxFeePerGas : Nat
  maxPriorityFeePerGas : Nat
  gas : Nat
  value : Nat
  coinbaseTip : Nat
  size : Nat
  l1 : Nat
  /-- First valid timestamp. -/
  first : Nat
  /-- Last valid timestamp, if the window ends. -/
  last : Option Nat
  predicates : List Predicate
  deriving Repr

namespace Tx

/-- The conditions of its predicates. A predicate that never holds is refused before the pool. -/
def predicateConditions (t : Tx) : List Condition := t.predicates.flatMap (fun p => p.conditions.getD [])

/-- Whether it uses the validity budget: a condition of its predicates is left. -/
def validity (t : Tx) : Bool := !t.predicateConditions.isEmpty

/-- The conditions its size charges (`Facts::new`): each predicate's, at least one per predicate,
since a predicate that always holds stands for no condition but is still stored. -/
def charged (t : Tx) : Nat := (t.predicates.map (fun p => max 1 (p.conditions.getD []).length)).sum

/-- Bytes it holds in the pool: its encoding and `conditionBytes` per charged condition. -/
def poolSize (t : Tx) : Nat := t.size + conditionBytes * t.charged

def lane (t : Tx) : LaneKey :=
  match t.replaySlot with
  | .nonce _ => .nonce t.sender
  | .channel storageSlot _ => .channel storageSlot
  | .oneTimeId id => .oneTimeId id

def nonce (t : Tx) : Nat :=
  match t.replaySlot with
  | .nonce n => n
  | .channel _ n => n
  | .oneTimeId _ => 0

def paidBy (t : Tx) : Addr := t.payer.getD t.sender

def accounts (t : Tx) : List Addr := t.sender :: t.payer.toList

end Tx

/-- How a condition affects its transaction. -/
inductive ConditionKind where
  | maxFee | window | predicate
  deriving DecidableEq, Repr

/-- The max fee and window conditions, then those of its predicates (`Conditional::conditions`). -/
def Tx.conditions (t : Tx) : List (Condition × ConditionKind) :=
  [(⟨.baseFeePerGas, .full, .below (t.maxFeePerGas + 1)⟩, .maxFee)]
  ++ (if t.first > 0 then [(⟨.timestamp, .full, .notBelow t.first⟩, .window)] else [])
  ++ (match t.last with
      | some l => [(⟨.timestamp, .full, .below (l + 1)⟩, .window)]
      | none => [])
  ++ t.predicateConditions.map (·, .predicate)

structure Account where
  balance : Nat := 0
  nonce : Nat := 0
  code : Nat := 0
  deriving Repr

structure Env where
  number : Nat
  timestamp : Nat
  baseFeePerGas : Nat
  l1Num : Nat
  l1Den : Nat
  opNum : Nat
  opDen : Nat
  opConst : Nat
  rules : Nat
  deriving Repr

/-- The chain state at the head and the environment of the next block. -/
structure World where
  accounts : List (Addr × Account)
  storage : List (Nat × Nat)
  env : Env
  /-- Inputs read by the worker at this head, not by pool admission. -/
  blockIntervalMs : Nat := 2000
  oneTimeIdExpiries : List (Nat × Nat) := []
  deriving Repr

def World.account (w : World) (a : Addr) : Account := (List.lookup a w.accounts).getD {}

def World.value (w : World) : Key → Nat
  | .balance a => (w.account a).balance
  | .nonce a => (w.account a).nonce
  | .storage s => (List.lookup s w.storage).getD 0
  | .timestamp => w.env.timestamp
  | .number => w.env.number
  | .baseFeePerGas => w.env.baseFeePerGas

structure Config where
  regCount : Nat
  regBytes : Nat
  valCount : Nat
  valBytes : Nat
  maxAccount : Nat
  bump : Nat
  maxScan : Nat
  deriving Repr

def Config.maxCount (c : Config) (validity : Bool) : Nat := if validity then c.valCount else c.regCount
def Config.maxBytes (c : Config) (validity : Bool) : Nat := if validity then c.valBytes else c.regBytes

/-- The largest max fee or max priority fee: the pool holds them as `u128`. -/
def feeLimit : Nat := 2 ^ 128 - 1

/-- A replacement raises the max fee and the max priority fee by the percent, and by at least 1,
both saturating at `feeLimit` as the pool computes them: a fee at the limit is replaced by an equal
one. -/
def Config.replacementFloor (c : Config) (old : Tx) : Nat × Nat :=
  let bumped (fee : Nat) := min (fee + max (fee * c.bump / 100) 1) feeLimit
  (bumped old.maxFeePerGas, if old.maxPriorityFeePerGas == 0 then 0 else bumped old.maxPriorityFeePerGas)

/-- The fees an account pays when it pays the fees. -/
def rollupCost (t : Tx) (env : Env) : Nat :=
  t.gas * t.maxFeePerGas + t.l1 * env.l1Num / env.l1Den + t.gas * env.opNum / env.opDen + env.opConst

/-- The most `t` can take from account `a`. -/
def cost (t : Tx) (env : Env) (a : Addr) : Nat :=
  (if a == t.sender then t.value + t.coinbaseTip else 0) + (if a == t.paidBy then rollupCost t env else 0)

/-! ## Pooled transactions and everything derived from them -/

structure Entry where
  tx : Tx
  /-- Arrival order. -/
  seq : Nat
  deriving Repr

namespace Entry
def lane (e : Entry) : LaneKey := e.tx.lane
def nonce (e : Entry) : Nat := e.tx.nonce
def hash (e : Entry) : Nat := e.tx.hash
end Entry

def coinbaseTipPerGas (t : Tx) : Nat := min (t.coinbaseTip / max t.gas 1) rankLimit
def ownFlatRank (e : Entry) : Nat := min e.tx.maxPriorityFeePerGas rankLimit + coinbaseTipPerGas e.tx
def ownSqueezedRankOffset (e : Entry) : Nat := min e.tx.maxFeePerGas rankLimit + coinbaseTipPerGas e.tx

/-- The members of `e`'s lane. -/
def laneOf (es : List Entry) (e : Entry) : List Entry := es.filter (fun u => u.lane == e.lane)

/-- The members of `e`'s lane up to `e`'s nonce. -/
def lanePrefix (es : List Entry) (e : Entry) : List Entry :=
  es.filter (fun u => u.lane == e.lane && decide (u.nonce ≤ e.nonce))

/-- Least flat rank over the lane prefix. -/
def flatRank (es : List Entry) (e : Entry) : Nat :=
  (lanePrefix es e).foldl (fun m u => min m (ownFlatRank u)) (ownFlatRank e)

/-- Least squeezed rank offset over the lane prefix. -/
def squeezedRankOffset (es : List Entry) (e : Entry) : Nat :=
  (lanePrefix es e).foldl (fun m u => min m (ownSqueezedRankOffset u)) (ownSqueezedRankOffset e)

/-- Newest arrival over the lane prefix. -/
def arrival (es : List Entry) (e : Entry) : Nat :=
  (lanePrefix es e).foldl (fun m u => max m u.seq) e.seq

def rank (es : List Entry) (baseFeePerGas : Nat) (e : Entry) : Int :=
  min (flatRank es e : Int) ((squeezedRankOffset es e : Int) - baseFeePerGas)

/-- The lane's next nonce in state: the account nonce, or the value of a channel's storage slot.
None for a one-time id. -/
def LaneKey.nextNonce (w : World) (lane : LaneKey) : Option Nat :=
  match lane with
  | .nonce s => some (w.account s).nonce
  | .channel storageSlot => some (w.value (.storage storageSlot))
  | .oneTimeId _ => none

abbrev nextNonce (w : World) (e : Entry) : Option Nat := e.lane.nextNonce w

/-- No nonce gap is ahead of `e` in its lane (`Entry::contiguous`, `Lane::in_order`): it sits at
the lane's next nonce plus the number of its lane's transactions before it, so it can execute once
they do. -/
def contiguous (es : List Entry) (w : World) (e : Entry) : Bool :=
  match nextNonce w e with
  | none => true
  | some n => e.nonce == n + ((laneOf es e).filter (fun u => decide (u.nonce < e.nonce))).length

/-- Funding order: arrival, then nonce. -/
def fundsFirst (es : List Entry) (u e : Entry) : Bool :=
  decide (arrival es u < arrival es e) || (arrival es u == arrival es e && decide (u.nonce ≤ e.nonce))


/-- Each condition with whether it holds now. -/
def live (w : World) (e : Entry) : List (Condition × ConditionKind × Bool) :=
  e.tx.conditions.map (fun (p, k) => (p, k, p.holds (w.value p.key)))

def belowBaseFee (w : World) (e : Entry) : Bool :=
  (live w e).any (fun (_, k, h) => k == .maxFee && !h)

/-- The first account that cannot pay for the transaction alone. -/
def shortfall (w : World) (t : Tx) : Option Addr :=
  t.accounts.find? (fun a => decide ((w.account a).balance < cost t w.env a))

/-- Check each transaction alone, without deducting earlier reservations. State predicates
can wake during a build, so they do not release the balance. -/
def independentlyPayable (w : World) (u : Entry) : Bool :=
  (live w u).all (fun (c, _, holds) => holds || c.key.isState) && (shortfall w u.tx).isNone

/-- A contiguous transaction always counts its own charge. It reserves ahead of others only
when its lane prefix meets all block conditions and can pay each charge in isolation. -/
def countsFor (es : List Entry) (w : World) (a : Addr) (e u : Entry) : Bool :=
  u.tx.accounts.contains a && contiguous es w u && fundsFirst es u e &&
    (u.hash == e.hash || (lanePrefix es u).all (independentlyPayable w))

/-- What `a` must cover for `e`: prior reservations plus `e`'s own charge. -/
def fundSum (es : List Entry) (w : World) (a : Addr) (e : Entry) : Nat :=
  ((es.filter (countsFor es w a e)).map (fun u => cost u.tx w.env a)).sum

structure Waits where
  belowBaseFee : Bool
  funds : Bool
  condition : Bool
  deriving DecidableEq, Repr

def waits (es : List Entry) (w : World) (e : Entry) : Waits where
  belowBaseFee := belowBaseFee w e
  -- A transaction behind a nonce gap never waits for funds.
  funds := contiguous es w e &&
    e.tx.accounts.any (fun a => decide ((w.account a).balance < fundSum es w a e))
  condition := (live w e).any (fun (_, k, h) => k != .maxFee && !h)

def Waits.none (x : Waits) : Bool := !x.belowBaseFee && !x.funds && !x.condition

/-- Ready: every member of the lane prefix is in order and waits on nothing. -/
def ready (es : List Entry) (w : World) (e : Entry) : Bool :=
  (lanePrefix es e).all (fun u => (waits es w u).none && contiguous es w u)

/-- Where a transaction stands. Higher is better: Ready, then rank, then older, then lower
nonce. -/
structure Standing where
  ready : Bool
  rank : Int
  arrival : Nat
  nonce : Nat
  deriving DecidableEq, Repr

/-- `a` stands strictly below `b`. -/
def Standing.lt (a b : Standing) : Prop :=
  (a.ready = false ∧ b.ready = true) ∨
  (a.ready = b.ready ∧ (a.rank < b.rank ∨ (a.rank = b.rank ∧
    (b.arrival < a.arrival ∨ (a.arrival = b.arrival ∧ b.nonce < a.nonce)))))

instance (a b : Standing) : Decidable (a.lt b) := by unfold Standing.lt; infer_instance

def standing (es : List Entry) (w : World) (e : Entry) : Standing :=
  ⟨ready es w e, rank es w.env.baseFeePerGas e, arrival es e, e.nonce⟩

/-- Every predecessor and the transaction itself can execute this block once state predicates wake. -/
def inBlock (es : List Entry) (w : World) (e : Entry) : Bool :=
  (lanePrefix es e).all (fun u => contiguous es w u && !(waits es w u).funds &&
    (live w u).all (fun (p, k, holds) => holds || (k == .predicate && p.key.isState)))

/-- Admission alone distinguishes two kinds of Parked transactions. -/
structure Eviction extends Standing where
  inBlock : Bool

def Eviction.tier (a : Eviction) : Nat :=
  if a.ready then 2 else if a.inBlock then 1 else 0

def Eviction.lt (a b : Eviction) : Prop :=
  a.tier < b.tier ∨ (a.tier = b.tier ∧ (a.rank < b.rank ∨ (a.rank = b.rank ∧
    (b.arrival < a.arrival ∨ (a.arrival = b.arrival ∧ b.nonce < a.nonce)))))

instance (a b : Eviction) : Decidable (a.lt b) := by unfold Eviction.lt; infer_instance

def eviction (es : List Entry) (w : World) (e : Entry) : Eviction :=
  ⟨standing es w e, inBlock es w e⟩

/-- The condition `e` is filed under for waking, if it is its lane's first Parked transaction,
in order, and waiting only on conditions of predicates on state keys. It reads the pool and the
state alone: no earlier build's outcome. -/
def wakeable (es : List Entry) (w : World) (e : Entry) : Option Condition :=
  if ready es w e || !contiguous es w e then none
  else if !(laneOf es e).all (fun u => !decide (u.nonce < e.nonce) || ready es w u) then none
  else if waits es w e != ⟨false, false, true⟩ then none
  else
    let unmet := (live w e).filter (fun (_, _, h) => !h)
    if unmet.all (fun (p, k, _) => k == .predicate && p.key.isState) then unmet.head?.map (·.1)
    else none

/-! ## The pool and its inputs -/

structure Pool where
  txs : List Entry := []
  nextSeq : Nat := 0
  deriving Repr

inductive Removal where
  | included | replaySlotConsumed | expired | replaced | evicted | rejected | recheck | resync
  deriving DecidableEq, Repr

abbrev Removed := List (Nat × Removal)

/-- The first expired condition comes from the window or a submitted predicate. The max fee
condition reads a non-monotone value and never expires. -/
inductive ExpirySource where
  | window
  | predicate (index : Nat)
  deriving DecidableEq, Repr

inductive PoolRefusal where
  | otherPredicates
  | replaySlotConsumed (nonce nextNonce : Nat)
  | expired (source : ExpirySource)
  | insufficientFunds (account : Addr) (balance cost : Nat)
  | replacementUnderpriced (minMaxFeePerGas minMaxPriorityFeePerGas : Nat)
  | accountFull (account : Addr) (limit : Nat)
  /-- A lower bound on the coinbase payment per gas that could have made room, if a higher payment can help. -/
  | poolFull (minCoinbasePaymentPerGas : Option Nat)
  deriving DecidableEq, Repr

inductive Admission where
  | held
  | refused (r : PoolRefusal)
  | stale
  deriving DecidableEq, Repr

/-- Removes the entries `reason` names, with their reason. -/
def removeWhere (es : List Entry) (reason : Entry → Option Removal) : List Entry × Removed :=
  (es.filter (fun e => (reason e).isNone), es.filterMap (fun e => (reason e).map (e.hash, ·)))

def sameReplaySlot (a b : Tx) : Bool := a.lane == b.lane && a.nonce == b.nonce

/-- What admission reads while it picks what to remove. -/
structure Ctx where
  c : Config
  es : List Entry
  w : World
  t : Tx
  replaced : Option Nat
  /-- The newcomer's standing once inserted. -/
  sN : Eviction

namespace Ctx

def freed (x : Ctx) (vs : List Nat) (h : Nat) : Bool := x.replaced == some h || vs.contains h

def st (x : Ctx) (e : Entry) : Eviction := eviction x.es x.w e

/-- Adds `v` and every later member of its lane, so an eviction opens no gap. -/
def evict (x : Ctx) (v : Entry) (vs : List Nat) : List Nat :=
  vs ++ ((x.es.filter (fun u => u.lane == v.lane && decide (v.nonce ≤ u.nonce)
    && !x.freed vs u.hash)).map (·.hash))

/-- `a` is a better victim than `b`: outside the newcomer's lane first, then lower. -/
def better (x : Ctx) (a b : Entry) : Bool :=
  let oa := a.lane == x.t.lane
  let ob := b.lane == x.t.lane
  (!oa && ob) || (oa == ob && decide ((x.st a).lt (x.st b)))

def pick (x : Ctx) (l : List Entry) : Option Entry :=
  l.foldl (fun acc e => match acc with
    | none => some e
    | some b => if x.better e b then some e else some b) none

/-- At an account's cap, a Ready newcomer evicts the best victim among the Parked transactions
charging the account. -/
def capEvict (x : Ctx) : List Addr → List Nat → Except PoolRefusal (List Nat)
  | [], vs => .ok vs
  | a :: rest, vs =>
    let named := x.es.filter (fun e => e.tx.accounts.contains a && !x.freed vs e.hash)
    if named.length < x.c.maxAccount then x.capEvict rest vs
    else if !x.sN.ready then .error (.accountFull a x.c.maxAccount)
    else match x.pick (named.filter (fun e => !(x.st e).ready)) with
      | none => .error (.accountFull a x.c.maxAccount)
      | some v => x.capEvict rest (x.evict v vs)

/-- What the newcomer's budget would hold. -/
def held (x : Ctx) (vs : List Nat) : List Entry :=
  x.es.filter (fun e => e.tx.validity == x.t.validity && !x.freed vs e.hash)

def fits (x : Ctx) (vs : List Nat) : Bool :=
  decide ((x.held vs).length + 1 ≤ x.c.maxCount x.t.validity) &&
  decide (((x.held vs).map (·.tx.poolSize)).sum + x.t.poolSize ≤ x.c.maxBytes x.t.validity)

/-- The minimum coinbase payment per gas of a refusal that stopped at `e`, which does not stand
below the newcomer: one above `e`'s rank, if a coinbase payment per gas of the newcomer's own could
pass `e`. None can across eviction tiers, when the newcomer's max fee is below
the base fee (raised to it, the newcomer may be Ready whatever its priority fee), or when an earlier
transaction of the newcomer's lane ranks below that: the newcomer ranks at most as its lane prefix. -/
def minCoinbasePaymentPerGas (x : Ctx) (e : Entry) : Option Nat :=
  let needed := (x.st e).rank + 1
  let earlier := x.es.filter (fun u => u.lane == x.t.lane && decide (u.nonce < x.t.nonce))
  if (x.st e).tier == x.sN.tier && decide (x.w.env.baseFeePerGas ≤ x.t.maxFeePerGas) &&
      earlier.all (fun u => decide (needed ≤ (x.st u).rank)) then
    some needed.natAbs
  else none

/-- Only a Ready newcomer can displace its own successors. Never remove its prefix. -/
def eligible (x : Ctx) (e : Entry) : Bool :=
  e.lane != x.t.lane || (x.sN.ready && decide (x.t.nonce < e.nonce))

/-- Count only additional removals, across both budgets. Victims are suffix-closed, and a
replacement cannot follow an eligible victim, so this stops charging at the first freed entry. -/
def remaining (x : Ctx) (e : Entry) (vs : List Nat) : Nat :=
  ((x.es.filter (fun u => u.lane == e.lane && decide (e.nonce < u.nonce))).filter
    (fun u => !x.freed vs u.hash)).length

/-- Eviction from the bottom of the newcomer's budget, each victim strictly below the newcomer,
every entry looked at counting toward the scan. A victim whose lane suffix does not fit the scan
left is passed over. A refusal carries its minimum coinbase payment per gas. -/
def scan (x : Ctx) : List Entry → Nat → List Nat → Except (Option Nat) (List Nat)
  | [], _, _ => .error none
  | e :: rest, budget, vs =>
    if budget = 0 then .error none
    else if !decide ((x.st e).lt x.sN) then .error (x.minCoinbasePaymentPerGas e)
    else if x.freed vs e.hash || !x.eligible e then x.scan rest (budget - 1) vs
    else
      let more := x.remaining e vs
      if budget - 1 < more then x.scan rest (budget - 1) vs
      else
        let vs' := x.evict e vs
        if x.fits vs' then .ok vs' else x.scan rest (budget - 1 - more) vs'

def makeRoom (x : Ctx) (vs : List Nat) : Except (Option Nat) (List Nat) :=
  if x.fits vs then .ok vs
  else
    let candidates := (x.es.filter (fun e => e.tx.validity == x.t.validity)).mergeSort
      (fun a b => !decide ((x.st b).lt (x.st a)))
    x.scan candidates x.c.maxScan vs

/-- The victims that make room for the newcomer: at the accounts' caps, then in its budget. -/
def room (x : Ctx) : Except PoolRefusal (List Nat) :=
  match x.capEvict x.t.accounts [] with
  | .error r => .error r
  | .ok vs =>
    match x.makeRoom vs with
    | .error m => .error (.poolFull m)
    | .ok vs => .ok vs

end Ctx

/-- The newcomer's standing in the pool it would join: without the transaction it replaces. -/
def newcomerStanding (p : Pool) (w : World) (t : Tx) : Eviction :=
  let n : Entry := ⟨t, p.nextSeq⟩
  let rest := match p.txs.find? (fun e => sameReplaySlot e.tx t) with
    | some r => p.txs.filter (fun e => e.hash != r.hash)
    | none => p.txs
  eviction (rest ++ [n]) w n

/-- What admission reads once its checks pass. -/
def admitCtx (c : Config) (w : World) (p : Pool) (t : Tx) : Ctx :=
  { c, es := p.txs, w, t, replaced := (p.txs.find? (fun e => sameReplaySlot e.tx t)).map (·.hash),
    sN := newcomerStanding p w t }

/-- A nonce or nonce channel position below the lane's next nonce. The pool does not check
one-time ids: the check refuses a consumed one. -/
def replaySlotConsumed (w : World) (t : Tx) : Bool :=
  decide (t.nonce < (t.lane.nextNonce w).getD 0)

/-- A condition of the transaction has expired at `w`: it fails and can never hold again. -/
def expiredAt (w : World) (t : Tx) : Bool :=
  t.conditions.any (fun (q, _) => q.expired (w.value q.key))

/-- Report the submitted index, not the condition number: one predicate can give zero,
one or two conditions. Window conditions come before all predicate conditions. -/
def expirySource (w : World) (t : Tx) : ExpirySource :=
  if t.last.any (fun last => decide (last < w.env.timestamp)) then .window
  else .predicate (t.predicates.findIdx fun p =>
    (p.conditions.getD []).any (fun q => q.expired (w.value q.key)))


/-- Both minimum fees when the newcomer would replace a pooled transaction for too little. -/
def underpriced (c : Config) (p : Pool) (t : Tx) : Option (Nat × Nat) := do
  let old ← p.txs.find? (fun e => sameReplaySlot e.tx t)
  let floor := c.replacementFloor old.tx
  if t.maxFeePerGas < floor.1 ∨ t.maxPriorityFeePerGas < floor.2 then some floor else none

/-- Admission, in the pool's order: known, stale, replay slot, expiry, funds, replacement, account cap,
budget. -/
def admit (c : Config) (w : World) (p : Pool) (t : Tx) (stale : Bool) :
    Admission × Pool × Removed :=
  let refuse (a : Admission) := (a, p, ([] : Removed))
  match p.txs.find? (fun e => e.hash == t.hash) with
  | some e => refuse (if e.tx.predicateConditions.isPerm t.predicateConditions then .held else .refused .otherPredicates)
  | none =>
  if stale then refuse .stale else
  if replaySlotConsumed w t then
    refuse (.refused (.replaySlotConsumed t.nonce ((t.lane.nextNonce w).getD 0))) else
  if expiredAt w t then refuse (.refused (.expired (expirySource w t))) else
  if let some a := shortfall w t then
    refuse (.refused (.insufficientFunds a (w.account a).balance (cost t w.env a))) else
  let replaced := p.txs.find? (fun e => sameReplaySlot e.tx t)
  if let some floor := underpriced c p t then
    refuse (.refused (.replacementUnderpriced floor.1 floor.2)) else
  let x := admitCtx c w p t
  match x.room with
  | .error r => refuse (.refused r)
  | .ok vs =>
    let txs := p.txs.filter (fun e => !x.freed vs e.hash) ++ [⟨t, p.nextSeq⟩]
    (.held, ⟨txs, p.nextSeq + 1⟩,
      vs.map (·, Removal.evicted) ++ (replaced.map (·.hash, Removal.replaced)).toList)

/-- What a new environment removes: expired transactions, and every one if the rules changed. -/
def envStage (old : Env) (w : World) (es : List Entry) : List Entry × Removed :=
  let (es, r1) := removeWhere es (fun e => if expiredAt w e.tx then some .expired else none)
  let (es, r2) := removeWhere es (fun _ => if old.rules != w.env.rules then some .recheck else none)
  (es, r1 ++ r2)

/-- Moving from `old` to `new` across a block, in either direction. -/
def step (old new : World) (extend : Bool) (included oneTimeIds : List Nat) (es : List Entry) :
    List Entry × Removed :=
  let reason (e : Entry) : Removal :=
    if extend && included.contains e.hash then .included else .replaySlotConsumed
  let consumed (e : Entry) : Bool :=
    replaySlotConsumed new e.tx || match e.tx.replaySlot with
      | .oneTimeId id => extend && oneTimeIds.contains id
      | _ => false
  let (es, r1) := removeWhere es (fun e => if consumed e then some (reason e) else none)
  let (es, r2) := removeWhere es (fun e =>
    if (old.account e.tx.sender).code != (new.account e.tx.sender).code then some .recheck
    else none)
  let (es, r3) := envStage old.env new es
  (es, r1 ++ r2 ++ r3)

/-- The pool, its configuration and the chain it follows. -/
structure State where
  config : Config
  world : World
  pool : Pool := {}
  deriving Repr

inductive Input where
  | admit (t : Tx) (stale : Bool)
  /-- Extend or rewind to the state `w`, with the transactions and one-time ids it included. -/
  | step (w : World) (extend : Bool) (included oneTimeIds : List Nat)
  | env (e : Env)
  | reject (hash : Nat)
  /-- Drop every transaction and start again at the state `w`, which may not follow the pool's
  blocks. -/
  | resync (w : World)

def State.withTxs (s : State) (txs : List Entry) : State :=
  { s with pool := { s.pool with txs } }

/-- One input: the new state, the admission answer if any, and what left the pool. -/
def State.apply (s : State) : Input → State × Option Admission × Removed
  | .admit t stale =>
    let (a, p, r) := admit s.config s.world s.pool t stale
    ({ s with pool := p }, some a, r)
  | .step w extend included oneTimeIds =>
    let (txs, r) := step s.world w extend included oneTimeIds s.pool.txs
    ({ s with world := w, pool := { s.pool with txs } }, none, r)
  | .env e =>
    let w := { s.world with env := e }
    let (txs, r) := envStage s.world.env w s.pool.txs
    ({ s with world := w, pool := { s.pool with txs } }, none, r)
  | .reject h =>
    let (txs, r) := removeWhere s.pool.txs (fun e => if e.hash == h then some .rejected else none)
    (s.withTxs txs, none, r)
  | .resync w => ({ s with world := w, pool := {} }, none, s.pool.txs.map (·.hash, .resync))

end Mempool
