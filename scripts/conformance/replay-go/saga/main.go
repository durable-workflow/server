package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"os"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/client"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"

	"go.durable-workflow.com/conformance/replay-go/internal/fixture"
)

const expectedResult = "reservation released"
const failureType = "fixture.charge-declined"

var parent = dw.Workflow[dw.Unit, string]("fixture.saga-restart")
var child = dw.Workflow[dw.Unit, dw.Unit]("fixture.saga-restart.charge")
var release = dw.Activity[dw.Unit, string]("fixture.saga-restart.release")
var resume = dw.Signal[dw.Unit]("resume")
var declined = &dw.ApplicationError{Type: failureType, Message: "fixture charge declined", NonRetryable: true}

func replaySaga(ctx workflow.Context, unit dw.Unit) (string, error) {
	_, err := workflow.CallChildWorkflow(ctx, child, unit)
	var failed *dw.ChildWorkflowError
	if !errors.As(err, &failed) || failed.ClosedReason != "failed" || failed.Cause == nil || failed.Cause.Type != failureType {
		return "", fmt.Errorf("expected the fixture child failure: %v", err)
	}
	compensation, err := workflow.CallActivity(ctx, release, unit)
	if err != nil {
		return "", err
	}
	if _, err := workflow.AwaitSignal(ctx, resume); err != nil {
		return "", err
	}
	return compensation, nil
}

func registry() (*worker.Registry, error) {
	registry := &worker.Registry{}
	if err := worker.RegisterWorkflow(registry, parent, replaySaga); err != nil {
		return nil, err
	}
	if err := worker.RegisterWorkflow(registry, child, func(workflow.Context, dw.Unit) (dw.Unit, error) {
		return dw.Unit{}, declined
	}); err != nil {
		return nil, err
	}
	if err := worker.RegisterActivity(registry, release, func(context.Context, dw.Unit) (string, error) {
		return expectedResult, nil
	}); err != nil {
		return nil, err
	}
	if err := worker.RegisterSignal(registry, parent, resume, func(workflow.Context, dw.Unit) error { return nil }); err != nil {
		return nil, err
	}
	return registry, nil
}

func reportDeclinedChild(ctx context.Context, registration *worker.Registration) error {
	return fixture.AdvanceTask(ctx, func(ctx context.Context) (bool, error) {
		worked, err := registration.RunOneWorkflow(ctx)
		if !worked {
			return false, err
		}
		joined, _ := err.(interface{ Unwrap() []error })
		if errors.Is(err, declined) && (joined == nil || len(joined.Unwrap()) == 1) {
			return true, nil
		}
		return true, fmt.Errorf("expected the child task's reported fixture failure: %v", err)
	})
}

func write(ctx context.Context, service *client.Client, registration *worker.Registration, queue string) error {
	handle, err := client.Start(ctx, service, parent, client.StartOptions{WorkflowID: queue, TaskQueue: queue}, dw.Unit{})
	if err != nil {
		return err
	}
	if err := fixture.AdvanceTask(ctx, registration.RunOneWorkflow); err != nil {
		return err
	}
	if err := reportDeclinedChild(ctx, registration); err != nil {
		return err
	}
	for _, step := range []func(context.Context) (bool, error){
		registration.RunOneWorkflow, registration.RunOneActivity, registration.RunOneWorkflow,
	} {
		if err := fixture.AdvanceTask(ctx, step); err != nil {
			return err
		}
	}
	fmt.Println(handle.RunID)
	return nil
}

func read(ctx context.Context, service *client.Client, registration *worker.Registration, queue, runID string) error {
	handle, err := client.SelectRun[string](service, queue, runID)
	if err != nil {
		return err
	}
	if err := client.Signal(ctx, handle, resume, dw.Unit{}); err != nil {
		return err
	}
	if err := fixture.AdvanceTask(ctx, registration.RunOneWorkflow); err != nil {
		return err
	}
	result, err := handle.Result(ctx)
	if err != nil {
		return err
	}
	if result != expectedResult {
		return fmt.Errorf("resumed saga returned %q, expected %q", result, expectedResult)
	}
	fmt.Println(result)
	return nil
}

func live(ctx context.Context, registry *worker.Registry, mode, queue, runID string) (err error) {
	endpoint, token := os.Getenv("DW_ENDPOINT"), os.Getenv("DW_AUTH_TOKEN")
	service, err := client.New(client.Config{Endpoint: endpoint, Token: token})
	if err != nil {
		return err
	}
	registration, err := worker.Register(ctx, registry, worker.RegistrationConfig{
		Endpoint: endpoint, Token: token, TaskQueue: queue, WorkerID: queue + "-" + mode,
	})
	if err != nil {
		return err
	}
	defer func() {
		cleanup, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		err = errors.Join(err, registration.Deregister(cleanup))
	}()
	if mode == "write" {
		return write(ctx, service, registration, queue)
	}
	return read(ctx, service, registration, queue, runID)
}

func run(ctx context.Context, args []string) error {
	r, err := registry()
	if err != nil {
		return err
	}
	switch {
	case len(args) == 2 && args[0] == "offline":
		export, err := os.ReadFile(args[1])
		if err != nil {
			return err
		}
		return worker.ReplayExport(ctx, r, export)
	case len(args) == 2 && args[0] == "write":
		return live(ctx, r, args[0], args[1], "")
	case len(args) == 3 && args[0] == "resume":
		return live(ctx, r, args[0], args[1], args[2])
	default:
		return errors.New("usage: saga write QUEUE | resume QUEUE RUN_ID | offline EXPORT")
	}
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	if err := run(ctx, os.Args[1:]); err != nil {
		log.Fatal(err)
	}
}
