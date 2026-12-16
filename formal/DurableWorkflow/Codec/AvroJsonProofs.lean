import DurableWorkflow.Codec.AvroJson
import DurableWorkflow.Codec.RoundTrip

namespace DurableWorkflow.Codec

/-! ## Longs -/

theorem toNat_charOfNat (k : Nat) (h : k < 256) : (Char.ofNat k).toNat = k := by
  have hv : k.isValidChar := Or.inl (by omega)
  simp [Char.ofNat, Char.ofNatAux, hv, Char.toNat, UInt32.toNat_ofNatLT]

theorem digitValue_digitChar (d : Nat) (h : d < 10) : digitValue (digitChar d) = some d := by
  simp only [digitValue, digitChar, toNat_charOfNat (48 + d) (by omega)]
  simp; omega

theorem readDigits_append (cs : List Char) (c : Char) :
    readDigits (cs ++ [c]) = (readDigits cs).bind fun a => (digitValue c).map fun d => a * 10 + d := by
  simp [readDigits, List.foldl_append]

theorem readDigits_decimal (n : Nat) : readDigits (decimal n) = some n := by
  induction n using Nat.strongRecOn with
  | ind n ih =>
    rw [decimal]
    split
    · simp [readDigits, digitValue_digitChar n (by assumption)]
    · rw [readDigits_append, ih (n / 10) (by omega), digitValue_digitChar (n % 10) (by omega)]
      simp; omega

theorem decimal_shape (n : Nat) : ∃ d rest, d < 10 ∧ decimal n = digitChar d :: rest ∧ (d = 0 → n = 0) := by
  induction n using Nat.strongRecOn with
  | ind n ih =>
    rw [decimal]
    split
    · exact ⟨n, [], by omega, rfl, id⟩
    · obtain ⟨d, rest, hd, h, hz⟩ := ih (n / 10) (by omega)
      exact ⟨d, rest ++ [digitChar (n % 10)], hd, by simp [h], fun h0 => by have := hz h0; omega⟩

theorem digitChar_ne {d : Nat} (hd : d < 10) {c : Char} (hc : c.toNat < 48) : digitChar d ≠ c := by
  intro h
  have := congrArg Char.toNat h
  rw [digitChar, toNat_charOfNat _ (by omega)] at this
  omega

theorem strictDigits_decimal (n : Nat) : strictDigits (decimal n) = true := by
  obtain ⟨d, rest, hd, h, hz⟩ := decimal_shape n
  rw [h]
  by_cases h0 : d = 0
  · subst h0
    have := hz rfl; subst this
    simp [decimal] at h
    obtain ⟨-, rfl⟩ := h
    rfl
  · have hne : digitChar d ≠ '0' := by
      intro hc
      have := congrArg Char.toNat hc
      rw [digitChar, toNat_charOfNat _ (by omega)] at this
      simp at this; omega
    cases rest <;> simp [strictDigits, hne]

theorem splitSign_decimal (n : Nat) : splitSign (decimal n) = (false, decimal n) := by
  obtain ⟨d, rest, hd, h, -⟩ := decimal_shape n
  rw [h]
  have : digitChar d ≠ '-' := digitChar_ne hd (by decide)
  simp [splitSign, this]

theorem parseLong_longText (n : BitVec 64) : parseLong (longText n) = some n := by
  have hlt := @BitVec.toInt_lt 64 n
  have hle := BitVec.le_toInt n
  simp only [Nat.add_one_sub_one] at hlt hle
  unfold parseLong longText
  by_cases hneg : n.toInt < 0
  · have : n.toInt.natAbs ≤ 2 ^ 63 := by omega
    simp only [hneg, ↓reduceIte, String.toList_ofList, splitSign, strictDigits_decimal,
      readDigits_decimal, Option.bind_some, this]
    rw [show -(n.toInt.natAbs : Int) = n.toInt by omega, BitVec.ofInt_toInt]
  · have : n.toInt.toNat < 2 ^ 63 := by omega
    simp only [hneg, ↓reduceIte, String.toList_ofList, splitSign_decimal, strictDigits_decimal,
      readDigits_decimal, Option.bind_some, this, Bool.false_eq_true]
    rw [show ((n.toInt.toNat : Nat) : Int) = n.toInt by omega, BitVec.ofInt_toInt]

