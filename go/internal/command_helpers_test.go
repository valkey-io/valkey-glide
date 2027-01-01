// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

// A duration below the command's unit must not be truncated to 0, which deletes the fields.
func TestBuildHExpireArgs_DurationIsNotTruncatedToTheUnit(t *testing.T) {
	testCases := []struct {
		duration        time.Duration
		useMilliseconds bool
		expected        string
	}{
		{500 * time.Millisecond, false, "0.5"},
		{1500 * time.Millisecond, false, "1.5"},
		{2 * time.Second, false, "2"},
		{500 * time.Microsecond, true, "0.5"},
		{1500 * time.Microsecond, true, "1.5"},
		{500 * time.Millisecond, true, "500"},
	}
	for _, testCase := range testCases {
		name := testCase.duration.String()
		if testCase.useMilliseconds {
			name += "/milliseconds"
		}
		t.Run(name, func(t *testing.T) {
			args, err := BuildHExpireArgs(
				"key",
				testCase.duration,
				[]string{"f"},
				options.HExpireOptions{},
				testCase.useMilliseconds,
			)
			require.NoError(t, err)
			assert.Equal(t, []string{"key", testCase.expected, "FIELDS", "1", "f"}, args)
		})
	}
}
