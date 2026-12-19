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

/-- Value of a standard RFC 4648 base64 character (no whitespace, no URL-safe alphabet). -/
def base64Digit (c : Char) : Option Nat :=
  let code := c.toNat
  if 65 ≤ code ∧ code ≤ 90 then some (code - 65)
  else if 97 ≤ code ∧ code ≤ 122 then some (code - 71)
  else if 48 ≤ code ∧ code ≤ 57 then some (code + 4)
  else if c = '+' then some 62
  else if c = '/' then some 63
  else none

/-- Decodes RFC 4648 canonical padded base64: exact 4-character quanta, no
whitespace, valid trailing `=` padding only in the final quantum, and zero
unused trailing pad bits. -/
def decodeBase64Quanta : List Char → Option (List UInt8)
  | [] => some []
  | [c0, c1, '=', '='] =>
    match base64Digit c0, base64Digit c1 with
    | some d0, some d1 =>
      if d1 % 16 ≠ 0 then none
      else some [((d0 * 4) + (d1 / 16)).toUInt8]
    | _, _ => none
  | [c0, c1, c2, '='] =>
    match base64Digit c0, base64Digit c1, base64Digit c2 with
    | some d0, some d1, some d2 =>
      if d2 % 4 ≠ 0 then none
      else
        let n := d0 * 262144 + d1 * 4096 + d2 * 64
        some [(n / 65536).toUInt8, (n / 256 % 256).toUInt8]
    | _, _, _ => none
  | c0 :: c1 :: c2 :: c3 :: rest =>
    match base64Digit c0, base64Digit c1, base64Digit c2, base64Digit c3, decodeBase64Quanta rest with
    | some d0, some d1, some d2, some d3, some tail =>
      let n := d0 * 262144 + d1 * 4096 + d2 * 64 + d3
      some ((n / 65536).toUInt8 :: (n / 256 % 256).toUInt8 :: (n % 256).toUInt8 :: tail)
    | _, _, _, _, _ => none
  | _ => none

/-- Strict canonical RFC 4648 base64 decoder. -/
def decodeBase64 (text : String) : Option (List UInt8) :=
  decodeBase64Quanta text.toList

/-- Decodes a canonical base64-encoded Avro single-object `Value` frame. -/
def decodeBase64Frame (text : String) : Option Value :=
  (decodeBase64 text).bind decode

end DurableWorkflow.Codec