/-! ## Bytes -/

theorem textBytes_bytesText (b : List UInt8) : textBytes (bytesText b) = some b := by
  simp only [textBytes, bytesText, String.toList_ofList]
  induction b with
  | nil => rfl
  | cons x xs ih =>
    have hx : (Char.ofNat x.toNat).toNat = x.toNat := toNat_charOfNat _ x.toNat_lt
    simp [List.mapM_cons, hx, x.toNat_lt, ih]

/-! ## Limits -/

mutual
/-- How many levels below this value its deepest member sits. -/
def nesting : Value → Nat
  | .array (v :: vs) => 1 + nestingItems (v :: vs)
  | .map (e :: es) => 1 + nestingEntries (e :: es)
  | _ => 0

def nestingItems : List Value → Nat
  | [] => 0
  | v :: vs => max (nesting v) (nestingItems vs)

def nestingEntries : List (String × Value) → Nat
  | [] => 0
  | (_, v) :: es => max (nesting v) (nestingEntries es)
end

mutual
/-- How many values a value holds, itself included. -/
def count : Value → Nat
  | .array items => 1 + countItems items
  | .map entries => 1 + countEntries entries
  | _ => 1

def countItems : List Value → Nat
  | [] => 0
  | v :: vs => count v + countItems vs

def countEntries : List (String × Value) → Nat
  | [] => 0
  | (_, v) :: es => count v + countEntries es
end

theorem nesting_le_nestingItems {v : Value} {items : List Value} (h : v ∈ items) :
    nesting v ≤ nestingItems items := by
  induction items with
  | nil => simp at h
  | cons w ws ih =>
    simp only [nestingItems]
    rcases List.mem_cons.1 h with rfl | h
    · omega
    · have := ih h; omega

theorem nesting_le_nestingEntries {e : String × Value} {entries : List (String × Value)} (h : e ∈ entries) :
    nesting e.2 ≤ nestingEntries entries := by
  induction entries with
  | nil => simp at h
  | cons w ws ih =>
    obtain ⟨k, v⟩ := w
    simp only [nestingEntries]
    rcases List.mem_cons.1 h with rfl | h
    · exact Nat.le_max_left _ _
    · have := ih h; omega

theorem one_le_count (v : Value) : 1 ≤ count v := by
  cases v <;> simp [count] <;> omega

/-! ## Reading back the writer's Avro JSON -/

variable {D : DoubleSyntax}

theorem readJsonItems_toJsonItems {depth : Nat} (items : List Value)
    (h : ∀ v ∈ items, ∀ budget, count v ≤ budget →
      readJson D depth budget (toJson D v) = .ok (v, budget - count v))
    (budget : Nat) (hb : countItems items ≤ budget) :
    readJsonItems D depth budget (toJsonItems D items) = .ok (items, budget - countItems items) := by
  induction items generalizing budget with
  | nil => simp [toJsonItems, readJsonItems, countItems]
  | cons v vs ih =>
    simp only [countItems] at hb
    have hv := h v List.mem_cons_self budget (by omega)
    have hvs := ih (fun w hw => h w (List.mem_cons_of_mem _ hw)) (budget - count v) (by omega)
    simp only [toJsonItems, readJsonItems, hv, hvs, countItems, Except.ok.injEq, Prod.mk.injEq, true_and]
    omega

theorem readJsonEntries_toJsonEntries {depth : Nat} (entries : List (String × Value))
    (h : ∀ e ∈ entries, ∀ budget, count e.2 ≤ budget →
      readJson D depth budget (toJson D e.2) = .ok (e.2, budget - count e.2))
    (seen : List String) (hnd : (entries.map Prod.fst).Nodup) (hfresh : ∀ e ∈ entries, e.1 ∉ seen)
    (budget : Nat) (hb : countEntries entries ≤ budget) :
    readJsonEntries D depth budget seen (toJsonEntries D entries) =
      .ok (entries, budget - countEntries entries) := by
  induction entries generalizing budget seen with
  | nil => simp [toJsonEntries, readJsonEntries, countEntries]
  | cons e es ih =>
    obtain ⟨k, v⟩ := e
    simp only [countEntries] at hb
    have hv := h (k, v) List.mem_cons_self budget (by show count v ≤ budget; omega)
    simp only at hv
    have hk : k ∉ seen := hfresh (k, v) List.mem_cons_self
    simp only [List.map_cons, List.nodup_cons] at hnd
    have hes := ih (fun w hw => h w (List.mem_cons_of_mem _ hw)) (k :: seen) hnd.2
      (fun w hw hmem => by
        rcases List.mem_cons.1 hmem with heq | hseen
        · exact hnd.1 (heq ▸ List.mem_map_of_mem hw)
        · exact hfresh w (List.mem_cons_of_mem _ hw) hseen)
      (budget - count v) (by omega)
    simp only [toJsonEntries, readJsonEntries, hk, ↓reduceIte, hv, hes, countEntries,
      Except.ok.injEq, Prod.mk.injEq, true_and]
    omega

