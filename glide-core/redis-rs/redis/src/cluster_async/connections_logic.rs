use super::{
    connections_container::{ClusterNode, ConnectionDetails},
    Connect,
};
use crate::cluster_slotmap::ReadFromReplicaStrategy;
use crate::{
    aio::{ConnectionLike, DisconnectNotifier},
    client::GlideConnectionOptions,
    cluster::{get_connection_info_for_resolved_address, parse_cluster_address},
    cluster_client::ClusterParams,
    ErrorKind, RedisError, RedisResult,
};
use std::net::SocketAddr;

use futures::prelude::*;
use futures_util::{future::BoxFuture, join};
use tracing::{debug, warn};

pub(crate) type ConnectionFuture<C> = futures::future::Shared<BoxFuture<'static, C>>;
/// Cluster node for async connections
#[doc(hidden)]
pub type AsyncClusterNode<C> = ClusterNode<ConnectionFuture<C>>;

use crate::cluster::ReadyToDialAddress;

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RefreshConnectionType {
    // Refresh only user connections
    OnlyUserConnection,
    // Refresh only management connections
    OnlyManagementConnection,
    // Refresh all connections: both management and user connections.
    AllConnections,
}

fn failed_management_connection<C>(
    addr: &str,
    user_conn: ConnectionDetails<ConnectionFuture<C>>,
    err: RedisError,
) -> ConnectAndCheckResult<C>
where
    C: ConnectionLike + Send + Clone + Sync + Connect + 'static,
{
    warn!(
        "Failed to create management connection for node `{:?}`. Error: `{:?}`",
        addr, err
    );
    ConnectAndCheckResult::ManagementConnectionFailed {
        node: AsyncClusterNode::new(user_conn, None),
        err,
    }
}

pub(crate) async fn get_or_create_conn<C>(
    addr: &ReadyToDialAddress,
    node: Option<AsyncClusterNode<C>>,
    params: &ClusterParams,
    conn_type: RefreshConnectionType,
    glide_connection_options: GlideConnectionOptions,
) -> RedisResult<AsyncClusterNode<C>>
where
    C: ConnectionLike + Send + Clone + Sync + Connect + 'static,
{
    get_or_create_conn_deferring_management(
        addr,
        node,
        params,
        conn_type,
        glide_connection_options,
        false,
    )
    .await
    .map(|(node, _)| node)
}

/// Like [`get_or_create_conn`], but with `defer_management`, an existing node gets only its user
/// connection checked. If that is healthy, the node is returned as is, with `true`, and the caller
/// checks or adds its management connection with [`refresh_management_connection_until`], so that a
/// slow or hanging management connection can't cost the node its user connection. Without
/// management connections there is nothing to defer: the user connection is checked once, and the
/// node is returned with `false`.
pub(crate) async fn get_or_create_conn_deferring_management<C>(
    addr: &ReadyToDialAddress,
    node: Option<AsyncClusterNode<C>>,
    params: &ClusterParams,
    conn_type: RefreshConnectionType,
    glide_connection_options: GlideConnectionOptions,
    defer_management: bool,
) -> RedisResult<(AsyncClusterNode<C>, bool)>
where
    C: ConnectionLike + Send + Clone + Sync + Connect + 'static,
{
    if let Some(node) = node {
        // We won't check whether the DNS address of this node has changed and now points to a new IP.
        // Instead, we depend on managed Redis services to close the connection for refresh if the node has changed.
        let unhealthy = if defer_management
            && conn_type == RefreshConnectionType::AllConnections
            && !params.disable_management_connections
        {
            // Both checks start at once, as in `check_node_connections`, but only the user check
            // is waited for unless it fails.
            let (user_failed, management_failed) = {
                let user_check = check_node_connections(
                    &node,
                    params,
                    RefreshConnectionType::OnlyUserConnection,
                    addr.as_str(),
                );
                let management_check = check_node_connections(
                    &node,
                    params,
                    RefreshConnectionType::OnlyManagementConnection,
                    addr.as_str(),
                );
                futures::pin_mut!(user_check, management_check);
                match future::select(user_check, management_check).await {
                    future::Either::Left((user, management_check)) => match user {
                        None => (false, false),
                        Some(_) => (true, management_check.await.is_some()),
                    },
                    future::Either::Right((management, user_check)) => {
                        (user_check.await.is_some(), management.is_some())
                    }
                }
            };
            if !user_failed {
                return Ok((node, true));
            }
            // The user connection is reconnected here, with the management connection too if it
            // is also unhealthy.
            Some(if management_failed {
                RefreshConnectionType::AllConnections
            } else {
                RefreshConnectionType::OnlyUserConnection
            })
        } else {
            check_node_connections(&node, params, conn_type, addr.as_str()).await
        };
        match unhealthy {
            None => Ok((node, false)),
            Some(conn_type) => connect_and_check_prepared(
                addr,
                params.clone(),
                None,
                conn_type,
                Some(node),
                glide_connection_options,
            )
            .await
            .get_node()
            .map(|node| (node, false)),
        }
    } else {
        connect_and_check_prepared(
            addr,
            params.clone(),
            None,
            conn_type,
            None,
            glide_connection_options,
        )
        .await
        .get_node()
        .map(|node| (node, false))
    }
}

