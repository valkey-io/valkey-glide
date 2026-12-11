// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// Unit tests for the FT.CREATE, FT.SEARCH and FT.AGGREGATE options added for valkey-search 1.3.

package options

import (
	"math"
	"slices"
	"testing"

	"github.com/stretchr/testify/assert"

	"github.com/valkey-io/valkey-glide/go/v2/constants"
)

func TestFtSearchOptionsToArgs_InKeysAbsent(t *testing.T) {
	opts := &FtSearchOptions{}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	assert.NotContains(t, args, "INKEYS")
}

func TestFtSearchOptionsToArgs_InKeysEmptySlice(t *testing.T) {
	opts := &FtSearchOptions{InKeys: []string{}}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	idx := slices.Index(args, "INKEYS")
	assert.GreaterOrEqual(t, idx, 0)
	assert.Equal(t, "0", args[idx+1])
}

func TestFtSearchOptionsToArgs_InKeysWithList(t *testing.T) {
	opts := &FtSearchOptions{InKeys: []string{"key1", "key2"}}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	idx := slices.Index(args, "INKEYS")
	assert.Equal(t, []string{"INKEYS", "2", "key1", "key2"}, args[idx:idx+4])
}

func TestFtSearchOptionsToArgs_CountMapsToLimitZeroZero(t *testing.T) {
	opts := &FtSearchOptions{Count: true}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	assert.NotContains(t, args, "COUNT")
	idx := slices.Index(args, "LIMIT")
	assert.Equal(t, []string{"LIMIT", "0", "0"}, args[idx:idx+3])
}

func TestFtSearchOptionsToArgs_CountAndLimitAreMutuallyExclusive(t *testing.T) {
	opts := &FtSearchOptions{Count: true, Limit: &FtSearchLimit{Offset: 0, Count: 10}}
	_, err := opts.ToArgs()
	assert.ErrorContains(t, err, "mutually exclusive")
}

func TestFtSearchOptionsToArgs_LimitStillWorks(t *testing.T) {
	opts := &FtSearchOptions{Limit: &FtSearchLimit{Offset: 5, Count: 10}}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	idx := slices.Index(args, "LIMIT")
	assert.Equal(t, []string{"LIMIT", "5", "10"}, args[idx:idx+3])
}

func TestVectorFieldFlatToArgs_Float16Type(t *testing.T) {
	f := NewVectorFieldFlat("vec", constants.DistanceMetricL2, 2).
		SetType(constants.VectorDataTypeFloat16)
	args, err := f.ToArgs()
	assert.NoError(t, err)
	assert.Contains(t, args, "FLOAT16")
	assert.NotContains(t, args, "FLOAT32")
}

func TestVectorFieldFlatToArgs_Bfloat16Type(t *testing.T) {
	f := NewVectorFieldFlat("vec", constants.DistanceMetricL2, 2).
		SetType(constants.VectorDataTypeBfloat16)
	args, err := f.ToArgs()
	assert.NoError(t, err)
	assert.Contains(t, args, "BFLOAT16")
}

func TestVectorFieldFlatToArgs_DefaultsToFloat32(t *testing.T) {
	f := NewVectorFieldFlat("vec", constants.DistanceMetricL2, 2)
	args, err := f.ToArgs()
	assert.NoError(t, err)
	assert.Contains(t, args, "FLOAT32")
}

func TestFtCreateOptionsToArgs_FilterScoreField(t *testing.T) {
	opts := &FtCreateOptions{
		DataType:   constants.IndexDataTypeHash,
		Filter:     "@price > 0",
		ScoreField: "boost",
	}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	fIdx := slices.Index(args, "FILTER")
	assert.Equal(t, "@price > 0", args[fIdx+1])
	sIdx := slices.Index(args, "SCORE_FIELD")
	assert.Equal(t, "boost", args[sIdx+1])
}

