// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glideft

import (
	"context"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/valkey-io/valkey-glide/go/v2/internal"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

type fakeStandaloneClient struct {
	lastArgs    []string
	orderedMaps bool
	reply       any
	err         error
}

func (f *fakeStandaloneClient) CustomCommand(ctx context.Context, args []string) (any, error) {
	f.lastArgs = args
	f.orderedMaps = internal.OrderedMaps(ctx)
	return f.reply, f.err
}

func TestFtSearch_KeepsServerOrder(t *testing.T) {
	// Sort keys "#9" < "#10" < "#100" numerically, but not as strings.
	fake := &fakeStandaloneClient{reply: []any{int64(3), []internal.MapEntry{
		{Key: "doc:b", Value: []any{"#9", []internal.MapEntry{{Key: "price", Value: "9"}}}},
		{Key: "doc:a", Value: []any{"#10", []internal.MapEntry{{Key: "price", Value: "10"}}}},
		{Key: "doc:c", Value: []any{"#100", []internal.MapEntry{{Key: "price", Value: "100"}}}},
	}}}
	opts := &options.FtSearchOptions{SortBy: "price", WithSortKeys: true}

	result, err := FtSearch(context.Background(), fake, "idx", "*", opts)
	require.NoError(t, err)
	assert.True(t, fake.orderedMaps, "FtSearch must ask the client for ordered maps")
	keys := make([]string, 0, len(result.Documents))
	for _, doc := range result.Documents {
		keys = append(keys, doc.Key)
	}
	assert.Equal(t, []string{"doc:b", "doc:a", "doc:c"}, keys)
	assert.Equal(t, "#9", result.Documents[0].SortKey)
	assert.Equal(t, map[string]any{"price": "9"}, result.Documents[0].Fields)
}

func TestFtHybrid_Standalone(t *testing.T) {
	fake := &fakeStandaloneClient{
		reply: []any{map[string]any{"__key": "doc1"}},
	}
	searchArm := options.FtHybridSearchArm{Query: "hello"}
	vsimArm := options.FtHybridVsimArm{Field: "vec", VectorParam: "$q"}
	opts := &options.FtHybridOptions{Params: []options.FtAggregateParam{{Key: "q", Value: "v"}}}

	rows, err := FtHybrid(context.Background(), fake, "idx", searchArm, vsimArm, opts)
	require.NoError(t, err)
	require.Len(t, rows, 1)
	assert.Equal(t, "doc1", rows[0]["__key"])
	assert.Equal(t, []string{
		"FT.HYBRID", "idx", "SEARCH", "hello", "VSIM", "@vec", "$q", "PARAMS", "2", "q", "v",
	}, fake.lastArgs)
}

func TestFtHybridWithCursor_Standalone(t *testing.T) {
	fake := &fakeStandaloneClient{
		reply: []any{[]any{map[string]any{"__key": "doc1"}}, int64(42)},
	}
	searchArm := options.FtHybridSearchArm{Query: "hello"}
	vsimArm := options.FtHybridVsimArm{Field: "vec", VectorParam: "$q"}
	opts := &options.FtHybridOptions{
		Params:     []options.FtAggregateParam{{Key: "q", Value: "v"}},
		WithCursor: &options.FtWithCursor{},
	}

	rows, cursorID, err := FtHybridWithCursor(context.Background(), fake, "idx", searchArm, vsimArm, opts)
	require.NoError(t, err)
	require.Len(t, rows, 1)
	assert.Equal(t, int64(42), cursorID)
	assert.Contains(t, fake.lastArgs, "WITHCURSOR")
}

func TestFtAggregateWithCursor_Standalone(t *testing.T) {
	fake := &fakeStandaloneClient{
		reply: []any{[]any{map[string]any{"n": "1"}}, int64(7)},
	}
	opts := &options.FtAggregateOptions{WithCursor: &options.FtWithCursor{}}

	rows, cursorID, err := FtAggregateWithCursor(context.Background(), fake, "idx", "*", opts)
	require.NoError(t, err)
	require.Len(t, rows, 1)
	assert.Equal(t, int64(7), cursorID)
	assert.Equal(t, []string{"FT.AGGREGATE", "idx", "*", "WITHCURSOR"}, fake.lastArgs)
}

func TestFtCursorRead_Standalone(t *testing.T) {
	fake := &fakeStandaloneClient{
		reply: []any{[]any{map[string]any{"n": "1"}}, int64(0)},
	}
	count := 5
	rows, cursorID, err := FtCursorRead(context.Background(), fake, "idx", 42, &count)
	require.NoError(t, err)
	require.Len(t, rows, 1)
	assert.Equal(t, int64(0), cursorID)
	assert.Equal(t, []string{"FT.CURSOR", "READ", "idx", "42", "COUNT", "5"}, fake.lastArgs)
}

func TestFtCursorDel_Standalone(t *testing.T) {
	fake := &fakeStandaloneClient{reply: "OK"}
	result, err := FtCursorDel(context.Background(), fake, "idx", 42)
	require.NoError(t, err)
	assert.Equal(t, "OK", result)
	assert.Equal(t, []string{"FT.CURSOR", "DEL", "idx", "42"}, fake.lastArgs)
}

func TestFtCursorDel_Standalone_PropagatesError(t *testing.T) {
	fake := &fakeStandaloneClient{err: assert.AnError}
	_, err := FtCursorDel(context.Background(), fake, "idx", 42)
	assert.ErrorIs(t, err, assert.AnError)
}
