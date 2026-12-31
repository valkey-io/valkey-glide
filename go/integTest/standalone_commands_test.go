// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"context"
	"fmt"
	"math/big"
	"math/rand"
	"strconv"
	"strings"
	"time"

	"github.com/valkey-io/valkey-glide/go/v2/config"
	"github.com/valkey-io/valkey-glide/go/v2/constants"

	"github.com/google/uuid"
	glide "github.com/valkey-io/valkey-glide/go/v2"
	"github.com/valkey-io/valkey-glide/go/v2/models"
	"github.com/valkey-io/valkey-glide/go/v2/options"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func (suite *GlideTestSuite) TestCustomCommandInfo() {
	client := suite.defaultClient()
	result, err := client.CustomCommand(context.Background(), []string{"INFO"})

	suite.NoError(err)
	assert.IsType(suite.T(), "", result)
	strResult := result.(string)
	assert.True(suite.T(), strings.Contains(strResult, "# Stats"))
}

func (suite *GlideTestSuite) TestCustomCommandPing_StringResponse() {
	client := suite.defaultClient()
	result, err := client.CustomCommand(context.Background(), []string{"PING"})

	suite.NoError(err)
	assert.Equal(suite.T(), "PONG", result.(string))
}

func (suite *GlideTestSuite) TestCustomCommandClientInfo() {
	clientName := "TEST_CLIENT_NAME"
	clientConfig := suite.defaultClientConfig().WithClientName(clientName)
	client, err := suite.client(clientConfig)
	require.NoError(suite.T(), err)

	result, err := client.CustomCommand(context.Background(), []string{"CLIENT", "INFO"})

	suite.NoError(err)
	assert.IsType(suite.T(), "", result)
	strResult := result.(string)
	assert.True(suite.T(), strings.Contains(strResult, fmt.Sprintf("name=%s", clientName)))
}

func (suite *GlideTestSuite) TestRegisterCustomClientInfoTag() {
	suite.SkipIfServerVersionLowerThan("7.2.0", suite.T())

	testCases := []struct {
		name          string
		libName       string
		clientInfoTag string
		expected      string
	}{
		{name: "default", expected: "GlideGo"},
		{name: "override", libName: "custom-client", expected: "custom-client"},
		{name: "tag", clientInfoTag: "framework:1.2", expected: "GlideGo(framework:1.2)"},
		{
			name: "combined", libName: "custom-client", clientInfoTag: "framework:1.2",
			expected: "custom-client(framework:1.2)",
		},
	}

	for _, testCase := range testCases {
		suite.Run(testCase.name, func() {
			clientConfig := clientConfigFor(suite.standaloneHosts[0])
			if testCase.libName != "" {
				clientConfig.WithLibName(testCase.libName)
			}
			if testCase.clientInfoTag != "" {
				clientConfig.WithClientInfoTag(testCase.clientInfoTag)
			}
			client, err := suite.client(clientConfig)
			require.NoError(suite.T(), err)
			defer client.Close()

			result, err := client.CustomCommand(context.Background(), []string{"CLIENT", "INFO"})
			require.NoError(suite.T(), err)
			assert.Contains(suite.T(), result.(string), "lib-name="+testCase.expected)
		})
	}
}

func (suite *GlideTestSuite) TestCustomCommandGet_NullResponse() {
	client := suite.defaultClient()
	key := uuid.New().String()
	result, err := client.CustomCommand(context.Background(), []string{"GET", key})

	suite.NoError(err)
	assert.Equal(suite.T(), nil, result)
}

func (suite *GlideTestSuite) TestCustomCommandDel_LongResponse() {
	client := suite.defaultClient()
	key := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key, "value"))
	result, err := client.CustomCommand(context.Background(), []string{"DEL", key})

	suite.NoError(err)
	assert.Equal(suite.T(), int64(1), result.(int64))
}

func (suite *GlideTestSuite) TestCustomCommandHExists_BoolResponse() {
	client := suite.defaultClient()
	fields := map[string]string{"field1": "value1"}
	key := uuid.New().String()

	res1, err := client.HSet(context.Background(), key, fields)
	suite.NoError(err)
	assert.Equal(suite.T(), int64(1), res1)

	result, err := client.CustomCommand(context.Background(), []string{"HEXISTS", key, "field1"})

	suite.NoError(err)
	assert.Equal(suite.T(), true, result.(bool))
}

func (suite *GlideTestSuite) TestCustomCommandIncrByFloat_FloatResponse() {
	client := suite.defaultClient()
	key := uuid.New().String()

	result, err := client.CustomCommand(context.Background(), []string{"INCRBYFLOAT", key, fmt.Sprintf("%f", 0.1)})

	suite.NoError(err)
	assert.Equal(suite.T(), float64(0.1), result.(float64))
}

func (suite *GlideTestSuite) TestCustomCommandEval_BigNumberResponse() {
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T()) // Lua big_number replies
	client := suite.defaultClient()
	expected, _ := new(big.Int).SetString("18446744073709551617", 10)

	result, err := client.CustomCommand(
		context.Background(),
		[]string{"EVAL", "return {big_number='18446744073709551617'}", "0"},
	)

	suite.NoError(err)
	assert.Equal(suite.T(), expected, result)
}

func (suite *GlideTestSuite) TestCustomCommandMGet_ArrayResponse() {
	clientName := "TEST_CLIENT_NAME"
	clientConfig := suite.defaultClientConfig().WithClientName(clientName)
	client, err := suite.client(clientConfig)
	require.NoError(suite.T(), err)

	key1 := uuid.New().String()
	key2 := uuid.New().String()
	key3 := uuid.New().String()
	oldValue := uuid.New().String()
	value := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key1, oldValue))
	keyValueMap := map[string]string{
		key1: value,
		key2: value,
	}
	suite.verifyOK(client.MSet(context.Background(), keyValueMap))
	keys := []string{key1, key2, key3}
	values := []any{value, value, nil}
	result, err := client.CustomCommand(context.Background(), append([]string{"MGET"}, keys...))

	suite.NoError(err)
	assert.Equal(suite.T(), values, result.([]any))
}

func (suite *GlideTestSuite) TestCustomCommandConfigGet_MapResponse() {
	client := suite.defaultClient()

	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	configMap := map[string]string{"timeout": "1000", "maxmemory": "1GB"}
	suite.verifyOK(client.ConfigSet(context.Background(), configMap))

	result2, err := client.CustomCommand(context.Background(), []string{"CONFIG", "GET", "timeout", "maxmemory"})
	suite.NoError(err)
	assert.Equal(suite.T(), map[string]any{"timeout": "1000", "maxmemory": "1073741824"}, result2)
}

func (suite *GlideTestSuite) TestCustomCommandConfigSMembers_SetResponse() {
	client := suite.defaultClient()
	key := uuid.NewString()
	members := []string{"member1", "member2", "member3"}

	res1, err := client.SAdd(context.Background(), key, members)
	suite.NoError(err)
	assert.Equal(suite.T(), int64(3), res1)

	result2, err := client.CustomCommand(context.Background(), []string{"SMEMBERS", key})
	suite.NoError(err)
	assert.Equal(suite.T(), map[string]struct{}{"member1": {}, "member2": {}, "member3": {}}, result2)
}

func (suite *GlideTestSuite) TestCustomCommand_invalidCommand() {
	client := suite.defaultClient()
	_, err := client.CustomCommand(context.Background(), []string{"pewpew"})

	suite.Error(err)
}

