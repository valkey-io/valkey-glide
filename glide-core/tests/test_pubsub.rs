// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// These tests require the real synchronizer implementation, not the mock
#![cfg(not(feature = "mock-pubsub"))]

mod constants;
mod utilities;

use glide_core::client::GlideClientForTests;
use glide_core::pubsub::PubSubSubscriptionInfo;
use redis::PubSubSubscriptionKind;
use rstest::rstest;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use utilities::block_on_all;
use utilities::cluster::{
    ClusterTopology, LONG_CLUSTER_TEST_TIMEOUT, PubSubTestSetup, RedisCluster,
    generate_test_subscriptions_different_slots, migrate_channel_to_different_node,
    migrate_channels_to_different_nodes, migrate_slot, subscribe_and_wait, trigger_failover,
    verify_subscription_addresses_changed, wait_for_node_to_become_primary, wait_for_pubsub_state,
    wait_for_subscriptions_to_move,
};

const LOG_PREFIX: &str = "test_pubsub";

/// Delay between slot migrations to avoid overwhelming the cluster.
const MIGRATION_DELAY: Duration = Duration::from_millis(0);

/// Timeout for waiting for subscriptions to be established.
const SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(2);

/// Timeout for waiting for subscriptions to be re-established after migration.
const RESUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for waiting for subscriptions to move to a new address after a topology change.
/// A sharded move waits for the 3 s reconciliation tick, so this leaves room for a few ticks
/// while keeping the failover test, which first waits up to 30 s for the promotion, inside
/// `LONG_CLUSTER_TEST_TIMEOUT`.
const MOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Wait until every channel of `kind` is subscribed on an address other than its one in
/// `subs_before`.
async fn wait_for_all_to_move(
    setup: &PubSubTestSetup,
    subs_before: &HashMap<String, PubSubSubscriptionInfo>,
    channels: &[Vec<u8>],
    kind: PubSubSubscriptionKind,
) -> bool {
    let subscriptions: Vec<_> = channels.iter().map(|c| (c.as_slice(), kind)).collect();
    wait_for_subscriptions_to_move(setup, subs_before, &subscriptions, MOVE_TIMEOUT).await
}

#[rstest]
#[case::one_channel(1)]
#[case::hundred_channels(100)]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_sharded_subscriptions_survive_slot_migrations(#[case] num_channels: usize) {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        skip_if_version_below!(setup, "7.0.0");

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;

        let channels_with_slots =
            generate_test_subscriptions_different_slots("sharded", num_channels, false);
        let channels: Vec<Vec<u8>> = channels_with_slots.iter().map(|(c, _)| c.clone()).collect();

        let all_subscribed = subscribe_and_wait(
            &setup.synchronizer,
            &channels,
            PubSubSubscriptionKind::Sharded,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            all_subscribed,
            "All {} sharded subscriptions should be established",
            num_channels
        );

        let subs_before = setup.get_subscriptions_by_address();

        migrate_channels_to_different_nodes(
            &mut setup.connection,
            &topology,
            &channels_with_slots,
            MIGRATION_DELAY,
        )
        .await;

        let all_resubscribed = wait_for_all_to_move(
            &setup,
            &subs_before,
            &channels,
            PubSubSubscriptionKind::Sharded,
        )
        .await;
        assert!(
            all_resubscribed,
            "All sharded subscriptions should be re-established after migrations"
        );

        let subs_after = setup.get_subscriptions_by_address();
        let (changed, unchanged, not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &channels,
            PubSubSubscriptionKind::Sharded,
        );

        glide_logger::log_debug(
            LOG_PREFIX,
            format!(
                "Subscription address changes: {} changed, {} unchanged, {} not found",
                changed, unchanged, not_found
            ),
        );

        assert_eq!(
            not_found, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            unchanged, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            changed, num_channels,
            "All {} sharded subscriptions should have moved to different addresses",
            num_channels
        );
    });
}