func TestFtCreateOptionsToArgs_EmptyFilterOmitsFilter(t *testing.T) {
	opts := &FtCreateOptions{DataType: constants.IndexDataTypeHash, Filter: ""}
	args, err := opts.ToArgs()
	assert.NoError(t, err)
	assert.NotContains(t, args, "FILTER")
}

func TestNewToListReducer(t *testing.T) {
	r := NewToListReducer("@color", "colors")
	assert.Equal(t, FtAggregateReducer{Function: "TOLIST", Args: []string{"@color"}, Name: "colors"}, r)
}

func TestNewFirstValueReducer_WithoutBy(t *testing.T) {
	r, err := NewFirstValueReducer("@title", nil, "")
	assert.NoError(t, err)
	assert.Equal(t, FtAggregateReducer{Function: "FIRST_VALUE", Args: []string{"@title"}}, r)
}

func TestNewFirstValueReducer_WithByAndOrder(t *testing.T) {
	r, err := NewFirstValueReducer(
		"@title",
		&FtAggregateFirstValueOptions{By: "@price", Order: constants.FtAggregateOrderByDesc},
		"most_expensive_title",
	)
	assert.NoError(t, err)
	assert.Equal(t, FtAggregateReducer{
		Function: "FIRST_VALUE",
		Args:     []string{"@title", "BY", "@price", "DESC"},
		Name:     "most_expensive_title",
	}, r)
}

func TestNewFirstValueReducer_OrderWithoutByErrors(t *testing.T) {
	_, err := NewFirstValueReducer(
		"@title", &FtAggregateFirstValueOptions{Order: constants.FtAggregateOrderByDesc}, "",
	)
	assert.ErrorContains(t, err, "Order requires By")
}

func TestNewRandomSampleReducer(t *testing.T) {
	r := NewRandomSampleReducer("@score", 5, "score_sample")
	assert.Equal(t, FtAggregateReducer{
		Function: "RANDOM_SAMPLE",
		Args:     []string{"@score", "5"},
		Name:     "score_sample",
	}, r)
}

func TestNewCountDistinctishReducer(t *testing.T) {
	r := NewCountDistinctishReducer("@color", "colors")
	assert.Equal(t, FtAggregateReducer{Function: "COUNT_DISTINCTISH", Args: []string{"@color"}, Name: "colors"}, r)
	assert.Equal(t, []string{"REDUCE", "COUNT_DISTINCTISH", "1", "@color", "AS", "colors"}, r.toArgs())
}

func TestNewCountDistinctishReducer_WithoutName(t *testing.T) {
	r := NewCountDistinctishReducer("@color", "")
	assert.Equal(t, []string{"REDUCE", "COUNT_DISTINCTISH", "1", "@color"}, r.toArgs())
}

func TestNewQuantileReducer(t *testing.T) {
	r, err := NewQuantileReducer("@price", 0.5, "median")
	assert.NoError(t, err)
	assert.Equal(t, FtAggregateReducer{Function: "QUANTILE", Args: []string{"@price", "0.5"}, Name: "median"}, r)
	assert.Equal(t, []string{"REDUCE", "QUANTILE", "2", "@price", "0.5", "AS", "median"}, r.toArgs())
}

func TestNewQuantileReducer_Bounds(t *testing.T) {
	for quantile, want := range map[float64]string{0: "0", 1: "1", 0.0000001: "0.0000001"} {
		r, err := NewQuantileReducer("@price", quantile, "")
		assert.NoError(t, err)
		assert.Equal(t, []string{"@price", want}, r.Args)
	}
}

func TestNewQuantileReducer_OutOfRangeErrors(t *testing.T) {
	for _, quantile := range []float64{-0.1, 1.1, math.NaN(), math.Inf(1), math.Inf(-1)} {
		_, err := NewQuantileReducer("@price", quantile, "")
		assert.ErrorContains(t, err, "between 0 and 1")
	}
}
