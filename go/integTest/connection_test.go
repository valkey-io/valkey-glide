// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	glide "github.com/valkey-io/valkey-glide/go/v2"
	"github.com/valkey-io/valkey-glide/go/v2/config"
	"github.com/valkey-io/valkey-glide/go/v2/interfaces"
)

func startDedicatedValkeyServer(suite *GlideTestSuite, clusterMode bool) (string, error) {
	return startDedicatedValkeyServerWithReplicas(suite, clusterMode, 0)
}

// Starts a server outside the suite's shared fixtures. That server never speaks TLS, so a test that
// talks to it cannot pass when the suite runs with TLS, and is skipped instead.
//
// The skip here only works for a test that calls this from its own method body. Skipping from inside a
// subtest goroutine acts on the parent test and Go reports that as a failure, so a caller that reaches
// this from within a subtest has to guard at the top of its own method instead.
func startDedicatedValkeyServerWithReplicas(
	suite *GlideTestSuite,
	clusterMode bool,
	replicaCount int,
) (string, error) {
	skipIfTlsEnabled(suite)

	args := []string{}
	args = append(args, "start")
	if clusterMode {
		args = append(args, "--cluster-mode")
	}

	args = append(args, fmt.Sprintf("-r %d", replicaCount))

	output := runClusterManager(suite, args, false)

	return output, nil
}

func stopDedicatedValkeyServer(suite *GlideTestSuite, clusterFolder string) {
	args := []string{}
	args = append(args, "stop", "--cluster-folder", clusterFolder)

	runClusterManager(suite, args, false)
}

func createDedicatedClient(
	addresses []config.NodeAddress,
	clusterMode bool,
	lazyConnect bool,
) (interfaces.BaseClientCommands, error) {
	if clusterMode {
		return glide.NewClusterClient(
			plaintextClusterClientConfigFor(addresses...).WithLazyConnect(lazyConnect),
		)
	}

	return glide.NewClient(plaintextClientConfigFor(addresses...).WithLazyConnect(lazyConnect))
}

// createDedicatedClientWithTcpNoDelay is createDedicatedClient with TCP_NODELAY set explicitly.
func createDedicatedClientWithTcpNoDelay(
	addresses []config.NodeAddress,
	clusterMode bool,
	tcpNoDelay bool,
) (interfaces.BaseClientCommands, error) {
	if clusterMode {
		return glide.NewClusterClient(
			plaintextClusterClientConfigFor(addresses...).WithAdvancedConfiguration(
				advancedClusterClientConfigWithoutTls().WithTcpNoDelay(tcpNoDelay),
			),
		)
	}

	return glide.NewClient(
		plaintextClientConfigFor(addresses...).WithAdvancedConfiguration(
			advancedClientConfigWithoutTls().WithTcpNoDelay(tcpNoDelay),
		),
	)
}

// getClientListOutputCount parses CLIENT LIST output and returns the number of clients
func getClientListOutputCount(output interface{}) int {
	if output == nil {
		return 0
	}

	text := output.(string)

	if text = strings.TrimSpace(text); text == "" {
		return 0
	}

	return len(strings.Split(text, "\n"))
}

// getClientCount returns the number of connected clients
func getClientCount(ctx context.Context, client interfaces.BaseClientCommands) (int, error) {
	if clusterClient, ok := client.(interfaces.GlideClusterClientCommands); ok {
		// For cluster client, execute CLIENT LIST on all nodes
		result, err := clusterClient.CustomCommandWithRoute(ctx, []string{"CLIENT", "LIST"}, config.AllNodes)
		if err != nil {
			return 0, err
		}

		// Result will be a map with node addresses as keys and CLIENT LIST output as values
		totalCount := 0
		for _, nodeOutput := range result.MultiValue() {
			totalCount += getClientListOutputCount(nodeOutput)
		}
		return totalCount, nil
	}

	// For standalone client, execute CLIENT LIST directly
	glideClient := client.(interfaces.GlideClientCommands)
	result, err := glideClient.CustomCommand(ctx, []string{"CLIENT", "LIST"})
	if err != nil {
		return 0, err
	}
	return getClientListOutputCount(result), nil
}

