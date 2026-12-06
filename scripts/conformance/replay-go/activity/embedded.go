package main

import (
	"errors"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

func registerEmbeddedActivity(registry *worker.Registry) error {
	ref := dw.Workflow[avro.Value, avro.Value]("cross-release-replay")
	first := dw.Activity[avro.Value, avro.Value](`App\ReleaseReplay\ReplayActivity`)
	second := dw.Activity[avro.Value, avro.Value](`App\ReleaseReplay\ReplaySecondActivity`)
	if err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, input avro.Value) (avro.Value, error) {
		if family, ok := input.AsString(); !ok || family != "single-activity" {
			return avro.Null(), errors.New("expected the embedded single-activity fixture")
		}
		left, err := workflow.CallActivity(ctx, first, avro.String("ada"))
		if err != nil {
			return avro.Null(), err
		}
		if value, ok := left.AsString(); !ok || value != "recorded:ada" {
			return avro.Null(), errors.New("expected the recorded embedded activity result")
		}
		right, err := workflow.CallActivity(ctx, second, avro.String("grace"))
		if err != nil {
			return avro.Null(), err
		}
		resume, err := workflow.AwaitSignal(ctx, activityResume)
		if err != nil {
			return avro.Null(), err
		}
		return avro.Map(map[string]avro.Value{
			"family": avro.String("single-activity"), "decision": avro.Array(left, right, avro.String("greeting")),
			"resume": resume,
		}), nil
	}); err != nil {
		return err
	}
	return worker.RegisterSignal(registry, ref, activityResume, func(workflow.Context, avro.Value) error {
		return nil
	})
}
