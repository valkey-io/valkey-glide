// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package config

import (
	"fmt"

	"github.com/google/uuid"
	"github.com/valkey-io/valkey-glide/go/v2/internal/protobuf"
)

// EvictionPolicy represents the eviction policy for client-side cache entries.
// When the cache reaches its maximum size, it must evict existing entries to make room for new ones.
type EvictionPolicy int

const (
	// EvictionPolicyLRU (Least Recently Used) evicts the least recently accessed entry.
	// Best for recency-biased workloads like event streams and job queues.
	EvictionPolicyLRU EvictionPolicy = 0
	// EvictionPolicyLFU (Least Frequently Used) evicts the least frequently accessed entry.
	// Best for frequency-biased workloads like user profiles and product catalogs.
	EvictionPolicyLFU EvictionPolicy = 1
)

// String returns the string representation of the EvictionPolicy.
func (e EvictionPolicy) String() string {
	switch e {
	case EvictionPolicyLRU:
		return "LRU"
	case EvictionPolicyLFU:
		return "LFU"
	default:
		return fmt.Sprintf("EvictionPolicy(%d)", int(e))
	}
}

// ClientSideCache represents configuration for client-side caching.
//
// This struct configures a local cache that stores read command responses
// on the client side to reduce network round-trips and server load. Entries
// expire after a configurable Time-To-Live (TTL) and, when ServerAssisted is
// enabled, are also invalidated as soon as the server reports that the key changed.
//
// Important:
//   - Without ServerAssisted, the cache is TTL-based only: cached values may become
//     stale if they are updated on the server before the TTL expires.
//   - With ServerAssisted, GLIDE enables server-assisted client-side caching
//     (CLIENT TRACKING ON BCAST, RESP3 only) and the server broadcasts an invalidation
//     message whenever a tracked key is modified, so cached values are evicted promptly.
//     By default every key is tracked; TrackingPrefix restricts tracking (and caching)
//     to a single key namespace.
//   - Currently, Glide's client-side cache supports lazy eviction only. Expired entries
//     are removed only when accessed after their TTL has expired. There is no proactive
//     background cleanup of expired entries.
//   - Currently, only read commands that retrieve entire values are cached (GET, MGET, HGETALL, SMEMBERS).
//   - An MGET response may combine locally cached values with values fetched from the server, so it does not
//     provide an atomic snapshot across all keys.
type ClientSideCache struct {
	// cacheId is a unique identifier for the cache instance, used internally to
	// identify the cache in the Rust core. Multiple clients sharing the same
	// ClientSideCache instance will use the same cacheId and therefore share
	// cached data and metrics.
	cacheId string

	// MaxCacheKb is the maximum size of the cache in kilobytes (KB).
	// This limits the total memory used by cached keys and values.
	// When this limit is reached, entries are evicted based on the eviction policy.
	MaxCacheKb uint64

	// EntryTtlMs is the Time-To-Live for cached entries in milliseconds.
	// After this duration, entries automatically expire and are removed from the cache.
	// Set to 0 to disable TTL expiration (entries remain until evicted or invalidated).
	EntryTtlMs uint64

	// EvictionPolicy is the policy for evicting entries when the cache reaches its maximum size.
	// If nil, the default policy of LRU will be used.
	EvictionPolicy *EvictionPolicy

	// EnableMetrics enables collection of cache metrics such as hit/miss rates.
	EnableMetrics bool

	// ServerAssisted specifies whether to enable server-assisted client-side caching.
	//
	// When enabled, GLIDE sends CLIENT TRACKING ON BCAST during connection setup
	// and the server sends invalidation messages when tracked keys are modified.
	// Requires RESP3 protocol.
	//
	// The tracking state is owned by the client: do not issue RESET or CLIENT TRACKING
	// manually on a client with server-assisted caching, because that stops the
	// invalidations while the cache keeps serving its entries.
	ServerAssisted bool

	// TrackingPrefix restricts server-assisted tracking to keys that start with this prefix.
	// nil (the default) means no prefix is set and every key is tracked; use WithTrackingPrefix
	// to set it and assign nil to remove it. An empty prefix, or a prefix without ServerAssisted,
	// makes client creation fail.
	//
	// When set, GLIDE sends CLIENT TRACKING ON BCAST PREFIX <prefix> on every connection
	// (including reconnections and every cluster node), so the server only broadcasts
	// invalidations for keys under the prefix. The local cache stores only keys that start
	// with the prefix; keys outside it are always fetched from the server, are never cached
	// (so they can never be stale) and do not count towards the cache metrics. An MGET
	// mixing tracked and untracked keys still returns the full ordered result and only the
	// tracked keys are stored. Matching is a byte-wise, case-sensitive starts-with check;
	// a key equal to the prefix is tracked. Without a prefix the server broadcasts an
	// invalidation for every key written by any client, which does not scale when the
	// cached working set is a small part of the keyspace.
	//
	// Requires ServerAssisted to be enabled (and therefore RESP3). The prefix is fixed for
	// the lifetime of the client and cannot be changed after connecting; clients sharing
	// the same ClientSideCache instance must use the same prefix.
	TrackingPrefix *string
}

