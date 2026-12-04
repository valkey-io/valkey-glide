// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
	"bytes"
	"context"
	"errors"
	"log"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unsafe"

	"github.com/valkey-io/valkey-glide/go/v2/config"
)

// TestCreateClientRegistersWithMessageHandler verifies that a client is visible to the
// Pub/Sub callback only with its message handler already set, so the first push is not dropped.
func TestCreateClientRegistersWithMessageHandler(t *testing.T) {
	address := &config.NodeAddress{Host: "127.0.0.1", Port: 1}
	configs := map[string]clientConfiguration{
		"standalone": config.NewClientConfiguration().WithAddress(address).WithLazyConnect(true),
		"cluster":    config.NewClusterClientConfiguration().WithAddress(address).WithLazyConnect(true),
	}
	for name, cfg := range configs {
		t.Run(name, func(t *testing.T) {
			handler := NewMessageHandler(nil, nil)
			client, err := createClient(cfg, handler)
			if err != nil {
				t.Fatalf("createClient: %v", err)
			}
			defer client.Close()

			registered := getClientByPtr(uintptr(client.coreClient))
			if registered == nil {
				t.Fatal("client not registered")
			}
			if got := registered.getMessageHandler(); got != handler {
				t.Fatalf("registered client handler = %p, want %p", got, handler)
			}
		})
	}
}

// TestBeginRequestRegistersAndTracksRequest verifies that new requests are visible to both the FFI callback and Close.
func TestBeginRequestRegistersAndTracksRequest(t *testing.T) {
	resultChannel := make(chan payload, 1)
	client := &baseClient{mu: &clientLock{}}

	client.mu.RLock()
	requestID := client.beginRequest(resultChannel)
	client.mu.RUnlock()

	registeredChannel, ok := takeRequest(requestID)
	if !ok {
		t.Fatal("expected request to be registered")
	}
	if registeredChannel != resultChannel {
		t.Fatal("registered channel does not match the result channel")
	}
}

// TestRequestRegistryClaimsEachRequestOnce verifies that claimed IDs cannot be claimed again.
func TestRequestRegistryClaimsEachRequestOnce(t *testing.T) {
	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)

	claimedChannel, ok := takeRequest(requestID)
	if !ok {
		t.Fatal("expected registered request to be claimed")
	}
	if claimedChannel != resultChannel {
		t.Fatal("claimed channel does not match the registered channel")
	}
	if _, ok := takeRequest(requestID); ok {
		t.Fatal("request must not be claimed twice")
	}
}

// TestRequestRegistryConcurrentClaimsHaveOneWinner verifies atomic request ownership.
func TestRequestRegistryConcurrentClaimsHaveOneWinner(t *testing.T) {
	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)
	const contenders = 32

	var claims atomic.Int32
	var wg sync.WaitGroup
	for range contenders {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if _, ok := takeRequest(requestID); ok {
				claims.Add(1)
			}
		}()
	}
	wg.Wait()

	if got := claims.Load(); got != 1 {
		t.Fatalf("expected exactly one claimant, got %d", got)
	}
}

func TestRequestRegistryConcurrentRegistrationsAreDistinct(t *testing.T) {
	const registrations = 256
	requestIDs := make(chan uintptr, registrations)
	var wg sync.WaitGroup

	for range registrations {
		wg.Add(1)
		go func() {
			defer wg.Done()
			requestIDs <- registerRequest(make(chan payload, 1))
		}()
	}
	wg.Wait()
	close(requestIDs)

	seen := make(map[uintptr]struct{}, registrations)
	for requestID := range requestIDs {
		if _, exists := seen[requestID]; exists {
			t.Fatalf("duplicate request ID %d", requestID)
		}
		seen[requestID] = struct{}{}
		if _, ok := takeRequest(requestID); !ok {
			t.Fatalf("request ID %d was not claimable", requestID)
		}
	}
}

func BenchmarkRequestRegistryParallel(b *testing.B) {
	b.ReportAllocs()
	b.RunParallel(func(pb *testing.PB) {
		for pb.Next() {
			requestID := registerRequest(make(chan payload, 1))
			if _, ok := takeRequest(requestID); !ok {
				b.Fatal("registered request was not claimable")
			}
		}
	})
}

