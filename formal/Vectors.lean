import DurableWorkflow.Codec.RoundTrip
import DurableWorkflow.Codec.AvroJson
import DurableWorkflow.Lease.Scenarios
import DurableWorkflow.Lease.ExtendedScenarios
import DurableWorkflow.History.Scenarios
import DurableWorkflow.Receipts.Scenarios
import DurableWorkflow.Versioning.Scenarios
import DurableWorkflow.Compensation.Scenarios
import DurableWorkflow.Codec.Json

/-!
Writes the model's conformance vectors. `lake exe vectors codec` prints
`formal/vectors/codec-value-v1.json`; CI regenerates it and compares.
-/

open DurableWorkflow.Codec

def long (n : Int) : Value := .long (BitVec.ofInt 64 n)

def doubles : List DoubleText := [
  ⟨0x0000000000000000#64, "0.0"⟩,
  ⟨0x8000000000000000#64, "-0.0"⟩,
  ⟨0x401C000000000000#64, "7.0"⟩,
  ⟨0x3FE0000000000000#64, "0.5"⟩,
  ⟨0x4004000000000000#64, "2.5"⟩,
  ⟨0x3FB999999999999A#64, "0.1"⟩,
  ⟨0x7FEFFFFFFFFFFFFF#64, "1.7976931348623157e308"⟩,
  ⟨0x0000000000000001#64, "5e-324"⟩,
  ⟨0x4340000000000000#64, "9007199254740992.0"⟩
]

/-- Other texts serde_json reads to these exact doubles. -/
def doubleSpellings : List DoubleText := [
  ⟨0x3FF0000000000000#64, "1"⟩,
  ⟨0x3FF0000000000000#64, "1e0"⟩,
  ⟨0x3FF0000000000000#64, "100E-2"⟩,
  ⟨0x3FB999999999999A#64, "0.10"⟩,
  ⟨0x8000000000000000#64, "-0e5"⟩
]

def doubleSyntax : DoubleSyntax := DoubleSyntax.ofTable doubles (doubles ++ doubleSpellings)

def nested : Nat → Value
  | 0 => .null
  | n + 1 => .array [nested n]

