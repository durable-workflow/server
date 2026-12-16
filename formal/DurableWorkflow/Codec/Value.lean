import DurableWorkflow.Codec.Primitives

/-!
# The protocol `Value` and its Avro binary single-object frame

`durable_workflow.protocol.Value` is a record with one field, `value`, whose
type is a union of `null` and seven one-field records (`BooleanValue`,
`LongValue`, `DoubleValue`, `BytesValue`, `StringValue`, `ArrayValue` with
`items`, `MapValue` with `entries`). In Avro binary a datum is the union
branch index followed by that branch's field.

Map entries are kept in wire order, as the Server's ordered codec keeps them
(`src/codec/wire_order.rs`). A frame is the single-object marker `C3 01`,
the schema's CRC-64-AVRO fingerprint and the datum.
-/

namespace DurableWorkflow.Codec

/-- A protocol value. A long is a signed 64-bit integer; a double is its
IEEE 754 binary64 bit pattern; map entries are in wire order. -/
inductive Value where
  | null
  | boolean (b : Bool)
  | long (n : BitVec 64)
  | double (bits : BitVec 64)
  | bytes (b : List UInt8)
  | string (s : String)
  | array (items : List Value)
  | map (entries : List (String × Value))
  deriving Inhabited

/-- A string's UTF-8 bytes. -/
def stringBytes (s : String) : List UInt8 := s.toByteArray.data.toList

/-- Strict UTF-8 decoding: overlong forms, surrogates and truncated
sequences are refused. -/
def utf8 (b : List UInt8) : Option String :=
  (ByteArray.mk b.toArray).utf8Decode?.map fun chars => String.ofList chars.toList

theorem utf8_stringBytes (s : String) : utf8 (stringBytes s) = some s := by
  have h : ByteArray.mk (stringBytes s).toArray = s.toList.utf8Encode := by
    simp [stringBytes, String.utf8Encode_toList]
  rw [utf8, h, List.utf8Decode?_utf8Encode]
  simp

/-- The values the protocol can carry: finite doubles, lengths an Avro long
can state, and maps without a repeated key. -/
inductive WellFormed : Value → Prop
  | null : WellFormed .null
  | boolean (b : Bool) : WellFormed (.boolean b)
  | long (n : BitVec 64) : WellFormed (.long n)
  | double (bits : BitVec 64) : finiteDouble bits = true → WellFormed (.double bits)
  | bytes (b : List UInt8) : b.length < 2 ^ 63 → WellFormed (.bytes b)
  | string (s : String) : (stringBytes s).length < 2 ^ 63 → WellFormed (.string s)
  | array (items : List Value) : items.length < 2 ^ 63 →
      (∀ v ∈ items, WellFormed v) → WellFormed (.array items)
  | map (entries : List (String × Value)) : entries.length < 2 ^ 63 →
      (entries.map Prod.fst).Nodup →
      (∀ e ∈ entries, (stringBytes e.1).length < 2 ^ 63) →
      (∀ e ∈ entries, WellFormed e.2) → WellFormed (.map entries)

/-! ## Writer -/

mutual
/-- One datum: the union branch index, then the branch's field. An array or
map is a single block of all its items (none when empty) and the end
marker, as the Server's and PHP's writers emit. -/
def write : Value → List UInt8
  | .null => writeLong 0
  | .boolean b => writeLong 1 ++ [if b then 1 else 0]
  | .long n => writeLong 2 ++ writeLong n
  | .double bits => writeLong 3 ++ writeFixed64 bits
  | .bytes b => writeLong 4 ++ writeBytes b
  | .string s => writeLong 5 ++ writeBytes (stringBytes s)
  | .array [] => writeLong 6 ++ writeLong 0
  | .array (item :: items) =>
    writeLong 6 ++ writeCount (items.length + 1) ++ writeItems (item :: items) ++ writeLong 0
  | .map [] => writeLong 7 ++ writeLong 0
  | .map (entry :: entries) =>
    writeLong 7 ++ writeCount (entries.length + 1) ++ writeEntries (entry :: entries) ++ writeLong 0

def writeItems : List Value → List UInt8
  | [] => []
  | v :: vs => write v ++ writeItems vs

def writeEntries : List (String × Value) → List UInt8
  | [] => []
  | (k, v) :: es => writeBytes (stringBytes k) ++ write v ++ writeEntries es
end

/-! ## Reader -/

