import DurableWorkflow.Codec.Value

/-!
# Binary round trip

`decode (encode v) = some v` for every well-formed value, and the reader
returns exactly the bytes after a datum, so the writer's datum is read back
whole inside any surrounding input.
-/

namespace DurableWorkflow.Codec

mutual
/-- Nesting depth: scalars are 0, an array or map is one more than its
deepest member. -/
def depth : Value → Nat
  | .array items => 1 + depthItems items
  | .map entries => 1 + depthEntries entries
  | _ => 0

def depthItems : List Value → Nat
  | [] => 0
  | v :: vs => max (depth v) (depthItems vs)

def depthEntries : List (String × Value) → Nat
  | [] => 0
  | (_, v) :: es => max (depth v) (depthEntries es)
end

theorem depth_le_depthItems {v : Value} {items : List Value} (h : v ∈ items) :
    depth v ≤ depthItems items := by
  induction items with
  | nil => simp at h
  | cons w ws ih =>
    simp only [depthItems]
    rcases List.mem_cons.1 h with rfl | h
    · omega
    · have := ih h; omega

theorem depth_le_depthEntries {e : String × Value} {entries : List (String × Value)} (h : e ∈ entries) :
    depth e.2 ≤ depthEntries entries := by
  induction entries with
  | nil => simp at h
  | cons w ws ih =>
    obtain ⟨k, v⟩ := w
    simp only [depthEntries]
    rcases List.mem_cons.1 h with rfl | h
    · exact Nat.le_max_left _ _
    · have := ih h; omega

/-! ## Repeated keys -/

theorem foldl_insertEntry (entries acc : List (String × Value))
    (h : (acc.map Prod.fst ++ entries.map Prod.fst).Nodup) :
    entries.foldl insertEntry acc = acc ++ entries := by
  induction entries generalizing acc with
  | nil => simp
  | cons e es ih =>
    have hnew : (acc.any fun x => x.1 == e.1) = false := by
      simp only [List.any_eq_false, beq_iff_eq]
      intro x hx heq
      have hnd := h
      rw [List.map_cons, List.nodup_append] at hnd
      exact hnd.2.2 x.1 (List.mem_map_of_mem hx) e.1 (List.mem_cons_self) heq
    simp only [List.foldl_cons, insertEntry, hnew, Bool.false_eq_true, ↓reduceIte]
    rw [ih]
    · simp
    · simpa [List.map_append, List.append_assoc] using h

theorem dedupe_of_nodup (entries : List (String × Value)) (h : (entries.map Prod.fst).Nodup) :
    dedupe entries = entries := by
  simpa [dedupe] using foldl_insertEntry entries [] (by simpa using h)

/-! ## Reading back what was written -/

