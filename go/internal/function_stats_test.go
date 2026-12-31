// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import (
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/valkey-io/valkey-glide/go/v2/models"
)

func TestConvertFunctionStatsResponse(t *testing.T) {
	got, err := ConvertFunctionStatsResponse(map[string]any{
		"engines": map[string]any{"LUA": map[string]any{"functions_count": int64(2), "libraries_count": int64(1)}},
		"running_script": map[string]any{
			"name":        "read",
			"command":     []any{"FCALL_RO", "read", "0", ""},
			"duration_ms": int64(42),
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	want := models.FunctionStatsResult{
		Engines: map[string]models.Engine{"LUA": {Language: "LUA", FunctionCount: 2, LibraryCount: 1}},
		RunningScript: models.RunningScript{
			Name: "read", Cmd: "FCALL_RO", Args: []string{"read", "0", ""}, Duration: 42 * time.Millisecond,
		},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v, want %#v", got, want)
	}
}

func TestConvertFunctionStatsResponseInvalidRunningScript(t *testing.T) {
	for _, tt := range []struct {
		name  string
		field string
		value any
	}{
		{"missing name", "name", nil},
		{"invalid name", "name", int64(1)},
		{"missing command", "command", nil},
		{"scalar command", "command", "FCALL"},
		{"empty command", "command", []any{}},
		{"invalid argument", "command", []any{"FCALL", int64(1)}},
		{"missing duration", "duration_ms", nil},
		{"invalid duration", "duration_ms", "42"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			script := map[string]any{
				"name":        "fn",
				"command":     []any{"FCALL", "fn", "0"},
				"duration_ms": int64(42),
			}
			if tt.value == nil {
				delete(script, tt.field)
			} else {
				script[tt.field] = tt.value
			}
			_, err := ConvertFunctionStatsResponse(map[string]any{"running_script": script})
			if err == nil || !strings.Contains(err.Error(), tt.field) {
				t.Fatalf("expected an error for %s, got %v", tt.field, err)
			}
		})
	}
}
