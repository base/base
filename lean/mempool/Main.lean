import Lean.Data.Json
import Mempool.Pool
import Mempool.Actor
import Mempool.Selection
import Mempool.Selection.Eligibility
import Mempool.Ingress

/-!
The model as a process for the differential tests: one JSON input per line on stdin, one JSON
answer per line on stdout. The first line is `init`. See `tests/lean_model.rs` in
`crates/execution/mempool` for the format. A first line with an `op` starts another session:
`flips` answers which conditions a change of a value flips, `actor` drives the actor model
of `Mempool/Actor.lean` (see `tests/lean_actor.rs` in `crates/execution/mempool-actor`), and
`selection` drives the model of the builder's pick of `Mempool/Selection.lean` (see
`tests/mempool_selection.rs` in `crates/execution/payload`), `eligibility` drives the spec of
`Mempool/Selection/Eligibility.lean` on the checks and writes of the same test in repark mode, and
`ingress` drives the model of the ingress of `Mempool/Ingress.lean` (see `tests/lean_ingress.rs` in
`crates/execution/mempool-ingress`).
-/

open Lean Mempool

def field (j : Json) (k : String) [FromJson α] : Except String α := j.getObjValAs? α k

def optField (j : Json) (k : String) [FromJson α] : Except String (Option α) :=
  match j.getObjValD k with
  | .null => pure none
  | v => some <$> fromJson? v

/-- A number, or a decimal string for one beyond 64 bits, which the test cannot write as a JSON
number. -/
def natOf : Json → Except String Nat
  | .str s => match s.toNat? with
    | some n => pure n
    | none => throw s!"not a number: {s}"
  | j => fromJson? j

def natField (j : Json) (k : String) : Except String Nat := natOf (j.getObjValD k)

def parseEnv (j : Json) : Except String Env := do
  pure { number := ← field j "number", timestamp := ← field j "timestamp",
         baseFeePerGas := ← field j "base_fee_per_gas", l1Num := ← field j "l1_num", l1Den := ← field j "l1_den",
         opNum := ← field j "op_num", opDen := ← field j "op_den",
         opConst := ← field j "op_const", rules := ← field j "rules" }

def parseWorld (j : Json) : Except String World := do
  let accounts : List (List Json) := (← field j "accounts" : Array (List Json)).toList
  let accounts ← accounts.mapM (·.mapM natOf)
  let storage : List (List Nat) := (← field j "storage" : Array (List Nat)).toList
  pure {
    accounts := accounts.filterMap fun
      | [a, balance, nonce, code] => some (a, { balance, nonce, code })
      | _ => none
    storage := storage.filterMap fun
      | [s, v] => some (s, v)
      | _ => none
    env := ← parseEnv (j.getObjValD "env") }

def parseSubject (kind : String) (arg : Nat) (field : Field) : Except String Subject :=
  match kind with
  | "balance" => pure (.balance arg)
  | "nonce" => pure (.nonce arg)
  | "storage" => pure (.storage arg field)
  | "number" => pure .number
  | _ => throw s!"unknown subject {kind}"

def parseOp : String → Except String Op
  | "lt" => pure .lt | "le" => pure .le | "eq" => pure .eq
  | "ne" => pure .ne | "gt" => pure .gt | "ge" => pure .ge
  | op => throw s!"unknown op {op}"

def parsePredicate (j : Json) : Except String Predicate := do
  pure { subject := ← parseSubject (← field j "key") (← field j "arg")
           ⟨← field j "offset", ← field j "width"⟩,
         op := ← parseOp (← field j "op"), value := ← field j "value" }