func (suite *GlideTestSuite) TestCustomCommand_invalidArgs() {
	client := suite.defaultClient()
	_, err := client.CustomCommand(context.Background(), []string{"ping", "pang", "pong"})

	suite.Error(err)
}

func (suite *GlideTestSuite) TestCustomCommand_closedClient() {
	client := suite.defaultClient()
	client.Close()

	_, err := client.CustomCommand(context.Background(), []string{"ping"})

	suite.Error(err)
}

func (suite *GlideTestSuite) TestConfigSetAndGet_multipleArgs() {
	client := suite.defaultClient()

	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	configMap := map[string]string{"timeout": "1000", "maxmemory": "1GB"}
	resultConfigMap := map[string]string{"timeout": "1000", "maxmemory": "1073741824"}
	suite.verifyOK(client.ConfigSet(context.Background(), configMap))

	result2, err := client.ConfigGet(context.Background(), []string{"timeout", "maxmemory"})
	suite.NoError(err)
	assert.Equal(suite.T(), resultConfigMap, result2)
}

func (suite *GlideTestSuite) TestConfigSetAndGet_noArgs() {
	client := suite.defaultClient()

	configMap := map[string]string{}

	_, err := client.ConfigSet(context.Background(), configMap)
	suite.Error(err)

	_, err = client.ConfigGet(context.Background(), []string{})
	suite.Error(err)
}

func (suite *GlideTestSuite) TestConfigSetAndGet_invalidArgs() {
	client := suite.defaultClient()

	configMap := map[string]string{"time": "1000"}

	_, err := client.ConfigSet(context.Background(), configMap)
	suite.Error(err)

	result2, err := client.ConfigGet(context.Background(), []string{"time"})
	suite.Equal(map[string]string{}, result2)
	suite.NoError(err)
}

func (suite *GlideTestSuite) TestSelect_WithValidIndex() {
	client := suite.defaultClient()
	index := int64(1)
	suite.verifyOK(client.Select(context.Background(), index))

	key := uuid.New().String()
	value := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key, value))

	res, err := client.Get(context.Background(), key)
	suite.NoError(err)
	assert.Equal(suite.T(), value, res.Value())
}

func (suite *GlideTestSuite) TestSelect_InvalidIndex_OutOfBounds() {
	client := suite.defaultClient()

	result, err := client.Select(context.Background(), -1)
	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", result)

	result, err = client.Select(context.Background(), 1000)
	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", result)
}

func (suite *GlideTestSuite) TestSelect_SwitchBetweenDatabases() {
	client := suite.defaultClient()

	key1 := uuid.New().String()
	value1 := uuid.New().String()
	suite.verifyOK(client.Select(context.Background(), 0))
	suite.verifyOK(client.Set(context.Background(), key1, value1))

	key2 := uuid.New().String()
	value2 := uuid.New().String()
	suite.verifyOK(client.Select(context.Background(), 1))
	suite.verifyOK(client.Set(context.Background(), key2, value2))

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Equal(suite.T(), "", result.Value())

	suite.verifyOK(client.Select(context.Background(), 0))
	result, err = client.Get(context.Background(), key2)
	suite.NoError(err)
	assert.Equal(suite.T(), "", result.Value())

	suite.verifyOK(client.Select(context.Background(), 1))
	result, err = client.Get(context.Background(), key2)
	suite.NoError(err)
	assert.Equal(suite.T(), value2, result.Value())
}

func (suite *GlideTestSuite) TestSortReadOnlyWithOptions_ExternalWeights() {
	client := suite.defaultClient()
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	key := uuid.New().String()
	client.LPush(context.Background(), key, []string{"item1", "item2", "item3"})

	client.Set(context.Background(), "weight_item1", "3")
	client.Set(context.Background(), "weight_item2", "1")
	client.Set(context.Background(), "weight_item3", "2")

	options := options.NewSortOptions().
		SetByPattern("weight_*").
		SetOrderBy(options.ASC).
		SetIsAlpha(false)

	sortResult, err := client.SortReadOnlyWithOptions(context.Background(), key, *options)

	suite.NoError(err)
	resultList := []models.Result[string]{
		models.CreateStringResult("item2"),
		models.CreateStringResult("item3"),
		models.CreateStringResult("item1"),
	}
	assert.Equal(suite.T(), resultList, sortResult)
}

func (suite *GlideTestSuite) TestSortReadOnlyWithOptions_GetPatterns() {
	client := suite.defaultClient()
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	key := uuid.New().String()
	client.LPush(context.Background(), key, []string{"item1", "item2", "item3"})

	client.Set(context.Background(), "object_item1", "Object_1")
	client.Set(context.Background(), "object_item2", "Object_2")
	client.Set(context.Background(), "object_item3", "Object_3")

	options := options.NewSortOptions().
		SetByPattern("weight_*").
		SetOrderBy(options.ASC).
		SetIsAlpha(false).
		AddGetPattern("object_*")

	sortResult, err := client.SortReadOnlyWithOptions(context.Background(), key, *options)

	suite.NoError(err)

	resultList := []models.Result[string]{
		models.CreateStringResult("Object_1"),
		models.CreateStringResult("Object_2"),
		models.CreateStringResult("Object_3"),
	}

	assert.Equal(suite.T(), resultList, sortResult)
}

func (suite *GlideTestSuite) TestSortReadOnlyWithOptions_SuccessfulSortByWeightAndGet() {
	client := suite.defaultClient()
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	key := uuid.New().String()
	client.LPush(context.Background(), key, []string{"item1", "item2", "item3"})

	client.Set(context.Background(), "weight_item1", "10")
	client.Set(context.Background(), "weight_item2", "5")
	client.Set(context.Background(), "weight_item3", "15")

	client.Set(context.Background(), "object_item1", "Object 1")
	client.Set(context.Background(), "object_item2", "Object 2")
	client.Set(context.Background(), "object_item3", "Object 3")

	options := options.NewSortOptions().
		SetOrderBy(options.ASC).
		SetIsAlpha(false).
		SetByPattern("weight_*").
		AddGetPattern("object_*").
		AddGetPattern("#")

	sortResult, err := client.SortReadOnlyWithOptions(context.Background(), key, *options)

	suite.NoError(err)

	resultList := []models.Result[string]{
		models.CreateStringResult("Object 2"),
		models.CreateStringResult("item2"),
		models.CreateStringResult("Object 1"),
		models.CreateStringResult("item1"),
		models.CreateStringResult("Object 3"),
		models.CreateStringResult("item3"),
	}

	assert.Equal(suite.T(), resultList, sortResult)

	objectItem2, err := client.Get(context.Background(), "object_item2")
	suite.NoError(err)
	assert.Equal(suite.T(), "Object 2", objectItem2.Value())

	objectItem1, err := client.Get(context.Background(), "object_item1")
	suite.NoError(err)
	assert.Equal(suite.T(), "Object 1", objectItem1.Value())

	objectItem3, err := client.Get(context.Background(), "object_item3")
	suite.NoError(err)
	assert.Equal(suite.T(), "Object 3", objectItem3.Value())

	assert.Equal(suite.T(), "item2", sortResult[1].Value())
	assert.Equal(suite.T(), "item1", sortResult[3].Value())
	assert.Equal(suite.T(), "item3", sortResult[5].Value())
}

