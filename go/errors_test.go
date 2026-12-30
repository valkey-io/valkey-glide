// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
	"context"
	"errors"
	"fmt"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/valkey-io/valkey-glide/go/v2/options"
	"github.com/valkey-io/valkey-glide/go/v2/pipeline"
)

// TestBatchError_Unwrap verifies that errors.Is and errors.As reach every error held by a BatchError.
func TestBatchError_Unwrap(t *testing.T) {
	errFirst := errors.New("first")
	var err error = NewBatchError([]error{errFirst, NewConfigurationError("second")})

	assert.ErrorIs(t, err, errFirst)

	var configurationError *ConfigurationError
	require.ErrorAs(t, err, &configurationError)
	assert.Equal(t, "second", configurationError.Error())
}

// failingKeys is a caller-defined [options.KeysOrWeightedKeys] whose conversion to arguments fails with err.
type failingKeys struct {
	err error
}

func (k failingKeys) ToArgs() ([]string, error) { return nil, k.err }

// TestExec_BatchErrorUnwrapsArgumentErrors verifies that the errors.Is and errors.As chain from the error returned by
// Exec to the original argument errors is unbroken. Exec returns before sending anything, so no server is needed.
func TestExec_BatchErrorUnwrapsArgumentErrors(t *testing.T) {
	errKeys := errors.New("invalid keys")
	batch := pipeline.NewStandaloneBatch(false).
		ZInterWithScores(failingKeys{errKeys}, *options.NewZInterOptions()).
		Get("key").
		ZInterWithScores(failingKeys{NewConfigurationError("invalid weights")}, *options.NewZInterOptions())

	result, err := (&Client{}).Exec(context.Background(), *batch, true)

	assert.Nil(t, result)
	var batchError *BatchError
	require.ErrorAs(t, err, &batchError)
	assert.ErrorIs(t, err, errKeys)

	var configurationError *ConfigurationError
	require.ErrorAs(t, err, &configurationError)
	assert.Equal(t, "invalid weights", configurationError.Error())
}

func ExampleBatchError_Unwrap() {
	var err error = NewBatchError([]error{NewConfigurationError("invalid weights")})

	var configurationError *ConfigurationError
	if errors.As(err, &configurationError) {
		fmt.Println(configurationError)
	}

	// Output: invalid weights
}
