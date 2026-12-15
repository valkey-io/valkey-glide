// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
	"context"
	"fmt"

	"github.com/valkey-io/valkey-glide/go/v2/config"
)

// This example demonstrates creating a standalone client with direct completion enabled. A command for the primary is
// sent from the calling goroutine straight to the primary's connection and completed on that connection's task;
// commands keep their semantics, so the calls look the same as without the option.
func ExampleClient_directCompletion() {
	clientConfig := config.NewClientConfiguration().
		WithAddress(&getStandaloneAddresses()[0]).
		WithDirectCompletion(true)

	client, err := NewClient(clientConfig)
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	defer client.Close()

	result, err := client.Set(context.Background(), "direct_completion_key", "value")
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	fmt.Println(result)

	value, err := client.Get(context.Background(), "direct_completion_key")
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	fmt.Println(value.Value())

	// Output:
	// OK
	// value
}

// This example demonstrates creating a cluster client with direct completion enabled. A single-node command, and each
// per-node part of a multi-slot command such as a cross-slot MGET or DEL, is sent from the calling goroutine straight
// to its node's connection; redirects, retries and the request timeout behave as without the option.
func ExampleClusterClient_directCompletion() {
	clientConfig := config.NewClusterClientConfiguration().
		WithAddress(&getClusterAddresses()[0]).
		WithDirectCompletion(true)

	client, err := NewClusterClient(clientConfig)
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	defer client.Close()

	ctx := context.Background()
	keyValues := map[string]string{"{dc}a": "1", "{dd}b": "2", "{de}c": "3"}
	result, err := client.MSet(ctx, keyValues)
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	fmt.Println(result)

	values, err := client.MGet(ctx, []string{"{dc}a", "{dd}b", "{de}c", "{df}missing"})
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	for _, v := range values {
		fmt.Println(v.Value(), v.IsNil())
	}

	deleted, err := client.Del(ctx, []string{"{dc}a", "{dd}b", "{de}c"})
	if err != nil {
		fmt.Println("Glide example failed with an error: ", err)
		return
	}
	fmt.Println(deleted)

	// Output:
	// OK
	// 1 false
	// 2 false
	// 3 false
	//  true
	// 3
}
