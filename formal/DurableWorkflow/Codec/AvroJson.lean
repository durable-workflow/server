import DurableWorkflow.Codec.Value

/-!
# Avro JSON for the protocol `Value` (Server #1598)

The model starts from a parsed JSON tree: a JSON number keeps its token text,
an object keeps its members in order, repeated keys included. JSON text syntax
(whitespace, escapes, UTF-8 of the text) is not modelled; serde_json reads it
in the Server.

`readJson` follows `src/codec/avro_json.rs` check for check, in the same order,
so it refuses what the Server refuses with the same error:

* the depth limit, then the value budget, at every value;
* then the shape `{"value": null}` or
  `{"value": {"durable_workflow.protocol.<Branch>": {"<field>": payload}}}`;
* a long is a strict decimal integer in the signed 64-bit range; a double is
  any number text the double syntax reads to a finite double; bytes are code
  points 0 through 255;
* map members keep their order (Server #1794), and a repeated key is refused
  when it is reached.

`transcode` checks the input size before reading and the output size before
returning a frame, as the Server does.
-/

namespace DurableWorkflow.Codec

/-- A parsed JSON document. -/
inductive Json where
  | null
  | bool (b : Bool)
  | num (text : String)
  | str (s : String)
  | arr (items : List Json)
  | obj (members : List (String × Json))
  deriving Inhabited

/-- The Server's Avro JSON refusals (`AvroJsonError`). -/
inductive JsonError where
  | invalidDatum
  | duplicateMapKey
  | invalidLong
  | invalidDouble
  | invalidBytes
  | depthLimit
  | valueLimit
  | inputSize
  | outputSize
  deriving DecidableEq, Repr

def JsonError.code : JsonError → String
  | .invalidDatum => "invalid_datum"
  | .duplicateMapKey => "duplicate_map_key"
  | .invalidLong => "invalid_long"
  | .invalidDouble => "invalid_double"
  | .invalidBytes => "invalid_bytes"
  | .depthLimit => "depth_limit"
  | .valueLimit => "value_limit"
  | .inputSize => "input_size"
  | .outputSize => "output_size"

/-- Decimal text for doubles. The model does not derive decimal conversion;
a theorem that needs it assumes `DoubleSyntax.Exact`. -/
structure DoubleSyntax where
  print : BitVec 64 → String
  parse : String → Option (BitVec 64)

/-- Printing a finite double and reading the text back gives the same bits,
which serde_json and shortest round-trip printers guarantee. -/
def DoubleSyntax.Exact (D : DoubleSyntax) : Prop :=
  ∀ bits, finiteDouble bits = true → D.parse (D.print bits) = some bits

/-- `INLINE_V1_MAX_DEPTH`: the deepest level a value may sit at. -/
def maxDepth : Nat := 64

/-- `INLINE_V1_MAX_VALUES`: how many values one document may hold. -/
def maxValues : Nat := 16384

/-! ## Longs -/

def digitChar (n : Nat) : Char := Char.ofNat (48 + n)

/-- Decimal digits, most significant first, without leading zeros. -/
def decimal (n : Nat) : List Char :=
  if n < 10 then [digitChar n] else decimal (n / 10) ++ [digitChar (n % 10)]
termination_by n
decreasing_by omega

def digitValue (c : Char) : Option Nat :=
  if 48 ≤ c.toNat ∧ c.toNat ≤ 57 then some (c.toNat - 48) else none

def readDigits (cs : List Char) : Option Nat :=
  cs.foldl (fun acc c => acc.bind fun a => (digitValue c).map fun d => a * 10 + d) (some 0)

def longText (n : BitVec 64) : String :=
  String.ofList (if n.toInt < 0 then '-' :: decimal n.toInt.natAbs else decimal n.toInt.toNat)

/-- A leading minus sign and the rest. -/
def splitSign : List Char → Bool × List Char
  | '-' :: rest => (true, rest)
  | all => (false, all)

/-- `0` or a digit string without a leading zero. -/
def strictDigits : List Char → Bool
  | ['0'] => true
  | c :: _ => c != '0'
  | [] => false

/-- `-?(0|[1-9][0-9]*)` in the signed 64-bit range, as the Server reads a long. -/
def parseLong (text : String) : Option (BitVec 64) :=
  let (negative, digits) := splitSign text.toList
  if strictDigits digits then
    (readDigits digits).bind fun m =>
      if negative then (if m ≤ 2 ^ 63 then some (BitVec.ofInt 64 (-(m : Int))) else none)
      else (if m < 2 ^ 63 then some (BitVec.ofInt 64 m) else none)
  else none

/-! ## Bytes -/

/-- Avro JSON writes bytes as a string of code points 0 through 255. -/
def bytesText (b : List UInt8) : String := String.ofList (b.map fun byte => Char.ofNat byte.toNat)

def textBytes (s : String) : Option (List UInt8) :=
  s.toList.mapM fun c => if c.toNat < 256 then some c.toNat.toUInt8 else none

/-! ## Writer -/

def tagged (name field : String) (payload : Json) : Json :=
  .obj [("value", .obj [(name, .obj [(field, payload)])])]

mutual
/-- The Avro JSON encoding of a value, union branches named in full. -/
def toJson (D : DoubleSyntax) : Value → Json
  | .null => .obj [("value", .null)]
  | .boolean b => tagged "durable_workflow.protocol.BooleanValue" "boolean" (.bool b)
  | .long n => tagged "durable_workflow.protocol.LongValue" "long" (.num (longText n))
  | .double bits => tagged "durable_workflow.protocol.DoubleValue" "double" (.num (D.print bits))
  | .bytes b => tagged "durable_workflow.protocol.BytesValue" "bytes" (.str (bytesText b))
  | .string s => tagged "durable_workflow.protocol.StringValue" "string" (.str s)
  | .array items => tagged "durable_workflow.protocol.ArrayValue" "items" (.arr (toJsonItems D items))
  | .map entries => tagged "durable_workflow.protocol.MapValue" "entries" (.obj (toJsonEntries D entries))

def toJsonItems (D : DoubleSyntax) : List Value → List Json
  | [] => []
  | v :: vs => toJson D v :: toJsonItems D vs

def toJsonEntries (D : DoubleSyntax) : List (String × Value) → List (String × Json)
  | [] => []
  | (k, v) :: es => (k, toJson D v) :: toJsonEntries D es
end

/-! ## Reader -/

/-- The union branches, by full name. -/
inductive Branch where
  | boolean | long | double | bytes | string | array | map
  deriving DecidableEq

def Branch.ofName (name : String) : Option Branch :=
  if name = "durable_workflow.protocol.BooleanValue" then some .boolean
  else if name = "durable_workflow.protocol.LongValue" then some .long
  else if name = "durable_workflow.protocol.DoubleValue" then some .double
  else if name = "durable_workflow.protocol.BytesValue" then some .bytes
  else if name = "durable_workflow.protocol.StringValue" then some .string
  else if name = "durable_workflow.protocol.ArrayValue" then some .array
  else if name = "durable_workflow.protocol.MapValue" then some .map
  else none

def Branch.field : Branch → String
  | .boolean => "boolean"
  | .long => "long"
  | .double => "double"
  | .bytes => "bytes"
  | .string => "string"
  | .array => "items"
  | .map => "entries"

/-- A read result and the value budget left after it. -/
abbrev Read (α : Type) := Except JsonError (α × Nat)

/-- `{"<field>": payload}` for a scalar branch. -/
def readScalar (D : DoubleSyntax) (branch : Branch) (payload : Json) : Except JsonError Value :=
  match branch, payload with
  | .boolean, .bool b => .ok (.boolean b)
  | .boolean, _ => .error .invalidDatum
  | .long, .num text => (parseLong text).elim (.error .invalidLong) fun n => .ok (.long n)
  | .long, _ => .error .invalidLong
  | .double, .num text =>
    match D.parse text with
    | some bits => if finiteDouble bits then .ok (.double bits) else .error .invalidDouble
    | none => .error .invalidDouble
  | .double, _ => .error .invalidDouble
  | .bytes, .str s => (textBytes s).elim (.error .invalidBytes) fun b => .ok (.bytes b)
  | .string, .str s => .ok (.string s)
  | _, _ => .error .invalidDatum

mutual
/-- One value at `depth` with `budget` values left (`Reader::value`). -/
def readJson (D : DoubleSyntax) (depth budget : Nat) : Json → Read Value
  | .obj members =>
    if depth > maxDepth then .error .depthLimit
    else if budget = 0 then .error .valueLimit
    else readValueMembers D depth (budget - 1) members
  | _ =>
    if depth > maxDepth then .error .depthLimit
    else if budget = 0 then .error .valueLimit
    else .error .invalidDatum

/-- The members of `{"value": ...}`. -/
def readValueMembers (D : DoubleSyntax) (depth budget : Nat) : List (String × Json) → Read Value
  | (key, .null) :: rest =>
    if key = "value" then (if rest.isEmpty then .ok (.null, budget) else .error .invalidDatum)
    else .error .invalidDatum
  | (key, .obj branchMembers) :: rest =>
    if key = "value" then
      match readBranch D depth budget branchMembers with
      | .ok result => if rest.isEmpty then .ok result else .error .invalidDatum
      | .error e => .error e
    else .error .invalidDatum
  | _ => .error .invalidDatum

/-- The members of `{"durable_workflow.protocol.<Branch>": {...}}`. -/
def readBranch (D : DoubleSyntax) (depth budget : Nat) : List (String × Json) → Read Value
  | (name, .obj fieldMembers) :: rest =>
    match Branch.ofName name with
    | some branch =>
      match readField D depth budget branch fieldMembers with
      | .ok result => if rest.isEmpty then .ok result else .error .invalidDatum
      | .error e => .error e
    | none => .error .invalidDatum
  | _ => .error .invalidDatum

/-- The members of `{"<field>": payload}`. -/
def readField (D : DoubleSyntax) (depth budget : Nat) (branch : Branch) : List (String × Json) → Read Value
  | (field, payload) :: rest =>
    if field = branch.field then
      match readPayload D depth budget branch payload with
      | .ok result => if rest.isEmpty then .ok result else .error .invalidDatum
      | .error e => .error e
    else .error .invalidDatum
  | [] => .error .invalidDatum

/-- A branch's payload. Array items and map members sit one level deeper. -/
def readPayload (D : DoubleSyntax) (depth budget : Nat) (branch : Branch) : Json → Read Value
  | .arr items =>
    if branch = .array then
      match readJsonItems D (depth + 1) budget items with
      | .ok (vs, left) => .ok (.array vs, left)
      | .error e => .error e
    else (readScalar D branch (.arr items)).map fun v => (v, budget)
  | .obj members =>
    if branch = .map then
      match readJsonEntries D (depth + 1) budget [] members with
      | .ok (es, left) => .ok (.map es, left)
      | .error e => .error e
    else (readScalar D branch (.obj members)).map fun v => (v, budget)
  | payload => (readScalar D branch payload).map fun v => (v, budget)

def readJsonItems (D : DoubleSyntax) (depth budget : Nat) : List Json → Read (List Value)
  | [] => .ok ([], budget)
  | item :: items =>
    match readJson D depth budget item with
    | .ok (v, left) =>
      match readJsonItems D depth left items with
      | .ok (vs, left') => .ok (v :: vs, left')
      | .error e => .error e
    | .error e => .error e

/-- Map members in order; `seen` holds the keys already read. -/
def readJsonEntries (D : DoubleSyntax) (depth budget : Nat) (seen : List String) :
    List (String × Json) → Read (List (String × Value))
  | [] => .ok ([], budget)
  | (key, member) :: members =>
    if key ∈ seen then .error .duplicateMapKey
    else
      match readJson D depth budget member with
      | .ok (v, left) =>
        match readJsonEntries D depth left (key :: seen) members with
        | .ok (es, left') => .ok ((key, v) :: es, left')
        | .error e => .error e
      | .error e => .error e
end

/-! ## Transcoding -/

/-- Padded base64 length of `n` bytes. -/
def base64Length (n : Nat) : Nat := (n + 2) / 3 * 4

/-- `ValueCodec::transcode_avro_json`: the input size is checked before
reading, the frame's base64 size before it is returned. -/
def transcode (D : DoubleSyntax) (inputSize : Nat) (json : Json) (limit : Nat) :
    Except JsonError (List UInt8) :=
  if inputSize > limit then .error .inputSize
  else
    match readJson D 0 maxValues json with
    | .error e => .error e
    | .ok (v, _) =>
      if base64Length (encode v).length > limit then .error .outputSize else .ok (encode v)

end DurableWorkflow.Codec