def valid : List (String × Value) := [
  ("null", .null),
  ("true", .boolean true),
  ("false", .boolean false),
  ("long-zero", long 0),
  ("long-one", long 1),
  ("long-minus-one", long (-1)),
  ("long-63", long 63),
  ("long-64", long 64),
  ("long-minus-64", long (-64)),
  ("long-minus-65", long (-65)),
  ("long-min", long (-(2 ^ 63))),
  ("long-max", long (2 ^ 63 - 1)),
  ("long-2-to-53", long (2 ^ 53)),
  ("long-above-2-to-53", long (2 ^ 53 + 1)),
  ("long-below-minus-2-to-53", long (-(2 ^ 53) - 1))] ++
  (doubles.map fun d => ("double-" ++ d.text, Value.double d.bits)) ++ [
  ("bytes-empty", .bytes []),
  ("bytes-octets", .bytes [0, 1, 0x7F, 0x80, 0xFF]),
  ("string-empty", .string ""),
  ("string-latin", .string "héllo"),
  ("string-cjk-and-separator", .string "日本語 λ  "),
  ("string-astral", .string "😀"),
  ("string-escapes", .string "\"\\\n\t\u0001"),
  ("array-empty", .array []),
  ("array-nested", .array [.null, .array [.boolean true, long 3]]),
  ("map-empty", .map []),
  ("map-member-order-kept", .map [("b", long 1), ("a", long 2)]),
  ("map-nested", .map [("x", .map [("y", .array [long 1, .double 0x4004000000000000#64])])]),
  ("map-unicode-keys", .map [("é", .null), ("e", .null), ("😀", .bytes [])]),
  ("depth-32", nested 32),
  ("depth-64", nested 64)
]

def avroJson (v : Value) : String := render (toJson doubleSyntax v)

def branch (name field : String) (payload : Json) : Json := tagged ("durable_workflow.protocol." ++ name) field payload

def longJson (text : String) : Json := branch "LongValue" "long" (.num text)

def doubleJson (text : String) : Json := branch "DoubleValue" "double" (.num text)

def nullJson : Json := .obj [("value", .null)]

def mapJson (members : List (String × Json)) : Json := branch "MapValue" "entries" (.obj members)

def nestedJson : Nat → Json
  | 0 => nullJson
  | n + 1 => branch "ArrayValue" "items" (.arr [nestedJson n])

/-- Avro JSON the writer never produces that the Server reads, with the
value it reads. -/
def ingress : List (String × Json × Value) := [
  ("long-minus-zero", longJson "-0", long 0),
  ("double-integer-text", doubleJson "1", .double 0x3FF0000000000000#64),
  ("double-exponent", doubleJson "1e0", .double 0x3FF0000000000000#64),
  ("double-upper-exponent", doubleJson "100E-2", .double 0x3FF0000000000000#64),
  ("double-trailing-zero", doubleJson "0.10", .double 0x3FB999999999999A#64),
  ("double-negative-zero-exponent", doubleJson "-0e5", .double 0x8000000000000000#64),
  ("double-and-long-of-one", branch "ArrayValue" "items" (.arr [longJson "1", doubleJson "1"]),
    .array [long 1, .double 0x3FF0000000000000#64]),
  ("map-member-order-kept", mapJson [("z", nullJson), ("a", nullJson), ("m", nullJson)],
    .map [("z", .null), ("a", .null), ("m", .null)])
]

/-- The payload limit the Server's vectors use. -/
def payloadLimit : Nat := 2 * 1024 * 1024

/-- Avro JSON the Server refuses, with the payload limit and the model's error. -/
def jsonRefusals : List (String × Json × Nat × JsonError) := [
  ("long-decimal-point", longJson "1.0", payloadLimit, .invalidLong),
  ("long-exponent", longJson "1e3", payloadLimit, .invalidLong),
  ("long-leading-zero", longJson "01", payloadLimit, .invalidLong),
  ("long-plus-sign", longJson "+1", payloadLimit, .invalidLong),
  ("long-lone-minus", longJson "-", payloadLimit, .invalidLong),
  ("long-above-max", longJson "9223372036854775808", payloadLimit, .invalidLong),
  ("long-below-min", longJson "-9223372036854775809", payloadLimit, .invalidLong),
  ("long-as-string", branch "LongValue" "long" (.str "1"), payloadLimit, .invalidLong),
  ("double-as-string", branch "DoubleValue" "double" (.str "1.5"), payloadLimit, .invalidDouble),
  ("double-overflow", doubleJson "1e999", payloadLimit, .invalidDouble),
  ("boolean-as-string", branch "BooleanValue" "boolean" (.str "true"), payloadLimit, .invalidDatum),
  ("bytes-code-point-256", branch "BytesValue" "bytes" (.str "Ā"), payloadLimit, .invalidBytes),
  ("bytes-as-array", branch "BytesValue" "bytes" (.arr []), payloadLimit, .invalidDatum),
  ("string-as-number", branch "StringValue" "string" (.num "1"), payloadLimit, .invalidDatum),
  ("items-as-object", branch "ArrayValue" "items" (.obj []), payloadLimit, .invalidDatum),
  ("entries-as-array", branch "MapValue" "entries" (.arr []), payloadLimit, .invalidDatum),
  ("unknown-branch", branch "IntValue" "int" (.num "1"), payloadLimit, .invalidDatum),
  ("unqualified-branch", tagged "LongValue" "long" (.num "1"), payloadLimit, .invalidDatum),
  ("wrong-field", branch "LongValue" "int" (.num "1"), payloadLimit, .invalidDatum),
  ("value-empty-object", .obj [("value", .obj [])], payloadLimit, .invalidDatum),
  ("value-missing", .obj [], payloadLimit, .invalidDatum),
  ("value-extra-member", .obj [("value", .null), ("extra", .null)], payloadLimit, .invalidDatum),
  ("value-not-first", .obj [("extra", .null), ("value", .null)], payloadLimit, .invalidDatum),
  ("branch-extra-member", .obj [("value", .obj [("durable_workflow.protocol.LongValue", .obj [("long", .num "1")]),
    ("durable_workflow.protocol.DoubleValue", .obj [("double", .num "1")])])], payloadLimit, .invalidDatum),
  ("field-extra-member", branch "LongValue" "long" (.num "1") |> fun j => match j with
    | .obj [("value", .obj [(name, .obj fields)])] => .obj [("value", .obj [(name, .obj (fields ++ [("x", .null)]))])]
    | other => other, payloadLimit, .invalidDatum),
  ("top-level-array", .arr [], payloadLimit, .invalidDatum),
  ("map-repeated-key", mapJson [("a", nullJson), ("b", nullJson), ("a", nullJson)], payloadLimit, .duplicateMapKey),
  ("map-bad-member-before-repeated-key", mapJson [("a", nullJson), ("b", longJson "1.5"), ("a", nullJson)],
    payloadLimit, .invalidLong),
  ("map-repeated-key-before-bad-member", mapJson [("a", nullJson), ("a", longJson "1.5")], payloadLimit,
    .duplicateMapKey),
  ("depth-65", nestedJson 65, payloadLimit, .depthLimit),
  ("input-over-limit", nullJson, 13, .inputSize),
  ("output-over-limit", nullJson, 14, .outputSize)
]

def header : List UInt8 := marker ++ fingerprint

/-- Frames the model refuses, with the reason. -/
def invalid : List (String × String × List UInt8) := [
  ("empty", "framing", []),
  ("missing-marker", "framing", fingerprint ++ write .null),
  ("wrong-fingerprint", "framing", marker ++ [0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x36] ++ write .null),
  ("header-only", "truncated", header),
  ("trailing-byte", "trailing", encode .null ++ [0]),
  ("truncated-long", "truncated", header ++ writeLong 2 ++ (writeLong (BitVec.ofInt 64 (2 ^ 40))).dropLast),
  ("union-index-8", "datum", header ++ writeLong 8),
  ("union-index-negative", "datum", header ++ writeLong (BitVec.ofInt 64 (-1))),
  ("boolean-byte-2", "datum", header ++ writeLong 1 ++ [2]),
  ("double-nan", "non_finite", header ++ writeLong 3 ++ writeFixed64 0x7FF8000000000000#64),
  ("double-signaling-nan", "non_finite", header ++ writeLong 3 ++ writeFixed64 0x7FF0000000000001#64),
  ("double-infinity", "non_finite", header ++ writeLong 3 ++ writeFixed64 0x7FF0000000000000#64),
  ("double-neg-infinity", "non_finite", header ++ writeLong 3 ++ writeFixed64 0xFFF0000000000000#64),
  ("double-truncated", "truncated", header ++ writeLong 3 ++ [0, 0, 0]),
  ("string-invalid-utf8", "datum", header ++ writeLong 5 ++ writeBytes [0xC3, 0x28]),
  ("string-overlong-utf8", "datum", header ++ writeLong 5 ++ writeBytes [0xC0, 0xAF]),
  ("string-surrogate-utf8", "datum", header ++ writeLong 5 ++ writeBytes [0xED, 0xA0, 0x80]),
  ("string-truncated-utf8", "datum", header ++ writeLong 5 ++ writeBytes [0xC3]),
  ("string-length-past-end", "truncated", header ++ writeLong 5 ++ writeCount 4 ++ [0x61, 0x62]),
  ("bytes-length-past-end", "truncated", header ++ writeLong 4 ++ writeCount 5 ++ [1, 2]),
  ("bytes-length-negative", "datum", header ++ writeLong 4 ++ writeLong (BitVec.ofInt 64 (-1))),
  ("array-unterminated", "truncated", header ++ writeLong 6 ++ writeCount 1 ++ write .null),
  ("map-key-invalid-utf8", "datum", header ++ writeLong 7 ++ writeCount 1 ++ writeBytes [0xFF] ++ write .null ++ writeLong 0),
  ("varint-eleven-bytes", "datum", header ++ writeLong 2 ++ List.replicate 10 0x80 ++ [0x00]),
  ("trailing-byte-after-string", "trailing", encode (.string "ok") ++ [0x00]),
  ("trailing-byte-after-array", "trailing", encode (.array [long 1]) ++ [0x00]),
  ("trailing-byte-after-map", "trailing", encode (.map [("a", long 1)]) ++ [0x00]),
  ("second-datum-concatenated", "trailing", encode .null ++ write .null),
  ("second-frame-concatenated", "trailing", encode .null ++ encode .null)
]

/-- Non-canonical or malformed base64 texts refused by strict RFC 4648 base64
decoding (aligned with durable-workflow/.github#822 and #824). -/
def base64Invalid : List (String × String × String) := [
  ("nonzero-padding-bits", "base64_noncanonical", "wwHioz3/VYAiNwB="),
  ("trailing-newline", "base64_whitespace", "wwHioz3/VYAiNwA=\n"),
  ("leading-space", "base64_whitespace", " wwHioz3/VYAiNwA="),
  ("missing-padding", "base64_padding", "wwHioz3/VYAiNwA"),
  ("extra-padding", "base64_padding", "wwHioz3/VYAiNwA=="),
  ("invalid-length-mod4-1", "base64_length", "A"),
  ("url-safe-alphabet", "base64_alphabet", "wwHioz3_VYAiNwA="),
  ("non-base64-char", "base64_alphabet", "wwHioz3/VYAiNw!=")
]

/-- Frames both readers accept that the writer would not produce: each
reads as a value whose frame is the canonical form. -/
def noncanonical : List (String × List UInt8) := [
  ("varint-redundant-continuation", header ++ [0x80, 0x00]),
  ("varint-above-64-bits", header ++ writeLong 2 ++ List.replicate 9 0xFF ++ [0x7F]),
  ("array-two-blocks", header ++ writeLong 6 ++ writeCount 1 ++ write (long 1) ++ writeCount 1 ++ write (long 2) ++ writeLong 0),
  ("map-repeated-key", header ++ writeLong 7 ++ writeCount 3 ++ writeBytes (stringBytes "a") ++ write (long 1) ++
    writeBytes (stringBytes "b") ++ write (long 2) ++ writeBytes (stringBytes "a") ++ write (long 3) ++ writeLong 0)
]

def field (name value : String) : String := jsonString name ++ ": " ++ value

def validEntry (entry : String × Value) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1),
    field "avro_json" (jsonString (avroJson entry.2)),
    field "wire_base64" (jsonString (base64 (encode entry.2)))] ++ "}"

def invalidEntry (entry : String × String × List UInt8) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1), field "reason" (jsonString entry.2.1),
    field "wire_base64" (jsonString (base64 entry.2.2))] ++ "}"

def noncanonicalEntry (entry : String × List UInt8) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1), field "wire_base64" (jsonString (base64 entry.2)),
    field "canonical_base64" (jsonString (((decode entry.2).map encode).map base64 |>.getD ""))] ++ "}"

def textSize (json : Json) : Nat := (stringBytes (render json)).length

def ingressEntry (entry : String × Json × Value) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1), field "avro_json" (jsonString (render entry.2.1)),
    field "wire_base64" (jsonString (base64 (encode entry.2.2)))] ++ "}"

def jsonRefusalEntry (entry : String × Json × Nat × JsonError) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1), field "avro_json" (jsonString (render entry.2.1)),
    field "limit" (toString entry.2.2.1), field "error" (jsonString entry.2.2.2.code)] ++ "}"

def base64InvalidEntry (entry : String × String × String) : String :=
  "    {" ++ ", ".intercalate [field "id" (jsonString entry.1), field "reason" (jsonString entry.2.1),
    field "wire_base64" (jsonString entry.2.2)] ++ "}"

def codecVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-codec-value/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors codec)") ++ ",\n" ++
  "  " ++ field "protocol" "{\"codec\": \"avro\", \"fingerprint\": \"e2a33dff55802237\"}" ++ ",\n" ++
  "  \"valid\": [\n" ++ ",\n".intercalate (valid.map validEntry) ++ "\n  ],\n" ++
  "  \"invalid\": [\n" ++ ",\n".intercalate (invalid.map invalidEntry) ++ "\n  ],\n" ++
  "  \"base64_strict_invalid\": [\n" ++ ",\n".intercalate (base64Invalid.map base64InvalidEntry) ++ "\n  ],\n" ++
  "  \"noncanonical\": [\n" ++ ",\n".intercalate (noncanonical.map noncanonicalEntry) ++ "\n  ],\n" ++
  "  \"avro_json_ingress\": [\n" ++ ",\n".intercalate (ingress.map ingressEntry) ++ "\n  ],\n" ++
  "  \"avro_json_invalid\": [\n" ++ ",\n".intercalate (jsonRefusals.map jsonRefusalEntry) ++ "\n  ]\n" ++
  "}\n"

namespace LeaseVectors
open DurableWorkflow.Lease

def refusalName : Refusal → String
  | .workerNotRegistered => "worker_not_registered"
  | .taskNotFound => "task_not_found"
  | .taskNotReady => "task_not_ready"
  | .notProvisional => "not_provisional"
  | .notLeased => "not_leased"
  | .leaseExpired => "lease_expired"
  | .ownerMismatch => "owner_mismatch"
  | .attemptMismatch => "attempt_mismatch"
  | .credentialMismatch => "credential_mismatch"
  | .payloadNotAvroJson => "payload_not_avro_json"
  | .runClosed => "run_closed"
  | .runNotOpen => "run_not_open"
  | .notExpired => "not_expired"

def expectation : Outcome → List String
  | .registered _ => [field "expect" (jsonString "registered")]
  | .delivered attempt _ provisional =>
    [field "expect" (jsonString "delivered"), field "attempt" (toString attempt),
     field "provisional" (if provisional then "true" else "false")]
  | .accepted => [field "expect" (jsonString "accepted")]
  | .refused r => [field "expect" (jsonString "refused"), field "model_reason" (jsonString (refusalName r))]

def stepFields : Step → List String
  | .register w => [field "op" (jsonString "register"), field "worker" (jsonString w)]
  | .poll w admission => [field "op" (jsonString "poll"), field "worker" (jsonString w),
      field "admission" (if admission then "true" else "false")]
  | .act a owner (rw, rn) attempt => [field "op" (jsonString a.name), field "owner" (jsonString owner),
      field "registration" ("[" ++ jsonString rw ++ ", " ++ toString rn ++ "]"), field "attempt" (toString attempt)]
  | .expireLeases => [field "op" (jsonString "expire_leases")]
  | .repair => [field "op" (jsonString "repair")]
  | .cancelRun => [field "op" (jsonString "cancel_run")]
  | .cancelRunCooperatively => [field "op" (jsonString "cancel_run_cooperatively")]
  | .terminateRun => [field "op" (jsonString "terminate_run")]

def kindName : Kind → String
  | .workflow => "workflow"
  | .activity => "activity"

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", " ++ field "kind" (jsonString (kindName sc.kind)) ++
  ", " ++ field "abandon" (if sc.abandon then "true" else "false") ++
  ", " ++ field "single_attempt" (if sc.singleAttempt then "true" else "false") ++
  ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun (step, outcome) =>
    "      {" ++ ", ".intercalate (stepFields step ++ expectation outcome) ++ "}") ++
  "\n    ]}"

def leaseVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-lease/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors lease)") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end LeaseVectors

namespace ReceiptVectors
open DurableWorkflow.Receipts

def optionNat : Option Nat → String
  | some n => toString n
  | none => "null"

def opFields : Op → List String
  | .command kind key intent =>
    [field "op" (jsonString (match kind with | .signal => "signal" | .update => "update")),
     field "key" (match key with | some k => jsonString k | none => "null"),
     field "name" (jsonString intent.name),
     field "arguments" ("[" ++ ", ".intercalate (intent.arguments.map toString) ++ "]"),
     field "target_run" (optionNat intent.target)]
  | .close => [field "op" (jsonString "close")]
  | .continueAsNew => [field "op" (jsonString "continue_as_new")]

def outcomeFields : Outcome → List String
  | .accepted c => [field "expect" (jsonString "accepted"), field "command" (toString c)]
  | .retained c => [field "expect" (jsonString "retained"), field "command" (toString c)]
  | .conflict c => [field "expect" (jsonString "conflict"), field "command" (toString c)]
  | .historicalRun => [field "expect" (jsonString "historical_run")]
  | .rejected c => [field "expect" (jsonString "rejected"), field "command" (toString c)]
  | .done => [field "expect" (jsonString "done")]
  | .refused => [field "expect" (jsonString "refused")]

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun (op, outcome) =>
    "      {" ++ ", ".intercalate (opFields op ++ outcomeFields outcome) ++ "}") ++
  "\n    ]}"

def receiptVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-receipts/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors receipts)") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end ReceiptVectors

namespace VersioningVectors
open DurableWorkflow.Versioning

def worker (w : WorkerId) : String := jsonString s!"worker-{w}"

def opFields : Op → List String
  | .register w ids => [field "op" (jsonString "register"), field "worker" (worker w),
      field "patch_ids" ("[" ++ ", ".intercalate (ids.map jsonString) ++ "]")]
  | .retire w => [field "op" (jsonString "retire"), field "worker" (worker w)]
  | .stage p => [field "op" (jsonString "stage"), field "change_id" (jsonString p)]
  | .activate p => [field "op" (jsonString "activate"), field "change_id" (jsonString p)]
  | .poll w => [field "op" (jsonString "poll"), field "worker" (worker w)]
  | .record w p v => [field "op" (jsonString "record"), field "worker" (worker w),
      field "change_id" (jsonString p), field "version" (toString v)]
  | .finish w => [field "op" (jsonString "finish"), field "worker" (worker w)]

def outcomeName : Outcome → String
  | .ok => "ok"
  | .alreadyStaged => "already_staged"
  | .alreadyActive => "already_active"
  | .notStaged => "not_staged"
  | .unready => "unready"
  | .delivered => "delivered"
  | .noTask => "no_task"
  | .notReplayable => "not_replayable"
  | .notHolder => "not_holder"
  | .alreadyRecorded => "already_recorded"
  | .markerMismatch => "marker_mismatch"
  | .unstagedMarker => "unstaged_marker"

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun (op, outcome) =>
    "      {" ++ ", ".intercalate (opFields op ++ [field "expect" (jsonString (outcomeName outcome))]) ++ "}") ++
  "\n    ]}"

def versioningVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-versioning/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors versioning)") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end VersioningVectors

namespace CompensationVectors
open DurableWorkflow.Compensation

def nats (ns : List Nat) : String := "[" ++ ", ".intercalate (ns.map toString) ++ "]"

def stepEntry : Op × Outcome → String
  | (.add name, outcome) => "{" ++ ", ".intercalate [field "op" (jsonString "add"), field "name" (jsonString name),
      field "expect" (jsonString (if outcome = .registered then "registered" else "refused"))] ++ "}"
  | (.compensate fails c, outcome) =>
    let (ran, failed) := match outcome with
      | .compensated ran failed => (ran, failed)
      | _ => ([], [])
    "{" ++ ", ".intercalate [field "op" (jsonString "compensate"), field "fails" (nats fails),
      field "continue_on_error" (if c then "true" else "false"),
      field "expect_ran" (nats ran), field "expect_failed" (nats failed)] ++ "}"

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", " ++
  field "continue_on_error" (if sc.continueOnError then "true" else "false") ++ ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun step => "      " ++ stepEntry step) ++ "\n    ]}"

def compensationVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-compensation/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors compensation)") ++ ",\n" ++
  "  " ++ field "registration_order" (jsonString "1-based; a compensation is named by its registration order") ++ ",\n" ++
  "  " ++ field "expect_ran" (jsonString "every compensation the saga has run so far, by registration order, in the order they ran") ++ ",\n" ++
  "  " ++ field "expect_failed" (jsonString "the failures the compensation reports, in the order they ran") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end CompensationVectors

namespace HistoryVectors
open DurableWorkflow.History

def winnerName : Winner → String
  | .child => "child"
  | .timer => "timer"
  | .signal => "signal"

def reasonName : TerminalReason → String
  | .completed => "completed"
  | .failed => "failed"
  | .cancelled => "cancelled"
  | .cooperativelyCancelled => "cooperatively_cancelled"
  | .terminated => "terminated"
  | .continuedAsNew => "continued_as_new"

def opFields : Op → List String
  | .openSelection => [field "op" (jsonString "open_selection")]
  | .receiveSignal => [field "op" (jsonString "receive_signal")]
  | .claimOrdinary => [field "op" (jsonString "claim_ordinary")]
  | .claimSignal => [field "op" (jsonString "claim_signal")]
  | .claimUpdate => [field "op" (jsonString "claim_update")]
  | .resolveSelection w => [field "op" (jsonString "resolve_selection"), field "winner" (jsonString (winnerName w))]
  | .resolveWait => [field "op" (jsonString "resolve_wait")]
  | .completeSignalClaim => [field "op" (jsonString "complete_signal_claim")]
  | .completeUpdateClaim => [field "op" (jsonString "complete_update_claim")]
  | .closeRun r => [field "op" (jsonString "close_run"), field "reason" (jsonString (reasonName r))]
  | .settleAbandonedActivity => [field "op" (jsonString "settle_abandoned_activity")]

