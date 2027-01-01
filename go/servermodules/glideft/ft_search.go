// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glideft

import (
	"context"

	"github.com/valkey-io/valkey-glide/go/v2/internal"
	"github.com/valkey-io/valkey-glide/go/v2/models"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

// FtSearch executes a search query against an index.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	ctx       - The context for controlling the command execution.
//	client    - The Valkey GLIDE client to execute the command.
//	indexName - The name of the index to search.
//	query     - The search query string.
//	opts      - Optional search parameters. Pass nil to use defaults.
//
// Return value:
//
//	An [models.FtSearchResult] containing the total count and a slice
//	of [models.FtSearchDocument].
//
// [valkey.io]: https://valkey.io/commands/ft.search/
func FtSearch(
	ctx context.Context,
	client standaloneClient,
	indexName string,
	query string,
	opts *options.FtSearchOptions,
) (models.FtSearchResult, error) {
	args, err := buildSearchArgs(indexName, query, opts)
	if err != nil {
		return models.FtSearchResult{}, err
	}
	result, execErr := execStandalone(client, internal.WithOrderedMaps(ctx), args)
	return parseFtSearchResponse(result, execErr, opts)
}

// ClusterFtSearch is the cluster variant of [FtSearch].
func ClusterFtSearch(
	ctx context.Context,
	client clusterClient,
	indexName string,
	query string,
	opts *options.FtSearchOptions,
) (models.FtSearchResult, error) {
	args, err := buildSearchArgs(indexName, query, opts)
	if err != nil {
		return models.FtSearchResult{}, err
	}
	result, execErr := execCluster(client, internal.WithOrderedMaps(ctx), args)
	return parseFtSearchResponse(result, execErr, opts)
}

func buildSearchArgs(indexName, query string, opts *options.FtSearchOptions) ([]string, error) {
	args := []string{ftSearchCommand, indexName, query}
	if opts != nil {
		optArgs, err := opts.ToArgs()
		if err != nil {
			return nil, err
		}
		args = append(args, optArgs...)
	}
	return args, nil
}
