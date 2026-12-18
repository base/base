import Mempool.Pool

/-!
# A model of the pool actor

A pure, sequential model of `crates/execution/mempool-actor`: the actor that owns the pool, the
read table it writes for the node's reads and the builds' wakes, the chain it follows by pulling
blocks, and the rechecks it hands to the check workers. Each message is handled whole, in the
order given. Worker jobs may finish in any order. A submission is atomic in the model,
which does not simulate the mailbox or worker retries.

- `Block` and `Blocks`: a block names its parent, the state after it (with the environment of
  its child) and what it included. A hash names one block. A `Chain` is what the node offers at
  one message: its head and the blocks it still holds in memory.
- `Actor`: the pool (`State`), the ring of the last applied blocks (`Actor::ring`, at most
  `REORG_DEPTH + 1`, keeping at most `retainCap` bytes of the transactions they included), the
  read table's head and sequence (`Records::head`, `Records::seq`, both zero before its first
  write, as `ReadTable::default` and `Actor::new` leave them), its wake index (one `Record` per
  wakeable transaction, with the sequence of the write that set it), the transactions to recheck
  once the current message ends (`Actor::rechecks`), and the batches the workers have yet to
  return (the check queue).
- `Msg`: a chain change, a build, a build's report, a submission (with the fast path of
  `Mempool::submit`, which answers a pooled transaction with the same predicates in the same
  order from the read table, without the actor), and a worker's rechecked batch.
- `Actor.sync` mirrors `walk` and `sync`: a target that joins the ring rewinds the blocks it
  abandons, rechecking what they included and the ring still keeps, and applies the missing
  ones. Any other target drains the ring into the rechecks and resyncs.

A check is modelled by the rules a well-formed transaction can fail at the pool's head: the
block-number bound its predicates must set, a consumed replay slot, and an account that cannot pay for
it alone. Signatures, encodings and the other rules of the check are out of this model.
-/

namespace Mempool

/-- Deepest reorg the actor follows by rewinding (`Actor::REORG_DEPTH`). -/
def reorgDepth : Nat := 64

/-- A block: the state after it, the environment of its child, and what it included. -/
structure Block where
  hash : Nat
  parent : Nat
  world : World
  included : List Nat
  oneTimeIds : List Nat

/-- Every block of the run, by hash. -/
abbrev Blocks := Nat → Option Block

/-- What the node offers at one message: its canonical head, and the blocks it holds. -/
structure Chain where
  head : Nat
  holds : List Nat

/-- The block with hash `h`, if the node holds it (`ChainSource::block`). -/
def Chain.block (bs : Blocks) (c : Chain) (h : Nat) : Option Block :=
  if c.holds.contains h then bs h else none

/-- A block the actor applied, with the pooled transactions it included, which a reorg abandoning
it rechecks (`Applied`). Empty once the actor trimmed them to keep `retainCap`: the block stays,
so a rewind still reverts it. -/
structure Applied where
  block : Block
  included : List Tx

/-- Most bytes of included transactions the ring keeps for a reorg to recheck: the pool's two
budgets (`Actor::retain_cap`). -/
def retainCap (cfg : Config) : Nat := cfg.regBytes + cfg.valBytes

/-- Bytes the transactions an entry keeps held in the pool, as the pool charged them
(`Applied::bytes`). -/
def appliedBytes (a : Applied) : Nat := (a.included.map Tx.poolSize).sum

/-- Bytes of included transactions a ring keeps (`Actor::retained_bytes`). -/
def retainedBytes (ring : List Applied) : Nat := (ring.map appliedBytes).sum

/-- Walks a ring from its oldest entry and, while it keeps more than `cap` bytes of included
transactions, empties the entry's, keeping its block (`Actor::retain`). Returns the ring and the
transactions it emptied. -/
def trimRetained (cap : Nat) : List Applied → List Applied × List Tx
  | [] => ([], [])
  | a :: rest =>
    if retainedBytes (a :: rest) ≤ cap then (a :: rest, [])
    else
      let (rest, trimmed) := trimRetained cap rest
      ({ a with included := [] } :: rest, a.included ++ trimmed)