// TestLateSuccessCallbackAfterCancellationIsDropped verifies that cancelled requests discard late successes.
func TestLateSuccessCallbackAfterCancellationIsDropped(t *testing.T) {
	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)
	client := &baseClient{mu: &clientLock{}}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	_, err := client.waitForResponse(ctx, requestID, resultChannel)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("expected context cancellation, got %v", err)
	}
	if _, ok := takeRequest(requestID); ok {
		t.Fatal("cancelled request must be removed from the registry")
	}

	// A late callback must not dereference a released Go pointer or panic.
	deliverSuccess(requestID, nil)
}

// TestLateFailureCallbackAfterCancellationIsDropped verifies that cancelled requests discard late failures.
func TestLateFailureCallbackAfterCancellationIsDropped(t *testing.T) {
	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)
	if _, ok := takeRequest(requestID); !ok {
		t.Fatal("expected cancellation to claim the registered request")
	}

	// A late failure callback must not attempt to resolve an obsolete request.
	deliverFailure(requestID, nil, 0)
}

// TestFailureCallbackDeliversCopiedError verifies that a registered request receives a converted Go error.
func TestFailureCallbackDeliversCopiedError(t *testing.T) {
	const disconnectErrorType = 3 // RequestErrorType::Disconnect

	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)
	borrowedMessage := []byte("connection lost\x00")

	callback := reflect.ValueOf(deliverFailure)
	cErrorMessage := unsafe.Pointer(&borrowedMessage[0])
	callbackMessage := reflect.NewAt(callback.Type().In(1), unsafe.Pointer(&cErrorMessage)).Elem()
	callbackErrorType := reflect.New(callback.Type().In(2)).Elem()
	callbackErrorType.SetUint(disconnectErrorType)

	callback.Call([]reflect.Value{
		reflect.ValueOf(requestID),
		callbackMessage,
		callbackErrorType,
	})
	clear(borrowedMessage)

	result := <-resultChannel
	if result.value != nil {
		t.Fatalf("expected failure without a response value, got %#v", result.value)
	}
	if result.error == nil {
		t.Fatal("expected a converted Go error")
	}
	var disconnectError *DisconnectError
	if !errors.As(result.error, &disconnectError) {
		t.Fatalf("expected DisconnectError, got %T", result.error)
	}
	if !strings.Contains(result.error.Error(), "connection lost") {
		t.Fatalf("expected error to contain copied C message, got %q", result.error)
	}
}

// TestWaitForResponseDiscardsCallbackWinningCancellation verifies cleanup when a callback claims first.
func TestWaitForResponseDiscardsCallbackWinningCancellation(t *testing.T) {
	resultChannel := make(chan payload)
	requestID := registerRequest(resultChannel)
	if _, ok := takeRequest(requestID); !ok {
		t.Fatal("expected callback to claim the registered request")
	}

	client := &baseClient{mu: &clientLock{}}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	_, err := client.waitForResponse(ctx, requestID, resultChannel)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("expected context cancellation, got %v", err)
	}

	delivered := make(chan struct{})
	go func() {
		resultChannel <- payload{}
		close(delivered)
	}()

	select {
	case <-delivered:
	case <-time.After(time.Second):
		t.Fatal("expected cancellation cleanup to drain the callback response")
	}
}

// TestLateSuccessCallbackAfterClientCloseIsDropped verifies that Close discards late successes.
func TestLateSuccessCallbackAfterClientCloseIsDropped(t *testing.T) {
	resultChannel := make(chan payload, 1)
	client := &baseClient{mu: &clientLock{}}
	requestID := client.beginRequest(resultChannel)

	client.failPendingRequests(NewClosingError("client closed"))
	result := <-resultChannel
	if result.error == nil {
		t.Fatal("expected close to fail the pending request")
	}
	if _, ok := takeRequest(requestID); ok {
		t.Fatal("closed request must be removed from the registry")
	}

	// A callback arriving after Close is discarded instead of touching Go memory.
	deliverSuccess(requestID, nil)
}

// TestDuplicateSuccessCallbackIsDropped verifies that only the first callback response is delivered.
func TestDuplicateSuccessCallbackIsDropped(t *testing.T) {
	resultChannel := make(chan payload, 1)
	requestID := registerRequest(resultChannel)

	deliverSuccess(requestID, nil)
	result := <-resultChannel
	if result.value != nil || result.error != nil {
		t.Fatalf("unexpected callback payload: %#v", result)
	}

	// The second callback is a no-op instead of a second send or a panic.
	deliverSuccess(requestID, nil)
}

