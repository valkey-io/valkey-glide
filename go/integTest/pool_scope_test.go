// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	glide "github.com/valkey-io/valkey-glide/go/v2"
	"github.com/valkey-io/valkey-glide/go/v2/config"
	"github.com/valkey-io/valkey-glide/go/v2/models"
)

// ═══════════════════════════════════════════════════════════════════════════════
// Helpers
// ═══════════════════════════════════════════════════════════════════════════════

// standaloneConfigForClusterNode returns a standalone ClientConfiguration
// pointed at the first cluster node. This allows using ScopedConnection against
// a cluster node for single-slot operations with hash-tagged keys.
func (suite *GlideTestSuite) standaloneConfigForClusterNode() *config.ClientConfiguration {
	return clientConfigFor(suite.clusterHosts[0])
}

func (suite *GlideTestSuite) compressedStandaloneConfig() *config.ClientConfiguration {
	compressionConfig := config.NewCompressionConfiguration().
		WithBackend(config.ZSTD).
		WithMinCompressionSize(64)
	cfg := suite.defaultClientConfig()
	return cfg.WithCompressionConfiguration(compressionConfig)
}

func (suite *GlideTestSuite) compressedClusterNodeConfig() *config.ClientConfiguration {
	compressionConfig := config.NewCompressionConfiguration().
		WithBackend(config.ZSTD).
		WithMinCompressionSize(64)
	cfg := suite.standaloneConfigForClusterNode()
	return cfg.WithCompressionConfiguration(compressionConfig)
}

func getClusterServerVersion(t *testing.T, client *glide.ClusterClient) string {
	ctx := context.Background()
	info, err := client.CustomCommand(ctx, []string{"INFO", "SERVER"})
	if err != nil {
		t.Skipf("Cannot get server version: %v", err)
		return "0.0.0"
	}
	var infoStr string
	if info.IsSingleValue() {
		infoStr = fmt.Sprintf("%v", info.SingleValue())
	} else {
		for _, v := range info.MultiValue() {
			infoStr = fmt.Sprintf("%v", v)
			break
		}
	}
	for _, line := range strings.Split(infoStr, "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "valkey_version:") {
			return strings.TrimPrefix(line, "valkey_version:")
		}
	}
	for _, line := range strings.Split(infoStr, "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "redis_version:") {
			return strings.TrimPrefix(line, "redis_version:")
		}
	}
	return "0.0.0"
}

func versionLessThan(ver string, target string) bool {
	verParts := strings.Split(ver, ".")
	targetParts := strings.Split(target, ".")
	for i := 0; i < len(targetParts) && i < len(verParts); i++ {
		v, _ := strconv.Atoi(verParts[i])
		tv, _ := strconv.Atoi(targetParts[i])
		if v < tv {
			return true
		}
		if v > tv {
			return false
		}
	}
	return false
}

// scopeModes returns the table of modes for parameterized scope tests.
func scopeModes() []struct {
	name    string
	cluster bool
} {
	return []struct {
		name    string
		cluster bool
	}{
		{name: "standalone", cluster: false},
		{name: "cluster", cluster: true},
	}
}

// scopeTestKey returns a unique key, hash-tagged in cluster mode.
func scopeTestKey(prefix string, cluster bool) string {
	if cluster {
		return fmt.Sprintf("{scope-test}-%s-%d", prefix, time.Now().UnixNano())
	}
	return fmt.Sprintf("%s-%d", prefix, time.Now().UnixNano())
}

// scopeTestClient is an interface satisfied by both Client and ClusterClient
// for scope testing purposes.
type scopeTestClient interface {
	ScopedConnection(ctx context.Context, timeout time.Duration, routingKey string) (*glide.IsolatedScope, error)
	Set(ctx context.Context, key string, value string) (string, error)
	Get(ctx context.Context, key string) (models.Result[string], error)
	Del(ctx context.Context, keys []string) (int64, error)
	Close()
}

// newScopeClient creates a Client or ClusterClient appropriate for the mode.
func (suite *GlideTestSuite) newScopeClient(t *testing.T, cluster bool) scopeTestClient {
	t.Helper()
	if cluster {
		client, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
		require.NoError(t, err)
		return client
	}
	client, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(t, err)
	return client
}

// skipMode skips a mode the run has no servers for, which happens only when endpoints are given for the
// other mode alone. An unfiltered `make integ-test` fails on that skip.
func (suite *GlideTestSuite) skipMode(t *testing.T, cluster bool) {
	t.Helper()
	if cluster && len(suite.clusterHosts) == 0 {
		t.Skip("no cluster servers in this run")
	}
	if !cluster && len(suite.standaloneHosts) == 0 {
		t.Skip("no standalone servers in this run")
	}
}

// ═══════════════════════════════════════════════════════════════════════════════
// ClientPool tests (parameterized: standalone + cluster)
// ═══════════════════════════════════════════════════════════════════════════════

// newPool creates a ClientPool appropriate for the mode.
func (suite *GlideTestSuite) newPool(t *testing.T, cluster bool, poolCfg glide.PoolConfig) *glide.ClientPool {
	t.Helper()
	var cfg *config.ClientConfiguration
	if cluster {
		cfg = suite.standaloneConfigForClusterNode()
	} else {
		cfg = suite.defaultClientConfig()
	}
	pool, err := glide.NewClientPool(cfg, poolCfg)
	require.NoError(t, err)
	return pool
}

// waitForPoolReady polls until the pool has at least minIdle idle clients.
func waitForPoolReady(t *testing.T, pool *glide.ClientPool, minIdle int) {
	t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for pool.IdleCount() < minIdle && time.Now().Before(deadline) {
		time.Sleep(50 * time.Millisecond)
	}
}

func (suite *GlideTestSuite) TestPoolCreateAndMetrics() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        3,
				MinIdle:        2,
				AcquireTimeout: 10 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			assert.GreaterOrEqual(t, pool.IdleCount(), 1)
			assert.GreaterOrEqual(t, pool.TotalCount(), 1)
		})
	}
}

func (suite *GlideTestSuite) TestPoolAcquireAndCommands() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        3,
				MinIdle:        1,
				AcquireTimeout: 10 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			clientID, err := pool.Acquire(ctx)
			require.NoError(t, err)
			assert.GreaterOrEqual(t, clientID, int64(0))

			client, err := pool.GetClient(clientID)
			require.NoError(t, err)

			key := scopeTestKey("go-pool-test", tc.cluster)
			_, err = client.Set(ctx, key, "hello")
			require.NoError(t, err)

			val, err := client.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "hello", val.Value())

			client.Client.Del(ctx, []string{key})
			client.Close()
		})
	}
}