/-- **Avro JSON round trip.** A well-formed value within the depth and value
limits reads back from its Avro JSON as itself, map member order included,
using exactly its count of the value budget. -/
theorem readJson_toJson (hD : D.Exact) {v : Value} (hv : WellFormed v) :
    ∀ depth budget, depth + nesting v ≤ maxDepth → count v ≤ budget →
      readJson D depth budget (toJson D v) = .ok (v, budget - count v) := by
  induction hv with
  | null =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, readJson, readValueMembers, count, show ¬ depth > maxDepth by omega,
      show budget ≠ 0 by omega]
  | boolean b =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      readScalar, Except.map, Except.map, count, show ¬ depth > maxDepth by omega, show budget ≠ 0 by omega]
  | long n =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      readScalar, Except.map, parseLong_longText, count, show ¬ depth > maxDepth by omega, show budget ≠ 0 by omega]
  | double bits hfin =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      readScalar, Except.map, hD bits hfin, hfin, count, show ¬ depth > maxDepth by omega, show budget ≠ 0 by omega]
  | bytes b _ =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      readScalar, Except.map, textBytes_bytesText, count, show ¬ depth > maxDepth by omega, show budget ≠ 0 by omega]
  | string s _ =>
    intro depth budget hd hb
    simp only [nesting, count] at hd hb
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      readScalar, Except.map, Except.map, count, show ¬ depth > maxDepth by omega, show budget ≠ 0 by omega]
  | array items _ _ ih =>
    intro depth budget hd hb
    have hd0 : ¬ depth > maxDepth := by have := Nat.zero_le (nesting (.array items)); omega
    simp only [count] at hb
    have hitems : ∀ v ∈ items, ∀ budget, count v ≤ budget →
        readJson D (depth + 1) budget (toJson D v) = .ok (v, budget - count v) := by
      intro v hmem budget hb
      apply ih v hmem (depth + 1) budget _ hb
      cases items with
      | nil => simp at hmem
      | cons w ws =>
        have := nesting_le_nestingItems hmem
        simp only [nesting] at hd
        omega
    have hread := readJsonItems_toJsonItems items hitems (budget - 1) (by omega)
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      hd0, show budget ≠ 0 by omega, hread, count]
    omega
  | map entries _ hnd _ _ ih =>
    intro depth budget hd hb
    have hd0 : ¬ depth > maxDepth := by have := Nat.zero_le (nesting (.map entries)); omega
    simp only [count] at hb
    have hentries : ∀ e ∈ entries, ∀ budget, count e.2 ≤ budget →
        readJson D (depth + 1) budget (toJson D e.2) = .ok (e.2, budget - count e.2) := by
      intro e hmem budget hb
      apply ih e hmem (depth + 1) budget _ hb
      cases entries with
      | nil => simp at hmem
      | cons w ws =>
        have := nesting_le_nestingEntries hmem
        simp only [nesting] at hd
        omega
    have hread := readJsonEntries_toJsonEntries entries hentries [] hnd (by simp) (budget - 1) (by omega)
    simp [toJson, tagged, readJson, readValueMembers, readBranch, readField, readPayload, Branch.ofName, Branch.field,
      hd0, show budget ≠ 0 by omega, hread, count]
    omega

/-! ## What the reader accepts -/

/-- A string the binary frame can carry: fewer than 2^63 characters and
UTF-8 bytes. The payload limit is far below this. -/
def Short (s : String) : Prop := s.toList.length < 2 ^ 63 ∧ (stringBytes s).length < 2 ^ 63