func (suite *GlideTestSuite) TestInfoStandalone() {
	client := suite.defaultClient()
	t := suite.T()

	// info without options
	fields := getInfo(t, client)[0]
	for _, field := range infoDefaultFields {
		assert.Contains(t, fields, field)
	}

	// info with option or with multiple options
	sections := []constants.Section{constants.Cpu}
	// TODO #5368: Compare versions semantically, not as strings.
	if suite.serverVersion >= "7.0.0" {
		sections = append(sections, constants.Memory)
	}
	info, err := client.InfoWithOptions(context.Background(), options.InfoOptions{Sections: sections})
	assert.NoError(t, err)
	for _, section := range sections {
		assert.Contains(t, strings.ToLower(info), strings.ToLower("# "+string(section)), "Section "+section+" is missing")
	}

	// Valkey 9.2+ fields
	// ------------------

	// TODO #5368: Compare versions semantically, not as strings.
	if suite.serverVersion < "9.2.0" {
		return
	}

	// Persistence fields
	persistence := getInfo(t, client, constants.Persistence)[0]

	assert.Contains(t, bgsaveTypes, persistence["rdb_current_bgsave_type"])
	assert.Contains(t, bgsaveTypes, persistence["rdb_last_bgsave_type"])

	remaining_name := "forkless_estimated_seconds_remaining"
	remaining_value := AssertInt(t, persistence[remaining_name], remaining_name)
	assert.GreaterOrEqual(t, remaining_value, int64(-1))
}

func (suite *GlideTestSuite) TestDBSize() {
	client := suite.defaultClient()
	result, err := client.DBSize(context.Background())
	suite.NoError(err)
	assert.GreaterOrEqual(suite.T(), result, int64(0))
}

func (suite *GlideTestSuite) TestPing_NoArgument() {
	client := suite.defaultClient()

	result, err := client.Ping(context.Background())
	suite.NoError(err)
	assert.Equal(suite.T(), "PONG", result)
}

func (suite *GlideTestSuite) TestEcho() {
	client := suite.defaultClient()
	// Test 1: Check if Echo command return the message
	value := "Hello world"
	t := suite.T()
	resultEcho, err := client.Echo(context.Background(), value)
	assert.Nil(t, err)
	assert.Equal(t, value, resultEcho.Value())
}

func (suite *GlideTestSuite) TestPing_ClosedClient() {
	client := suite.defaultClient()
	client.Close()

	result, err := client.Ping(context.Background())

	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", result)
	assert.IsType(suite.T(), &glide.ClosingError{}, err)
}

func (suite *GlideTestSuite) TestPingWithOptions_WithMessage() {
	client := suite.defaultClient()
	options := options.PingOptions{
		Message: "hello",
	}

	result, err := client.PingWithOptions(context.Background(), options)
	suite.NoError(err)
	assert.Equal(suite.T(), "hello", result)
}

func (suite *GlideTestSuite) TestPingWithOptions_ClosedClient() {
	client := suite.defaultClient()
	client.Close()

	options := options.PingOptions{
		Message: "hello",
	}

	result, err := client.PingWithOptions(context.Background(), options)
	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", result)
	assert.IsType(suite.T(), &glide.ClosingError{}, err)
}

func (suite *GlideTestSuite) TestTime_Success() {
	client := suite.defaultClient()
	results, err := client.Time(context.Background())

	suite.NoError(err)
	assert.Len(suite.T(), results, 2)

	now := time.Now().Unix() - 1

	timestamp, err := strconv.ParseInt(results[0], 10, 64)
	suite.NoError(err)
	assert.Greater(suite.T(), timestamp, now)

	microseconds, err := strconv.ParseInt(results[1], 10, 64)
	suite.NoError(err)
	assert.Less(suite.T(), microseconds, int64(1000000))
}

func (suite *GlideTestSuite) TestTime_Error() {
	client := suite.defaultClient()

	// Disconnect the client or simulate an error condition
	client.Close()

	results, err := client.Time(context.Background())

	assert.NotNil(suite.T(), err)
	assert.Nil(suite.T(), results)
	assert.IsType(suite.T(), &glide.ClosingError{}, err)
}

func (suite *GlideTestSuite) TestFlushAll() {
	client := suite.defaultClient()
	key1 := uuid.New().String()
	key2 := uuid.New().String()

	_, err := client.Set(context.Background(), key1, "value1")
	suite.NoError(err)
	_, err = client.Set(context.Background(), key2, "value2")
	suite.NoError(err)

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Equal(suite.T(), "value1", result.Value())

	response, err := client.FlushAll(context.Background())
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	result, err = client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Empty(suite.T(), result.Value())
}

func (suite *GlideTestSuite) TestFlushAll_Sync() {
	client := suite.defaultClient()
	key1 := uuid.New().String()
	key2 := uuid.New().String()

	_, err := client.Set(context.Background(), key1, "value1")
	suite.NoError(err)
	_, err = client.Set(context.Background(), key2, "value2")
	suite.NoError(err)

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Equal(suite.T(), "value1", result.Value())

	response, err := client.FlushAllWithOptions(context.Background(), options.SYNC)
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	result, err = client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Empty(suite.T(), result.Value())
}

func (suite *GlideTestSuite) TestFlushAll_Async() {
	client := suite.defaultClient()
	key1 := uuid.New().String()
	key2 := uuid.New().String()

	_, err := client.Set(context.Background(), key1, "value1")
	suite.NoError(err)
	_, err = client.Set(context.Background(), key2, "value2")
	suite.NoError(err)

	response, err := client.FlushAllWithOptions(context.Background(), options.ASYNC)
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Empty(suite.T(), result.Value())
}

func (suite *GlideTestSuite) TestFlushAll_ClosedClient() {
	client := suite.defaultClient()
	client.Close()

	response, err := client.FlushAllWithOptions(context.Background(), options.SYNC)
	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", response)
	assert.IsType(suite.T(), &glide.ClosingError{}, err)
}

func (suite *GlideTestSuite) TestFlushAll_MultipleFlush() {
	client := suite.defaultClient()
	key1 := uuid.New().String()

	response, err := client.FlushAllWithOptions(context.Background(), options.SYNC)
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	_, err = client.Set(context.Background(), key1, "value1")
	suite.NoError(err)

	response, err = client.FlushAllWithOptions(context.Background(), options.ASYNC)
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Empty(suite.T(), result.Value())
}

func (suite *GlideTestSuite) TestFlushDB() {
	client := suite.defaultClient()
	key1 := uuid.New().String()
	key2 := uuid.New().String()

	_, err := client.Set(context.Background(), key1, "value1")
	suite.NoError(err)
	_, err = client.Set(context.Background(), key2, "value2")
	suite.NoError(err)

	result, err := client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Equal(suite.T(), "value1", result.Value())

	response, err := client.FlushDB(context.Background())
	suite.NoError(err)
	assert.Equal(suite.T(), "OK", response)

	result, err = client.Get(context.Background(), key1)
	suite.NoError(err)
	assert.Empty(suite.T(), result.Value())
}

func (suite *GlideTestSuite) TestFlushDBWithOptions_SYNC() {
	client := suite.defaultClient()

	key := uuid.New().String()
	_, err := client.Set(context.Background(), key, "value1")
	assert.NoError(suite.T(), err)

	result, err := client.FlushDBWithOptions(context.Background(), options.SYNC)
	assert.NoError(suite.T(), err)
	assert.NotEmpty(suite.T(), result)

	val, err := client.Get(context.Background(), key)
	assert.NoError(suite.T(), err)
	assert.Empty(suite.T(), val.Value())
}