func (suite *GlideTestSuite) TestPoolReuse() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        3,
				MinIdle:        1,
				AcquireTimeout: 10 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			serverID := func(id int64) any {
				client, err := pool.GetClient(id)
				require.NoError(t, err)
				reply, err := client.CustomCommand(ctx, []string{"CLIENT", "ID"})
				require.NoError(t, err)
				return reply
			}
			id1, _ := pool.Acquire(ctx)
			conn1 := serverID(id1)
			pool.Release(id1)
			time.Sleep(50 * time.Millisecond)

			id2, _ := pool.Acquire(ctx)
			conn2 := serverID(id2)
			pool.Release(id2)

			assert.Equal(t, conn1, conn2, "LIFO: same connection after release")
			assert.NotEqual(t, id1, id2, "each borrow gets its own lease")
		})
	}
}

func (suite *GlideTestSuite) TestPoolExhaustionTimeout() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        1,
				MinIdle:        1,
				AcquireTimeout: 10 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			id1, _ := pool.Acquire(ctx)

			_, err := pool.AcquireWithTimeout(ctx, 500*time.Millisecond)
			assert.Error(t, err)
			assert.Contains(t, err.Error(), "timed out")

			pool.Release(id1)
		})
	}
}

func (suite *GlideTestSuite) TestPoolConcurrentAccess() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        4,
				MinIdle:        4,
				AcquireTimeout: 15 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			var wg sync.WaitGroup
			errCh := make(chan error, 8)

			for i := 0; i < 8; i++ {
				wg.Add(1)
				go func(idx int) {
					defer wg.Done()
					clientID, err := pool.Acquire(ctx)
					if err != nil {
						errCh <- err
						return
					}

					client, err := pool.GetClient(clientID)
					if err != nil {
						errCh <- err
						return
					}

					key := scopeTestKey(fmt.Sprintf("pool-concurrent-%d", idx), tc.cluster)
					_, err = client.Set(ctx, key, fmt.Sprintf("val-%d", idx))
					if err != nil {
						errCh <- err
						return
					}
					client.Client.Del(ctx, []string{key})
					client.Close()
				}(i)
			}

			wg.Wait()
			close(errCh)

			for err := range errCh {
				t.Fatalf("concurrent access error: %v", err)
			}
		})
	}
}

// awaitSignals receives n signals from ch, reporting false if the timeout elapses first.
func awaitSignals(ch <-chan struct{}, n int, timeout time.Duration) bool {
	deadline := time.After(timeout)
	for i := 0; i < n; i++ {
		select {
		case <-ch:
		case <-deadline:
			return false
		}
	}
	return true
}

// A burst of borrows racing warmup must not push the pool past MaxSize. The race is narrow, so two
// things force it: goroutines park on startGate until the pool exists (no goroutine-spawn latency),
// and each holds its client through round 0 — should_create() only fires on an empty idle list, so
// one holder per slot drains idle as fast as warmup fills it. Repeated over fresh pools because the
// connectivity probe in NewClientPool sometimes closes the window first.
func (suite *GlideTestSuite) TestPoolDoesNotExceedMaxSizeUnderWarmupBurst() {
	t := suite.T()
	const (
		maxSize = 64
		// One holder per slot: more would deadlock against a pool that holds exactly MaxSize.
		goroutines = maxSize
		rounds     = 3
		attempts   = 12
	)

	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			for attempt := 0; attempt < attempts; attempt++ {
				func() {
					ctx := context.Background()
					var poolRef atomic.Pointer[glide.ClientPool]

					startGate := make(chan struct{})
					releaseGate := make(chan struct{})
					var startOnce, releaseOnce sync.Once
					openStart := func() { startOnce.Do(func() { close(startGate) }) }
					openRelease := func() { releaseOnce.Do(func() { close(releaseGate) }) }

					holdingCh := make(chan struct{}, goroutines)
					doneCh := make(chan struct{}, goroutines)
					errCh := make(chan error, goroutines)

					for i := 0; i < goroutines; i++ {
						go func(idx int) {
							holding := false
							defer func() {
								if !holding {
									// Never reached the hold, so release the barrier anyway.
									holdingCh <- struct{}{}
								}
								doneCh <- struct{}{}
							}()

							<-startGate
							pool := poolRef.Load()
							if pool == nil { // pool creation failed; the test goroutine has already aborted
								return
							}

							for round := 0; round < rounds; round++ {
								clientID, err := pool.Acquire(ctx)
								if err != nil {
									errCh <- fmt.Errorf("goroutine %d round %d acquire: %w", idx, round, err)
									return
								}

								client, err := pool.GetClient(clientID)
								if err != nil {
									pool.Release(clientID)
									errCh <- fmt.Errorf("goroutine %d round %d get client: %w", idx, round, err)
									return
								}

								key := scopeTestKey(fmt.Sprintf("pool-warmup-burst-%d-%d", idx, round), tc.cluster)
								if _, err = client.Set(ctx, key, fmt.Sprintf("val-%d-%d", idx, round)); err != nil {
									client.Close()
									errCh <- fmt.Errorf("goroutine %d round %d set: %w", idx, round, err)
									return
								}
								if _, err = client.Get(ctx, key); err != nil {
									client.Close()
									errCh <- fmt.Errorf("goroutine %d round %d get: %w", idx, round, err)
									return
								}
								client.Client.Del(ctx, []string{key})

								if round == 0 {
									// Keep the slot borrowed until every goroutine holds one, so the
									// idle list stays empty for the whole warmup window.
									holding = true
									holdingCh <- struct{}{}
									select {
									case <-releaseGate:
									case <-time.After(60 * time.Second):
										client.Close()
										errCh <- fmt.Errorf("goroutine %d: release gate timed out", idx)
										return
									}
								}
								client.Close()
							}
						}(i)
					}

					pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
						MaxSize:        maxSize,
						MinIdle:        maxSize,
						AcquireTimeout: 20 * time.Second,
					})
					defer pool.Close()
					defer openRelease()
					poolRef.Store(pool)
					openStart()

					require.Truef(t, awaitSignals(holdingCh, goroutines, 90*time.Second),
						"attempt %d: not every burst goroutine borrowed a slot", attempt)
					openRelease()
					require.Truef(t, awaitSignals(doneCh, goroutines, 120*time.Second),
						"attempt %d: burst goroutines did not finish", attempt)

					close(errCh)
					for err := range errCh {
						t.Fatalf("attempt %d: warmup burst error: %v", attempt, err)
					}

					// Quiesce so the counters are settled, not mid-release: a borrow still in
					// flight would otherwise leave IdleCount lagging TotalCount.
					var total, idle int
					deadline := time.Now().Add(15 * time.Second)
					for time.Now().Before(deadline) {
						total, idle = pool.TotalCount(), pool.IdleCount()
						if total > 0 && pool.ActiveCount() == 0 && idle == total {
							break
						}
						time.Sleep(50 * time.Millisecond)
					}

					require.Positivef(t, total, "attempt %d: pool counters never settled", attempt)
					require.LessOrEqualf(t, total, maxSize,
						"attempt %d: pool created more connections than MaxSize: total=%d, MaxSize=%d",
						attempt, total, maxSize)
					require.LessOrEqualf(t, idle, maxSize,
						"attempt %d: idle exceeded MaxSize: idle=%d, MaxSize=%d", attempt, idle, maxSize)
				}()
			}
		})
	}
}

