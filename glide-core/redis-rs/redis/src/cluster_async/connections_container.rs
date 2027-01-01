use crate::cluster_async::ConnectionFuture;
use crate::cluster_routing::{OtherNodes, Route, ShardAddrs, SlotAddr};
use crate::cluster_slotmap::{ReadFromReplicaStrategy, SlotMap, SlotMapValue};
use crate::cluster_topology::TopologyHash;
use crate::RedisResult;
use dashmap::mapref::multiple::RefMulti;
use dashmap::DashMap;
use futures::FutureExt;
use glide_telemetry::Telemetry;
use rand::seq::IteratorRandom;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tracing::debug;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Count the number of connections in a connections_map object
macro_rules! count_connections {
    ($conn_map:expr) => {{
        let mut count = 0usize;
        for a in $conn_map {
            count = count.saturating_add(if a.management_connection.is_some() {
                2
            } else {
                1
            });
        }
        count
    }};
}

/// A struct that encapsulates a network connection along with its associated IP address and AZ.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ConnectionDetails<Connection> {
    /// The actual connection
    pub conn: Connection,
    /// The IP associated with the connection
    pub ip: Option<IpAddr>,
    /// The availability zone associated with the connection
    pub az: Option<String>,
}

impl<Connection> ConnectionDetails<Connection>
where
    Connection: Clone + Send + 'static,
{
    /// Consumes the current instance and returns a new `ConnectionDetails`
    /// where the connection is wrapped in a future.
    #[doc(hidden)]
    pub fn into_future(self) -> ConnectionDetails<ConnectionFuture<Connection>> {
        ConnectionDetails {
            conn: async { self.conn }.boxed().shared(),
            ip: self.ip,
            az: self.az,
        }
    }
}

impl<Connection> From<(Connection, Option<IpAddr>, Option<String>)>
    for ConnectionDetails<Connection>
{
    fn from(val: (Connection, Option<IpAddr>, Option<String>)) -> Self {
        ConnectionDetails {
            conn: val.0,
            ip: val.1,
            az: val.2,
        }
    }
}