func (suite *GlideTestSuite) TestFlushDBWithOptions_ASYNC() {
	client := suite.defaultClient()

	key := uuid.New().String()
	_, err := client.Set(context.Background(), key, "value1")
	assert.NoError(suite.T(), err)

	result, err := client.FlushDBWithOptions(context.Background(), options.ASYNC)
	assert.NoError(suite.T(), err)
	assert.NotEmpty(suite.T(), result)

	val, err := client.Get(context.Background(), key)
	assert.NoError(suite.T(), err)
	assert.Empty(suite.T(), val.Value())
}

func (suite *GlideTestSuite) TestFlushDBWithOptions_MultipleKeys() {
	client := suite.defaultClient()

	key1 := uuid.New().String()
	key2 := uuid.New().String()

	_, err := client.Set(context.Background(), key1, "value1")
	assert.NoError(suite.T(), err)
	_, err = client.Set(context.Background(), key2, "value2")
	assert.NoError(suite.T(), err)

	result, err := client.FlushDBWithOptions(context.Background(), options.SYNC)
	assert.NoError(suite.T(), err)
	assert.NotEmpty(suite.T(), result)

	val1, err := client.Get(context.Background(), key1)
	assert.NoError(suite.T(), err)
	assert.Empty(suite.T(), val1.Value())

	val2, err := client.Get(context.Background(), key2)
	assert.NoError(suite.T(), err)
	assert.Empty(suite.T(), val2.Value())
}

func (suite *GlideTestSuite) TestFlushDBWithOptions_ClosedClient() {
	client := suite.defaultClient()

	client.Close()

	result, err := client.FlushDBWithOptions(context.Background(), options.SYNC)
	assert.NotNil(suite.T(), err)
	assert.Equal(suite.T(), "", result)
	assert.IsType(suite.T(), &glide.ClosingError{}, err)
}

func (suite *GlideTestSuite) TestUpdateConnectionPasswordAuthNonValidPass() {
	// Create test client
	testClient := suite.defaultClient()
	defer testClient.Close()

	// Test empty password
	_, err := testClient.UpdateConnectionPassword(context.Background(), "", true)
	suite.Error(err)

	// Test with no password parameter
	_, err = testClient.UpdateConnectionPassword(context.Background(), "", true)
	suite.Error(err)
}

func (suite *GlideTestSuite) TestUpdateConnectionPassword_NoServerAuth() {
	// Create test client
	testClient := suite.defaultClient()
	defer testClient.Close()

	// Validate that we can use the client
	_, err := testClient.Info(context.Background())
	suite.NoError(err)

	// Test immediate re-authentication fails when no server password is set
	pwd := uuid.NewString()
	_, err = testClient.UpdateConnectionPassword(context.Background(), pwd, true)
	suite.Error(err)
}

func (suite *GlideTestSuite) TestUpdateConnectionPassword_LongPassword() {
	// Create test client
	testClient := suite.defaultClient()
	defer testClient.Close()

	// Generate long random password (1000 chars)
	const letters = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
	pwd := make([]byte, 1000)
	for i := range pwd {
		pwd[i] = letters[rand.Intn(len(letters))]
	}

	// Validate that we can use the client
	_, err := testClient.Info(context.Background())
	assert.NoError(suite.T(), err)

	// Test replacing connection password with a long password string
	_, err = testClient.UpdateConnectionPassword(context.Background(), string(pwd), false)
	assert.NoError(suite.T(), err)
}

func (suite *GlideTestSuite) TestUpdateConnectionPassword_ImmediateAuthWrongPassword() {
	// Create admin client
	adminClient := suite.defaultClient()
	defer adminClient.Close()

	// Create test client
	testClient := suite.defaultClient()
	defer testClient.Close()

	pwd := uuid.NewString()
	notThePwd := uuid.NewString()

	// Validate that we can use the client
	_, err := testClient.Info(context.Background())
	suite.NoError(err)

	// Set the password to something else
	_, err = adminClient.ConfigSet(context.Background(), map[string]string{"requirepass": notThePwd})
	suite.NoError(err)

	// Test that re-authentication fails when using wrong password
	_, err = testClient.UpdateConnectionPassword(context.Background(), pwd, true)
	suite.Error(err)

	// But using correct password returns OK
	_, err = testClient.UpdateConnectionPassword(context.Background(), notThePwd, true)
	suite.NoError(err)

	// Cleanup: Reset password
	_, err = adminClient.ConfigSet(context.Background(), map[string]string{"requirepass": ""})
	suite.NoError(err)
}

func (suite *GlideTestSuite) TestLolwutWithOptions_WithVersion() {
	client := suite.defaultClient()
	options := options.NewLolwutOptions(8)
	res, err := client.LolwutWithOptions(context.Background(), *options)
	assert.NoError(suite.T(), err)
	// Check for version string in LOLWUT output (dual contains approach)
	hasVer := strings.Contains(res, "ver")
	hasVersion := strings.Contains(res, suite.serverVersion)
	assert.True(suite.T(), hasVer && hasVersion,
		"Expected output to contain 'ver' and version '%s', got: %s", suite.serverVersion, res)
}

func (suite *GlideTestSuite) TestLolwutWithOptions_WithVersionAndArgs() {
	client := suite.defaultClient()
	opts := options.NewLolwutOptions(8).SetArgs([]int{10, 20})
	res, err := client.LolwutWithOptions(context.Background(), *opts)
	assert.NoError(suite.T(), err)
	// Check for version string in LOLWUT output (dual contains approach)
	hasVer := strings.Contains(res, "ver")
	hasVersion := strings.Contains(res, suite.serverVersion)
	assert.True(suite.T(), hasVer && hasVersion,
		"Expected output to contain 'ver' and version '%s', got: %s", suite.serverVersion, res)
}

func (suite *GlideTestSuite) TestLolwutWithOptions_EmptyArgs() {
	client := suite.defaultClient()
	opts := options.NewLolwutOptions(6).SetArgs([]int{})
	res, err := client.LolwutWithOptions(context.Background(), *opts)
	assert.NoError(suite.T(), err)
	// Check for version string in LOLWUT output (dual contains approach)
	hasVer := strings.Contains(res, "ver")
	hasVersion := strings.Contains(res, suite.serverVersion)
	assert.True(suite.T(), hasVer && hasVersion,
		"Expected output to contain 'ver' and version '%s', got: %s", suite.serverVersion, res)
}

func (suite *GlideTestSuite) TestLolwutWithOptions_Version9_TwoParams() {
	client := suite.defaultClient()
	// Test LOLWUT version 9 (available in Valkey 9.0.0+)
	// TODO #5368: Compare versions semantically, not as strings.
	if suite.serverVersion >= "9.0.0" {
		opts := options.NewLolwutOptions(9).SetArgs([]int{30, 4})
		res, err := client.LolwutWithOptions(context.Background(), *opts)
		assert.NoError(suite.T(), err)
		hasVer := strings.Contains(res, "ver")
		hasVersion := strings.Contains(res, suite.serverVersion)
		assert.True(suite.T(), hasVer && hasVersion,
			"Expected output to contain 'ver' and version '%s', got: %s", suite.serverVersion, res)
	}
}