#[rstest]
#[case::one_channel(1)]
#[case::many_channels(100)]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_exact_subscriptions_survive_slot_migrations(#[case] num_channels: usize) {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;
        let channels_with_slots =
            generate_test_subscriptions_different_slots("exact", num_channels, false);
        let channels: Vec<Vec<u8>> = channels_with_slots.iter().map(|(c, _)| c.clone()).collect();

        let all_subscribed = subscribe_and_wait(
            &setup.synchronizer,
            &channels,
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            all_subscribed,
            "All {} exact subscriptions should be established",
            num_channels
        );

        let subs_before = setup.get_subscriptions_by_address();

        migrate_channels_to_different_nodes(
            &mut setup.connection,
            &topology,
            &channels_with_slots,
            MIGRATION_DELAY,
        )
        .await;

        let all_resubscribed = wait_for_all_to_move(
            &setup,
            &subs_before,
            &channels,
            PubSubSubscriptionKind::Exact,
        )
        .await;
        assert!(
            all_resubscribed,
            "All exact subscriptions should be re-established after migrations"
        );

        let subs_after = setup.get_subscriptions_by_address();
        let (changed, unchanged, not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &channels,
            PubSubSubscriptionKind::Exact,
        );

        glide_logger::log_info(
            LOG_PREFIX,
            format!(
                "Subscription address changes: {} changed, {} unchanged, {} not found",
                changed, unchanged, not_found
            ),
        );

        assert_eq!(
            not_found, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            unchanged, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            changed, num_channels,
            "All {} exact subscriptions should have moved to different addresses",
            num_channels
        );
    });
}

#[rstest]
#[case::one_pattern(1)]
#[case::hundred_patterns(100)]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_pattern_subscriptions_survive_slot_migrations(#[case] num_patterns: usize) {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;
        let patterns_with_slots =
            generate_test_subscriptions_different_slots("pattern", num_patterns, true);
        let patterns: Vec<Vec<u8>> = patterns_with_slots.iter().map(|(p, _)| p.clone()).collect();

        let all_subscribed = subscribe_and_wait(
            &setup.synchronizer,
            &patterns,
            PubSubSubscriptionKind::Pattern,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            all_subscribed,
            "All {} pattern subscriptions should be established",
            num_patterns
        );

        let subs_before = setup.get_subscriptions_by_address();

        migrate_channels_to_different_nodes(
            &mut setup.connection,
            &topology,
            &patterns_with_slots,
            MIGRATION_DELAY,
        )
        .await;

        let all_resubscribed = wait_for_all_to_move(
            &setup,
            &subs_before,
            &patterns,
            PubSubSubscriptionKind::Pattern,
        )
        .await;
        assert!(
            all_resubscribed,
            "All pattern subscriptions should be re-established after migrations"
        );

        let subs_after = setup.get_subscriptions_by_address();
        let (changed, unchanged, not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &patterns,
            PubSubSubscriptionKind::Pattern,
        );

        glide_logger::log_info(
            LOG_PREFIX,
            format!(
                "Subscription address changes: {} changed, {} unchanged, {} not found",
                changed, unchanged, not_found
            ),
        );

        assert_eq!(
            not_found, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            unchanged, 0,
            "All subscriptions should be found after migration"
        );
        assert_eq!(
            changed, num_patterns,
            "All {} pattern subscriptions should have moved to different addresses",
            num_patterns
        );
    });
}

/// After `migrate_slot` the target's config epoch is above the old owner's, so a heartbeat the old
/// owner sent before it gave the slot up cannot win the slot back on another node.
#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_migrate_slot_raises_target_config_epoch_above_old_owner() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;
        // Move a slot off the highest-epoch primary, so the target starts with a lower epoch.
        let owner = topology
            .primary_nodes
            .iter()
            .max_by_key(|node| node.config_epoch)
            .expect("cluster has primaries");
        let target = topology
            .find_different_primary(&owner.node_id)
            .expect("cluster has a second primary");
        migrate_slot(
            &mut setup.connection,
            owner.slot_ranges[0].0,
            owner,
            target,
            &topology.all_node_addresses,
        )
        .await;

        let after = ClusterTopology::from_connection(&mut setup.connection).await;
        let epoch = |id: &str| {
            after
                .nodes
                .iter()
                .find(|node| node.node_id == id)
                .map(|node| node.config_epoch)
        };
        let (target_epoch, owner_epoch) = (epoch(&target.node_id), epoch(&owner.node_id));
        assert!(
            target_epoch > owner_epoch,
            "target config epoch {target_epoch:?} should be above the old owner's {owner_epoch:?}"
        );
    });
}