/-- A wake record (`Wakeable`), with the read table's sequence when it was set. -/
structure Record where
  hash : Nat
  lane : LaneKey
  nonce : Nat
  waitsOn : Condition
  /-- Flat rank, squeezed rank offset and arrival over the lane prefix (`Terms`). -/
  terms : Nat × Nat × Nat
  /-- Which conditions fail at the head (`Unmet`). -/
  unmet : List Bool
  setSeq : Nat

/-- Whether two records agree but for their sequence: a record is set again only when this
fails. -/
def Record.same (a b : Record) : Bool :=
  a.hash == b.hash && decide (a.lane = b.lane) && a.nonce == b.nonce && decide (a.waitsOn = b.waitsOn) &&
    decide (a.terms = b.terms) && decide (a.unmet = b.unmet)

/-- The standing a woken transaction takes once Ready, at `baseFeePerGas` (`Wakeable::standing`). -/
def Record.standing (r : Record) (baseFeePerGas : Nat) : Standing :=
  ⟨true, min (r.terms.1 : Int) ((r.terms.2.1 : Int) - baseFeePerGas), r.terms.2.2, r.nonce⟩

/-- The record of pooled transaction `e`, wakeable under `c`, set at `seq`. -/
def recordOf (s : State) (e : Entry) (c : Condition) (seq : Nat) : Record :=
  { hash := e.hash, lane := e.lane, nonce := e.nonce, waitsOn := c,
    terms := (flatRank s.pool.txs e, squeezedRankOffset s.pool.txs e, arrival s.pool.txs e),
    unmet := (live s.world e).map (·.2.2), setSeq := seq }

/-- The wake index once the pool is `s`: a record per wakeable transaction, the old one when its
content is unchanged, else a new one set at `seq` (`derive_readiness`, `Records::set_wake`). -/
def refresh (old : List Record) (s : State) (seq : Nat) : List Record :=
  s.pool.txs.filterMap fun e => (wakeable s.pool.txs s.world e).map fun c =>
    let r := recordOf s e c seq
    match old.find? (fun o => o.hash == e.hash) with
    | some o => if o.same r then o else r
    | none => r

/-- What a build gets: the pool's head, the read table's sequence once it took the view, the
environment, the Ready transactions best first, and the successors keyed by the transaction's
lane and nonce, with their Ready standings and own unmet conditions (`BuildView`). -/
structure View where
  parent : Nat
  seq : Nat
  env : Env
  txs : List (Tx × Standing)
  successors : List (Tx × Standing × List Bool)

/-- The Ready transactions of `s`, best first. -/
def readyList (s : State) : List (Tx × Standing) :=
  let es := s.pool.txs
  ((es.filter (ready es s.world)).mergeSort
    (fun a b => !decide ((standing es s.world a).lt (standing es s.world b)))).map
    (fun e => (e.tx, standing es s.world e))

/-- Scan the whole pool, with no lane index. The target must have no gap and follow a wakeable
head. Check every entry between them, including the target, for funds and non-state blockers. -/
def successor (es : List Entry) (w : World) (e : Entry) : Bool :=
  contiguous es w e && (laneOf es e).any fun h =>
    decide (h.nonce < e.nonce) && (wakeable es w h).isSome &&
    (lanePrefix es e).all fun u =>
      decide (u.nonce ≤ h.nonce) ||
        (!(waits es w u).funds && (live w u).all fun (p, k, holds) =>
          holds || (k == .predicate && p.key.isState))

def successorList (s : State) : List (Tx × Standing × List Bool) :=
  let es := s.pool.txs
  (es.filter (successor es s.world)).map fun e =>
    (e.tx, { standing es s.world e with ready := true }, (live s.world e).map (fun x => !x.2.2))

