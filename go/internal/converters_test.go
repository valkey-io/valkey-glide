// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/valkey-io/valkey-glide/go/v2/models"
)

func TestConvertScanResult(t *testing.T) {
	tests := []struct {
		name    string
		reply   any
		want    models.ScanResult
		wantErr string
	}{
		{
			"string cursor and elements",
			[]any{"0", []any{"a"}},
			models.ScanResult{Cursor: models.NewCursorFromString("0"), Data: []string{"a"}},
			"",
		},
		{"one element", []any{"0"}, models.ScanResult{}, "unexpected length of scan reply: 1, expected: 2"},
		{"integer cursor", []any{int64(0), []any{}}, models.ScanResult{}, "unexpected type of scan cursor: int64"},
		{"integer element", []any{"0", []any{int64(1)}}, models.ScanResult{}, "unexpected type of array element: int64"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := ConvertScanResult(tt.reply)
			if tt.wantErr != "" {
				assert.ErrorContains(t, err, tt.wantErr)
			} else {
				assert.NoError(t, err)
			}
			assert.Equal(t, tt.want, got)
		})
	}
}