// getExpectedNewConnections returns the expected number of new connections when a lazy client is initialized
func getExpectedNewConnections(ctx context.Context, client interfaces.BaseClientCommands) (int, error) {
	if clusterClient, ok := client.(interfaces.GlideClusterClientCommands); ok {
		// For cluster, get node count and multiply by 2 (2 connections per node)
		result, err := clusterClient.CustomCommand(ctx, []string{"CLUSTER", "NODES"})
		if err != nil {
			return 0, err
		}

		nodesInfo := result.SingleValue().(string)

		if nodesInfo = strings.TrimSpace(nodesInfo); nodesInfo == "" {
			return 0, nil
		}

		return len(strings.Split(nodesInfo, "\n")) * 2, nil
	}

	// For standalone, always expect 1 new connection
	return 1, nil
}

func (suite *GlideTestSuite) TestStandaloneConnect() {
	client, err := glide.NewClient(suite.defaultClientConfig())

	suite.NoError(err)
	assert.NotNil(suite.T(), client)

	client.Close()
}

func (suite *GlideTestSuite) TestClusterConnect() {
	client, err := glide.NewClusterClient(clusterClientConfigFor(suite.clusterHosts...))

	suite.NoError(err)
	assert.NotNil(suite.T(), client)

	client.Close()
}

func (suite *GlideTestSuite) TestClusterConnect_singlePort() {
	client, err := glide.NewClusterClient(suite.defaultClusterClientConfig())

	suite.NoError(err)
	assert.NotNil(suite.T(), client)

	client.Close()
}

func (suite *GlideTestSuite) TestConnectWithInvalidAddress() {
	clientConfig := clientConfigFor(config.NodeAddress{Host: "invalid-host"})
	client, err := glide.NewClient(clientConfig)

	suite.Nil(client)
	suite.Error(err)
	var connErr *glide.ConnectionError
	suite.ErrorAs(err, &connErr)
}

func (suite *GlideTestSuite) TestConnectionTimeout() {
	suite.runWithTimeoutClients(func(client interfaces.BaseClientCommands) {
		backoffStrategy := config.NewBackoffStrategy(2, 100, 1)
		_, clusterMode := client.(interfaces.GlideClusterClientCommands)

		// Runnable for long-running DEBUG SLEEP command
		debugSleepTask := func() {
			defer func() {
				if r := recover(); r != nil {
					suite.T().Errorf("Recovered in debugSleepTask: %v", r)
				}
			}()
			if clusterClient, ok := client.(interfaces.GlideClusterClientCommands); ok {
				_, err := clusterClient.CustomCommandWithRoute(
					context.Background(),
					[]string{"DEBUG", "sleep", "7"},
					config.AllNodes,
				)
				if err != nil {
					suite.T().Errorf("Error during DEBUG SLEEP command: %v", err)
				}
			} else if glideClient, ok := client.(interfaces.GlideClientCommands); ok {
				_, err := glideClient.CustomCommand(context.Background(), []string{"DEBUG", "sleep", "7"})
				if err != nil {
					suite.T().Errorf("Error during DEBUG SLEEP command: %v", err)
				}
			}
		}

		// Runnable for testing connection failure due to timeout
		failToConnectTask := func() {
			defer func() {
				if r := recover(); r != nil {
					suite.T().Errorf("Recovered in failToConnectTask: %v", r)
				}
			}()
			time.Sleep(1 * time.Second) // Wait to ensure the debug sleep command is running
			var err error
			if clusterMode {
				_, err = suite.createConnectionTimeoutClusterClient(10*time.Millisecond, 250*time.Millisecond)
			} else {
				_, err = suite.createConnectionTimeoutClient(10*time.Millisecond, 250*time.Millisecond, backoffStrategy)
			}
			assert.Error(suite.T(), err)
			assert.True(suite.T(), strings.Contains(err.Error(), "timed out"))
		}

		// Runnable for testing successful connection
		connectToClientTask := func() {
			defer func() {
				if r := recover(); r != nil {
					suite.T().Errorf("Recovered in connectToClientTask: %v", r)
				}
			}()
			time.Sleep(1 * time.Second) // Wait to ensure the debug sleep command is running
			var timeoutClient interfaces.BaseClientCommands
			var err error
			if clusterMode {
				timeoutClient, err = suite.createConnectionTimeoutClusterClient(10*time.Second, 250*time.Millisecond)
			} else {
				timeoutClient, err = suite.createConnectionTimeoutClient(10*time.Second, 250*time.Millisecond, backoffStrategy)
			}
			assert.NoError(suite.T(), err)
			if timeoutClient != nil {
				defer timeoutClient.Close()
				result, err := timeoutClient.Set(context.Background(), "key", "value")
				assert.NoError(suite.T(), err)
				assert.Equal(suite.T(), "OK", result)
			}
		}

		// Execute all tasks concurrently
		var wg sync.WaitGroup
		wg.Add(3)
		go func() {
			defer wg.Done()
			debugSleepTask()
		}()
		go func() {
			defer wg.Done()
			failToConnectTask()
		}()
		go func() {
			defer wg.Done()
			connectToClientTask()
		}()
		wg.Wait()

		// Clean up the main client
		if client != nil {
			client.Close()
		}
	})
}