/-- The check refusals a transaction in this model can receive. -/
inductive CheckRefusal where
  | missingExpiry
  | expired (index bound : Nat)
  | expiryTooFar (index bound : Nat)
  | replayed
  | nonceTooLow (nonce nextNonce : Nat)
  | insufficientFunds (account : Addr) (balance cost : Nat)
  deriving DecidableEq, Repr

inductive Refusal where
  | check (r : CheckRefusal)
  | pool (r : PoolRefusal)
  deriving DecidableEq, Repr

/-- A submission here is checked at the pool's head. Worker failures are exercised separately
by the Rust driver, not refusals of the transaction. -/
inductive Verdict where
  | held
  | refused (r : Refusal)
  deriving DecidableEq, Repr

/-- `Validity::check_expiry` rounds 60 seconds up to a whole number of blocks. -/
def maxExpiryBlocks (intervalMs : Nat) : Nat := (60000 + intervalMs - 1) / intervalMs

def replayed (w : World) (t : Tx) : Bool :=
  match t.replaySlot with
  | .oneTimeId id => decide (w.env.timestamp < (w.oneTimeIdExpiries.lookup id).getD 0)
  | _ => false

/-- The tightest block-number upper bound and the first predicate giving it. -/
def Tx.lastBlock (t : Tx) : Option (Nat × Nat) :=
  (t.predicates.zipIdx.filterMap fun (p, i) => match p.subject, p.op with
    | .number, .lt => some (p.value - 1, i)
    | .number, .le | .number, .eq => some (p.value, i)
    | _, _ => none).minOn? Prod.fst

/-- The check's refusal of `t` at `w`, if any, in the check's order: expiry, nonce, funds. -/
def checkTx (w : World) (t : Tx) : Option CheckRefusal :=
  let expiry : Option CheckRefusal :=
    if t.predicates.isEmpty then none else
    match t.lastBlock with
    | none => some .missingExpiry
    | some (last, i) =>
      if last < w.env.number then some (.expired i last)
      else if w.env.number + maxExpiryBlocks w.blockIntervalMs < last then some (.expiryTooFar i last)
      else none
  if expiry.isSome then expiry
  else if replayed w t then some .replayed
  else if replaySlotConsumed w t then some (.nonceTooLow t.nonce ((t.lane.nextNonce w).getD 0))
  else (shortfall w t).map (fun a => .insufficientFunds a (w.account a).balance (cost t w.env a))

/-- Removed transactions, with the transaction each hash named before the input. -/
def removedTxs (es : List Entry) (r : Removed) : List (Tx × Removal) :=
  es.filterMap fun e => (r.find? (·.1 == e.hash)).map (fun x => (e.tx, x.2))

structure Actor where
  s : State
  ring : List Applied
  tableHead : Nat := 0
  seq : Nat := 0
  wake : List Record := []
  /-- Transactions to recheck once the message ends. -/
  rechecks : List Tx := []
  /-- Batches the workers have yet to return, oldest first. -/
  inflight : List (List Tx) := []

namespace Actor

/-- An empty pool at `start` (`Actor::new`). -/
def init (c : Config) (start : Block) : Actor :=
  { s := { config := c, world := start.world }, ring := [⟨start, []⟩] }

def head (A : Actor) : Nat := (A.ring.getLast?.map (·.block.hash)).getD 0

/-- The transactions a write to `k` wakes, for a build on `parent` whose view the pool took at
`seq`, the write moving the value from `old` to `new` (`ReadTable::wakeables`, then
`KeyWakeables::wake`). -/
def wakeAt (A : Actor) (k : Key) (parent seq old new : Nat) : List Record :=
  if A.tableHead != parent then [] else
  A.wake.filter fun r =>
    r.waitsOn.key == k && decide (r.setSeq ≤ seq) && !r.waitsOn.holds old && r.waitsOn.holds new

