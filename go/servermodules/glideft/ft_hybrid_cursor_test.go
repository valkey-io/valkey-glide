// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glideft

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/valkey-io/valkey-glide/go/v2/options"
)

func TestBuildHybridArgs_CombinePlacedBetweenVsimArmAndTail(t *testing.T) {
	searchArm := options.FtHybridSearchArm{Query: "hello"}
	vsimArm := options.FtHybridVsimArm{Field: "vec", VectorParam: "$q"}
	opts := &options.FtHybridOptions{
		Combine: &options.FtHybridRrf{},
		Params:  []options.FtAggregateParam{{Key: "q", Value: "rawbytesplaceholder"}},
	}

	args, err := buildHybridArgs("idx", searchArm, vsimArm, opts)
	require.NoError(t, err)

	assert.Equal(t, []string{
		"FT.HYBRID", "idx",
		"SEARCH", "hello",
		"VSIM", "@vec", "$q",
		"COMBINE", "RRF", "0",
		"PARAMS", "2", "q", "rawbytesplaceholder",
	}, args)
}

func TestBuildHybridArgs_PropagatesVsimArmValidationError(t *testing.T) {
	searchArm := options.FtHybridSearchArm{Query: "hello"}
	vsimArm := options.FtHybridVsimArm{Field: "vec"}
	opts := &options.FtHybridOptions{Params: []options.FtAggregateParam{{Key: "q", Value: "v"}}}

	_, err := buildHybridArgs("idx", searchArm, vsimArm, opts)
	assert.ErrorContains(t, err, "VectorParam is required")
}

func TestBuildHybridArgs_RejectsNilOptions(t *testing.T) {
	searchArm := options.FtHybridSearchArm{Query: "hello"}
	vsimArm := options.FtHybridVsimArm{Field: "vec", VectorParam: "$q"}

	_, err := buildHybridArgs("idx", searchArm, vsimArm, nil)
	assert.ErrorContains(t, err, "opts is required")
}

func TestBuildCursorReadArgs_WithCount(t *testing.T) {
	count := 25
	args := buildCursorReadArgs("idx", 12345, &count)
	assert.Equal(t, []string{"FT.CURSOR", "READ", "idx", "12345", "COUNT", "25"}, args)
}

func TestBuildCursorReadArgs_WithoutCount(t *testing.T) {
	args := buildCursorReadArgs("idx", 12345, nil)
	assert.Equal(t, []string{"FT.CURSOR", "READ", "idx", "12345"}, args)
}

func TestBuildCursorDelArgs(t *testing.T) {
	args := buildCursorDelArgs("idx", 999)
	assert.Equal(t, []string{"FT.CURSOR", "DEL", "idx", "999"}, args)
}