func (suite *GlideTestSuite) TestPoolCloseRejectsAcquire() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        2,
				MinIdle:        1,
				AcquireTimeout: 10 * time.Second,
			})

			waitForPoolReady(t, pool, 1)
			pool.Close()

			ctx := context.Background()
			_, err := pool.Acquire(ctx)
			assert.Error(t, err)
			assert.Contains(t, err.Error(), "closed")
		})
	}
}

// ═══════════════════════════════════════════════════════════════════════════════
// IsolatedScope tests (parameterized: standalone + cluster)
// ═══════════════════════════════════════════════════════════════════════════════

func (suite *GlideTestSuite) TestScopeAcquirePingRelease() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			assert.False(t, scope.IsReleased())

			result, err := scope.Ping(ctx)
			require.NoError(t, err)
			assert.Equal(t, "PONG", result)

			scope.Close()
			assert.True(t, scope.IsReleased())
		})
	}
}

func (suite *GlideTestSuite) TestScopeNoScriptErrorKeepsServerText() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			_, err = scope.ExecuteCommand(ctx, "EVALSHA", strings.Repeat("f", 40), "0")
			require.Error(t, err)
			assert.Regexp(t, "^scope command error: "+strings.TrimPrefix(noScriptPattern, "^"), err.Error())
		})
	}
}

// A scope whose connection the server closed reports it as closed, and the pool
// does not hand that connection to the next scope. Standalone only: the kill is
// sent from the parent client, and a cluster parent would have to route it to
// the scope's node.
func (suite *GlideTestSuite) TestScopeKilledConnectionIsReportedAndNotReused() {
	t := suite.T()
	suite.skipMode(t, false)
	client, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(t, err)
	defer client.Close()

	ctx := context.Background()
	scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
	require.NoError(t, err)

	scopeClientID, err := scope.ExecuteCommand(ctx, "CLIENT", "ID")
	require.NoError(t, err)
	killed, err := client.CustomCommand(ctx, []string{"CLIENT", "KILL", "ID", scopeClientID})
	require.NoError(t, err)
	assert.Equal(t, int64(1), killed)

	_, err = scope.Ping(ctx)
	require.Error(t, err)
	assert.Regexp(t,
		"^scope command error: Scope connection closed - ClientClosed: `.*`\\. Release the scope and acquire a new one$",
		err.Error())
	scope.Close()

	fresh, err := client.ScopedConnection(ctx, 10*time.Second, "")
	require.NoError(t, err)
	defer fresh.Close()
	result, err := fresh.Ping(ctx)
	require.NoError(t, err)
	assert.Equal(t, "PONG", result)
}

func (suite *GlideTestSuite) TestScopeGetSet() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-scope-test", tc.cluster)

			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			_, err = scope.Set(ctx, key, "hello")
			require.NoError(t, err)

			val, err := scope.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "hello", val)

			client.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeReturnsEmptyForMissingKey() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			key := scopeTestKey("nonexistent", tc.cluster)
			val, err := scope.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "", val)
		})
	}
}

func (suite *GlideTestSuite) TestScopeWatchMultiExec() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-occ", tc.cluster)
			client.Set(ctx, key, "0")

			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			_, err = scope.Watch(ctx, key)
			require.NoError(t, err)

			val, err := scope.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "0", val)

			_, err = scope.Multi(ctx)
			require.NoError(t, err)

			_, err = scope.Set(ctx, key, "1")
			require.NoError(t, err)

			result, err := scope.Exec(ctx)
			require.NoError(t, err)
			assert.NotEmpty(t, result)

			storedVal, _ := client.Get(ctx, key)
			assert.Equal(t, "1", storedVal.Value())
			client.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeRaisesAfterRelease() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)

			scope.Close()

			_, err = scope.Ping(ctx)
			assert.Error(t, err)
			assert.Contains(t, err.Error(), "released")
		})
	}
}

func (suite *GlideTestSuite) TestScopeWatchConflictAbortsExec() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-occ-conflict", tc.cluster)
			client.Set(ctx, key, "original")

			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			_, err = scope.Watch(ctx, key)
			require.NoError(t, err)
			_, err = scope.Get(ctx, key)
			require.NoError(t, err)

			// Modify externally via the main client
			client.Set(ctx, key, "modified-externally")

			_, err = scope.Multi(ctx)
			require.NoError(t, err)
			_, err = scope.Set(ctx, key, "from-scope")
			require.NoError(t, err)

			result, err := scope.Exec(ctx)
			require.NoError(t, err)
			assert.Empty(t, result)

			val, _ := client.Get(ctx, key)
			assert.Equal(t, "modified-externally", val.Value())
			client.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeOCCConcurrentIncrement() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-occ-counter", tc.cluster)
			client.Set(ctx, key, "0")

			numGoroutines := 4
			incrementsPerGoroutine := 10
			expectedFinal := numGoroutines * incrementsPerGoroutine

			var wg sync.WaitGroup
			errCh := make(chan error, numGoroutines)

			for g := 0; g < numGoroutines; g++ {
				wg.Add(1)
				go func() {
					defer wg.Done()
					for i := 0; i < incrementsPerGoroutine; i++ {
						committed := false
						for !committed {
							scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
							if err != nil {
								errCh <- err
								return
							}
							scope.Watch(ctx, key)
							val, _ := scope.Get(ctx, key)
							current := 0
							if val != "" {
								fmt.Sscanf(val, "%d", &current)
							}
							scope.Multi(ctx)
							scope.Set(ctx, key, fmt.Sprintf("%d", current+1))
							result, _ := scope.Exec(ctx)
							scope.Close()
							if result != "" {
								committed = true
							}
						}
					}
				}()
			}

			wg.Wait()
			close(errCh)

			for err := range errCh {
				t.Fatalf("goroutine error: %v", err)
			}

			finalVal, _ := client.Get(ctx, key)
			assert.Equal(t, fmt.Sprintf("%d", expectedFinal), finalVal.Value())
			client.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeCloseIsIdempotent() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)

			scope.Ping(ctx)
			scope.Close()
			scope.Close() // Should not panic
			assert.True(t, scope.IsReleased())
		})
	}
}

