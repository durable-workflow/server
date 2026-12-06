package main

import (
	"errors"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

var embeddedChoose = dw.Signal[avro.Value]("choose")
var embeddedFirst = dw.Activity[avro.Value, avro.Value](`App\ReleaseReplay\ReplayActivity`)
var embeddedSecond = dw.Activity[avro.Value, avro.Value](`App\ReleaseReplay\ReplaySecondActivity`)

func embeddedDecision(ctx workflow.Context, family string) (avro.Value, error) {
	switch family {
	case "single-activity":
		left, err := workflow.CallActivity(ctx, embeddedFirst, avro.String("ada"))
		if err != nil {
			return avro.Null(), err
		}
		if value, ok := left.AsString(); !ok || value != "recorded:ada" {
			return avro.Null(), errors.New("expected the recorded embedded activity result")
		}
		right, err := workflow.CallActivity(ctx, embeddedSecond, avro.String("grace"))
		return avro.Array(left, right, avro.String("greeting")), err
	case "signal-wait":
		chosen, err := workflow.AwaitSignal(ctx, embeddedChoose)
		if err != nil {
			return avro.Null(), err
		}
		return workflow.CallActivity(ctx, embeddedFirst, chosen)
	default:
		return avro.Null(), errors.New("unexpected embedded fixture family")
	}
}

func registerEmbeddedActivity(registry *worker.Registry) error {
	ref := dw.Workflow[avro.Value, avro.Value]("cross-release-replay")
	if err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, input avro.Value) (avro.Value, error) {
		family, ok := input.AsString()
		if !ok {
			return avro.Null(), errors.New("embedded fixture family must be a string")
		}
		decision, err := embeddedDecision(ctx, family)
		if err != nil {
			return avro.Null(), err
		}
		resume, err := workflow.AwaitSignal(ctx, activityResume)
		if err != nil {
			return avro.Null(), err
		}
		return avro.Map(map[string]avro.Value{
			"family": avro.String(family), "decision": decision,
			"resume": resume,
		}), nil
	}); err != nil {
		return err
	}
	if err := worker.RegisterSignal(registry, ref, embeddedChoose, func(workflow.Context, avro.Value) error {
		return nil
	}); err != nil {
		return err
	}
	return worker.RegisterSignal(registry, ref, activityResume, func(workflow.Context, avro.Value) error {
		return nil
	})
}
