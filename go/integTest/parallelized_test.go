// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"runtime"
	"runtime/debug"
	"strconv"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/valkey-io/valkey-glide/go/v2/interfaces"
)

func (suite *GlideTestSuite) TestParallelizedSetWithGC() {
	// The insane 640 parallelism is required to reproduce https://github.com/valkey-io/valkey-glide/issues/3207.
	suite.runParallelizedWithDefaultClients(640, 640000, 2*time.Minute, func(client interfaces.BaseClientCommands) {
		runtime.GC()
		key := uuid.New().String()
		value := uuid.New().String()
		suite.verifyOK(client.Set(context.Background(), key, value))
	})
}

// churnSink keeps the churn allocations reachable for a while, so the GC keeps running and freed memory is reused.
var churnSink [1 << 16][]byte

// churnAllocations fills small new allocations with 'X' until stop is closed, so memory a GC cycle frees is overwritten
// right away.
func churnAllocations(seed int, stop <-chan struct{}) {
	for i := seed; ; i += 7 {
		select {
		case <-stop:
			return
		default:
		}
		b := make([]byte, 1+i%15)
		for j := range b {
			b[j] = 'X'
		}
		churnSink[i&(len(churnSink)-1)] = b
	}
}

func (suite *GlideTestSuite) TestCommandArgsSurviveGC() {
	// ZAdd formats each score into a new string that only the argument slice references. Unless that slice stays
	// reachable during the native call, a GC cycle can free the strings while the core copies them, and the server gets
	// whatever was allocated there next (https://github.com/valkey-io/valkey-glide/issues/8226).
	defer debug.SetGCPercent(debug.SetGCPercent(1))
	stop := make(chan struct{})
	var churners sync.WaitGroup
	for i := range 8 {
		churners.Add(1)
		go func() {
			defer churners.Done()
			churnAllocations(i, stop)
		}()
	}
	defer churners.Wait()
	defer close(stop)

	suite.runWithDefaultClients(func(client interfaces.BaseClientCommands) {
		for range 10 {
			key := uuid.New().String()
			members := make(map[string]float64, 50000)
			for i := range 50000 {
				members["member"+strconv.Itoa(i)] = float64(i)
			}
			added, err := client.ZAdd(context.Background(), key, members)
			if suite.NoError(err) {
				suite.Equal(int64(50000), added)
			}
			_, err = client.Del(context.Background(), []string{key})
			suite.NoError(err)
		}
	})
}
