package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/client"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

type activitySignalState struct{}
type activityOutcome struct {
	Outcome avro.Value `json:"outcome"`
	After   avro.Value `json:"after,omitzero"`
}

var activityWorkflow = dw.Workflow[dw.Unit, activityOutcome]("single-activity")
var pythonActivityWorkflow = dw.Workflow[avro.Value, activityOutcome]("release-replay.single-activity")
var activityEcho = dw.Activity[avro.Value, avro.Value]("release-replay.echo")
var activityGreeting = dw.Activity[avro.Value, avro.Value]("golden.greet")
var activityAfter = dw.Activity[avro.Value, avro.Value]("release-replay.after-checkpoint")
var activityResume = dw.Signal[avro.Value]("resume")
var activityResumeUnit = dw.Signal[dw.Unit]("resume")

func awaitActivityCondition(ctx workflow.Context, key string) error {
	ready := new(bool)
	ctx = workflow.WithValue(ctx, activitySignalState{}, ready)
	_, err := workflow.AwaitCondition(ctx, workflow.ConditionOptions{Key: key, Revision: "fixture-v1"}, func() bool {
		return *ready
	})
	return err
}

func readiedBySignal(ctx workflow.Context) error {
	ready, ok := ctx.Value(activitySignalState{}).(*bool)
	if !ok {
		return errors.New("condition fixture state missing")
	}
	*ready = true
	return nil
}

func activityRegistry(language string) (*worker.Registry, error) {
	registry := &worker.Registry{}
	switch language {
	case "php", "rust":
		err := worker.RegisterWorkflow(registry, activityWorkflow, func(ctx workflow.Context, _ dw.Unit) (activityOutcome, error) {
			value, err := workflow.CallActivity(ctx, activityEcho, avro.String("activity-result"))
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
			final, err := workflow.CallActivity(ctx, activityAfter, value)
			return activityOutcome{Outcome: final}, err
		})
		if err != nil {
			return nil, err
		}
		if err := worker.RegisterSignal(registry, activityWorkflow, activityResume, func(ctx workflow.Context, _ avro.Value) error {
			if language == "php" {
				return readiedBySignal(ctx)
			}
			return nil
		}); err != nil {
			return nil, err
		}
	case "python":
		err := worker.RegisterWorkflow(registry, pythonActivityWorkflow, func(ctx workflow.Context, input avro.Value) (activityOutcome, error) {
			value, err := workflow.CallActivity(ctx, activityGreeting, input)
			if err != nil {
				return activityOutcome{}, err
			}
			if err := awaitActivityCondition(ctx, "resume"); err != nil {
				return activityOutcome{}, err
			}
			final, err := workflow.CallActivity(ctx, activityAfter, value)
			return activityOutcome{Outcome: value, After: final}, err
		})
		if err != nil {
			return nil, err
		}
		if err := worker.RegisterSignal(registry, pythonActivityWorkflow, activityResumeUnit, func(ctx workflow.Context, _ dw.Unit) error {
			return readiedBySignal(ctx)
		}); err != nil {
			return nil, err
		}
	default:
		return nil, fmt.Errorf("unrecognized fixture %q", language)
	}
	return registry, nil
}

func nativeActivityControl(ctx context.Context, registry *worker.Registry) (err error) {
	for _, ref := range []dw.ActivityRef[avro.Value, avro.Value]{activityEcho, activityAfter} {
		if err := worker.RegisterActivity(registry, ref, func(_ context.Context, input avro.Value) (avro.Value, error) {
			return input, nil
		}); err != nil {
			return err
		}
	}
	endpoint, token := os.Getenv("DW_ENDPOINT"), os.Getenv("DW_AUTH_TOKEN")
	sdk, err := client.New(client.Config{Endpoint: endpoint, Token: token})
	if err != nil {
		return err
	}
	queue := "go-retained-activity-control"
	reg, err := worker.Register(ctx, registry, worker.RegistrationConfig{
		Endpoint: endpoint, Token: token, TaskQueue: queue, WorkerID: queue,
	})
	if err != nil {
		return err
	}
	defer func() {
		cleanup, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		err = errors.Join(err, reg.Deregister(cleanup))
	}()
	run, err := client.Start(ctx, sdk, activityWorkflow, client.StartOptions{WorkflowID: queue, TaskQueue: queue}, dw.Unit{})
	if err != nil {
		return err
	}
	for _, runTask := range []func(context.Context) (bool, error){reg.RunOneWorkflow, reg.RunOneActivity, reg.RunOneWorkflow} {
		if err := advanceTask(ctx, runTask); err != nil {
			return err
		}
	}
	if err := client.Signal(ctx, run, activityResume, avro.String("signal-result")); err != nil {
		return err
	}
	for _, runTask := range []func(context.Context) (bool, error){reg.RunOneWorkflow, reg.RunOneActivity, reg.RunOneWorkflow} {
		if err := advanceTask(ctx, runTask); err != nil {
			return err
		}
	}
	result, err := run.Result(ctx)
	if err != nil {
		return err
	}
	if value, ok := result.Outcome.AsString(); value != "activity-result" || !ok {
		return errors.New("unexpected activity control result")
	}
	fmt.Println(run.RunID)
	return nil
}

func replayActivity(ctx context.Context, language, path string) error {
	registry, err := activityRegistry(language)
	if err != nil {
		return err
	}
	bundle, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	err = worker.ReplayExport(ctx, registry, bundle)
	var unsupported *worker.UnsupportedConditionClockError
	switch {
	case err == nil:
		return json.NewEncoder(os.Stdout).Encode(map[string]string{"status": "pass"})
	case errors.As(err, &unsupported):
		return json.NewEncoder(os.Stdout).Encode(struct {
			Status          string `json:"status"`
			Reason          string `json:"reason"`
			HistorySequence int    `json:"history_sequence"`
		}{"product-fail", "condition_wait_resolution_clock_unsupported", unsupported.Sequence})
	default:
		return err
	}
}

func startActivityControl(ctx context.Context) error {
	registry, err := activityRegistry("rust")
	if err != nil {
		return err
	}
	return nativeActivityControl(ctx, registry)
}