func (suite *GlideTestSuite) TestLolwutWithOptions_Version9_FourParams() {
	client := suite.defaultClient()
	// Test LOLWUT version 9 (available in Valkey 9.0.0+)
	// TODO #5368: Compare versions semantically, not as strings.
	if suite.serverVersion >= "9.0.0" {
		opts := options.NewLolwutOptions(9).SetArgs([]int{40, 20, 1, 2})
		res, err := client.LolwutWithOptions(context.Background(), *opts)
		assert.NoError(suite.T(), err)
		hasVer := strings.Contains(res, "ver")
		hasVersion := strings.Contains(res, suite.serverVersion)
		assert.True(suite.T(), hasVer && hasVersion,
			"Expected output to contain 'ver' and version '%s', got: %s", suite.serverVersion, res)
	}
}

func (suite *GlideTestSuite) TestClientTrackingInfo_CacheOff() {
	client := suite.defaultClient()
	ctx := context.Background()

	info, err := client.ClientTrackingInfo(ctx)
	assert.NoError(suite.T(), err)
	assertClientTrackingInfo(suite.T(), info, false)
}

func (suite *GlideTestSuite) TestClientTrackingInfo_CacheOn() {
	cache, err := config.NewClientSideCache(defaultTestCacheKb, defaultTestTtlMs)
	require.NoError(suite.T(), err)
	cache.WithServerAssisted(true)

	clientConfig := suite.defaultClientConfig().WithClientSideCache(cache)
	client, err := suite.client(clientConfig)
	require.NoError(suite.T(), err)

	ctx := context.Background()
	info, err := client.ClientTrackingInfo(ctx)
	assert.NoError(suite.T(), err)
	assertClientTrackingInfo(suite.T(), info, true)
}

func (suite *GlideTestSuite) TestClientId() {
	client := suite.defaultClient()
	result, err := client.ClientId(context.Background())
	suite.NoError(err)
	assert.Greater(suite.T(), result, int64(0))
}

func (suite *GlideTestSuite) TestLastSave() {
	client := suite.defaultClient()
	t := suite.T()
	result, err := client.LastSave(context.Background())
	assert.Nil(t, err)
	assert.Greater(t, result, int64(0))
}

func (suite *GlideTestSuite) TestSave() {
	client := suite.defaultClient()
	t := suite.T()
	suite.waitForSaveNotInProgress(client)
	result, err := client.Save(context.Background())
	assert.Nil(t, err)
	assert.Equal(t, "OK", result)
}

func (suite *GlideTestSuite) TestBgSave() {
	client := suite.defaultClient()
	t := suite.T()
	suite.waitForSaveNotInProgress(client)
	result, err := client.BgSave(context.Background())
	assert.Nil(t, err)
	assert.NotEmpty(t, result)
	assert.Contains(t, bgsaveResponses, result)
}

func (suite *GlideTestSuite) TestBgSaveSchedule() {
	client := suite.defaultClient()
	t := suite.T()
	suite.waitForSaveNotInProgress(client)
	result, err := client.BgSaveSchedule(context.Background())
	assert.Nil(t, err)
	assert.NotEmpty(t, result)
	assert.Contains(t, bgsaveResponses, result)
}

func (suite *GlideTestSuite) TestBgSaveCancel() {
	suite.SkipIfServerVersionLowerThan("8.1.0", suite.T())
	client := suite.defaultClient()
	t := suite.T()
	suite.waitForSaveNotInProgress(client)
	// When no save is in progress, BGSAVE CANCEL should return an error
	_, err := client.BgSaveCancel(context.Background())
	assert.NotNil(t, err)
	assert.Contains(t, err.Error(), bgsaveNotCancelledResponse)
}

func (suite *GlideTestSuite) TestBgRewriteAof() {
	client := suite.defaultClient()
	t := suite.T()
	suite.waitForSaveNotInProgress(client)
	result, err := client.BgRewriteAof(context.Background())
	assert.Nil(t, err)
	assert.NotEmpty(t, result)
	assert.Contains(t, bgrewriteaofResponses, result)
}

func (suite *GlideTestSuite) TestConfigResetStat() {
	client := suite.defaultClient()
	suite.verifyOK(client.ConfigResetStat(context.Background()))
}

func (suite *GlideTestSuite) TestClientGetName() {
	client := suite.defaultClient()
	t := suite.T()

	result, err := client.ClientGetName(context.Background())
	assert.Nil(t, err)
	assert.True(t, result.IsNil())
}

func (suite *GlideTestSuite) TestClientGetSetName() {
	client := suite.defaultClient()
	t := suite.T()

	suite.verifyOK(client.ClientSetName(context.Background(), "ConnectionName"))
	result, err := client.ClientGetName(context.Background())
	assert.Nil(t, err)
	assert.Equal(t, result.Value(), "ConnectionName")
}

func (suite *GlideTestSuite) TestMove() {
	client := suite.defaultClient()
	t := suite.T()
	key := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key, "hello"))
	result, err := client.Move(context.Background(), key, 2)
	assert.Nil(t, err)
	assert.True(suite.T(), result)
}

func (suite *GlideTestSuite) TestScan() {
	client := suite.defaultClient()
	t := suite.T()
	key := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key, "Hello"))
	result, err := client.Scan(context.Background(), models.NewCursor())
	assert.Nil(t, err)
	assert.GreaterOrEqual(t, len(result.Cursor.String()), 1)
	assert.GreaterOrEqual(t, len(result.Data), 1)
}

func (suite *GlideTestSuite) TestScanWithOption() {
	client := suite.defaultClient()
	t := suite.T()

	// Test TestScanWithOption SetCount
	key := uuid.New().String()
	suite.verifyOK(client.Set(context.Background(), key, "Hello"))
	opts := options.NewScanOptions().SetCount(10)
	result, err := client.ScanWithOptions(context.Background(), models.NewCursor(), *opts)
	assert.Nil(t, err)
	assert.GreaterOrEqual(t, len(result.Cursor.String()), 1)
	assert.GreaterOrEqual(t, len(result.Data), 1)

	// Test TestScanWithOption SetType
	opts = options.NewScanOptions().SetType(constants.ObjectTypeString)
	result, err = client.ScanWithOptions(context.Background(), models.NewCursor(), *opts)
	assert.Nil(t, err)
	assert.GreaterOrEqual(t, len(result.Cursor.String()), 1)
	assert.GreaterOrEqual(t, len(result.Data), 1)
}

func (suite *GlideTestSuite) TestConfigRewrite() {
	client := suite.defaultClient()
	t := suite.T()
	opts := options.InfoOptions{Sections: []constants.Section{constants.Server}}
	response, err := client.InfoWithOptions(context.Background(), opts)
	assert.NoError(t, err)
	lines := strings.Split(response, "\n")
	var configFile string
	for _, line := range lines {
		if strings.HasPrefix(line, "config_file:") {
			configFile = strings.TrimSpace(strings.TrimPrefix(line, "config_file:"))
			break
		}
	}
	if len(configFile) > 0 {
		suite.verifyOK(client.ConfigRewrite(context.Background()))
	}
}

func (suite *GlideTestSuite) TestRandomKey() {
	client := suite.defaultClient()
	// Test 1: Check if the command return random key
	t := suite.T()
	result, err := client.RandomKey(context.Background())
	assert.Nil(t, err)
	assert.NotNil(t, result)
}

