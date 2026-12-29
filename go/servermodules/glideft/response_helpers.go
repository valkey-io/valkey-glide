// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glideft

import (
	"errors"
	"fmt"
	"strconv"

	"github.com/valkey-io/valkey-glide/go/v2/internal"
	"github.com/valkey-io/valkey-glide/go/v2/models"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

func toStringResult(result any, err error) (string, error) {
	if err != nil {
		return models.DefaultStringResponse, err
	}
	if result == nil {
		return models.DefaultStringResponse, nil
	}
	s, ok := result.(string)
	if !ok {
		return models.DefaultStringResponse, fmt.Errorf("unexpected response type: %T, expected string", result)
	}
	return s, nil
}

func toStringSliceResult(result any, err error) ([]string, error) {
	if err != nil {
		return nil, err
	}
	if result == nil {
		return nil, nil
	}
	arr, ok := result.([]any)
	if !ok {
		return nil, fmt.Errorf("unexpected response type: %T, expected []any", result)
	}
	strs := make([]string, 0, len(arr))
	for _, v := range arr {
		s, ok := v.(string)
		if !ok {
			return nil, fmt.Errorf("unexpected element type: %T, expected string", v)
		}
		strs = append(strs, s)
	}
	return strs, nil
}

func toStringMapResult(result any, err error) (map[string]string, error) {
	if err != nil {
		return nil, err
	}
	if result == nil {
		return nil, nil
	}
	m, ok := result.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("unexpected response type: %T, expected map[string]any", result)
	}
	strMap := make(map[string]string, len(m))
	for k, v := range m {
		s, ok := v.(string)
		if !ok {
			return nil, fmt.Errorf("unexpected map value type for key %q: %T, expected string", k, v)
		}
		strMap[k] = s
	}
	return strMap, nil
}

func toMapResult(result any, err error) (map[string]any, error) {
	if err != nil {
		return nil, err
	}
	if result == nil {
		return nil, nil
	}
	if m, ok := result.(map[string]any); ok {
		return m, nil
	}
	arr, ok := result.([]any)
	if !ok {
		return nil, fmt.Errorf("unexpected response type: %T, expected map or array", result)
	}
	return models.FlatArrayToMap(arr), nil
}

// parseFtSearchResponse parses the FT.SEARCH reply into an FtSearchResult. The documents keep
// the server's order because FtSearch asks the client for ordered maps (internal.WithOrderedMaps).
func parseFtSearchResponse(result any, err error, opts *options.FtSearchOptions) (models.FtSearchResult, error) {
	if err != nil {
		return models.FtSearchResult{}, err
	}
	if result == nil {
		return models.FtSearchResult{}, nil
	}

	arr, ok := result.([]any)
	if !ok {
		return models.FtSearchResult{}, fmt.Errorf("unexpected FT.SEARCH response type: %T, expected []any", result)
	}
	if len(arr) == 0 {
		return models.FtSearchResult{}, errors.New("unexpected FT.SEARCH response: empty array")
	}

	// Element [0]: total count
	count, ok := arr[0].(int64)
	if !ok {
		return models.FtSearchResult{}, fmt.Errorf("unexpected FT.SEARCH count type: %T, expected int64", arr[0])
	}

	// LIMIT 0 0: single-element array [count]
	if len(arr) == 1 {
		return models.FtSearchResult{TotalResults: count}, nil
	}

	// Element [1]: documents, in server order
	entries, ok := orderedEntries(arr[1])
	if !ok {
		return models.FtSearchResult{}, fmt.Errorf("unexpected FT.SEARCH documents type: %T, expected a map", arr[1])
	}

	withScores := opts != nil && opts.WithScores
	withSortKeys := opts != nil && opts.WithSortKeys
	docs := make([]models.FtSearchDocument, 0, len(entries))
	for _, entry := range entries {
		doc, err := parseFtSearchDocumentValue(entry.Key, entry.Value, withScores, withSortKeys)
		if err != nil {
			return models.FtSearchResult{}, err
		}
		docs = append(docs, doc)
	}
	return models.FtSearchResult{TotalResults: count, Documents: docs}, nil
}

