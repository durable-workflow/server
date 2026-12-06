package main

import (
	"context"
	"fmt"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

type signalReaderKey struct{}

type signalReaderState struct {
	input    []avro.Value
	approved avro.Value
	resumed  bool
}

var inputSignal = dw.Signal[avro.Value]("input")
var approveSignal = dw.Signal[avro.Value]("approve")
var notifyActivity = dw.Activity[avro.Value, avro.Value]("golden.notify")

func registerReadSignals(registry *worker.Registry, language string) error {
	if language == "python" {
		ref := dw.Workflow[dw.Unit, avro.Value]("release-replay.signal-wait")
		err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, _ dw.Unit) (avro.Value, error) {
			state := new(signalReaderState)
			ctx = workflow.WithValue(ctx, signalReaderKey{}, state)
			approved, err := workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: "approval", Revision: "fixture-v1", Timeout: 300 * time.Second}, func() bool { return !state.approved.IsNull() })
			if err != nil {
				return avro.Null(), err
			}
			if !approved {
				return avro.String("timed-out"), nil
			}
			notified, err := workflow.CallActivity(ctx, notifyActivity, state.approved)
			if err != nil {
				return avro.Null(), err
			}
			_, err = workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: "resume", Revision: "fixture-v1"}, func() bool { return state.resumed })
			if err != nil {
				return avro.Null(), err
			}
			after, err := workflow.CallActivity(ctx, activityAfter, notified)
			return avro.Map(map[string]avro.Value{"outcome": notified, "after": after}), err
		})
		if err != nil {
			return err
		}
		if err = worker.RegisterSignal(registry, ref, approveSignal, func(ctx workflow.Context, input avro.Value) error {
			ctx.Value(signalReaderKey{}).(*signalReaderState).approved = input
			return nil
		}); err != nil {
			return err
		}
		return worker.RegisterSignal(registry, ref, activityResumeUnit, func(ctx workflow.Context, _ dw.Unit) error {
			ctx.Value(signalReaderKey{}).(*signalReaderState).resumed = true
			return nil
		})
	}
	ref := dw.Workflow[dw.Unit, activityOutcome]("signal-wait")
	err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, _ dw.Unit) (activityOutcome, error) {
		var input avro.Value
		if language == "php" {
			state := new(signalReaderState)
			ctx = workflow.WithValue(ctx, signalReaderKey{}, state)
			_, err := workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: "until-input", Revision: "fixture-v1"}, func() bool { return len(state.input) > 0 })
			if err != nil {
				return activityOutcome{}, err
			}
			input = avro.Array(state.input...)
			_, err = workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: "cross-release-resume", Revision: "fixture-v1"}, func() bool { return state.resumed })
			if err != nil {
				return activityOutcome{}, err
			}
		} else {
			value, err := workflow.AwaitSignal(ctx, inputSignal)
			if err != nil {
				return activityOutcome{}, err
			}
			input = avro.Array(value)
			if _, err = workflow.AwaitSignal(ctx, activityResume); err != nil {
				return activityOutcome{}, err
			}
		}
		result, err := workflow.CallActivity(ctx, activityAfter, input)
		return activityOutcome{Outcome: result}, err
	})
	if err != nil {
		return err
	}
	if err = worker.RegisterSignal(registry, ref, inputSignal, func(ctx workflow.Context, input avro.Value) error {
		if language == "php" {
			state := ctx.Value(signalReaderKey{}).(*signalReaderState)
			state.input = append(state.input, avro.Array(input))
		}
		return nil
	}); err != nil {
		return err
	}
	return worker.RegisterSignal(registry, ref, activityResume, func(ctx workflow.Context, _ avro.Value) error {
		if language == "php" {
			ctx.Value(signalReaderKey{}).(*signalReaderState).resumed = true
		}
		return nil
	})
}

func signalReader(ctx context.Context, language string, bundle []byte) error {
	registry := new(worker.Registry)
	if err := registerReadSignals(registry, language); err != nil {
		return err
	}
	bindings := map[string][]worker.ReplayConditionBinding{
		"php": {
			{WorkflowType: "signal-wait", Key: "until-input", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "php:condition-wait:0", RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2"},
			{WorkflowType: "signal-wait", Key: "cross-release-resume", GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "php:condition-wait:1", RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2"},
		},
		"python": {
			{WorkflowType: "release-replay.signal-wait", Key: "approval", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "python:condition-wait:0", RecordedFingerprint: "dwpy2:sha256:9f82c34d8d95c146cd49a0693d6446bcd3be6258bb0e602f8e24b6f8cfd1ef71"},
			{WorkflowType: "release-replay.signal-wait", Key: "resume", GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "python:condition-wait:1", RecordedFingerprint: "dwpy2:sha256:589eca31f8d05d181f95fa1fdc22ae65d8fa8c70c56bd15ef80491b5e109eb76"},
		},
	}
	if err := worker.ReplayExport(ctx, registry, bundle, worker.ReplayOptions{ConditionBindings: bindings[language]}); err != nil {
		return err
	}
	fmt.Println("{\"status\":\"pass\"}")
	return nil
}