func (suite *GlideTestSuite) TestFunctionCommandsStandalone() {
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	client := suite.defaultClient()

	// Flush all functions with SYNC option
	result, err := client.FunctionFlushSync(context.Background())
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", result)

	// Generate and load function
	libName := "mylib1c"
	funcName := "myfunc1c"
	functions := map[string]string{
		funcName: "return args[1]",
	}
	code := GenerateLuaLibCode(libName, functions, true)
	result, err = client.FunctionLoad(context.Background(), code, false)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), libName, result)

	// Test FCALL
	functionResult, err := client.FCallWithKeysAndArgs(context.Background(), funcName, []string{}, []string{"one", "two"})
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "one", functionResult)

	// Test FCALL_RO
	functionResult, err = client.FCallReadOnlyWithKeysAndArgs(
		context.Background(),
		funcName,
		[]string{},
		[]string{"one", "two"},
	)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "one", functionResult)

	// Test FunctionList
	query := models.FunctionListQuery{
		LibraryName: libName,
		WithCode:    false,
	}
	functionList, err := client.FunctionList(context.Background(), query)
	assert.NoError(suite.T(), err)
	assert.Len(suite.T(), functionList, 1)

	// Check library info
	libInfo := functionList[0]
	assert.Equal(suite.T(), libName, libInfo.Name)
	assert.Equal(suite.T(), "LUA", libInfo.Engine)

	// Check function info
	assert.Len(suite.T(), libInfo.Functions, 1)
	funcInfo := libInfo.Functions[0]
	assert.Equal(suite.T(), funcName, funcInfo.Name)
	assert.Empty(suite.T(), funcInfo.Description)
	assert.Contains(suite.T(), funcInfo.Flags, "no-writes")

	// Test FunctionList with WithCode and query for all libraries
	query = models.FunctionListQuery{
		WithCode: true,
	}
	functionList, err = client.FunctionList(context.Background(), query)
	assert.NoError(suite.T(), err)
	assert.Len(suite.T(), functionList, 1)

	// Check library info
	libInfo = functionList[0]
	assert.Equal(suite.T(), libName, libInfo.Name)
	assert.Equal(suite.T(), "LUA", libInfo.Engine)
	assert.Contains(suite.T(), libInfo.Code, libName) // Code should be present

	// load new lib and delete it - first lib remains loaded
	anotherLib := GenerateLuaLibCode("anotherLib", map[string]string{"anotherFunc": ""}, false)
	result, err = client.FunctionLoad(context.Background(), anotherLib, true)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "anotherLib", result)

	deleteResult, err := client.FunctionDelete(context.Background(), "anotherLib")
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", deleteResult)

	// delete missing lib returns a error
	_, err = client.FunctionDelete(context.Background(), "anotherLib")
	suite.Error(err)
}

func (suite *GlideTestSuite) TestFunctionStats() {
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	client := suite.defaultClient()

	// Flush all functions with SYNC option
	result, err := client.FunctionFlushSync(context.Background())
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", result)

	// Load first function
	libName := "functionStats"
	funcName := libName
	functions := map[string]string{
		funcName: "return args[1]",
	}
	code := GenerateLuaLibCode(libName, functions, false)
	result, err = client.FunctionLoad(context.Background(), code, true)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), libName, result)

	// Check stats after loading first function
	stats, err := client.FunctionStats(context.Background())
	assert.NoError(suite.T(), err)
	for _, nodeStats := range stats {
		assert.Empty(suite.T(), nodeStats.RunningScript.Name)
		assert.Equal(suite.T(), 1, len(nodeStats.Engines))
		assert.Equal(suite.T(), int64(1), nodeStats.Engines["LUA"].LibraryCount)
		assert.Equal(suite.T(), int64(1), nodeStats.Engines["LUA"].FunctionCount)
	}

	// Load second function with multiple functions
	libName2 := libName + "_2"
	functions2 := map[string]string{
		funcName + "_2": "return 'OK'",
		funcName + "_3": "return 42",
	}
	code2 := GenerateLuaLibCode(libName2, functions2, false)
	result, err = client.FunctionLoad(context.Background(), code2, true)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), libName2, result)

	// Check stats after loading second function
	stats, err = client.FunctionStats(context.Background())
	assert.NoError(suite.T(), err)
	for _, nodeStats := range stats {
		assert.Empty(suite.T(), nodeStats.RunningScript.Name)
		assert.Equal(suite.T(), 1, len(nodeStats.Engines))
		assert.Equal(suite.T(), int64(2), nodeStats.Engines["LUA"].LibraryCount)
		assert.Equal(suite.T(), int64(3), nodeStats.Engines["LUA"].FunctionCount)
	}

	// Flush all functions
	result, err = client.FunctionFlushSync(context.Background())
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", result)

	// Check stats after flushing
	stats, err = client.FunctionStats(context.Background())
	assert.NoError(suite.T(), err)
	for _, nodeStats := range stats {
		assert.Empty(suite.T(), nodeStats.RunningScript.Name)
		assert.Equal(suite.T(), 1, len(nodeStats.Engines))
		assert.Equal(suite.T(), int64(0), nodeStats.Engines["LUA"].LibraryCount)
		assert.Equal(suite.T(), int64(0), nodeStats.Engines["LUA"].FunctionCount)
	}
}

func (suite *GlideTestSuite) TestFunctionKill() {
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	client := suite.defaultClient()

	// Flush all functions
	result, err := client.FunctionFlushSync(context.Background())
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", result)

	// Nothing to kill
	_, err = client.FunctionKill(context.Background())
	assert.Error(suite.T(), err)
	assert.True(suite.T(), strings.Contains(strings.ToLower(err.Error()), "notbusy"))
}

func (suite *GlideTestSuite) testFunctionKill(readOnly bool) {
	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	client := suite.defaultClient()
	libName := "functionKill_no_write"
	funcName := "deadlock"
	key := libName
	code := createLuaLibWithLongRunningFunction(libName, funcName, 6, readOnly)

	// Flush all functions
	result, err := client.FunctionFlushSync(context.Background())
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), "OK", result)

	// Nothing to kill
	_, err = client.FunctionKill(context.Background())
	require.Error(suite.T(), err)
	assert.True(suite.T(), strings.Contains(strings.ToLower(err.Error()), "notbusy"))

	// Load the lib
	result, err = client.FunctionLoad(context.Background(), code, true)
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), libName, result)

	testConfig := suite.defaultClientConfig().WithRequestTimeout(10 * time.Second)
	testClient, err := suite.client(testConfig)
	require.NoError(suite.T(), err)
	defer testClient.Close()

	// Valkey holds the FUNCTION KILL reply until busy-reply-threshold (5 s by default),
	// so the kill client needs a request timeout above it too.
	killClient, err := suite.client(testConfig)
	require.NoError(suite.T(), err)
	defer killClient.Close()

	// Start a goroutine to kill the function; read its last kill result only after killDone closes.
	var killResult string
	var killErr error
	killDone := make(chan struct{})
	go func() {
		defer close(killDone)
		timeout := time.After(4 * time.Second)
		killTicker := time.NewTicker(100 * time.Millisecond) // interval of 100ms for kill attempts
		defer killTicker.Stop()

		for {
			select {
			case <-timeout:
				return
			case <-killTicker.C:
				killResult, killErr = killClient.FunctionKill(context.Background())
				if readOnly && killErr == nil {
					return
				}
				if !readOnly && killErr != nil && strings.Contains(strings.ToLower(killErr.Error()), "unkillable") {
					return
				}
			}
		}
	}()

	// Call the function - this should block until killed and return a script kill error
	_, err = testClient.FCallWithKeysAndArgs(context.Background(), funcName, []string{key}, []string{})
	<-killDone
	if readOnly {
		require.Error(suite.T(), err)
		assert.True(suite.T(), strings.Contains(strings.ToLower(err.Error()), "script killed"))
		assert.NoError(suite.T(), killErr)
		assert.Equal(suite.T(), "OK", killResult)
	} else {
		assert.NoError(suite.T(), err)
		assert.Error(suite.T(), killErr)
		assert.True(suite.T(), killErr != nil && strings.Contains(strings.ToLower(killErr.Error()), "unkillable"))
	}

	// Wait for the server to be idle again
	require.Eventually(suite.T(), func() bool {
		_, err := killClient.FunctionKill(context.Background())
		return err != nil && strings.Contains(strings.ToLower(err.Error()), "notbusy")
	}, 10*time.Second, 100*time.Millisecond)
}

