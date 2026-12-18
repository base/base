import Mempool.Actor

/-!
# A model of the builder's pick from the mempool

A pure model of `MempoolSelection` (`crates/execution/payload/src/mempool.rs`): the Ready
transactions of a build's view in the pool's order, merged with the Parked transactions the
block's own writes wake, each at its standing. This model covers initial offers and skips.
`Selection.Eligibility` and `Selection.Lane` separately model predicate checks and nonce order:

- `pop` takes a woken transaction first only when it stands strictly above the next Ready one,
  and drops a candidate of a skipped lane lazily, Ready or woken.
- `skip` leaves a lane out of the block.
- `wake` does nothing when the write leaves the value as it was, and then does not mark the key
  written. On the first write to a key it copies the records filed under it that were set by the
  view's sequence (`ReadTable::wakeables`, `KeyWakeables { max_seq }`). It returns the records
  whose condition the write makes true (`KeyWakeables::wake`), removes them from the copy, and
  queues each one whose lane is not skipped, at its standing at the block's base fee
  (`Wakeable::standing`).
- `explains` and `conditionsHold` read which keys the block wrote, as `explains_evm_failure` and
  `conditions_hold` do.

The wake index the selection copies from is the actor's (`Actor.wake`, with its `Record`s) when
the read table is at the view's parent, else empty, read once: the model assumes the read table
does not change while the block is built. A write to the table after the view only sets records
past the view's sequence, which a wake never returns, or drops records of transactions the build
will not see.

Not modelled: the EVM. `wake_by_state` and `wake_by_transitions` become plain `wake` calls, one
per key a transaction or the system writes. The `BinaryHeap` index tie-break is left out: in a
reachable pool no two transactions share an arrival and a nonce, so standings are distinct, and
the best woken record is the first maximal one.

`queued` is a ghost field: every record the selection ever queued, in order. The Rust code keeps
no such list. It only states what the proofs count.
-/

namespace Mempool

namespace Selection

/-- A Ready transaction of the view (`Candidate`). -/
structure Cand where
  hash : Nat
  lane : LaneKey
  nonce : Nat
  standing : Standing

/-- What `pop` returns: a transaction, its standing, and whether a write woke it. -/
structure Popped where
  hash : Nat
  lane : LaneKey
  nonce : Nat
  standing : Standing
  woken : Bool

/-- The selection's state. -/
structure Sel where
  baseFeePerGas : Nat
  /-- The view's sequence: a wake never returns a record set after it. -/
  seq : Nat
  /-- The wake index the selection copies from: the actor's at the view's parent. -/
  index : List Record
  /-- The storage slots of the L1 fee parameters, whose write explains a lack of funds. -/
  l1Slots : List Nat
  /-- The view's Ready transactions not popped yet, best first. -/
  ready : List Cand
  /-- The woken records not popped yet (`woken`). -/
  woken : List Record
  /-- Each key the block wrote, with what is left of its records (`by_key`). -/
  table : Key → Option (List Record)
  skipped : List LaneKey
  /-- Ghost: every record queued so far. -/
  queued : List Record

/-- The selection at the start of a block (`MempoolSelection::new`). -/
def start (baseFeePerGas seq : Nat) (l1Slots : List Nat) (ready : List Cand) (index : List Record) :
    Sel :=
  { baseFeePerGas, seq, index, l1Slots, ready, woken := [], table := fun _ => none, skipped := [],
    queued := [] }

/-- The selection for a build's view, waking from the actor `A`: the wake index is the actor's
only when its read table is at the view's parent (`ReadTable::wakeables`). -/
def ofView (A : Actor) (v : View) (baseFeePerGas : Nat) (l1Slots : List Nat) : Sel :=
  start baseFeePerGas v.seq l1Slots (v.txs.map (fun (t, st) => ⟨t.hash, t.lane, t.nonce, st⟩))
    (if A.tableHead = v.parent then A.wake else [])

/-- The best record and the others: the first one no other stands strictly above. -/
def best (baseFeePerGas : Nat) : List Record → Option (Record × List Record)
  | [] => none
  | r :: rest =>
    match best baseFeePerGas rest with
    | none => some (r, [])
    | some (m, others) =>
      if decide ((r.standing baseFeePerGas).lt (m.standing baseFeePerGas)) then some (m, r :: others)
      else some (r, rest)

namespace Sel

/-- Whether the block wrote `k`. -/
def written (s : Sel) (k : Key) : Bool := (s.table k).isSome

/-- The records filed under `k` that the selection may still wake: what is left of its copy, or
on the first write the records set by the view's sequence. -/
def copy (s : Sel) (k : Key) : List Record :=
  match s.table k with
  | some rs => rs
  | none => s.index.filter (fun r => r.waitsOn.key == k && decide (r.setSeq ≤ s.seq))

