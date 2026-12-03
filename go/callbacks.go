// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

// #include <limits.h>
// #include "lib.h"
// #define GLIDE_GO_STRING_N_MAX INT_MAX
import "C"

import (
	"log"
	"sync"
	"sync/atomic"
	"unsafe"

	"github.com/valkey-io/valkey-glide/go/v2/models"
)

const (
	requestRegistryShardCount = 64
	maxGoStringNLength        = int64(C.GLIDE_GO_STRING_N_MAX)
)

type requestRegistryShard struct {
	mu sync.Mutex
	// slots holds the shard's requests; a request ID names its slot (see requestIDFor).
	slots []requestSlot
	// free lists the indexes of unused slots, reused last-in first-out.
	free []uint32
}

// requestSlot is one entry of a shard. gen counts the slot's uses, so an ID from an earlier use of the
// slot no longer matches once the slot is reused.
type requestSlot struct {
	gen   uint32
	used  bool
	entry requestEntry
}

// requestEntry is a registered request's result channel and the client that sent it (nil for requests
// that no client's Close has to fail, such as isolated-scope requests).
type requestEntry struct {
	resultChannel chan payload
	owner         *baseClient
}

// Request ID layout (64-bit uintptr): bits 0-5 shard, bits 6-31 slot index, bits 32-63 slot generation.
// The generation starts at 1, so an ID is never 0.
const (
	requestShardBits = 6
	requestIndexBits = 26
	requestIndexMask = 1<<requestIndexBits - 1
)

// requestRegistry maps FFI request IDs to their Go result channels. FFI retains
// an ID until it invokes a callback, so the ID must be safe to look up even
// after the initiating Go call has returned. Sharding avoids serializing every
// command from every client through one process-wide mutex. Each shard is a slab
// indexed by the ID, so registering and claiming a request costs no map insert
// or delete.
var (
	requestRegistry [requestRegistryShardCount]requestRegistryShard
	nextRequestID   atomic.Uint64
)

func requestIDFor(shard, index, gen uint32) uintptr {
	return uintptr(uint64(gen)<<(requestShardBits+requestIndexBits) | uint64(index)<<requestShardBits | uint64(shard))
}

// registerRequest assigns a unique FFI request ID to resultChannel. Production callers must provide a buffered
// channel with capacity one so callbacks and failPendingRequests can deliver while client.mu is held. An unbuffered
// channel is valid only in tests that claim the request before waiting; production use can block Close indefinitely.
func registerRequest(resultChannel chan payload) uintptr {
	return registerOwnedRequest(resultChannel, nil)
}

// registerOwnedRequest is registerRequest for a request that owner's Close must fail if it is still pending.
func registerOwnedRequest(resultChannel chan payload, owner *baseClient) uintptr {
	shardIndex := uint32(nextRequestID.Add(1) & (requestRegistryShardCount - 1))
	shard := &requestRegistry[shardIndex]
	shard.mu.Lock()
	var index uint32
	if n := len(shard.free); n > 0 {
		index = shard.free[n-1]
		shard.free = shard.free[:n-1]
	} else {
		if len(shard.slots) > requestIndexMask {
			shard.mu.Unlock()
			panic("glide: too many pending requests")
		}
		index = uint32(len(shard.slots))
		shard.slots = append(shard.slots, requestSlot{})
	}
	slot := &shard.slots[index]
	slot.gen++
	if slot.gen == 0 {
		slot.gen = 1
	}
	slot.used = true
	slot.entry = requestEntry{resultChannel: resultChannel, owner: owner}
	requestID := requestIDFor(shardIndex, index, slot.gen)
	shard.mu.Unlock()
	return requestID
}

// releaseSlot clears a claimed slot and returns it to the free list. The caller holds shard.mu.
func (shard *requestRegistryShard) releaseSlot(index uint32) {
	slot := &shard.slots[index]
	slot.used = false
	slot.entry = requestEntry{}
	shard.free = append(shard.free, index)
}

// takeRequest atomically claims a request. Exactly one of a callback,
// cancellation, or Close can claim a request ID.
func takeRequest(requestID uintptr) (chan payload, bool) {
	id := uint64(requestID)
	shard := &requestRegistry[id&(requestRegistryShardCount-1)]
	index := uint32(id>>requestShardBits) & requestIndexMask
	gen := uint32(id >> (requestShardBits + requestIndexBits))
	shard.mu.Lock()
	defer shard.mu.Unlock()

	if int(index) >= len(shard.slots) {
		return nil, false
	}
	slot := &shard.slots[index]
	if !slot.used || slot.gen != gen {
		return nil, false
	}
	resultChannel := slot.entry.resultChannel
	shard.releaseSlot(index)
	return resultChannel, true
}