#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_all_subscription_types_survive_same_slot_migration() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        skip_if_version_below!(setup, "7.0.0");

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;
        let exact_channel = b"{mixed-test}exact-channel".to_vec();
        let pattern = b"{mixed-test}pattern-*".to_vec();
        let sharded_channel = b"{mixed-test}sharded-channel".to_vec();

        let slot = redis::cluster_topology::get_slot(&exact_channel);

        let exact_sub = subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&exact_channel),
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        let pattern_sub = subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&pattern),
            PubSubSubscriptionKind::Pattern,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        let sharded_sub = subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&sharded_channel),
            PubSubSubscriptionKind::Sharded,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;

        assert!(exact_sub, "Exact subscription should be established");
        assert!(pattern_sub, "Pattern subscription should be established");
        assert!(sharded_sub, "Sharded subscription should be established");

        let subs_before = setup.get_subscriptions_by_address();

        let migrated =
            migrate_channel_to_different_node(&mut setup.connection, &topology, slot).await;
        assert!(
            migrated.is_some(),
            "Should have migrated to a different node"
        );

        let moved = wait_for_subscriptions_to_move(
            &setup,
            &subs_before,
            &[
                (exact_channel.as_slice(), PubSubSubscriptionKind::Exact),
                (pattern.as_slice(), PubSubSubscriptionKind::Pattern),
                (sharded_channel.as_slice(), PubSubSubscriptionKind::Sharded),
            ],
            MOVE_TIMEOUT,
        )
        .await;
        assert!(
            moved,
            "All subscriptions should be re-established on the new node"
        );

        let subs_after = setup.get_subscriptions_by_address();

        let (exact_changed, _, exact_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&exact_channel),
            PubSubSubscriptionKind::Exact,
        );
        let (pattern_changed, _, pattern_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&pattern),
            PubSubSubscriptionKind::Pattern,
        );
        let (sharded_changed, _, sharded_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&sharded_channel),
            PubSubSubscriptionKind::Sharded,
        );

        assert_eq!(exact_not_found, 0, "Exact subscription should be found");
        assert_eq!(pattern_not_found, 0, "Pattern subscription should be found");
        assert_eq!(sharded_not_found, 0, "Sharded subscription should be found");

        assert_eq!(
            exact_changed, 1,
            "Exact subscription should have moved to different address"
        );
        assert_eq!(
            pattern_changed, 1,
            "Pattern subscription should have moved to different address"
        );
        assert_eq!(
            sharded_changed, 1,
            "Sharded subscription should have moved to different address"
        );
    });
}

#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_all_subscription_types_survive_different_slot_migrations() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        skip_if_version_below!(setup, "7.0.0");

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;
        let exact_channel = b"{exact-diff-500}channel".to_vec();
        let pattern = b"{pattern-diff-8000}*".to_vec();
        let sharded_channel = b"{sharded-diff-15000}channel".to_vec();

        let exact_slot = redis::cluster_topology::get_slot(&exact_channel);
        let pattern_slot = redis::cluster_topology::get_slot(&pattern);
        let sharded_slot = redis::cluster_topology::get_slot(&sharded_channel);

        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&exact_channel),
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&pattern),
            PubSubSubscriptionKind::Pattern,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&sharded_channel),
            PubSubSubscriptionKind::Sharded,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;

        let subs_before = setup.get_subscriptions_by_address();

        for slot in [exact_slot, pattern_slot, sharded_slot] {
            let _ = migrate_channel_to_different_node(&mut setup.connection, &topology, slot).await;
            tokio::time::sleep(MIGRATION_DELAY).await;
        }

        let moved = wait_for_subscriptions_to_move(
            &setup,
            &subs_before,
            &[
                (exact_channel.as_slice(), PubSubSubscriptionKind::Exact),
                (pattern.as_slice(), PubSubSubscriptionKind::Pattern),
                (sharded_channel.as_slice(), PubSubSubscriptionKind::Sharded),
            ],
            MOVE_TIMEOUT,
        )
        .await;
        assert!(
            moved,
            "All subscriptions should be re-established on their new nodes"
        );

        let subs_after = setup.get_subscriptions_by_address();

        let (exact_changed, _, _) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&exact_channel),
            PubSubSubscriptionKind::Exact,
        );
        let (pattern_changed, _, _) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&pattern),
            PubSubSubscriptionKind::Pattern,
        );
        let (sharded_changed, _, _) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            std::slice::from_ref(&sharded_channel),
            PubSubSubscriptionKind::Sharded,
        );

        assert_eq!(
            exact_changed, 1,
            "Exact subscription should have moved to different address"
        );
        assert_eq!(
            pattern_changed, 1,
            "Pattern subscription should have moved to different address"
        );
        assert_eq!(
            sharded_changed, 1,
            "Sharded subscription should have moved to different address"
        );
    });
}