def outcomeFields : Outcome → List String
  | .appended seq => [field "expect" (jsonString "appended"), field "seq" (toString seq)]
  | .claimed cut => [field "expect" (jsonString "claimed"), field "cut" (toString cut)]
  | .fencedSelectionBehindCut seq =>
    [field "expect" (jsonString "fenced_selection_behind_cut"), field "resolved_seq" (toString seq)]
  | .fencedUpdateBehindWake seq =>
    [field "expect" (jsonString "fenced_update_behind_wake"), field "resolved_seq" (toString seq)]
  | .refused => [field "expect" (jsonString "refused")]

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun (op, outcome) =>
    "      {" ++ ", ".intercalate (opFields op ++ outcomeFields outcome) ++ "}") ++
  "\n    ]}"

def historyVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-history/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors history)") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end HistoryVectors

namespace LeaseExtendedVectors
open DurableWorkflow.LeaseExtended

def taskKindName : TaskKind → String
  | .workflow => "workflow"
  | .activity => "activity"
  | .localActivity => "local_activity"
  | .query => "query"
  | .updateValidation => "update_validation"

def opFields : Op → List String
  | .registerWorker w maxS =>
    [field "op" (jsonString "register_worker"), field "worker" (toString w), field "max_sessions" (toString maxS)]
  | .deregisterWorker w =>
    [field "op" (jsonString "deregister_worker"), field "worker" (toString w)]
  | .offerTask w k prov =>
    [field "op" (jsonString "offer_task"), field "worker" (toString w), field "task" (toString k),
     field "provisional" (if prov then "true" else "false")]
  | .admitOffer c =>
    [field "op" (jsonString "admit_offer"), field "owner" (toString c.owner),
     field "token" (toString c.token), field "attempt" (toString c.attempt)]
  | .releaseOffer c =>
    [field "op" (jsonString "release_offer"), field "owner" (toString c.owner),
     field "token" (toString c.token), field "attempt" (toString c.attempt)]
  | .completeTask c =>
    [field "op" (jsonString "complete_task"), field "owner" (toString c.owner),
     field "token" (toString c.token), field "attempt" (toString c.attempt)]
  | .requestCancel t => [field "op" (jsonString "request_cancel"), field "cleanup_timeout" (toString t)]
  | .deliverCancel => [field "op" (jsonString "deliver_cancel")]
  | .closeCooperatively => [field "op" (jsonString "close_cooperatively")]
  | .closeDirect => [field "op" (jsonString "close_direct")]
  | .createSession w sid lease ttl =>
    [field "op" (jsonString "create_session"), field "worker" (toString w), field "session" (toString sid),
     field "lease_seconds" (toString lease), field "ttl_seconds" (toString ttl)]
  | .heartbeatSession w sid lease =>
    [field "op" (jsonString "heartbeat_session"), field "worker" (toString w), field "session" (toString sid),
     field "lease_seconds" (toString lease)]
  | .closeSession w sid =>
    [field "op" (jsonString "close_session"), field "worker" (toString w), field "session" (toString sid)]
  | .advance n => [field "op" (jsonString "advance"), field "seconds" (toString n)]
  | .sweep => [field "op" (jsonString "sweep")]

