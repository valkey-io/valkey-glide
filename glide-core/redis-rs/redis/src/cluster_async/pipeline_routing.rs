use crate::aio::ConnectionLike;
use crate::cluster::ReadyToDialAddress;
use crate::cluster_async::ClusterConnInner;
use crate::cluster_async::Connect;
use crate::cluster_routing::SlotAddr;
use crate::cluster_routing::{
    command_for_multi_slot_indices, MultipleNodeRoutingInfo, Redirect, ResponsePolicy,
    SingleNodeRoutingInfo,
};
use crate::cluster_routing::{OtherNodes, RoutingInfo};
use crate::cluster_slotmap::ReadFromReplicaStrategy;
use crate::types::{RetryMethod, ServerError};
use crate::Pipeline;
use crate::{cluster_routing, RedisResult, Value};
use crate::{cluster_routing::Route, Cmd, ErrorKind, RedisError};
use cluster_routing::RoutingInfo::{MultiNode, SingleNode};
use futures::FutureExt;
use glide_logger::log_error;
use glide_telemetry::GlideOpenTelemetry;
use rand::prelude::IteratorRandom;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::RecvError;

use super::boxed_sleep;
use super::CmdArg;
use super::ConnectionFuture;
use super::PendingRequest;
use super::PipelineRetryStrategy;
use super::ReconnectMode;
use super::RedirectNode;
use super::RequestInfo;
use super::{Core, InternalSingleNodeRouting, OperationTarget, Response};

pub(super) fn is_pipeline_circular_moved_redirect<C>(
    core: &Arc<super::InnerCore<C>>,
    resolved_redirect_node: Option<(&str, u16)>,
    current_address: ReadyToDialAddress,
) -> bool
where
    C: ConnectionLike + super::Connect + Clone + Send + Sync + 'static,
{
    core.is_circular_moved_redirect_prepared(resolved_redirect_node, current_address)
}

/// Represents a pipeline command execution context for a specific node
#[derive(Default)]
pub(crate) struct NodePipelineContext<C> {
    /// The pipeline of commands to be executed
    pub pipeline: Pipeline,
    /// The connection to the node
    pub connection: C,
    /// Vector of (command_index, inner_index) pairs tracking command order
    /// command_index: Position in the original pipeline
    /// inner_index: Optional sub-index for multi-node operations (e.g. MSET)
    /// ignore: Whether to ignore this commands response (e.g. `ASKING` command).
    pub command_indices: Vec<(usize, Option<usize>, bool)>,
}

/// Maps node addresses to their pipeline execution contexts
pub(crate) type NodePipelineMap<C> = HashMap<String, NodePipelineContext<C>>;

impl<C> NodePipelineContext<C> {
    fn new(connection: C) -> Self {
        Self {
            pipeline: Pipeline::new(),
            connection,
            command_indices: Vec::new(),
        }
    }

    // Adds a command to the pipeline and records its index, and whether to ignore the response
    fn add_command(
        &mut self,
        cmd: Arc<Cmd>,
        index: usize,
        inner_index: Option<usize>,
        ignore: bool,
    ) {
        self.pipeline.add_command_with_arc(cmd);
        self.command_indices.push((index, inner_index, ignore));
    }
}

/// `NodeResponse` represents a response from a node along with its source node address.
type NodeResponse = (Option<String>, Value);
/// `PipelineResponses` represents the responses for each pipeline command.
/// The outer `Vec` represents the pipeline commands, and each inner `Vec` contains (response, address) pairs.
/// Since some commands can be executed across multiple nodes (e.g., multi-node commands), a single command
/// might produce multiple responses, each from a different node. By storing the responses with their
/// respective node addresses, we ensure that we have all the information needed to aggregate the results later.
pub(crate) type PipelineResponses = Vec<Vec<NodeResponse>>;

/// `AddressAndIndices` represents the address of a node and the indices of commands associated with that node.
type AddressAndIndices = Vec<(String, Vec<(usize, Option<usize>, bool)>)>;

type PipelineRedirectEntry = (
    (usize, Option<usize>),
    String,
    ServerError,
    Option<RedirectNode>,
);

/// A mapping of command indices to their respective routing information and response aggregation policies
/// for multi-node commands.
///
///
/// - The `usize` key represents the index of the command in the pipeline.
/// - The `MultipleNodeRoutingInfo` stores routing information for the command (e.g., `AllNodes`).
/// - The `Option<ResponsePolicy>` specifies how the responses should be aggregated (e.g `AllSucceeded`).
///
/// This is used to track response policies when sending commands to multiple nodes and aggregating their responses into a single response.
pub(crate) type ResponsePoliciesMap =
    HashMap<usize, (MultipleNodeRoutingInfo, Option<ResponsePolicy>)>;

/// Adds a command to the pipeline map for a specific node address.
///
/// `add_asking` is a boolean flag that determines whether to add an `ASKING` command before the command.
/// `is_retrying` is a boolean flag that indicates whether this is a retry attempt.
#[allow(clippy::too_many_arguments)]
fn add_command_to_node_pipeline_map<C>(
    pipeline_map: &mut NodePipelineMap<C>,
    address: String,
    connection: C,
    cmd: Arc<Cmd>,
    index: usize,
    inner_index: Option<usize>,
    add_asking: bool,
    is_retrying: bool,
) where
    C: Clone,
{
    if is_retrying {
        // Record retry attempt metric if telemetry is initialized
        if let Err(e) = GlideOpenTelemetry::record_retry_attempt() {
            log_error(
                "OpenTelemetry:retry_error",
                format!("Failed to record retry attempt: {e}"),
            );
        }
    }
    if add_asking {
        let asking_cmd = Arc::new(crate::cmd::cmd("ASKING"));
        pipeline_map
            .entry(address.clone())
            .or_insert_with(|| NodePipelineContext::new(connection.clone()))
            .add_command(asking_cmd, index, inner_index, true); // mark it as ignore, as this commands response is `OK`
    }
    pipeline_map
        .entry(address)
        .or_insert_with(|| NodePipelineContext::new(connection))
        .add_command(cmd, index, inner_index, false);
}

/// Maps the commands in a pipeline to the appropriate nodes based on their routing information.
///
/// This function processes each command in the given pipeline, determines its routing information,
/// and organizes it into a map of node pipelines. It handles both single-node and multi-node routing
/// strategies and ensures that the commands are distributed accordingly.
///
/// It also collects response policies for multi-node routing and returns them along with the pipeline map.
/// This is to ensure we can aggregate responses from properly from the different nodes.
///
/// # Arguments
///
/// * `pipeline` - A reference to the pipeline containing the commands to route.
/// * `core` - The core object that provides access to connection locks and other resources.
///
/// # Returns
///
/// A `Result` containing a tuple:
/// - A `NodePipelineMap<C>` where commands are grouped by their corresponding nodes (as pipelines).
/// - A `ResponsePoliciesMap` mapping command indices to their routing information and response policies
///   for multi-node commands, used for aggregating responses later.
pub(crate) async fn map_pipeline_to_nodes<C>(
    pipeline: &crate::Pipeline,
    core: Core<C>,
    route: Option<InternalSingleNodeRouting<C>>,
) -> Result<(NodePipelineMap<C>, ResponsePoliciesMap), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    let mut pipelines_per_node = NodePipelineMap::new();
    let mut response_policies = HashMap::new();

    if let Some(route) = route {
        // If we have a route, we will use it to route the commands to the given route, instead of finding the route for each command.
        // It takes precedence over per-command routes; glide-core's `Client` rejects a pipeline with both.

        // Only a non-atomic pipeline is mapped here. `ASKING` in the same write would cover only
        // its first command, so a route that requires it gets a standalone `ASKING`, as before.
        let asking = route.requires_asking();
        let (addr, mut conn) = ClusterConnInner::get_connection(
            route,
            core,
            ClusterConnInner::<C>::cursor_cmd_in(pipeline),
        )
        .await
        .map_err(|err| (OperationTarget::NotFound, err))?;
        if asking {
            let _ = conn.req_packed_command(&crate::cmd::cmd("ASKING")).await;
        }

        let entry = pipelines_per_node
            .entry(addr)
            .or_insert_with(|| NodePipelineContext::new(conn));

        for (index, cmd) in pipeline.cmd_iter().enumerate() {
            entry.add_command(cmd.clone(), index, None, false);
        }
    } else {
        let search_coordinator = core.get_cluster_param(|params| params.search_coordinator);
        let mut batch_routing = BatchRouting {
            batch: pipeline,
            search_coordinator,
            node_by_slot: None,
        };
        for (index, cmd) in pipeline.cmd_iter().enumerate() {
            match batch_routing.command_routing(index, cmd) {
                SingleNode(route) => {
                    handle_pipeline_single_node_routing(
                        &mut pipelines_per_node,
                        cmd.clone(),
                        route.into(),
                        &core,
                        index,
                        &mut batch_routing,
                    )
                    .await?;
                }
                MultiNode((multi_node_routing, response_policy)) => {
                    //save the routing info and response policy, so we will be able to aggregate the results later
                    response_policies
                        .entry(index)
                        .or_insert((multi_node_routing.clone(), response_policy));
                    match multi_node_routing {
                        MultipleNodeRoutingInfo::AllNodes | MultipleNodeRoutingInfo::AllMasters => {
                            let connections: Vec<_> = {
                                let lock = core.conn_lock.read();
                                if matches!(multi_node_routing, MultipleNodeRoutingInfo::AllNodes) {
                                    lock.all_node_connections().collect()
                                } else {
                                    lock.all_primary_connections().collect()
                                }
                            };

                            if connections.is_empty() {
                                let error_message = if matches!(
                                    multi_node_routing,
                                    MultipleNodeRoutingInfo::AllNodes
                                ) {
                                    "No available connections to any nodes"
                                } else {
                                    "No available connections to primary nodes"
                                };
                                return Err((
                                    OperationTarget::NotFound,
                                    RedisError::from((
                                        ErrorKind::AllConnectionsUnavailable,
                                        error_message,
                                    )),
                                ));
                            }
                            for (inner_index, (address, conn)) in
                                connections.into_iter().enumerate()
                            {
                                add_command_to_node_pipeline_map(
                                    &mut pipelines_per_node,
                                    address,
                                    conn.await,
                                    cmd.clone(),
                                    index,
                                    Some(inner_index),
                                    false,
                                    false,
                                );
                            }
                        }
                        MultipleNodeRoutingInfo::MultiSlot((slots, _)) => {
                            handle_pipeline_multi_slot_routing(
                                &mut pipelines_per_node,
                                core.clone(),
                                cmd.clone(),
                                index,
                                slots,
                                &mut batch_routing,
                            )
                            .await?;
                        }
                    }
                }
            }
        }
    }
    Ok((pipelines_per_node, response_policies))
}

