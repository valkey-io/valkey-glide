// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package internal

import (
	"errors"
	"reflect"
	"testing"
)

// typedError stands in for the typed errors a batch entry can hold, such as *DisconnectError.
type typedError struct{}

func (*typedError) Error() string { return "connection lost" }

func TestConverterAndTypeCheckerPassesErrorsThrough(t *testing.T) {
	converter := func(any) (any, error) {
		t.Fatal("an error result must not be converted")
		return nil, nil
	}
	for _, entry := range []error{errors.New("WRONGTYPE"), &typedError{}} {
		got, err := ConverterAndTypeChecker(entry, reflect.String, false, converter)
		if err != nil || got != entry {
			t.Errorf("ConverterAndTypeChecker(%T) = (%v, %v), want (%v, nil)", entry, got, err, entry)
		}
	}
}