def parseTx (j : Json) : Except String Tx := do
  let oneTimeId : Option Nat ← optField j "one_time_id"
  let predicates : Array Json ← field j "predicates"
  let nonce : Nat ← field j "nonce"
  let channel : Option Nat ← optField j "channel"
  pure { hash := ← field j "hash", sender := ← field j "sender", payer := ← optField j "payer",
         replaySlot := match oneTimeId, channel with
           | some id, _ => .oneTimeId id
           | none, some storageSlot => .channel storageSlot nonce
           | none, none => .nonce nonce,
         maxFeePerGas := ← natField j "max_fee_per_gas", maxPriorityFeePerGas := ← natField j "max_priority_fee_per_gas", gas := ← field j "gas",
         value := ← natField j "value", coinbaseTip := ← natField j "coinbase_tip",
         size := ← field j "size",
         l1 := ← field j "l1", first := ← field j "first", last := ← optField j "last",
         predicates := (← predicates.toList.mapM parsePredicate) }

def parseInput (j : Json) : Except String Input := do
  match (← field j "op" : String) with
  | "admit" => pure (.admit (← parseTx (j.getObjValD "tx")) (← field j "stale"))
  | "step" => pure (.step (← parseWorld (j.getObjValD "world")) (← field j "extend")
      (← field j "included" : Array Nat).toList (← field j "one_time_ids" : Array Nat).toList)
  | "env" => pure (.env (← parseEnv (j.getObjValD "env")))
  | "reject" => pure (.reject (← field j "hash"))
  | "resync" => pure (.resync (← parseWorld (j.getObjValD "world")))
  | op => throw s!"unknown op {op}"

def parseConfig (j : Json) : Except String Config := do
  pure { regCount := ← field j "reg_count", regBytes := ← field j "reg_bytes",
         valCount := ← field j "val_count", valBytes := ← field j "val_bytes",
         maxAccount := ← field j "max_account", bump := ← field j "bump",
         maxScan := ← field j "max_scan" }

def poolRefusalStr : PoolRefusal → String
  | .replaySlotConsumed n nextNonce => s!"replay_slot_consumed:{n}:{nextNonce}"
  | .expired .window => "expired:window"
  | .expired (.predicate i) => s!"expired:predicate:{i}"
  | .accountFull a limit => s!"account_full:{a}:{limit}"
  | .poolFull none => "pool_full"
  | .poolFull (some m) => s!"pool_full:{m}"
  | .replacementUnderpriced minMaxFeePerGas minMaxPriorityFeePerGas => s!"replacement_underpriced:{minMaxFeePerGas}:{minMaxPriorityFeePerGas}"
  | .insufficientFunds a balance cost => s!"insufficient_funds:{a}:{balance}:{cost}"
  | .otherPredicates => "other_predicates"

def admissionStr : Admission → String
  | .held => "held"
  | .stale => "stale"
  | .refused r => s!"refused:pool:{poolRefusalStr r}"

def removalStr : Removal → String
  | .included => "included" | .replaySlotConsumed => "replay_slot_consumed" | .expired => "expired"
  | .replaced => "replaced" | .evicted => "evicted" | .rejected => "rejected" | .recheck => "recheck"
  | .resync => "resync"

def keyStr : Key → String
  | .balance a => s!"balance:{a}" | .nonce a => s!"nonce:{a}" | .storage s => s!"storage:{s}"
  | .timestamp => "timestamp" | .number => "number" | .baseFeePerGas => "base_fee_per_gas"

def fieldStr (f : Field) : String := s!"{f.offset}:{f.width}"

def testStr : Test → String
  | .below t => s!"below:{t}" | .notBelow t => s!"not_below:{t}"
  | .equal v => s!"equal:{v}" | .notEqual v => s!"not_equal:{v}"

