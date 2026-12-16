import DurableWorkflow.Codec.AvroJsonProofs

/-!
# Avro JSON ↔ binary single-object frames

The Server's ingress (`transcode`) and the model's egress (`toJson`) are exact
inverses on everything the protocol carries:

* `transcode_limits`: oversized input is refused before it is read; whatever
  frame comes out fits the output limit and holds a well-formed value within
  the depth and value limits, read in the document's member order.
* `json_binary_json`: the frame ingress stores reads back as the value the
  document held, and that value's egress document transcodes to the same frame.
* `binary_json_binary`: a stored frame's egress document transcodes back to
  the same frame when the frame is canonical, and to its canonical form
  otherwise.
* `long_ne_double`: a long and a double never share a frame, whatever their
  numbers.
-/

namespace DurableWorkflow.Codec

variable {D : DoubleSyntax}

theorem transcode_inputSize {inputSize limit : Nat} {json : Json} (h : inputSize > limit) :
    transcode D inputSize json limit = .error .inputSize := by
  simp [transcode, h]

/-- What ingress lets through. -/
theorem transcode_limits {inputSize limit : Nat} {json : Json} {frame : List UInt8}
    (hj : json.Bounded) (h : transcode D inputSize json limit = .ok frame) :
    inputSize ≤ limit ∧ base64Length frame.length ≤ limit ∧
      ∃ v, frame = encode v ∧ readJson D 0 maxValues json = .ok (v, maxValues - count v) ∧
        WellFormed v ∧ nesting v ≤ maxDepth ∧ count v ≤ maxValues := by
  unfold transcode at h
  split at h
  · cases h
  rename_i hin
  split at h
  · cases h
  rename_i v left hread
  split at h
  · cases h
  rename_i hout
  cases h
  obtain ⟨hwf, hd, hc⟩ := readJson_sound json hj (by decide) hread
  refine ⟨by omega, by omega, v, rfl, ?_, hwf, by omega, by omega⟩
  rw [hread]; congr 2; omega

/-- **JSON → binary → JSON.** -/
theorem json_binary_json (hD : D.Exact) {inputSize limit : Nat} {json : Json} {frame : List UInt8}
    (hj : json.Bounded) (h : transcode D inputSize json limit = .ok frame) :
    ∃ v, readJson D 0 maxValues json = .ok (v, maxValues - count v) ∧ decode frame = some v ∧
      ∀ size ≤ limit, transcode D size (toJson D v) limit = .ok frame := by
  obtain ⟨-, hout, v, rfl, hread, hwf, hd, hc⟩ := transcode_limits hj h
  refine ⟨v, hread, decode_encode hwf, fun size hsize => ?_⟩
  have := readJson_toJson hD hwf 0 maxValues (by omega) hc
  simp [transcode, show ¬ size > limit by omega, this, show ¬ base64Length (encode v).length > limit by omega]

/-- **Binary → JSON → binary.** A frame's value comes back as the frame
the writer produces for it: the same frame when it was canonical. -/
theorem binary_json_binary (hD : D.Exact) {frame : List UInt8} {v : Value} {size limit : Nat}
    (hdec : decode frame = some v) (hwf : WellFormed v) (hd : nesting v ≤ maxDepth) (hc : count v ≤ maxValues)
    (hsize : size ≤ limit) (hout : base64Length (encode v).length ≤ limit) :
    transcode D size (toJson D v) limit = .ok (encode v) ∧ decode (encode v) = decode frame := by
  have := readJson_toJson hD hwf 0 maxValues (by omega) hc
  refine ⟨?_, by rw [hdec, decode_encode hwf]⟩
  simp [transcode, show ¬ size > limit by omega, this, show ¬ base64Length (encode v).length > limit by omega]

/-- Different well-formed values have different frames. -/
theorem encode_injective {v w : Value} (hv : WellFormed v) (hw : WellFormed w) (h : encode v = encode w) :
    v = w := by
  have := decode_encode hv
  rw [h, decode_encode hw] at this
  exact (Option.some.inj this).symm

/-- **Long and double stay distinct.** -/
theorem long_ne_double (n bits : BitVec 64) (hfin : finiteDouble bits = true) :
    encode (.long n) ≠ encode (.double bits) := by
  intro h
  cases encode_injective (.long n) (.double bits hfin) h

/-- The Avro JSON of a long and of a double never read as each other. -/
theorem toJson_long_ne_double (hD : D.Exact) (n bits : BitVec 64) (hfin : finiteDouble bits = true) :
    toJson D (.long n) ≠ toJson D (.double bits) := by
  intro h
  have hl := readJson_toJson hD (.long n) 0 maxValues (by simp [nesting, maxDepth]) (by simp [count, maxValues])
  have hd := readJson_toJson hD (.double bits hfin) 0 maxValues (by simp [nesting, maxDepth])
    (by simp [count, maxValues])
  rw [h, hd] at hl
  cases hl

end DurableWorkflow.Codec
