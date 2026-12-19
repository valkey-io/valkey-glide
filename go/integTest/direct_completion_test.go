// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"errors"
	"time"

	glide "github.com/valkey-io/valkey-glide/go/v2"
	"github.com/valkey-io/valkey-glide/go/v2/config"
	"github.com/valkey-io/valkey-glide/go/v2/interfaces"
)

// directCompletionClients returns a standalone and a cluster client with direct completion on.
func (suite *GlideTestSuite) directCompletionClients(requestTimeout time.Duration) []interfaces.BaseClientCommands {
	standalone, err := suite.client(
		suite.defaultClientConfig().WithDirectCompletion(true).WithRequestTimeout(requestTimeout))
	suite.Require().NoError(err)
	cluster, err := suite.clusterClient(
		suite.defaultClusterClientConfig().WithDirectCompletion(true).WithRequestTimeout(requestTimeout))
	suite.Require().NoError(err)
	return []interfaces.BaseClientCommands{standalone, cluster}
}

func (suite *GlideTestSuite) TestDirectCompletion_Commands() {
	ctx := context.Background()
	for _, client := range suite.directCompletionClients(2 * time.Second) {
		keys := []string{"{dc1}direct-completion", "{dc2}direct-completion", "{dc3}direct-completion"}
		for i, key := range keys {
			result, err := client.Set(ctx, key, string(rune('a'+i)))
			suite.Require().NoError(err)
			suite.Equal("OK", result)
		}
		value, err := client.Get(ctx, keys[1])
		suite.Require().NoError(err)
		suite.Equal("b", value.Value())

		// Cross-slot in cluster mode: one part per slot, answered in key order.
		values, err := client.MGet(ctx, append(keys, "{dc4}direct-completion-missing"))
		suite.Require().NoError(err)
		suite.Require().Len(values, 4)
		suite.Equal("a", values[0].Value())
		suite.Equal("b", values[1].Value())
		suite.Equal("c", values[2].Value())
		suite.True(values[3].IsNil())

		deleted, err := client.Del(ctx, keys)
		suite.Require().NoError(err)
		suite.Equal(int64(3), deleted)

		// A server error reply is the command's error, and the connection stays usable.
		_, err = client.LPush(ctx, "{dc1}direct-completion-list", []string{"x"})
		suite.Require().NoError(err)
		_, err = client.Get(ctx, "{dc1}direct-completion-list")
		suite.Require().Error(err)
		suite.Contains(err.Error(), "WRONGTYPE")
		_, err = client.Del(ctx, []string{"{dc1}direct-completion-list"})
		suite.Require().NoError(err)
	}
}

func (suite *GlideTestSuite) TestDirectCompletion_RequestTimeout() {
	ctx := context.Background()
	for _, client := range suite.directCompletionClients(200 * time.Millisecond) {
		_, err := client.Set(ctx, "{dc1}direct-completion-timeout", "v")
		suite.Require().NoError(err)
		pause := []string{"CLIENT", "PAUSE", "1500", "ALL"}
		switch c := client.(type) {
		case *glide.Client:
			_, err = c.CustomCommand(ctx, pause)
		case *glide.ClusterClient:
			_, err = c.CustomCommandWithRoute(ctx, pause, config.AllPrimaries)
		}
		suite.Require().NoError(err)

		start := time.Now()
		_, err = client.Get(ctx, "{dc1}direct-completion-timeout")
		elapsed := time.Since(start)
		var timeoutErr *glide.TimeoutError
		suite.Require().True(errors.As(err, &timeoutErr), "expected a timeout, got %v", err)
		suite.Less(elapsed, time.Second, "the request timeout did not bound the request")

		time.Sleep(1600 * time.Millisecond)
		value, err := client.Get(ctx, "{dc1}direct-completion-timeout")
		suite.Require().NoError(err)
		suite.Equal("v", value.Value())
	}
}

func (suite *GlideTestSuite) TestDirectCompletion_ClosedConnection() {
	ctx := context.Background()
	for _, client := range suite.directCompletionClients(2 * time.Second) {
		_, err := client.Set(ctx, "{dc1}direct-completion-closed", "v")
		suite.Require().NoError(err)
		// Close every connection of the client on the server side (the killer's own is skipped).
		kill := []string{"CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes"}
		switch client.(type) {
		case *glide.Client:
			_, err = suite.defaultClient().CustomCommand(ctx, kill)
		case *glide.ClusterClient:
			_, err = suite.defaultClusterClient().CustomCommandWithRoute(ctx, kill, config.AllNodes)
		}
		suite.Require().NoError(err)

		// Commands in flight at the close may fail; the client then recovers.
		recovered := false
		deadline := time.Now().Add(10 * time.Second)
		for time.Now().Before(deadline) {
			values, err := client.MGet(ctx, []string{"{dc1}direct-completion-closed", "{dc2}direct-completion-closed"})
			if err == nil && values[0].Value() == "v" && values[1].IsNil() {
				recovered = true
				break
			}
			time.Sleep(20 * time.Millisecond)
		}
		suite.True(recovered, "the client did not recover after its connections were closed")
		value, err := client.Get(ctx, "{dc1}direct-completion-closed")
		suite.Require().NoError(err)
		suite.Equal("v", value.Value())
	}
}
