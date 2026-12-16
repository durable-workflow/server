import DurableWorkflow.Codec.Value

/-!
# Avro JSON text and base64, for conformance vectors

Executable renderings used by the vector generator. A double's decimal text
is not derived here: a vector names the decimal text the Server must parse to
the given bit pattern (`DoubleText`).
-/

namespace DurableWorkflow.Codec

/-- A double's bit pattern and a decimal text that denotes it exactly. -/
structure DoubleText where
  bits : BitVec 64
  text : String

def hexDigit (n : Nat) : Char :=
  if n < 10 then Char.ofNat (48 + n) else Char.ofNat (87 + n)

/-- A JSON string literal. Quote, backslash and control characters are
escaped; every other character is written as itself. -/
def jsonString (s : String) : String :=
  let body := s.toList.foldl (init := "") fun acc c =>
    if c = '"' then acc ++ "\\\""
    else if c = '\\' then acc ++ "\\\\"
    else if c.toNat < 0x20 then
      acc ++ "\\u00" ++ (hexDigit (c.toNat / 16)).toString ++ (hexDigit (c.toNat % 16)).toString
    else acc.push c
  "\"" ++ body ++ "\""

/-- Avro JSON maps bytes to a string of code points 0 through 255. -/
def bytesText (b : List UInt8) : String :=
  String.ofList (b.map fun byte => Char.ofNat byte.toNat)

def longText (n : BitVec 64) : String := toString n.toInt

mutual
/-- The Avro JSON encoding of a value, with union branches named in full.
`doubles` supplies each double's text. -/
partial def avroJson (doubles : List DoubleText) : Value → String
  | .null => "{\"value\":null}"
  | .boolean b => branch "BooleanValue" "boolean" (if b then "true" else "false")
  | .long n => branch "LongValue" "long" (longText n)
  | .double bits =>
    branch "DoubleValue" "double" ((doubles.find? (·.bits == bits)).map (·.text) |>.getD "null")
  | .bytes b => branch "BytesValue" "bytes" (jsonString (bytesText b))
  | .string s => branch "StringValue" "string" (jsonString s)
  | .array items =>
    branch "ArrayValue" "items" ("[" ++ ",".intercalate (items.map (avroJson doubles)) ++ "]")
  | .map entries =>
    branch "MapValue" "entries"
      ("{" ++ ",".intercalate (entries.map fun (k, v) => jsonString k ++ ":" ++ avroJson doubles v) ++ "}")

partial def branch (name field body : String) : String :=
  "{\"value\":{\"durable_workflow.protocol." ++ name ++ "\":{\"" ++ field ++ "\":" ++ body ++ "}}}"
end

def base64Alphabet : String := "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

/-- Standard padded base64. -/
partial def base64 (bytes : List UInt8) : String :=
  let alphabet := base64Alphabet.toList
  let symbol (n : Nat) : Char := alphabet.getD n 'A'
  match bytes with
  | [] => ""
  | [a] =>
    let n := a.toNat * 65536
    String.ofList [symbol (n / 262144), symbol (n / 4096 % 64), '=', '=']
  | [a, b] =>
    let n := a.toNat * 65536 + b.toNat * 256
    String.ofList [symbol (n / 262144), symbol (n / 4096 % 64), symbol (n / 64 % 64), '=']
  | a :: b :: c :: rest =>
    let n := a.toNat * 65536 + b.toNat * 256 + c.toNat
    String.ofList [symbol (n / 262144), symbol (n / 4096 % 64), symbol (n / 64 % 64), symbol (n % 64)] ++
      base64 rest

end DurableWorkflow.Codec