func (suite *GlideTestSuite) TestLongTimeoutFunctionKillNoWrite() {
	if !*longTimeoutTests {
		suite.T().Skip("Timeout tests are disabled")
	}
	suite.testFunctionKill(true)
}

func (suite *GlideTestSuite) TestLongTimeoutFunctionKillWrite() {
	if !*longTimeoutTests {
		suite.T().Skip("Timeout tests are disabled")
	}
	suite.testFunctionKill(false)
}

func (suite *GlideTestSuite) TestFunctionDumpAndRestore() {
	client := suite.defaultClient()

	suite.SkipIfServerVersionLowerThan("7.0.0", suite.T())

	// Flush all functions first
	suite.verifyOK(client.FunctionFlushSync(context.Background()))

	// Dumping an empty lib
	emptyDump, err := client.FunctionDump(context.Background())
	suite.NoError(err)
	assert.NotNil(suite.T(), emptyDump)
	assert.Greater(suite.T(), len(emptyDump), 0)

	name1 := "Foster"
	name2 := "Dogster"

	// function name1 returns first argument
	// function name2 returns argument array len
	code := GenerateLuaLibCode(name1, map[string]string{
		name1: "return args[1]",
		name2: "return #args",
	}, false)

	// Load the functions
	loadResult, err := client.FunctionLoad(context.Background(), code, true)
	suite.NoError(err)
	assert.Equal(suite.T(), name1, loadResult)

	// Verify functions work
	result1, err := client.FCallWithKeysAndArgs(context.Background(), name1, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), "meow", result1)

	result2, err := client.FCallWithKeysAndArgs(context.Background(), name2, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), int64(2), result2)

	// Dump the library
	dump, err := client.FunctionDump(context.Background())
	suite.NoError(err)

	// Restore without cleaning the lib and/or overwrite option causes an error
	_, err = client.FunctionRestore(context.Background(), dump)
	assert.NotNil(suite.T(), err)
	assert.Contains(suite.T(), err.Error(), "Library "+name1+" already exists")

	// APPEND policy also fails for the same reason (name collision)
	_, err = client.FunctionRestoreWithPolicy(context.Background(), dump, constants.AppendPolicy)
	assert.NotNil(suite.T(), err)
	assert.Contains(suite.T(), err.Error(), "Library "+name1+" already exists")

	// REPLACE policy succeeds
	suite.verifyOK(client.FunctionRestoreWithPolicy(context.Background(), dump, constants.ReplacePolicy))

	// Functions still work the same after replace
	result1, err = client.FCallWithKeysAndArgs(context.Background(), name1, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), "meow", result1)

	result2, err = client.FCallWithKeysAndArgs(context.Background(), name2, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), int64(2), result2)

	// create lib with another name, but with the same function names
	suite.verifyOK(client.FunctionFlushSync(context.Background()))
	code = GenerateLuaLibCode(name2, map[string]string{
		name1: "return args[1]",
		name2: "return #args",
	}, false)
	loadResult, err = client.FunctionLoad(context.Background(), code, true)
	suite.NoError(err)
	assert.Equal(suite.T(), name2, loadResult)

	// REPLACE policy now fails due to a name collision
	_, err = client.FunctionRestoreWithPolicy(context.Background(), dump, constants.ReplacePolicy)
	assert.NotNil(suite.T(), err)
	errMsg := err.Error()
	// Valkey checks names in random order and blames on first collision
	assert.True(suite.T(),
		strings.Contains(errMsg, "Function "+name1+" already exists") ||
			strings.Contains(errMsg, "Function "+name2+" already exists"))

	// FLUSH policy succeeds, but deletes the second lib
	suite.verifyOK(client.FunctionRestoreWithPolicy(context.Background(), dump, constants.FlushPolicy))

	// Original functions work again
	result1, err = client.FCallWithKeysAndArgs(context.Background(), name1, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), "meow", result1)

	result2, err = client.FCallWithKeysAndArgs(context.Background(), name2, []string{}, []string{"meow", "woem"})
	suite.NoError(err)
	assert.Equal(suite.T(), int64(2), result2)
}

func (suite *GlideTestSuite) TestScriptExists() {
	client := suite.defaultClient()

	script1 := options.NewScript("return 'Hello'")
	script2 := options.NewScript("return 'World'")

	// Load script1
	client.InvokeScript(context.Background(), *script1)

	expected := []bool{true, false, false}

	// Get the SHA1 digests of the scripts
	sha1_1 := script1.GetHash()
	sha1_2 := script2.GetHash()
	nonExistentSha1 := strings.Repeat("0", 40)

	// Ensure scripts exist
	response, err := client.ScriptExists(context.Background(), []string{sha1_1, sha1_2, nonExistentSha1})
	assert.NoError(suite.T(), err)
	assert.Equal(suite.T(), expected, response)

	script1.Close()
	script2.Close()
}

func (suite *GlideTestSuite) TestScriptKill() {
	killClient := suite.defaultClient()

	// Use a longer request timeout so InvokeScript blocks until killed
	invokeConfig := suite.defaultClientConfig().WithRequestTimeout(12 * time.Second)
	invokeClient, err := suite.client(invokeConfig)
	require.NoError(suite.T(), err)

	// Ensure no script is running at the beginning
	_, err = killClient.ScriptKill(context.Background())
	assert.Error(suite.T(), err)
	assert.True(suite.T(), strings.Contains(strings.ToLower(err.Error()), "notbusy"))

	// Kill Running Code
	code := CreateLongRunningLuaScript(10, true)
	script := options.NewScript(code)

	// Start InvokeScript in a goroutine so it begins executing immediately
	var invokeErr error
	invokeDone := make(chan struct{})
	go func() {
		defer close(invokeDone)
		_, invokeErr = invokeClient.InvokeScript(context.Background(), *script)
	}()

	// Poll ScriptKill on the main goroutine until the script is running and killed
	var killErr error
	var result string
	require.Eventually(suite.T(), func() bool {
		result, killErr = killClient.ScriptKill(context.Background())
		return killErr == nil
	}, 10*time.Second, 500*time.Millisecond, "Timed out waiting for script kill to succeed")

	// Wait for invoke to complete after kill
	<-invokeDone

	require.Error(suite.T(), invokeErr)
	assert.Contains(suite.T(), strings.ToLower(invokeErr.Error()), "script killed")
	assert.NoError(suite.T(), killErr)
	assert.Equal(suite.T(), "OK", result)
	script.Close()

	// Ensure no script is running at the end
	_, err = killClient.ScriptKill(context.Background())
	assert.Error(suite.T(), err)
	assert.True(suite.T(), strings.Contains(strings.ToLower(err.Error()), "notbusy"))
}

