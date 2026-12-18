/-!
# A model of the mempool's ingress

A pure model of `crates/execution/mempool-ingress`: the outbox of each replica, bounded in bytes,
the one call each replica has in flight, its gap flag, the replica reads are forwarded to, and
the verdict each submission waits for. It follows the Rust code:

- `submit` is `Ingress::submit` once the stateless check passed: each replica gets the
  transaction (`Replica::send`). When its outbox has no room for it, the replica misses it and
  its gap flag is set, else the item goes at the end of its outbox, with a reply sender when the
  replica may lead. `refuse` is a submission the check refuses (`RefusedAtIngress`), which reaches
  no replica.
- `start` is `ReplicaTask::run` taking its next batch when no call is in flight: the longest
  prefix of the outbox within `MAX_BATCH_TXS` items and `MAX_MESSAGE_BYTES` bytes of call, its
  first item always taken (`ReplicaTask::batch`, with `CALL_BYTES` and a comma per extra item).
  The gap flag goes with the call and is cleared (the `swap`). On an empty outbox it is a ping,
  which the `biased` select only reaches once the outbox is empty.
- `reply` is the end of `ReplicaTask::deliver`. An answer with as many verdicts as the batch has
  items goes to `answered`: a replica that may lead and answers as the leader becomes the read
  target and gives each waiting submission of the batch its verdict, the first one it gets. Any
  other answer goes to `failed`: the gap flag is set again if the call carried it or a batch,
  and the read target is cleared only if it was this replica (the compare and swap). Either way
  the batch is dropped, with its reply senders.
- A submission resolves `noLeader` once no replica holds a reply sender for it and it got no
  verdict (the channel closes), and `timeout` when its wait ends first (`tick`).

The model runs one step at a time, and a fanout to every replica is one atomic step. The proved
invariants hold per replica and per submission, not across replicas that interleave.

Submissions are numbered, as the Rust code keeps one channel per call of `submit` whatever the
transaction: the same bytes submitted twice are two submissions.

`led`, `owedNext`, `owedInflight`, `log` and `done` are ghost fields: the Rust code keeps none of
them, and no step reads them. `led` says the replica answered as the leader with no failure
since. `owedNext` says the replica missed something (a full outbox, or a failed call) that no
call started since has carried the gap flag for, and `owedInflight` says the call in flight
started while such a miss was owed, so only its success delivers the flag. `log` lists the items
the replica's outbox took, in order, and `done` those whose call ended.
-/

namespace Mempool

namespace Ingress

/-- The longest a call is around its transactions (`CALL_BYTES` in `replica.rs`). -/
def CALL_BYTES : Nat := 109

/-- The most bytes a replica takes in one call (`MAX_MESSAGE_BYTES`). -/
def MAX_MESSAGE_BYTES : Nat := 10 * 1024 * 1024

/-- The most transactions a replica takes in one call (`MAX_BATCH_TXS`). -/
def MAX_BATCH_TXS : Nat := 1024

/-- A replica's verdict on one transaction (`WireVerdict`). The tag identifies the complete
`SubmitError`, which the ingress must pass through unchanged. A failed verdict is an answer
from a leader that took no decision, unlike a failed call, which gives no verdict. -/
inductive V where
  | held
  | refused (tag : Nat)
  | failed (tag : Nat)
  deriving DecidableEq, Repr

/-- What a submission resolves to: the leader's verdict, the ingress's own refusal, or unknown
(`noLeader` or `timeout`). -/
inductive Res where
  | wire (v : V)
  | refusedAtIngress
  | noLeader
  | timeout
  deriving DecidableEq, Repr

/-- A transaction waiting for one replica (`Item`): its submission, its bytes, and whether it
carries a reply sender. -/
structure Item where
  sub : Nat
  size : Nat
  reply : Bool
  deriving DecidableEq, Repr

/-- The call in flight: its batch, and the gap flag it carries. -/
structure Call where
  batch : List Item
  gapSent : Bool

/-- One replica, as the ingress sees it. -/
structure Rep where
  mayLead : Bool
  outbox : List Item := []
  /-- The bytes of its items not delivered yet, in the outbox or in flight (the semaphore). -/
  used : Nat := 0
  gap : Bool := false
  inflight : Option Call := none
  led : Bool := false
  owedNext : Bool := false
  owedInflight : Bool := false
  log : List Item := []
  done : List Item := []