func (suite *GlideTestSuite) TestScopePoolReuse() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()

			scope1, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			scope1.Ping(ctx)
			scope1.Close()

			time.Sleep(50 * time.Millisecond)

			scope2, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			result, err := scope2.Ping(ctx)
			require.NoError(t, err)
			assert.Equal(t, "PONG", result)
			scope2.Close()
		})
	}
}

// ═══════════════════════════════════════════════════════════════════════════════
// Scope Connection Modifier Parity Tests (parameterized)
// ═══════════════════════════════════════════════════════════════════════════════

func (suite *GlideTestSuite) TestScopeCompressionWritesParity() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			var compressedCfg, rawCfg *config.ClientConfiguration
			if tc.cluster {
				compressedCfg = suite.compressedClusterNodeConfig()
				rawCfg = suite.standaloneConfigForClusterNode()
			} else {
				compressedCfg = suite.compressedStandaloneConfig()
				rawCfg = suite.defaultClientConfig()
			}

			compressedClient, err := glide.NewClient(compressedCfg)
			require.NoError(t, err)
			defer compressedClient.Close()

			rawClient, err := glide.NewClient(rawCfg)
			require.NoError(t, err)
			defer rawClient.Close()

			ctx := context.Background()
			key := scopeTestKey("go-scope-compress", tc.cluster)
			largeValue := strings.Repeat("A", 500)

			// Write via scoped connection (should compress)
			scope, err := compressedClient.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			_, err = scope.Set(ctx, key, largeValue)
			require.NoError(t, err)
			scope.Close()

			// Read with same client (decompresses) — should match
			val, err := compressedClient.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, largeValue, val.Value())

			// Read with raw client (no compression) — should differ
			rawVal, err := rawClient.Get(ctx, key)
			require.NoError(t, err)
			assert.NotEqual(t, largeValue, rawVal.Value(),
				"Value stored via compressed scope should be compressed in Valkey")

			compressedClient.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeCompressionReadsParity() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			var compressedCfg *config.ClientConfiguration
			if tc.cluster {
				compressedCfg = suite.compressedClusterNodeConfig()
			} else {
				compressedCfg = suite.compressedStandaloneConfig()
			}

			compressedClient, err := glide.NewClient(compressedCfg)
			require.NoError(t, err)
			defer compressedClient.Close()

			ctx := context.Background()
			key := scopeTestKey("go-scope-read-compress", tc.cluster)
			value := strings.Repeat("CompressibleData_", 50)

			// Write via parent client (compressed)
			compressedClient.Set(ctx, key, value)

			// Read via scoped connection — should decompress correctly
			scope, err := compressedClient.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			retrieved, err := scope.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, value, retrieved)
			scope.Close()

			compressedClient.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeDatabaseInheritance() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			if tc.cluster {
				// SELECT in cluster requires Valkey 9+
				checkClient, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
				require.NoError(t, err)
				ver := getClusterServerVersion(t, checkClient)
				checkClient.Close()
				if versionLessThan(ver, "9.0.0") {
					t.Skipf("SELECT in cluster requires Valkey 9+ (got %s)", ver)
				}
			}

			// Client configured for database 2
			var cfg *config.ClientConfiguration
			if tc.cluster {
				cfg = suite.standaloneConfigForClusterNode().WithDatabaseId(2)
			} else {
				cfg = suite.defaultClientConfig().WithDatabaseId(2)
			}

			client, err := glide.NewClient(cfg)
			require.NoError(t, err)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-scope-db2", tc.cluster)

			// Write via scope on database 2
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			_, err = scope.Set(ctx, key, "on-db2")
			require.NoError(t, err)
			val, err := scope.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "on-db2", val)
			scope.Close()

			// Parent client (also on db 2) should see the key
			parentVal, err := client.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "on-db2", parentVal.Value())

			// A client on database 0 should NOT see the key
			var db0Cfg *config.ClientConfiguration
			if tc.cluster {
				db0Cfg = suite.standaloneConfigForClusterNode()
			} else {
				db0Cfg = suite.defaultClientConfig()
			}
			db0Client, err := glide.NewClient(db0Cfg)
			require.NoError(t, err)
			defer db0Client.Close()
			db0Val, err := db0Client.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "", db0Val.Value(),
				"Key on db2 should not be visible on db0")

			client.Del(ctx, []string{key})
		})
	}
}

func (suite *GlideTestSuite) TestScopeInflightLimit() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope.Close()

			// 50 sequential SET/GET/DEL cycles should work within inflight limits
			for i := 0; i < 50; i++ {
				key := scopeTestKey(fmt.Sprintf("inflight-%d", i), tc.cluster)
				_, err := scope.Set(ctx, key, fmt.Sprintf("value-%d", i))
				require.NoError(t, err)

				val, err := scope.Get(ctx, key)
				require.NoError(t, err)
				assert.Equal(t, fmt.Sprintf("value-%d", i), val)

				_, err = scope.ExecuteCommand(ctx, "DEL", key)
				require.NoError(t, err)
			}
		})
	}
}

func (suite *GlideTestSuite) TestPoolPublish() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			pool, err := glide.NewClientPool(
				func() *config.ClientConfiguration {
					if tc.cluster {
						return suite.standaloneConfigForClusterNode()
					}
					return suite.defaultClientConfig()
				}(),
				glide.PoolConfig{
					MaxSize:        2,
					MinIdle:        1,
					AcquireTimeout: 10 * time.Second,
				},
			)
			require.NoError(t, err)
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			clientID, err := pool.Acquire(ctx)
			require.NoError(t, err)

			client, err := pool.GetClient(clientID)
			require.NoError(t, err)

			// PUBLISH to a channel via custom command — just verify no crash
			channel := scopeTestKey("pool-pub-channel", tc.cluster)
			_, err = client.CustomCommand(ctx, []string{"PUBLISH", channel, "test-message"})
			require.NoError(t, err, "PUBLISH via pooled client should not crash")

			client.Close()
		})
	}
}

