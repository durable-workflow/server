package fixture

import (
	"context"
	"time"
)

// AdvanceTask polls until a task runs, the worker fails, or the context ends.
func AdvanceTask(ctx context.Context, step func(context.Context) (bool, error)) error {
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
