// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
"errors"
"testing"

"github.com/stretchr/testify/assert"
)

func TestGoError_RequestErrorCode0(t *testing.T) {
err := GoError(0, "ERR unknown command")
var reqErr *RequestError
assert.True(t, errors.As(err, &reqErr), "expected GoError(0, ...) to return *RequestError")
assert.Equal(t, "ERR unknown command", reqErr.Error())
assert.Equal(t, "ERR unknown command", err.Error())
}