/-- Every derived value the differential test compares. -/
def observe (s : State) (a : Option Admission) (r : Removed) : Json :=
  let es := s.pool.txs
  let w := s.world
  let waitBits (x : Waits) : Nat :=
    (if x.belowBaseFee then 1 else 0) + (if x.funds then 2 else 0) + (if x.condition then 4 else 0)
  let readyList := (es.filter (ready es w)).mergeSort
    (fun a b => !decide ((standing es w a).lt (standing es w b)))
  let usage (v : Bool) :=
    let held := es.filter (fun e => e.tx.validity == v)
    Json.arr #[toJson held.length, toJson (held.map (·.tx.poolSize)).sum]
  Json.mkObj [
    ("admission", match a with | some a => toJson (admissionStr a) | none => Json.null),
    ("removed", toJson (r.map (fun (h, why) => Json.arr #[toJson h, toJson (removalStr why)]))),
    ("txs", toJson (es.map (fun e =>
      Json.arr #[toJson e.hash, toJson (ready es w e), toJson (waitBits (waits es w e))]))),
    ("ready", toJson (readyList.map (fun e =>
      let st := standing es w e
      -- A rank can pass 64 bits, which the test reads only as a string.
      Json.arr #[toJson e.hash, toJson (toString st.rank), toJson st.arrival, toJson st.nonce]))),
    ("wake", toJson (es.filterMap (fun e => (wakeable es w e).map (fun p =>
      Json.arr #[toJson e.hash, toJson (keyStr p.key), toJson (fieldStr p.field),
        toJson (testStr p.test)])))),
    ("usage", Json.arr #[usage false, usage true])]

partial def loop (stdin : IO.FS.Stream) (stdout : IO.FS.Stream) (s : State) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  match Json.parse line >>= parseInput with
  | .error e => throw (IO.userError s!"bad input: {e}")
  | .ok input =>
    let (s, a, r) := s.apply input
    stdout.putStrLn (observe s a r).compress
    stdout.flush
    loop stdin stdout s

def parseTest (j : Json) : Except String Test := do
  let v ← natField j "value"
  match (← field j "test" : String) with
  | "below" => pure (.below v) | "not_below" => pure (.notBelow v)
  | "equal" => pure (.equal v) | "not_equal" => pure (.notEqual v)
  | t => throw s!"unknown test {t}"

/-- The indices of the conditions whose truth differs between values `a` and `b` of their key,
by the definition, which `Thresholds::flips` finds by threshold. -/
def flipsAnswer (j : Json) : Except String Json := do
  let conditions ← (← field j "conditions" : Array Json).toList.mapM fun c => do
    pure ({ key := .number, field := ⟨← field c "offset", ← field c "width"⟩,
            test := ← parseTest c } : Condition)
  let a ← natField j "a"
  let b ← natField j "b"
  let flipped := (conditions.zipIdx.filter (fun (c, _) => c.holds a != c.holds b)).map (·.2)
  pure (Json.mkObj [("flips", toJson flipped)])

def parseBlock (j : Json) : Except String Block := do
  pure { hash := ← field j "hash", parent := ← field j "parent",
         world := { (← parseWorld (j.getObjValD "world")) with
           blockIntervalMs := ← field j "block_interval_ms"
           oneTimeIdExpiries := (← field j "one_time_id_expiries" : Array (Nat × Nat)).toList },
         included := (← field j "included" : Array Nat).toList,
         oneTimeIds := (← field j "one_time_ids" : Array Nat).toList }

def parseChain (j : Json) : Except String Chain := do
  pure { head := ← field j "head", holds := (← field j "holds" : Array Nat).toList }

def parseKey (s : String) : Except String Key :=
  match s.splitOn ":" with
  | ["balance", a] => (Key.balance ·) <$> natOf (.str a)
  | ["nonce", a] => (Key.nonce ·) <$> natOf (.str a)
  | ["storage", a] => (Key.storage ·) <$> natOf (.str a)
  | ["timestamp"] => pure .timestamp
  | ["number"] => pure .number
  | ["base_fee_per_gas"] => pure .baseFeePerGas
  | _ => throw s!"unknown key {s}"

def parseMsg (j : Json) : Except String Msg := do
  match (← field j "msg" : String) with
  | "chain" => pure (.chain (← parseChain j))
  | "build" => pure (.build (← parseChain j) (← field j "parent") (← field j "timestamp")
      (← field j "base_fee_per_gas"))
  | "report" => pure (.report (← field j "parent") (← field j "rejected" : Array Nat).toList)
  | "submit" => pure (.submit (← (← field j "txs" : Array Json).toList.mapM parseTx))
  | "rechecked" => pure (.rechecked (← field j "head") (← field j "index")
      (← field j "order" : Array Nat).toList)
  | m => throw s!"unknown message {m}"

def checkRefusalStr : CheckRefusal → String
  | .missingExpiry => "missing_expiry"
  | .expired i bound => s!"expired:{i}:{bound}"
  | .expiryTooFar i bound => s!"expiry_too_far:{i}:{bound}"
  | .replayed => "replayed"
  | .nonceTooLow n nextNonce => s!"nonce_too_low:{n}:{nextNonce}"
  | .insufficientFunds a balance cost => s!"insufficient_funds:{a}:{balance}:{cost}"

def verdictStr : Verdict → String
  | .held => "held"
  | .refused (.pool r) => admissionStr (.refused r)
  | .refused (.check r) => s!"refused:check:{checkRefusalStr r}"

def standingJson (h : Nat) (st : Standing) : Json :=
  Json.arr #[toJson h, toJson (toString st.rank), toJson st.arrival, toJson st.nonce]

/-- Everything the actor test compares after a message. -/
def observeActor (A : Actor) (answer : Answer) : Json :=
  let es := A.s.pool.txs
  Json.mkObj [
    ("head", toJson A.head), ("seq", toJson A.seq), ("table_head", toJson A.tableHead),
    ("txs", toJson (es.map (fun e => Json.arr #[toJson e.hash, toJson (ready es A.s.world e)]))),
    ("inflight", toJson (A.inflight.map (·.map Tx.hash))),
    ("view", match answer with
      | .view (some v) => Json.mkObj [("parent", toJson v.parent), ("seq", toJson v.seq),
          ("txs", toJson (v.txs.map (fun (t, st) => standingJson t.hash st))),
          ("successors", toJson (v.successors.map fun (t, st, unmet) =>
            Json.mkObj [("sender", toJson t.sender), ("nonce", toJson t.nonce),
              ("standing", standingJson t.hash st), ("ready", toJson st.ready), ("unmet", toJson unmet)]))]
      | _ => Json.null),
    ("verdicts", match answer with
      | .verdicts vs => toJson (vs.map verdictStr)
      | _ => Json.null),
    ("passed", match answer with
      | .passed hs => toJson hs
      | _ => Json.null)]

/-- The hashes each wake query returns. -/
def wakes (A : Actor) (j : Json) : Except String Json := do
  let queries ← (← field j "queries" : Array Json).toList.mapM fun q => do
    let k ← parseKey (← field q "key")
    pure ((A.wakeAt k (← field q "parent") (← field q "seq") (← natField q "old")
      (← natField q "new")).map (·.hash))
  pure (Json.mkObj [("wakes", toJson queries)])

/-- The actor session: the first line names the pool's configuration and the start block, each
next line is a block the run adds, a message, or wake queries. -/
partial def actorSession (stdin stdout : IO.FS.Stream) (blocks : List Block) (A : Actor) :
    IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  let bs : Blocks := fun h => blocks.find? (·.hash == h)
  let step : Except String (List Block × Actor × Json) := do
    let j ← Json.parse line
    match (← field j "msg" : String) with
    | "block" => pure (blocks ++ [← parseBlock (j.getObjValD "block")], A, Json.mkObj [])
    | "wake" => pure (blocks, A, ← wakes A j)
    | _ =>
      let (A, answer) := A.step bs (← parseMsg j)
      pure (blocks, A, observeActor A answer)
  match step with
  | .error e => throw (IO.userError s!"bad actor message: {e}")
  | .ok (blocks, A, out) =>
    stdout.putStrLn out.compress
    stdout.flush
    actorSession stdin stdout blocks A

/-- A signed integer written as a decimal string, as a rank that can pass 64 bits. -/
def intField (j : Json) (k : String) : Except String Int := do
  let s : String ← field j k
  match s.toInt? with
  | some i => pure i
  | none => throw s!"not an integer: {s}"

def parseCondition (j : Json) : Except String Condition := do
  pure { key := ← parseKey (← field j "key"), field := Field.full, test := ← parseTest j }

/-- A wake record of the actor's index: its transaction, condition, terms and sequence. -/
def parseRecord (j : Json) : Except String Record := do
  pure { hash := ← field j "hash", lane := .nonce (← field j "lane"), nonce := ← field j "nonce",
         waitsOn := ← parseCondition j,
         terms := (← natField j "flat_rank", ← natField j "squeezed_rank_offset", ← field j "arrival"), unmet := [],
         setSeq := ← field j "set_seq" }

def parseCand (j : Json) : Except String Selection.Cand := do
  let nonce : Nat ← field j "nonce"
  pure { hash := ← field j "hash", lane := .nonce (← field j "lane"), nonce,
         standing := ⟨true, ← intField j "rank", ← field j "arrival", nonce⟩ }

def poppedJson : Option Selection.Popped → Json
  | none => Json.null
  | some c => Json.arr #[toJson c.hash, toJson c.woken, toJson (toString c.standing.rank),
      toJson c.standing.arrival, toJson c.standing.nonce]

/-- The answer of the selection to one line: a write, a skip, a pop, or a question. -/
def selectionStep (s : Selection.Sel) (j : Json) : Except String (Selection.Sel × Json) := do
  match (← field j "msg" : String) with
  | "wake" =>
    pure (s.wake (← parseKey (← field j "key")) (← natField j "old") (← natField j "new"),
      Json.mkObj [])
  | "skip" => pure (s.skip (.nonce (← field j "lane")), Json.mkObj [])
  | "pop" =>
    let (s, c) := s.pop
    pure (s, Json.mkObj [("pop", poppedJson c)])
  | "explains" =>
    pure (s, Json.mkObj [("explains",
      toJson (s.explains (← field j "kind") (← field j "sender") (← field j "payer")))])
  | "holds" =>
    let conditions ← (← field j "conditions" : Array Json).toList.mapM fun c => do
      pure (← parseCondition c, (← field c "at_parent" : Bool))
    let values ← (← field j "values" : Array (List Json)).toList.mapM fun
      | [k, v] => do pure (← parseKey (← fromJson? k), ← natOf v)
      | _ => throw "a value is a key and a number"
    let value (k : Key) : Nat := ((values.find? (·.1 == k)).map (·.2)).getD 0
    pure (s, Json.mkObj [("holds", toJson (s.conditionsHold conditions value))])
  | m => throw s!"unknown selection message {m}"

/-- The selection session: the first line names the view, the base fee, the L1 fee storage slots and
the actor's wake index at the view's parent, each next line is one call of the build. -/
partial def selectionSession (stdin stdout : IO.FS.Stream) (s : Selection.Sel) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  match Json.parse line >>= selectionStep s with
  | .error e => throw (IO.userError s!"bad selection message: {e}")
  | .ok (s, out) =>
    stdout.putStrLn out.compress
    stdout.flush
    selectionSession stdin stdout s

/-- The eligibility spec's state: each candidate's conditions, the values, and the watches. -/
structure EligState where
  conds : List (Nat × List Condition)
  val : Selection.Eligibility.Vals
  ws : Selection.Eligibility.Watches

def EligState.cs (s : EligState) : Selection.Eligibility.Conds := fun i =>
  ((s.conds.find? (·.1 == i)).map (·.2)).getD []

/-- The answer of the spec to one line: a write, a check of a candidate, or which of the given
candidates the oracle holds for. Skips are no-ops: lanes are out of the spec's scope. A check
answers whether the candidate's watch was queued (else the check is stale), whether it is picked,
and the index of the condition it is blocked on after. -/
def eligibilityStep (s : EligState) (j : Json) : Except String (EligState × Json) := do
  match (← field j "msg" : String) with
  | "wake" =>
    let k ← parseKey (← field j "key")
    let val := Selection.Eligibility.upd s.val k (← natField j "new")
    let ws := s.ws
    pure ({ s with val, ws := fun i => Selection.Eligibility.wake val k (ws i) }, Json.mkObj [])
  | "skip" => pure (s, Json.mkObj [])
  | "select" =>
    let i : Nat ← field j "hash"
    let cs := s.cs i
    let (picked, w) := Selection.Eligibility.select cs s.val (s.ws i)
    let blocker := match w with
      | .queued => Json.null
      | .blocked c => toJson (cs.idxOf c)
    pure ({ s with ws := Selection.Eligibility.setW s.ws i w },
      Json.mkObj [("was_queued", toJson (s.ws i == .queued)), ("picked", toJson picked),
        ("blocker", blocker)])
  | "pending" =>
    let hs : Array Nat ← field j "hashes"
    pure (s, Json.mkObj [("pending",
      toJson (hs.toList.filter fun i => Selection.Eligibility.oracle (s.cs i) s.val))])
  | m => throw s!"unknown eligibility message {m}"

partial def eligibilitySession (stdin stdout : IO.FS.Stream) (s : EligState) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  match Json.parse line >>= eligibilityStep s with
  | .error e => throw (IO.userError s!"bad eligibility message: {e}")
  | .ok (s, out) =>
    stdout.putStrLn out.compress
    stdout.flush
    eligibilitySession stdin stdout s

def parseV (j : Json) : Except String Ingress.V := do
  match (← fromJson? j : Array Json).toList with
  | [k] => if k == .str "held" then pure .held else throw "unknown verdict"
  | [k, r] =>
    let tag : Nat ← fromJson? r
    if k == .str "refused" then pure (.refused tag)
    else if k == .str "failed" then pure (.failed tag)
    else throw "unknown verdict"
  | _ => throw "expected a verdict kind and, unless held, an error tag"

def resJson : Option Ingress.Res → Json
  | none => .null
  | some (.wire .held) => Json.arr #["held"]
  | some (.wire (.refused r)) => Json.arr #["refused", toJson r]
  | some (.wire (.failed r)) => Json.arr #["failed", toJson r]
  | some .refusedAtIngress => Json.arr #["refused_at_ingress"]
  | some .noLeader => Json.arr #["noLeader"]
  | some .timeout => Json.arr #["timeout"]

/-- What the ingress test compares: the read target, each replica's call in flight (the
submissions of its batch and the gap flag it carries) and outbox length, and each submission's
verdict, null while it waits. -/
def observeIngress (s : Ingress.Ing) : Json :=
  let reps := (List.range s.n).map fun i =>
    let r := s.rep i
    Json.mkObj [
      ("call", match r.inflight with
        | none => Json.null
        | some c => Json.arr #[toJson (c.batch.map (·.sub)), toJson c.gapSent]),
      ("outbox", toJson r.outbox.length)]
  Json.mkObj [
    ("leader", toJson s.read),
    ("reps", Json.arr reps.toArray),
    ("verdicts", Json.arr (s.subs.reverse.map fun h =>
      Json.arr #[toJson h, resJson (s.verdict h)]).toArray)]

/-- The ingress step one line asks for. -/
def ingressOp (j : Json) : Except String Ingress.Op := do
  match (← field j "msg" : String) with
  | "submit" => pure (.submit (← field j "sub") (← field j "size"))
  | "refuse" => pure (.refuse (← field j "sub"))
  | "start" => pure (.start (← field j "replica"))
  | "reply" =>
    let i ← field j "replica"
    match j.getObjValD "verdicts" with
    | .null => pure (.reply i .fail)
    | vs => pure (.reply i (.ok (← field j "leader")
        (← (← fromJson? vs : Array Json).toList.mapM parseV)))
  | "tick" => pure (.tick (← field j "sub"))
  | m => throw s!"unknown ingress message {m}"

/-- The ingress session: the first line names the outbox bound and which replicas may lead,
each next line is one step, answered with what the test compares. -/
partial def ingressSession (stdin stdout : IO.FS.Stream) (s : Ingress.Ing) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  match Json.parse line >>= ingressOp with
  | .error e => throw (IO.userError s!"bad ingress message: {e}")
  | .ok op =>
    let s := s.step op
    stdout.putStrLn (observeIngress s).compress
    stdout.flush
    ingressSession stdin stdout s

/-- Answers one command per line: a session that starts with `{"op": "flips", ...}` asks only
that. -/
partial def commands (stdin : IO.FS.Stream) (stdout : IO.FS.Stream) (line : String) : IO Unit := do
  if line.isEmpty then return
  let answer : Except String Json := do
    let j ← Json.parse line
    match (← field j "op" : String) with
    | "flips" => flipsAnswer j
    | op => throw s!"unknown command {op}"
  match answer with
  | .error e => throw (IO.userError s!"bad command: {e}")
  | .ok a =>
    stdout.putStrLn a.compress
    stdout.flush
    commands stdin stdout (← stdin.getLine)

def main : IO Unit := do
  let stdin ← IO.getStdin
  let stdout ← IO.getStdout
  let init ← stdin.getLine
  if let .ok j := Json.parse init then
    if (j.getObjValD "op") == .str "actor" then
      let start : Except String (Block × Config) := do
        pure (← parseBlock (j.getObjValD "start"), ← parseConfig (j.getObjValD "config"))
      match start with
      | .error e => throw (IO.userError s!"bad actor init: {e}")
      | .ok (start, c) =>
        let A := Actor.init c start
        stdout.putStrLn (observeActor A .none).compress
        stdout.flush
        return ← actorSession stdin stdout [start] A
    if (j.getObjValD "op") == .str "selection" then
      let start : Except String Selection.Sel := do
        let ready ← (← field j "ready" : Array Json).toList.mapM parseCand
        let records ← (← field j "records" : Array Json).toList.mapM parseRecord
        pure (Selection.start (← field j "base_fee_per_gas") (← field j "seq")
          (← field j "l1_slots" : Array Nat).toList ready records)
      match start with
      | .error e => throw (IO.userError s!"bad selection init: {e}")
      | .ok s =>
        stdout.putStrLn (Json.mkObj []).compress
        stdout.flush
        return ← selectionSession stdin stdout s
    if (j.getObjValD "op") == .str "eligibility" then
      let start : Except String EligState := do
        let values ← (← field j "values" : Array (List Json)).toList.mapM fun
          | [k, v] => do pure (← parseKey (← fromJson? k), ← natOf v)
          | _ => throw "a value is a key and a number"
        let conds ← (← field j "conds" : Array (Nat × Array Json)).toList.mapM
          fun (i, cs) => do pure (i, ← cs.toList.mapM parseCondition)
        pure { conds, ws := Selection.Eligibility.fresh,
               val := values.foldl (fun val (k, v) => Selection.Eligibility.upd val k v)
                 (fun _ => 0) }
      match start with
      | .error e => throw (IO.userError s!"bad eligibility init: {e}")
      | .ok s =>
        stdout.putStrLn (Json.mkObj []).compress
        stdout.flush
        return ← eligibilitySession stdin stdout s
    if (j.getObjValD "op") == .str "ingress" then
      let start : Except String Ingress.Ing := do
        let mayLead : Array Bool ← field j "may_lead"
        pure (Ingress.init mayLead.size (← field j "cap") fun i => mayLead.getD i false)
      match start with
      | .error e => throw (IO.userError s!"bad ingress init: {e}")
      | .ok s =>
        stdout.putStrLn (observeIngress s).compress
        stdout.flush
        return ← ingressSession stdin stdout s
    if !(j.getObjValD "op").isNull then
      return ← commands stdin stdout init
  let state : Except String State := do
    let j ← Json.parse init
    pure { config := ← parseConfig (j.getObjValD "config"),
           world := ← parseWorld (j.getObjValD "world") }
  match state with
  | .error e => throw (IO.userError s!"bad init: {e}")
  | .ok s =>
    stdout.putStrLn (observe s none []).compress
    stdout.flush
    loop stdin stdout s