/-- Every string in a document, member names included, is `Short`. -/
inductive Json.Bounded : Json → Prop
  | null : Json.Bounded .null
  | bool (b : Bool) : Json.Bounded (.bool b)
  | num (t : String) : Json.Bounded (.num t)
  | str (s : String) : Short s → Json.Bounded (.str s)
  | arr (items : List Json) : (∀ x ∈ items, Json.Bounded x) → Json.Bounded (.arr items)
  | obj (members : List (String × Json)) : (∀ m ∈ members, Short m.1) →
      (∀ m ∈ members, Json.Bounded m.2) → Json.Bounded (.obj members)

theorem nestingItems_le {vs : List Value} {k : Nat} (h : ∀ v ∈ vs, nesting v ≤ k) : nestingItems vs ≤ k := by
  induction vs with
  | nil => simp [nestingItems]
  | cons v vs ih =>
    simp only [nestingItems]
    have := h v List.mem_cons_self
    have := ih fun w hw => h w (List.mem_cons_of_mem _ hw)
    omega

theorem nestingEntries_le {es : List (String × Value)} {k : Nat} (h : ∀ e ∈ es, nesting e.2 ≤ k) :
    nestingEntries es ≤ k := by
  induction es with
  | nil => simp [nestingEntries]
  | cons e es ih =>
    obtain ⟨key, v⟩ := e
    simp only [nestingEntries]
    have : nesting v ≤ k := h (key, v) List.mem_cons_self
    have := ih fun w hw => h w (List.mem_cons_of_mem _ hw)
    omega

theorem length_le_countItems (vs : List Value) : vs.length ≤ countItems vs := by
  induction vs with
  | nil => simp [countItems]
  | cons v vs ih => have := one_le_count v; simp only [countItems, List.length_cons]; omega

theorem length_le_countEntries (es : List (String × Value)) : es.length ≤ countEntries es := by
  induction es with
  | nil => simp [countEntries]
  | cons e es ih =>
    obtain ⟨k, v⟩ := e
    have := one_le_count v; simp only [countEntries, List.length_cons]; omega

theorem length_mapM_option {f : Char → Option UInt8} :
    ∀ {cs : List Char} {b : List UInt8}, cs.mapM f = some b → b.length = cs.length
  | [], b, h => by simp at h; subst h; rfl
  | c :: cs, b, h => by
    simp only [List.mapM_cons] at h
    cases hc : f c <;> simp [hc] at h
    cases hcs : cs.mapM f <;> simp [hcs] at h
    subst h
    simp [length_mapM_option hcs]

theorem length_textBytes {s : String} {b : List UInt8} (h : textBytes s = some b) : b.length = s.toList.length :=
  length_mapM_option h

/-- What a scalar branch accepts is a well-formed scalar. -/
theorem readScalar_sound {branch : Branch} {payload : Json} {v : Value} (hp : payload.Bounded)
    (h : readScalar D branch payload = .ok v) : WellFormed v ∧ nesting v = 0 ∧ count v = 1 := by
  unfold readScalar at h
  split at h <;> (try cases h)
  · exact ⟨.boolean _, rfl, rfl⟩
  · rename_i text
    cases hl : parseLong text <;> simp [hl, Option.elim] at h
    subst h; exact ⟨.long _, rfl, rfl⟩
  · rename_i text
    split at h
    · split at h
      · cases h; exact ⟨.double _ (by assumption), rfl, rfl⟩
      · cases h
    · cases h
  · rename_i s
    cases hb : textBytes s <;> simp [hb, Option.elim] at h
    subst h
    cases hp with
    | str _ hs => exact ⟨.bytes _ (by rw [length_textBytes hb]; exact hs.1), rfl, rfl⟩
  · cases hp with
    | str _ hs => exact ⟨.string _ hs.2, rfl, rfl⟩

/-- What one level of the reader accepts, `budget` already charged for it. -/
def Accepted (depth budget : Nat) (v : Value) (left : Nat) : Prop :=
  WellFormed v ∧ depth + nesting v ≤ maxDepth ∧ left + count v = budget + 1