/-- The batch in flight, if any. -/
def Rep.batch (r : Rep) : List Item :=
  match r.inflight with
  | some c => c.batch
  | none => []

/-- Every item the replica has not delivered: in flight, then in its outbox. -/
def Rep.items (r : Rep) : List Item := r.batch ++ r.outbox

/-- Whether the replica owes a gap flag. -/
def Rep.owed (r : Rep) : Bool := r.owedNext || r.owedInflight

def sizes : List Item → Nat
  | [] => 0
  | it :: l => it.size + sizes l

/-- Takes items after the first while the batch has fewer than `MAX_BATCH_TXS` items and the
call stays within `MAX_MESSAGE_BYTES`, `bytes` and `count` being the call so far. -/
def takeMore (bytes count : Nat) : List Item → List Item × List Item
  | [] => ([], [])
  | it :: rest =>
    if count < MAX_BATCH_TXS ∧ bytes + 1 + it.size ≤ MAX_MESSAGE_BYTES then
      let (b, r) := takeMore (bytes + 1 + it.size) (count + 1) rest
      (it :: b, r)
    else ([], it :: rest)

/-- The next batch of an outbox and what stays (`ReplicaTask::batch`). -/
def split : List Item → List Item × List Item
  | [] => ([], [])
  | first :: rest =>
    let (b, r) := takeMore (CALL_BYTES + first.size) 1 rest
    (first :: b, r)

/-- A replica's answer to its call. -/
inductive Answer where
  | ok (leader : Bool) (verdicts : List V)
  | fail

/-- The first verdict `verdicts` gives an item of submission `h` that carries a reply sender. -/
def pick (h : Nat) : List Item → List V → Option V
  | it :: b, v :: vs => if it.sub = h ∧ it.reply = true then some v else pick h b vs
  | _, _ => none

/-- The ingress: its `n` replicas, each with an outbox of `cap` bytes, the read target, the
submissions made, their verdicts, and which replicas hold a reply sender of each. -/
structure Ing where
  n : Nat
  cap : Nat
  rep : Nat → Rep
  leader : Option Nat
  subs : List Nat
  verdict : Nat → Option Res
  holders : Nat → Nat → Bool

/-- A new ingress cannot know which deliveries its predecessor missed. Its first call to
each replica must carry a gap, even if the call is a ping. -/
def init (n cap : Nat) (mayLead : Nat → Bool) : Ing :=
  { n, cap, rep := fun j => { mayLead := mayLead j, gap := true, owedNext := true }, leader := none, subs := [],
    verdict := fun _ => none, holders := fun _ _ => false }

/-- `Replica::send`: the item fits in the outbox, or the replica misses it. -/
def send (cap : Nat) (r : Rep) (it : Item) : Rep :=
  if r.used + it.size ≤ cap then
    { r with outbox := r.outbox ++ [it], used := r.used + it.size, log := r.log ++ [it] }
  else
    { r with gap := true, owedNext := true }

/-- The replica after its call ended: the batch is dropped and its bytes given back. -/
def Rep.finish (r : Rep) (c : Call) : Rep :=
  { r with inflight := none, used := r.used - sizes c.batch, done := r.done ++ c.batch }

namespace Ing

def setRep (s : Ing) (i : Nat) (r : Rep) : Ing :=
  { s with rep := fun j => if j = i then r else s.rep j }

/-- Whether replica `j`'s outbox has room for `size` more bytes. -/
def fits (s : Ing) (j size : Nat) : Bool := decide ((s.rep j).used + size ≤ s.cap)

/-- Whether replica `i` holds an item of submission `h` with a reply sender. -/
def holds (s : Ing) (i h : Nat) : Bool :=
  decide (i < s.n) && (s.rep i).items.any (fun it => it.sub == h && it.reply)

/-- A submission with no verdict and no reply sender left resolves `noLeader`. -/
def settle (s : Ing) : Ing :=
  { s with verdict := fun h =>
      match s.verdict h with
      | some v => some v
      | none => if h ∈ s.subs ∧ ∀ j, j < s.n → s.holders h j = false then some .noLeader
        else none }