func TestHandlePubSubCallbackCopiesBeforeReturnAndCapturesHandler(t *testing.T) {
	const callbackID = uintptr(0xA11CE)
	const providerResolverID = uintptr(0xB0B)
	if callbackID == providerResolverID {
		t.Fatal("test requires distinct callback and provider/resolver IDs")
	}
	client := &baseClient{
		mu:             &clientLock{},
		messageHandler: NewMessageHandler(nil, nil),
		resolverID:     providerResolverID,
	}
	registerClient(client, callbackID)

	message := []byte("message")
	channel := []byte("channel")
	pattern := []byte("pattern")
	if !handlePubSubCallback(
		callbackID,
		unsafe.Pointer(&message[0]),
		int64(len(message)),
		unsafe.Pointer(&channel[0]),
		int64(len(channel)),
		unsafe.Pointer(&pattern[0]),
		int64(len(pattern)),
	) {
		t.Fatal("valid callback payload was rejected")
	}

	// Rust may release its borrowed buffers and Close may unregister the client
	// as soon as the callback returns. Accepted delivery must use only copied
	// bytes and the already-captured handler.
	clear(message)
	clear(channel)
	clear(pattern)
	unregisterClient(callbackID)

	select {
	case received := <-client.messageHandler.GetQueue().WaitForMessage():
		if received.Message != "message" || received.Channel != "channel" {
			t.Fatalf("unexpected PubSub message: %#v", received)
		}
		if received.Pattern.IsNil() || received.Pattern.Value() != "pattern" {
			t.Fatalf("unexpected PubSub pattern: %#v", received.Pattern)
		}
	case <-time.After(time.Second):
		t.Fatal("valid PubSub callback was not delivered")
	}
}

func TestHandlePubSubCallbackRejectsInvalidPointersAndLengths(t *testing.T) {
	payload := []byte("payload")
	payloadPointer := unsafe.Pointer(&payload[0])
	validLength := int64(len(payload))
	overGoStringNCapacity := maxGoStringNLength + 1

	tests := map[string]struct {
		message, channel, pattern          unsafe.Pointer
		messageLen, channelLen, patternLen int64
	}{
		"zero callback":     {payloadPointer, payloadPointer, nil, validLength, validLength, 0},
		"nil message":       {nil, payloadPointer, nil, validLength, validLength, 0},
		"nil channel":       {payloadPointer, nil, nil, validLength, validLength, 0},
		"nil pattern":       {payloadPointer, payloadPointer, nil, validLength, validLength, 1},
		"negative message":  {payloadPointer, payloadPointer, nil, -1, validLength, 0},
		"negative channel":  {payloadPointer, payloadPointer, nil, validLength, -1, 0},
		"negative pattern":  {payloadPointer, payloadPointer, nil, validLength, validLength, -1},
		"oversized message": {payloadPointer, payloadPointer, nil, overGoStringNCapacity, validLength, 0},
		"oversized channel": {payloadPointer, payloadPointer, nil, validLength, overGoStringNCapacity, 0},
		"oversized pattern": {payloadPointer, payloadPointer, payloadPointer, validLength, validLength, overGoStringNCapacity},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			var output bytes.Buffer
			originalOutput := log.Writer()
			originalFlags := log.Flags()
			log.SetOutput(&output)
			log.SetFlags(0)
			t.Cleanup(func() {
				log.SetOutput(originalOutput)
				log.SetFlags(originalFlags)
			})

			callbackID := uintptr(1)
			if name == "zero callback" {
				callbackID = 0
			}
			if handlePubSubCallback(
				callbackID,
				test.message,
				test.messageLen,
				test.channel,
				test.channelLen,
				test.pattern,
				test.patternLen,
			) {
				t.Fatal("invalid callback payload was accepted")
			}
			if output.String() != "invalid PubSub callback payload\n" {
				t.Fatalf("unexpected invalid-payload log: %q", output.String())
			}
		})
	}
}

// TestClosedClientFailsOnlyItsOwnRequests verifies that Close fails the requests begun through any copy of the
// client (Client and ClusterClient embed a copy of the baseClient that createClient built) and no other requests.
func TestClosedClientFailsOnlyItsOwnRequests(t *testing.T) {
	built := &baseClient{mu: &clientLock{}}
	embedded := *built
	other := &baseClient{mu: &clientLock{}}

	ownChannel := make(chan payload, 1)
	otherChannel := make(chan payload, 1)
	ownID := embedded.beginRequest(ownChannel)
	otherID := other.beginRequest(otherChannel)
	unownedID := registerRequest(make(chan payload, 1))

	built.failPendingRequests(NewClosingError("client closed"))

	if result := <-ownChannel; result.error == nil {
		t.Fatal("expected close to fail the request begun through the embedded copy")
	}
	if _, ok := takeRequest(ownID); ok {
		t.Fatal("failed request must be removed from the registry")
	}
	if _, ok := takeRequest(otherID); !ok {
		t.Fatal("another client's request must stay pending")
	}
	if _, ok := takeRequest(unownedID); !ok {
		t.Fatal("a request without an owner must stay pending")
	}
}