/// How the commands of a batch being mapped are routed.
struct BatchRouting<'a> {
    /// The batch being mapped.
    batch: &'a Pipeline,
    /// Whether keyless search queries go to a random slot.
    search_coordinator: bool,
    /// Once a slot of the batch had no connected owner, the node each slot's primary was reached
    /// at.
    node_by_slot: Option<HashMap<u16, String>>,
}

impl BatchRouting<'_> {
    /// The routing of `cmd`, the batch's command at `index` or one of its per-slot parts. A command
    /// added with its own route goes there; any other command goes where its keys or default
    /// routing send it.
    fn command_routing(&self, index: usize, cmd: &Cmd) -> RoutingInfo {
        match self.batch.command_route(index) {
            Some(route) => SingleNode(route.clone()),
            None => RoutingInfo::for_routable_with_search_coordinator(cmd, self.search_coordinator)
                .unwrap_or(SingleNode(SingleNodeRoutingInfo::Random)),
        }
    }

    /// The connected owner of `route`'s slot, while the batch has met no slot without one: one
    /// lookup, as for a single command, with no async call.
    fn connected_owner<C>(
        &self,
        core: &Core<C>,
        route: &Route,
    ) -> Option<(String, ConnectionFuture<C>)>
    where
        C: Clone,
    {
        if self.node_by_slot.is_some() {
            return None;
        }
        core.conn_lock.read().connection_for_route(route)
    }

    /// Returns the node for a batch command whose slot has no connected owner, or for any command
    /// routed by slot once the batch has met such a slot.
    ///
    /// When the slot has no connected owner, a command routed by key waits, as a single command
    /// does, for a reconnect to the owner that is in progress, then goes to a random node, whose
    /// MOVED reply updates the slot map. From the first such command on, the batch records the node
    /// each slot's primary was reached at, starting with the commands already mapped, and sends the
    /// slot's later commands for its primary there, even if the slot map changes while the batch
    /// waits. Under a replica read strategy that node is a primary when one is connected, as a
    /// replica answers its slot's reads itself. A slot's primary commands so run on one node in
    /// order, or all bounce with MOVED and are retried in order, and a read from the primary never
    /// misses an earlier write (#7950), unless, under a replica read strategy, that node is a
    /// replica, because no primary is connected or the node was demoted before the batch reached
    /// it. A command that may not go to the recorded node, such as an RDMA transfer, a command
    /// routed by a slot argument, a script called with no keys or, when that node is a READONLY
    /// replica, a key scan, looks its owner up on its own, so it can run before the slot's earlier
    /// commands that bounce off the recorded node.
    async fn fallback_node<C>(
        &mut self,
        pipeline_map: &NodePipelineMap<C>,
        route: Route,
        core: Core<C>,
        cmd: &Arc<Cmd>,
    ) -> Result<(String, C), (OperationTarget, RedisError)>
    where
        C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
    {
        let node_by_slot = match self.node_by_slot.take() {
            Some(node_by_slot) => node_by_slot,
            None => self.mapped_slot_nodes(pipeline_map, &core),
        };
        // A read that may go to a replica is not promised to see the batch's writes, and following
        // it would send a later write to that replica. A read of a slot with no replicas, or of a
        // slot the slot map does not list, never goes to a replica, so it follows.
        let other_nodes = RoutingInfo::other_nodes(&**cmd);
        let follows = follows_slot_node(cmd, other_nodes, self.search_coordinator)
            && core.conn_lock.read().route_reaches_primary(&route);
        let node_by_slot = self.node_by_slot.insert(node_by_slot);
        if let Some((address, context)) = node_by_slot
            .get(&route.slot())
            .filter(|address| follows && core.conn_lock.read().may_send_to(other_nodes, address))
            .and_then(|address| pipeline_map.get_key_value(address))
        {
            return Ok((address.clone(), context.connection.clone()));
        }
        let (mut address, mut conn) = ClusterConnInner::get_connection(
            InternalSingleNodeRouting::SpecificNode(route),
            core.clone(),
            Some(cmd.clone()),
        )
        .await
        .map_err(|err| (OperationTarget::NotFound, err))?;
        if follows {
            // Under a replica read strategy every connection was sent READONLY, so a replica
            // answers its slot's reads itself but redirects the writes. A primary runs or redirects
            // them all in order; with none connected, the slot stays on the fallback node.
            let primary = {
                let container = core.conn_lock.read();
                (container.read_from_replica_strategy != ReadFromReplicaStrategy::AlwaysFromPrimary
                    && !container.is_primary(&address))
                .then(|| container.all_primary_connections().choose(&mut rand::rng()))
                .flatten()
            };
            if let Some((primary, primary_conn)) = primary {
                address = primary;
                conn = primary_conn.await;
            }
            // A command that may not go to the recorded node, such as a key scan on a READONLY
            // replica, leaves the slot's later commands on that node.
            node_by_slot
                .entry(route.slot())
                .or_insert_with(|| address.clone());
        }
        Ok((address, conn))
    }

    /// The node each slot's primary was reached at by the batch's mapped commands.
    fn mapped_slot_nodes<C>(
        &self,
        pipeline_map: &NodePipelineMap<C>,
        core: &Core<C>,
    ) -> HashMap<u16, String>
    where
        C: Clone,
    {
        // Routing the commands hashes their keys, so it runs before the connections lock is taken.
        let mut routed: Vec<_> = pipeline_map
            .iter()
            .flat_map(|(address, context)| {
                context
                    .pipeline
                    .cmd_iter()
                    .zip(&context.command_indices)
                    .filter_map(
                        move |(cmd, (index, ..))| match self.command_routing(*index, cmd) {
                            SingleNode(SingleNodeRoutingInfo::SpecificNode(route))
                                if follows_slot_node(
                                    cmd,
                                    RoutingInfo::other_nodes(&**cmd),
                                    self.search_coordinator,
                                ) =>
                            {
                                Some((*index, route, address))
                            }
                            _ => None,
                        },
                    )
            })
            .collect();
        // A slot's commands reach two nodes only when the slot map changed between their lookups;
        // the later lookup decides.
        routed.sort_unstable_by_key(|(index, ..)| *index);
        // A mapped read that may have gone to a replica counts only when the node it reached is a
        // primary: the slot map may have changed since the read was mapped.
        let container = core.conn_lock.read();
        routed
            .into_iter()
            .filter(|(_, route, address)| {
                !container.route_uses_node_rotation(route) || container.is_primary(address)
            })
            .map(|(_, route, address)| (route.slot(), address.clone()))
            .collect()
    }
}

/// Handles pipeline commands that require single-node routing.
///
/// This function processes commands with `SingleNode` routing information and determines
/// the appropriate handling based on the routing type.
///
/// ### Parameters:
/// - `pipeline_map`: A mutable reference to the `NodePipelineMap`, representing the pipelines grouped by nodes.
/// - `cmd`: The command to process and add to the appropriate node pipeline.
/// - `routing`: The single-node routing information, which determines how the command is routed.
/// - `core`: The core object responsible for managing connections and routing logic.
/// - `index`: The position of the command in the overall pipeline.
/// - `batch_routing`: How the batch's commands are routed.
async fn handle_pipeline_single_node_routing<C>(
    pipeline_map: &mut NodePipelineMap<C>,
    cmd: Arc<Cmd>,
    routing: InternalSingleNodeRouting<C>,
    core: &Core<C>,
    index: usize,
    batch_routing: &mut BatchRouting<'_>,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    if let InternalSingleNodeRouting::SpecificNode(route) = routing {
        // The healthy path adds the command before the fallback's await: sharing one add after
        // both made mapping a healthy batch slower.
        if let Some((addr, conn)) = batch_routing.connected_owner(core, &route) {
            add_command_to_node_pipeline_map(
                pipeline_map,
                addr,
                conn.await,
                cmd,
                index,
                None,
                false,
                false,
            );
            return Ok(());
        }
        let (addr, conn) = batch_routing
            .fallback_node(pipeline_map, route, core.clone(), &cmd)
            .await?;
        add_command_to_node_pipeline_map(pipeline_map, addr, conn, cmd, index, None, false, false);
        return Ok(());
    }

    if matches!(routing, InternalSingleNodeRouting::Random) && !pipeline_map.is_empty() {
        // Adds the command to a random existing node pipeline in the pipeline map
        let mut rng = rand::rng();
        if let Some(node_context) = pipeline_map.values_mut().choose(&mut rng) {
            node_context.add_command(cmd, index, None, false);
            return Ok(());
        }
    }

    let core = core.clone();
    let (address, conn) = ClusterConnInner::get_connection(routing, core, Some(cmd.clone()))
        .await
        .map_err(|err| (OperationTarget::NotFound, err))?;

    add_command_to_node_pipeline_map(pipeline_map, address, conn, cmd, index, None, false, false);
    Ok(())
}

