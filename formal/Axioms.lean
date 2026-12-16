import DurableWorkflow

/-!
The proofs rest on Lean's kernel and its three standard axioms only: no
`sorry`, no native evaluation (`bv_decide`, `native_decide`) and no axiom of
the model's own. The build fails if any listed theorem depends on more.
-/

open DurableWorkflow.Codec

/-- info: 'DurableWorkflow.Codec.decode_encode' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms decode_encode

/-- info: 'DurableWorkflow.Codec.readValue_write' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms readValue_write

/-- info: 'DurableWorkflow.Codec.readJson_toJson' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms readJson_toJson

/-- info: 'DurableWorkflow.Codec.readJson_sound' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms readJson_sound

/-- info: 'DurableWorkflow.Codec.transcode_inputSize' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms transcode_inputSize

/-- info: 'DurableWorkflow.Codec.transcode_limits' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms transcode_limits

/-- info: 'DurableWorkflow.Codec.json_binary_json' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms json_binary_json

/-- info: 'DurableWorkflow.Codec.binary_json_binary' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms binary_json_binary

/-- info: 'DurableWorkflow.Codec.encode_injective' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms encode_injective

/-- info: 'DurableWorkflow.Codec.long_ne_double' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms long_ne_double

/-- info: 'DurableWorkflow.Codec.toJson_long_ne_double' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms toJson_long_ne_double

/-- info: 'DurableWorkflow.Codec.parseLong_longText' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms parseLong_longText

/-- info: 'DurableWorkflow.Codec.textBytes_bytesText' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms textBytes_bytesText