func (suite *GlideTestSuite) TestLazyConnectionEstablishesOnFirstCommand() {
	// Needs a dedicated plaintext server, and reaches for it inside a subtest, so it guards here.
	skipIfTlsEnabled(suite)

	// Run test for both standalone and cluster modes
	suite.runWithTimeoutClients(func(client interfaces.BaseClientCommands) {
		ctx := context.Background()
		_, isCluster := client.(interfaces.GlideClusterClientCommands)

		// Create a monitoring client (eagerly connected)
		output, err := startDedicatedValkeyServer(suite, isCluster)
		suite.NoError(err)
		clusterFolder := extractClusterFolder(suite, output)
		addresses := extractAddresses(suite, output)
		defer stopDedicatedValkeyServer(suite, clusterFolder)
		monitoringClient, err := createDedicatedClient(addresses, isCluster, false)
		suite.NoError(err)
		defer monitoringClient.Close()

		// Get initial client count
		clientsBeforeLazyInit, err := getClientCount(ctx, monitoringClient)
		suite.NoError(err)

		// Create the "lazy" client
		lazyClient, err := createDedicatedClient(addresses, isCluster, true)
		suite.NoError(err)
		defer lazyClient.Close()

		// Check count (should not change)
		clientsAfterLazyInit, err := getClientCount(ctx, monitoringClient)
		suite.NoError(err)
		suite.Equal(clientsBeforeLazyInit, clientsAfterLazyInit,
			"Lazy client should not connect before the first command")

		// Send the first command using the lazy client
		assertConnected(suite.T(), lazyClient)

		// Check client count after the first command
		clientsAfterFirstCommand, err := getClientCount(ctx, monitoringClient)
		suite.NoError(err)

		expectedNewConnections, err := getExpectedNewConnections(ctx, monitoringClient)
		suite.NoError(err)

		suite.Equal(clientsBeforeLazyInit+expectedNewConnections, clientsAfterFirstCommand,
			"Lazy client should establish expected number of new connections after the first command")
	})
}

func (suite *GlideTestSuite) TestTcpNoDelayConfiguration() {
	// Needs a dedicated plaintext server, and reaches for it inside a subtest, so it guards here.
	skipIfTlsEnabled(suite)

	// Test TCP_NODELAY configuration for both standalone and cluster modes
	suite.runWithTimeoutClients(func(client interfaces.BaseClientCommands) {
		_, isCluster := client.(interfaces.GlideClusterClientCommands)

		// Start a dedicated server
		output, err := startDedicatedValkeyServer(suite, isCluster)
		suite.NoError(err)
		clusterFolder := extractClusterFolder(suite, output)
		addresses := extractAddresses(suite, output)
		defer stopDedicatedValkeyServer(suite, clusterFolder)

		// Test with TCP_NODELAY enabled (true)
		clientWithTcpNoDelayTrue, err := createDedicatedClientWithTcpNoDelay(addresses, isCluster, true)
		suite.NoError(err)
		defer clientWithTcpNoDelayTrue.Close()

		// Verify client can connect and execute commands
		assertConnected(suite.T(), clientWithTcpNoDelayTrue)

		// Test with TCP_NODELAY disabled (false)
		clientWithTcpNoDelayFalse, err := createDedicatedClientWithTcpNoDelay(addresses, isCluster, false)
		suite.NoError(err)
		defer clientWithTcpNoDelayFalse.Close()

		// Verify client can connect and execute commands
		assertConnected(suite.T(), clientWithTcpNoDelayFalse)

		// Test with TCP_NODELAY not set (default behavior)
		clientWithDefaultTcpNoDelay, err := createDedicatedClient(addresses, isCluster, false)
		suite.NoError(err)
		defer clientWithDefaultTcpNoDelay.Close()

		// Verify client can connect and execute commands
		assertConnected(suite.T(), clientWithDefaultTcpNoDelay)
	})
}

