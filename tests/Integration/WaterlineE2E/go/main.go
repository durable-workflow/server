// The Go worker for the Waterline end-to-end tests (server#1691). It serves
// e2e.go-order on the waterline-e2e-go task queue with the published Go SDK,
// then starts the Go-authored runs the browser tests read:
//
//   - go-order-completed-1 to -5 reserve an item and complete;
//   - go-order-timer and go-order-update reserve an item, then wait on an
//     hour-long timer. Both answer the "items" query and accept the
//     "add_item" update.
package main

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	dw "go.durable-workflow.com/sdk"
	"go.durable-workflow.com/sdk/client"
	"go.durable-workflow.com/sdk/worker"
	"go.durable-workflow.com/sdk/workflow"
)

const taskQueue = "waterline-e2e-go"

type orderInput struct {
	OrderID     string
	HoldSeconds int64
}

type itemInput struct {
	Item string
}

// The query takes an argument: Go SDK v0.33.0 cannot decode a query with no
// arguments into dw.Unit, which is what a query from the UI with an empty
// argument list sends (durable-workflow/sdk-go#238).
type itemsQuery struct {
	Separator string
}

type orderState struct {
	items []string
}

type stateKey struct{}

var (
	orderWorkflow = dw.Workflow[orderInput, string]("e2e.go-order")
	reserve       = dw.Activity[orderInput, string]("e2e.go-reserve")
	addItem       = dw.Update[itemInput, int64]("add_item")
	listItems     = dw.Query[itemsQuery, string]("items")
)

func register(registry *worker.Registry) error {
	return errors.Join(
		worker.RegisterWorkflow(registry, orderWorkflow, func(ctx workflow.Context, input orderInput) (string, error) {
			state := &orderState{}
			ctx = workflow.WithValue(ctx, stateKey{}, state)
			receipt, err := workflow.CallActivity(ctx, reserve, input)
			if err != nil {
				return "", err
			}
			if input.HoldSeconds > 0 {
				if err := workflow.Sleep(ctx, time.Duration(input.HoldSeconds)*time.Second); err != nil {
					return "", err
				}
			}
			return receipt + " items=" + strings.Join(state.items, ","), nil
		}),
		worker.RegisterActivity(registry, reserve, func(_ context.Context, input orderInput) (string, error) {
			return "reserved " + input.OrderID, nil
		}),
		worker.RegisterUpdate(registry, orderWorkflow, addItem, func(ctx workflow.Context, input itemInput) (int64, error) {
			state, ok := ctx.Value(stateKey{}).(*orderState)
			if !ok {
				return 0, errors.New("the order has not started")
			}
			if strings.TrimSpace(input.Item) == "" {
				return 0, errors.New("an item name is required")
			}
			state.items = append(state.items, input.Item)
			return int64(len(state.items)), nil
		}),
		worker.RegisterQuery(registry, orderWorkflow, listItems, func(ctx workflow.ReadOnlyContext, input itemsQuery) (string, error) {
			state, ok := ctx.Value(stateKey{}).(*orderState)
			if !ok || len(state.items) == 0 {
				return "no items", nil
			}
			separator := input.Separator
			if separator == "" {
				separator = ","
			}
			return strings.Join(state.items, separator), nil
		}),
	)
}

func seed(ctx context.Context, sdk *client.Client, logger *slog.Logger) error {
	start := func(id string, hold int64) error {
		_, err := client.Start(ctx, sdk, orderWorkflow, client.StartOptions{WorkflowID: id, TaskQueue: taskQueue},
			orderInput{OrderID: id, HoldSeconds: hold})
		if err != nil {
			return fmt.Errorf("start %s: %w", id, err)
		}
		logger.Info("started", "workflow_id", id)
		return nil
	}
	for index := 1; index <= 5; index++ {
		if err := start(fmt.Sprintf("go-order-completed-%d", index), 0); err != nil {
			return err
		}
	}
	for _, id := range []string{"go-order-timer", "go-order-update"} {
		if err := start(id, 3600); err != nil {
			return err
		}
	}
	return nil
}

func env(name string) string {
	value := os.Getenv(name)
	if value == "" {
		fmt.Fprintf(os.Stderr, "%s is required\n", name)
		os.Exit(2)
	}
	return value
}

func main() {
	logger := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: slog.LevelInfo}))
	endpoint := env("DW_SERVER_URL")
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	var registry worker.Registry
	if err := register(&registry); err != nil {
		logger.Error("register handlers", "error", err)
		os.Exit(1)
	}
	poll := 10
	runner := worker.New(&registry, worker.RegistrationConfig{
		Endpoint: endpoint, Token: env("DW_WORKER_TOKEN"), TaskQueue: taskQueue,
		WorkerID: "waterline-e2e-go-worker", PollTimeoutSeconds: &poll, Logger: logger,
	})
	sdk, err := client.New(client.Config{Endpoint: endpoint, Token: env("DW_OPERATOR_TOKEN")})
	if err != nil {
		logger.Error("client", "error", err)
		os.Exit(1)
	}
	go func() {
		// The worker registers in Run; give it a moment before the first start.
		time.Sleep(2 * time.Second)
		if err := seed(ctx, sdk, logger); err != nil {
			logger.Error("seed", "error", err)
			os.Exit(1)
		}
	}()
	if err := runner.Run(ctx); err != nil && !errors.Is(err, context.Canceled) {
		logger.Error("worker", "error", err)
		os.Exit(1)
	}
}