impl<Connection> From<ConnectionDetails<Connection>>
    for (Connection, Option<IpAddr>, Option<String>)
{
    fn from(val: ConnectionDetails<Connection>) -> Self {
        (val.conn, val.ip, val.az)
    }
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ClusterNode<Connection> {
    pub user_connection: ConnectionDetails<Connection>,
    pub management_connection: Option<ConnectionDetails<Connection>>,
}

impl<Connection> ClusterNode<Connection>
where
    Connection: Clone,
{
    pub fn new(
        user_connection: ConnectionDetails<Connection>,
        management_connection: Option<ConnectionDetails<Connection>>,
    ) -> Self {
        Self {
            user_connection,
            management_connection,
        }
    }

    /// Return the number of underlying connections managed by this instance of ClusterNode
    pub fn connections_count(&self) -> usize {
        if self.management_connection.is_some() {
            2
        } else {
            1
        }
    }

    pub(crate) fn get_connection(&self, conn_type: &ConnectionType) -> Connection {
        match conn_type {
            ConnectionType::User => self.user_connection.conn.clone(),
            ConnectionType::PreferManagement => self.management_connection.as_ref().map_or_else(
                || self.user_connection.conn.clone(),
                |management_conn| management_conn.conn.clone(),
            ),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Debug)]

pub(crate) enum ConnectionType {
    User,
    PreferManagement,
}

/// Keys are logical addresses that are ready to dial. Raw configured seeds
/// must be prepared before insertion; OS socket keys are used only when no
/// AddressResolver is configured.
pub(crate) struct ConnectionsMap<Connection>(pub(crate) DashMap<String, ClusterNode<Connection>>);

impl<Connection> std::fmt::Display for ConnectionsMap<Connection> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for item in self.0.iter() {
            let (address, node) = (item.key(), item.value());
            match node.user_connection.ip {
                Some(ip) => writeln!(f, "{address} - {ip}")?,
                None => writeln!(f, "{address}")?,
            };
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RefreshTaskNotifier {
    notify: Arc<Notify>,
}

impl RefreshTaskNotifier {
    pub fn new() -> Self {
        RefreshTaskNotifier {
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn get_notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub fn notify(&self) {
        self.notify.notify_waiters();
    }
}

// Enum representing the task status during a connection refresh.
//
// - **Reconnecting**:
//   Indicates that a refresh task is in progress. This status includes a dedicated
//   notifier (`RefreshTaskNotifier`) so that other tasks can wait for the connection
//   to be refreshed before proceeding.
//
// - **ReconnectingTooLong**:
//   Represents a situation where a refresh task has taken too long to complete.
//   The status transitions from `Reconnecting` to `ReconnectingTooLong` under specific
//   conditions (e.g., after one attempt of reconnecting inside the task or after a timeout).
//
// When transitioning from `Reconnecting` to `ReconnectingTooLong`, the associated
// notifier is triggered to unblock all awaiting tasks.
#[derive(Clone, Debug)]
pub(crate) enum RefreshTaskStatus {
    // The task is actively reconnecting. Includes a notifier for tasks to wait on.
    Reconnecting(RefreshTaskNotifier),
    // The task has exceeded the allowed reconnection time.
    // TODO - To remove it when adding exponential backoff reconnection logic.
    #[allow(dead_code)]
    ReconnectingTooLong,
}

impl Drop for RefreshTaskStatus {
    fn drop(&mut self) {
        if let RefreshTaskStatus::Reconnecting(notifier) = self {
            debug!("RefreshTaskStatus: Dropped while in Reconnecting status. Notifying tasks.");
            notifier.notify();
        }
    }
}

impl RefreshTaskStatus {
    // Creates a new `RefreshTaskStatus` in the `Reconnecting` state with the provided notifier.
    pub fn with_notifier(notifier: RefreshTaskNotifier) -> Self {
        debug!("RefreshTaskStatus: Initialized in Reconnecting status with a provided notifier.");
        RefreshTaskStatus::Reconnecting(notifier)
    }

    // Transitions the current status from `Reconnecting` to `ReconnectingTooLong` in place.
    //
    // If the current status is `Reconnecting`, this method notifies all waiting tasks
    // using the embedded `RefreshTaskNotifier` and updates the status to `ReconnectingTooLong`.
    //
    // If the status is already `ReconnectingTooLong`, this method does nothing.
    // TODO - To remove it when adding exponential backoff reconnection logic.
    #[allow(dead_code)]
    pub fn flip_status_to_too_long(&mut self) {
        if let RefreshTaskStatus::Reconnecting(notifier) = self {
            debug!(
                "RefreshTaskStatus: Notifying tasks before transitioning to ReconnectingTooLong."
            );
            notifier.notify();
            *self = RefreshTaskStatus::ReconnectingTooLong;
        } else {
            debug!("RefreshTaskStatus: Already in ReconnectingTooLong status.");
        }
    }
}

// Combines a background reconnection task's handle with its current status.
//
// This struct is used to track a Tokio task responsible for performing background reconnection.
// It holds:
// - `handle`: A `JoinHandle<()>` for the asynchronous reconnection task running in the background.
// - `status`: The current state of the refresh task.
pub(crate) struct RefreshTaskState {
    // Unique identity for this refresh task generation.
    pub identity: Arc<()>,
    // Handle to the background reconnection task.
    pub handle: JoinHandle<()>,
    // Current status of the refresh task.
    pub status: RefreshTaskStatus,
    // Whether the task holds the existing connection and may keep it if it passes a health check.
    pub may_keep_existing_conn: bool,
    // Kills the connection the task holds, which is out of the map until the task ends.
    pub held_conn_kill: Option<Box<dyn Fn() + Send + Sync>>,
}

impl RefreshTaskState {
    // Creates a new `RefreshTaskState` with a `Reconnecting` status.
    pub fn new(
        handle: JoinHandle<()>,
        notifier: RefreshTaskNotifier,
        identity: Arc<()>,
        may_keep_existing_conn: bool,
    ) -> Self {
        debug!("RefreshTaskState: Creating a new instance with a Reconnecting state.");
        RefreshTaskState {
            identity,
            handle,
            status: RefreshTaskStatus::with_notifier(notifier),
            may_keep_existing_conn,
            held_conn_kill: None,
        }
    }

    pub fn is_same_generation(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.identity, identity)
    }
}

impl Drop for RefreshTaskState {
    fn drop(&mut self) {
        if let RefreshTaskStatus::Reconnecting(ref notifier) = self.status {
            debug!("RefreshTaskState: Dropped while in Reconnecting status. Notifying tasks.");
            notifier.notify();
        } else {
            debug!("RefreshTaskState: Dropped while in ReconnectingTooLong status.");
        }

        // Abort the task handle if it's not yet finished
        if !self.handle.is_finished() {
            debug!("RefreshTaskState: Aborting unfinished task.");
            self.handle.abort();
        } else {
            debug!("RefreshTaskState: Task already finished, no abort necessary.");
        }
    }
}

// This struct is used to track the status of each address refresh state
// TODO move this struct logic into the connection_map itself
#[derive(Default)]
pub(crate) struct RefreshConnectionStates {
    // Follow the refresh ops on the connections
    pub(crate) refresh_address_in_progress: HashMap<String, RefreshTaskState>,
}

impl RefreshConnectionStates {
    // Clears all ongoing refresh connection tasks and resets associated state tracking.
    //
    // - This method removes all entries in the `refresh_address_in_progress` map.
    // - The `Drop` trait is responsible for notifying the associated notifiers and aborting any unfinished refresh tasks.
    pub(crate) fn clear_refresh_state(&mut self) {
        debug!(
            "clear_refresh_state: removing all in-progress refresh connection tasks for addresses: {:?}",
            self.refresh_address_in_progress.keys()
        );

        // Clear the entire map; Drop handles the cleanup
        self.refresh_address_in_progress.clear();
    }
}

/// One removal in [`ConnectionsContainer::unconnected_nodes`], whose low 32 bits count the
/// unconnected slot-map nodes.
const NODE_REMOVAL: u64 = 1 << 32;

pub(crate) struct ConnectionsContainer<Connection> {
    connection_map: DashMap<String, ClusterNode<Connection>>,
    slot_map: SlotMap,
    /// The slot-map nodes with no entry in `connection_map` (low 32 bits), and a count of removals
    /// from `connection_map` (high 32 bits). The node count may be too high while a connection is
    /// added or removed, never too low, so a fan-out that reads zero knows every node is connected.
    /// It is recounted whenever the slot map or `connection_map` changes through `&mut self`.
    unconnected_nodes: AtomicU64,
    pub(crate) read_from_replica_strategy: ReadFromReplicaStrategy,
    topology_hash: TopologyHash,
    pub(crate) refresh_conn_state: RefreshConnectionStates,
}

impl<Connection> Drop for ConnectionsContainer<Connection> {
    fn drop(&mut self) {
        let count = count_connections!(&self.connection_map);
        Telemetry::decr_total_connections(count);
    }
}

impl<Connection> Default for ConnectionsContainer<Connection> {
    fn default() -> Self {
        Self {
            connection_map: Default::default(),
            slot_map: Default::default(),
            unconnected_nodes: AtomicU64::new(0),
            read_from_replica_strategy: ReadFromReplicaStrategy::AlwaysFromPrimary,
            topology_hash: 0,
            refresh_conn_state: Default::default(),
        }
    }
}

pub(crate) type ConnectionAndAddress<Connection> = (String, Connection);

impl<Connection> ConnectionsContainer<Connection>
where
    Connection: Clone,
{
    pub(crate) fn new(
        slot_map: SlotMap,
        connection_map: ConnectionsMap<Connection>,
        read_from_replica_strategy: ReadFromReplicaStrategy,
        topology_hash: TopologyHash,
    ) -> Self {
        let connection_map = connection_map.0;

        // Update the telemetry with the number of connections
        let count = count_connections!(&connection_map);
        Telemetry::incr_total_connections(count);

        let mut container = Self {
            connection_map,
            slot_map,
            unconnected_nodes: AtomicU64::new(0),
            read_from_replica_strategy,
            topology_hash,
            refresh_conn_state: Default::default(),
        };
        container.recount_unconnected_nodes();
        container
    }

    pub(crate) fn slot_map(&self) -> &SlotMap {
        &self.slot_map
    }

    /// See [`SlotMap::update_slot_range`], which adds no node to the slot map.
    pub(crate) fn update_slot_range(
        &mut self,
        slot: u16,
        shard_addrs: Arc<ShardAddrs>,
    ) -> RedisResult<()> {
        self.slot_map.update_slot_range(slot, shard_addrs)
    }

    /// See [`SlotMap::add_new_primary`].
    pub(crate) fn add_new_primary(
        &mut self,
        slot: u16,
        node_addr: Arc<String>,
        ip_addr: Option<IpAddr>,
    ) -> RedisResult<()> {
        let result = self.slot_map.add_new_primary(slot, node_addr, ip_addr);
        self.recount_unconnected_nodes();
        result
    }

    fn recount_unconnected_nodes(&mut self) {
        let unconnected = self
            .slot_map
            .nodes_map()
            .iter()
            .filter(|node| !self.connection_map.contains_key(node.key().as_str()))
            .count();
        *self.unconnected_nodes.get_mut() = unconnected as u64;
    }

    fn is_slot_map_node(&self, address: &String) -> bool {
        self.slot_map.nodes_map().contains_key(address)
    }

    /// Returns an iterator over the nodes in the `slot_map`, yielding tuples of
    /// (node address, (optional IP address, shard addresses)).
    pub(crate) fn slot_map_nodes(
        &self,
    ) -> impl Iterator<Item = (Arc<String>, (Option<IpAddr>, Arc<ShardAddrs>))> + '_ {
        self.slot_map
            .nodes_map()
            .iter()
            .map(|item| (item.key().clone(), item.value().clone()))
    }

    // Extends the current connection map with the provided one
    pub(crate) fn extend_connection_map(
        &mut self,
        other_connection_map: ConnectionsMap<Connection>,
    ) {
        let conn_count_before = count_connections!(&self.connection_map);
        self.connection_map.extend(other_connection_map.0);
        self.recount_unconnected_nodes();
        let conn_count_after = count_connections!(&self.connection_map);
        // Update the number of connections by the difference
        Telemetry::incr_total_connections(conn_count_after.saturating_sub(conn_count_before));
    }

    /// Returns the availability zone associated with the connection in address
    pub(crate) fn az_for_address(&self, address: &str) -> Option<String> {
        self.connection_map
            .get(address)
            .and_then(|item| item.value().user_connection.az.clone())
    }

    /// Returns true if the address represents a known primary node.
    pub(crate) fn is_primary(&self, address: &String) -> bool {
        self.connection_for_address(address).is_some() && self.slot_map.is_primary(address)
    }

    /// Round-robin across all nodes (primary + replicas) for the AllNodes strategy.
    fn round_robin_read_from_all_nodes(
        &self,
        slot_map_value: &SlotMapValue,
    ) -> Option<ConnectionAndAddress<Connection>> {
        let addrs = &slot_map_value.addrs;
        let total_nodes = addrs.replicas().len() + 1; // primary + replicas
        let initial_index = slot_map_value.last_used_node_index.load(Ordering::Relaxed);
        let mut check_count = 0;

        loop {
            check_count += 1;

            // Looped through all nodes, no connected node was found.
            if check_count > total_nodes {
                return None;
            }

            let index = (initial_index + check_count) % total_nodes;
            let address = if index == 0 {
                addrs.primary()
            } else {
                addrs.replicas()[index - 1].clone()
            };

            if let Some(connection) = self.connection_for_address(address.as_str()) {
                let _ = slot_map_value.last_used_node_index.compare_exchange_weak(
                    initial_index,
                    index,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                return Some(connection);
            }
        }
    }

    fn round_robin_read_from_replica(
        &self,
        slot_map_value: &SlotMapValue,
    ) -> Option<ConnectionAndAddress<Connection>> {
        let addrs = &slot_map_value.addrs;
        let initial_index = slot_map_value.last_used_node_index.load(Ordering::Relaxed);
        let mut check_count = 0;
        loop {
            check_count += 1;

            // Looped through all replicas, no connected replica was found.
            if check_count > addrs.replicas().len() {
                return self.connection_for_address(addrs.primary().as_str());
            }
            let index = (initial_index + check_count) % addrs.replicas().len();
            if let Some(connection) = self.connection_for_address(addrs.replicas()[index].as_str())
            {
                let _ = slot_map_value.last_used_node_index.compare_exchange_weak(
                    initial_index,
                    index,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                return Some(connection);
            }
        }
    }

    /// Returns the node's connection in the same availability zone as `client_az` in round robin strategy if exits,
    /// if not, will fall back to any available replica or primary.
    pub(crate) fn round_robin_read_from_replica_with_az_awareness(
        &self,
        slot_map_value: &SlotMapValue,
        client_az: &str,
    ) -> Option<ConnectionAndAddress<Connection>> {
        self.get_connection_by_az_affinity_strategy(slot_map_value, client_az, false)
    }

    /// Returns the node's connection in the same availability zone as `client_az`,
    /// checking replicas first, then primary, and falling back to any available node.
    pub(crate) fn round_robin_read_from_replica_with_az_awareness_replicas_and_primary(
        &self,
        slot_map_value: &SlotMapValue,
        client_az: &str,
    ) -> Option<ConnectionAndAddress<Connection>> {
        self.get_connection_by_az_affinity_strategy(slot_map_value, client_az, true)
    }

    /// Returns a connection to a node (primary or replica) in the same availability zone
    /// as `client_az`, rotating equally among all in-AZ nodes in a round robin manner.
    /// Falls back to a round robin across all nodes if no in-AZ node is available.
    pub(crate) fn round_robin_read_from_all_nodes_with_az_awareness(
        &self,
        slot_map_value: &SlotMapValue,
        client_az: &str,
    ) -> Option<ConnectionAndAddress<Connection>> {
        let addrs = &slot_map_value.addrs;
        let total_nodes = addrs.replicas().len() + 1; // primary + replicas, index 0 = primary
                                                      // `last_used_node_index` is shared with the replica-only rotations, as in the AllNodes strategy.
        let initial_index = slot_map_value.last_used_node_index.load(Ordering::Relaxed);
        let mut check_count = 0;

        loop {
            check_count += 1;

            // Looped through all nodes; no connected node found in the same availability zone.
            if check_count > total_nodes {
                break;
            }

            let index = (initial_index + check_count) % total_nodes;
            let node_address = if index == 0 {
                addrs.primary()
            } else {
                addrs.replicas()[index - 1].clone()
            };

            // Check if this node's availability zone matches the user's availability zone.
            if let Some((address, connection_details)) =
                self.connection_details_for_address(node_address.as_str())
            {
                if self.az_for_address(&address).as_deref() == Some(client_az) {
                    // Attempt to update `last_used_node_index` with the index of this node.
                    let _ = slot_map_value.last_used_node_index.compare_exchange_weak(
                        initial_index,
                        index,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    return Some((address, connection_details.conn));
                }
            }
        }

        // Fall back to any available node (primary or replica) using round-robin.
        self.round_robin_read_from_all_nodes(slot_map_value)
    }

    fn get_connection_by_az_affinity_strategy(
        &self,
        slot_map_value: &SlotMapValue,
        client_az: &str,
        check_primary: bool, // Strategy flag
    ) -> Option<ConnectionAndAddress<Connection>> {
        let addrs = &slot_map_value.addrs;
        let initial_index = slot_map_value.last_used_node_index.load(Ordering::Relaxed);
        let mut retries = 0usize;

        // Step 1: Try to find a replica in the same AZ
        loop {
            retries = retries.saturating_add(1);
            // Looped through all replicas; no connected replica found in the same availability zone.
            if retries > addrs.replicas().len() {
                break;
            }

            // Calculate index based on initial index and check count.
            let index = (initial_index + retries) % addrs.replicas().len();
            let replica = &addrs.replicas()[index];

            // Check if this replica’s availability zone matches the user’s availability zone.
            if let Some((address, connection_details)) =
                self.connection_details_for_address(replica.as_str())
            {
                if self.az_for_address(&address).as_deref() == Some(client_az) {
                    // Attempt to update `last_used_node_index` with the index of this replica.
                    let _ = slot_map_value.last_used_node_index.compare_exchange_weak(
                        initial_index,
                        index,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    return Some((address, connection_details.conn));
                }
            }
        }

        // Step 2: Check if primary is in the same AZ
        if check_primary {
            if let Some((address, connection_details)) =
                self.connection_details_for_address(addrs.primary().as_str())
            {
                if self.az_for_address(&address).as_deref() == Some(client_az) {
                    return Some((address, connection_details.conn));
                }
            }
        }

        // Step 3: Fall back to any available replica using round-robin or primary if needed
        self.round_robin_read_from_replica(slot_map_value)
    }

    fn lookup_route(&self, route: &Route) -> Option<ConnectionAndAddress<Connection>> {
        let slot_map_value = self.slot_map.slot_value_for_route(route)?;
        let addrs = &slot_map_value.addrs;
        if addrs.replicas().is_empty() {
            return self.connection_for_address(addrs.primary().as_str());
        }

        match route.slot_addr() {
            // Master strategy will be in use when the command is not read_only
            SlotAddr::Master => self.connection_for_address(addrs.primary().as_str()),
            // ReplicaOptional strategy will be in use when the command is read_only
            SlotAddr::ReplicaOptional => match &self.read_from_replica_strategy {
                ReadFromReplicaStrategy::AlwaysFromPrimary => {
                    self.connection_for_address(addrs.primary().as_str())
                }
                ReadFromReplicaStrategy::RoundRobin => {
                    self.round_robin_read_from_replica(slot_map_value)
                }
                ReadFromReplicaStrategy::AllNodes => {
                    self.round_robin_read_from_all_nodes(slot_map_value)
                }
                ReadFromReplicaStrategy::AZAffinity(az) => {
                    self.round_robin_read_from_replica_with_az_awareness(slot_map_value, az)
                }
                ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(az) => self
                    .round_robin_read_from_replica_with_az_awareness_replicas_and_primary(
                        slot_map_value,
                        az,
                    ),
                ReadFromReplicaStrategy::AZAffinityAllNodes(az) => {
                    self.round_robin_read_from_all_nodes_with_az_awareness(slot_map_value, az)
                }
            },
            // Explicit replica routes stay in the replica rotation for every strategy:
            // in-AZ replicas first for the AZ strategies, then any replica, and the
            // primary only if no replica is connected.
            SlotAddr::ReplicaRequired => match &self.read_from_replica_strategy {
                ReadFromReplicaStrategy::AZAffinity(az)
                | ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(az)
                | ReadFromReplicaStrategy::AZAffinityAllNodes(az) => {
                    self.round_robin_read_from_replica_with_az_awareness(slot_map_value, az)
                }
                _ => self.round_robin_read_from_replica(slot_map_value),
            },
        }
    }

    /// Whether looking `route` up may read and advance a slot's round-robin node index
    /// (`last_used_node_index`), i.e. whether `lookup_route` may pick one of several nodes.
    /// Only primary-only lookups return `false`. Conservative: a slot without replicas returns
    /// `true` here although its lookup never rotates.
    ///
    /// The round-robin index is advanced with a single optimistic compare-exchange, which is
    /// exact only while one task makes all lookups (the cluster event loop). Callers that look
    /// routes up concurrently from many tasks use this to leave rotating lookups to that task.
    pub(crate) fn route_uses_node_rotation(&self, route: &Route) -> bool {
        match route.slot_addr() {
            SlotAddr::Master => false,
            SlotAddr::ReplicaOptional => !matches!(
                self.read_from_replica_strategy,
                ReadFromReplicaStrategy::AlwaysFromPrimary
            ),
            SlotAddr::ReplicaRequired => true,
        }
    }

    /// Whether `lookup_route` never sends `route` to a replica: a primary-only lookup, or any
    /// lookup of a slot with no replicas in the slot map or of a slot the map does not list.
    pub(crate) fn route_reaches_primary(&self, route: &Route) -> bool {
        !self.route_uses_node_rotation(route)
            || self
                .slot_map
                .slot_value_for_route(route)
                .map_or(true, |slot_value| slot_value.addrs.replicas().is_empty())
    }

    /// Whether `address`, which may not own a command's slot, may be sent a command whose
    /// [`RoutingInfo::other_nodes`](crate::cluster_routing::RoutingInfo::other_nodes) is
    /// `other_nodes`. Connections are sent READONLY only under a replica read strategy, and a
    /// primary never answers for a slot it does not own.
    pub(crate) fn may_send_to(&self, other_nodes: OtherNodes, address: &String) -> bool {
        match other_nodes {
            OtherNodes::Redirect => true,
            OtherNodes::NotReadonly => {
                self.read_from_replica_strategy == ReadFromReplicaStrategy::AlwaysFromPrimary
                    || self.is_primary(address)
            }
            OtherNodes::None => false,
        }
    }

    pub(crate) fn connection_for_route(
        &self,
        route: &Route,
    ) -> Option<ConnectionAndAddress<Connection>> {
        self.lookup_route(route).or_else(|| {
            if route.slot_addr() != SlotAddr::Master {
                self.lookup_route(&Route::new(route.slot(), SlotAddr::Master))
            } else {
                None
            }
        })
    }

    // Fetches the master address for a given route.
    // Returns `None` if no master address can be resolved.
    pub(crate) fn address_for_route(&self, route: &Route) -> Option<String> {
        let slot_map_value = self.slot_map.slot_value_for_route(route)?;
        Some(slot_map_value.addrs.primary().clone().to_string())
    }

    // Retrieves the notifier for a reconnect task associated with a given route.
    // Returns `Some(Arc<Notify>)` if a reconnect task is in the `Reconnecting` state.
    // Returns `None` if:
    // - There is no refresh task for the route's address.
    // - The reconnect task is in `ReconnectingTooLong` state, with a debug log for clarity.
    pub(crate) fn notifier_for_route(&self, route: &Route) -> Option<Arc<Notify>> {
        let address = self.address_for_route(route)?;
        self.notifier_for_address(&address)
    }

    // Returns the notifier of the refresh task in progress for `address`, if any.
    pub(crate) fn notifier_for_address(&self, address: &str) -> Option<Arc<Notify>> {
        if let Some(task_state) = self
            .refresh_conn_state
            .refresh_address_in_progress
            .get(address)
        {
            match &task_state.status {
                RefreshTaskStatus::Reconnecting(notifier) => {
                    debug!(
                        "notifier_for_address: Found reconnect notifier for address: {}",
                        address
                    );
                    Some(notifier.get_notifier())
                }
                RefreshTaskStatus::ReconnectingTooLong => {
                    debug!(
                        "notifier_for_address: Address {} is in ReconnectingTooLong state. No notifier will be returned.",
                        address
                    );
                    None
                }
            }
        } else {
            debug!(
                "notifier_for_address: No refresh task exists for address: {}. No notifier will be returned.",
                address
            );
            None
        }
    }

    pub(crate) fn all_node_connections(
        &self,
    ) -> impl Iterator<Item = ConnectionAndAddress<Connection>> + '_ {
        self.connection_map.iter().map(move |item| {
            let (node, address) = (item.key(), item.value());
            (node.clone(), address.user_connection.conn.clone())
        })
    }

    /// Connected nodes that currently have no management connection, as `(address, node)`. The
    /// caller dials a management connection out of band and attaches it with
    /// [`Self::attach_management_connection_if_absent`], leaving the user connection in place.
    pub(crate) fn nodes_without_management_connection(
        &self,
    ) -> Vec<(String, ClusterNode<Connection>)> {
        self.connection_map
            .iter()
            .filter(|item| item.value().management_connection.is_none())
            .map(|item| (item.key().clone(), item.value().clone()))
            .collect()
    }

    /// Attaches `management_connection` to the node at `address`, but only if it is still present
    /// and still has no management connection, and reports whether it did. The update is atomic
    /// against other connection-map writers, and the node's user connection is left untouched.
    pub(crate) fn attach_management_connection_if_absent(
        &self,
        address: &str,
        management_connection: ConnectionDetails<Connection>,
    ) -> bool {
        if let Some(mut node) = self.connection_map.get_mut(address) {
            if node.management_connection.is_none() {
                node.management_connection = Some(management_connection);
                Telemetry::incr_total_connections(1);
                return true;
            }
        }
        false
    }

    pub(crate) fn all_primary_connections(
        &self,
    ) -> impl Iterator<Item = ConnectionAndAddress<Connection>> + '_ {
        self.slot_map
            .addresses_for_all_primaries()
            .into_iter()
            .flat_map(|addr| self.connection_for_address(&addr))
    }

    /// `targets` applied to the connections of all nodes (only primaries if `primaries_only`),
    /// or `None` if a slot-map node has no connection, or lost it while `targets` ran. This costs
    /// two reads of one counter more than the walk itself.
    pub(crate) fn with_every_node_connected<R>(
        &self,
        primaries_only: bool,
        targets: impl FnOnce(&mut dyn Iterator<Item = ConnectionAndAddress<Connection>>) -> R,
    ) -> Option<R> {
        let before = self.unconnected_nodes.load(Ordering::Acquire);
        if before as u32 != 0 {
            return None;
        }
        let result = if primaries_only {
            targets(&mut self.all_primary_connections())
        } else {
            targets(&mut self.all_node_connections())
        };
        // A removal the walk saw was counted before it happened.
        (self.unconnected_nodes.load(Ordering::Acquire) == before).then_some(result)
    }

    /// The connections of all nodes (only primaries if `primaries_only`), and
    /// the slot-map nodes among them with no connection, which
    /// `all_node_connections` and `all_primary_connections` skip. Each address
    /// is in exactly one of the two, even while nodes connect or leave.
    pub(crate) fn connections_and_unconnected_nodes(
        &self,
        primaries_only: bool,
    ) -> (Vec<ConnectionAndAddress<Connection>>, Vec<String>) {
        // All nodes also covers connected nodes the slot map does not list.
        let (connections, nodes): (Vec<_>, _) = if primaries_only {
            let nodes = self.slot_map.addresses_for_all_primaries();
            let connections = nodes
                .iter()
                .filter_map(|address| self.connection_for_address(address))
                .collect();
            (connections, nodes)
        } else {
            let connections = self.all_node_connections().collect();
            (connections, self.slot_map.all_node_addresses())
        };
        let connected: HashSet<&str> = connections
            .iter()
            .map(|(address, _)| address.as_str())
            .collect();
        let unconnected = nodes
            .into_iter()
            .filter(|address| !connected.contains(address.as_str()))
            .map(|address| address.to_string())
            .collect();
        (connections, unconnected)
    }

    /// Takes over the reconnect tasks of slot-map nodes that have no connection here, so a
    /// node that is still down is reconnected when it comes back. The other tasks are
    /// dropped, which aborts them.
    pub(crate) fn adopt_reconnect_tasks(&mut self, mut tasks: HashMap<String, RefreshTaskState>) {
        let slot_map_nodes = self.slot_map.all_node_addresses();
        tasks.retain(|address, _| {
            slot_map_nodes.contains(address) && !self.connection_map.contains_key(address)
        });
        self.refresh_conn_state.refresh_address_in_progress = tasks;
    }

    pub(crate) fn node_for_address(&self, address: &str) -> Option<ClusterNode<Connection>> {
        self.connection_map
            .get(address)
            .map(|item| item.value().clone())
    }

    pub(crate) fn connection_for_address(
        &self,
        address: &str,
    ) -> Option<ConnectionAndAddress<Connection>> {
        self.connection_map.get(address).map(|item| {
            let (address, conn) = (item.key(), item.value());
            (address.clone(), conn.user_connection.conn.clone())
        })
    }

    /// Returns the management connection for the given address if it exists,
    /// otherwise returns the user connection.
    pub(crate) fn management_connection_for_address(
        &self,
        address: &str,
    ) -> Option<ConnectionAndAddress<Connection>> {
        self.connection_map.get(address).map(|item| {
            let (address, conn) = (item.key(), item.value());
            (
                address.clone(),
                conn.get_connection(&ConnectionType::PreferManagement),
            )
        })
    }

    pub(crate) fn connection_details_for_address(
        &self,
        address: &str,
    ) -> Option<ConnectionAndAddress<ConnectionDetails<Connection>>> {
        self.connection_map.get(address).map(|item| {
            let (address, conn) = (item.key(), item.value());
            (address.clone(), conn.user_connection.clone())
        })
    }

    pub(crate) fn random_connections(
        &self,
        amount: usize,
        conn_type: ConnectionType,
    ) -> Option<Vec<ConnectionAndAddress<Connection>>> {
        (!self.connection_map.is_empty()).then_some({
            self.connection_map
                .iter()
                .choose_multiple(&mut rand::rng(), amount)
                .into_iter()
                .map(move |item| {
                    let (address, node) = (item.key(), item.value());
                    let conn = node.get_connection(&conn_type);
                    (address.clone(), conn)
                })
                .collect::<Vec<_>>()
        })
    }

    pub(crate) fn replace_or_add_connection_for_address(
        &self,
        address: impl Into<String>,
        node: ClusterNode<Connection>,
    ) -> String {
        let address = address.into();

        // Increase the total number of connections by the number of connections managed by `node`
        Telemetry::incr_total_connections(node.connections_count());

        if let Some(old_conn) = self.connection_map.insert(String::clone(&address), node) {
            // We are replacing a node. Reduce the counter by the number of connections managed by
            // the old connection
            Telemetry::decr_total_connections(old_conn.connections_count());
        } else if self.is_slot_map_node(&address) {
            // Uncounted only after the node is in the map.
            self.unconnected_nodes.fetch_sub(1, Ordering::AcqRel);
        };
        address
    }

    pub(crate) fn remove_node(&self, address: &String) -> Option<ClusterNode<Connection>> {
        // Counted before the node leaves the map, so a fan-out that finds it missing sees the
        // count change.
        let counted = self.is_slot_map_node(address);
        if counted {
            self.unconnected_nodes
                .fetch_add(NODE_REMOVAL + 1, Ordering::AcqRel);
        }
        if let Some((_key, old_conn)) = self.connection_map.remove(address) {
            Telemetry::decr_total_connections(old_conn.connections_count());
            Some(old_conn)
        } else {
            if counted {
                self.unconnected_nodes.fetch_sub(1, Ordering::AcqRel);
            }
            None
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.connection_map.len()
    }

    /// The connected nodes. Nodes are added and removed only through the methods that keep
    /// `unconnected_nodes` exact.
    pub(crate) fn connected_nodes(
        &self,
    ) -> impl Iterator<Item = RefMulti<'_, String, ClusterNode<Connection>>> {
        self.connection_map.iter()
    }

    pub(crate) fn get_current_topology_hash(&self) -> TopologyHash {
        self.topology_hash
    }

    /// Returns true if the connections container contains no connections.
    pub(crate) fn is_empty(&self) -> bool {
        self.connection_map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::cluster_routing::Slot;

    use super::*;

    #[tokio::test]
    async fn refresh_task_generation_identity_does_not_survive_clear_and_reinsert() {
        let address = "node:6379".to_owned();
        let old_token = Arc::new(());
        let old_state = RefreshTaskState::new(
            tokio::spawn(async {}),
            RefreshTaskNotifier::new(),
            old_token.clone(),
            true,
        );
        let mut states = HashMap::new();
        states.insert(address.clone(), old_state);

        let new_token = Arc::new(());
        states.clear();
        states.insert(
            address,
            RefreshTaskState::new(
                tokio::spawn(async {}),
                RefreshTaskNotifier::new(),
                new_token.clone(),
                true,
            ),
        );

        let current = states.values().next().unwrap();
        assert!(!current.is_same_generation(&old_token));
        assert!(current.is_same_generation(&new_token));
    }
    impl<Connection> ClusterNode<Connection>
    where
        Connection: Clone,
    {
        pub(crate) fn new_only_with_user_conn(user_connection: Connection) -> Self {
            let ip = None;
            let az = None;
            Self {
                user_connection: (user_connection, ip, az).into(),
                management_connection: None,
            }
        }
    }
    fn remove_nodes(container: &ConnectionsContainer<usize>, addresses: &[&str]) {
        for address in addresses {
            container.remove_node(&(*address).into());
        }
    }

    fn remove_all_connections(container: &ConnectionsContainer<usize>) {
        remove_nodes(
            container,
            &[
                "primary1",
                "primary2",
                "primary3",
                "replica2-1",
                "replica3-1",
                "replica3-2",
            ],
        );
    }

    fn one_of(
        connection: Option<ConnectionAndAddress<usize>>,
        expected_connections: &[usize],
    ) -> bool {
        let found = connection.unwrap().1;
        expected_connections.contains(&found)
    }
    fn create_cluster_node(
        connection: usize,
        use_management_connections: bool,
        node_az: Option<String>,
    ) -> ClusterNode<usize> {
        let ip = None;
        ClusterNode::new(
            (connection, ip, node_az.clone()).into(),
            if use_management_connections {
                Some((connection * 10, ip, node_az).into())
            } else {
                None
            },
        )
    }

    fn create_container_with_az_strategy(
        use_management_connections: bool,
        strategy: Option<ReadFromReplicaStrategy>,
    ) -> ConnectionsContainer<usize> {
        let slot_map = SlotMap::new(
            vec![
                Slot::new(1, 1000, "primary1".to_owned(), Vec::new()),
                Slot::new(
                    1002,
                    2000,
                    "primary2".to_owned(),
                    vec!["replica2-1".to_owned()],
                ),
                Slot::new(
                    2001,
                    3000,
                    "primary3".to_owned(),
                    vec![
                        "replica3-1".to_owned(),
                        "replica3-2".to_owned(),
                        "replica3-3".to_owned(),
                    ],
                ),
            ],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary, // this argument shouldn't matter, since we overload the RFR strategy.
        );
        let connection_map = DashMap::new();
        connection_map.insert(
            "primary1".into(),
            create_cluster_node(1, use_management_connections, None),
        );
        connection_map.insert(
            "primary2".into(),
            create_cluster_node(2, use_management_connections, None),
        );
        connection_map.insert(
            "primary3".into(),
            create_cluster_node(3, use_management_connections, None),
        );
        connection_map.insert(
            "replica2-1".into(),
            create_cluster_node(21, use_management_connections, None),
        );
        connection_map.insert(
            "replica3-1".into(),
            create_cluster_node(31, use_management_connections, Some("use-1a".to_string())),
        );
        connection_map.insert(
            "replica3-2".into(),
            create_cluster_node(32, use_management_connections, Some("use-1b".to_string())),
        );
        connection_map.insert(
            "replica3-3".into(),
            create_cluster_node(33, use_management_connections, Some("use-1a".to_string())),
        );

        ConnectionsContainer::new(
            slot_map,
            ConnectionsMap(connection_map),
            strategy.unwrap_or(ReadFromReplicaStrategy::AZAffinity("use-1a".to_string())),
            0,
        )
    }

    fn create_container_with_strategy(
        strategy: ReadFromReplicaStrategy,
        use_management_connections: bool,
    ) -> ConnectionsContainer<usize> {
        let slot_map = SlotMap::new(
            vec![
                Slot::new(1, 1000, "primary1".to_owned(), Vec::new()),
                Slot::new(
                    1002,
                    2000,
                    "primary2".to_owned(),
                    vec!["replica2-1".to_owned()],
                ),
                Slot::new(
                    2001,
                    3000,
                    "primary3".to_owned(),
                    vec!["replica3-1".to_owned(), "replica3-2".to_owned()],
                ),
            ],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary, // this argument shouldn't matter, since we overload the RFR strategy.
        );
        let connection_map = DashMap::new();
        connection_map.insert(
            "primary1".into(),
            create_cluster_node(1, use_management_connections, None),
        );
        connection_map.insert(
            "primary2".into(),
            create_cluster_node(2, use_management_connections, None),
        );
        connection_map.insert(
            "primary3".into(),
            create_cluster_node(3, use_management_connections, None),
        );
        connection_map.insert(
            "replica2-1".into(),
            create_cluster_node(21, use_management_connections, None),
        );
        connection_map.insert(
            "replica3-1".into(),
            create_cluster_node(31, use_management_connections, None),
        );
        connection_map.insert(
            "replica3-2".into(),
            create_cluster_node(32, use_management_connections, None),
        );

        ConnectionsContainer::new(slot_map, ConnectionsMap(connection_map), strategy, 0)
    }

    fn create_container() -> ConnectionsContainer<usize> {
        create_container_with_strategy(ReadFromReplicaStrategy::RoundRobin, false)
    }

    #[test]
    fn route_uses_node_rotation_only_for_lookups_that_may_pick_a_replica() {
        let route = |slot_addr| Route::new(1500, slot_addr);
        let primary_only =
            create_container_with_strategy(ReadFromReplicaStrategy::AlwaysFromPrimary, false);
        assert!(!primary_only.route_uses_node_rotation(&route(SlotAddr::Master)));
        assert!(!primary_only.route_uses_node_rotation(&route(SlotAddr::ReplicaOptional)));
        // An explicit replica route rotates over replicas even with AlwaysFromPrimary.
        assert!(primary_only.route_uses_node_rotation(&route(SlotAddr::ReplicaRequired)));

        for strategy in [
            ReadFromReplicaStrategy::RoundRobin,
            ReadFromReplicaStrategy::AllNodes,
            ReadFromReplicaStrategy::AZAffinity("use-1a".to_owned()),
            ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary("use-1a".to_owned()),
            ReadFromReplicaStrategy::AZAffinityAllNodes("use-1a".to_owned()),
        ] {
            let container = create_container_with_strategy(strategy.clone(), false);
            assert!(
                !container.route_uses_node_rotation(&route(SlotAddr::Master)),
                "{strategy:?}"
            );
            assert!(
                container.route_uses_node_rotation(&route(SlotAddr::ReplicaOptional)),
                "{strategy:?}"
            );
            assert!(
                container.route_uses_node_rotation(&route(SlotAddr::ReplicaRequired)),
                "{strategy:?}"
            );
        }
    }

    #[test]
    fn route_reaches_primary_unless_its_lookup_may_pick_a_replica() {
        let container = create_container();
        let read = |slot| Route::new(slot, SlotAddr::ReplicaOptional);
        // Slot 500 has no replicas and the slot map lists no range for slot 1001.
        assert!(container.route_reaches_primary(&read(500)));
        assert!(container.route_reaches_primary(&read(1001)));
        assert!(!container.route_reaches_primary(&read(1500)));
        assert!(container.route_reaches_primary(&Route::new(1500, SlotAddr::Master)));
    }

    #[test]
    fn get_connection_for_primary_route() {
        let container = create_container();

        assert!(container
            .connection_for_route(&Route::new(0, SlotAddr::Master))
            .is_none());

        assert_eq!(
            1,
            container
                .connection_for_route(&Route::new(500, SlotAddr::Master))
                .unwrap()
                .1
        );

        assert_eq!(
            1,
            container
                .connection_for_route(&Route::new(1000, SlotAddr::Master))
                .unwrap()
                .1
        );

        assert!(container
            .connection_for_route(&Route::new(1001, SlotAddr::Master))
            .is_none());

        assert_eq!(
            2,
            container
                .connection_for_route(&Route::new(1002, SlotAddr::Master))
                .unwrap()
                .1
        );

        assert_eq!(
            2,
            container
                .connection_for_route(&Route::new(1500, SlotAddr::Master))
                .unwrap()
                .1
        );

        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::Master))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_connection_for_replica_route() {
        let container = create_container();

        assert!(container
            .connection_for_route(&Route::new(1001, SlotAddr::ReplicaOptional))
            .is_none());

        assert_eq!(
            21,
            container
                .connection_for_route(&Route::new(1002, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        assert_eq!(
            21,
            container
                .connection_for_route(&Route::new(1500, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        assert!(one_of(
            container.connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional)),
            &[31, 32],
        ));
    }

    #[test]
    fn get_primary_connection_for_replica_route_if_no_replicas_were_added() {
        let container = create_container();

        assert!(container
            .connection_for_route(&Route::new(0, SlotAddr::ReplicaOptional))
            .is_none());

        assert_eq!(
            1,
            container
                .connection_for_route(&Route::new(500, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        assert_eq!(
            1,
            container
                .connection_for_route(&Route::new(1000, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_replica_connection_for_replica_route_if_some_but_not_all_replicas_were_removed() {
        let container = create_container();
        container.remove_node(&"replica3-2".into());

        assert_eq!(
            31,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_replica_connection_for_replica_route_if_replica_is_required_even_if_strategy_is_always_from_primary(
    ) {
        let container =
            create_container_with_strategy(ReadFromReplicaStrategy::AlwaysFromPrimary, false);

        assert!(one_of(
            container.connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired)),
            &[31, 32],
        ));
    }

    #[test]
    fn get_primary_connection_for_replica_route_if_all_replicas_were_removed() {
        let container = create_container();
        remove_nodes(&container, &["replica2-1", "replica3-1", "replica3-2"]);

        assert_eq!(
            2,
            container
                .connection_for_route(&Route::new(1002, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        assert_eq!(
            2,
            container
                .connection_for_route(&Route::new(1500, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_connection_for_az_affinity_route() {
        let container = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinity("use-1a".to_string())),
        );

        // slot number is not exits
        assert!(container
            .connection_for_route(&Route::new(1001, SlotAddr::ReplicaOptional))
            .is_none());
        // Get the replica that holds the slot 1002
        assert_eq!(
            21,
            container
                .connection_for_route(&Route::new(1002, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        // Get the Primary that holds the slot 1500
        assert_eq!(
            2,
            container
                .connection_for_route(&Route::new(1500, SlotAddr::Master))
                .unwrap()
                .1
        );

        // receive one of the replicas that holds the slot 2001 and is in the availability zone of the client ("use-1a")
        assert!(one_of(
            container.connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired)),
            &[31, 33],
        ));

        // remove the replica in the same client's az and get the other replica in the same az
        remove_nodes(&container, &["replica3-3"]);
        assert_eq!(
            31,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        // remove the replica in the same clients az and get the other replica
        remove_nodes(&container, &["replica3-1"]);
        assert_eq!(
            32,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );

        // remove the last replica and get the primary
        remove_nodes(&container, &["replica3-2"]);
        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_connection_for_az_affinity_route_round_robin() {
        let container = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinity("use-1a".to_string())),
        );

        let mut addresses = vec![
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                .unwrap()
                .1,
        ];
        addresses.sort();
        assert_eq!(addresses, vec![31, 31, 33, 33]);
    }

    #[test]
    fn get_connection_for_az_affinity_replicas_and_primary_route() {
        // Create a container with AZAffinityReplicasAndPrimary strategy
        let container: ConnectionsContainer<usize> = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                "use-1a".to_string(),
            )),
        );
        // Modify the AZ of primary1
        container
            .connection_map
            .get_mut("primary1")
            .unwrap()
            .user_connection
            .az = Some("use-1b".to_string());

        // Modify the AZ of primary2
        container
            .connection_map
            .get_mut("primary2")
            .unwrap()
            .user_connection
            .az = Some("use-1c".to_string());

        // Modify the AZ of primary3
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1b".to_string());

        // Modify the AZ of replica2-1
        container
            .connection_map
            .get_mut("replica2-1")
            .unwrap()
            .user_connection
            .az = Some("use-1c".to_string());

        // Slot number does not exist (slot 1001 wasn't assigned to any primary)
        assert!(container
            .connection_for_route(&Route::new(1001, SlotAddr::ReplicaOptional))
            .is_none());

        // Test getting replica in client's AZ for slot 2001
        assert!(one_of(
            container.connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired)),
            &[31, 33],
        ));

        // Remove one replica in the client's AZ
        remove_nodes(&container, &["replica3-3"]);

        // Should still get the remaining replica in the client's AZ
        assert_eq!(
            31,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                .unwrap()
                .1
        );

        // Remove all replicas in the client's AZ
        remove_nodes(&container, &["replica3-1"]);

        // Test falling back to replica in different AZ
        assert_eq!(
            32,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                .unwrap()
                .1
        );

        // Set the primary to be in the client's AZ
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1a".to_string());

        // Remove the last replica
        remove_nodes(&container, &["replica3-2"]);

        // Should now fall back to the primary in the client's AZ
        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::Master))
                .unwrap()
                .1
        );

        // Move the primary out of the client's AZ
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1b".to_string());

        // Test falling back to replica under different primary
        assert_eq!(
            21,
            container
                .connection_for_route(&Route::new(1002, SlotAddr::ReplicaRequired))
                .unwrap()
                .1
        );

        // Remove all replicas
        remove_nodes(&container, &["replica2-1"]);

        // Test falling back to available primaries with their respective slots
        assert!(one_of(
            container.connection_for_route(&Route::new(1002, SlotAddr::Master)),
            &[2],
        ));
        assert!(one_of(
            container.connection_for_route(&Route::new(500, SlotAddr::Master)),
            &[1],
        ));
    }

    #[test]
    fn get_replica_connection_for_replica_route_with_az_affinity_replicas_and_primary_when_only_the_primary_is_in_az(
    ) {
        let container: ConnectionsContainer<usize> = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                "use-1a".to_string(),
            )),
        );
        // Slot 2001: the primary is in the client's AZ, all three connected replicas are not.
        for (node, az) in [
            ("primary3", "use-1a"),
            ("replica3-1", "use-1b"),
            ("replica3-3", "use-1b"),
        ] {
            container
                .connection_map
                .get_mut(node)
                .unwrap()
                .user_connection
                .az = Some(az.to_string());
        }

        let mut addresses: Vec<usize> = (0..6)
            .map(|_| {
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                    .unwrap()
                    .1
            })
            .collect();
        addresses.sort();
        assert_eq!(addresses, vec![31, 31, 32, 32, 33, 33]);
    }

    #[test]
    fn get_connection_for_az_affinity_all_nodes_route_round_robin() {
        // Create a container with AZAffinityAllNodes strategy
        let container: ConnectionsContainer<usize> = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinityAllNodes(
                "use-1a".to_string(),
            )),
        );

        // Set the primary of the slot to the client's AZ
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1a".to_string());

        // The primary and the two in-AZ replicas should be rotated equally
        let mut addresses: Vec<usize> = (0..6)
            .map(|_| {
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                    .unwrap()
                    .1
            })
            .collect();
        addresses.sort();
        assert_eq!(addresses, vec![3, 3, 31, 31, 33, 33]);
    }

    #[test]
    fn get_connection_for_az_affinity_all_nodes_route() {
        // Create a container with AZAffinityAllNodes strategy
        let container: ConnectionsContainer<usize> = create_container_with_az_strategy(
            false,
            Some(ReadFromReplicaStrategy::AZAffinityAllNodes(
                "use-1a".to_string(),
            )),
        );

        // Set the primary of the slot to the client's AZ
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1a".to_string());

        // Slot number does not exist (slot 1001 wasn't assigned to any primary)
        assert!(container
            .connection_for_route(&Route::new(1001, SlotAddr::ReplicaOptional))
            .is_none());

        // Get one of the in-AZ nodes (primary or replica) for slot 2001
        assert!(one_of(
            container.connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional)),
            &[3, 31, 33],
        ));

        // Explicitly replica-routed commands must not be served by the in-AZ primary
        let mut addresses: Vec<usize> = (0..4)
            .map(|_| {
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                    .unwrap()
                    .1
            })
            .collect();
        addresses.sort();
        assert_eq!(addresses, vec![31, 31, 33, 33]);

        // Remove the in-AZ replicas; the in-AZ primary should now get all reads
        remove_nodes(&container, &["replica3-1", "replica3-3"]);
        for _ in 0..3 {
            assert_eq!(
                3,
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                    .unwrap()
                    .1
            );
        }

        // Move the primary out of the client's AZ; with no in-AZ node left,
        // fall back to a round robin across all remaining nodes
        container
            .connection_map
            .get_mut("primary3")
            .unwrap()
            .user_connection
            .az = Some("use-1b".to_string());
        let mut addresses: Vec<usize> = (0..4)
            .map(|_| {
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                    .unwrap()
                    .1
            })
            .collect();
        addresses.sort();
        assert_eq!(addresses, vec![3, 3, 32, 32]);

        // Write commands should still be routed to the primary
        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::Master))
                .unwrap()
                .1
        );

        // With no replica connected, an explicit replica route falls back to the primary
        remove_nodes(&container, &["replica3-2"]);
        assert_eq!(
            3,
            container
                .connection_for_route(&Route::new(2001, SlotAddr::ReplicaRequired))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_connection_by_address() {
        let container = create_container();

        assert!(container.connection_for_address("foobar").is_none());

        assert_eq!(1, container.connection_for_address("primary1").unwrap().1);
        assert_eq!(2, container.connection_for_address("primary2").unwrap().1);
        assert_eq!(3, container.connection_for_address("primary3").unwrap().1);
        assert_eq!(
            21,
            container.connection_for_address("replica2-1").unwrap().1
        );
        assert_eq!(
            31,
            container.connection_for_address("replica3-1").unwrap().1
        );
        assert_eq!(
            32,
            container.connection_for_address("replica3-2").unwrap().1
        );
    }

    #[test]
    fn get_connection_by_address_returns_none_if_connection_was_removed() {
        let container = create_container();
        container.remove_node(&"primary1".into());

        assert!(container.connection_for_address("primary1").is_none());
    }

    #[test]
    fn get_connection_by_address_returns_added_connection() {
        let container = create_container();
        let address = container.replace_or_add_connection_for_address(
            "foobar",
            ClusterNode::new_only_with_user_conn(4),
        );

        assert_eq!(
            (address, 4),
            container.connection_for_address("foobar").unwrap()
        );
    }

    #[test]
    fn get_random_connections_without_repetitions() {
        let container = create_container();

        let random_connections: HashSet<_> = container
            .random_connections(3, ConnectionType::User)
            .expect("No connections found")
            .into_iter()
            .map(|pair| pair.1)
            .collect();

        assert_eq!(random_connections.len(), 3);
        assert!(random_connections
            .iter()
            .all(|connection| [1, 2, 3, 21, 31, 32].contains(connection)));
    }

    #[test]
    fn get_random_connections_returns_none_if_all_connections_were_removed() {
        let container = create_container();
        remove_all_connections(&container);

        assert!(container
            .random_connections(1, ConnectionType::User)
            .is_none());
    }

    #[test]
    fn get_random_connections_returns_added_connection() {
        let container = create_container();
        remove_all_connections(&container);
        let address = container.replace_or_add_connection_for_address(
            "foobar",
            ClusterNode::new_only_with_user_conn(4),
        );
        let random_connections: Vec<_> = container
            .random_connections(1, ConnectionType::User)
            .expect("No connections found")
            .into_iter()
            .collect();

        assert_eq!(vec![(address, 4)], random_connections);
    }

    #[test]
    fn get_random_connections_is_bound_by_the_number_of_connections_in_the_map() {
        let container = create_container();
        let mut random_connections: Vec<_> = container
            .random_connections(1000, ConnectionType::User)
            .expect("No connections found")
            .into_iter()
            .map(|pair| pair.1)
            .collect();
        random_connections.sort();

        assert_eq!(random_connections, vec![1, 2, 3, 21, 31, 32]);
    }

    #[test]
    fn get_random_management_connections() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::RoundRobin, true);
        let mut random_connections: Vec<_> = container
            .random_connections(1000, ConnectionType::PreferManagement)
            .expect("No connections found")
            .into_iter()
            .map(|pair| pair.1)
            .collect();
        random_connections.sort();

        assert_eq!(random_connections, vec![10, 20, 30, 210, 310, 320]);
    }

    #[test]
    fn get_all_user_connections() {
        let container = create_container();
        let mut connections: Vec<_> = container
            .all_node_connections()
            .map(|conn| conn.1)
            .collect();
        connections.sort();

        assert_eq!(vec![1, 2, 3, 21, 31, 32], connections);
    }

    #[test]
    fn get_all_user_connections_returns_added_connection() {
        let container = create_container();
        container.replace_or_add_connection_for_address(
            "foobar",
            ClusterNode::new_only_with_user_conn(4),
        );

        let mut connections: Vec<_> = container
            .all_node_connections()
            .map(|conn| conn.1)
            .collect();
        connections.sort();

        assert_eq!(vec![1, 2, 3, 4, 21, 31, 32], connections);
    }

    #[test]
    fn get_all_user_connections_does_not_return_removed_connection() {
        let container = create_container();
        container.remove_node(&"primary1".into());

        let mut connections: Vec<_> = container
            .all_node_connections()
            .map(|conn| conn.1)
            .collect();
        connections.sort();

        assert_eq!(vec![2, 3, 21, 31, 32], connections);
    }

    #[test]
    fn get_all_primaries() {
        let container = create_container();

        let mut connections: Vec<_> = container
            .all_primary_connections()
            .map(|conn| conn.1)
            .collect();
        connections.sort();

        assert_eq!(vec![1, 2, 3], connections);
    }

    #[test]
    fn get_all_primaries_does_not_return_removed_connection() {
        let container = create_container();
        container.remove_node(&"primary1".into());

        let mut connections: Vec<_> = container
            .all_primary_connections()
            .map(|conn| conn.1)
            .collect();
        connections.sort();

        assert_eq!(vec![2, 3], connections);
    }

    #[tokio::test]
    async fn adopt_reconnect_tasks_keeps_only_unconnected_slot_map_nodes() {
        let mut container = create_container();
        remove_nodes(&container, &["primary1"]);
        let task = || {
            RefreshTaskState::new(
                tokio::spawn(futures::future::pending()),
                RefreshTaskNotifier::new(),
                Arc::new(()),
                false,
            )
        };

        container.adopt_reconnect_tasks(HashMap::from([
            // In the slot map with no connection: kept.
            ("primary1".to_owned(), task()),
            // Connected: dropped.
            ("primary2".to_owned(), task()),
            // Not in the slot map: dropped.
            ("removed".to_owned(), task()),
        ]));

        let kept: Vec<_> = container
            .refresh_conn_state
            .refresh_address_in_progress
            .keys()
            .collect();
        assert_eq!(kept, vec!["primary1"]);
    }

    #[test]
    fn connections_and_unconnected_nodes_split_slot_map_nodes() {
        let container = create_container();
        let (connections, unconnected) = container.connections_and_unconnected_nodes(true);
        assert_eq!(connections.len(), 3);
        assert!(unconnected.is_empty());

        remove_nodes(&container, &["primary1", "replica3-1"]);

        let (connections, unconnected) = container.connections_and_unconnected_nodes(true);
        let mut connected: Vec<_> = connections
            .into_iter()
            .map(|(address, _)| address)
            .collect();
        connected.sort();
        assert_eq!(connected, vec!["primary2", "primary3"]);
        assert_eq!(unconnected, vec!["primary1"]);

        let (connections, mut unconnected) = container.connections_and_unconnected_nodes(false);
        unconnected.sort();
        assert_eq!(connections.len(), 4);
        assert_eq!(unconnected, vec!["primary1", "replica3-1"]);
    }

    #[test]
    fn len_is_adjusted_on_removals_and_additions() {
        let container = create_container();

        assert_eq!(container.len(), 6);

        container.remove_node(&"primary1".into());
        assert_eq!(container.len(), 5);

        container.replace_or_add_connection_for_address(
            "foobar",
            ClusterNode::new_only_with_user_conn(4),
        );
        assert_eq!(container.len(), 6);
    }

    #[test]
    fn len_is_not_adjusted_on_removals_of_nonexisting_connections_or_additions_of_existing_connections(
    ) {
        let container = create_container();

        assert_eq!(container.len(), 6);

        container.remove_node(&"foobar".into());
        assert_eq!(container.len(), 6);

        container.replace_or_add_connection_for_address(
            "primary1",
            ClusterNode::new_only_with_user_conn(4),
        );
        assert_eq!(container.len(), 6);
    }

    #[test]
    fn nodes_without_management_connection_lists_only_user_only_nodes() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::RoundRobin, true);
        container
            .connection_map
            .get_mut("primary2")
            .unwrap()
            .management_connection = None;

        let nodes = container.nodes_without_management_connection();
        assert_eq!(
            nodes,
            vec![("primary2".to_owned(), create_cluster_node(2, false, None))]
        );
    }

    #[test]
    fn attach_management_connection_if_absent_attaches_to_a_user_only_node() {
        let container = create_container();

        assert!(
            container.attach_management_connection_if_absent("primary1", (99, None, None).into())
        );
        let node = container.connection_map.get("primary1").unwrap();
        assert_eq!(node.management_connection.as_ref().unwrap().conn, 99);
        assert_eq!(
            node.user_connection.conn, 1,
            "the user connection must be kept"
        );
    }

    #[test]
    fn attach_management_connection_if_absent_keeps_an_existing_management_connection() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::RoundRobin, true);

        assert!(
            !container.attach_management_connection_if_absent("primary1", (99, None, None).into())
        );
        let node = container.connection_map.get("primary1").unwrap();
        assert_eq!(node.management_connection.as_ref().unwrap().conn, 10);
        assert_eq!(node.user_connection.conn, 1);
    }

    #[test]
    fn attach_management_connection_if_absent_ignores_a_node_that_left() {
        let container = create_container();
        container.remove_node(&"primary1".into());

        assert!(
            !container.attach_management_connection_if_absent("primary1", (99, None, None).into())
        );
        assert!(container.connection_map.get("primary1").is_none());
    }

    #[test]
    fn remove_node_returns_connection_if_it_exists() {
        let container = create_container();

        let connection = container.remove_node(&"primary1".into());
        assert_eq!(connection, Some(ClusterNode::new_only_with_user_conn(1)));

        let non_connection = container.remove_node(&"foobar".into());
        assert_eq!(non_connection, None);
    }

    #[test]
    fn test_is_empty() {
        let container = create_container();

        assert!(!container.is_empty());
        container.remove_node(&"primary1".into());
        assert!(!container.is_empty());
        container.remove_node(&"primary2".into());
        container.remove_node(&"primary3".into());
        assert!(!container.is_empty());

        container.remove_node(&"replica2-1".into());
        container.remove_node(&"replica3-1".into());
        assert!(!container.is_empty());

        container.remove_node(&"replica3-2".into());
        assert!(container.is_empty());
    }

    #[test]
    fn is_primary_returns_true_for_known_primary() {
        let container = create_container();

        assert!(container.is_primary(&"primary1".into()));
    }

    #[test]
    fn is_primary_returns_false_for_known_replica() {
        let container = create_container();

        assert!(!container.is_primary(&"replica2-1".into()));
    }

    #[test]
    fn is_primary_returns_false_for_removed_node() {
        let container = create_container();
        let address = "primary1".into();
        container.remove_node(&address);

        assert!(!container.is_primary(&address));
    }

    fn node(connection: usize) -> ClusterNode<usize> {
        create_cluster_node(connection, false, None)
    }

    #[test]
    fn every_node_connected_follows_slot_map_node_connections() {
        type Change = fn(&mut ConnectionsContainer<usize>);
        let cases: [(&str, Change, bool); 10] = [
            ("no change", |_| {}, true),
            (
                "connection drops",
                |c| {
                    c.remove_node(&"replica2-1".into());
                },
                false,
            ),
            (
                "connection drops twice, then reconnects",
                |c| {
                    c.remove_node(&"primary1".into());
                    c.remove_node(&"primary1".into());
                    c.replace_or_add_connection_for_address("primary1", node(1));
                },
                true,
            ),
            (
                "connection is replaced, then drops",
                |c| {
                    c.replace_or_add_connection_for_address("primary1", node(1));
                    c.remove_node(&"primary1".into());
                },
                false,
            ),
            (
                "node outside the slot map connects",
                |c| {
                    c.replace_or_add_connection_for_address("foobar", node(7));
                },
                true,
            ),
            (
                "node outside the slot map connects and drops",
                |c| {
                    c.replace_or_add_connection_for_address("foobar", node(7));
                    c.remove_node(&"foobar".into());
                },
                true,
            ),
            (
                "refresh brings back a dropped connection",
                |c| {
                    c.remove_node(&"primary3".into());
                    c.extend_connection_map(ConnectionsMap(DashMap::from_iter([(
                        "primary3".to_owned(),
                        node(3),
                    )])));
                },
                true,
            ),
            (
                "refresh finds a node it cannot connect to",
                |c| {
                    *c = ConnectionsContainer::new(
                        SlotMap::new(
                            vec![Slot::new(1, 1000, "primary4".to_owned(), Vec::new())],
                            HashMap::new(),
                            ReadFromReplicaStrategy::AlwaysFromPrimary,
                        ),
                        ConnectionsMap(DashMap::new()),
                        ReadFromReplicaStrategy::AlwaysFromPrimary,
                        0,
                    )
                },
                false,
            ),
            (
                "MOVED to an unconnected node",
                |c| {
                    c.add_new_primary(1, Arc::new("primary4".to_owned()), None)
                        .unwrap();
                },
                false,
            ),
            (
                "MOVED to an unconnected node, which then connects",
                |c| {
                    c.add_new_primary(1, Arc::new("primary4".to_owned()), None)
                        .unwrap();
                    c.replace_or_add_connection_for_address("primary4", node(4));
                },
                true,
            ),
        ];
        for (case, change, expected) in cases {
            let mut container = create_container();
            change(&mut container);
            for primaries_only in [false, true] {
                let connected = container
                    .with_every_node_connected(primaries_only, |_| ())
                    .is_some();
                assert_eq!(
                    connected, expected,
                    "{case}, primaries only: {primaries_only}"
                );
            }
        }
    }

    #[test]
    fn every_node_connected_is_none_when_a_connection_drops_during_the_walk() {
        let container = create_container();
        let targets = container.with_every_node_connected(false, |connections| {
            container.remove_node(&"primary1".into());
            connections.count()
        });
        assert_eq!(targets, None);
    }

    #[test]
    fn test_extend_connection_map() {
        let mut container = create_container();
        let mut current_addresses: Vec<_> = container
            .all_node_connections()
            .map(|conn| conn.0)
            .collect();

        let new_node = "new_primary1".to_string();
        // Check that `new_node` not exists in the current
        assert!(container.connection_for_address(&new_node).is_none());
        // Create new connection map
        let new_connection_map = DashMap::new();
        new_connection_map.insert(new_node.clone(), create_cluster_node(1, false, None));

        // Extend the current connection map
        container.extend_connection_map(ConnectionsMap(new_connection_map));

        // Check that the new addresses vector contains both the new node and all previous nodes
        let mut new_addresses: Vec<_> = container
            .all_node_connections()
            .map(|conn| conn.0)
            .collect();
        current_addresses.push(new_node);
        current_addresses.sort();
        new_addresses.sort();
        assert_eq!(current_addresses, new_addresses);
    }

    #[test]
    fn get_connection_for_all_nodes_strategy_round_robins_across_primary_and_replicas() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::AllNodes, false);

        // Slot 2001 has primary3 (id=3) and replica3-1 (id=31), replica3-2 (id=32)
        // AllNodes should round-robin across all three nodes
        let mut addresses = Vec::new();
        for _ in 0..6 {
            addresses.push(
                container
                    .connection_for_route(&Route::new(2001, SlotAddr::ReplicaOptional))
                    .unwrap()
                    .1,
            );
        }

        // Should see primary (3) and both replicas (31, 32) in the results
        let unique_addresses: HashSet<_> = addresses.iter().collect();
        assert_eq!(
            unique_addresses.len(),
            3,
            "AllNodes should route to primary and all replicas. Got: {:?}",
            addresses
        );
        assert!(
            unique_addresses.contains(&3),
            "AllNodes should include primary"
        );
        assert!(
            unique_addresses.contains(&31),
            "AllNodes should include replica3-1"
        );
        assert!(
            unique_addresses.contains(&32),
            "AllNodes should include replica3-2"
        );
    }

    #[test]
    fn get_connection_for_all_nodes_strategy_falls_back_to_primary_when_no_replicas() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::AllNodes, false);

        // Slot 500 has only primary1 (id=1), no replicas
        // AllNodes should return primary when no replicas exist
        assert_eq!(
            1,
            container
                .connection_for_route(&Route::new(500, SlotAddr::ReplicaOptional))
                .unwrap()
                .1
        );
    }

    #[test]
    fn get_connection_for_all_nodes_strategy_with_single_replica() {
        let container = create_container_with_strategy(ReadFromReplicaStrategy::AllNodes, false);

        // Slot 1002 has primary2 (id=2) and replica2-1 (id=21)
        // AllNodes should round-robin between primary and replica
        let mut addresses = Vec::new();
        for _ in 0..4 {
            addresses.push(
                container
                    .connection_for_route(&Route::new(1002, SlotAddr::ReplicaOptional))
                    .unwrap()
                    .1,
            );
        }

        // Should see both primary (2) and replica (21)
        let unique_addresses: HashSet<_> = addresses.iter().collect();
        assert_eq!(
            unique_addresses.len(),
            2,
            "AllNodes should route to primary and replica. Got: {:?}",
            addresses
        );
        assert!(
            unique_addresses.contains(&2),
            "AllNodes should include primary"
        );
        assert!(
            unique_addresses.contains(&21),
            "AllNodes should include replica"
        );
    }
}