/// Handles multi-slot commands within a pipeline.
///
/// This function processes commands with routing information indicating multiple slots
/// (e.g., `MSET` or `MGET`), splits them into sub-commands based on their target slots,
/// and assigns these sub-commands to the appropriate pipelines for the corresponding nodes.
///
/// ### Parameters:
/// - `pipelines_by_connection`: A mutable map of node pipelines where the commands will be added.
/// - `core`: The core structure that provides access to connection management.
/// - `cmd`: The original multi-slot command that needs to be split.
/// - `index`: The index of the original command within the pipeline.
/// - `slots`: A vector containing routing information. Each entry includes:
///   - `Route`: The specific route for the slot.
///   - `Vec<usize>`: Indices of the keys within the command that map to this slot.
/// - `batch_routing`: How the batch's commands are routed.
async fn handle_pipeline_multi_slot_routing<C>(
    pipelines_by_connection: &mut NodePipelineMap<C>,
    core: Core<C>,
    cmd: Arc<Cmd>,
    index: usize,
    slots: Vec<(Route, Vec<usize>)>,
    batch_routing: &mut BatchRouting<'_>,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // inner_index is used to keep track of the index of the sub-commands in the multi slot routing info vector.
    for (inner_index, (route, indices)) in slots.iter().enumerate() {
        // create the sub-command for the slot
        let new_cmd = Arc::new(command_for_multi_slot_indices(cmd.as_ref(), indices.iter()));
        // The healthy path adds the part before the fallback's await: sharing one add after both
        // made mapping a healthy multi-key batch slower.
        if let Some((address, conn)) = batch_routing.connected_owner(&core, route) {
            add_command_to_node_pipeline_map(
                pipelines_by_connection,
                address,
                conn.await,
                new_cmd,
                index,
                Some(inner_index),
                false,
                false,
            );
            continue;
        }
        let (address, conn) = batch_routing
            .fallback_node(pipelines_by_connection, *route, core.clone(), &new_cmd)
            .await?;
        add_command_to_node_pipeline_map(
            pipelines_by_connection,
            address,
            conn,
            new_cmd,
            index,
            Some(inner_index),
            false,
            false,
        );
    }
    Ok(())
}

/// Whether the batch records and reuses the node of `cmd`'s slot, given `cmd`'s
/// [`RoutingInfo::other_nodes`]: another node may be sent `cmd`, and it is not a keyless search
/// query, which `search_coordinator` sends to any slot. Which recorded node `cmd` may follow is
/// `ConnectionsContainer::may_send_to`'s call.
fn follows_slot_node(cmd: &Cmd, other_nodes: OtherNodes, search_coordinator: bool) -> bool {
    other_nodes != OtherNodes::None
        && !(search_coordinator && RoutingInfo::is_keyless_search_query(cmd))
}

/// Collects and sends pending requests for the given pipeline map, and waits for their responses.
///
/// This function creates `PendingRequest` objects for each pipeline in the provided pipeline map,
/// adds them to the core's pending requests queue, and waits for all responses to be received.
///
/// # Arguments
///
/// * `pipeline_map` - A map of node pipelines where the commands are grouped by their corresponding nodes.
/// * `core` - The core object that provides access to connection locks and other resources.
/// * `retry` - The retry counter.
/// - `pipeline_retry_strategy`: Configures retry behavior for pipeline commands.
///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
///
/// # Returns
///
/// A tuple containing:
/// - A vector of results for each sub-pipeline execution.
/// - A vector of (address, indices, bool) pairs indicating where each response should be placed and if the response should be ignored.
pub(crate) async fn collect_and_send_pending_requests<C>(
    pipeline_map: NodePipelineMap<C>,
    core: Core<C>,
    retry: u32,
    pipeline_retry_strategy: PipelineRetryStrategy,
) -> (
    Vec<Result<RedisResult<Response>, RecvError>>,
    AddressAndIndices,
)
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // Processes the sub-pipelines to generate pending requests for execution on specific nodes.
    // Each pending request encapsulates all the necessary details for executing commands on a node.
    let (receivers, pending_requests, addresses_and_indices) =
        collect_pipeline_requests(pipeline_map, retry, pipeline_retry_strategy);

    // Add the pending requests to the pending_requests queue
    for request in pending_requests {
        let _ = core.pending_requests_tx.send(request);
    }

    // Wait for all receivers to complete and collect the responses
    let responses: Vec<_> = futures::future::join_all(receivers)
        .await
        .into_iter()
        .collect();

    (responses, addresses_and_indices)
}

/// Creates `PendingRequest` objects for each pipeline in the provided pipeline map.
///
/// This function processes the given map of node pipelines and prepares each sub-pipeline for execution
/// by creating a `PendingRequest` containing all necessary details for execution.
/// Additionally, it sets up communication channels to asynchronously receive the results of each sub-pipeline's execution.
///
/// Returns a tuple containing:
/// - **receivers**: A vector of `oneshot::Receiver` objects to receive the responses of the sub-pipeline executions.
/// - **pending_requests**: A vector of `PendingRequest` objects, each representing a pipeline scheduled for execution on a node.
/// - **addresses_and_indices**: A vector of tuples containing node addresses and their associated command indices for each sub-pipeline,
///   allowing the results to be mapped back to their original command within the original pipeline.
#[allow(clippy::type_complexity)]
fn collect_pipeline_requests<C>(
    pipelines_by_connection: NodePipelineMap<C>,
    retry: u32,
    pipeline_retry_strategy: PipelineRetryStrategy,
) -> (
    Vec<oneshot::Receiver<RedisResult<Response>>>,
    Vec<PendingRequest<C>>,
    AddressAndIndices,
)
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    let mut receivers = Vec::new();
    let mut pending_requests = Vec::new();
    let mut addresses_and_indices = Vec::new();

    for (address, context) in pipelines_by_connection {
        // Create a channel to receive the pipeline execution results
        let (sender, receiver) = oneshot::channel();
        // Add the receiver to the list of receivers
        receivers.push(receiver);
        pending_requests.push(PendingRequest {
            retry,
            sender,
            info: RequestInfo {
                cmd: CmdArg::Pipeline {
                    count: context.pipeline.len(),
                    pipeline: context.pipeline.into(),
                    offset: 0,
                    route: Some(InternalSingleNodeRouting::Connection {
                        address: address.clone(),
                        conn: async { context.connection }.boxed().shared(),
                    }),
                    // mark it as a sub-pipeline mode
                    sub_pipeline: true,
                    pipeline_retry_strategy,
                },
            },
        });
        // Record the node address and its associated command indices for result mapping
        addresses_and_indices.push((address, context.command_indices));
    }

    (receivers, pending_requests, addresses_and_indices)
}

/// Adds the result of a pipeline command to the `pipeline_responses` collection.
///
/// This function updates the `pipeline_responses` vector at the given `index` and optionally at the
/// `inner_index` if provided. If `inner_index` is `Some`, it ensures that the vector at that index is large enough
/// to hold the value and address at the specified position, resizing it if necessary. If `inner_index` is `None`,
/// the value and address are simply appended to the vector.
///
/// # Parameters
/// - `pipeline_responses`: A mutable reference to a vector of vectors that stores the results of pipeline commands.
/// - `index`: The index in `pipeline_responses` where the result should be stored.
/// - `inner_index`: An optional index within the vector at `index`, used to store the result at a specific position.
/// - `value`: The result value to store.
/// - `address`: The address associated with the result.
fn add_pipeline_result(
    pipeline_responses: &mut PipelineResponses,
    index: usize,
    inner_index: Option<usize>,
    value: Value,
    address: String,
) -> Result<(), (OperationTarget, RedisError)> {
    if let Some(responses) = pipeline_responses.get_mut(index) {
        match inner_index {
            Some(inner_index) => {
                // Ensure the vector at the given index is large enough to hold the value and address at the specified position
                if responses.len() <= inner_index {
                    // TODO - change the pipeline_responses to hold in [index] a vector already sized with the expected responses length
                    responses.resize(
                        inner_index + 1,
                        (
                            None,
                            Value::ServerError(ServerError::ExtensionError {
                                code: "PipelineNoResponse".to_string(),
                                detail: (Some("no response from node".to_string())), // we initialize it with an error, but it should be overwritten
                            }),
                        ),
                    );
                }
                responses[inner_index] = (Some(address), value);
            }
            None => {
                // If we have no `inner_index`, we expect this command to be a single node command, and therefore, have a single response
                // If the vector responses is empty, we add the value and address
                // If the vector is not empty, we check if it's only response is a ServerError, if so, we override it with the new value and address, since that means we have retried the command (e.g. on `MOVED` or `ASK` errors)
                if responses.is_empty() {
                    responses.push((Some(address), value));
                } else if let Value::ServerError(_) = responses[0].1 {
                    responses[0] = (Some(address), value);
                } else {
                    return Err((
                        OperationTarget::FatalError,
                        RedisError::from((
                            ErrorKind::ClientError,
                            "Existing response is not a ServerError; cannot override.",
                        )),
                    ));
                }
            }
        }
        Ok(())
    } else {
        Err((
            OperationTarget::FatalError,
            RedisError::from((
                ErrorKind::ClientError,
                "Index not found in pipeline responses",
            )),
        ))
    }
}

/// A retry entry representing a failed command in the pipeline.
///
/// This tuple contains:
/// - **Command Indices**: A tuple `(usize, Option<usize>)` where the first element is the index
///   of the command in the pipeline and the optional second element represents a nested or sub-index.
/// - **Node Address**: A `String` indicating the address of the node that originally handled the command.
/// - **Server Error**: A `ServerError` describing the error encountered.
type RetryEntry = ((usize, Option<usize>), String, ServerError);

/// A mapping from a retry method to the corresponding list of retry entries.
///
/// Each key is a `RetryMethod` that categorizes the type of redirection or error,
/// and each value is a vector of `RetryEntry` items that failed with that retry method.
type RetryMap = HashMap<RetryMethod, Vec<RetryEntry>>;