/-- Adds one wire entry: a new key is appended; a repeated key keeps its
first position and takes the new value. -/
def insertEntry (acc : List (String × Value)) (entry : String × Value) : List (String × Value) :=
  if acc.any (fun e => e.1 == entry.1) then
    acc.map fun e => if e.1 == entry.1 then (e.1, entry.2) else e
  else acc ++ [entry]

/-- A repeated key keeps its first position and its last value, as the
Server's ordered reader and a PHP array do. -/
def dedupe (entries : List (String × Value)) : List (String × Value) :=
  entries.foldl insertEntry []

mutual
/-- Reads one datum with at most `fuel` levels of nesting budget. -/
def readValue : Nat → List UInt8 → Option (Value × List UInt8)
  | 0, _ => none
  | fuel + 1, input =>
    match readLong input with
    | none => none
    | some (index, rest) =>
      if index.toNat = 0 then some (.null, rest)
      else if index.toNat = 1 then
        match rest with
        | b :: r => if b = 0 then some (.boolean false, r) else if b = 1 then some (.boolean true, r) else none
        | [] => none
      else if index.toNat = 2 then (readLong rest).map fun (n, r) => (.long n, r)
      else if index.toNat = 3 then
        match readFixed64 rest with
        | some (bits, r) => if finiteDouble bits then some (.double bits, r) else none
        | none => none
      else if index.toNat = 4 then (readBytes rest).map fun (b, r) => (.bytes b, r)
      else if index.toNat = 5 then
        match readBytes rest with
        | some (b, r) => (utf8 b).map fun s => (.string s, r)
        | none => none
      else if index.toNat = 6 then (readItemBlocks fuel rest).map fun (items, r) => (.array items, r)
      else if index.toNat = 7 then (readEntryBlocks fuel rest).map fun (es, r) => (.map (dedupe es), r)
      else none
termination_by fuel _ => (fuel, 0, 0)

/-- Array blocks up to the zero-count end marker. A negative block count
(Avro's sized block) is refused here. -/
def readItemBlocks : Nat → List UInt8 → Option (List Value × List UInt8)
  | 0, _ => none
  | fuel + 1, input =>
    match readCount input with
    | none => none
    | some (0, rest) => some ([], rest)
    | some (n + 1, rest) =>
      match readItems fuel (n + 1) rest with
      | none => none
      | some (items, r) => (readItemBlocks fuel r).map fun (more, r') => (items ++ more, r')
termination_by fuel _ => (fuel, 2, 0)

def readItems : Nat → Nat → List UInt8 → Option (List Value × List UInt8)
  | _, 0, input => some ([], input)
  | fuel, n + 1, input =>
    match readValue fuel input with
    | none => none
    | some (v, r) => (readItems fuel n r).map fun (vs, r') => (v :: vs, r')
termination_by fuel n _ => (fuel, 1, n)

def readEntryBlocks : Nat → List UInt8 → Option (List (String × Value) × List UInt8)
  | 0, _ => none
  | fuel + 1, input =>
    match readCount input with
    | none => none
    | some (0, rest) => some ([], rest)
    | some (n + 1, rest) =>
      match readEntries fuel (n + 1) rest with
      | none => none
      | some (es, r) => (readEntryBlocks fuel r).map fun (more, r') => (es ++ more, r')
termination_by fuel _ => (fuel, 2, 0)

def readEntries : Nat → Nat → List UInt8 → Option (List (String × Value) × List UInt8)
  | _, 0, input => some ([], input)
  | fuel, n + 1, input =>
    match readBytes input with
    | none => none
    | some (key, r) =>
      match utf8 key with
      | none => none
      | some k =>
        match readValue fuel r with
        | none => none
        | some (v, r') => (readEntries fuel n r').map fun (es, r'') => ((k, v) :: es, r'')
termination_by fuel n _ => (fuel, 1, n)
end

/-! ## Frame -/

/-- The single-object marker. -/
def marker : List UInt8 := [0xC3, 0x01]

/-- CRC-64-AVRO of the Value schema's canonical form. -/
def fingerprint : List UInt8 := [0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x37]

def encode (v : Value) : List UInt8 := marker ++ fingerprint ++ write v

/-- A complete frame: marker, fingerprint, one datum and nothing after it. -/
def decode (frame : List UInt8) : Option Value :=
  if frame.take 10 = marker ++ fingerprint then
    match readValue (2 * frame.length + 1) (frame.drop 10) with
    | some (v, []) => some v
    | _ => none
  else none

end DurableWorkflow.Codec
