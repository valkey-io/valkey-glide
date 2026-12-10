// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glideft

import (
	"context"
)

// TODO #8014: Remove FtAliasAdd.

// FtAliasAdd adds an alias to an existing index.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	ctx       - The context for controlling the command execution.
//	client    - The Valkey GLIDE client to execute the command.
//	alias     - The alias name to add.
//	indexName - The index to associate the alias with.
//
// Return value:
//
//	"OK" on success.
//
// Deprecated: FtAliasAdd is deprecated.
//
// [valkey.io]: https://valkey.io/commands/ft.aliasadd/
func FtAliasAdd(ctx context.Context, client standaloneClient, alias, indexName string) (string, error) {
	return toStringResult(execStandalone(client, ctx, []string{ftAliasAddCommand, alias, indexName}))
}

// TODO #8014: Remove ClusterFtAliasAdd.

// ClusterFtAliasAdd is the cluster variant of [FtAliasAdd].
//
// Deprecated: ClusterFtAliasAdd is deprecated.
func ClusterFtAliasAdd(ctx context.Context, client clusterClient, alias, indexName string) (string, error) {
	return toStringResult(execCluster(client, ctx, []string{ftAliasAddCommand, alias, indexName}))
}

// TODO #8014: Remove FtAliasDel.

// FtAliasDel removes an alias from an index.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	ctx   - The context for controlling the command execution.
//	client - The Valkey GLIDE client to execute the command.
//	alias  - The alias name to remove.
//
// Return value:
//
//	"OK" on success.
//
// Deprecated: FtAliasDel is deprecated.
//
// [valkey.io]: https://valkey.io/commands/ft.aliasdel/
func FtAliasDel(ctx context.Context, client standaloneClient, alias string) (string, error) {
	return toStringResult(execStandalone(client, ctx, []string{ftAliasDelCommand, alias}))
}

// TODO #8014: Remove ClusterFtAliasDel.

// ClusterFtAliasDel is the cluster variant of [FtAliasDel].
//
// Deprecated: ClusterFtAliasDel is deprecated.
func ClusterFtAliasDel(ctx context.Context, client clusterClient, alias string) (string, error) {
	return toStringResult(execCluster(client, ctx, []string{ftAliasDelCommand, alias}))
}

// TODO #8014: Remove FtAliasUpdate.

// FtAliasUpdate updates an existing alias to point to a different index.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	ctx       - The context for controlling the command execution.
//	client    - The Valkey GLIDE client to execute the command.
//	alias     - The alias name to update.
//	indexName - The new index to associate the alias with.
//
// Return value:
//
//	"OK" on success.
//
// Deprecated: FtAliasUpdate is deprecated.
//
// [valkey.io]: https://valkey.io/commands/ft.aliasupdate/
func FtAliasUpdate(ctx context.Context, client standaloneClient, alias, indexName string) (string, error) {
	return toStringResult(execStandalone(client, ctx, []string{ftAliasUpdateCommand, alias, indexName}))
}

// TODO #8014: Remove ClusterFtAliasUpdate.

// ClusterFtAliasUpdate is the cluster variant of [FtAliasUpdate].
//
// Deprecated: ClusterFtAliasUpdate is deprecated.
func ClusterFtAliasUpdate(ctx context.Context, client clusterClient, alias, indexName string) (string, error) {
	return toStringResult(execCluster(client, ctx, []string{ftAliasUpdateCommand, alias, indexName}))
}

// TODO #8014: Remove FtAliasList.

// FtAliasList returns a map of all aliases to their associated index names.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	ctx    - The context for controlling the command execution.
//	client - The Valkey GLIDE client to execute the command.
//
// Return value:
//
//	A map where keys are alias names and values are index names.
//
// Deprecated: FtAliasList is deprecated.
//
// [valkey.io]: https://valkey.io/commands/ft._aliaslist/
func FtAliasList(ctx context.Context, client standaloneClient) (map[string]string, error) {
	return toStringMapResult(execStandalone(client, ctx, []string{ftAliasListCommand}))
}

// TODO #8014: Remove ClusterFtAliasList.

// ClusterFtAliasList is the cluster variant of [FtAliasList].
//
// Deprecated: ClusterFtAliasList is deprecated.
func ClusterFtAliasList(ctx context.Context, client clusterClient) (map[string]string, error) {
	return toStringMapResult(execCluster(client, ctx, []string{ftAliasListCommand}))
}
