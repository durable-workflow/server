import Std.Tactic.BVDecide

/-!
# Avro binary primitives

The pieces of Avro binary encoding that the protocol `Value` schema uses:
zig-zag variable-length longs, length-prefixed bytes and little-endian
IEEE 754 doubles. Each writer is total; each reader returns the value and
the unread input, or `none`.

Readers are as permissive as the Server's (Apache Avro): a varint may
carry redundant continuation bytes, up to Avro's ten-byte bound.
-/

namespace DurableWorkflow.Codec

/-! ## Zig-zag -/

/-- Avro's zig-zag mapping of a signed 64-bit long to an unsigned one. -/
def zigzag (n : BitVec 64) : BitVec 64 :=
  (n <<< 1) ^^^ n.sshiftRight 63

/-- The inverse of `zigzag`. -/
def unzigzag (u : BitVec 64) : BitVec 64 :=
  (u >>> 1) ^^^ (0 - (u &&& 1))

theorem unzigzag_zigzag (n : BitVec 64) : unzigzag (zigzag n) = n := by
  simp only [zigzag, unzigzag]
  bv_decide

/-! ## Variable-length unsigned integers -/

/-- Seven bits per byte, least significant group first; the high bit marks
a continuation. -/
def varint (n : Nat) : List UInt8 :=
  if h : n < 128 then [n.toUInt8]
  else (n % 128 + 128).toUInt8 :: varint (n / 128)
termination_by n
decreasing_by omega

/-- Reads at most `limit` bytes of a varint. -/
def readVarintN : Nat → List UInt8 → Option (Nat × List UInt8)
  | 0, _ => none
  | _ + 1, [] => none
  | limit + 1, b :: rest =>
    if b.toNat < 128 then some (b.toNat, rest)
    else (readVarintN limit rest).map fun (n, r) => (b.toNat - 128 + 128 * n, r)

/-- Avro bounds a long's varint at ten bytes. Bits past the 64th, which only a
tenth byte can carry, are dropped, as the Server's Avro reader drops them. -/
def readVarint (input : List UInt8) : Option (Nat × List UInt8) :=
  (readVarintN 10 input).map fun (n, rest) => (n % 2 ^ 64, rest)

