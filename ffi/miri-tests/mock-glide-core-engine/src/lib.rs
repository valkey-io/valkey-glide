// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use glide_telemetry::GlideSpan;
pub use redis::AddressResolver;
pub use redis::{ErrorKind, ObjectType, PushKind, RedisError, RedisFuture, RedisResult, Value};
use std::sync::Arc;

#[derive(Clone, Default, PartialEq)]
pub enum ProtocolVersion {
    RESP2,
    #[default]
    RESP3,
}

pub struct RedisConnectionInfo {
    pub db: i64,
    pub username: Option<String>,
    pub password: Option<String>,
    pub protocol: ProtocolVersion,
    pub client_name: Option<String>,
    pub lib_name: Option<String>,
    pub lib_ver: Option<String>,
    pub server_assisted_cache: bool,
    pub cache: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

pub mod cluster_routing;
pub mod cluster_topology;

pub use cluster_routing::*;
pub use cluster_topology::*;

pub use redis::SHARED_ARG_INLINE_MAX;
pub use redis::ToRedisArgs;
pub use redis::{ServerError, TIMEOUT_ERROR_CODE, parse_redis_value};

pub struct Cmd {
    command_bytes: Vec<u8>,
    args: Vec<Vec<u8>>,
}

impl Default for Cmd {
    fn default() -> Self {
        Self {
            command_bytes: b"GET".to_vec(),
            args: Vec::new(),
        }
    }
}

impl Routable for Cmd {}

impl Cmd {
    pub fn arg<T: ToRedisArgs>(&mut self, arg: T) -> &mut Cmd {
        self.args.extend(arg.to_redis_args());
        self
    }

    pub fn arg_shared(&mut self, arg: bytes::Bytes) -> &mut Cmd {
        self.args.push(arg.to_vec());
        self
    }

    /// The arguments appended so far, which the mock client echoes back.
    pub fn args(&self) -> &[Vec<u8>] {
        &self.args
    }

    pub fn set_span(&mut self, _span: Option<GlideSpan>) -> &mut Cmd {
        self
    }

    pub fn span(&self) -> Option<GlideSpan> {
        None
    }

    pub fn set_allow_partial_results(&mut self, _allow: bool) -> &mut Cmd {
        self
    }

    pub fn command(&self) -> Option<Vec<u8>> {
        Some(self.command_bytes.clone())
    }
}

pub struct Pipeline;

impl Pipeline {
    pub fn with_capacity(_capacity: usize) -> Self {
        Pipeline
    }

    pub fn atomic(&mut self) -> &mut Self {
        self
    }

    pub fn is_atomic(&self) -> bool {
        true
    }

    pub fn add_command(&mut self, _cmd: Cmd) -> &mut Self {
        self
    }

    pub fn add_command_with_route(
        &mut self,
        _cmd: Cmd,
        _route: cluster_routing::SingleNodeRoutingInfo,
    ) -> &mut Self {
        self
    }

    pub fn set_pipeline_span(&mut self, _span: Option<GlideSpan>) {}

    pub fn span(&self) -> Option<GlideSpan> {
        Some(GlideSpan)
    }

    pub fn commands(&self) -> &[Arc<Cmd>] {
        &[]
    }
}

pub struct ScanStateRC;

impl ScanStateRC {
    pub fn new() -> Self {
        ScanStateRC
    }
}

pub struct ClusterScanArgs;

impl ClusterScanArgs {
    pub fn builder() -> ClusterScanArgsBuilder {
        ClusterScanArgsBuilder::default()
    }
}

pub struct ClusterScanArgsBuilder;

impl Default for ClusterScanArgsBuilder {
    fn default() -> Self {
        ClusterScanArgsBuilder
    }
}

impl ClusterScanArgsBuilder {
    pub fn build(self) -> ClusterScanArgs {
        ClusterScanArgs
    }

    pub fn with_count(self, _count: u32) -> Self {
        self
    }

    pub fn with_object_type(self, _object_type: ObjectType) -> Self {
        self
    }

    pub fn with_match_pattern<T: Into<Vec<u8>>>(self, _pattern: T) -> Self {
        self
    }

    pub fn allow_non_covered_slots(self, _allow: bool) -> Self {
        self
    }
}

pub struct PushInfo {
    pub kind: redis::PushKind,
    pub data: Vec<redis::Value>,
}

pub struct PipelineRetryStrategy;

impl PipelineRetryStrategy {
    pub fn new(_retry_server_error: bool, _retry_connection_error: bool) -> Self {
        PipelineRetryStrategy
    }
}

pub fn parse_redis_url(input: &str) -> Option<url::Url> {
    match url::Url::parse(input) {
        Ok(result) => match result.scheme() {
            "redis" | "rediss" | "redis+unix" | "unix" => Some(result),
            _ => None,
        },
        Err(_) => None,
    }
}
