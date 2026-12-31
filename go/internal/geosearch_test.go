// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import "testing"

func TestConvertLocationArrayResponseMalformed(t *testing.T) {
	for _, tt := range []struct {
		name string
		data any
	}{
		{"non-array response", "Catania"},
		{"invalid member", []any{int64(1)}},
		{"missing details", []any{[]any{"Catania"}}},
		{"invalid name", []any{[]any{nil, []any{}}}},
		{"invalid details", []any{[]any{"Catania", false}}},
		{"invalid detail", []any{[]any{"Catania", []any{"unknown"}}}},
		{"short coordinates", []any{[]any{"Catania", []any{[]any{15.0}}}}},
		{"invalid longitude", []any{[]any{"Catania", []any{[]any{nil, 37.0}}}}},
		{"invalid latitude", []any{[]any{"Catania", []any{[]any{15.0, nil}}}}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			if _, err := ConvertLocationArrayResponse(tt.data); err == nil {
				t.Fatal("expected an error for a malformed GEOSEARCH response")
			}
		})
	}
}