/// Processes pipeline responses and updates the provided `pipeline_responses` with the corresponding results.
///
/// This function iterates over the pipeline responses paired with their original command addresses and indices.
/// For each response, it:
/// - Adds each sub-response into the `pipeline_responses` at the appropriate index (if the command is not marked to be ignored).
/// - If a sub-response is a `ServerError`, it converts the error to determine the applicable retry method,
///   and then records the failed command in a retry map for later reprocessing.
/// - Generates a suitable `ServerError` if the response format is not as expected (for example, receiving a single response
///   for a pipeline containing multiple commands or a cluster scan result).
///
/// # Parameters
///
/// - `pipeline_responses`: A mutable collection that holds the responses corresponding to each command in the pipeline.
/// - `responses`: A vector of results from sub-pipelines, where each item is a `Result` containing either a successful
///   `RedisResult<Response>` or a `RecvError`.
/// - `addresses_and_indices`: A collection of pairs where each pair associates a node address with the indices
///   of commands in the pipeline that were sent to that node.
/// - `pipeline_retry_strategy`: Configures retry behavior for pipeline commands.
///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
///
/// # Returns
///
/// - **Ok**: A `RetryMap` mapping each retry method to the list of commands that failed and
///   should be retried.
/// - **Err**: A tuple `(OperationTarget, RedisError)` if a node-level or reception error occurs while processing responses.
fn process_pipeline_responses(
    pipeline_responses: &mut PipelineResponses,
    responses: Vec<Result<RedisResult<Response>, RecvError>>,
    addresses_and_indices: AddressAndIndices,
    pipeline_retry_strategy: PipelineRetryStrategy,
) -> Result<RetryMap, (OperationTarget, RedisError)> {
    let mut retry_map: RetryMap = HashMap::new();
    for ((address, command_indices), response_result) in
        addresses_and_indices.into_iter().zip(responses)
    {
        let (server_error, retry_method) = match response_result {
            Ok(Ok(Response::Multiple(values))) => {
                // Add each response to the pipeline_responses vector at the appropriate index
                for ((index, inner_index, ignore), value) in command_indices.into_iter().zip(values)
                {
                    // If the commands response is not marked to be ignored
                    if let Value::ServerError(error) = &value {
                        // Convert error and determine retry method
                        let retry_method = RedisError::from(error.clone()).retry_method();
                        update_retry_map(
                            &mut retry_map,
                            retry_method,
                            (index, inner_index),
                            address.clone(),
                            error.clone(),
                            pipeline_retry_strategy,
                        );
                    }
                    if !ignore {
                        // Add to pipeline responses
                        add_pipeline_result(
                            pipeline_responses,
                            index,
                            inner_index,
                            value,
                            address.clone(),
                        )?;
                    }
                }
                continue;
            }
            // If we received a single response for a pipeline, we will create a ServerError and append it to the relevant indices
            // We are not supposed to get in here, but it's better than using unreachable!()
            Ok(Ok(Response::Single(_))) => (
                ServerError::ExtensionError {
                    code: ("SingleResponseError".to_string()),
                    detail: (Some(
                        "Received a single response for a pipeline with multiple commands."
                            .to_string(),
                    )),
                },
                RetryMethod::NoRetry,
            ),
            // If we received a cluster scan response for a pipeline, we will create a ServerError and append it to the relevant indices
            // We are not supposed to get in here, but it's better than using unreachable!()
            Ok(Ok(Response::ClusterScanResult(_, _))) => (
                ServerError::ExtensionError {
                    code: ("ClusterScanError".to_string()),
                    detail: (Some("Received a cluster scan result inside a pipeline.".to_string())),
                },
                RetryMethod::NoRetry,
            ),

            // If we received a redis error, we will convert it to a ServerError and append it to the relevant indices.
            // A connection error stays a connection error, as it does for a command sent on its own.
            Ok(Err(err)) => {
                let retry_method = err.retry_method();
                (ServerError::from_error_keeping_kind(err), retry_method)
            }
            // If we received a receive (connection) error, we will create a ServerError and append it to the relevant indices.
            // If the pipeline retry strategy is set to retry connection errors, we will retry the commands, if not, we will trigger reconnection.
            Err(err) => (
                ServerError::from_error_keeping_kind(
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!(
                            "Cluster: Failed to receive command response from internal sender. {err:?}"
                        ),
                    )
                    .into(),
                ),
                if pipeline_retry_strategy.retry_connection_error {
                    RetryMethod::ReconnectAndRetry
                } else {
                    RetryMethod::Reconnect
                },
            ),
        };

        // Add the error to the matching indices in the pipeline_responses
        for (index, inner_index, ignore) in command_indices {
            // If the commands response is not marked to be ignored
            update_retry_map(
                &mut retry_map,
                retry_method,
                (index, inner_index),
                address.clone(),
                server_error.clone(),
                pipeline_retry_strategy,
            );
            if !ignore {
                add_pipeline_result(
                    pipeline_responses,
                    index,
                    inner_index,
                    Value::ServerError(server_error.clone()),
                    address.clone(),
                )?;
            }
        }
    }

    Ok(retry_map)
}

/// Updates the retry map with the given retry method and error information.
fn update_retry_map(
    retry_map: &mut RetryMap,
    retry_method: RetryMethod,
    indices: (usize, Option<usize>),
    address: String,
    error: ServerError,
    pipeline_retry_strategy: PipelineRetryStrategy,
) {
    let (index, inner_index) = indices;
    match retry_method {
        RetryMethod::NoRetry => {
            // Do nothing
        }
        RetryMethod::Reconnect | RetryMethod::ReconnectAndRetry => {
            // If we the retry method is reconnect and the user has set the retry_connection_error flag to true,
            // we will retry the commands, if not, we will trigger reconnection.
            let effective_retry_method = if pipeline_retry_strategy.retry_connection_error {
                RetryMethod::ReconnectAndRetry
            } else {
                retry_method
            };

            retry_map.entry(effective_retry_method).or_default().push((
                (index, inner_index),
                address,
                error,
            ));
        }
        RetryMethod::AskRedirect | RetryMethod::MovedRedirect => {
            // If the error is a redirect, we add it to the retry map regardless
            retry_map
                .entry(retry_method)
                .or_default()
                .push(((index, inner_index), address, error));
        }
        RetryMethod::RefreshSlotsAndRetry => {
            // TODO: Add support for refreshing slots and retrying in pipelines
            // https://github.com/valkey-io/valkey-glide/issues/5226
        }
        RetryMethod::RetryImmediately
        | RetryMethod::WaitAndRetry
        | RetryMethod::WaitAndRetryOnPrimaryRedirectOnReplica => {
            if pipeline_retry_strategy.retry_server_error {
                // Only add to the retry map if retries for failed commands are enabled
                retry_map.entry(retry_method).or_default().push((
                    (index, inner_index),
                    address,
                    error,
                ));
            }
        }
    }
}

/// Processes the pipeline responses and handles errors by retrying the commands.
///
/// This function serves as a loop that processes the pipeline responses and handles any errors
/// by retrying the commands that encountered the error, based on their retry method.
/// If there are no commands to retry, or we've reached the maximum number of retries, the loop exits.
///
/// # Arguments
///
/// * `responses` - A list of responses corresponding to each sub-pipeline.
/// * `addresses_and_indices` - A list of (address, indices) pairs indicating where each response should be placed.
/// * `pipeline` - A reference to the original pipeline containing the commands.
/// * `core` - The core object that provides access to connection locks and other resources.
/// * `response_policies` - A HashMap of routing info and response policies to the pipeline commands.
/// - `pipeline_retry_strategy`: Configures retry behavior for pipeline commands.
///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
pub(crate) async fn process_and_retry_pipeline_responses<C>(
    mut responses: Vec<Result<RedisResult<Response>, RecvError>>,
    mut addresses_and_indices: AddressAndIndices,
    pipeline: &crate::Pipeline,
    core: Core<C>,
    response_policies: &mut ResponsePoliciesMap,
    pipeline_retry_strategy: PipelineRetryStrategy,
) -> Result<PipelineResponses, (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // TODO: add support for user-defined retry configurations
    let retry_params = core.get_cluster_param(|params| params.retry_params.clone());

    let mut retry = 0;

    // Initialize `PipelineResponses` to store responses for each pipeline command.
    // This will be used to store the responses from the different sub-pipelines to the pipeline commands.
    // A command can have one or more responses (e.g MultiNode commands).
    // Each entry in `PipelineResponses` corresponds to a command in the original pipeline and contains
    // a vector of tuples where each tuple holds a response to the command and the address of the node that provided it.
    let mut pipeline_responses: PipelineResponses = vec![Vec::new(); pipeline.len()];
    loop {
        match process_pipeline_responses(
            &mut pipeline_responses,
            responses,
            addresses_and_indices,
            pipeline_retry_strategy,
        ) {
            Ok(retry_map) => {
                // If there are no retirable errors, or we have reached the maximum number of retries, we're done
                if retry_map.is_empty() || retry >= retry_params.number_of_retries {
                    return Ok(pipeline_responses);
                }

                retry = retry.saturating_add(1);
                // TODO: consider moving this logic into sub-pipelines
                match handle_retry_map(
                    retry_map,
                    core.clone(),
                    pipeline,
                    retry,
                    &mut pipeline_responses,
                    response_policies,
                    pipeline_retry_strategy,
                )
                .await
                {
                    Ok((new_responses, new_addresses_and_indices)) => {
                        // Update responses for the retried commands
                        responses = new_responses;
                        addresses_and_indices = new_addresses_and_indices;
                    }
                    Err(e) => return Err(e), // If we get into here, it's because `add_pipeline_result` failed to find the matching index
                }
            }

            // If we get into here, it's because `add_pipeline_result` failed to find the matching index
            Err(e) => return Err(e),
        }
    }
}

