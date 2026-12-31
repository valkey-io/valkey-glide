// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

// #include "lib.h"
import "C"

// Test-only helpers that need cgo. They must live in a non-test file: cgo is not supported in *_test.go.

// parseNullKey parses a Null response node as a map key or set element of type K.
func parseNullKey[K comparable]() (K, error) {
	return parseKey[K](&C.struct_CommandResponse{response_type: C.Null})
}