/-- Whether the next candidate is the best woken record: there is one, and it stands strictly
above the next Ready candidate, if any. -/
def wokenFirst (s : Sel) : Bool :=
  match s.ready.head?, best s.baseFeePerGas s.woken with
  | _, none => false
  | none, some _ => true
  | some c, some (r, _) => decide (c.standing.lt (r.standing s.baseFeePerGas))

/-- Takes the next candidate, the best woken record or the next Ready one, whatever its lane. -/
def next (s : Sel) : Option (Sel × Popped) :=
  if s.wokenFirst then
    (best s.baseFeePerGas s.woken).map fun (r, others) =>
      ({ s with woken := others }, ⟨r.hash, r.lane, r.nonce, r.standing s.baseFeePerGas, true⟩)
  else
    match s.ready with
    | [] => none
    | c :: rest => some ({ s with ready := rest }, ⟨c.hash, c.lane, c.nonce, c.standing, false⟩)

/-- Takes at most `fuel` candidates until one is outside the skipped lanes. -/
def popAux : Nat → Sel → Sel × Option Popped
  | 0, s => (s, none)
  | fuel + 1, s =>
    match s.next with
    | none => (s, none)
    | some (s', c) => if s.skipped.contains c.lane then popAux fuel s' else (s', some c)

/-- The best transaction left that is not in a skipped lane (`pop`). Each round removes a
candidate, so as many rounds as candidates find it. -/
def pop (s : Sel) : Sel × Option Popped := popAux (s.ready.length + s.woken.length) s

/-- Leaves `lane` out of the block (`skip`). -/
def skip (s : Sel) (lane : LaneKey) : Sel := { s with skipped := lane :: s.skipped }

/-- Whether a write from `old` to `new` wakes `r`: its condition fails before and holds after. -/
def hit (old new : Nat) (r : Record) : Bool := !r.waitsOn.holds old && r.waitsOn.holds new

/-- A write to `k` from `old` to `new` (`wake`). -/
def wake (s : Sel) (k : Key) (old new : Nat) : Sel :=
  if old = new then s else
  let copy := s.copy k
  let queue := (copy.filter (hit old new)).filter (fun r => !s.skipped.contains r.lane)
  { s with table := fun k' => if k' = k then some (copy.filter (fun r => !hit old new r))
                              else s.table k',
           woken := s.woken ++ queue, queued := s.queued ++ queue }

/-- Whether a write of the block explains an EVM failure of kind `kind` (0: a lack of funds, 1:
a nonce too low, anything else: another failure) of a transaction from `sender` paid by `payer`
(`explains_evm_failure`). -/
def explains (s : Sel) (kind : Nat) (sender payer : Addr) : Bool :=
  match kind with
  | 0 => s.written (.balance sender) || s.written (.balance payer) ||
      s.l1Slots.any (fun x => s.written (.storage x))
  | 1 => s.written (.nonce sender)
  | _ => false

/-- Whether every condition, each with its truth at the parent, holds on the block's state,
whose values are `value` (`conditions_hold`). Only a condition on a key the block wrote is read.
A written key that is not state is passed over, as the Rust code does. -/
def conditionsHold (s : Sel) (conditions : List (Condition × Bool)) (value : Key → Nat) : Bool :=
  conditions.all fun (c, atParent) =>
    if s.written c.key then (if c.key.isState then c.holds (value c.key) else true) else atParent

end Sel

/-- What a build does to the selection. Questions (`explains`, `conditionsHold`) change nothing,
so they are asked of the state between operations. -/
inductive Op where
  | pop
  | skip (lane : LaneKey)
  | wake (k : Key) (old new : Nat)

def Sel.step (s : Sel) : Op → Sel × Option Popped
  | .pop => s.pop
  | .skip l => (s.skip l, none)
  | .wake k old new => (s.wake k old new, none)

/-- The selection after `ops`, with everything they popped, in order. -/
def run (s : Sel) : List Op → Sel × List Popped
  | [] => (s, [])
  | op :: ops =>
    let (s', p) := s.step op
    let (s'', ps) := run s' ops
    (s'', p.toList ++ ps)

/-- The value of `k` after `ops`, from `v`: the new value of the last write to `k`. -/
def final (k : Key) : Nat → List Op → Nat
  | v, [] => v
  | v, .wake k' _ new :: rest => final k (if k' = k then new else v) rest
  | v, _ :: rest => final k v rest

/-- The writes to `k` in `ops` form a chain from `v`: each write's old value is the value the
last write to `k` left, or `v` before the first one. A block's writes form one. -/
def Consistent (k : Key) : Nat → List Op → Prop
  | _, [] => True
  | v, .wake k' old new :: rest => (k' = k → old = v) ∧ Consistent k (if k' = k then new else v) rest
  | v, _ :: rest => Consistent k v rest

end Selection

end Mempool
