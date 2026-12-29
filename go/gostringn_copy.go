// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

/*
#include <stdlib.h>
#include "lib.h"
*/
import "C"

import (
	"unsafe"

	"github.com/valkey-io/valkey-glide/go/v2/models"
)

// convertViaGoStringN runs the production goStringN conversion for
// tests/benchmarks only. Must live in a non-test file: cgo is not supported
// in *_test.go.
func convertViaGoStringN(p unsafe.Pointer, n int) string {
	return goStringN(p, C.int64_t(n))
}

func convertViaGoBytesString(p unsafe.Pointer, n int) string {
	return string(C.GoBytes(p, C.int(n)))
}

func withCBytes(b []byte, fn func(p unsafe.Pointer, n int)) {
	ptr := C.CBytes(b)
	defer C.free(ptr)
	fn(ptr, len(b))
}

// withCZeros calls fn with n bytes from calloc, the last one set to last. A large calloc gets
// fresh zero pages from the OS, so it uses little memory until it is read.
func withCZeros(n int, last byte, fn func(p unsafe.Pointer)) {
	ptr := C.calloc(C.size_t(n), 1)
	if ptr == nil {
		panic("calloc failed")
	}
	defer C.free(ptr)
	*(*byte)(unsafe.Add(ptr, n-1)) = last
	fn(ptr)
}

// stringReply converts the n bytes at p the way a String reply to Get is converted.
func stringReply(p unsafe.Pointer, n int) (models.Result[string], error) {
	response := C.struct_CommandResponse{
		response_type:    C.String,
		string_value:     (*C.char)(p),
		string_value_len: C.int64_t(n),
	}
	return convertCharArrayToString(&response, true)
}
