import DurableWorkflow

/-!
The proofs rest on Lean's kernel and at most its three standard axioms
(`propext`, `Classical.choice`, `Quot.sound`): no
`sorry`, no native evaluation (`bv_decide`, `native_decide`) and no axiom of
the model's own. The build fails if any listed theorem depends on more.
-/

open DurableWorkflow.Codec
open DurableWorkflow.Lease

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
/-- info: 'DurableWorkflow.Lease.only_holder_acts' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms only_holder_acts

/-- info: 'DurableWorkflow.Lease.settles_need_admission' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms settles_need_admission

/-- info: 'DurableWorkflow.Lease.refusal_changes_nothing' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms refusal_changes_nothing

/-- info: 'DurableWorkflow.Lease.stale_attempt_refused' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms stale_attempt_refused

/-- info: 'DurableWorkflow.Lease.expired_lease_refused' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms expired_lease_refused

/-- info: 'DurableWorkflow.Lease.rotated_token_refused' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms rotated_token_refused

/--
info: 'DurableWorkflow.Lease.rotated_token_refused_unless_activity' depends on axioms: [propext, Classical.choice, Quot.sound]
-/
#guard_msgs in
#print axioms rotated_token_refused_unless_activity

/-- info: 'DurableWorkflow.Lease.registration_rotates' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms registration_rotates

/--
info: 'DurableWorkflow.Lease.claimed_attempt_survives_registration' depends on axioms: [propext, Classical.choice, Quot.sound]
-/
#guard_msgs in
#print axioms claimed_attempt_survives_registration

/-- info: 'DurableWorkflow.Lease.tokensIssued_step' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms tokensIssued_step

/-- info: 'DurableWorkflow.Lease.at_most_once' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms at_most_once

/-- info: 'DurableWorkflow.Lease.inv_initial' depends on axioms: [propext] -/
#guard_msgs in
#print axioms inv_initial

/-- info: 'DurableWorkflow.Lease.strict_worker_never_gets_binary' depends on axioms: [propext] -/
#guard_msgs in
#print axioms strict_worker_never_gets_binary


/-- info: 'DurableWorkflow.Receipts.inv_initial' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.inv_initial

/-- info: 'DurableWorkflow.Receipts.inv_step' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.inv_step

/-- info: 'DurableWorkflow.Receipts.retry_returns_receipt' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.retry_returns_receipt

/-- info: 'DurableWorkflow.Receipts.different_intent_conflicts' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.different_intent_conflicts

/-- info: 'DurableWorkflow.Receipts.receipts_kept' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.receipts_kept

/-- info: 'DurableWorkflow.Receipts.at_most_one_admission' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Receipts.at_most_one_admission

/-- info: 'DurableWorkflow.Versioning.activation_needs_ready' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Versioning.activation_needs_ready

/-- info: 'DurableWorkflow.Versioning.new_path_needs_everyone' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Versioning.new_path_needs_everyone

/-- info: 'DurableWorkflow.Versioning.delivered_replayable' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Versioning.delivered_replayable

/-- info: 'DurableWorkflow.Versioning.inv_step' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Versioning.inv_step

/-- info: 'DurableWorkflow.Versioning.markers_unique' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Versioning.markers_unique

/-- info: 'DurableWorkflow.Compensation.unwind_prefix' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.unwind_prefix

/-- info: 'DurableWorkflow.Compensation.unwind_all' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.unwind_all

/-- info: 'DurableWorkflow.Compensation.unwind_failed' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.unwind_failed

/-- info: 'DurableWorkflow.Compensation.unwind_stops' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.unwind_stops

/-- info: 'DurableWorkflow.Compensation.compensate_once' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.compensate_once

/-- info: 'DurableWorkflow.Compensation.add_after_compensate' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.add_after_compensate

/-- info: 'DurableWorkflow.Compensation.compensate_reverse' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.Compensation.compensate_reverse

/-- info: 'DurableWorkflow.Lease.closed_run_refuses' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms closed_run_refuses

/--
info: 'DurableWorkflow.Lease.cancelled_run_refuses_unless_abandoned' depends on axioms: [propext, Quot.sound]
-/
#guard_msgs in
#print axioms cancelled_run_refuses_unless_abandoned

/-- info: 'DurableWorkflow.Lease.closed_run_delivers_nothing' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms closed_run_delivers_nothing

/-- info: 'DurableWorkflow.Lease.run_stays_closed' depends on axioms: [propext] -/
#guard_msgs in
#print axioms run_stays_closed

/-- info: 'DurableWorkflow.Lease.closed_run_never_settles' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms closed_run_never_settles

/--
info: 'DurableWorkflow.Lease.cancelled_run_never_settles_unabandoned' depends on axioms: [propext, Quot.sound]
-/
#guard_msgs in
#print axioms cancelled_run_never_settles_unabandoned

/--
info: 'DurableWorkflow.Lease.spent_attempt_never_redelivered' depends on axioms: [propext, Quot.sound]
-/
#guard_msgs in
#print axioms spent_attempt_never_redelivered

/-- info: 'DurableWorkflow.Lease.provisional_delivery_requires_open_unstarted' depends on axioms: [propext] -/
#guard_msgs in
#print axioms provisional_delivery_requires_open_unstarted

/-- info: 'DurableWorkflow.Lease.provisional_actions_require_open_run' depends on axioms: [propext] -/
#guard_msgs in
#print axioms provisional_actions_require_open_run

/-- info: 'DurableWorkflow.History.inv_initial' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.History.inv_initial

/-- info: 'DurableWorkflow.History.inv_step' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.History.inv_step

/-- info: 'DurableWorkflow.History.history_strictly_monotone' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.History.history_strictly_monotone

/-- info: 'DurableWorkflow.History.at_most_one_terminal_event' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.History.at_most_one_terminal_event

/-- info: 'DurableWorkflow.History.non_abandoned_closed_terminal_last' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.History.non_abandoned_closed_terminal_last

/-- info: 'DurableWorkflow.History.selection_single_winner' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.History.selection_single_winner

/-- info: 'DurableWorkflow.History.signal_behind_selection_fenced' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.History.signal_behind_selection_fenced

/-- info: 'DurableWorkflow.History.update_behind_wake_fenced' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.History.update_behind_wake_fenced

/-- info: 'DurableWorkflow.LeaseExtended.abandon_requires_delivered_cancel' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.abandon_requires_delivered_cancel

/-- info: 'DurableWorkflow.LeaseExtended.closed_stage_stays_closed' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.closed_stage_stays_closed

/-- info: 'DurableWorkflow.LeaseExtended.closed_session_never_reopens' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.closed_session_never_reopens

/--
info: 'DurableWorkflow.LeaseExtended.session_heartbeat_requires_owner' depends on axioms: [propext,
 Classical.choice,
 Quot.sound]
-/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.session_heartbeat_requires_owner

/--
info: 'DurableWorkflow.LeaseExtended.extended_task_completion_fenced' depends on axioms: [propext,
 Classical.choice,
 Quot.sound]
-/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.extended_task_completion_fenced

/-- info: 'DurableWorkflow.LeaseExtended.leftover_attempt_kept' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.leftover_attempt_kept

/-- info: 'DurableWorkflow.LeaseExtended.sweep_never_settles' depends on axioms: [propext] -/
#guard_msgs in
#print axioms DurableWorkflow.LeaseExtended.sweep_never_settles