// takeRequestsOwnedBy claims every pending request of owner. Close and pool release use it instead of a
// per-client pending set, so the command path takes no per-client lock to track a request.
func takeRequestsOwnedBy(owner *baseClient) []chan payload {
	var claimed []chan payload
	for i := range requestRegistry {
		shard := &requestRegistry[i]
		shard.mu.Lock()
		for index := range shard.slots {
			slot := &shard.slots[index]
			if slot.used && slot.entry.owner == owner {
				claimed = append(claimed, slot.entry.resultChannel)
				shard.releaseSlot(uint32(index))
			}
		}
		shard.mu.Unlock()
	}
	return claimed
}

// Registry to track clients by their pointer address
var (
	clientRegistry   = make(map[uintptr]*baseClient)
	clientRegistryMu sync.RWMutex
)

// registerClient registers a client in the registry using its pointer value
func registerClient(client *baseClient, ptrValue uintptr) {
	clientRegistryMu.Lock()
	defer clientRegistryMu.Unlock()
	clientRegistry[ptrValue] = client
}

// unregisterClient removes a client from the registry
func unregisterClient(ptrValue uintptr) {
	clientRegistryMu.Lock()
	defer clientRegistryMu.Unlock()
	delete(clientRegistry, ptrValue)
}

// getClientByPtr gets a client from the registry by its pointer value
func getClientByPtr(ptrValue uintptr) *baseClient {
	clientRegistryMu.RLock()
	defer clientRegistryMu.RUnlock()
	return clientRegistry[ptrValue]
}

// successCallback delivers a successful FFI response to its registered request.
//
//export successCallback
func successCallback(requestID C.uintptr_t, cResponse *C.struct_CommandResponse) {
	deliverSuccess(uintptr(requestID), cResponse)
}

// deliverSuccess sends a successful response or releases it when its request was already claimed.
func deliverSuccess(requestID uintptr, cResponse *C.struct_CommandResponse) {
	resultChannel, ok := takeRequest(requestID)
	if !ok {
		C.free_command_response(cResponse)
		return
	}
	resultChannel <- payload{value: cResponse, error: nil}
}

// failureCallback delivers a failed FFI response to its registered request.
//
//export failureCallback
func failureCallback(requestID C.uintptr_t, cErrorMessage *C.char, cErrorType C.RequestErrorType) {
	deliverFailure(uintptr(requestID), cErrorMessage, cErrorType)
}

// deliverFailure sends a copied FFI error when its request has not already been claimed.
func deliverFailure(requestID uintptr, cErrorMessage *C.char, cErrorType C.RequestErrorType) {
	resultChannel, ok := takeRequest(requestID)
	if !ok {
		return
	}
	msg := C.GoString(cErrorMessage)
	resultChannel <- payload{value: nil, error: GoError(uint32(cErrorType), msg)}
}

// handlePubSubCallback validates and copies every borrowed field before
// returning to Rust. The captured handler keeps accepted delivery independent
// of concurrent client unregistration.
func handlePubSubCallback(
	callbackID uintptr,
	message unsafe.Pointer,
	messageLen int64,
	channel unsafe.Pointer,
	channelLen int64,
	pattern unsafe.Pointer,
	patternLen int64,
) bool {
	validField := func(data unsafe.Pointer, length int64) bool {
		return length >= 0 && length <= maxGoStringNLength && (length == 0 || data != nil)
	}
	if callbackID == 0 ||
		!validField(message, messageLen) ||
		!validField(channel, channelLen) ||
		!validField(pattern, patternLen) {
		log.Print("invalid PubSub callback payload")
		return false
	}

	client := getClientByPtr(callbackID)
	if client == nil {
		log.Print("PubSub client not found")
		return false
	}
	handler := client.getMessageHandler()
	if handler == nil {
		log.Print("PubSub handler not found")
		return false
	}

	msg := C.GoStringN((*C.char)(message), C.int(messageLen))
	cha := C.GoStringN((*C.char)(channel), C.int(channelLen))
	pat := models.CreateNilStringResult()
	if patternLen > 0 {
		pat = models.CreateStringResult(C.GoStringN((*C.char)(pattern), C.int(patternLen)))
	}

	go func() {
		pubsubMessage := models.NewPubSubMessageWithPattern(msg, cha, pat)
		handler.handleMessage(pubsubMessage)
	}()
	return true
}

//export pubSubCallback
func pubSubCallback(
	callbackID C.uintptr_t,
	_ C.PushKind,
	message unsafe.Pointer,
	messageLen C.int64_t,
	channel unsafe.Pointer,
	channelLen C.int64_t,
	pattern unsafe.Pointer,
	patternLen C.int64_t,
) {
	handlePubSubCallback(
		uintptr(callbackID),
		message,
		int64(messageLen),
		channel,
		int64(channelLen),
		pattern,
		int64(patternLen),
	)
}
