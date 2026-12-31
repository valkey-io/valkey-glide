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

// ClientSideCache represents configuration for client-side caching with TTL-based expiration.
//
// This struct configures a local cache that stores read command responses
// on the client side to reduce network round-trips and server load. The cache
// uses Time-To-Live (TTL) based expiration, where entries are automatically
// removed after a specified duration.
//
// Important:
//   - By default, entries expire by TTL only, so cached values may become stale if
//     updated on the server before the TTL expires. To have the server invalidate
//     entries when keys change, enable ServerAssisted (see WithServerAssisted).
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
	// ElastiCache Serverless does not support CLIENT TRACKING, so client creation fails
	// if this is enabled there. Without invalidation, a cached value can be stale for
	// up to EntryTtlMs after the key changes on the server, so choose a TTL no longer
	// than the staleness you can accept. With an EntryTtlMs of 0, entries are never
	// refreshed until evicted.
	ServerAssisted bool
}

// NewClientSideCache creates a new ClientSideCache configuration with an auto-generated unique ID.
//
// This function configures a local cache that stores read command responses
// on the client side to reduce network round-trips and server load. The cache
// uses Time-To-Live (TTL) based expiration, where entries are automatically
// removed after a specified duration.
//
// Important:
//   - By default, entries expire by TTL only, so cached values may become stale if
//     updated on the server before the TTL expires. To have the server invalidate
//     entries when keys change, enable ServerAssisted (see WithServerAssisted).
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

// toProtobuf converts the ClientSideCache configuration to protobuf format.
// This method is used internally to serialize the cache configuration for
// communication with the Rust core.
func (c *ClientSideCache) toProtobuf() *protobuf.ClientSideCache {
	protoCache := &protobuf.ClientSideCache{
		CacheId:        c.cacheId,
		MaxCacheKb:     c.MaxCacheKb,
		EntryTtlMs:     c.EntryTtlMs,
		EnableMetrics:  c.EnableMetrics,
		ServerAssisted: c.ServerAssisted,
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