// TestPendingCountFollowsClaims verifies that a pooled client's pending count drops back to zero whichever way its
// requests are claimed: by a reply, by a cancellation and by Close.
func TestPendingCountFollowsClaims(t *testing.T) {
	client := &baseClient{mu: newPooledClientLock()}
	replied := make(chan payload, 1)
	cancelled := make(chan payload, 1)
	closed := make(chan payload, 1)
	repliedID := client.beginRequest(replied)
	cancelledID := client.beginRequest(cancelled)
	client.beginRequest(closed)
	if got := client.mu.pending.Load(); got != 3 {
		t.Fatalf("pending = %d after three requests, want 3", got)
	}

	if _, ok := takeRequest(repliedID); !ok {
		t.Fatal("expected the reply to claim its request")
	}
	if got := client.mu.pending.Load(); got != 2 {
		t.Fatalf("pending = %d after a reply, want 2", got)
	}

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := client.waitForResponse(ctx, cancelledID, cancelled); err == nil {
		t.Fatal("expected a cancelled wait to fail")
	}
	if got := client.mu.pending.Load(); got != 1 {
		t.Fatalf("pending = %d after a cancellation, want 1", got)
	}

	client.mu.Lock()
	client.failPendingRequests(NewClosingError("client closed"))
	client.mu.Unlock()
	if result := <-closed; result.error == nil {
		t.Fatal("expected Close to fail the last request")
	}
	if got := client.mu.pending.Load(); got != 0 {
		t.Fatalf("pending = %d after Close, want 0", got)
	}
}

// TestFailPendingRequestsWithNothingPendingTakesNoShardLock verifies that returning a pooled client with nothing in
// flight does not scan the registry: it completes while every shard is locked.
func TestFailPendingRequestsWithNothingPendingTakesNoShardLock(t *testing.T) {
	client := &baseClient{mu: newPooledClientLock()}
	for i := range requestRegistry {
		requestRegistry[i].mu.Lock()
	}
	done := make(chan struct{})
	go func() {
		client.mu.Lock()
		client.failPendingRequests(NewClosingError("client closed"))
		client.mu.Unlock()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Error("failPendingRequests with nothing pending waited for a shard lock")
	}
	for i := range requestRegistry {
		requestRegistry[i].mu.Unlock()
	}
	<-done
}

// BenchmarkReleaseWithOtherClientsPending measures failPendingRequests for a pooled client with nothing in flight
// while 366 requests of another client are pending: the cost of returning a pooled client under load.
func BenchmarkReleaseWithOtherClientsPending(b *testing.B) {
	other := &baseClient{mu: &clientLock{}}
	ids := make([]uintptr, 366)
	for i := range ids {
		ids[i] = other.beginRequest(make(chan payload, 1))
	}
	client := &baseClient{mu: newPooledClientLock()}
	err := NewClosingError("pooled client was returned to the pool")
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		client.mu.Lock()
		client.failPendingRequests(err)
		client.mu.Unlock()
	}
	b.StopTimer()
	for _, id := range ids {
		takeRequest(id)
	}
}

// TestRequestRegistryRejectsStaleIDAfterSlotReuse verifies that the ID of a claimed request does not claim the next
// request that reuses its slot.
func TestRequestRegistryRejectsStaleIDAfterSlotReuse(t *testing.T) {
	staleID := registerRequest(make(chan payload, 1))
	staleShard, staleIndex, _ := splitRequestID(staleID)
	if _, ok := takeRequest(staleID); !ok {
		t.Fatal("expected registered request to be claimed")
	}

	for range 100 * requestRegistryShardCount {
		requestID := registerRequest(make(chan payload, 1))
		shard, index, _ := splitRequestID(requestID)
		if shard != staleShard || index != staleIndex {
			takeRequest(requestID)
			continue
		}
		if requestID == staleID {
			t.Fatal("a reused slot must get a new request ID")
		}
		if _, ok := takeRequest(staleID); ok {
			t.Fatal("a stale request ID must not claim the request that reuses its slot")
		}
		if _, ok := takeRequest(requestID); !ok {
			t.Fatal("expected the request that reuses the slot to be claimed")
		}
		return
	}
	t.Fatal("the slot was never reused")
}