func (suite *GlideTestSuite) TestScopeReleaseResetsDatabase() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			if tc.cluster {
				// SELECT in cluster requires Valkey 9+
				checkClient, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
				require.NoError(t, err)
				ver := getClusterServerVersion(t, checkClient)
				checkClient.Close()
				if versionLessThan(ver, "9.0.0") {
					t.Skipf("SELECT in cluster requires Valkey 9+ (got %s)", ver)
				}
			}

			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			key := scopeTestKey("go-scope-db-reset", tc.cluster)

			// First scope: SELECT to db 4 and write
			scope1, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			_, err = scope1.ExecuteCommand(ctx, "SELECT", "4")
			require.NoError(t, err)
			_, err = scope1.Set(ctx, key, "on-db4")
			require.NoError(t, err)
			scope1.Close()

			// Allow async cleanup
			time.Sleep(50 * time.Millisecond)

			// Second scope: should be on db 0 (reset happened)
			scope2, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			val, err := scope2.Get(ctx, key)
			require.NoError(t, err)
			assert.Equal(t, "", val,
				"Scope release should reset database — second scope should be on db 0")
			scope2.Close()

			// Cleanup key on db 4
			var cleanupCfg *config.ClientConfiguration
			if tc.cluster {
				cleanupCfg = suite.standaloneConfigForClusterNode().WithDatabaseId(4)
			} else {
				cleanupCfg = suite.defaultClientConfig().WithDatabaseId(4)
			}
			cleanupClient, _ := glide.NewClient(cleanupCfg)
			if cleanupClient != nil {
				cleanupClient.Del(ctx, []string{key})
				cleanupClient.Close()
			}
		})
	}
}

// TestPoolRejectsPubsubConfig verifies that pool creation fails fast when the
// client configuration has pubsub subscriptions.
func (suite *GlideTestSuite) TestPoolRejectsPubsubConfig() {
	t := suite.T()
	t.Run("standalone_with_pubsub", func(t *testing.T) {
		suite.skipMode(t, false)
		cfg := suite.defaultClientConfig().
			WithSubscriptionConfig(
				config.NewStandaloneSubscriptionConfig().
					WithSubscription(config.ExactChannelMode, "test-channel"),
			)

		poolCfg := glide.DefaultPoolConfig()
		poolCfg.MaxSize = 2
		poolCfg.MinIdle = 1

		_, err := glide.NewClientPool(cfg, poolCfg)
		require.Error(t, err)
		assert.Contains(t, err.Error(), "pubsub")
	})

	t.Run("cluster_with_pubsub", func(t *testing.T) {
		suite.skipMode(t, true)

		cfg := suite.defaultClusterClientConfig().
			WithSubscriptionConfig(
				config.NewClusterSubscriptionConfig().
					WithSubscription(config.ExactClusterChannelMode, "test-channel"),
			)

		poolCfg := glide.DefaultPoolConfig()
		poolCfg.MaxSize = 2
		poolCfg.MinIdle = 1

		_, err := glide.NewClusterClientPool(cfg, poolCfg)
		require.Error(t, err)
		assert.Contains(t, err.Error(), "pubsub")
	})
}

// ═══════════════════════════════════════════════════════════════════════════════
// Additional Pool & Scope tests
// ═══════════════════════════════════════════════════════════════════════════════

func (suite *GlideTestSuite) TestPoolPublishConcurrent() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)

			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{
				MaxSize:        4,
				MinIdle:        4,
				AcquireTimeout: 10 * time.Second,
			})
			defer pool.Close()

			waitForPoolReady(t, pool, 1)

			ctx := context.Background()
			const numGoroutines = 4
			const messagesPerGoroutine = 5

			var wg sync.WaitGroup
			errCh := make(chan error, numGoroutines*messagesPerGoroutine)

			for g := 0; g < numGoroutines; g++ {
				wg.Add(1)
				go func(gIdx int) {
					defer wg.Done()
					clientID, err := pool.Acquire(ctx)
					if err != nil {
						errCh <- fmt.Errorf("goroutine %d acquire: %w", gIdx, err)
						return
					}
					client, err := pool.GetClient(clientID)
					if err != nil {
						errCh <- fmt.Errorf("goroutine %d get client: %w", gIdx, err)
						return
					}
					defer client.Close()

					channel := scopeTestKey(fmt.Sprintf("pool-pub-concurrent-%d", gIdx), tc.cluster)
					for m := 0; m < messagesPerGoroutine; m++ {
						msg := fmt.Sprintf("msg-%d-%d", gIdx, m)
						_, err := client.CustomCommand(ctx, []string{"PUBLISH", channel, msg})
						if err != nil {
							errCh <- fmt.Errorf("goroutine %d publish %d: %w", gIdx, m, err)
							return
						}
					}
				}(g)
			}

			wg.Wait()
			close(errCh)

			for err := range errCh {
				t.Fatalf("concurrent publish error: %v", err)
			}
		})
	}
}

func (suite *GlideTestSuite) TestPoolBlockingCmdIsolation() {
	t := suite.T()
	// Proves that a blocking command on one pool client does not block another.
	t.Run("standalone", func(t *testing.T) {
		suite.skipMode(t, false)

		pool := suite.newPool(t, false, glide.PoolConfig{
			MaxSize:        2,
			MinIdle:        2,
			AcquireTimeout: 10 * time.Second,
			AbandonTimeout: -1 * time.Second, // disable — test intentionally holds a blocking client
		})
		defer pool.Close()

		waitForPoolReady(t, pool, 2)

		ctx := context.Background()

		// Acquire two separate pool clients
		id1, err := pool.Acquire(ctx)
		require.NoError(t, err)
		id2, err := pool.Acquire(ctx)
		require.NoError(t, err)

		client1, err := pool.GetClient(id1)
		require.NoError(t, err)
		client2, err := pool.GetClient(id2)
		require.NoError(t, err)

		blpopKey := fmt.Sprintf("pool-blpop-iso-%d", time.Now().UnixNano())
		setKey := fmt.Sprintf("pool-getset-iso-%d", time.Now().UnixNano())

		// Client1: run BLPOP with short timeout (will time out on server after 1s)
		var blpopDone sync.WaitGroup
		blpopDone.Add(1)
		go func() {
			defer blpopDone.Done()
			client1.CustomCommand(ctx, []string{"BLPOP", blpopKey, "1"})
		}()

		// Client2: GET/SET should complete quickly despite client1 blocking
		time.Sleep(100 * time.Millisecond) // let BLPOP dispatch first
		start := time.Now()
		_, err = client2.Set(ctx, setKey, "fast-value")
		require.NoError(t, err)

		val, err := client2.Get(ctx, setKey)
		require.NoError(t, err)
		assert.Equal(t, "fast-value", val.Value())
		elapsed := time.Since(start)

		assert.Less(t, elapsed, 1*time.Second,
			"GET/SET on client2 should complete in <1s while client1 BLPOP is blocking")

		// Wait for BLPOP to time out (1s server-side timeout)
		done := make(chan struct{})
		go func() {
			blpopDone.Wait()
			close(done)
		}()
		select {
		case <-done:
			// OK — BLPOP timed out as expected
		case <-time.After(10 * time.Second):
			t.Fatal("BLPOP goroutine did not complete within 10s (expected 1s server timeout)")
		}

		// Cleanup
		client2.Client.Del(ctx, []string{setKey})
		pool.Release(id1)
		pool.Release(id2)
	})
}