/// Handles the retry logic for a given retry map.
///
/// This function processes the retry map, which contains commands that need to be retried based on their retry method.
/// It handles the different retry methods such as reconnecting, waiting and retrying, or redirecting commands to the appropriate nodes.
///
/// # Arguments
///
/// * `retry_map` - A map where the key is the `RetryMethod` and the value is a vector of tuples containing:
///   - The index and optional inner index of the command in the pipeline.
///   - The address of the node where the command was originally sent.
///   - The `ServerError` that occurred.
/// * `core` - The core object that provides access to connection locks and other resources.
/// * `pipeline` - A reference to the original pipeline containing the commands.
/// * `retry` - The retry counter.
/// * `pipeline_responses` - A mutable reference to the collection of pipeline responses.
/// * `response_policies` - A HashMap of routing info and response policies to the pipeline commands.
/// - `pipeline_retry_strategy`: Configures retry behavior for pipeline commands.
///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
///
/// # Returns
///
/// A `Result` containing a tuple:
/// - A vector of results for each sub-pipeline execution.
/// - A vector of (address, indices, bool) pairs indicating where each response should be placed, and if the response should be ignored.
async fn handle_retry_map<C>(
    retry_map: RetryMap,
    core: Core<C>,
    pipeline: &crate::Pipeline,
    retry: u32,
    pipeline_responses: &mut PipelineResponses,
    response_policies: &mut ResponsePoliciesMap,
    pipeline_retry_strategy: PipelineRetryStrategy,
) -> Result<
    (
        Vec<Result<RedisResult<Response>, RecvError>>,
        AddressAndIndices,
    ),
    (OperationTarget, RedisError),
>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // Create a new pipeline map to map the retried commands to their corresponding node.
    let mut pipeline_map = NodePipelineMap::new();
    for (retry_method, indices_addresses_and_error) in retry_map {
        match retry_method {
            RetryMethod::NoRetry => {
                // The server error was already added to the pipeline responses, so we can just continue.
            }
            RetryMethod::RefreshSlotsAndRetry => {
                // TODO: Add support for refreshing slots and retrying in pipelines
                // https://github.com/valkey-io/valkey-glide/issues/5226
            }
            RetryMethod::Reconnect | RetryMethod::ReconnectAndRetry => {
                handle_reconnect_logic(
                    indices_addresses_and_error,
                    core.clone(),
                    pipeline,
                    pipeline_responses,
                    matches!(retry_method, RetryMethod::ReconnectAndRetry),
                    ReconnectMode::CheckExisting,
                    &mut pipeline_map,
                    response_policies,
                )
                .await?;
            }
            RetryMethod::RetryImmediately
            | RetryMethod::WaitAndRetry
            | RetryMethod::WaitAndRetryOnPrimaryRedirectOnReplica => {
                handle_retry_logic(
                    retry_method,
                    retry,
                    core.clone(),
                    indices_addresses_and_error,
                    pipeline,
                    pipeline_responses,
                    &mut pipeline_map,
                    response_policies,
                )
                .await?;
            }
            RetryMethod::MovedRedirect | RetryMethod::AskRedirect => {
                handle_redirect_logic(
                    retry_method,
                    core.clone(),
                    pipeline,
                    indices_addresses_and_error,
                    pipeline_responses,
                    &mut pipeline_map,
                    response_policies,
                )
                .await?;
            }
        }
    }

    Ok(collect_and_send_pending_requests(pipeline_map, core, retry, pipeline_retry_strategy).await)
}

/// Handles the reconnection logic for pipeline commands that encountered errors requiring a reconnect.
///
/// This function refreshes the connections for the nodes corresponding to the failure errors,
/// and if configured to retry, it will invoke the retry mechanism for the affected commands.
/// If not retrying, it triggers an asynchronous refresh without waiting.
/// `mode` decides whether a healthy existing connection may be kept.
#[allow(clippy::too_many_arguments)]
async fn handle_reconnect_logic<C>(
    indices_addresses_and_error: Vec<((usize, Option<usize>), String, ServerError)>,
    core: Core<C>,
    pipeline: &Pipeline,
    pipeline_responses: &mut PipelineResponses,
    should_retry: bool,
    mode: ReconnectMode,
    pipeline_map: &mut NodePipelineMap<C>,
    response_policies: &mut ResponsePoliciesMap,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // Extract unique addresses from the provided error entries.
    let addresses: HashSet<crate::cluster::ClusterAddress> = indices_addresses_and_error
        .iter()
        .map(|(_, address, _)| crate::cluster::ClusterAddress::ReadyToDial(address.clone()))
        .collect();
    let (conn_type, existing_conn) = mode.refresh_args();

    // If we're supposed to retry, refresh connections and retry commands.
    // Since the commands are marked for retry, we will wait fot the refresh to complete, and then retry the commands.
    if should_retry {
        ClusterConnInner::refresh_and_update_connections(
            core.clone(),
            addresses,
            conn_type,
            existing_conn,
        )
        .await;

        append_commands_to_retry(
            pipeline_map,
            pipeline,
            core.clone(),
            indices_addresses_and_error,
            pipeline_responses,
            response_policies,
        )
        .await?;
    } else {
        // Since the commands are not marked for retry, we will just trigger the refresh connection tasks, but we wont wait for it to complete.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            addresses.clone(),
            conn_type,
            existing_conn,
        )
        .await;
    }

    Ok(())
}

/// Handles retry logic for commands within a pipeline that encountered errors requiring a retry.
///
/// This function applies a retry strategy to the failed commands in the pipeline.
/// Depending on the specified retry method, it may wait, process primary redirects, or perform no pre-retry work.
/// After handling these conditions, the function reassigns the failed commands to their appropriate node pipelines
/// using `retry_commands`, and schedules them for re-execution.
#[allow(clippy::too_many_arguments)]
async fn handle_retry_logic<C>(
    retry_method: RetryMethod,
    retry: u32,
    core: Core<C>,
    indices_addresses_and_error: Vec<((usize, Option<usize>), String, ServerError)>,
    pipeline: &Pipeline,
    pipeline_responses: &mut PipelineResponses,
    pipeline_map: &mut NodePipelineMap<C>,
    response_policies: &mut ResponsePoliciesMap,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + Sync + ConnectionLike + Send + Connect + 'static,
{
    let retry_params = core.get_cluster_param(|params| params.retry_params.clone());

    if matches!(retry_method, RetryMethod::WaitAndRetry) {
        let sleep_duration = retry_params.wait_time_for_retry(retry);
        boxed_sleep(sleep_duration).await;
    } else if matches!(
        retry_method,
        RetryMethod::WaitAndRetryOnPrimaryRedirectOnReplica
    ) {
        let futures = indices_addresses_and_error
            .iter()
            .fold(HashSet::new(), |mut set, (_, address, _)| {
                set.insert(address.clone());
                set
            })
            .into_iter()
            .map(|address| {
                ClusterConnInner::handle_loading_error(
                    core.clone(),
                    address,
                    retry,
                    retry_params.clone(),
                )
            });

        futures::future::join_all(futures).await;
    }

    // Retry commands after handling retry conditions
    append_commands_to_retry(
        pipeline_map,
        pipeline,
        core,
        indices_addresses_and_error,
        pipeline_responses,
        response_policies,
    )
    .await?;

    Ok(())
}

/// Handles the redirection logic for commands that need to be retried due to redirection errors.
///
/// This function processes the retry map entries that indicate a redirection error (e.g., MOVED or ASK).
/// It attempts to obtain a new connection based on the redirection information and reassigns the command
/// to the appropriate node pipeline for execution.
///
/// For circular MOVED redirects (where the redirect points to the same address), this function
/// triggers a reconnect to get a fresh connection before retrying.
async fn handle_redirect_logic<C>(
    retry_method: RetryMethod,
    core: Core<C>,
    pipeline: &Pipeline,
    indices_addresses_and_error: Vec<((usize, Option<usize>), String, ServerError)>,
    pipeline_responses: &mut PipelineResponses,
    pipeline_map: &mut NodePipelineMap<C>,
    response_policies: &mut ResponsePoliciesMap,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    // Separate circular MOVED redirects from normal redirects
    // Circular MOVED needs reconnect handling, not normal redirect handling
    let mut circular_moved_entries: Vec<((usize, Option<usize>), String, ServerError)> = Vec::new();
    let mut normal_redirect_entries: Vec<PipelineRedirectEntry> = Vec::new();

    for (indices, address, error) in indices_addresses_and_error {
        let redis_error: RedisError = error.clone().into();
        let resolved_moved_redirect = matches!(retry_method, RetryMethod::MovedRedirect)
            .then(|| {
                RedirectNode::from_option_tuple(redis_error.redirect_node()).map(|mut redirect| {
                    redirect.address = core.resolve_address(&redirect.address);
                    redirect
                })
            })
            .flatten();

        // Check for circular MOVED redirect
        if matches!(retry_method, RetryMethod::MovedRedirect)
            && is_pipeline_circular_moved_redirect(
                &core,
                resolved_moved_redirect
                    .as_ref()
                    .map(|redirect| (redirect.address.as_str(), redirect.slot)),
                ReadyToDialAddress::new(address.clone()),
            )
        {
            circular_moved_entries.push((indices, address, error));
        } else {
            normal_redirect_entries.push((indices, address, error, resolved_moved_redirect));
        }
    }

    // Handle circular MOVED redirects by triggering reconnect
    if !circular_moved_entries.is_empty() {
        handle_reconnect_logic(
            circular_moved_entries,
            core.clone(),
            pipeline,
            pipeline_responses,
            true, // should_retry = true, we want to retry after reconnect
            ReconnectMode::Replace,
            pipeline_map,
            response_policies,
        )
        .await?;
    }

    // Handle normal redirects
    for (indices, address, mut error, resolved_moved_redirect) in normal_redirect_entries {
        // Convert the ServerError to a RedisError and try to extract redirect info.
        let redis_error: RedisError = error.clone().into();
        let (index, inner_index) = indices;

        // Handle MOVED redirect by updating the topology
        if matches!(retry_method, RetryMethod::MovedRedirect) {
            let update_result = match resolved_moved_redirect.as_ref() {
                Some(redirect) => pipeline_handle_moved_redirect(core.clone(), redirect).await,
                None => Err(ServerError::ExtensionError {
                    code: "ParsingError".to_string(),
                    detail: Some("Failed to parse MOVED error".to_string()),
                }),
            };
            if let Err(server_error) = update_result {
                // A failure occurred, so we will append the error and continue to the next entry
                error.append_detail(&server_error);
                add_pipeline_result(
                    pipeline_responses,
                    index,
                    inner_index,
                    Value::ServerError(error),
                    address,
                )?;
                continue;
            }
        }

        let redirect_info = match retry_method {
            RetryMethod::MovedRedirect => {
                resolved_moved_redirect.map(|redirect| Redirect::Moved(redirect.address))
            }
            _ => redis_error.redirect(false).map(|redirect| match redirect {
                Redirect::Ask(address, should_exec_asking) => {
                    Redirect::Ask(core.resolve_address(&address), should_exec_asking)
                }
                redirect => redirect,
            }),
        };
        if let Some(redirect_info) = redirect_info {
            let routing = InternalSingleNodeRouting::Redirect {
                redirect: redirect_info,
                previous_routing: Box::new(InternalSingleNodeRouting::ByAddress(address.clone())),
            };

            // Retrieve the original command and attempt to get a new connection.
            match get_original_cmd(pipeline, index, inner_index, Some(response_policies)) {
                Ok(cmd) => {
                    match ClusterConnInner::get_connection(routing, core.clone(), Some(cmd.clone()))
                        .await
                    {
                        Ok((address, conn)) => {
                            // Add the command to the node pipeline map to retry.
                            add_command_to_node_pipeline_map(
                                pipeline_map,
                                address,
                                conn,
                                cmd,
                                index,
                                inner_index,
                                matches!(retry_method, RetryMethod::AskRedirect),
                                true,
                            );
                            continue;
                        }
                        // A MOVED to a node with no connection, as when the slot's owner is
                        // down: answer with the connection error, as a command sent on its own
                        // does.
                        Err(err) if matches!(retry_method, RetryMethod::MovedRedirect) => {
                            add_pipeline_result(
                                pipeline_responses,
                                index,
                                inner_index,
                                Value::ServerError(ServerError::from_error_keeping_kind(err)),
                                address,
                            )?;
                            continue;
                        }
                        Err(err) => error.append_detail(&err.into()), // Failed to get a connection.
                    }
                }
                Err(cmd_err) => error.append_detail(&cmd_err), // Failed to get the original command.
            }
        } else {
            let server_error = ServerError::ExtensionError {
                code: "RedirectError".to_string(),
                detail: Some("Failed to find redirect info".to_string()),
            };
            // Failed to find redirect info.
            error.append_detail(&server_error);
        }

        // Append the error if a failure occurred.
        add_pipeline_result(
            pipeline_responses,
            index,
            inner_index,
            Value::ServerError(error),
            address,
        )?;
    }
    Ok(())
}

/// Handles a MOVED redirection error by updating the cluster topology.
/// If updating the topology fails, the error is returned.
async fn pipeline_handle_moved_redirect<C>(
    core: Core<C>,
    redirect_node: &RedirectNode,
) -> Result<(), ServerError>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    ClusterConnInner::update_upon_moved_error(
        core.clone(),
        redirect_node.slot,
        redirect_node.address.clone().into(),
    )
    .await
    .map_err(Into::into)
}