def outcomeFields : Outcome → List String
  | .registered tok => [field "expect" (jsonString "registered"), field "token" (toString tok)]
  | .delivered att prov =>
    [field "expect" (jsonString "delivered"), field "attempt" (toString att),
     field "expect_provisional" (if prov then "true" else "false")]
  | .accepted => [field "expect" (jsonString "accepted")]
  | .sessionCreated => [field "expect" (jsonString "session_created")]
  | .sessionReused => [field "expect" (jsonString "session_reused")]
  | .sessionReacquired => [field "expect" (jsonString "session_reacquired")]
  | .sessionClosed => [field "expect" (jsonString "session_closed")]
  | .sessionAlreadyClosed => [field "expect" (jsonString "session_already_closed")]
  | .refused r => [field "expect" (jsonString "refused"), field "model_reason" (jsonString r)]

def scenarioEntry (sc : Scenario) : String :=
  "    {" ++ field "id" (jsonString sc.id) ++ ", " ++ field "kind" (jsonString (taskKindName sc.kind)) ++
  ", " ++ field "abandon" (if sc.abandon then "true" else "false") ++ ", \"steps\": [\n" ++
  ",\n".intercalate (sc.outcomes.map fun (op, outcome) =>
    "      {" ++ ", ".intercalate (opFields op ++ outcomeFields outcome) ++ "}") ++
  "\n    ]}"