theorem scalarPayload {branch : Branch} {payload : Json} {depth budget : Nat} {v : Value} {left : Nat}
    (hp : payload.Bounded) (hd : depth ≤ maxDepth)
    (h : (readScalar D branch payload).map (fun v => (v, budget)) = .ok (v, left)) :
    WellFormed v ∧ depth + nesting v ≤ maxDepth ∧ left + count v = budget + 1 := by
  cases hs : readScalar D branch payload <;> simp [hs, Except.map] at h
  obtain ⟨rfl, rfl⟩ := h
  obtain ⟨hwf, hn, hc⟩ := readScalar_sound hp hs
  exact ⟨hwf, by omega, by omega⟩

mutual
theorem readJson_sound : ∀ (j : Json) {depth budget : Nat} {v : Value} {left : Nat},
    j.Bounded → budget < 2 ^ 63 → readJson D depth budget j = .ok (v, left) →
      WellFormed v ∧ depth + nesting v ≤ maxDepth ∧ left + count v = budget
  | .obj members, depth, budget, v, left, hj, hb, h => by
    simp only [readJson] at h
    split at h
    · cases h
    split at h
    · cases h
    cases hj with
    | obj _ hk hm =>
      have := readValueMembers_sound members hk hm (by omega) (by omega) h
      exact ⟨this.1, this.2.1, by have := this.2.2; omega⟩
  | .null, _, _, _, _, _, _, h => by simp only [readJson] at h; split at h <;> (try split at h) <;> cases h
  | .bool _, _, _, _, _, _, _, h => by simp only [readJson] at h; split at h <;> (try split at h) <;> cases h
  | .num _, _, _, _, _, _, _, h => by simp only [readJson] at h; split at h <;> (try split at h) <;> cases h
  | .str _, _, _, _, _, _, _, h => by simp only [readJson] at h; split at h <;> (try split at h) <;> cases h
  | .arr _, _, _, _, _, _, _, h => by simp only [readJson] at h; split at h <;> (try split at h) <;> cases h

theorem readValueMembers_sound : ∀ (members : List (String × Json)) {depth budget : Nat} {v : Value} {left : Nat},
    (∀ m ∈ members, Short m.1) → (∀ m ∈ members, m.2.Bounded) → budget < 2 ^ 63 → depth ≤ maxDepth →
      readValueMembers D depth budget members = .ok (v, left) → Accepted depth budget v left
  | (key, .null) :: rest, depth, budget, v, left, _, _, _, hd, h => by
    simp only [readValueMembers] at h
    split at h
    · split at h
      · cases h; exact ⟨.null, by simp [nesting]; omega, by simp [count]⟩
      · cases h
    · cases h
  | (key, .obj branchMembers) :: rest, depth, budget, v, left, _, hm, hb, hd, h => by
    simp only [readValueMembers] at h
    split at h
    · split at h
      · rename_i result hr
        split at h
        · cases h
          cases hm (key, .obj branchMembers) List.mem_cons_self with
          | obj _ hk hbm => exact readBranch_sound branchMembers hk hbm hb hd hr
        · cases h
      · cases h
    · cases h
  | [], _, _, _, _, _, _, _, _, h => by simp [readValueMembers] at h
  | (_, .bool _) :: _, _, _, _, _, _, _, _, _, h => by simp [readValueMembers] at h
  | (_, .num _) :: _, _, _, _, _, _, _, _, _, h => by simp [readValueMembers] at h
  | (_, .str _) :: _, _, _, _, _, _, _, _, _, h => by simp [readValueMembers] at h
  | (_, .arr _) :: _, _, _, _, _, _, _, _, _, h => by simp [readValueMembers] at h

theorem readBranch_sound : ∀ (members : List (String × Json)) {depth budget : Nat} {v : Value} {left : Nat},
    (∀ m ∈ members, Short m.1) → (∀ m ∈ members, m.2.Bounded) → budget < 2 ^ 63 → depth ≤ maxDepth →
      readBranch D depth budget members = .ok (v, left) → Accepted depth budget v left
  | (name, .obj fieldMembers) :: rest, depth, budget, v, left, _, hm, hb, hd, h => by
    simp only [readBranch] at h
    split at h
    · rename_i branch _
      split at h
      · rename_i result hr
        split at h
        · cases h
          cases hm (name, .obj fieldMembers) List.mem_cons_self with
          | obj _ hk hfm => exact readField_sound branch fieldMembers hk hfm hb hd hr
        · cases h
      · cases h
    · cases h
  | [], _, _, _, _, _, _, _, _, h => by simp [readBranch] at h
  | (_, .null) :: _, _, _, _, _, _, _, _, _, h => by simp [readBranch] at h
  | (_, .bool _) :: _, _, _, _, _, _, _, _, _, h => by simp [readBranch] at h
  | (_, .num _) :: _, _, _, _, _, _, _, _, _, h => by simp [readBranch] at h
  | (_, .str _) :: _, _, _, _, _, _, _, _, _, h => by simp [readBranch] at h
  | (_, .arr _) :: _, _, _, _, _, _, _, _, _, h => by simp [readBranch] at h