/// Checks the management connection of `node`, whose user connection is healthy, and replaces it
/// if it is missing or unhealthy, by `deadline`. If that doesn't finish in time, or the new
/// connection fails, returns `node` with its user connection only; the next refresh or connection
/// check tries again.
///
/// On a timeout, an existing management connection is dropped too, even though it may only have
/// been slow: it wasn't verified, and a connection that hangs without closing isn't replaced by
/// anything else, since the topology check doesn't count a timeout as a broken connection. A
/// missing one is re-added by a later connection check, once any backoff after earlier failed
/// dials to the node ends.
pub(crate) async fn refresh_management_connection_until<C>(
    addr: &ReadyToDialAddress,
    node: AsyncClusterNode<C>,
    params: &ClusterParams,
    glide_connection_options: GlideConnectionOptions,
    deadline: tokio::time::Instant,
) -> AsyncClusterNode<C>
where
    C: ConnectionLike + Send + Clone + Sync + Connect + 'static,
{
    // The user connection was just checked, and is the only one.
    if params.disable_management_connections {
        return node;
    }
    let user_only = AsyncClusterNode::new(node.user_connection.clone(), None);
    let refresh = get_or_create_conn(
        addr,
        Some(node),
        params,
        RefreshConnectionType::OnlyManagementConnection,
        glide_connection_options,
    );
    match tokio::time::timeout_at(deadline, refresh).await {
        Ok(Ok(node)) => node,
        // Not expected: with an existing node, only the management connection can fail
        Ok(Err(_)) => user_only,
        Err(_) => {
            debug!(
                "The management connection for node {} wasn't ready in time; keeping its user connection",
                addr.as_str()
            );
            user_only
        }
    }
}

fn create_async_node<C>(
    user_conn: ConnectionDetails<C>,
    management_conn: Option<ConnectionDetails<C>>,
) -> AsyncClusterNode<C>
where
    C: ConnectionLike + Connect + Send + Sync + 'static + Clone,
{
    AsyncClusterNode::new(
        user_conn.into_future(),
        management_conn.map(|conn| conn.into_future()),
    )
}

