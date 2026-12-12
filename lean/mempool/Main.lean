import Lean.Data.Json
import Mempool.Model

/-!
The model as a process for the differential test: one JSON input per line on stdin, one JSON
answer per line on stdout. The first line is `init`. See `tests/lean_model.rs` in
`crates/execution/mempool` for the format.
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
         baseFee := ← field j "base_fee", l1Num := ← field j "l1_num", l1Den := ← field j "l1_den",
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
         maxFee := ← natField j "max_fee", tip := ← natField j "tip", gas := ← field j "gas",
         value := ← natField j "value", coinbase := ← natField j "coinbase",
         size := ← field j "size",
         l1 := ← field j "l1", first := ← field j "first", last := ← optField j "last",
         predicates := (← predicates.toList.mapM parsePredicate) }

def parseInput (j : Json) : Except String Input := do
  match (← field j "op" : String) with
  | "admit" => pure (.admit (← parseTx (j.getObjValD "tx")) (← field j "stale"))
  | "step" => pure (.step (← parseWorld (j.getObjValD "world")) (← field j "extend")
      (← field j "included" : Array Nat).toList (← field j "one_time_ids" : Array Nat).toList)
  | "env" => pure (.env (← parseEnv (j.getObjValD "env")))
  | "false_wake" => pure (.falseWake (← field j "hash"))
  | "reject" => pure (.reject (← field j "hash"))
  | "resync" => pure (.resync (← parseWorld (j.getObjValD "world")))
  | op => throw s!"unknown op {op}"

def parseConfig (j : Json) : Except String Config := do
  pure { regCount := ← field j "reg_count", regBytes := ← field j "reg_bytes",
         valCount := ← field j "val_count", valBytes := ← field j "val_bytes",
         maxAccount := ← field j "max_account", bump := ← field j "bump",
         maxScan := ← field j "max_scan" }

def admissionStr : Admission → String
  | .held => "held"
  | .stale => "stale"
  | .final .replaySlotConsumed => "final:replay_slot_consumed"
  | .final .expired => "final:expired"
  | .notNow .accountFull => "not_now:account_full"
  | .notNow (.poolFull none) => "not_now:pool_full"
  | .notNow (.poolFull (some m)) => s!"not_now:pool_full:{m}"
  | .notNow .underpriced => "not_now:underpriced"
  | .notNow .insufficientFunds => "not_now:insufficient_funds"
  | .notNow .otherPredicates => "not_now:other_predicates"

def removalStr : Removal → String
  | .included => "included" | .replaySlotConsumed => "replay_slot_consumed" | .expired => "expired"
  | .replaced => "replaced" | .evicted => "evicted" | .rejected => "rejected" | .recheck => "recheck"
  | .resync => "resync"

def keyStr : Key → String
  | .balance a => s!"balance:{a}" | .nonce a => s!"nonce:{a}" | .storage s => s!"storage:{s}"
  | .timestamp => "timestamp" | .number => "number" | .baseFee => "base_fee"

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
  if (Json.parse init).toOption.any (fun j => !(j.getObjValD "op").isNull) then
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