/-- Submission `h` of a transaction of `size` bytes that passed the check. -/
def submit (s : Ing) (h size : Nat) : Ing :=
  if h ∈ s.subs then s else
  settle { s with
    rep := fun j => if j < s.n then send s.cap (s.rep j) ⟨h, size, (s.rep j).mayLead⟩ else s.rep j
    subs := h :: s.subs
    holders := fun h' j =>
      if h' = h then decide (j < s.n) && (s.rep j).mayLead && s.fits j size else s.holders h' j }

/-- Submission `h`, which the check refuses for good. -/
def refuse (s : Ing) (h : Nat) : Ing :=
  if h ∈ s.subs then s else
  { s with subs := h :: s.subs,
           verdict := fun h' => if h' = h then some .refusedAtIngress else s.verdict h' }

/-- Replica `i` starts its next call, a ping when its outbox is empty. -/
def start (s : Ing) (i : Nat) : Ing :=
  if i < s.n then
    match (s.rep i).inflight with
    | some _ => s
    | none =>
      let r := s.rep i
      s.setRep i { r with outbox := (split r.outbox).2,
                          inflight := some ⟨(split r.outbox).1, r.gap⟩, gap := false,
                          owedInflight := r.owedNext, owedNext := false }
  else s

/-- The reply senders of the batch `c` of replica `i` are dropped. -/
def drop (s : Ing) (i : Nat) (c : Call) : Nat → Nat → Bool :=
  fun h j => if j = i ∧ c.batch.any (fun it => it.sub == h) then false else s.holders h j

/-- `ReplicaTask::answered`, then the batch is dropped. -/
def answered (s : Ing) (i : Nat) (c : Call) (l : Bool) (vs : List V) : Ing :=
  let r := s.rep i
  let s' := s.setRep i { r.finish c with
    led := r.led || (r.mayLead && l),
    owedNext := r.owedNext || (r.owedInflight && !c.gapSent), owedInflight := false }
  if r.mayLead && l then
    { s' with leader := some i, holders := s.drop i c,
              verdict := fun h =>
                match s.verdict h with
                | some v => some v
                | none => (pick h c.batch vs).map .wire }
  else { s' with holders := s.drop i c }

/-- `ReplicaTask::failed` and the gap flag set back, then the batch is dropped. -/
def failed (s : Ing) (i : Nat) (c : Call) : Ing :=
  let r := s.rep i
  { s.setRep i { r.finish c with
      gap := r.gap || (c.gapSent || !c.batch.isEmpty), led := false,
      owedNext := r.owedNext || r.owedInflight || !c.batch.isEmpty, owedInflight := false } with
    leader := if s.leader = some i then none else s.leader
    holders := s.drop i c }

/-- Replica `i` answers its call in flight. -/
def reply (s : Ing) (i : Nat) (a : Answer) : Ing :=
  if i < s.n then
    match (s.rep i).inflight with
    | none => s
    | some c =>
      settle (match a with
        | .ok l vs => if vs.length = c.batch.length then s.answered i c l vs else s.failed i c
        | .fail => s.failed i c)
  else s

/-- Submission `h` stops waiting: one call timeout passed. -/
def tick (s : Ing) (h : Nat) : Ing :=
  { s with verdict := fun h' =>
      if h' = h ∧ h ∈ s.subs ∧ s.verdict h = none then some .timeout else s.verdict h' }

/-- Where a read is forwarded (`Ingress::forward`). -/
def read (s : Ing) : Option Nat := s.leader

end Ing

inductive Op where
  | submit (h size : Nat)
  | refuse (h : Nat)
  | start (i : Nat)
  | reply (i : Nat) (a : Answer)
  | tick (h : Nat)

def Ing.step (s : Ing) : Op → Ing
  | .submit h size => s.submit h size
  | .refuse h => s.refuse h
  | .start i => s.start i
  | .reply i a => s.reply i a
  | .tick h => s.tick h

/-- The states some steps reach from the start. -/
inductive Reach : Ing → Prop
  | init (n cap : Nat) (mayLead : Nat → Bool) : Reach (init n cap mayLead)
  | step {s : Ing} (op : Op) : Reach s → Reach (s.step op)

end Ingress

end Mempool
