import DurableWorkflow.Codec.AvroJson

/-!
# JSON text and base64, for conformance vectors

Executable renderings used by the vector generator. A double's decimal text
is not derived here: a vector names the decimal text the Server must parse to
the given bit pattern (`DoubleText`).
-/

namespace DurableWorkflow.Codec

/-- A double's bit pattern and a decimal text that denotes it exactly. -/
structure DoubleText where
  bits : BitVec 64
  text : String

/-- Double syntax from a table. `parses` may list more texts than `prints`;
the vector generator checks every vector against it. -/
def DoubleSyntax.ofTable (prints parses : List DoubleText) : DoubleSyntax where
  print bits := ((prints.find? (·.bits == bits)).map (·.text)).getD "null"
  parse text := (parses.find? (·.text == text)).map (·.bits)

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

/-- Compact JSON text, as the Server's serializer writes it. -/
partial def render : Json → String
  | .null => "null"
  | .bool b => if b then "true" else "false"
  | .num text => text
  | .str s => jsonString s
  | .arr items => "[" ++ ",".intercalate (items.map render) ++ "]"
  | .obj members => "{" ++ ",".intercalate (members.map fun (k, v) => jsonString k ++ ":" ++ render v) ++ "}"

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
