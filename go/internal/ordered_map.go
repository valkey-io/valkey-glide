// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import "context"

// MapEntry is one key/value pair of a map reply, in the order the server sent it.
type MapEntry struct {
	Key   string
	Value any
}

type orderedMapsKey struct{}

// WithOrderedMaps returns a context that makes CustomCommand decode every map in the reply
// as a []MapEntry in server order instead of a map[string]any. Server-module packages use it
// for replies whose map order carries meaning, such as the FT.SEARCH documents. Do not use it
// for a cluster command whose reply is a map of per-node values: ClusterValue treats only a
// map[string]any as a multi-node reply.
func WithOrderedMaps(ctx context.Context) context.Context {
	return context.WithValue(ctx, orderedMapsKey{}, struct{}{})
}

// OrderedMaps reports whether ctx was returned by WithOrderedMaps.
func OrderedMaps(ctx context.Context) bool {
	return ctx.Value(orderedMapsKey{}) != nil
}