// TestConnectWithIPv4AddressSucceeds_Standalone tests non-TLS connection with IPv4 address
func (suite *GlideTestSuite) TestConnectWithIPv4AddressSucceeds_Standalone() {
	// See 'tls_test.go' for corresponding TLS-enabled test.
	skipIfTlsEnabled(suite)

	address := config.NodeAddress{
		Host: IPAddressV4,
		Port: suite.standaloneHosts[0].Port,
	}

	client, err := glide.NewClient(plaintextClientConfigFor(address))
	require.NoError(suite.T(), err)
	defer client.Close()

	assertConnected(suite.T(), client)
}

// TestConnectWithIPv4AddressSucceeds_Cluster tests non-TLS connection with IPv4 address
func (suite *GlideTestSuite) TestConnectWithIPv4AddressSucceeds_Cluster() {
	// See 'tls_test.go' for corresponding TLS-enabled test.
	skipIfTlsEnabled(suite)

	address := config.NodeAddress{
		Host: IPAddressV4,
		Port: suite.clusterHosts[0].Port,
	}

	client, err := glide.NewClusterClient(plaintextClusterClientConfigFor(address))
	require.NoError(suite.T(), err)
	defer client.Close()

	assertConnected(suite.T(), client)
}

func (suite *GlideTestSuite) TestConnectWithIPv6AddressSucceeds_Standalone() {
	// See 'tls_test.go' for corresponding TLS-enabled test.
	skipIfTlsEnabled(suite)

	address := config.NodeAddress{
		Host: IPAddressV6,
		Port: suite.standaloneHosts[0].Port,
	}

	client, err := glide.NewClient(plaintextClientConfigFor(address))
	require.NoError(suite.T(), err)
	defer client.Close()

	assertConnected(suite.T(), client)
}

func (suite *GlideTestSuite) TestConnectWithIPv6AddressSucceeds_Cluster() {
	// See 'tls_test.go' for corresponding TLS-enabled test.
	skipIfTlsEnabled(suite)

	address := config.NodeAddress{
		Host: IPAddressV6,
		Port: suite.clusterHosts[0].Port,
	}

	client, err := glide.NewClusterClient(plaintextClusterClientConfigFor(address))
	require.NoError(suite.T(), err)
	defer client.Close()

	assertConnected(suite.T(), client)
}

func (suite *GlideTestSuite) TestInflightRequestsLimit_Standalone() {
	inflightLimit := uint32(5)
	clientConfig := suite.defaultClientConfig().
		WithInflightRequestsLimit(inflightLimit)

	client, err := glide.NewClient(clientConfig)
	require.NoError(suite.T(), err)
	defer client.Close()

	keyName := "nonexistkeylist-standalone-" + suite.T().Name()

	// Send inflightLimit + 1 blocking requests
	errCh := make(chan error, inflightLimit+1)
	for i := uint32(0); i <= inflightLimit; i++ {
		go func() {
			_, e := client.BLPop(context.Background(), []string{keyName}, 0)
			if e != nil {
				errCh <- e
			}
		}()
	}

	// At least one request should fail with an error about maximum inflight requests
	select {
	case e := <-errCh:
		assert.Contains(suite.T(), e.Error(), "maximum inflight requests")
	case <-time.After(5 * time.Second):
		suite.T().Fatal("Timed out waiting for inflight limit rejection")
	}

	// Cleanup: push values to unblock pending requests
	cleanupClient, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(suite.T(), err)
	defer cleanupClient.Close()
	for i := uint32(0); i < inflightLimit; i++ {
		_, err := cleanupClient.LPush(context.Background(), keyName, []string{"val"})
		require.NoError(suite.T(), err)
	}
}

