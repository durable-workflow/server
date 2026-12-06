package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/client"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

const changeID = "fixture.version-marker"

var ref = dw.Workflow[dw.Unit, string](changeID)
var resume = dw.Signal[dw.Unit]("resume")

func replayWorkflow(ctx workflow.Context, _ dw.Unit) (string, error) {
	patched := workflow.Patched(ctx, changeID)
	if _, err := workflow.AwaitSignal(ctx, resume); err != nil {
		return "", err
	}
	if patched {
		return "patched", nil
	}
	return "legacy", nil
}

func advanceTask(ctx context.Context, step func(context.Context) (bool, error)) error {
	tick := time.NewTicker(30 * time.Millisecond)
	defer tick.Stop()
	for {
		worked, err := step(ctx)
		if worked || err != nil {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-tick.C:
		}
	}
}

func setPatch(ctx context.Context, endpoint, token, queue, step, expected string) error {
	path := "/api/task-queues/" + queue + "/staged-workflow-patches" + step
	body, err := json.Marshal(map[string]string{"change_id": changeID})
	if err != nil {
		return err
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint+path, bytes.NewReader(body))
	if err != nil {
		return err
	}
	request.Header.Set("Authorization", "Bearer "+token)
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("X-Namespace", "default")
	request.Header.Set("X-Durable-Workflow-Control-Plane-Version", "2")
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		return err
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return fmt.Errorf("patch operation %s returned HTTP %d", expected, response.StatusCode)
	}
	var result struct {
		Outcome string `json:"outcome"`
	}
	if err := json.NewDecoder(response.Body).Decode(&result); err != nil {
		return err
	}
	if result.Outcome != expected {
		return fmt.Errorf("patch operation returned %q, expected %q", result.Outcome, expected)
	}
	return nil
}

func live(ctx context.Context, registry *worker.Registry, mode, queue, branch, runID string) (err error) {
	endpoint, token := os.Getenv("DW_ENDPOINT"), os.Getenv("DW_AUTH_TOKEN")
	sdk, err := client.New(client.Config{Endpoint: endpoint, Token: token})
	if err != nil {
		return err
	}
	registration, err := worker.Register(ctx, registry, worker.RegistrationConfig{
		Endpoint: endpoint, Token: token, TaskQueue: queue, WorkerID: queue + "-" + mode,
		SupportedPatchIDs: []string{changeID},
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
		if err := setPatch(ctx, endpoint, token, queue, "", "staged"); err != nil {
			return err
		}
		if branch == "patched" {
			if err := setPatch(ctx, endpoint, token, queue, "/activate", "activated"); err != nil {
				return err
			}
		}
		handle, err := client.Start(ctx, sdk, ref, client.StartOptions{WorkflowID: queue, TaskQueue: queue}, dw.Unit{})
		if err != nil {
			return err
		}
		if err := advanceTask(ctx, registration.RunOneWorkflow); err != nil {
			return err
		}
		fmt.Println(handle.RunID)
		return nil
	}

	// Change the queue state while the run waits. The reader must still use
	// the legacy decision authored before the operation.
	if branch == "legacy" {
		if err := setPatch(ctx, endpoint, token, queue, "/activate", "activated"); err != nil {
			return err
		}
	}
	handle, err := client.SelectRun[string](sdk, queue, runID)
	if err != nil {
		return err
	}
	if err := client.Signal(ctx, handle, resume, dw.Unit{}); err != nil {
		return err
	}
	if err := advanceTask(ctx, registration.RunOneWorkflow); err != nil {
		return err
	}
	result, err := handle.Result(ctx)
	if err != nil {
		return err
	}
	if result != branch {
		return fmt.Errorf("cold reader returned %q, expected %q", result, branch)
	}
	fmt.Println(result)
	return nil
}

func run(ctx context.Context, args []string) error {
	switch {
	case len(args) == 3 && args[0] == "activity-replay":
		return replayActivity(ctx, args[1], args[2])
	case len(args) == 1 && args[0] == "activity-control":
		return startActivityControl(ctx)
	}
	registry := &worker.Registry{}
	if err := worker.RegisterWorkflow(registry, ref, replayWorkflow); err != nil {
		return err
	}
	if err := worker.RegisterSignal(registry, ref, resume, func(workflow.Context, dw.Unit) error {
		return nil
	}); err != nil {
		return err
	}
	switch {
	case len(args) == 2 && args[0] == "offline":
		export, err := os.ReadFile(args[1])
		if err != nil {
			return err
		}
		return worker.ReplayExport(ctx, registry, export)
	case len(args) == 3 && args[0] == "write":
		return live(ctx, registry, args[0], args[1], args[2], "")
	case len(args) == 4 && args[0] == "resume":
		return live(ctx, registry, args[0], args[1], args[2], args[3])
	default:
		return errors.New("usage: fixture write QUEUE BRANCH | resume QUEUE BRANCH RUN_ID | offline EXPORT")
	}
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 35*time.Second)
	defer cancel()
	if err := run(ctx, os.Args[1:]); err != nil {
		log.Fatal(err)
	}
}