#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_all_subscription_types_survive_failover() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(1));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        skip_if_version_below!(setup, "7.0.0");

        let topology = ClusterTopology::from_connection(&mut setup.connection).await;

        // Create channels with same hash tag so they all go to the same slot
        let exact_channel = b"{failover-all}-exact".to_vec();
        let pattern = b"{failover-all}-pattern-*".to_vec();
        let sharded_channel = b"{failover-all}-sharded".to_vec();

        let slot = redis::cluster_topology::get_slot(&exact_channel);

        let primary = topology
            .find_slot_owner(slot)
            .expect("Should find owner for slot");

        let replicas = topology.find_replicas_of(&primary.node_id);
        assert!(
            !replicas.is_empty(),
            "Primary should have at least one replica"
        );
        let replica = replicas[0];

        glide_logger::log_info(
            LOG_PREFIX,
            format!(
                "Channels hash to slot {}. Primary {}:{} with replica {}:{}",
                slot, primary.host, primary.port, replica.host, replica.port
            ),
        );

        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&exact_channel),
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&pattern),
            PubSubSubscriptionKind::Pattern,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        subscribe_and_wait(
            &setup.synchronizer,
            std::slice::from_ref(&sharded_channel),
            PubSubSubscriptionKind::Sharded,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;

        let subs_before = setup.get_subscriptions_by_address();

        let failover_initiated = trigger_failover(&mut setup.connection, replica).await;
        assert!(failover_initiated, "Failover should be initiated");

        let became_primary = wait_for_node_to_become_primary(
            &mut setup.connection,
            &replica.node_id,
            Duration::from_secs(30),
        )
        .await;
        assert!(
            became_primary,
            "Replica should become primary after failover"
        );

        // The old primary still holds the subscriptions until the synchronizer handles the
        // topology change, so wait for them to actually move before checking the state.
        let moved = wait_for_subscriptions_to_move(
            &setup,
            &subs_before,
            &[
                (exact_channel.as_slice(), PubSubSubscriptionKind::Exact),
                (pattern.as_slice(), PubSubSubscriptionKind::Pattern),
                (sharded_channel.as_slice(), PubSubSubscriptionKind::Sharded),
            ],
            MOVE_TIMEOUT,
        )
        .await;
        assert!(moved, "Subscriptions should move to the new primary");

        let subs_after = setup.get_subscriptions_by_address();

        let (exact_changed, _, exact_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &[exact_channel],
            PubSubSubscriptionKind::Exact,
        );
        let (pattern_changed, _, pattern_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &[pattern],
            PubSubSubscriptionKind::Pattern,
        );
        let (sharded_changed, _, sharded_not_found) = verify_subscription_addresses_changed(
            &subs_before,
            &subs_after,
            &[sharded_channel],
            PubSubSubscriptionKind::Sharded,
        );

        assert_eq!(exact_not_found, 0, "Exact subscription should be found");
        assert_eq!(pattern_not_found, 0, "Pattern subscription should be found");
        assert_eq!(sharded_not_found, 0, "Sharded subscription should be found");

        assert_eq!(exact_changed, 1, "Exact subscription should have moved");
        assert_eq!(pattern_changed, 1, "Pattern subscription should have moved");
        assert_eq!(sharded_changed, 1, "Sharded subscription should have moved");

        glide_logger::log_info(
            LOG_PREFIX,
            "Test completed: all subscription types survived failover",
        );
    });
}

/// RESET clears pubsub subscriptions: after SUBSCRIBE + RESET, the synchronizer
/// should see no active subscriptions. Uses wait_for_pubsub_state with timeout
/// to allow reconciliation.
#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_reset_clears_pubsub_subscriptions() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        let channels: Vec<Vec<u8>> = vec![b"reset-test-channel".to_vec()];

        let subscribed = subscribe_and_wait(
            &setup.synchronizer,
            &channels,
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            subscribed,
            "subscription should be established before RESET"
        );

        // Send RESET through the glide Client path so handle_reset_command runs,
        // which calls remove_desired_subscriptions to clear the desired subscription state.
        {
            let mut reset_cmd = redis::cmd("RESET");
            let _ = setup.glide_client.send_command(&mut reset_cmd, None).await;
        }

        // Wait for synchronizer to reconcile the cleared desired state
        let cleared = wait_for_pubsub_state(
            &setup.synchronizer,
            PubSubSubscriptionKind::Exact,
            &HashSet::new(),
            false,
            RESUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(cleared, "subscriptions should be cleared after RESET");
    });
}