theorem readCount_writeLong_zero (rest : List UInt8) : readCount (writeLong 0#64 ++ rest) = some (0, rest) :=
  readCount_writeCount 0 rest (by decide)

theorem readItems_writeItems (fuel : Nat) (items : List Value)
    (h : ∀ v ∈ items, ∀ rest, readValue fuel (write v ++ rest) = some (v, rest)) (rest : List UInt8) :
    readItems fuel items.length (writeItems items ++ rest) = some (items, rest) := by
  induction items with
  | nil => simp [writeItems, readItems]
  | cons v vs ih =>
    have hv := h v List.mem_cons_self
    have hvs := ih fun w hw => h w (List.mem_cons_of_mem _ hw)
    simp only [List.length_cons, writeItems, List.append_assoc, readItems, hv, hvs, Option.map_some]

theorem readEntries_writeEntries (fuel : Nat) (entries : List (String × Value))
    (hk : ∀ e ∈ entries, (stringBytes e.1).length < 2 ^ 63)
    (h : ∀ e ∈ entries, ∀ rest, readValue fuel (write e.2 ++ rest) = some (e.2, rest)) (rest : List UInt8) :
    readEntries fuel entries.length (writeEntries entries ++ rest) = some (entries, rest) := by
  induction entries with
  | nil => simp [writeEntries, readEntries]
  | cons e es ih =>
    obtain ⟨k, v⟩ := e
    have hv := h (k, v) List.mem_cons_self
    have hkey := hk (k, v) List.mem_cons_self
    have hes := ih (fun w hw => hk w (List.mem_cons_of_mem _ hw)) (fun w hw => h w (List.mem_cons_of_mem _ hw))
    simp only at hv hkey
    simp only [List.length_cons, writeEntries, List.append_assoc, readEntries,
      readBytes_writeBytes _ _ hkey, utf8_stringBytes, hv, hes, Option.map_some]

/-- The reader reads a well-formed value's datum back, leaving the input after
it untouched, given nesting budget `2 * depth v + 1`. -/
theorem readValue_write {v : Value} (hv : WellFormed v) :
    ∀ (fuel : Nat) (rest : List UInt8), 2 * depth v + 1 ≤ fuel →
      readValue fuel (write v ++ rest) = some (v, rest) := by
  induction hv with
  | null =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    simp [write, readValue, readLong_writeLong]
  | boolean b =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    cases b <;> simp [write, readValue, readLong_writeLong, List.append_assoc]
  | long n =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    simp [write, readValue, readLong_writeLong, List.append_assoc]
  | double bits hfin =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    simp [write, readValue, readLong_writeLong, List.append_assoc, readFixed64_writeFixed64, hfin]
  | bytes b hlen =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    simp [write, readValue, readLong_writeLong, List.append_assoc, readBytes_writeBytes _ _ hlen]
  | string s hlen =>
    intro fuel rest hf
    obtain ⟨f, rfl⟩ : ∃ f, fuel = f + 1 := ⟨fuel - 1, by omega⟩
    simp [write, readValue, readLong_writeLong, List.append_assoc, readBytes_writeBytes _ _ hlen,
      utf8_stringBytes]
  | array items hlen _ ih =>
    intro fuel rest hf
    simp only [depth] at hf
    obtain ⟨g, rfl⟩ : ∃ g, fuel = g + 2 + 1 := ⟨fuel - 3, by omega⟩
    have hitems : ∀ v ∈ items, ∀ rest, readValue (g + 1) (write v ++ rest) = some (v, rest) :=
      fun v hv rest => ih v hv (g + 1) rest (by have := depth_le_depthItems hv; omega)
    cases items with
    | nil =>
      simp [write, readValue, readItemBlocks, readLong_writeLong, readCount_writeLong_zero]
    | cons item more =>
      have hread := readItems_writeItems (g + 1) (item :: more) hitems (writeLong 0#64 ++ rest)
      simp only [List.length_cons] at hread hlen
      simp [write, readValue, readItemBlocks, readLong_writeLong, List.append_assoc,
        readCount_writeCount _ _ hlen, hread, readCount_writeLong_zero]
  | map entries hlen hnodup hkeys _ ih =>
    intro fuel rest hf
    simp only [depth] at hf
    obtain ⟨g, rfl⟩ : ∃ g, fuel = g + 2 + 1 := ⟨fuel - 3, by omega⟩
    have hentries : ∀ e ∈ entries, ∀ rest, readValue (g + 1) (write e.2 ++ rest) = some (e.2, rest) :=
      fun e he rest => ih e he (g + 1) rest (by have := depth_le_depthEntries he; omega)
    cases entries with
    | nil =>
      simp [write, readValue, readEntryBlocks, readLong_writeLong, readCount_writeLong_zero, dedupe]
    | cons entry more =>
      have hread := readEntries_writeEntries (g + 1) (entry :: more) hkeys hentries (writeLong 0#64 ++ rest)
      simp only [List.length_cons] at hread hlen
      simp [write, readValue, readEntryBlocks, readLong_writeLong, List.append_assoc,
        readCount_writeCount _ _ hlen, hread, readCount_writeLong_zero, dedupe_of_nodup _ hnodup]

/-! ## The frame -/

theorem depthItems_le (items : List Value) (h : ∀ v ∈ items, depth v ≤ (write v).length) :
    depthItems items ≤ (writeItems items).length := by
  induction items with
  | nil => simp [depthItems, writeItems]
  | cons v vs ih =>
    have hv := h v List.mem_cons_self
    have hvs := ih fun w hw => h w (List.mem_cons_of_mem _ hw)
    simp only [depthItems, writeItems, List.length_append]
    omega

theorem depthEntries_le (entries : List (String × Value)) (h : ∀ e ∈ entries, depth e.2 ≤ (write e.2).length) :
    depthEntries entries ≤ (writeEntries entries).length := by
  induction entries with
  | nil => simp [depthEntries, writeEntries]
  | cons e es ih =>
    obtain ⟨k, v⟩ := e
    have hv := h (k, v) List.mem_cons_self
    have hes := ih fun w hw => h w (List.mem_cons_of_mem _ hw)
    simp only [depthEntries, writeEntries, List.length_append] at hv ⊢
    omega

theorem one_le_writeLong (n : BitVec 64) : 1 ≤ (writeLong n).length := by
  have := writeLong_ne_nil n
  cases h : writeLong n with
  | nil => exact absurd h this
  | cons => simp

/-- Every nesting level writes at least one byte. -/
theorem depth_le_length {v : Value} (hv : WellFormed v) : depth v ≤ (write v).length := by
  induction hv with
  | array items _ _ ih =>
    cases items with
    | nil => simp only [depth, depthItems, write, List.length_append]; have := one_le_writeLong 6; omega
    | cons item more =>
      have := depthItems_le (item :: more) ih
      have := one_le_writeLong 6
      simp only [depth, write, List.length_append] at *
      omega
  | map entries _ _ _ _ ih =>
    cases entries with
    | nil => simp only [depth, depthEntries, write, List.length_append]; have := one_le_writeLong 7; omega
    | cons entry more =>
      have := depthEntries_le (entry :: more) ih
      have := one_le_writeLong 7
      simp only [depth, write, List.length_append] at *
      omega
  | _ => simp [depth]

/-- **Binary round trip.** Decoding the frame of a well-formed value gives
back exactly that value, map entry order included. -/
theorem decode_encode {v : Value} (hv : WellFormed v) : decode (encode v) = some v := by
  have hdepth := depth_le_length hv
  have hread := readValue_write hv (2 * (encode v).length + 1) [] (by simp [encode, marker, fingerprint]; omega)
  simp only [List.append_nil] at hread
  simp [decode, encode, marker, fingerprint] at hread ⊢
  simp [hread]

end DurableWorkflow.Codec
