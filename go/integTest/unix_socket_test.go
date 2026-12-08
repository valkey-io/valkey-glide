// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"strings"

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

func (suite *GlideTestSuite) TestUnixSocket_ConnectSetGet() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	client, err := glide.NewClient(unixSocketClientConfig(socketPath))
	require.NoError(suite.T(), err)
	defer client.Close()

	ctx := context.Background()
	_, err = client.Set(ctx, "uds-key", "uds-value")
	require.NoError(suite.T(), err)
	value, err := client.Get(ctx, "uds-key")
	require.NoError(suite.T(), err)
	suite.Equal("uds-value", value.Value())

	info, err := client.CustomCommand(ctx, []string{"CLIENT", "INFO"})
	require.NoError(suite.T(), err)
	entries := parseClientListEntries(info.(string))
	require.Len(suite.T(), entries, 1, info)
	for _, fields := range entries {
		require.Contains(suite.T(), fields["flags"], "U", "expected a Unix socket client, got: %s", info)
	}
}

func (suite *GlideTestSuite) TestUnixSocket_Monitor() {
	socketPath, clusterFolder := startUnixSocketServer(suite)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	client, err := glide.NewClient(unixSocketClientConfig(socketPath))
	require.NoError(suite.T(), err)
	defer client.Close()

	line := suite.assertMonitorReceivesSet(unixSocketClientConfig(socketPath), client)
	suite.Equal("unix:"+socketPath, line.ClientAddr)
}