theorem toNat_toUInt8_of_lt {n : Nat} (h : n < 256) : n.toUInt8.toNat = n := by
  simp [UInt8.toNat_ofNat']
  omega

theorem readVarintN_varint (k n : Nat) (rest : List UInt8) (h : n < 128 ^ (k + 1)) :
    readVarintN (k + 1) (varint n ++ rest) = some (n, rest) := by
  induction k generalizing n with
  | zero =>
    have small : n < 128 := by simpa using h
    rw [varint]
    simp only [small, ↓reduceDIte, List.singleton_append, readVarintN, toNat_toUInt8_of_lt (by omega : n < 256)]
    simp
  | succ k ih =>
    rw [varint]
    by_cases small : n < 128
    · simp only [small, ↓reduceDIte, List.singleton_append, readVarintN, toNat_toUInt8_of_lt (by omega : n < 256)]
      simp
    · simp only [small, ↓reduceDIte, List.cons_append, readVarintN]
      rw [toNat_toUInt8_of_lt (by omega : n % 128 + 128 < 256)]
      have hk : n / 128 < 128 ^ (k + 1) := by
        rw [Nat.pow_succ] at h
        exact Nat.div_lt_of_lt_mul (by rw [Nat.mul_comm]; exact h)
      rw [ih (n / 128) hk]
      have : ¬ (n % 128 + 128 < 128) := by omega
      simp only [this, ↓reduceIte, Option.map_some, Option.some.injEq, Prod.mk.injEq, and_true]
      omega

theorem readVarint_varint (n : Nat) (rest : List UInt8) (h : n < 2 ^ 64) :
    readVarint (varint n ++ rest) = some (n, rest) := by
  have h10 : n < 128 ^ 10 := by
    have : (2 : Nat) ^ 64 ≤ 128 ^ 10 := by decide
    omega
  simp [readVarint, readVarintN_varint 9 n rest h10, Nat.mod_eq_of_lt h]

theorem varint_ne_nil (n : Nat) : varint n ≠ [] := by
  rw [varint]; split <;> simp

/-! ## Longs -/

/-- An Avro `long`. -/
def writeLong (n : BitVec 64) : List UInt8 :=
  varint (zigzag n).toNat

def readLong (input : List UInt8) : Option (BitVec 64 × List UInt8) :=
  (readVarint input).map fun (u, rest) => (unzigzag (BitVec.ofNat 64 u), rest)

theorem readLong_writeLong (n : BitVec 64) (rest : List UInt8) :
    readLong (writeLong n ++ rest) = some (n, rest) := by
  simp [readLong, writeLong, readVarint_varint _ rest (BitVec.isLt _), unzigzag_zigzag]

theorem writeLong_ne_nil (n : BitVec 64) : writeLong n ≠ [] := varint_ne_nil _

/-- A count or length written as an Avro long. -/
def writeCount (n : Nat) : List UInt8 := writeLong (BitVec.ofNat 64 n)

/-- A long read as a non-negative count. -/
def readCount (input : List UInt8) : Option (Nat × List UInt8) :=
  match readLong input with
  | some (n, rest) => if n.toInt < 0 then none else some (n.toInt.toNat, rest)
  | none => none

theorem readCount_writeCount (n : Nat) (rest : List UInt8) (h : n < 2 ^ 63) :
    readCount (writeCount n ++ rest) = some (n, rest) := by
  simp only [readCount, writeCount, readLong_writeLong]
  have hlt : (BitVec.ofNat 64 n).toInt = n := by
    rw [BitVec.toInt_ofNat', Int.bmod_eq_of_le] <;> omega
  simp [hlt]

/-! ## Length-prefixed bytes -/

def writeBytes (bytes : List UInt8) : List UInt8 :=
  writeCount bytes.length ++ bytes

def readBytes (input : List UInt8) : Option (List UInt8 × List UInt8) :=
  match readCount input with
  | some (n, rest) => if n ≤ rest.length then some (rest.take n, rest.drop n) else none
  | none => none

theorem readBytes_writeBytes (bytes rest : List UInt8) (h : bytes.length < 2 ^ 63) :
    readBytes (writeBytes bytes ++ rest) = some (bytes, rest) := by
  simp [readBytes, writeBytes, List.append_assoc, readCount_writeCount _ _ h]

/-! ## Doubles

A double is its IEEE 754 binary64 bit pattern, written little-endian. The
protocol refuses NaN and the infinities. -/

def writeFixed64 (bits : BitVec 64) : List UInt8 :=
  (List.range 8).map fun i => (bits >>> (8 * i)).toNat.toUInt8

def readFixed64 : List UInt8 → Option (BitVec 64 × List UInt8)
  | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest =>
    some ((b7.toBitVec ++ b6.toBitVec ++ b5.toBitVec ++ b4.toBitVec ++
      b3.toBitVec ++ b2.toBitVec ++ b1.toBitVec ++ b0.toBitVec).cast (by decide), rest)
  | _ => none

theorem toBitVec_byte (x : BitVec 64) : (x.toNat.toUInt8).toBitVec = x.setWidth 8 := by
  apply BitVec.eq_of_toNat_eq
  simp [UInt8.toNat_ofNat', BitVec.toNat_setWidth]

theorem readFixed64_writeFixed64 (bits : BitVec 64) (rest : List UInt8) :
    readFixed64 (writeFixed64 bits ++ rest) = some (bits, rest) := by
  simp only [writeFixed64, List.range_succ, List.range_zero, List.nil_append,
    List.map_cons, List.map_nil, List.cons_append, readFixed64, toBitVec_byte,
    Option.some.injEq, Prod.mk.injEq, and_true]
  simp only [BitVec.cast_eq]
  bv_decide

/-- Not NaN and not infinite: the exponent field is not all ones. -/
def finiteDouble (bits : BitVec 64) : Bool :=
  (bits >>> 52) &&& 0x7FF != 0x7FF

end DurableWorkflow.Codec