pub(crate) async fn connect_and_check_all_connections<C>(
    addr: &ReadyToDialAddress,
    params: ClusterParams,
    socket_addr: Option<SocketAddr>,
    glide_connection_options: GlideConnectionOptions,
) -> ConnectAndCheckResult<C>
where
    C: ConnectionLike + Connect + Send + Sync + 'static + Clone,
{
    match future::join(
        // User connection
        create_connection(
            addr,
            params.clone(),
            socket_addr,
            false,
            glide_connection_options.clone(),
        ),
        // Management connection
        create_connection(
            addr,
            params.clone(),
            socket_addr,
            true,
            glide_connection_options,
        ),
    )
    .await
    {
        (Ok(conn_1), Ok(conn_2)) => {
            // Both connections were successfully established
            let mut user_conn: ConnectionDetails<C> = conn_1;
            let mut management_conn: ConnectionDetails<C> = conn_2;
            if let Err(err) = setup_user_connection(&mut user_conn, params).await {
                return err.into();
            }
            match setup_management_connection(&mut management_conn.conn).await {
                Ok(_) => ConnectAndCheckResult::Success(create_async_node(
                    user_conn,
                    Some(management_conn),
                )),
                Err(err) => {
                    failed_management_connection(addr.as_str(), user_conn.into_future(), err)
                }
            }
        }
        (Ok(mut connection), Err(err)) | (Err(err), Ok(mut connection)) => {
            // Only a single connection was successfully established. Use it for the user connection
            match setup_user_connection(&mut connection, params).await {
                Ok(_) => failed_management_connection(addr.as_str(), connection.into_future(), err),
                Err(err) => err.into(),
            }
        }
        (Err(err_1), Err(err_2)) => {
            // Neither of the connections succeeded.
            RedisError::from((
                ErrorKind::IoError,
                "Failed to refresh both connections",
                format!("Node: {addr:?} received errors: `{err_1:?}`, `{err_2:?}`"),
            ))
            .into()
        }
    }
}

async fn connect_and_check_only_management_conn<C>(
    addr: &ReadyToDialAddress,
    params: ClusterParams,
    socket_addr: Option<SocketAddr>,
    prev_node: AsyncClusterNode<C>,
    disconnect_notifier: Option<Box<dyn DisconnectNotifier>>,
) -> ConnectAndCheckResult<C>
where
    C: ConnectionLike + Connect + Send + Sync + 'static + Clone,
{
    let discover_az = matches!(
        params.read_from_replicas,
        crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinity(_)
            | crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(_)
            | crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(_)
    );

    match create_connection::<C>(
        addr,
        params.clone(),
        socket_addr,
        true,
        GlideConnectionOptions {
            #[cfg(feature = "rdma")]
            rdma_fabric: params.rdma_fabric.clone(),
            push_sender: None,
            disconnect_notifier,
            discover_az,
            connection_timeout: Some(params.connection_timeout),
            connection_retry_strategy: None,
            tcp_nodelay: params.tcp_nodelay,
            pubsub_synchronizer: None,
            iam_token_provider: None,
            cert_params_provider: None,
        },
    )
    .await
    {
        Err(conn_err) => {
            failed_management_connection(addr.as_str(), prev_node.user_connection, conn_err)
        }

        Ok(mut connection) => {
            if let Err(err) = setup_management_connection(&mut connection.conn).await {
                return failed_management_connection(addr.as_str(), prev_node.user_connection, err);
            }

            ConnectAndCheckResult::Success(ClusterNode {
                user_connection: prev_node.user_connection,
                management_connection: Some(connection.into_future()),
            })
        }
    }
}

#[doc(hidden)]
#[must_use]
pub enum ConnectAndCheckResult<C> {
    // Returns a node that was fully connected according to the request.
    Success(AsyncClusterNode<C>),
    // Returns a node that failed to create a management connection, but has a working user connection.
    ManagementConnectionFailed {
        node: AsyncClusterNode<C>,
        err: RedisError,
    },
    // Request failed completely, could not return a node with any working connection.
    Failed(RedisError),
}

impl<C> ConnectAndCheckResult<C> {
    pub fn get_node(self) -> RedisResult<AsyncClusterNode<C>> {
        match self {
            ConnectAndCheckResult::Success(node) => Ok(node),
            ConnectAndCheckResult::ManagementConnectionFailed { node, .. } => Ok(node),
            ConnectAndCheckResult::Failed(err) => Err(err),
        }
    }

    pub fn get_error(self) -> Option<RedisError> {
        match self {
            ConnectAndCheckResult::Success(_) => None,
            ConnectAndCheckResult::ManagementConnectionFailed { err, .. } => Some(err),
            ConnectAndCheckResult::Failed(err) => Some(err),
        }
    }
}