func (suite *GlideTestSuite) TestMigrateMultiKey() {
	client := suite.defaultClient()
	ctx := context.Background()
	key1 := "{migrate}" + uuid.New().String()
	key2 := "{migrate}" + uuid.New().String()
	nonExistentKey1 := "{migrate}" + uuid.New().String()
	nonExistentKey2 := "{migrate}" + uuid.New().String()

	// Non-existent keys return "NOKEY" (not an error)
	result, err := client.Migrate(ctx, "nonexistent.host", 6379, []string{nonExistentKey1, nonExistentKey2}, 0, 1000)
	suite.NoError(err)
	suite.Equal("NOKEY", result)

	// Existing keys migrated to unreachable host returns an error
	client.Set(ctx, key1, "value1")
	client.Set(ctx, key2, "value2")
	_, err = client.Migrate(ctx, "nonexistent.host", 6379, []string{key1, key2}, 0, 1000)
	suite.Error(err)

	// Empty keys returns error
	_, err = client.Migrate(ctx, "nonexistent.host", 6379, []string{}, 0, 1000)
	suite.Error(err)
	suite.Contains(err.Error(), "keys must not be empty")

	// Success: migrate keys to a second server
	output, err := startDedicatedValkeyServer(suite, false)
	suite.NoError(err)
	clusterFolder := extractClusterFolder(suite, output)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	destAddresses := extractAddresses(suite, output)
	destHost := destAddresses[0].Host
	destPort := int64(destAddresses[0].Port)

	srcKey1 := "{migrate}" + uuid.New().String()
	srcKey2 := "{migrate}" + uuid.New().String()
	client.Set(ctx, srcKey1, "val1")
	client.Set(ctx, srcKey2, "val2")

	result, err = client.Migrate(ctx, destHost, destPort, []string{srcKey1, srcKey2}, 0, 5000)
	suite.NoError(err)
	suite.Equal("OK", result)

	// Keys should no longer exist on source
	exists, err := client.Exists(ctx, []string{srcKey1, srcKey2})
	suite.NoError(err)
	suite.Equal(int64(0), exists)

	// Keys should exist on destination
	destClient, err := glide.NewClient(plaintextClientConfigFor(destAddresses[0]))
	suite.NoError(err)
	defer destClient.Close()
	exists, err = destClient.Exists(ctx, []string{srcKey1, srcKey2})
	suite.NoError(err)
	suite.Equal(int64(2), exists)
}

func (suite *GlideTestSuite) TestMigrateMultiKeyWithOptions() {
	client := suite.defaultClient()
	ctx := context.Background()
	key1 := "{migrate}" + uuid.New().String()
	key2 := "{migrate}" + uuid.New().String()
	nonExistentKey1 := "{migrate}" + uuid.New().String()
	nonExistentKey2 := "{migrate}" + uuid.New().String()
	migrateOpts := options.NewMigrateOptions().SetCopy().SetReplace()

	// Non-existent keys return "NOKEY" (not an error)
	result, err := client.MigrateWithOptions(
		ctx, "nonexistent.host", 6379, []string{nonExistentKey1, nonExistentKey2}, 0, 1000, *migrateOpts,
	)
	suite.NoError(err)
	suite.Equal("NOKEY", result)

	// Existing keys migrated to unreachable host returns an error
	client.Set(ctx, key1, "value1")
	client.Set(ctx, key2, "value2")
	_, err = client.MigrateWithOptions(ctx, "nonexistent.host", 6379, []string{key1, key2}, 0, 1000, *migrateOpts)
	suite.Error(err)

	// Empty keys returns error
	_, err = client.MigrateWithOptions(ctx, "nonexistent.host", 6379, []string{}, 0, 1000, *migrateOpts)
	suite.Error(err)
	suite.Contains(err.Error(), "keys must not be empty")

	// Success with COPY option: keys remain on source after migration
	output, err := startDedicatedValkeyServer(suite, false)
	suite.NoError(err)
	clusterFolder := extractClusterFolder(suite, output)
	defer stopDedicatedValkeyServer(suite, clusterFolder)
	destAddresses := extractAddresses(suite, output)
	destHost := destAddresses[0].Host
	destPort := int64(destAddresses[0].Port)

	srcKey1 := "{migrate}" + uuid.New().String()
	srcKey2 := "{migrate}" + uuid.New().String()
	client.Set(ctx, srcKey1, "val1")
	client.Set(ctx, srcKey2, "val2")

	copyOpts := options.NewMigrateOptions().SetCopy()
	result, err = client.MigrateWithOptions(ctx, destHost, destPort, []string{srcKey1, srcKey2}, 0, 5000, *copyOpts)
	suite.NoError(err)
	suite.Equal("OK", result)

	// With COPY, keys should still exist on source
	exists, err := client.Exists(ctx, []string{srcKey1, srcKey2})
	suite.NoError(err)
	suite.Equal(int64(2), exists)

	// Keys should also exist on destination
	destClient, err := glide.NewClient(plaintextClientConfigFor(destAddresses[0]))
	suite.NoError(err)
	defer destClient.Close()
	exists, err = destClient.Exists(ctx, []string{srcKey1, srcKey2})
	suite.NoError(err)
	suite.Equal(int64(2), exists)
}

func (suite *GlideTestSuite) TestFailover() {
	// Spin up a dedicated standalone server with 1 replica so the failover
	// doesn't destabilize the shared test server.
	output, err := startDedicatedValkeyServerWithReplicas(suite, false, 1)
	suite.Require().NoError(err)
	clusterFolder := extractClusterFolder(suite, output)
	addresses := extractAddresses(suite, output)
	defer stopDedicatedValkeyServer(suite, clusterFolder)

	client, err := glide.NewClient(plaintextClientConfigFor(addresses[0]))
	suite.Require().NoError(err)
	defer client.Close()

	ctx := context.Background()

	// Verify initial role is master
	suite.Require().Eventually(func() bool {
		info, err := client.InfoWithOptions(ctx, options.InfoOptions{Sections: []constants.Section{constants.Replication}})
		return err == nil && strings.Contains(info, "role:master")
	}, 10*time.Second, 100*time.Millisecond, "Timed out waiting for initial master role")

	// Execute failover — returns OK immediately
	result, err := client.Failover(ctx)
	suite.Require().NoError(err)
	suite.Equal("OK", result)

	// Wait for role to change to slave (failover completed)
	suite.Require().Eventually(func() bool {
		info, err := client.InfoWithOptions(ctx, options.InfoOptions{Sections: []constants.Section{constants.Replication}})
		return err == nil && strings.Contains(info, "role:slave")
	}, 30*time.Second, 500*time.Millisecond, "Timed out waiting for role change to slave")
}

func (suite *GlideTestSuite) TestFailoverWithOptions_Abort() {
	client := suite.defaultClient()
	// FAILOVER ABORT when no failover is in progress should error
	_, err := client.FailoverWithOptions(context.Background(), options.NewFailoverOptionsWithAbort())
	suite.Error(err)
}

func (suite *GlideTestSuite) TestReplicaOfNoOne() {
	client := suite.defaultClient()
	// REPLICAOF NO ONE on a primary should succeed (it's already a primary)
	result, err := client.ReplicaOfNoOne(context.Background())
	suite.Require().NoError(err)
	suite.Equal("OK", result)
}