func (suite *GlideTestSuite) TestScopeConnectionReuse() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()

			// Acquire, PING, release × 3 with 100ms gaps.
			// Verifies the scope pool reuses connections without error.
			for i := 0; i < 3; i++ {
				scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
				require.NoError(t, err, "iteration %d: acquire", i)

				result, err := scope.Ping(ctx)
				require.NoError(t, err, "iteration %d: ping", i)
				assert.Equal(t, "PONG", result, "iteration %d: pong", i)

				scope.Close()
				time.Sleep(50 * time.Millisecond)
			}
		})
	}
}

func (suite *GlideTestSuite) TestScopeConcurrentMultiple() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			client := suite.newScopeClient(t, tc.cluster)
			defer client.Close()

			ctx := context.Background()
			keyA := scopeTestKey("scope-concurrent-a", tc.cluster)
			keyB := scopeTestKey("scope-concurrent-b", tc.cluster)

			// Seed both keys
			client.Set(ctx, keyA, "initial-a")
			client.Set(ctx, keyB, "initial-b")

			// Scope1: WATCH keyA, read, then wait for scope2 to modify keyA
			// Scope2: WATCH keyB, modify keyA externally, then commit on keyB
			scope1, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope1.Close()

			scope2, err := client.ScopedConnection(ctx, 10*time.Second, "")
			require.NoError(t, err)
			defer scope2.Close()

			// Scope1 watches keyA
			_, err = scope1.Watch(ctx, keyA)
			require.NoError(t, err)
			val1, err := scope1.Get(ctx, keyA)
			require.NoError(t, err)
			assert.Equal(t, "initial-a", val1)

			// Scope2 watches keyB and then modifies keyA (conflict for scope1)
			_, err = scope2.Watch(ctx, keyB)
			require.NoError(t, err)
			_, err = scope2.Set(ctx, keyA, "modified-by-scope2")
			require.NoError(t, err)

			// Scope1 tries to commit a transaction on keyA — should be aborted
			_, err = scope1.Multi(ctx)
			require.NoError(t, err)
			_, err = scope1.Set(ctx, keyA, "from-scope1")
			require.NoError(t, err)
			result1, err := scope1.Exec(ctx)
			require.NoError(t, err)
			assert.Empty(t, result1, "scope1 EXEC should return empty (aborted) due to WATCH conflict")

			// Scope2 commits on keyB — should succeed (no conflict on keyB)
			_, err = scope2.Multi(ctx)
			require.NoError(t, err)
			_, err = scope2.Set(ctx, keyB, "from-scope2")
			require.NoError(t, err)
			result2, err := scope2.Exec(ctx)
			require.NoError(t, err)
			assert.NotEmpty(t, result2, "scope2 EXEC should succeed — keyB was not modified externally")

			// Verify final state
			finalA, _ := client.Get(ctx, keyA)
			assert.Equal(t, "modified-by-scope2", finalA.Value(),
				"keyA should retain scope2's modification since scope1 was aborted")

			finalB, _ := client.Get(ctx, keyB)
			assert.Equal(t, "from-scope2", finalB.Value(),
				"keyB should have scope2's transaction value")

			// Cleanup
			client.Del(ctx, []string{keyA, keyB})
		})
	}
}

// ═══════════════════════════════════════════════════════════════════════════════
// Pool + Scope combination test (regression for #6763)
// ═══════════════════════════════════════════════════════════════════════════════

// TestPoolBorrowedClientScopedConnection verifies that a pool-borrowed client can open a
// ScopedConnection and execute a full WATCH/GET/MULTI/SET/EXEC cycle. This is the regression
// test for #6763: GetClient did not propagate clientConfig/connReqBytes, causing
// ScopedConnection to fail with "client configuration not available for scoped connections".
//
// Standalone-only: cluster-aware pool wrappers (GetClient returning *ClusterClient) are not
// yet supported — tracked as a separate enhancement.
func (suite *GlideTestSuite) TestPoolBorrowedClientScopedConnection() {
	t := suite.T()
	suite.skipMode(t, false)

	pool := suite.newPool(t, false, glide.PoolConfig{
		MaxSize:        2,
		MinIdle:        1,
		AcquireTimeout: 10 * time.Second,
	})
	defer pool.Close()

	waitForPoolReady(t, pool, 1)

	ctx := context.Background()
	clientID, err := pool.Acquire(ctx)
	require.NoError(t, err)

	client, err := pool.GetClient(clientID)
	require.NoError(t, err)
	defer client.Close()

	key := scopeTestKey("pool-scope-combo", false)

	// Seed a counter via the pooled client
	_, err = client.Set(ctx, key, "10")
	require.NoError(t, err)

	// Open a scoped connection on the pool-borrowed client
	scope, err := client.ScopedConnection(ctx, 10*time.Second, "")
	require.NoError(t, err, "ScopedConnection on pool-borrowed client should succeed (fix for #6763)")
	defer scope.Close()

	assert.False(t, scope.IsReleased())

	// Full OCC cycle: WATCH → GET → MULTI → SET → EXEC
	_, err = scope.Watch(ctx, key)
	require.NoError(t, err)

	val, err := scope.Get(ctx, key)
	require.NoError(t, err)
	assert.Equal(t, "10", val)

	_, err = scope.Multi(ctx)
	require.NoError(t, err)

	_, err = scope.Set(ctx, key, "11")
	require.NoError(t, err)

	result, err := scope.Exec(ctx)
	require.NoError(t, err)
	assert.NotEmpty(t, result, "EXEC should commit (no conflict)")

	// Verify via the pooled client
	finalVal, err := client.Get(ctx, key)
	require.NoError(t, err)
	assert.Equal(t, "11", finalVal.Value())

	// Cleanup
	client.Client.Del(ctx, []string{key})
}

