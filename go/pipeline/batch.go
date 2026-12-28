// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package pipeline

// #include "../lib.h"
import "C"

import (
	"errors"
	"fmt"
	"reflect"

	"github.com/valkey-io/valkey-glide/go/v2/internal"
	"github.com/valkey-io/valkey-glide/go/v2/internal/utils"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

// BaseBatch is the base structure for both standalone and cluster batch implementations.
type BaseBatch[T StandaloneBatch | ClusterBatch] struct {
	internal.Batch
	self *T
}

// StandaloneBatch is the batch implementation for standalone Valkey servers.
// Batches allow the execution of a group of commands in a single step.
//
// Batch Response:
//
//	An array of command responses is returned by the client exec command, in the order they were given.
//	Each element in the array represents a command given to the batch.
//	The response for each command depends on the executed Valkey command.
//	Specific response types are documented alongside each method.
//
// Atomic batches, batches sent while a raw MULTI is open, and non-atomic batches containing a
// command that writes, changes connection or server state, uses a cursor, or is sent to every
// node when run on its own (e.g. SELECT, CLIENT SETNAME, CONFIG SET, SLOWLOG GET, SCAN) run on
// the primary node. Other non-atomic batches, including ones with read-only admin commands such
// as CONFIG GET or INFO, follow the client's ReadFrom setting, so with a replica setting they may
// observe replication lag.
type StandaloneBatch struct {
	BaseBatch[StandaloneBatch]
}

// ClusterBatch is the batch implementation for clustered Valkey servers.
// Batches allow the execution of a group of commands in a single step.
//
// Batch Response:
//
//	An array of command responses is returned by the client exec command, in the order they were given.
//	Each element in the array represents a command given to the batch.
//	The response for each command depends on the executed Valkey command.
//	Specific response types are documented alongside each method.
type ClusterBatch struct {
	BaseBatch[ClusterBatch]
}

// ====================

// Create a new batch for standalone Valkey servers.
//
// Parameters:
//
//	isAtomic - Indicates whether the batch is atomic or non-atomic.
//	  If `true`, the batch will be executed as an atomic transaction.
//	  If `false`, the batch will be executed as a non-atomic pipeline.
//
// Returns:
//
//	A new StandaloneBatch instance.
func NewStandaloneBatch(isAtomic bool) *StandaloneBatch {
	b := StandaloneBatch{BaseBatch: BaseBatch[StandaloneBatch]{Batch: internal.Batch{IsAtomic: isAtomic}}}
	b.self = &b
	return &b
}

// Create a new batch for clustered Valkey servers.
//
// Parameters:
//
//	isAtomic - Indicates whether the batch is atomic or non-atomic.
//	  If `true`, the batch will be executed as an atomic transaction.
//	  If `false`, the batch will be executed as a non-atomic pipeline.
//
// Returns:
//
//	A new ClusterBatch instance.
func NewClusterBatch(isAtomic bool) *ClusterBatch {
	b := ClusterBatch{BaseBatch: BaseBatch[ClusterBatch]{Batch: internal.Batch{IsAtomic: isAtomic}}}
	b.self = &b
	return &b
}

// Add a cmd to batch without response type checking nor conversion
func (b *BaseBatch[T]) addCmd(request C.RequestType, args []string) *T {
	b.Batch.Commands = append(
		b.Batch.Commands,
		internal.MakeCmd(uint32(request), args, func(res any) (any, error) { return res, nil }),
	)
	return b.self
}

func (b *BaseBatch[T]) addError(command string, err error) *T {
	b.Batch.Errors = append(b.Batch.Errors, fmt.Errorf("error processing arguments for %d'th command ('%s'): %w",
		len(b.Batch.Commands)+len(b.Batch.Errors)+1, command, err))
	return b.self
}

// Add a cmd to batch with type checker but without response type conversion
func (b *BaseBatch[T]) addCmdAndTypeChecker(
	request C.RequestType,
	args []string,
	expectedType reflect.Kind,
	isNilable bool,
) *T {
	return b.addCmdAndConverter(request, args, expectedType, isNilable, func(res any) (any, error) { return res, nil })
}

// Add a cmd to batch with type checker and with response type conversion
func (b *BaseBatch[T]) addCmdAndConverter(
	request C.RequestType,
	args []string,
	expectedType reflect.Kind,
	isNilable bool,
	converter func(res any) (any, error),
) *T {
	converterAndTypeChecker := func(res any) (any, error) {
		return internal.ConverterAndTypeChecker(res, expectedType, isNilable, converter)
	}
	b.Batch.Commands = append(b.Batch.Commands, internal.MakeCmd(uint32(request), args, converterAndTypeChecker))
	return b.self
}

// Add a cmd to batch with a response converter that checks the response type itself
func (b *BaseBatch[T]) addCmdWithOwnChecker(request C.RequestType, args []string, converter func(res any) (any, error)) *T {
	b.Batch.Commands = append(b.Batch.Commands, internal.MakeCmd(uint32(request), args, converter))
	return b.self
}

// Changes the currently selected database.
//
// For details see [valkey.io].
//
// Parameters:
//
//	index - The index of the database to select.
//
// Command Response:
//
//	A simple "OK" response.
//
// [valkey.io]: https://valkey.io/commands/select/
func (b *StandaloneBatch) Select(index int64) *StandaloneBatch {
	return b.addCmdAndTypeChecker(C.Select, []string{utils.IntToString(index)}, reflect.String, false)
}

// Iterates incrementally over a database for matching keys.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	cursor - The cursor that points to the next iteration of results. A value of 0
//			 indicates the start of the search.
//
// Command Response:
//
//	An object which holds the next cursor and the subset of the hash held by `key`.
//	The cursor will return `false` from `IsFinished()` method on the last iteration of the subset.
//	The data array in the result is always an array of matched keys from the database.
//
// [valkey.io]: https://valkey.io/commands/scan/
func (b *StandaloneBatch) Scan(cursor int64) *StandaloneBatch {
	return b.addCmdAndConverter(C.Scan, []string{utils.IntToString(cursor)}, reflect.Slice, false, internal.ConvertScanResult)
}

// Iterates incrementally over a database for matching keys.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	cursor - The cursor that points to the next iteration of results. A value of 0
//			 indicates the start of the search.
//	scanOptions - Additional command parameters, see [ScanOptions] for more details.
//
// Command Response:
//
//	An object which holds the next cursor and the subset of the hash held by `key`.
//	The cursor will return `false` from `IsFinished()` method on the last iteration of the subset.
//	The data array in the result is always an array of matched keys from the database.
//
// [valkey.io]: https://valkey.io/commands/scan/
func (b *StandaloneBatch) ScanWithOptions(cursor int64, scanOptions options.ScanOptions) *StandaloneBatch {
	optionArgs, err := scanOptions.ToArgs()
	if err != nil {
		return b.addError("ScanWithOptions", err)
	}
	return b.addCmdAndConverter(
		C.Scan,
		append([]string{utils.IntToString(cursor)}, optionArgs...),
		reflect.Slice,
		false,
		internal.ConvertScanResult,
	)
}

// Migrate atomically transfers a key from a source Valkey instance to a destination Valkey instance.
// Only a single key is allowed.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	host          - The host of the destination Valkey instance.
//	port          - The port of the destination Valkey instance.
//	keys          - The keys to migrate. Must contain exactly one key.
//	destinationDB - The database index on the destination instance.
//	timeout       - The maximum idle time in milliseconds for the bulk-transfer.
//
// Command Response:
//
//	"OK" on success, or "NOKEY" if the key does not exist.
//
// [valkey.io]: https://valkey.io/commands/migrate/
func (b *ClusterBatch) Migrate(
	host string,
	port int64,
	keys []string,
	destinationDB int64,
	timeout int64,
) *ClusterBatch {
	if len(keys) > 1 {
		return b.addError("Migrate", errors.New("MIGRATE in cluster mode only supports a single key"))
	}
	return b.MigrateWithOptions(host, port, keys, destinationDB, timeout, options.MigrateOptions{})
}

// MigrateWithOptions atomically transfers a key from a source Valkey instance to a destination Valkey
// instance with additional options. Only a single key is allowed.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	host           - The host of the destination Valkey instance.
//	port           - The port of the destination Valkey instance.
//	keys           - The keys to migrate. Must contain exactly one key.
//	destinationDB  - The database index on the destination instance.
//	timeout        - The maximum idle time in milliseconds for the bulk-transfer.
//	migrateOptions - Additional options (COPY, REPLACE, AUTH, AUTH2).
//
// Command Response:
//
//	"OK" on success, or "NOKEY" if the key does not exist.
//
// [valkey.io]: https://valkey.io/commands/migrate/
func (b *ClusterBatch) MigrateWithOptions(
	host string,
	port int64,
	keys []string,
	destinationDB int64,
	timeout int64,
	migrateOptions options.MigrateOptions,
) *ClusterBatch {
	if len(keys) > 1 {
		return b.addError("MigrateWithOptions", errors.New("MIGRATE in cluster mode only supports a single key"))
	}
	return b.BaseBatch.MigrateWithOptions(host, port, keys, destinationDB, timeout, migrateOptions)
}

// Posts a message to the specified sharded channel. Returns the number of clients that received the message.
//
// Channel can be any string, but common patterns include using "." to create namespaces like
// "news.sports" or "news.weather".
//
// Since:
//
//	Valkey 7.0.0.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	channel - The channel to publish the message to.
//	message - The message to publish.
//
// Command Response:
//
//	The number of clients that received the message.
//
// [valkey.io]: https://valkey.io/commands/publish/
func (b *ClusterBatch) SPublish(channel string, message string) *ClusterBatch {
	return b.addCmdAndTypeChecker(C.SPublish, []string{channel, message}, reflect.Int64, false)
}

// Returns a list of all sharded channels.
//
// Since:
//
//	Valkey 7.0.0.
//
// See [valkey.io] for details.
//
// Command Response:
//
//	A list of shard channels.
//
// [valkey.io]: https://valkey.io/commands/pubsub-shard-channels
func (b *ClusterBatch) PubSubShardChannels() *ClusterBatch {
	return b.addCmdAndConverter(C.PubSubShardChannels, []string{}, reflect.Slice, false, internal.ConvertArrayOf[string])
}

// Returns a list of all sharded channels that match the given pattern.
//
// Since:
//
//	Valkey 7.0.0.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	pattern - A glob-style pattern to match active shard channels.
//
// Command Response:
//
//	A list of shard channels that match the given pattern.
//
// [valkey.io]: https://valkey.io/commands/pubsub-shard-channels-with-pattern
func (b *ClusterBatch) PubSubShardChannelsWithPattern(pattern string) *ClusterBatch {
	return b.addCmdAndConverter(
		C.PubSubShardChannels,
		[]string{pattern},
		reflect.Slice,
		false,
		internal.ConvertArrayOf[string],
	)
}

// Returns the number of subscribers for a sharded channel.
//
// Since:
//
//	Valkey 7.0.0.
//
// See [valkey.io] for details.
//
// Parameters:
//
//	channels - The channel to get the number of subscribers for.
//
// Command Response:
//
//	The number of subscribers for the sharded channel.
//
// [valkey.io]: https://valkey.io/commands/pubsub-shard-numsub
func (b *ClusterBatch) PubSubShardNumSub(channels ...string) *ClusterBatch {
	return b.addCmdAndConverter(C.PubSubShardNumSub, channels, reflect.Map, false, internal.ConvertMapOf[int64])
}
