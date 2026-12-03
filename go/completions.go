// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

// #include <stdlib.h>
// #include "lib.h"
import "C"

import (
	"log"
	"os"
	"runtime"
	"sync"
	"unsafe"
)

// Batched completion delivery (PoC). By default the Rust core calls successCallback or
// failureCallback once per response, from a tokio thread. Each such call enters Go from a
// foreign thread: the thread has to acquire a P and wake an M for the woken goroutine, and
// while it does, it does no I/O. In batched mode the core queues completions instead
// (completion_success_callback / completion_failure_callback) and one long-lived goroutine
// waits on the queue's eventfd through the netpoller and drains it with one cgo call per
// batch. Set GLIDE_GO_BATCHED_COMPLETIONS=0 to use the per-response callbacks.

const completionBatchSize = 1024

var (
	completionsOnce sync.Once
	completionsOn   bool
)

// useBatchedCompletions starts the drainer on first use and reports whether batched
// delivery is on.
func useBatchedCompletions() bool {
	completionsOnce.Do(func() {
		if os.Getenv("GLIDE_GO_BATCHED_COMPLETIONS") == "0" {
			return
		}
		fd := int(C.completion_queue_init())
		if fd < 0 {
			// No eventfd on this platform (or it failed): keep the per-response callbacks.
			if runtime.GOOS == "linux" {
				log.Print("glide: completion queue unavailable, using per-response callbacks")
			}
			return
		}
		f := os.NewFile(uintptr(fd), "glide-completions")
		if f == nil {
			return
		}
		completionsOn = true
		go drainCompletions(f)
	})
	return completionsOn
}

func drainCompletions(f *os.File) {
	// The buffer lives in C memory: C.Completion holds pointers, so a Go-allocated slice passed
	// to completion_queue_take would make the cgo pointer check walk all of its entries on every
	// call. It is allocated once and lives as long as the drainer (the process).
	buf := unsafe.Slice(
		(*C.Completion)(C.malloc(C.size_t(completionBatchSize)*C.size_t(unsafe.Sizeof(C.Completion{})))),
		completionBatchSize,
	)
	var counter [8]byte
	for {
		// Blocks in the netpoller until the core signals a non-empty queue.
		if _, err := f.Read(counter[:]); err != nil {
			log.Printf("glide: completion eventfd read failed: %v", err)
			return
		}
		for {
			n := int(C.completion_queue_take(&buf[0], C.size_t(len(buf))))
			for i := 0; i < n; i++ {
				c := &buf[i]
				requestID := uintptr(c.request_id)
				if c.error_message == nil {
					deliverSuccess(requestID, (*C.struct_CommandResponse)(unsafe.Pointer(c.response)))
				} else {
					deliverFailure(requestID, c.error_message, C.RequestErrorType(c.error_type))
					C.free_completion_error(c.error_message)
				}
			}
			if n < len(buf) {
				break
			}
		}
	}
}