/-- One pool input, its wake records set at `seq`. -/
def feed (A : Actor) (seq : Nat) (i : Input) : Actor × Option Admission × List (Tx × Removal) :=
  let (s, a, r) := A.s.apply i
  ({ A with s, wake := refresh A.wake s seq }, a, removedTxs A.s.pool.txs r)

/-- Inputs in order, their wake records set at `seq`. -/
def feedAll (seq : Nat) : Actor → List Input → Actor × List (Option Admission) × List (Tx × Removal)
  | A, [] => (A, [], [])
  | A, i :: is =>
    let (A, a, g) := A.feed seq i
    let (A, as, gs) := feedAll seq A is
    (A, a :: as, g ++ gs)

/-- Inputs recorded in one write to the read table, at the pool's head `head` after them
(`ReadTable::apply`): the sequence moves once. -/
def applyAll (A : Actor) (head : Nat) (inputs : List Input) :
    Actor × List (Option Admission) × List (Tx × Removal) :=
  let (A', as, gone) := feedAll (A.seq + 1) A inputs
  ({ A' with tableHead := head, seq := A.seq + 1 }, as, gone)

/-- Queues what left to be rechecked, and returns what a reorg would recheck, the included
transactions (`Actor::react`), then what left for good: replay slot consumed, expired, replaced,
evicted or rejected. Rust keeps no trace of the latter; the model returns them for the proofs. -/
def react (A : Actor) (gone : List (Tx × Removal)) :
    Actor × List (Tx × Removal) × List (Tx × Removal) :=
  let again := gone.filter (fun (_, why) => why == .recheck || why == .resync)
  let undone := gone.filter (fun (_, why) => why == .included)
  let dropped :=
    gone.filter (fun (_, why) => !(why == .included || why == .recheck || why == .resync))
  ({ A with rechecks := A.rechecks ++ again.map (·.1) }, undone, dropped)

/-- `applyAll`, then `react` (`Actor::absorb` over a batch). -/
def absorb (A : Actor) (head : Nat) (inputs : List Input) :
    Actor × List (Option Admission) × List (Tx × Removal) × List (Tx × Removal) :=
  let (A, as, gone) := A.applyAll head inputs
  let (A, undone, dropped) := A.react gone
  (A, as, undone, dropped)

/-- The last index of the ring holding block `h` (`rposition`). -/
def ringIndex (ring : List Applied) (h : Nat) : Option Nat :=
  ((ring.zipIdx.filter (fun (a, _) => a.block.hash == h)).getLast?).map (·.2)

/-- Walks parent links from a block to the ring, at most `fuel` blocks (`Actor::walk`): the
index of the block both chains share and the blocks to apply, newest first, or `none` when the
walk is lost. -/
def walk (bs : Blocks) (c : Chain) (ring : List Applied) :
    Nat → Nat → Option Block → List Block → Option (Nat × List Block)
  | fuel, h, next, blocks =>
    match ringIndex ring h with
    | some fork => some (fork, blocks)
    | none =>
      match fuel with
      | 0 => none
      | fuel + 1 =>
        match next <|> c.block bs h with
        | none => none
        | some b => walk bs c ring fuel b.parent none (blocks ++ [b])

/-- What left the actor's records in a sync without a recheck: the included transactions of ring
entries aged past the ring's depth or trimmed past `retainCap`, and what the blocks rewound or
applied removed for good. -/
structure Gone where
  aged : List Tx := []
  dropped : List (Tx × Removal) := []

/-- Rewinds the head block (`sync`, `Walk::Joins`): the pool moves back to its parent, and the
transactions the block included, if the ring still keeps them, are rechecked. -/
def rewind (A : Actor) : Actor × List (Tx × Removal) :=
  match A.ring.dropLast.getLast?, A.ring.getLast? with
  | some parent, some abandoned =>
    let A := { A with ring := A.ring.dropLast }
    let (A, _, _, dropped) := A.absorb parent.block.hash [.step parent.block.world false [] []]
    ({ A with rechecks := A.rechecks ++ abandoned.included }, dropped)
  | _, _ => (A, [])

def rewinds : Nat → Actor → Actor × List (Tx × Removal)
  | 0, A => (A, [])
  | n + 1, A =>
    let (A, d) := A.rewind
    let (A, d') := rewinds n A
    (A, d ++ d')

/-- Drops the oldest entry of a ring past the ring's depth. Returns the ring and what that entry
kept. -/
def age : List Applied → List Applied × List Tx
  | oldest :: rest =>
    if reorgDepth + 1 < (oldest :: rest).length then (rest, oldest.included)
    else (oldest :: rest, [])
  | [] => ([], [])

/-- Keeps an entry just applied (`Actor::retain`): pushes it, drops the oldest entry past the
ring's depth, then trims the ring to `cap` bytes of included transactions. Returns the ring and
what the dropped and trimmed entries kept, which a reorg no longer rechecks. -/
def retain (cap : Nat) (ring : List Applied) (a : Applied) : List Applied × List Tx :=
  let (ring, aged) := age (ring ++ [a])
  let (ring, trimmed) := trimRetained cap ring
  (ring, aged ++ trimmed)

/-- Applies `b`, a child of the head, and keeps it in the ring with what it included. Returns
what the ring no longer keeps, and what the block removed for good. -/
def extend (A : Actor) (b : Block) : Actor × List Tx × List (Tx × Removal) :=
  let (A, _, undone, dropped) := A.absorb b.hash [.step b.world true b.included b.oneTimeIds]
  let (ring, aged) := retain (retainCap A.s.config) A.ring ⟨b, undone.map (·.1)⟩
  ({ A with ring }, aged, dropped)

def extendAll : List Block → Actor → Actor × List Tx × List (Tx × Removal)
  | [], A => (A, [], [])
  | b :: rest, A =>
    let (A, aged, dropped) := A.extend b
    let (A, aged', dropped') := extendAll rest A
    (A, aged ++ aged', dropped ++ dropped')

/-- Moves the pool to `target` (`Actor::sync`). -/
def sync (bs : Blocks) (c : Chain) (A : Actor) (target : Block) : Actor × Gone :=
  match walk bs c A.ring reorgDepth target.hash (some target) [] with
  | some (fork, blocks) =>
    let (A, dropped) := rewinds (A.ring.length - (fork + 1)) A
    let (A, aged, dropped') := extendAll blocks.reverse A
    (A, { aged, dropped := dropped ++ dropped' })
  | none =>
    let A := { A with rechecks := A.rechecks ++ A.ring.flatMap Applied.included, ring := [] }
    let (A, _, _, _) := A.absorb target.hash [.resync target.world]
    ({ A with ring := [⟨target, []⟩] }, {})

/-- `Mempool::ADMIT_BATCH` transactions per worker job, except possibly the last. -/
def batches (xs : List Tx) : List (List Tx) :=
  if _h : xs = [] then [] else xs.take 100 :: batches (xs.drop 100)
termination_by xs.length
decreasing_by simp; have := List.length_pos_iff.mpr _h; omega

/-- Hands the rechecks of the message to the workers (`Actor::flush_rechecks`). -/
def flush (A : Actor) : Actor :=
  if A.rechecks.isEmpty then A
  else { A with inflight := A.inflight ++ batches A.rechecks, rechecks := [] }

/-- The block at the pool's head. -/
def headWorld (A : Actor) : World := ((A.ring.getLast?.map (·.block.world)).getD A.s.world)

end Actor

inductive Msg where
  /-- The node's head may have moved (`Mempool::chain_changed`). -/
  | chain (c : Chain)
  /-- A build on `parent` at time `timestamp` with base fee `baseFeePerGas` (`Mempool::build`). -/
  | build (c : Chain) (parent timestamp baseFeePerGas : Nat)
  /-- What a build on `parent` rejected (`Mempool::report`). -/
  | report (parent : Nat) (rejected : List Nat)
  /-- Submitted transactions, checked at the pool's head (`Mempool::submit`). -/
  | submit (txs : List Tx)
  /-- A worker completed batch `index` at `head`. Workers can finish in any order.
  `order` records the transaction order observed by the driver. -/
  | rechecked (head index : Nat) (order : List Nat)

inductive Answer where
  | none
  | view (v : Option View)
  | verdicts (vs : List Verdict)
  /-- The transactions of a rechecked batch the check passed. -/
  | passed (hs : List Nat)

/-- The verdicts of a submission: the check's or the fast path's where they answered, else the
pool's admissions, in order. -/
def mergeVerdicts : List (Option Verdict) → List (Option Admission) → List Verdict
  | some v :: rest, as => v :: mergeVerdicts rest as
  | none :: rest, some .held :: as => .held :: mergeVerdicts rest as
  | none :: rest, some (.refused r) :: as => .refused (.pool r) :: mergeVerdicts rest as
  | none :: _, _ => [] -- A missing or stale admission cannot answer a submission.
  | [], _ => []

namespace Actor

/-- The read table's fast path or the check, before a submission reaches the pool. -/
def precheck (A : Actor) (t : Tx) : Option Verdict :=
  if A.s.pool.txs.any (fun e => e.hash == t.hash && decide (e.tx.predicates = t.predicates)) then
    some .held
  else (checkTx A.headWorld t).map (fun r => .refused (.check r))

/-- The driver observes the worker's order, not the pool's internal removal order.
Use it only to order the successful checks. Missing or repeated tags cannot change membership. -/
def checkedBatch (w : World) (batch : List Tx) (order : List Nat) : List Tx :=
  (batch.filter fun t => (checkTx w t).isNone).mergeSort
    (fun a b => decide (order.idxOf a.hash ≤ order.idxOf b.hash))

/-- Handles one message, then hands its rechecks to the workers (`Actor::run`). -/
def step (bs : Blocks) (A : Actor) : Msg → Actor × Answer
  | .chain c =>
    if c.head == A.head then (A, .none) else
    match c.block bs c.head with
    | some b => ((A.sync bs c b).1.flush, .none)
    | none => (A, .none)
  | .build c p ts bf =>
    let moved : Option Actor :=
      if A.head == p then some A else (c.block bs p).map (fun b => (A.sync bs c b).1)
    match moved with
    | none => (A, .view none)
    | some A0 =>
      let env := { A0.headWorld.env with timestamp := ts, baseFeePerGas := bf }
      let (A, _, _, _) := A0.absorb A0.head [.env env]
      let v : View := ⟨A.head, A.seq, A.s.world.env, readyList A.s, successorList A.s⟩
      (A.flush, .view (some v))
  | .report p rejected =>
    if p != A.head || rejected.isEmpty then (A, .none) else
    let (A, _, _, _) := A.absorb A.head (rejected.map .reject)
    (A.flush, .none)
  | .submit txs =>
    let checked := txs.map A.precheck
    let passing := (txs.zip checked).filterMap (fun (t, v) => if v.isNone then some t else none)
    if passing.isEmpty then (A, .verdicts (mergeVerdicts checked [])) else
    let (A, as, _, _) := A.absorb A.head (passing.map (.admit · false))
    (A.flush, .verdicts (mergeVerdicts checked as))
  | .rechecked atHead index order =>
    let rest := A.inflight.eraseIdx index
    match A.inflight[index]? with
    | none => (A, .passed [])
    | some batch =>
      if atHead != A.head then ({ A with inflight := rest ++ [batch] }, .passed []) else
      let ordered := checkedBatch A.headWorld batch order
      let (A, _, _, _) := { A with inflight := rest }.absorb A.head (ordered.map (.admit · false))
      (A.flush, .passed (ordered.map (·.hash)))

/-- The actor after messages `ms`. -/
def run (bs : Blocks) (A : Actor) (ms : List Msg) : Actor :=
  ms.foldl (fun A m => (A.step bs m).1) A

end Actor

end Mempool
