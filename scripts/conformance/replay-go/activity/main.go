package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/avro"
	"go.durable-workflow.com/sdk/client"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"

	"go.durable-workflow.com/conformance/replay-go/internal/fixture"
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

// These identities come from the exact retained exports pinned by the runner.
// The Go predicates implement the same waits at their first condition call.
var conditionBindings = map[string]worker.ReplayConditionBinding{
	"php": {
		WorkflowType: "single-activity",
		Key:          "cross-release-resume", GoRevision: "fixture-v1", GoOccurrence: 0,
		RecordedOccurrence:  "php:condition-wait:0",
		RecordedFingerprint: "dwphp2:sha256:98f078f0cc30097874caeac4fecea70eccc6f9ff8046cc7d01a034297d5973a2",
	},
	"python": {
		WorkflowType: "release-replay.single-activity",
		Key:          "resume", GoRevision: "fixture-v1", GoOccurrence: 0,
		RecordedOccurrence:  "python:condition-wait:0",
		RecordedFingerprint: "dwpy2:sha256:35f61786c118ad2ad52ef794b0da20287621ccfb066413002264f364311c27ea",
	},
}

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
	case "embedded-php":
		return registry, registerEmbeddedActivity(registry)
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
		if err := fixture.AdvanceTask(ctx, runTask); err != nil {
			return err
		}
	}
	if err := client.Signal(ctx, run, activityResume, avro.String("signal-result")); err != nil {
		return err
	}
	for _, runTask := range []func(context.Context) (bool, error){reg.RunOneWorkflow, reg.RunOneActivity, reg.RunOneWorkflow} {
		if err := fixture.AdvanceTask(ctx, runTask); err != nil {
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
	outcome := map[string]string{"status": "pass"}
	var options worker.ReplayOptions
	if binding, ok := conditionBindings[language]; ok {
		unbound := worker.ReplayExport(ctx, registry, bundle)
		var mismatch *worker.ShapeMismatch
		if !errors.As(unbound, &mismatch) || mismatch.Reason != "condition_wait_occurrence_history_mismatch" {
			return fmt.Errorf("%s: unbound condition identity control returned %v", language, unbound)
		}
		outcome["unbound_condition_control"] = mismatch.Reason
		options.ConditionBindings = []worker.ReplayConditionBinding{binding}
	}
	if err := worker.ReplayExport(ctx, registry, bundle, options); err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(outcome)
}

func startActivityControl(ctx context.Context) error {
	registry, err := activityRegistry("rust")
	if err != nil {
		return err
	}
	return nativeActivityControl(ctx, registry)
}

func run(ctx context.Context, args []string) error {
	switch {
	case len(args) == 3 && args[0] == "saga-replay":
		bundle, err := os.ReadFile(args[2])
		if err != nil {
			return err
		}
		return sagaReader(ctx, args[1], bundle)
	case len(args) == 3 && args[0] == "timeout-replay":
		bundle, err := os.ReadFile(args[2])
		if err != nil {
			return err
		}
		return timeoutReader(ctx, args[1], bundle)
	case len(args) == 3 && args[0] == "update-replay":
		bundle, err := os.ReadFile(args[2])
		if err != nil {
			return err
		}
		return updateReader(ctx, args[1], bundle)
	case len(args) == 3 && args[0] == "signal-replay":
		bundle, err := os.ReadFile(args[2])
		if err != nil {
			return err
		}
		return signalReader(ctx, args[1], bundle)
	case len(args) == 3 && args[0] == "activity-replay":
		return replayActivity(ctx, args[1], args[2])
	case len(args) == 1 && args[0] == "activity-control":
		return startActivityControl(ctx)
	default:
		return errors.New("usage: fixture {activity|saga|signal|timeout|update}-replay LANGUAGE EXPORT | activity-control")
	}
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 35*time.Second)
	defer cancel()
	if err := run(ctx, os.Args[1:]); err != nil {
		log.Fatal(err)
	}
}