/// Append the commands that encountered errors during pipeline execution for later retry.
///
/// This function processes the commands that need to be retried based on the provided indices,
/// addresses, and errors. It attempts to retrieve the original commands from the pipeline and
/// reassigns them to the appropriate node pipelines for execution.
///
/// # Arguments
///
/// * `pipeline_map` - A mutable reference to the map of node pipelines where the commands will be added.
/// * `pipeline` - A reference to the original pipeline containing the commands.
/// * `core` - The core object that provides access to connection locks and other resources.
/// * `indices_addresses_and_errors` - A vector of tuples containing:
///   - The index and optional inner index of the command in the pipeline.
///   - The address of the node where the command was originally sent.
///   - The `ServerError` that occurred.
/// * `pipeline_responses` - A mutable reference to the collection of pipeline responses.
/// * `response_policies` - A HashMap of routing info and response policies to the pipeline commands.
async fn append_commands_to_retry<C>(
    pipeline_map: &mut NodePipelineMap<C>,
    pipeline: &crate::Pipeline,
    core: Core<C>,
    indices_addresses_and_errors: Vec<((usize, Option<usize>), String, ServerError)>,
    pipeline_responses: &mut PipelineResponses,
    response_policies: &mut ResponsePoliciesMap,
) -> Result<(), (OperationTarget, RedisError)>
where
    C: Clone + ConnectionLike + Connect + Send + Sync + 'static,
{
    for ((index, inner_index), address, mut error) in indices_addresses_and_errors {
        // Retrieve the original command for retry.
        let cmd = match get_original_cmd(pipeline, index, inner_index, Some(response_policies)) {
            Ok(cmd) => cmd,
            Err(server_error) => {
                // Failed to retrieve the original command. Append this error and continue.
                error.append_detail(&server_error);
                add_pipeline_result(
                    pipeline_responses,
                    index,
                    inner_index,
                    Value::ServerError(error),
                    address.clone(),
                )?;
                continue;
            }
        };

        let routing = InternalSingleNodeRouting::ByAddress(address.clone());
        let connection = ClusterConnInner::get_connection(routing, core.clone(), None).await;

        // Add the command to the node pipeline map for retry. Otherwise, append the error.
        match connection {
            Ok((addr, conn)) => {
                add_command_to_node_pipeline_map(
                    pipeline_map,
                    addr,
                    conn,
                    cmd,
                    index,
                    inner_index,
                    false,
                    true,
                );
            }
            Err(redis_error) => {
                error.append_detail(&redis_error.into());
                add_pipeline_result(
                    pipeline_responses,
                    index,
                    inner_index,
                    Value::ServerError(error),
                    address,
                )?;
            }
        }
    }
    Ok(())
}

/// Retrieves the original command from the pipeline based on the provided index and inner index.
/// If the command requires multi-slot handling, the function extracts the indices for the sub-commands.
fn get_original_cmd(
    pipeline: &crate::Pipeline,
    index: usize,
    inner_index: Option<usize>,
    response_policies: Option<&ResponsePoliciesMap>,
) -> Result<Arc<Cmd>, ServerError> {
    // Retrieve the command from the pipeline by index.
    let cmd = pipeline
        .get_command(index)
        .ok_or_else(|| ServerError::ExtensionError {
            code: "IndexNotFoundInPipelineResponses".to_string(),
            detail: Some(format!("Index {index} was not found in pipeline")),
        })?;

    // If the command requires multi-slot handling, the `inner_index` helps identify the corresponding sub-command.
    // When the pipeline is splitted into sub-pipelines, routing information and response policies for multi-node commands are stored in a HashMap (response_policies)
    // to facilitate future aggregation of the sub-commands' results, each sub-commands has it own `inner_index`.
    // The `RoutingInfo` for multi-slot commands provides details on how the command is splitted into sub-commands, one for each unique slot.
    // The `inner_index` is used to extract the correct sub-command from the list of sub-commands based on the routing information.
    if inner_index.is_some() {
        // Search for the response policy based on the index.
        let routing_info =
            response_policies.and_then(|map| map.get(&index).map(|tuple| tuple.0.clone()));

        // Check if the response policy requires multi-slot handling
        if let Some(MultipleNodeRoutingInfo::MultiSlot((slots, _))) = routing_info {
            let inner_index = inner_index.ok_or_else(|| ServerError::ExtensionError {
                code: "IndexNotFoundInPipelineResponses".to_string(),
                detail: Some(format!(
                    "Inner index is required for a multi-slot command: {cmd:?}"
                )),
            })?;

            let indices = slots
                .get(inner_index)
                .ok_or_else(|| ServerError::ExtensionError {
                    code: "IndexNotFoundInPipelineResponses".to_string(),
                    detail: Some(format!(
                "Inner index {inner_index} for multi-slot command {cmd:?} was not found in command slots {slots:?}"
            )),
                })?;

            // Return the sub-command, using the indices for the sub-command.
            return Ok(command_for_multi_slot_indices(cmd.as_ref(), indices.1.iter()).into());
        }
    }
    // For non-multi-slot commands, simply return the original command.
    Ok(cmd)
}

