// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/valkey-io/valkey-glide/go/v2/constants"
	"github.com/valkey-io/valkey-glide/go/v2/interfaces"
	"github.com/valkey-io/valkey-glide/go/v2/models"
	"github.com/valkey-io/valkey-glide/go/v2/options"
)

// General function type that deals with context
type contextFn func(context.Context)

// check if sliceA is a subset of sliceB
func isSubset[T comparable](sliceA []T, sliceB []T) bool {
	setB := make(map[T]struct{})
	for _, v := range sliceB {
		setB[v] = struct{}{}
	}
	for _, v := range sliceA {
		if _, found := setB[v]; !found {
			return false
		}
	}
	return true
}

func convertMapKeysAndValuesToLists(m map[string]string) ([]string, []string) {
	keys := make([]string, 0)
	values := make([]string, 0)
	for key, value := range m {
		keys = append(keys, key)
		values = append(values, value)
	}
	return keys, values
}

func GenerateLuaLibCode(libName string, functions map[string]string, readonly bool) string {
	var code strings.Builder

	// Write header
	code.WriteString("#!lua name=")
	code.WriteString(libName)
	code.WriteString("\n")

	// Write each function
	for name, function := range functions {
		code.WriteString("redis.register_function{ function_name = '")
		code.WriteString(name)
		code.WriteString("', callback = function(keys, args) ")
		code.WriteString(function)
		code.WriteString(" end")

		if readonly {
			code.WriteString(", flags = { 'no-writes' }")
		}
		code.WriteString(" }\n")
	}

	return code.String()
}

func createLuaLibWithLongRunningFunction(libName, funcName string, timeout int, readOnly bool) string {
	var code strings.Builder

	// Write header
	code.WriteString("#!lua name=")
	code.WriteString(libName)
	code.WriteString("\n")

	// Write function definition
	code.WriteString("local function ")
	code.WriteString(libName)
	code.WriteString("_")
	code.WriteString(funcName)
	code.WriteString("(keys, args)\n")
	code.WriteString("  local started = tonumber(redis.pcall('time')[1])\n")
	// fun fact - redis does no writes if 'no-writes' flag is set
	code.WriteString("  redis.pcall('set', keys[1], 42)\n")
	code.WriteString("  while (true) do\n")
	code.WriteString("    local now = tonumber(redis.pcall('time')[1])\n")
	code.WriteString("    if now > started + ")
	code.WriteString(strconv.Itoa(timeout))
	code.WriteString(" then\n")
	code.WriteString("      return 'Timed out ")
	code.WriteString(strconv.Itoa(timeout))
	code.WriteString(" sec'\n")
	code.WriteString("    end\n")
	code.WriteString("  end\n")
	code.WriteString("  return 'OK'\n")
	code.WriteString("end\n")

	// Write function registration
	code.WriteString("redis.register_function{\n")
	code.WriteString("function_name='")
	code.WriteString(funcName)
	code.WriteString("',\n")
	code.WriteString("callback=")
	code.WriteString(libName)
	code.WriteString("_")
	code.WriteString(funcName)
	if readOnly {
		code.WriteString(",\nflags={ 'no-writes' }\n")
	} else {
		code.WriteString("\n")
	}
	code.WriteString("}")

	return code.String()
}

func CreateLongRunningLuaScript(timeout int, readonly bool) string {
	var code strings.Builder

	// Write header
	if readonly {
		code.WriteString("  local started = tonumber(redis.pcall('time')[1])\n" +
			"  while (true) do\n" +
			"    local now = tonumber(redis.pcall('time')[1])\n" +
			"    if now > started + ")
		code.WriteString(strconv.Itoa(timeout))
		code.WriteString(" then\n" +
			"      return 'Timed out ")
		code.WriteString(strconv.Itoa(timeout))
		code.WriteString(" sec'\n" +
			"    end\n" +
			"  end\n")
	} else {
		code.WriteString("redis.call('SET', KEYS[1], 'value')\n" +
			"  local start = redis.call('time')[1]\n" +
			"  while redis.call('time')[1] - start < ")
		code.WriteString(strconv.Itoa(timeout))
		code.WriteString(" do\n" +
			"      redis.call('SET', KEYS[1], 'value')\n" +
			"   end\n")
	}

	return code.String()
}

// lowerBusyReplyThreshold sets lua-time-limit (called busy-reply-threshold since 7.0) to 100 ms on every node the
// client's CONFIG SET reaches, and restores the old value when the test ends. While a script runs, the server reads
// no other command until the script has run this long, 5 s by default. That matches the default request timeout, so
// a SCRIPT KILL sent just after the script starts can lose its OK to the client timeout.
// The cleanup keeps the t passed in because testify swaps suite.T() before cleanups run.
func lowerBusyReplyThreshold(t *testing.T, client interface {
	ConfigGet(ctx context.Context, parameters []string) (map[string]string, error)
	ConfigSet(ctx context.Context, parameters map[string]string) (string, error)
},
) {
	old, err := client.ConfigGet(context.Background(), []string{"lua-time-limit"})
	require.NoError(t, err)
	_, err = client.ConfigSet(context.Background(), map[string]string{"lua-time-limit": "100"})
	require.NoError(t, err)
	t.Cleanup(func() {
		_, err := client.ConfigSet(context.Background(), old)
		assert.NoError(t, err)
	})
}