// ═══════════════════════════════════════════════════════════════════════════════
// Acquire fails fast
// ═══════════════════════════════════════════════════════════════════════════════

// The scope pool holds at most this many connections per client (glide-core
// ScopePoolConfig::default().max_total). Not configurable from Go.
const scopePoolMaxTotal = 64

func holdWholeScopePool(t *testing.T, client scopeTestClient) []*glide.IsolatedScope {
	t.Helper()
	held := make([]*glide.IsolatedScope, 0, scopePoolMaxTotal)
	for i := 0; i < scopePoolMaxTotal; i++ {
		scope, err := client.ScopedConnection(context.Background(), 10*time.Second, "")
		require.NoError(t, err)
		held = append(held, scope)
	}
	return held
}

// An acquire stops as soon as its outcome is known: the error type names the
// cause, and a cause that waiting cannot fix is reported without waiting.
func (suite *GlideTestSuite) TestScopeAcquireExhaustedPoolTimesOutNamingTheCause() {
	t := suite.T()
	suite.skipMode(t, false)
	client := suite.newScopeClient(t, false)
	defer client.Close()

	held := holdWholeScopePool(t, client)
	defer func() {
		for _, s := range held {
			s.Close()
		}
	}()

	started := time.Now()
	_, err := client.ScopedConnection(context.Background(), 500*time.Millisecond, "")
	elapsed := time.Since(started)

	var timeoutErr *glide.TimeoutError
	require.ErrorAs(t, err, &timeoutErr)
	assert.Contains(t, err.Error(), "pool exhausted")
	assert.GreaterOrEqual(t, elapsed, 400*time.Millisecond)
	assert.Less(t, elapsed, time.Second)
}

func (suite *GlideTestSuite) TestScopeAcquireEndsWhenClientClosesMidWait() {
	t := suite.T()
	suite.skipMode(t, false)
	client, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(t, err)
	holdWholeScopePool(t, client)

	go func() {
		time.Sleep(200 * time.Millisecond)
		client.Close()
	}()
	started := time.Now()
	_, err = client.ScopedConnection(context.Background(), 5*time.Second, "")
	elapsed := time.Since(started)

	var disconnect *glide.DisconnectError
	require.ErrorAs(t, err, &disconnect)
	assert.Less(t, elapsed, 2*time.Second, "waited %v past the close for a 5s deadline", elapsed)
}

func (suite *GlideTestSuite) TestScopeAcquireLazyMtlsParentFailsWithoutWaiting() {
	t := suite.T()
	// A lazily connected client with TLS material never dials, so there is
	// nothing for a scoped connection to inherit. Any certificate serves as the
	// material; read the committed glide-core fixture rather than utils/tls_crts/,
	// which exists only after a TLS server start.
	caCert, err := os.ReadFile(filepath.Join("..", "..", "glide-core", "src", "tls_reload", "test_data", "cert_a.pem"))
	require.NoError(t, err)

	cfg := tlsClientConfigFor(
		config.NewTlsConfiguration().WithRootCertificates(caCert),
		config.NodeAddress{Host: "127.0.0.1", Port: 1},
	).WithLazyConnect(true)
	client, err := glide.NewClient(cfg)
	require.NoError(t, err)
	defer client.Close()

	started := time.Now()
	_, err = client.ScopedConnection(context.Background(), 5*time.Second, "")
	elapsed := time.Since(started)

	// Go maps an Unspecified error type to a plain error, so the cause is
	// visible only in the message; what matters is that it is not a timeout.
	require.Error(t, err)
	var timeoutErr *glide.TimeoutError
	assert.False(t, errors.As(err, &timeoutErr), "a terminal cause must not surface as a timeout")
	assert.Contains(t, err.Error(), "certificate material")
	assert.Less(t, elapsed, 2*time.Second)
}

// A caller that stops waiting must not keep the slot the core later grants it.
func (suite *GlideTestSuite) TestScopeAcquireAbandonedByCallerReturnsItsSlot() {
	t := suite.T()
	suite.skipMode(t, false)
	client := suite.newScopeClient(t, false)
	defer client.Close()

	held := holdWholeScopePool(t, client)

	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	_, err := client.ScopedConnection(ctx, 5*time.Second, "")
	require.ErrorIs(t, err, context.DeadlineExceeded)

	// The abandoned acquire is still waiting in the core; freeing the pool lets
	// it win a slot, which the binding must then release on its behalf.
	for _, s := range held {
		s.Close()
	}

	refilled := make([]*glide.IsolatedScope, 0, scopePoolMaxTotal)
	defer func() {
		for _, s := range refilled {
			s.Close()
		}
	}()
	for i := 0; i < scopePoolMaxTotal; i++ {
		scope, err := client.ScopedConnection(context.Background(), 2*time.Second, "")
		require.NoError(t, err, "slot %d of %d unavailable after an abandoned acquire", i+1, scopePoolMaxTotal)
		refilled = append(refilled, scope)
	}
}

// A second Close of an ended borrow, after its connection was lent again,
// must leave the new borrow alone.
func (suite *GlideTestSuite) TestPoolStaleCloseLeavesTheNextBorrowAlone() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{MaxSize: 1, MinIdle: 1, AcquireTimeout: 10 * time.Second})
			defer pool.Close()
			waitForPoolReady(t, pool, 1)
			ctx := context.Background()

			idA, err := pool.Acquire(ctx)
			require.NoError(t, err)
			a, err := pool.GetClient(idA)
			require.NoError(t, err)
			a.Close()

			idB, err := pool.Acquire(ctx)
			require.NoError(t, err)
			b, err := pool.GetClient(idB)
			require.NoError(t, err)
			defer b.Close()

			a.Close()
			pool.Release(idA)

			_, err = pool.AcquireWithTimeout(ctx, 500*time.Millisecond)
			assert.Error(t, err, "a stale release freed the live borrow")
			_, err = b.Ping(ctx)
			assert.NoError(t, err)
		})
	}
}

