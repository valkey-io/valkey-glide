// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"strings"
	"sync"
	"time"

	"github.com/stretchr/testify/require"
	glide "github.com/valkey-io/valkey-glide/go/v2"
	"github.com/valkey-io/valkey-glide/go/v2/config"
)

// startUnixSocketServer starts a standalone server that listens only on a Unix domain socket
// (`--port 0`), so a connected client must be using it. It returns the socket path and the
// cluster folder to pass to stopDedicatedValkeyServer.
func startUnixSocketServer(suite *GlideTestSuite) (string, string) {
	output := runClusterManager(suite, []string{"start", "--unix-socket", "-r", "0"}, false)
	clusterFolder := extractClusterFolder(suite, output)
	for _, line := range strings.Split(output, "\n") {
		if socketPath, found := strings.CutPrefix(line, "UNIX_SOCKETS="); found {
			return strings.TrimSpace(socketPath), clusterFolder
		}
	}
	stopDedicatedValkeyServer(suite, clusterFolder)
	suite.T().Fatal("cluster_manager.py printed no UNIX_SOCKETS line")
	return "", ""
}

func unixSocketClientConfig(socketPath string) *config.ClientConfiguration {
	return plaintextClientConfigFor(config.NodeAddress{UnixSocketPath: socketPath})
}

// assertUsesUnixSocket checks CLIENT INFO for the `U` (Unix socket) flag and returns its fields.
func assertUsesUnixSocket(suite *GlideTestSuite, client *glide.Client) map[string]string {
	info, err := client.CustomCommand(context.Background(), []string{"CLIENT", "INFO"})
	require.NoError(suite.T(), err)
	entries := parseClientListEntries(info.(string))
	require.Len(suite.T(), entries, 1, info)
	for _, fields := range entries {
		require.Contains(suite.T(), fields["flags"], "U", "expected a Unix socket client, got: %s", info)
		return fields
	}
	return nil
}

func (suite *GlideTestSuite) TestUnixSocket_ConnectSetGet() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	client, err := glide.NewClient(unixSocketClientConfig(socketPath).WithDatabaseId(2))
	require.NoError(suite.T(), err)
	defer client.Close()

	ctx := context.Background()
	_, err = client.Set(ctx, "uds-key", "uds-value")
	require.NoError(suite.T(), err)
	value, err := client.Get(ctx, "uds-key")
	require.NoError(suite.T(), err)
	suite.Equal("uds-value", value.Value())
	suite.Equal("2", assertUsesUnixSocket(suite, client)["db"])
}

func (suite *GlideTestSuite) TestUnixSocket_ClientPool() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	ctx := context.Background()
	pool, err := glide.NewClientPool(unixSocketClientConfig(socketPath), glide.DefaultPoolConfig())
	require.NoError(suite.T(), err)
	defer pool.Close()
	clientID, err := pool.Acquire(ctx)
	require.NoError(suite.T(), err)
	pooled, err := pool.GetClient(clientID)
	require.NoError(suite.T(), err)
	_, err = pooled.Set(ctx, "uds-pool-key", "pooled")
	require.NoError(suite.T(), err)
	assertUsesUnixSocket(suite, pooled.Client)
	pool.Release(clientID)
}

func (suite *GlideTestSuite) TestUnixSocket_ScopedConnection() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	ctx := context.Background()
	client, err := glide.NewClient(unixSocketClientConfig(socketPath))
	require.NoError(suite.T(), err)
	defer client.Close()
	scope, err := client.ScopedConnection(ctx, 5*time.Second, "")
	require.NoError(suite.T(), err)
	defer scope.Close()
	_, err = scope.Set(ctx, "uds-scope-key", "scoped")
	require.NoError(suite.T(), err)
	value, err := scope.Get(ctx, "uds-scope-key")
	require.NoError(suite.T(), err)
	suite.Equal("scoped", value)
}

func (suite *GlideTestSuite) TestUnixSocket_Monitor() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	var mu sync.Mutex
	var received []glide.MonitorLine
	monitor, err := glide.NewMonitorClient(unixSocketClientConfig(socketPath), func(line glide.MonitorLine) {
		mu.Lock()
		defer mu.Unlock()
		received = append(received, line)
	})
	require.NoError(suite.T(), err)
	defer monitor.Close()

	client, err := glide.NewClient(unixSocketClientConfig(socketPath))
	require.NoError(suite.T(), err)
	defer client.Close()
	_, err = client.Set(context.Background(), "uds-monitor-key", "value")
	require.NoError(suite.T(), err)

	expectedAddr := "unix:" + socketPath
	require.Eventually(suite.T(), func() bool {
		mu.Lock()
		defer mu.Unlock()
		for _, line := range received {
			if strings.EqualFold(line.Command, "SET") && line.ClientAddr == expectedAddr {
				return true
			}
		}
		return false
	}, 15*time.Second, 10*time.Millisecond, "SET over the socket not seen by MONITOR")
}
