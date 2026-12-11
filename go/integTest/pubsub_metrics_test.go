// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestSubscriptionSyncTimestampMetricOnSuccess tests that sync timestamp is updated on successful subscription
func (suite *GlideTestSuite) TestSubscriptionSyncTimestampMetricOnSuccess() {
	clientTypes := []ClientType{StandaloneClient, ClusterClient}

	for _, clientType := range clientTypes {
		suite.T().Run(clientType.String(), func(t *testing.T) {
			channel := "sync_timestamp_test"

			channels := []ChannelDefn{{Channel: channel, Mode: ExactMode}}
			beforeCreate := time.Now().UnixMilli()
			receiver := suite.CreatePubSubReceiver(clientType, channels, 1, false, ConfigMethod, t)
			defer receiver.Close()

			getSyncTimestamp := func() int64 {
				return int64(receiver.(StatisticsProvider).GetStatistics()["subscription_last_sync_timestamp"])
			}

			initialTimestamp := getSyncTimestamp()

			t.Logf("Initial sync timestamp: %d", initialTimestamp)

			// Client creation waits for the subscriptions to sync, then records the timestamp with
			// the same wall clock as time.Now()
			assert.GreaterOrEqual(t, initialTimestamp, beforeCreate,
				"Sync timestamp should be set after successful subscription")

			// Every in-sync pass of the background reconciliation loop records it again
			var updatedTimestamp int64
			require.Eventually(t, func() bool {
				updatedTimestamp = getSyncTimestamp()
				return updatedTimestamp > initialTimestamp
			}, 15*time.Second, 100*time.Millisecond,
				"Sync timestamp should be refreshed by reconciliation")

			t.Logf("Updated sync timestamp: %d", updatedTimestamp)
		})
	}
}