// A released PooledClient, including through its embedded Client, fails
// instead of sending on a connection the pool has lent on.
func (suite *GlideTestSuite) TestPoolReleasedClientFailsWithClosingError() {
	t := suite.T()
	for _, tc := range scopeModes() {
		t.Run(tc.name, func(t *testing.T) {
			suite.skipMode(t, tc.cluster)
			pool := suite.newPool(t, tc.cluster, glide.PoolConfig{MaxSize: 1, MinIdle: 1, AcquireTimeout: 10 * time.Second})
			defer pool.Close()
			waitForPoolReady(t, pool, 1)
			ctx := context.Background()

			idA, err := pool.Acquire(ctx)
			require.NoError(t, err)
			a, err := pool.GetClient(idA)
			require.NoError(t, err)
			embedded := a.Client
			a.Close()

			idB, err := pool.Acquire(ctx)
			require.NoError(t, err)
			defer pool.Release(idB)

			var closing *glide.ClosingError
			_, err = a.Ping(ctx)
			assert.True(t, errors.As(err, &closing), "got %v", err)
			_, err = embedded.CustomCommand(ctx, []string{"CLIENT", "SETNAME", "stale-writer"})
			assert.True(t, errors.As(err, &closing), "got %v", err)
			_, err = pool.GetClient(idA)
			assert.True(t, errors.As(err, &closing), "got %v", err)
		})
	}
}

// An abandon-reclaimed borrow's client fails, also after the pool frees the
// connection's adapter (once a use-after-free).
func (suite *GlideTestSuite) TestPoolReclaimedClientFailsWithClosingError() {
	t := suite.T()
	suite.skipMode(t, false)
	pool := suite.newPool(t, false, glide.PoolConfig{
		MaxSize: 1, MinIdle: 1, AcquireTimeout: 10 * time.Second, AbandonTimeout: 300 * time.Millisecond,
	})
	defer pool.Close()
	waitForPoolReady(t, pool, 1)
	ctx := context.Background()

	id, err := pool.Acquire(ctx)
	require.NoError(t, err)
	held, err := pool.GetClient(id)
	require.NoError(t, err)
	defer held.Close()

	deadline := time.Now().Add(5 * time.Second)
	for pool.TotalCount() != 0 && time.Now().Before(deadline) {
		time.Sleep(50 * time.Millisecond)
	}
	require.Equal(t, 0, pool.TotalCount(), "the abandon monitor reclaimed the borrow")

	var closing *glide.ClosingError
	_, err = held.Ping(ctx)
	assert.True(t, errors.As(err, &closing), "got %v", err)

	// The next acquire drains the discard and frees the pool's adapter reference.
	next, err := pool.Acquire(ctx)
	require.NoError(t, err)
	pool.Release(next)
	_, err = held.Ping(ctx)
	assert.True(t, errors.As(err, &closing), "got %v", err)
}

// A command in flight when the pool closes fails instead of waiting forever:
// dropping the adapter cancels it without a callback.
func (suite *GlideTestSuite) TestPoolCloseFailsInFlightCommands() {
	t := suite.T()
	suite.skipMode(t, false)
	pool := suite.newPool(t, false, glide.PoolConfig{MaxSize: 1, MinIdle: 1, AcquireTimeout: 10 * time.Second})
	waitForPoolReady(t, pool, 1)

	id, err := pool.Acquire(context.Background())
	require.NoError(t, err)
	client, err := pool.GetClient(id)
	require.NoError(t, err)

	done := make(chan error, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
		defer cancel()
		_, err := client.BLPop(ctx, []string{"pool-close-inflight-" + strconv.FormatInt(id, 10)}, 0)
		done <- err
	}()
	time.Sleep(300 * time.Millisecond)
	pool.Close()

	select {
	case err := <-done:
		var closing *glide.ClosingError
		assert.True(t, errors.As(err, &closing), "got %v", err)
	case <-time.After(10 * time.Second):
		t.Fatal("the in-flight command never returned after pool.Close")
	}
}

// Ending a borrow while its BLPOP waits closes the connection, so the abandoned
// BLPOP can't take data pushed for the next borrower.
func (suite *GlideTestSuite) TestPoolReleaseWithBlockingCommandDoesNotTakeLaterData() {
	t := suite.T()
	suite.skipMode(t, false)
	pool := suite.newPool(t, false, glide.PoolConfig{MaxSize: 1, MinIdle: 1, AcquireTimeout: 10 * time.Second})
	defer pool.Close()
	waitForPoolReady(t, pool, 1)
	ctx := context.Background()
	observer := suite.defaultClient()
	key := "pool-release-blocking-" + strconv.FormatInt(time.Now().UnixNano(), 10)
	defer observer.Del(ctx, []string{key})

	// Read before BLPOP: a later CLIENT ID on the same connection queues behind it.
	clientID := func(c *glide.PooledClient) string {
		t.Helper()
		id, err := c.CustomCommand(ctx, []string{"CLIENT", "ID"})
		require.NoError(t, err)
		return fmt.Sprint(id)
	}
	clientLine := func(id string) (string, bool) {
		line, err := observer.CustomCommand(ctx, []string{"CLIENT", "LIST", "ID", id})
		return strings.TrimSpace(fmt.Sprint(line)), err == nil
	}
	waitForBlpop := func(id string) {
		t.Helper()
		require.Eventually(t, func() bool {
			line, ok := clientLine(id)
			return ok && strings.Contains(line, "cmd=blpop ")
		}, 10*time.Second, 50*time.Millisecond, "BLPOP never blocked")
	}

	idA, err := pool.Acquire(ctx)
	require.NoError(t, err)
	first, err := pool.GetClient(idA)
	require.NoError(t, err)
	firstID := clientID(first)
	abandoned := make(chan error, 1)
	go func() {
		_, err := first.BLPop(ctx, []string{key}, 0)
		abandoned <- err
	}()
	waitForBlpop(firstID)
	first.Close()
	// Checked before the next Acquire, which would also drop the old connection.
	require.Eventually(t, func() bool {
		line, ok := clientLine(firstID)
		return ok && line == ""
	}, 5*time.Second, 50*time.Millisecond, "the released client's connection is still open with BLPOP blocked")

	idB, err := pool.Acquire(ctx)
	require.NoError(t, err)
	second, err := pool.GetClient(idB)
	require.NoError(t, err)
	defer second.Close()
	secondID := clientID(second)
	reply := make(chan []string, 1)
	go func() {
		values, err := second.BLPop(ctx, []string{key}, 5*time.Second)
		assert.NoError(t, err)
		reply <- values
	}()
	waitForBlpop(secondID)
	_, err = observer.LPush(ctx, key, []string{"job-1"})
	require.NoError(t, err)

	select {
	case values := <-reply:
		assert.Equal(t, []string{key, "job-1"}, values)
	case <-time.After(10 * time.Second):
		t.Fatal("the second borrower's BLPOP never returned")
	}
	var closing *glide.ClosingError
	assert.True(t, errors.As(<-abandoned, &closing), "the abandoned BLPOP fails with ClosingError")
}