def leaseExtendedVectors : String :=
  "{\n" ++
  "  " ++ field "fixture_schema" (jsonString "durable-workflow.formal-lease-extended/v1") ++ ",\n" ++
  "  " ++ field "generator" (jsonString "formal/Vectors.lean (lake exe vectors lease-extended)") ++ ",\n" ++
  "  \"scenarios\": [\n" ++ ",\n".intercalate (scenarios.map scenarioEntry) ++ "\n  ]\n" ++
  "}\n"

end LeaseExtendedVectors

/-- The generator refuses to print a vector the model disagrees with. -/
def selfCheck : Except String Unit := do
  for (id, v) in valid do
    let wire := encode v
    let encoded := base64 wire
    if decodeBase64 encoded != some wire then throw s!"{id}: strict base64 round trip differs"
    match decode wire with
    | some decoded => if encode decoded != wire then throw s!"{id}: model round trip differs"
    | none => throw s!"{id}: model refuses its own frame"
    match transcode doubleSyntax (textSize (toJson doubleSyntax v)) (toJson doubleSyntax v) payloadLimit with
    | .ok frame => if frame != wire then throw s!"{id}: Avro JSON transcodes to another frame"
    | .error e => throw s!"{id}: model refuses its own Avro JSON: {e.code}"
  for (id, _, text) in base64Invalid do
    if (decodeBase64 text).isSome then throw s!"{id}: strict base64 decoder accepts a refusal vector"
  for (id, json, v) in ingress do
    match transcode doubleSyntax (textSize json) json payloadLimit with
    | .ok frame => if frame != encode v then throw s!"{id}: ingress vector reads as another value"
    | .error e => throw s!"{id}: model refuses an ingress vector: {e.code}"
  for (id, json, limit, expected) in jsonRefusals do
    match transcode doubleSyntax (textSize json) json limit with
    | .ok _ => throw s!"{id}: model accepts a refusal vector"
    | .error e => if e != expected then throw s!"{id}: model refuses with {e.code}, not {expected.code}"
  for (id, _, frame) in invalid do
    if (decode frame).isSome then throw s!"{id}: model accepts a refusal vector"
  for (id, frame) in noncanonical do
    match decode frame with
    | some v => if encode v == frame then throw s!"{id}: frame is already canonical"
    | none => throw s!"{id}: model refuses a noncanonical vector"

def main (args : List String) : IO UInt32 := do
  match selfCheck with
  | .error message => IO.eprintln message; return 1
  | .ok () =>
    match args with
    | ["codec"] => IO.print codecVectors; return 0
    | ["lease"] => IO.print LeaseVectors.leaseVectors; return 0
    | ["receipts"] => IO.print ReceiptVectors.receiptVectors; return 0
    | ["versioning"] => IO.print VersioningVectors.versioningVectors; return 0
    | ["compensation"] => IO.print CompensationVectors.compensationVectors; return 0
    | ["history"] => IO.print HistoryVectors.historyVectors; return 0
    | ["lease-extended"] => IO.print LeaseExtendedVectors.leaseExtendedVectors; return 0
    | _ => IO.eprintln "usage: vectors codec|lease|lease-extended|history|receipts|versioning|compensation"; return 2
