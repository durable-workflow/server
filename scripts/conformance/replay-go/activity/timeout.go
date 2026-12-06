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

func timeoutReader(ctx context.Context, language string, bundle []byte) error {
	kind, key, resumeKey := "condition-timeout", "timeout", "cross-release-resume"
	if language == "python" {
		kind, key, resumeKey = "release-replay.condition-timeout", "approval", "resume"
	}
	ref := dw.Workflow[dw.Unit, activityOutcome](kind)
	registry := new(worker.Registry)
	err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, _ dw.Unit) (activityOutcome, error) {
		state := new(signalReaderState)
		ctx = workflow.WithValue(ctx, signalReaderKey{}, state)
		satisfied, err := workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: key, Revision: "fixture-v1", Timeout: time.Second}, func() bool { return false })
		if err != nil {
			return activityOutcome{}, err
		}
		outcome := avro.Bool(satisfied)
		if language == "rust" {
			outcome = avro.String("timed_out")
			if satisfied {
				outcome = avro.String("satisfied")
			}
			_, err = workflow.AwaitSignal(ctx, activityResume)
		} else {
			_, err = workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: resumeKey, Revision: "fixture-v1"}, func() bool { return state.resumed })
		}
		if err != nil {
			return activityOutcome{}, err
		}
		if language == "python" {
			outcome = avro.String("timed-out")
			if satisfied {
				outcome = avro.String("satisfied")
			}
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
	if language == "python" {
		err = worker.RegisterSignal(registry, ref, activityResumeUnit, func(ctx workflow.Context, _ dw.Unit) error {
			ctx.Value(signalReaderKey{}).(*signalReaderState).resumed = true
			return nil
		})
	} else {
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
			{WorkflowType: kind, Key: key, GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "php:condition-wait:0", RecordedFingerprint: "dwphp2:sha256:02a95ef3eef2f4aec3dbd83735628c87719b16370c73743a0bd4fc7b91abc15c"},
			{WorkflowType: kind, Key: resumeKey, GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "php:condition-wait:1", RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2"},
		},
		"python": {
			{WorkflowType: kind, Key: key, GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "python:condition-wait:0", RecordedFingerprint: "dwpy2:sha256:bdaf2d80e50a51faa8e53ffce9cb4d14b7f3dcc68061faa5b50d5ea011e90230"},
			{WorkflowType: kind, Key: resumeKey, GoRevision: "fixture-v1", GoOccurrence: 1, RecordedOccurrence: "python:condition-wait:1", RecordedFingerprint: "dwpy2:sha256:9bc84a6b1927805016b01e9d5b6209ce5d69b3958c5160c8620f38257114ec66"},
		},
		"rust": {
			{WorkflowType: kind, Key: key, GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "rust:condition-wait:0", RecordedFingerprint: "fixed-false-v1"},
		},
	}
	if err := worker.ReplayExport(ctx, registry, bundle, worker.ReplayOptions{ConditionBindings: bindings[language]}); err != nil {
		return err
	}
	fmt.Println("{\"status\":\"pass\"}")
	return nil
}
