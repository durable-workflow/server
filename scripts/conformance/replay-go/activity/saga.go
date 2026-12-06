package main

import (
	"context"
	"errors"
	"fmt"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

func sagaReader(ctx context.Context, language string, bundle []byte) error {
	registry := new(worker.Registry)
	ref := dw.Workflow[dw.Unit, activityOutcome]("saga-compensation")
	child := dw.Workflow[dw.Unit, dw.Unit]("release-replay.failing-child")
	if err := worker.RegisterWorkflow(registry, ref, func(ctx workflow.Context, _ dw.Unit) (activityOutcome, error) {
		_, err := workflow.CallChildWorkflow(ctx, child, dw.Unit{})
		var childFailure *dw.ChildWorkflowError
		if !errors.As(err, &childFailure) {
			return activityOutcome{}, fmt.Errorf("expected recorded child failure, got %v", err)
		}
		value, err := workflow.CallActivity(ctx, activityEcho, avro.String("compensated"))
		if err != nil {
			return activityOutcome{}, err
		}
		if language == "php" {
			err = awaitActivityCondition(ctx, "cross-release-resume")
		} else {
			_, err = workflow.AwaitSignal(ctx, activityResume)
		}
		if err != nil {
			return activityOutcome{}, err
		}
		after, err := workflow.CallActivity(ctx, activityAfter, value)
		return activityOutcome{Outcome: after}, err
	}); err != nil {
		return err
	}
	if err := worker.RegisterSignal(registry, ref, activityResume, func(ctx workflow.Context, _ avro.Value) error {
		if language == "php" {
			return readiedBySignal(ctx)
		}
		return nil
	}); err != nil {
		return err
	}
	var options worker.ReplayOptions
	if language == "php" {
		options.ConditionBindings = []worker.ReplayConditionBinding{{WorkflowType: "saga-compensation", Key: "cross-release-resume", GoRevision: "fixture-v1", GoOccurrence: 0, RecordedOccurrence: "php:condition-wait:0", RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2"}}
	}
	if err := worker.ReplayExport(ctx, registry, bundle, options); err != nil {
		return err
	}
	fmt.Println("{\"status\":\"pass\"}")
	return nil
}
