package main

import (
	"context"
	"fmt"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

var driveUpdate = dw.Signal[avro.Value]("drive")
var driveUpdateUnit = dw.Signal[dw.Unit]("drive")
var recordUpdate = dw.Update[avro.Value, avro.Value]("record")

func updateReader(ctx context.Context, language string, bundle []byte) error {
	kind, resumeKey := "update-wait", "cross-release-resume"
	if language == "python" {
		kind, resumeKey = "release-replay.update-wait", "resume"
	}
	ref := dw.Workflow[dw.Unit, activityOutcome](kind)
	registry := new(worker.Registry)
	err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, _ dw.Unit) (activityOutcome, error) {
		state := new(signalReaderState)
		ctx = workflow.WithValue(ctx, signalReaderKey{}, state)
		_, err := workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: "until-update", Revision: "fixture-v1"}, func() bool { return len(state.input) > 0 })
		if err != nil {
			return activityOutcome{}, err
		}
		outcome := avro.Array(state.input...)
		if language == "rust" {
			_, err = workflow.AwaitSignal(ctx, activityResume)
		} else {
			_, err = workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: resumeKey, Revision: "fixture-v1"}, func() bool { return state.resumed })
		}
		if err != nil {
			return activityOutcome{}, err
		}
		if language == "python" {
			outcome = state.approved
		}
		after, err := workflow.CallActivity(ctx, activityAfter, outcome)
		if language == "python" {
			return activityOutcome{Outcome: outcome, After: after}, err
		}
		return activityOutcome{Outcome: after}, err
	})
	if err != nil {
		return err
	}
	if err = worker.RegisterUpdate(registry, ref, recordUpdate, func(ctx workflow.Context, input avro.Value) (avro.Value, error) {
		state := ctx.Value(signalReaderKey{}).(*signalReaderState)
		state.input = append(state.input, avro.Array(input))
		state.approved = input
		if language == "python" {
			return avro.Map(map[string]avro.Value{"recorded": input}), nil
		}
		return avro.Array(input), nil
	}); err != nil {
		return err
	}
	if language == "python" {
		if err = worker.RegisterSignal(registry, ref, driveUpdateUnit, func(workflow.Context, dw.Unit) error { return nil }); err != nil {
			return err
		}
		err = worker.RegisterSignal(registry, ref, activityResumeUnit, func(ctx workflow.Context, _ dw.Unit) error {
			ctx.Value(signalReaderKey{}).(*signalReaderState).resumed = true
			return nil
		})
	} else {
		if err = worker.RegisterSignal(registry, ref, driveUpdate, func(workflow.Context, avro.Value) error { return nil }); err != nil {
			return err
		}
		err = worker.RegisterSignal(registry, ref, activityResume, func(ctx workflow.Context, _ avro.Value) error {
			ctx.Value(signalReaderKey{}).(*signalReaderState).resumed = true
			return nil
		})
	}
	if err != nil {
		return err
	}
	bindings := map[string][]worker.ReplayConditionBinding{
		"php": {
			{WorkflowType: kind, Key: "until-update", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "php:condition-wait:0", RecordedFingerprint: "dwphp2:sha256:8a5e88e44e03d64c59e08de2cd6bacdf6a1ff2b545768c985c086f5c36d31348"},
			{WorkflowType: kind, Key: resumeKey, GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "php:condition-wait:1", RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2"},
		},
		"python": {
			{WorkflowType: kind, Key: "until-update", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "python:condition-wait:0", RecordedFingerprint: "dwpy2:sha256:56974a0f4f6e6be2f1884511bdd4d0da8962856a1c7910e37cd80b149e303f48"},
			{WorkflowType: kind, Key: resumeKey, GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "python:condition-wait:1", RecordedFingerprint: "dwpy2:sha256:fd563171e73177dbaffb5596f3c3f917025b01fb9cc5b7803e64e5acb46281b1"},
		},
		"rust": {
			{WorkflowType: kind, Key: "until-update", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "rust:condition-wait:0", RecordedFingerprint: "update-observed-v1"},
		},
	}
	if err := worker.ReplayExport(ctx, registry, bundle, worker.ReplayOptions{ConditionBindings: bindings[language]}); err != nil {
		return err
	}
	fmt.Println("{\"status\":\"pass\"}")
	return nil
}