theorem readField_sound : ∀ (branch : Branch) (members : List (String × Json)) {depth budget : Nat} {v : Value}
    {left : Nat}, (∀ m ∈ members, Short m.1) → (∀ m ∈ members, m.2.Bounded) → budget < 2 ^ 63 →
      depth ≤ maxDepth → readField D depth budget branch members = .ok (v, left) → Accepted depth budget v left
  | branch, (field, payload) :: rest, depth, budget, v, left, _, hm, hb, hd, h => by
    simp only [readField] at h
    split at h
    · split at h
      · rename_i result hr
        split at h
        · cases h
          exact readPayload_sound branch payload (hm (field, payload) List.mem_cons_self) hb hd hr
        · cases h
      · cases h
    · cases h
  | _, [], _, _, _, _, _, _, _, _, h => by simp [readField] at h

theorem readPayload_sound : ∀ (branch : Branch) (payload : Json) {depth budget : Nat} {v : Value} {left : Nat},
    payload.Bounded → budget < 2 ^ 63 → depth ≤ maxDepth →
      readPayload D depth budget branch payload = .ok (v, left) → Accepted depth budget v left
  | branch, .arr items, depth, budget, v, left, hp, hb, hd, h => by
    simp only [readPayload] at h
    split at h
    · split at h
      · rename_i vs left' hr
        cases h
        cases hp with
        | arr _ hitems =>
          obtain ⟨hwf, hdepth, hcount⟩ := readJsonItems_sound items hitems hb hr
          have hlen := length_le_countItems vs
          refine ⟨.array vs (by omega) hwf, ?_, by simp only [count]; omega⟩
          cases vs with
          | nil => simp only [nesting]; omega
          | cons w ws =>
            have := nestingItems_le (k := maxDepth - (depth + 1)) (vs := w :: ws)
              fun x hx => by have := hdepth x hx; omega
            simp only [nesting]
            have := hdepth w List.mem_cons_self
            omega
      · cases h
    · have ⟨v', hv'⟩ : ∃ v', readScalar D branch (.arr items) = .ok v' := by
        cases hs : readScalar D branch (.arr items) <;> simp [hs, Except.map] at h; exact ⟨_, rfl⟩
      simp [hv', Except.map] at h
      obtain ⟨rfl, rfl⟩ := h
      obtain ⟨hwf, hn, hc⟩ := readScalar_sound hp hv'
      exact ⟨hwf, by omega, by omega⟩
  | branch, .obj members, depth, budget, v, left, hp, hb, hd, h => by
    simp only [readPayload] at h
    split at h
    · split at h
      · rename_i es left' hr
        cases h
        cases hp with
        | obj _ hk hm =>
          obtain ⟨hes, hnd, hcount⟩ := readJsonEntries_sound members [] hk hm hb hr
          have hlen := length_le_countEntries es
          refine ⟨.map es (by omega) hnd (fun e he => (hes e he).1.2) (fun e he => (hes e he).2.1), ?_,
            by simp only [count]; omega⟩
          cases es with
          | nil => simp only [nesting]; omega
          | cons w ws =>
            have := nestingEntries_le (k := maxDepth - (depth + 1)) (es := w :: ws)
              fun x hx => by have := (hes x hx).2.2; omega
            simp only [nesting]
            have := (hes w List.mem_cons_self).2.2
            omega
      · cases h
    · have ⟨v', hv'⟩ : ∃ v', readScalar D branch (.obj members) = .ok v' := by
        cases hs : readScalar D branch (.obj members) <;> simp [hs, Except.map] at h; exact ⟨_, rfl⟩
      simp [hv', Except.map] at h
      obtain ⟨rfl, rfl⟩ := h
      obtain ⟨hwf, hn, hc⟩ := readScalar_sound hp hv'
      exact ⟨hwf, by omega, by omega⟩
  | branch, .null, depth, budget, v, left, hp, hb, hd, h => scalarPayload hp hd h
  | branch, .bool _, depth, budget, v, left, hp, hb, hd, h => scalarPayload hp hd h
  | branch, .num _, depth, budget, v, left, hp, hb, hd, h => scalarPayload hp hd h
  | branch, .str _, depth, budget, v, left, hp, hb, hd, h => scalarPayload hp hd h

theorem readJsonItems_sound : ∀ (items : List Json) {depth budget : Nat} {vs : List Value} {left : Nat},
    (∀ x ∈ items, x.Bounded) → budget < 2 ^ 63 → readJsonItems D depth budget items = .ok (vs, left) →
      (∀ v ∈ vs, WellFormed v) ∧ (∀ v ∈ vs, depth + nesting v ≤ maxDepth) ∧ left + countItems vs = budget
  | [], _, _, _, _, _, _, h => by
    simp [readJsonItems] at h; obtain ⟨rfl, rfl⟩ := h; simp [countItems]
  | item :: items, depth, budget, vs, left, hitems, hb, h => by
    simp only [readJsonItems] at h
    split at h
    · rename_i v left' hv
      split at h
      · rename_i ws left'' hws
        cases h
        obtain ⟨hwf, hd, hc⟩ := readJson_sound item (hitems item List.mem_cons_self) hb hv
        obtain ⟨hwfs, hds, hcs⟩ := readJsonItems_sound items (fun x hx => hitems x (List.mem_cons_of_mem _ hx))
          (by omega) hws
        refine ⟨fun w hw => ?_, fun w hw => ?_, by simp only [countItems]; omega⟩
        · rcases List.mem_cons.1 hw with rfl | hw
          · exact hwf
          · exact hwfs w hw
        · rcases List.mem_cons.1 hw with rfl | hw
          · exact hd
          · exact hds w hw
      · cases h
    · cases h

theorem readJsonEntries_sound : ∀ (members : List (String × Json)) (seen : List String) {depth budget : Nat}
    {es : List (String × Value)} {left : Nat}, (∀ m ∈ members, Short m.1) → (∀ m ∈ members, m.2.Bounded) →
      budget < 2 ^ 63 → readJsonEntries D depth budget seen members = .ok (es, left) →
      (∀ e ∈ es, (e.1 ∉ seen ∧ (stringBytes e.1).length < 2 ^ 63) ∧ WellFormed e.2 ∧
        depth + nesting e.2 ≤ maxDepth) ∧ (es.map Prod.fst).Nodup ∧ left + countEntries es = budget
  | [], _, _, _, _, _, _, _, _, h => by
    simp [readJsonEntries] at h; obtain ⟨rfl, rfl⟩ := h; simp [countEntries]
  | (key, member) :: members, seen, depth, budget, es, left, hk, hm, hb, h => by
    simp only [readJsonEntries] at h
    split at h
    · cases h
    · rename_i hfresh
      split at h
      · rename_i v left' hv
        split at h
        · rename_i rest left'' hrest
          cases h
          obtain ⟨hwf, hd, hc⟩ := readJson_sound member (hm (key, member) List.mem_cons_self) hb hv
          obtain ⟨hes, hnd, hcs⟩ := readJsonEntries_sound members (key :: seen)
            (fun x hx => hk x (List.mem_cons_of_mem _ hx)) (fun x hx => hm x (List.mem_cons_of_mem _ hx))
            (by omega) hrest
          refine ⟨fun e he => ?_, ?_, by simp only [countEntries]; omega⟩
          · rcases List.mem_cons.1 he with rfl | he
            · exact ⟨⟨hfresh, (hk (key, member) List.mem_cons_self).2⟩, hwf, hd⟩
            · obtain ⟨⟨hnot, hshort⟩, hw, hdw⟩ := hes e he
              exact ⟨⟨fun hs => hnot (List.mem_cons_of_mem _ hs), hshort⟩, hw, hdw⟩
          · simp only [List.map_cons, List.nodup_cons]
            refine ⟨fun hmem => ?_, hnd⟩
            obtain ⟨e, he, heq⟩ := List.mem_map.1 hmem
            exact (hes e he).1.1 (heq ▸ List.mem_cons_self)
        · cases h
      · cases h
end

end DurableWorkflow.Codec