// orderedEntries returns the entries of a map reply. A map[string]any (from a client that
// ignored internal.WithOrderedMaps) has no server order left, so its entries come in map order.
func orderedEntries(v any) ([]internal.MapEntry, bool) {
	switch m := v.(type) {
	case []internal.MapEntry:
		return m, true
	case map[string]any:
		entries := make([]internal.MapEntry, 0, len(m))
		for k, val := range m {
			entries = append(entries, internal.MapEntry{Key: k, Value: val})
		}
		return entries, true
	}
	return nil, false
}

// fieldMap returns a document's fields as a map, or an empty map when it has none.
func fieldMap(v any) map[string]any {
	entries, _ := orderedEntries(v)
	fields := make(map[string]any, len(entries))
	for _, entry := range entries {
		fields[entry.Key] = entry.Value
	}
	return fields
}

func parseFtSearchDocumentValue(key string, val any, withScores, withSortKeys bool) (models.FtSearchDocument, error) {
	doc := models.FtSearchDocument{Key: key}

	if !withScores && !withSortKeys {
		doc.Fields = fieldMap(val)
		return doc, nil
	}

	tuple, ok := val.([]any)
	if !ok {
		return models.FtSearchDocument{}, fmt.Errorf(
			"expected a tuple-shaped value for doc %q (WithScores=%v, WithSortKeys=%v), got %T",
			key, withScores, withSortKeys, val,
		)
	}

	switch len(tuple) {
	case 2:
		if withScores {
			score, err := parseFtScore(key, tuple[0])
			if err != nil {
				return models.FtSearchDocument{}, err
			}
			doc.Score = &score
		} else if sk, ok := tuple[0].(string); ok {
			doc.SortKey = sk
		}
		doc.Fields = fieldMap(tuple[1])
	case 3:
		score, err := parseFtScore(key, tuple[0])
		if err != nil {
			return models.FtSearchDocument{}, err
		}
		doc.Score = &score
		if sk, ok := tuple[1].(string); ok {
			doc.SortKey = sk
		}
		doc.Fields = fieldMap(tuple[2])
	default:
		return models.FtSearchDocument{}, fmt.Errorf(
			"unexpected tuple length %d for doc %q (WithScores=%v, WithSortKeys=%v)",
			len(tuple), key, withScores, withSortKeys,
		)
	}
	return doc, nil
}

func parseFtScore(key string, v any) (float64, error) {
	s, ok := v.(string)
	if !ok {
		return 0, fmt.Errorf("unexpected score type for doc %q: %T, expected string", key, v)
	}
	score, err := strconv.ParseFloat(s, 64)
	if err != nil {
		return 0, fmt.Errorf("unparseable score %q for doc %q: %w", s, key, err)
	}
	return score, nil
}

// parseFtAggregateResponse parses the generic response from FT.AGGREGATE.
func parseFtAggregateResponse(result any, err error) ([]map[string]any, error) {
	if err != nil {
		return nil, err
	}
	if result == nil {
		return nil, nil
	}

	arr, ok := result.([]any)
	if !ok {
		return nil, fmt.Errorf("unexpected FT.AGGREGATE response type: %T, expected []any", result)
	}

	if len(arr) == 0 {
		return nil, nil
	}

	results := make([]map[string]any, 0, len(arr))
	for _, row := range arr {
		m, ok := row.(map[string]any)
		if !ok {
			return nil, fmt.Errorf("unexpected FT.AGGREGATE row type: %T", row)
		}
		results = append(results, m)
	}
	return results, nil
}

func parseCursorWrappedAggregateResponse(result any, err error) ([]map[string]any, int64, error) {
	if err != nil {
		return nil, 0, err
	}
	if result == nil {
		return nil, 0, errors.New("unexpected WITHCURSOR response: nil")
	}

	arr, ok := result.([]any)
	if !ok {
		return nil, 0, fmt.Errorf("unexpected WITHCURSOR response type: %T, expected []any", result)
	}
	if len(arr) != 2 {
		return nil, 0, fmt.Errorf(
			"unexpected WITHCURSOR response: expected a 2-element [rows, cursorId] array, got %d elements",
			len(arr),
		)
	}

	cursorID, ok := arr[1].(int64)
	if !ok {
		return nil, 0, fmt.Errorf("unexpected WITHCURSOR cursorId type: %T, expected int64", arr[1])
	}

	rows, err := parseFtAggregateResponse(arr[0], nil)
	if err != nil {
		return nil, 0, err
	}
	return rows, cursorID, nil
}