/// This function returns the route for a given pipeline.
/// The function goes over the commands in the pipeline, checks that all key-based commands are routed to the same slot,
/// and returns the route for that specific node.
/// If the pipeline contains no key-based commands, the function returns None.
/// For non-atomic pipelines, the function will return None, regardless of the commands in it.
pub(crate) fn route_for_pipeline(pipeline: &crate::Pipeline) -> RedisResult<Option<Route>> {
    fn route_for_command(cmd: &Cmd) -> Option<Route> {
        match cluster_routing::RoutingInfo::for_routable(cmd) {
            Some(cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)) => None,
            Some(cluster_routing::RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(route),
            )) => Some(route),
            Some(cluster_routing::RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::RandomPrimary,
            )) => Some(Route::new_random_primary()),
            Some(cluster_routing::RoutingInfo::MultiNode(_)) => None,
            Some(cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                ..
            })) => None,
            None => None,
        }
    }

    if pipeline.is_atomic() {
        // Find first specific slot and send to it. There's no need to check If later commands
        // should be routed to a different slot, since the server will return an error indicating this.
        pipeline
            .cmd_iter()
            .map(|cmd| route_for_command(cmd.as_ref()))
            .try_fold(None, |chosen_route, next_cmd_route| {
                match (chosen_route, next_cmd_route) {
                    (None, _) => Ok(next_cmd_route),
                    (_, None) => Ok(chosen_route),
                    (Some(chosen_route), Some(next_cmd_route)) => {
                        if chosen_route.slot() != next_cmd_route.slot() {
                            Err((ErrorKind::CrossSlot, "Received crossed slots in pipeline").into())
                        } else if chosen_route.slot_addr() == SlotAddr::ReplicaOptional {
                            Ok(Some(next_cmd_route))
                        } else {
                            Ok(Some(chosen_route))
                        }
                    }
                }
            })
    } else {
        // Pipeline is not atomic, so we can have commands with different slots.
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::ReadyToDialAddress;
    use crate::cluster_async::refresh_task_resolution_tests::{
        complete_refresh, core_with_counting_non_idempotent_resolver, core_with_slots,
        insert_in_progress_refresh,
    };
    use crate::cluster_routing::Slot;
    use std::sync::atomic::Ordering;

    /// The nodes the batch's command at `command` was mapped to, sorted.
    fn nodes_of<C>(pipelines: &NodePipelineMap<C>, command: usize) -> Vec<&str> {
        let mut nodes: Vec<_> = pipelines
            .iter()
            .filter(|(_, node)| {
                node.command_indices
                    .iter()
                    .any(|(index, ..)| *index == command)
            })
            .map(|(address, _)| address.as_str())
            .collect();
        nodes.sort_unstable();
        nodes
    }

    #[test]
    fn circular_moved_redirect_uses_prepared_address_without_resolving() {
        // The shared test core has empty slot and connection maps and a counting resolver.
        let (core, calls) = core_with_counting_non_idempotent_resolver();
        assert!(is_pipeline_circular_moved_redirect(
            &core,
            Some(("resolved-node:6381", 5000)),
            ReadyToDialAddress::new("resolved-node:6381".to_owned()),
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn batch_commands_for_a_slot_stay_on_one_node_while_the_batch_waits() {
        // The batch waits for slot B's owner to reconnect. Meanwhile slot A, whose write or read
        // the batch already mapped, changes node: its owner reconnects after the command went to
        // the only connected node, or a MOVED for other traffic moves it off its connected owner.
        // The batch's later command for "bar" must still follow the earlier one, or a read would
        // run on the new node before the write bounces there (#7950). A read reaches the primary
        // under `AlwaysFromPrimary`, where slot A has a replica, and under round-robin reads,
        // where slot A has none. A key scan reaches the primary too, and the node it follows is a
        // primary or, under `AlwaysFromPrimary`, not sent READONLY, so it follows as well.
        let (owner_a, replica_a, owner_b, other) = (
            "resolved-node:6380",
            "resolved-node:6383",
            "resolved-node:6381",
            "resolved-node:6382",
        );
        for (strategy, owner_a_connected) in [
            (ReadFromReplicaStrategy::AlwaysFromPrimary, false),
            (ReadFromReplicaStrategy::AlwaysFromPrimary, true),
            (ReadFromReplicaStrategy::RoundRobin, false),
            (ReadFromReplicaStrategy::RoundRobin, true),
        ] {
            for (kind, read_first) in [
                ("single-key", false),
                ("single-key", true),
                ("multi-key", false),
                ("multi-key", true),
                ("scan", false),
            ] {
                let case = format!(
                    "{strategy:?}, owner_a_connected: {owner_a_connected}, {kind}, \
                     read_first: {read_first}"
                );
                let replicas_a = match strategy {
                    ReadFromReplicaStrategy::AlwaysFromPrimary => vec![replica_a.to_owned()],
                    _ => vec![],
                };
                let core = core_with_slots(
                    vec![
                        Slot::new(0, 8191, owner_a.to_owned(), replicas_a),
                        Slot::new(8192, 12999, owner_b.to_owned(), vec![]),
                        Slot::new(13000, 16383, other.to_owned(), vec![]),
                    ],
                    strategy.clone(),
                );
                complete_refresh(&core, other, 6382);
                if owner_a_connected {
                    complete_refresh(&core, owner_a, 6380);
                }
                insert_in_progress_refresh(&core, owner_b, false);

                // Slots: "bar" 5061, "foo" 12182, "x" 16287.
                let (write, read) = match kind {
                    "multi-key" => (
                        crate::cmd("MSET").arg(&["bar", "1", "x", "1"]).clone(),
                        crate::cmd("MGET").arg(&["bar", "x"]).clone(),
                    ),
                    "scan" => (
                        crate::cmd("HSET").arg(&["bar", "f", "1"]).clone(),
                        crate::cmd("HSCAN").arg("bar").arg(0).clone(),
                    ),
                    _ => (
                        crate::cmd("SET").arg("bar").arg("1").clone(),
                        crate::cmd("GET").arg("bar").clone(),
                    ),
                };
                let (first, last) = if read_first {
                    (read, write)
                } else {
                    (write, read)
                };
                let mut pipeline = crate::pipe();
                pipeline.add_command(first);
                pipeline.cmd("SET").arg("foo").arg("1");
                pipeline.add_command(last);
                let mut mapping = Box::pin(map_pipeline_to_nodes(&pipeline, core.clone(), None));
                assert!(
                    (&mut mapping).now_or_never().is_none(),
                    "{case}: the batch waits for slot B's owner"
                );
                if owner_a_connected {
                    ClusterConnInner::update_upon_moved_error(
                        core.clone(),
                        5061,
                        Arc::new(other.to_owned()),
                    )
                    .await
                    .unwrap();
                } else {
                    complete_refresh(&core, owner_a, 6380);
                }
                complete_refresh(&core, owner_b, 6381);
                let (pipelines, _) = mapping
                    .await
                    .unwrap_or_else(|(_, err)| panic!("{case}: {err:?}"));

                assert_eq!(
                    nodes_of(&pipelines, 2),
                    nodes_of(&pipelines, 0),
                    "{case}: the later command left the earlier one's nodes"
                );
            }
        }
    }

    #[tokio::test]
    async fn batch_write_goes_to_its_primary_after_a_read_of_its_slot_went_elsewhere() {
        // A batch reads "bar" from a node other than its slot's primary: a replica, under a
        // read-from-replica strategy, or the node the read was routed to by address. Slot B has
        // no connected owner, so from the batch's first command for slot B on, which comes before
        // or after the read, the batch keeps each slot's later commands on one node. The batch's
        // later write of "bar" must still go to its slot's primary; the read's node would answer
        // it with MOVED. Under a read-from-replica strategy the batch swaps a fallback node that is
        // not a primary for a random connected primary; the batch is mapped many times so that a
        // swap of the write's own primary is caught.
        let (primary_a, replica_a, owner_b, other) = (
            "resolved-node:6380",
            "resolved-node:6383",
            "resolved-node:6381",
            "resolved-node:6382",
        );
        for (strategy, read_route, read_after_fallback) in [
            (ReadFromReplicaStrategy::RoundRobin, None, false),
            (ReadFromReplicaStrategy::RoundRobin, None, true),
            (
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                Some(SingleNodeRoutingInfo::ByAddress {
                    host: "resolved-node".to_owned(),
                    port: 6382,
                }),
                false,
            ),
        ] {
            let case = format!(
                "{strategy:?}, read route: {read_route:?}, after fallback: {read_after_fallback}"
            );
            let core = core_with_slots(
                vec![
                    Slot::new(0, 8191, primary_a.to_owned(), vec![replica_a.to_owned()]),
                    Slot::new(8192, 12999, owner_b.to_owned(), vec![]),
                    Slot::new(13000, 16383, other.to_owned(), vec![]),
                ],
                strategy,
            );
            for (address, port) in [(primary_a, 6380), (replica_a, 6383), (other, 6382)] {
                complete_refresh(&core, address, port);
            }

            // Slots: "bar" 5061, "foo" 12182.
            let mut pipeline = crate::pipe();
            if read_after_fallback {
                pipeline.cmd("SET").arg("foo").arg("1");
            }
            let read = crate::cmd("GET").arg("bar").clone();
            match read_route {
                Some(route) => pipeline.add_command_with_route(read, route),
                None => pipeline.add_command(read),
            };
            if !read_after_fallback {
                pipeline.cmd("SET").arg("foo").arg("1");
            }
            pipeline.cmd("SET").arg("bar").arg("1");
            let read_index = usize::from(read_after_fallback);
            for _ in 0..32 {
                let (pipelines, _) = map_pipeline_to_nodes(&pipeline, core.clone(), None)
                    .await
                    .unwrap_or_else(|(_, err)| panic!("{case}: {err:?}"));
                assert_ne!(
                    nodes_of(&pipelines, read_index),
                    [primary_a],
                    "{case}: the read's node"
                );
                assert_eq!(
                    nodes_of(&pipelines, 2),
                    [primary_a],
                    "{case}: the write's node"
                );
            }
        }
    }

    #[tokio::test]
    async fn batch_falls_back_to_a_connected_primary_under_replica_reads() {
        // Slot A's primary has no connection, and its replica does. The batch's write of "bar"
        // goes to a random node, and its later read of "bar", routed to the primary, follows the
        // write. Under a read-from-replica strategy the replica was sent READONLY, so it would
        // answer the read itself while it redirects the write, and the read would miss the
        // write. Both go to another primary, which redirects them in order, or stay on the
        // replica when no primary is connected, rather than fail the batch. Without READONLY the
        // replica redirects both, so they go to whichever node the batch fell back to. A later key
        // scan of "bar" follows the write the same way, except to the READONLY replica, which
        // would answer it with a cursor it did not issue: with no primary connected, the scan
        // fails. The random node is drawn anew for each mapping, so the batch is mapped many
        // times.
        let (primary_a, replica_a, other) = (
            "resolved-node:6380",
            "resolved-node:6383",
            "resolved-node:6382",
        );
        for (strategy, other_connected, scan, expected) in [
            (
                ReadFromReplicaStrategy::RoundRobin,
                true,
                false,
                vec![other],
            ),
            (
                ReadFromReplicaStrategy::RoundRobin,
                false,
                false,
                vec![replica_a],
            ),
            (
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                true,
                false,
                vec![other, replica_a],
            ),
            (ReadFromReplicaStrategy::RoundRobin, true, true, vec![other]),
            (ReadFromReplicaStrategy::RoundRobin, false, true, vec![]),
            (
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                true,
                true,
                vec![other, replica_a],
            ),
        ] {
            let case = format!("{strategy:?}, other connected: {other_connected}, scan: {scan}");
            let core = core_with_slots(
                vec![
                    Slot::new(0, 8191, primary_a.to_owned(), vec![replica_a.to_owned()]),
                    Slot::new(8192, 16383, other.to_owned(), vec![]),
                ],
                strategy,
            );
            complete_refresh(&core, replica_a, 6383);
            if other_connected {
                complete_refresh(&core, other, 6382);
            }

            // Slot: "bar" 5061.
            let mut pipeline = crate::pipe();
            pipeline.cmd("SET").arg("bar").arg("1");
            if scan {
                pipeline.cmd("HSCAN").arg("bar").arg(0);
            } else {
                pipeline.add_command_with_route(
                    crate::cmd("GET").arg("bar").clone(),
                    SingleNodeRoutingInfo::SpecificNode(Route::new(5061, SlotAddr::Master)),
                );
            }
            let mut nodes = HashSet::new();
            for _ in 0..32 {
                let mapping = map_pipeline_to_nodes(&pipeline, core.clone(), None).await;
                if expected.is_empty() {
                    let err = mapping.err().unwrap_or_else(|| panic!("{case}: mapped")).1;
                    assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute, "{case}");
                    continue;
                }
                let (pipelines, _) = mapping.unwrap_or_else(|(_, err)| panic!("{case}: {err:?}"));
                let mapped: Vec<_> = pipelines.into_keys().collect();
                assert_eq!(mapped.len(), 1, "{case}: the write and the read split");
                nodes.extend(mapped);
            }
            assert_eq!(
                nodes,
                expected.into_iter().map(str::to_owned).collect(),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn batch_key_scan_keeps_the_writes_of_its_slot_on_one_node() {
        // Slot A's primary has no connection while the batch maps its first write of "bar", so the
        // write stays on the READONLY replica. The primary reconnects while the batch waits for
        // slot B's owner. A key scan of "bar" may not follow the replica and goes to the primary,
        // but the batch's later write of "bar" must still follow the first one (#8440).
        let (primary_a, replica_a, owner_b) = (
            "resolved-node:6380",
            "resolved-node:6383",
            "resolved-node:6381",
        );
        let core = core_with_slots(
            vec![
                Slot::new(0, 8191, primary_a.to_owned(), vec![replica_a.to_owned()]),
                Slot::new(8192, 16383, owner_b.to_owned(), vec![]),
            ],
            ReadFromReplicaStrategy::RoundRobin,
        );
        complete_refresh(&core, replica_a, 6383);
        insert_in_progress_refresh(&core, owner_b, false);

        // Slots: "bar" 5061, "foo" 12182.
        let mut pipeline = crate::pipe();
        pipeline.cmd("HSET").arg(&["bar", "f", "1"]);
        pipeline.cmd("SET").arg("foo").arg("1");
        pipeline.cmd("HSCAN").arg("bar").arg(0);
        pipeline.cmd("HSET").arg(&["bar", "f", "2"]);
        let mut mapping = Box::pin(map_pipeline_to_nodes(&pipeline, core.clone(), None));
        assert!((&mut mapping).now_or_never().is_none());
        complete_refresh(&core, primary_a, 6380);
        complete_refresh(&core, owner_b, 6381);
        let (pipelines, _) = mapping.await.map_err(|(_, err)| err).unwrap();

        assert_eq!(nodes_of(&pipelines, 3), nodes_of(&pipelines, 0));
    }

    #[tokio::test]
    async fn mapped_slot_nodes_judges_the_node_each_command_reached() {
        // A batch command for slot A ("bar", 5061) was mapped to a node that is no longer a
        // primary in the slot map, as when the slot map drops the replica a read went to. When
        // the batch first falls back, it records the node of an earlier write but not of an
        // earlier read, which a later write would otherwise follow.
        let (primary_a, old_node, other) = (
            "resolved-node:6380",
            "resolved-node:6383",
            "resolved-node:6382",
        );
        for (cmd, recorded) in [
            (crate::cmd("GET").arg("bar").clone(), false),
            (crate::cmd("SET").arg("bar").arg("1").clone(), true),
        ] {
            let core = core_with_slots(
                vec![
                    Slot::new(0, 8191, primary_a.to_owned(), vec![]),
                    Slot::new(8192, 16383, other.to_owned(), vec![]),
                ],
                ReadFromReplicaStrategy::RoundRobin,
            );
            for (address, port) in [(primary_a, 6380), (old_node, 6383), (other, 6382)] {
                complete_refresh(&core, address, port);
            }
            let conn = core
                .conn_lock
                .read()
                .connection_for_address(old_node)
                .unwrap()
                .1;
            let mut pipeline_map = NodePipelineMap::new();
            add_command_to_node_pipeline_map(
                &mut pipeline_map,
                old_node.to_owned(),
                conn.await,
                Arc::new(cmd.clone()),
                0,
                None,
                false,
                false,
            );
            let mut pipeline = crate::pipe();
            pipeline.add_command(cmd);
            let routing = BatchRouting {
                batch: &pipeline,
                search_coordinator: false,
                node_by_slot: None,
            };
            let nodes = routing.mapped_slot_nodes(&pipeline_map, &core);
            assert_eq!(
                nodes.get(&5061).map(String::as_str),
                recorded.then_some(old_node),
                "recorded: {recorded}"
            );
        }
    }

    #[tokio::test]
    async fn mapped_slot_nodes_keeps_the_node_of_a_slots_latest_command() {
        // Two writes of "bar" (slot 5061) reached two nodes, as when the slot moves from 6380 to
        // 6382 between their lookups. When the batch first falls back, it must record the later
        // write's node, so a later read runs behind that write. Each pipeline map iterates its
        // nodes in its own order, so the case is built many times.
        let (old_a, new_a, other) = (
            "resolved-node:6380",
            "resolved-node:6382",
            "resolved-node:6381",
        );
        for _ in 0..64 {
            let core = core_with_slots(
                vec![
                    Slot::new(0, 8191, new_a.to_owned(), vec![]),
                    Slot::new(8192, 16383, other.to_owned(), vec![]),
                ],
                ReadFromReplicaStrategy::AlwaysFromPrimary,
            );
            for (address, port) in [(old_a, 6380), (new_a, 6382)] {
                complete_refresh(&core, address, port);
            }
            let mut pipeline = crate::pipe();
            pipeline.cmd("SET").arg("bar").arg("1");
            pipeline.cmd("SET").arg("bar").arg("2");
            let mut pipeline_map = NodePipelineMap::new();
            for (index, (address, cmd)) in [old_a, new_a]
                .into_iter()
                .zip(pipeline.cmd_iter())
                .enumerate()
            {
                let conn = core
                    .conn_lock
                    .read()
                    .connection_for_address(address)
                    .unwrap()
                    .1;
                add_command_to_node_pipeline_map(
                    &mut pipeline_map,
                    address.to_owned(),
                    conn.await,
                    cmd.clone(),
                    index,
                    None,
                    false,
                    false,
                );
            }
            let routing = BatchRouting {
                batch: &pipeline,
                search_coordinator: false,
                node_by_slot: None,
            };
            assert_eq!(
                routing.mapped_slot_nodes(&pipeline_map, &core)[&5061],
                new_a
            );
        }
    }

    #[tokio::test]
    async fn batch_entry_whose_reply_is_lost_fails_with_connection_error() {
        // The node's task drops the reply sender without answering.
        let (sender, receiver) = oneshot::channel::<RedisResult<Response>>();
        drop(sender);
        let mut responses: PipelineResponses = vec![Vec::new()];
        process_pipeline_responses(
            &mut responses,
            vec![receiver.await],
            vec![("node:6379".to_string(), vec![(0, None, false)])],
            PipelineRetryStrategy::default(),
        )
        .unwrap();
        let Value::ServerError(err) = &responses[0][0].1 else {
            panic!("expected an error, got {responses:?}");
        };
        let err = RedisError::from(err.clone());
        assert!(err.is_unrecoverable_error(), "{err:?}");
    }

    #[test]
    fn only_commands_another_node_may_get_follow_the_slot_node() {
        // A script called with a key reaches its primary by key, and every other node redirects
        // it with MOVED. Any node answers a script called with no keys from its own data, and a
        // keyless search query under `search_coordinator` goes to a random slot, so the batch must
        // not send those to the node it recorded for the slot. Every node not sent READONLY
        // redirects a key scan, so it follows too, to a node `may_send_to` allows.
        for (name, cmd, search_coordinator, follows) in [
            (
                "FT.SEARCH",
                crate::cmd("FT.SEARCH").arg("idx").arg("*").clone(),
                true,
                false,
            ),
            (
                "EVALSHA with a key",
                crate::cmd("EVALSHA").arg("sha").arg(1).arg("bar").clone(),
                false,
                true,
            ),
            (
                "EVALSHA with no keys",
                crate::cmd("EVALSHA").arg("sha").arg(0).clone(),
                false,
                false,
            ),
            (
                "HSCAN",
                crate::cmd("HSCAN").arg("bar").arg(0).clone(),
                false,
                true,
            ),
        ] {
            assert_eq!(
                follows_slot_node(&cmd, RoutingInfo::other_nodes(&cmd), search_coordinator),
                follows,
                "{name}"
            );
        }
    }
}