impl<C> From<RedisError> for ConnectAndCheckResult<C> {
    fn from(value: RedisError) -> Self {
        ConnectAndCheckResult::Failed(value)
    }
}

impl<C> From<AsyncClusterNode<C>> for ConnectAndCheckResult<C> {
    fn from(value: AsyncClusterNode<C>) -> Self {
        ConnectAndCheckResult::Success(value)
    }
}

impl<C> From<RedisResult<AsyncClusterNode<C>>> for ConnectAndCheckResult<C> {
    fn from(value: RedisResult<AsyncClusterNode<C>>) -> Self {
        match value {
            Ok(value) => value.into(),
            Err(err) => err.into(),
        }
    }
}

#[doc(hidden)]
pub async fn connect_and_check_prepared<C>(
    addr: &ReadyToDialAddress,
    params: ClusterParams,
    socket_addr: Option<SocketAddr>,
    conn_type: RefreshConnectionType,
    node: Option<AsyncClusterNode<C>>,
    glide_connection_options: GlideConnectionOptions,
) -> ConnectAndCheckResult<C>
where
    C: ConnectionLike + Connect + Send + Sync + 'static + Clone,
{
    // Without management connections, every connection refresh is a user-connection refresh.
    let conn_type = if params.disable_management_connections {
        RefreshConnectionType::OnlyUserConnection
    } else {
        conn_type
    };
    match conn_type {
        RefreshConnectionType::OnlyUserConnection => {
            let user_conn = match create_and_setup_user_connection(
                addr,
                params.clone(),
                socket_addr,
                glide_connection_options,
            )
            .await
            {
                Ok(tuple) => tuple,
                Err(err) => return err.into(),
            };
            let management_conn = node.and_then(|node| node.management_connection);
            AsyncClusterNode::new(user_conn.into_future(), management_conn).into()
        }
        RefreshConnectionType::OnlyManagementConnection => {
            // Refreshing only the management connection requires the node to exist alongside a user connection. Otherwise, refresh all connections.
            match node {
                Some(node) => {
                    connect_and_check_only_management_conn(
                        addr,
                        params,
                        socket_addr,
                        node,
                        glide_connection_options.disconnect_notifier,
                    )
                    .await
                }
                None => {
                    connect_and_check_all_connections(
                        addr,
                        params,
                        socket_addr,
                        glide_connection_options,
                    )
                    .await
                }
            }
        }
        RefreshConnectionType::AllConnections => {
            connect_and_check_all_connections(addr, params, socket_addr, glide_connection_options)
                .await
        }
    }
}

async fn create_and_setup_user_connection<C>(
    node: &ReadyToDialAddress,
    params: ClusterParams,
    socket_addr: Option<SocketAddr>,
    glide_connection_options: GlideConnectionOptions,
) -> RedisResult<ConnectionDetails<C>>
where
    C: ConnectionLike + Connect + Send + 'static,
{
    let mut connection: ConnectionDetails<C> = create_connection(
        node,
        params.clone(),
        socket_addr,
        false,
        glide_connection_options,
    )
    .await?;
    setup_user_connection(&mut connection, params).await?;
    Ok(connection)
}

async fn setup_user_connection<C>(
    conn_details: &mut ConnectionDetails<C>,
    params: ClusterParams,
) -> RedisResult<()>
where
    C: ConnectionLike + Connect + Send + 'static,
{
    let read_from_replicas =
        params.read_from_replicas != ReadFromReplicaStrategy::AlwaysFromPrimary;
    let connection_timeout = params.connection_timeout;
    check_connection(&mut conn_details.conn, connection_timeout).await?;
    if read_from_replicas {
        // If READONLY is sent to primary nodes, it will have no effect
        crate::cmd("READONLY")
            .query_async::<_, ()>(&mut conn_details.conn)
            .await?;
    }

    Ok(())
}

#[doc(hidden)]
pub const MANAGEMENT_CONN_NAME: &str = "glide_management_connection";

async fn setup_management_connection<C>(conn: &mut C) -> RedisResult<()>
where
    C: ConnectionLike + Connect + Send + 'static,
{
    crate::cmd("CLIENT")
        .arg(&["SETNAME", MANAGEMENT_CONN_NAME])
        .query_async::<_, ()>(conn)
        .await?;
    Ok(())
}