func (suite *GlideTestSuite) TestInflightRequestsLimit_Cluster() {
	inflightLimit := uint32(5)
	clientConfig := suite.defaultClusterClientConfig().
		WithInflightRequestsLimit(inflightLimit)

	client, err := glide.NewClusterClient(clientConfig)
	require.NoError(suite.T(), err)
	defer client.Close()

	keyName := "nonexistkeylist-cluster-" + suite.T().Name()

	// Send inflightLimit + 1 blocking requests
	errCh := make(chan error, inflightLimit+1)
	for i := uint32(0); i <= inflightLimit; i++ {
		go func() {
			_, e := client.BLPop(context.Background(), []string{keyName}, 0)
			if e != nil {
				errCh <- e
			}
		}()
	}

	// At least one request should fail with an error about maximum inflight requests
	select {
	case e := <-errCh:
		assert.Contains(suite.T(), e.Error(), "maximum inflight requests")
	case <-time.After(5 * time.Second):
		suite.T().Fatal("Timed out waiting for inflight limit rejection")
	}

	// Cleanup: push values to unblock pending requests
	cleanupClient, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
	require.NoError(suite.T(), err)
	defer cleanupClient.Close()
	for i := uint32(0); i < inflightLimit; i++ {
		_, err := cleanupClient.LPush(context.Background(), keyName, []string{"val"})
		require.NoError(suite.T(), err)
	}
}

// The server closing every connection while commands are in flight must not end the process. A
// write to a connection the server has closed raises SIGPIPE on the writing thread, and Go lets the
// default action end the program when that thread is not one the Go runtime created. The test
// process dying with "signal: broken pipe" (exit status 141) is the failure this guards against.
func (suite *GlideTestSuite) TestServerClosesConnectionsUnderLoad() {
	standalone, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(suite.T(), err)
	defer standalone.Close()
	cluster, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
	require.NoError(suite.T(), err)
	defer cluster.Close()
	// CLIENT KILL skips the connection it arrives on, so another client sends it.
	standaloneKiller, err := glide.NewClient(suite.defaultClientConfig())
	require.NoError(suite.T(), err)
	defer standaloneKiller.Close()
	clusterKiller, err := glide.NewClusterClient(suite.defaultClusterClientConfig())
	require.NoError(suite.T(), err)
	defer clusterKiller.Close()

	suite.runWithClients([]interfaces.BaseClientCommands{standalone, cluster}, func(client interfaces.BaseClientCommands) {
		ctx := context.Background()
		keys := make([]string, 64)
		for i := range keys {
			keys[i] = fmt.Sprintf("server-closes-%d-%d", time.Now().UnixNano(), i)
			suite.verifyOK(client.Set(ctx, keys[i], keys[i]))
		}
		killAll := func() {
			args := []string{"CLIENT", "KILL", "TYPE", "NORMAL"}
			switch client.(type) {
			case *glide.ClusterClient:
				_, err := clusterKiller.CustomCommandWithRoute(ctx, args, config.AllNodes)
				assert.NoError(suite.T(), err)
			case *glide.Client:
				_, err := standaloneKiller.CustomCommand(ctx, args)
				assert.NoError(suite.T(), err)
			}
		}
		// A write lands on a closed connection in most rounds, not all: several rounds make the
		// failure, when present, all but certain.
		const rounds, workers = 5, 32
		for round := 0; round < rounds; round++ {
			var served atomic.Int64
			stop := make(chan struct{})
			var wg sync.WaitGroup
			for w := 0; w < workers; w++ {
				wg.Add(1)
				go func(w int) {
					defer wg.Done()
					for i := w; ; i++ {
						select {
						case <-stop:
							return
						default:
						}
						if _, err := client.Get(ctx, keys[i%len(keys)]); err == nil {
							served.Add(1)
						}
					}
				}(w)
			}
			time.Sleep(200 * time.Millisecond)
			killAll()
			time.Sleep(300 * time.Millisecond)
			close(stop)
			wg.Wait()
			assert.Positive(suite.T(), served.Load(), "round %d served no command", round)

			// the client reconnects and serves every key again
			assert.Eventually(suite.T(), func() bool {
				for _, key := range keys {
					value, err := client.Get(ctx, key)
					if err != nil || value.Value() != key {
						return false
					}
				}
				return true
			}, 10*time.Second, 50*time.Millisecond, "round %d did not recover", round)
		}
	})
}
