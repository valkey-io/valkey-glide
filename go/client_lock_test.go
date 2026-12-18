// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

import (
	"context"
	"strings"
	"testing"
	"time"

	"github.com/valkey-io/valkey-glide/go/v2/models"
	"github.com/valkey-io/valkey-glide/go/v2/options"
	"github.com/valkey-io/valkey-glide/go/v2/pipeline"
)

// TestSendPathsTakeClientLockShared verifies that every send path takes the client lock shared, so goroutines that
// share a client do not queue behind each other. The test holds the lock shared and sends on a closed client (nil
// core client): a shared send returns the closed-client error at once, while an exclusive one would block until the
// test drops its hold.
func TestSendPathsTakeClientLockShared(t *testing.T) {
	const timeout = 2 * time.Second
	ctx := context.Background()

	// Client and ClusterClient embed copies of one baseClient, which share its lock.
	base := baseClient{mu: &clientLock{}}
	client := &Client{baseClient: base}
	clusterClient := &ClusterClient{baseClient: base}
	script := options.NewScript("return 1")
	defer script.Close()

	cases := []struct {
		name string
		send func() error
	}{
		{"command", func() error { _, err := client.Get(ctx, "key"); return err }},
		{"batch", func() error { _, err := client.Exec(ctx, *pipeline.NewStandaloneBatch(false), false); return err }},
		{"script", func() error { _, err := client.InvokeScript(ctx, *script); return err }},
		{"cluster scan", func() error { _, err := clusterClient.Scan(ctx, models.NewClusterScanCursor()); return err }},
		{"password update", func() error { _, err := client.UpdateConnectionPassword(ctx, "password", false); return err }},
		{"IAM refresh", func() error { _, err := client.RefreshIamToken(ctx); return err }},
		{"cache metrics", func() error { _, err := client.GetCacheHitRate(ctx); return err }},
		{"scoped connection", func() error { _, err := client.ScopedConnection(ctx, time.Second, "key"); return err }},
		{"cluster scoped connection", func() error {
			_, err := clusterClient.ScopedConnection(ctx, time.Second, "key")
			return err
		}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			done := make(chan error, 1)
			base.mu.RLock()
			go func() { done <- c.send() }()

			var err error
			blocked := false
			select {
			case err = <-done:
			case <-time.After(timeout):
				blocked = true
			}
			base.mu.RUnlock()
			if blocked {
				<-done
				t.Fatalf("send blocked for %v while the client lock was held shared", timeout)
			}
			if err == nil || !strings.Contains(err.Error(), "closed") {
				t.Fatalf("expected the closed-client error, got %v", err)
			}
		})
	}
}