async fn create_connection<C>(
    node: &ReadyToDialAddress,
    params: ClusterParams,
    socket_addr: Option<SocketAddr>,
    is_management: bool,
    mut glide_connection_options: GlideConnectionOptions,
) -> RedisResult<ConnectionDetails<C>>
where
    C: ConnectionLike + Connect + Send + 'static,
{
    let connection_timeout = params.connection_timeout;
    let response_timeout = params.response_timeout;
    let info = get_connection_info_for_resolved_address(node.as_str(), params)?;
    // management connection does not require notifications or disconnect notifications
    // or pubsub synchronizer (subscriptions only exist on user connections)
    if is_management {
        glide_connection_options.disconnect_notifier = None;
        glide_connection_options.pubsub_synchronizer = None;
    }
    C::connect(
        info,
        response_timeout,
        connection_timeout,
        socket_addr,
        glide_connection_options,
    )
    .await
    .map(|conn| {
        let az = conn.0.get_az();
        (conn.0, conn.1, az).into()
    })
}

/// The function returns None if the checked connection/s are healthy. Otherwise, it returns the type of the unhealthy connection/s.
#[allow(dead_code)]
#[doc(hidden)]
pub async fn check_node_connections<C>(
    node: &AsyncClusterNode<C>,
    params: &ClusterParams,
    conn_type: RefreshConnectionType,
    address: &str,
) -> Option<RefreshConnectionType>
where
    C: ConnectionLike + Send + 'static + Clone,
{
    let timeout = params.connection_timeout;
    let (check_mgmt_connection, check_user_connection) = match conn_type {
        // The user connection is the only one, and carries the topology queries too.
        _ if params.disable_management_connections => (false, true),
        RefreshConnectionType::OnlyUserConnection => (false, true),
        RefreshConnectionType::OnlyManagementConnection => (true, false),
        RefreshConnectionType::AllConnections => (true, true),
    };
    let check = |conn, timeout, conn_type| async move {
        match check_connection(&mut conn.await, timeout).await {
            Ok(_) => false,
            Err(err) => {
                warn!(
                    "The {} connection for node {} is unhealthy. Error: {:?}",
                    conn_type, address, err
                );
                true
            }
        }
    };
    let (mgmt_failed, user_failed) = join!(
        async {
            if !check_mgmt_connection {
                return false;
            }
            match node.management_connection.clone() {
                Some(connection) => check(connection.conn, timeout, "management").await,
                None => {
                    // Expected for nodes created from a seed host name with several addresses, which
                    // only get a user connection, and for nodes whose management connection failed,
                    // which `failed_management_connection` has already warned about.
                    debug!("The management connection for node {} isn't set", address);
                    true
                }
            }
        },
        async {
            if !check_user_connection {
                return false;
            }
            let conn = node.user_connection.conn.clone();
            check(conn, timeout, "user").await
        },
    );

    match (mgmt_failed, user_failed) {
        (true, true) => Some(RefreshConnectionType::AllConnections),
        (true, false) => Some(RefreshConnectionType::OnlyManagementConnection),
        (false, true) => Some(RefreshConnectionType::OnlyUserConnection),
        (false, false) => None,
    }
}

async fn check_connection<C>(conn: &mut C, timeout: std::time::Duration) -> RedisResult<()>
where
    C: ConnectionLike + Send + 'static,
{
    tokio::time::timeout(timeout, crate::cmd("PING").query_async::<_, String>(conn)).await??;
    Ok(())
}

/// Splits a string address into host and port. If the passed address cannot be parsed, None is returned.
/// [addr] should be in one of the following formats:
/// - IPv4/hostname: "<host>:<port>" (e.g., "127.0.0.1:6379")
/// - IPv6 bracketed: "[<ipv6>]:<port>" (e.g., "[2001:db8::1]:6379")
pub fn get_host_and_port_from_addr(addr: &str) -> Option<(&str, u16)> {
    parse_cluster_address(addr)
}