// NewClientSideCache creates a new ClientSideCache configuration with an auto-generated unique ID.
//
// This function configures a local cache that stores read command responses
// on the client side to reduce network round-trips and server load. Entries
// expire after the given TTL. Call WithServerAssisted(true) to additionally
// have the server invalidate cached keys as soon as they are modified, and
// WithTrackingPrefix to limit tracking and caching to a single key namespace.
//
// Important:
//   - Without server-assisted caching, the cache is TTL-based only: cached values may
//     become stale if they are updated on the server before the TTL expires.
//   - With server-assisted caching (RESP3 only), the server broadcasts an invalidation
//     message whenever a tracked key is modified and the entry is evicted promptly.
//   - Currently, Glide's client-side cache supports lazy eviction only. Expired entries
//     are removed only when accessed after their TTL has expired. There is no proactive
//     background cleanup of expired entries.
//   - Currently, only read commands that retrieve entire values are cached (GET, MGET, HGETALL, SMEMBERS).
//   - An MGET response may combine locally cached values with values fetched from the server, so it does not
//     provide an atomic snapshot across all keys.
//
// Note: In order for 2 clients to share the same cache, they must be
// created with the same ClientSideCache instance.
//   - Clients with different ClientSideCache instances will have separate caches,
//     even if the configurations are identical.
//   - Clients using different db's cannot share the same cache.
//   - Clients using different ACL users cannot share the same cache.
//   - Clients sharing a cache must use the same TrackingPrefix; creating a client with a
//     different prefix for an already registered cache fails.
//
// Parameters:
//   - maxCacheKb: Maximum size of the cache in kilobytes (KB). Must be positive.
//   - entryTtlMs: Time-To-Live for cached entries in milliseconds. Set to 0 to disable TTL expiration.
//
// Returns:
//   - *ClientSideCache: A new ClientSideCache instance with auto-generated cache ID.
//   - error: An error if maxCacheKb is 0.
//
// Example:
//
//	cache, err := NewClientSideCache(1024, 60000) // 1 MB cache, 1 minute TTL
//	if err != nil {
//	    log.Fatal(err)
//	}
//	cache.WithEvictionPolicy(EvictionPolicyLRU).WithMetrics(true)
//	// Only track and cache keys under "user:" with server-assisted invalidation:
//	cache.WithServerAssisted(true).WithTrackingPrefix("user:")
func NewClientSideCache(maxCacheKb uint64, entryTtlMs uint64) (*ClientSideCache, error) {
	if maxCacheKb == 0 {
		return nil, fmt.Errorf("maxCacheKb must be positive")
	}

	return &ClientSideCache{
		cacheId:        uuid.New().String(),
		MaxCacheKb:     maxCacheKb,
		EntryTtlMs:     entryTtlMs,
		EvictionPolicy: nil,
		EnableMetrics:  false,
		ServerAssisted: false,
		TrackingPrefix: nil,
	}, nil
}

// WithEvictionPolicy sets the eviction policy for the cache.
// Returns the same ClientSideCache instance for method chaining.
func (c *ClientSideCache) WithEvictionPolicy(policy EvictionPolicy) *ClientSideCache {
	c.EvictionPolicy = &policy
	return c
}

// WithMetrics enables or disables cache metrics collection.
// Returns the same ClientSideCache instance for method chaining.
func (c *ClientSideCache) WithMetrics(enable bool) *ClientSideCache {
	c.EnableMetrics = enable
	return c
}

// WithServerAssisted enables or disables server-assisted client-side caching.
// Returns the same ClientSideCache instance for method chaining.
func (c *ClientSideCache) WithServerAssisted(enable bool) *ClientSideCache {
	c.ServerAssisted = enable
	return c
}

// WithTrackingPrefix restricts server-assisted tracking and caching to keys that start with prefix.
//
// With a prefix, the server only broadcasts invalidations for keys under that prefix
// (CLIENT TRACKING ON BCAST PREFIX <prefix>), and the local cache only stores such keys.
// Keys outside the prefix are always fetched from the server and are never cached, so they
// can never be stale. The prefix is fixed for the lifetime of the client, and clients sharing
// the same ClientSideCache instance must use the same prefix.
//
// Requires ServerAssisted to be enabled (RESP3). A prefix without ServerAssisted, or an
// empty prefix, makes client creation fail. To track all keys, do not call WithTrackingPrefix;
// to remove a prefix that was already set, assign nil to TrackingPrefix.
//
// Returns the same ClientSideCache instance for method chaining.
func (c *ClientSideCache) WithTrackingPrefix(prefix string) *ClientSideCache {
	c.TrackingPrefix = &prefix
	return c
}

// toProtobuf converts the ClientSideCache configuration to protobuf format.
// This method is used internally to serialize the cache configuration for
// communication with the Rust core.
//
// It only translates Go types: a prefix that was set is sent as its raw bytes, an empty one
// included, and a nil prefix leaves the optional field unset. The configuration rules (a
// prefix requires ServerAssisted and must not be empty) are enforced by the Rust core when
// the client is created.
func (c *ClientSideCache) toProtobuf() *protobuf.ClientSideCache {
	protoCache := &protobuf.ClientSideCache{
		CacheId:        c.cacheId,
		MaxCacheKb:     c.MaxCacheKb,
		EntryTtlMs:     c.EntryTtlMs,
		EnableMetrics:  c.EnableMetrics,
		ServerAssisted: c.ServerAssisted,
	}

	if c.TrackingPrefix != nil {
		// A non-nil slice keeps an empty prefix present in the request, so the core rejects it.
		// Not []byte(s): the spec does not guarantee a non-nil slice for an empty string.
		protoCache.TrackingPrefix = append([]byte{}, *c.TrackingPrefix...)
	}

	if c.EvictionPolicy != nil {
		switch *c.EvictionPolicy {
		case EvictionPolicyLRU:
			policy := protobuf.EvictionPolicy_LRU
			protoCache.EvictionPolicy = &policy
		case EvictionPolicyLFU:
			policy := protobuf.EvictionPolicy_LFU
			protoCache.EvictionPolicy = &policy
		}
	}

	return protoCache
}