// This function wrapper makes it more convenient to generate context with timeouts
// and performs timeout checking.
//
// Note:
//
//	When ctx reaches tihe timeout, it DOES NOT stop execution of the test inside the
//	goroutine. However, if the test has additional commands to execute after timing out,
//	the timed out ctx will tell executeWithRoute to not run additional commands.
func RunWithTimeout(t assert.TestingT, requestedTimeout time.Duration, longTest contextFn) {
	done := make(chan bool)

	ctx, cancel := context.WithTimeout(context.Background(), requestedTimeout)
	defer cancel()

	go func() {
		longTest(ctx)
		done <- true
	}()

	select {
	case <-ctx.Done():
		assert.Fail(t, "Timeout exceeded")
	case <-done:
	}
}

// Verifies that the given client is connected.
func assertConnected(t *testing.T, client interface{}) {
	ctx := context.Background()
	var result interface{}
	var err error

	switch c := client.(type) {
	case interfaces.GlideClientCommands:
		result, err = c.Ping(ctx)
	case interfaces.GlideClusterClientCommands:
		result, err = c.Ping(ctx)
	default:
		require.Fail(t, "unsupported client type")
		return
	}

	require.NoError(t, err)
	require.Equal(t, "PONG", result)
}

// Skips the current test if TLS is disabled.
func skipIfTlsDisabled(suite *GlideTestSuite) {
	if !suite.tls {
		suite.T().Skip("TLS is disabled, skipping TLS tests")
	}
}

// Skips the current test if TLS is enabled.
func skipIfTlsEnabled(suite *GlideTestSuite) {
	if suite.tls {
		suite.T().Skip("TLS is enabled, skipping non-TLS tests")
	}
}

// assertClientTrackingInfo asserts that a ClientTrackingInfo reflects expected tracking state.
func assertClientTrackingInfo(t *testing.T, info models.ClientTrackingInfo, on bool) {
	if on {
		assert.Contains(t, info.Flags, "on")
		assert.Contains(t, info.Flags, "bcast")
		assert.Equal(t, int64(0), info.Redirect)
		assert.Len(t, info.Prefixes, 1)
		assert.Contains(t, info.Prefixes, "")
	} else {
		assert.Contains(t, info.Flags, "off")
		assert.Equal(t, int64(-1), info.Redirect)
		assert.Empty(t, info.Prefixes)
	}
}

// getInfo returns the fields and values from the given INFO sections, with one map per node reply.
// For cluster clients, the command is sent to all primary nodes.
func getInfo(t *testing.T, client interfaces.BaseClientCommands, sections ...constants.Section) []map[string]string {
	ctx := context.Background()
	infoOptions := options.InfoOptions{Sections: sections}

	var replies []string
	if clusterClient, ok := client.(interfaces.GlideClusterClientCommands); ok {
		var response map[string]string
		var err error
		if len(sections) == 0 {
			response, err = clusterClient.Info(ctx)
		} else {
			var value models.ClusterValue[string]
			value, err = clusterClient.InfoWithOptions(ctx, options.ClusterInfoOptions{InfoOptions: &infoOptions})
			response = value.MultiValue()
		}
		require.NoError(t, err)
		for _, reply := range response {
			replies = append(replies, reply)
		}
	} else {
		glideClient := client.(interfaces.GlideClientCommands)
		var reply string
		var err error
		if len(sections) == 0 {
			reply, err = glideClient.Info(ctx)
		} else {
			reply, err = glideClient.InfoWithOptions(ctx, infoOptions)
		}
		require.NoError(t, err)
		replies = []string{reply}
	}

	infos := make([]map[string]string, len(replies))
	for i, reply := range replies {
		fields := make(map[string]string)
		for _, line := range strings.Split(reply, "\n") {
			line = strings.TrimSpace(line)
			if line == "" || strings.HasPrefix(line, "#") {
				continue
			}
			if key, value, found := strings.Cut(line, ":"); found {
				fields[key] = value
			}
		}
		infos[i] = fields
	}
	return infos
}

// AssertInt asserts that value is an integer and returns it.
func AssertInt(t *testing.T, value string, name string) int64 {
	result, err := strconv.ParseInt(value, 10, 64)
	assert.NoError(t, err, "%s is not an integer: %q", name, value)
	return result
}