/// After RESET + reconnect, the synchronizer should NOT resubscribe because
/// handle_reset_command cleared the desired subscription state.
#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_reset_does_not_resubscribe_after_reconnect() {
    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        let channels: Vec<Vec<u8>> = vec![b"reset-reconnect-channel".to_vec()];

        let subscribed = subscribe_and_wait(
            &setup.synchronizer,
            &channels,
            PubSubSubscriptionKind::Exact,
            SUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            subscribed,
            "subscription should be established before RESET"
        );

        // Send RESET through the glide Client path so handle_reset_command runs,
        // which calls remove_desired_subscriptions to clear the desired subscription state.
        {
            let mut reset_cmd = redis::cmd("RESET");
            let _ = setup.glide_client.send_command(&mut reset_cmd, None).await;
        }

        // Kill connection to trigger reconnect
        let mut kill_cmd = redis::cmd("CLIENT");
        kill_cmd.arg("KILL").arg("SKIPME").arg("NO");
        let _ = setup
            .connection
            .send_command(
                &mut kill_cmd,
                Some(redis::cluster_routing::RoutingInfo::MultiNode((
                    redis::cluster_routing::MultipleNodeRoutingInfo::AllNodes,
                    Some(redis::cluster_routing::ResponsePolicy::AllSucceeded),
                ))),
            )
            .await;

        // Desired state is empty, so synchronizer should NOT resubscribe after reconnect
        let still_cleared = wait_for_pubsub_state(
            &setup.synchronizer,
            PubSubSubscriptionKind::Exact,
            &HashSet::new(),
            false,
            RESUBSCRIPTION_TIMEOUT,
        )
        .await;
        assert!(
            still_cleared,
            "subscriptions should NOT be restored after RESET+reconnect"
        );
    });
}

/// Many concurrent blocking subscribes on a client that already holds many channels
/// must each cost O(their own channels). When each waiter rescanned every held
/// channel per reconciliation pass, most of these calls timed out.
#[rstest]
#[serial_test::serial]
#[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
fn test_concurrent_blocking_subscribes_with_many_held_channels() {
    const HELD: usize = 50_000;
    const FILL_BATCH: usize = 5_000;
    const CONCURRENT_CALLS: usize = 200;
    const CALL_TIMEOUT_MS: u64 = 2_000;

    block_on_all(async {
        let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
        let addresses = cluster.get_server_addresses();
        let mut setup = PubSubTestSetup::new(&addresses).await;

        skip_if_version_below!(setup, "7.0.0");

        let mut held = HashSet::new();
        for start in (0..HELD).step_by(FILL_BATCH) {
            let batch: HashSet<Vec<u8>> = (start..start + FILL_BATCH)
                // One hash slot, so each fill batch is a single SSUBSCRIBE
                .map(|i| format!("{{held}}:{i}").into_bytes())
                .collect();
            held.extend(batch.iter().cloned());
            setup
                .synchronizer
                .add_desired_subscriptions(batch, PubSubSubscriptionKind::Sharded);
            assert!(
                wait_for_pubsub_state(
                    &setup.synchronizer,
                    PubSubSubscriptionKind::Sharded,
                    &held,
                    true,
                    RESUBSCRIPTION_TIMEOUT,
                )
                .await,
                "Failed to hold {} channels",
                held.len()
            );
        }

        let calls = (0..CONCURRENT_CALLS).map(|i| {
            let synchronizer = setup.synchronizer.clone();
            async move {
                let mut cmd = redis::cmd("SSUBSCRIBE_BLOCKING");
                cmd.arg(format!("new:{i}")).arg(CALL_TIMEOUT_MS);
                synchronizer.intercept_pubsub_command(&cmd).await
            }
        });
        let results = futures::future::join_all(calls).await;

        let failed = results.iter().filter(|r| !matches!(r, Some(Ok(_)))).count();
        assert_eq!(
            failed, 0,
            "{failed} of {CONCURRENT_CALLS} blocking subscribes failed with {HELD} channels held"
        );
    });
}
