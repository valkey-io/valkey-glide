// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
	"fmt"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/valkey-io/valkey-glide/go/v2/config"
	"github.com/valkey-io/valkey-glide/go/v2/internal/protobuf"
	"github.com/valkey-io/valkey-glide/go/v2/models"
	"google.golang.org/protobuf/proto"
)

func ExampleNewClient() {
	clientConf := config.NewClientConfiguration().
		WithAddress(&getStandaloneAddresses()[0]).
		WithUseTLS(false).
		WithReconnectStrategy(config.NewBackoffStrategy(5, 1000, 2)).
		WithDatabaseId(1).
		WithSubscriptionConfig(
			config.NewStandaloneSubscriptionConfig().
				WithSubscription(config.PatternChannelMode, "news.*").
				WithCallback(func(message *models.PubSubMessage, ctx any) {
					fmt.Printf("Received message on '%s': %s", message.Channel, message.Message)
				}, nil),
		)
	client, err := NewClient(clientConf)
	if err != nil {
		fmt.Println("Failed to create a client and connect: ", err)
	}
	fmt.Printf("Client created and connected: %T", client)

	// Output:
	// Client created and connected: *glide.Client
}

func ExampleNewClusterClient() {
	clientConf := config.NewClusterClientConfiguration().
		WithAddress(&getClusterAddresses()[0]).
		WithRequestTimeout(5 * time.Second).
		WithUseTLS(false).
		WithSubscriptionConfig(
			config.NewClusterSubscriptionConfig().
				WithSubscription(config.PatternClusterChannelMode, "news.*").
				WithCallback(func(message *models.PubSubMessage, ctx any) {
					fmt.Printf("Received message on '%s': %s", message.Channel, message.Message)
				}, nil),
		)
	client, err := NewClusterClient(clientConf)
	if err != nil {
		fmt.Println("Failed to create a client and connect: ", err)
	}
	fmt.Printf("Client created and connected: %T", client)

	// Output:
	// Client created and connected: *glide.ClusterClient
}

func ExampleNewClusterClient_withDatabaseId() {
	// This WithDatabaseId for cluster requires Valkey 9.0+
	clientConf := config.NewClusterClientConfiguration().
		WithAddress(&getClusterAddresses()[0]).
		WithRequestTimeout(5 * time.Second).
		WithUseTLS(false).
		WithDatabaseId(1).
		WithSubscriptionConfig(
			config.NewClusterSubscriptionConfig().
				WithSubscription(config.PatternClusterChannelMode, "news.*").
				WithCallback(func(message *models.PubSubMessage, ctx any) {
					fmt.Printf("Received message on '%s': %s", message.Channel, message.Message)
				}, nil),
		)
	client, err := NewClusterClient(clientConf)
	if err != nil {
		fmt.Println("Failed to create a client and connect: ", err)
	}
	fmt.Printf("Client created and connected: %T", client)

	// Output:
	// Client created and connected: *glide.ClusterClient
}

func TestConnectionRequest_UnixSocketAddressesAccepted(t *testing.T) {
	cfg := config.NewClientConfiguration().
		WithAddress(&config.NodeAddress{UnixSocketPath: "/run/valkey/primary.sock"}).
		WithAddress(&config.NodeAddress{UnixSocketPath: "/run/valkey/replica.sock"})

	request, err := connectionRequest(cfg)

	require.NoError(t, err)
	assert.Equal(t, []*protobuf.NodeAddress{
		{UnixSocketPath: proto.String("/run/valkey/primary.sock")},
		{UnixSocketPath: proto.String("/run/valkey/replica.sock")},
	}, request.Addresses)
}

// The Unix socket rejection tests below need no server: each entry point fails before it connects.

func TestNewClient_UnixSocketRejectedWithTCPAddresses(t *testing.T) {
	socket := &config.NodeAddress{UnixSocketPath: "/run/valkey/valkey.sock"}
	tcp := &config.NodeAddress{Host: "localhost", Port: 6379}
	// TLS is also set, so this pins that the mixed-address check runs before the TLS check, as in the core.

	tests := []struct {
		name string
		cfg  *config.ClientConfiguration
	}{
		{"socket first", config.NewClientConfiguration().WithAddress(socket).WithAddress(tcp).WithUseTLS(true)},
		{"tcp first", config.NewClientConfiguration().WithAddress(tcp).WithAddress(socket).WithUseTLS(true)},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			_, err := NewClient(test.cfg)

			var configErr *ConfigurationError
			require.ErrorAs(t, err, &configErr)
			assert.EqualError(t, err, "Unix domain socket addresses cannot be combined with TCP addresses")
		})
	}
}

func TestStandaloneEntryPoints_UnixSocketRejectedWithTLS(t *testing.T) {
	cfg := config.NewClientConfiguration().
		WithAddress(&config.NodeAddress{UnixSocketPath: "/run/valkey/valkey.sock"}).
		WithUseTLS(true)

	entryPoints := map[string]func() error{
		"NewClient":        func() error { _, err := NewClient(cfg); return err },
		"NewClientPool":    func() error { _, err := NewClientPool(cfg, PoolConfig{MaxSize: 1}); return err },
		"NewMonitorClient": func() error { _, err := NewMonitorClient(cfg, nil); return err },
		"ScopedConnection": func() error { _, err := (&Client{clientConfig: cfg}).getConnectionRequest(); return err },
	}

	for name, create := range entryPoints {
		t.Run(name, func(t *testing.T) {
			err := create()

			var configErr *ConfigurationError
			require.ErrorAs(t, err, &configErr)
			assert.EqualError(t, err, "TLS is not supported over Unix domain sockets")
		})
	}
}

func TestClusterEntryPoints_UnixSocketRejected(t *testing.T) {
	// The TCP address also makes the list mixed, so this pins that the cluster check runs first, as in the core.
	cfg := config.NewClusterClientConfiguration().
		WithAddress(&config.NodeAddress{UnixSocketPath: "/run/valkey/valkey.sock"}).
		WithAddress(&config.NodeAddress{Host: "localhost", Port: 6379})

	entryPoints := map[string]func() error{
		"NewClusterClient":     func() error { _, err := NewClusterClient(cfg); return err },
		"NewClusterClientPool": func() error { _, err := NewClusterClientPool(cfg, PoolConfig{MaxSize: 1}); return err },
		"ScopedConnection":     func() error { _, err := (&ClusterClient{clientConfig: cfg}).getConnectionRequest(); return err },
	}

	for name, create := range entryPoints {
		t.Run(name, func(t *testing.T) {
			err := create()

			var configErr *ConfigurationError
			require.ErrorAs(t, err, &configErr)
			assert.EqualError(t, err, "Unix domain socket addresses are not supported in cluster mode")
		})
	}
}
