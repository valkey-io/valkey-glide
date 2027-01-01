use rand::Rng;
use strum_macros::Display;

use crate::cluster_topology::get_slot;
use crate::cmd::{Arg, Cmd};
use crate::types::Value;
use crate::{ErrorKind, RedisError, RedisResult};
use core::cmp::Ordering;
use std::borrow::Cow;
use std::cmp::min;
use std::collections::HashMap;
use std::iter::Once;
use std::sync::Arc;
use std::sync::{RwLock, RwLockWriteGuard};

#[derive(Clone)]
pub(crate) enum Redirect {
    Moved(String),
    /// (addr, should_exec_asking) - if `should_exec_asking` is true, the request is preceded by `ASKING`.
    /// The sync client sends it first. The async client writes it in the same write as the command,
    /// or as a request of its own (see `cluster_async::Connect::sends_asking_with_command`).
    Ask(String, bool),
}

/// Logical bitwise aggregating operators.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogicalAggregateOp {
    /// Aggregate by bitwise &&
    And,
    // Or, omitted due to dead code warnings. ATM this value isn't constructed anywhere
}

/// Numerical aggregating operators.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggregateOp {
    /// Choose minimal value
    Min,
    /// Sum all values
    Sum,
    // Max, omitted due to dead code warnings. ATM this value isn't constructed anywhere
}

/// Array aggregating operators for element-wise operations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArrayAggregateOp {
    /// Choose minimal value for each array element
    Min,
}

/// Policy defining how to combine multiple responses into one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResponsePolicy {
    /// Wait for one request to succeed and return its results. Return error if all requests fail.
    OneSucceeded,
    /// Returns the first succeeded non-empty result; if all results are empty, returns `Nil`; otherwise, returns the last received error.
    FirstSucceededNonEmptyOrAllEmpty,
    /// Waits for all requests to succeed, and the returns one of the successes. Returns the error on the first received error.
    AllSucceeded,
    /// Aggregate success results according to a logical bitwise operator. Return error on any failed request or on a response that doesn't conform to 0 or 1.
    AggregateLogical(LogicalAggregateOp),
    /// Aggregate success results according to a numeric operator. Return error on any failed request or on a response that isn't an integer.
    Aggregate(AggregateOp),
    /// Aggregate array responses element-wise according to a numeric operator. Return error on any failed request or on a response that isn't an array of integers.
    AggregateArray(ArrayAggregateOp),
    /// Aggregate array responses into a single array. Return error on any failed request or on a response that isn't an array.
    CombineArrays,
    /// Handling is not defined by the Redis standard. Will receive a special case
    Special,
    /// Combines multiple map responses into a single map.
    CombineMaps,
}

/// Defines whether a request should be routed to a single node, or multiple ones.
#[derive(Debug, Clone, PartialEq)]
pub enum RoutingInfo {
    /// Route to single node
    SingleNode(SingleNodeRoutingInfo),
    /// Route to multiple nodes
    MultiNode((MultipleNodeRoutingInfo, Option<ResponsePolicy>)),
}

/// Defines which single node should receive a request.
#[derive(Debug, Clone, PartialEq)]
pub enum SingleNodeRoutingInfo {
    /// Route to any node at random
    Random,
    /// Route to any *primary* node
    RandomPrimary,
    /// Route to the node that matches the [Route]
    SpecificNode(Route),
    /// Route to the node with the given address.
    ByAddress {
        /// DNS hostname of the node
        host: String,
        /// port of the node
        port: u16,
    },
}

impl From<Option<Route>> for SingleNodeRoutingInfo {
    fn from(value: Option<Route>) -> Self {
        value
            .map(SingleNodeRoutingInfo::SpecificNode)
            .unwrap_or(SingleNodeRoutingInfo::Random)
    }
}

/// Defines which collection of nodes should receive a request
#[derive(Debug, Clone, PartialEq)]
pub enum MultipleNodeRoutingInfo {
    /// Route to all nodes in the clusters
    AllNodes,
    /// Route to all primaries in the cluster
    AllMasters,
    /// Routes the request to multiple slots.
    /// This variant contains instructions for splitting a multi-slot command (e.g., MGET, MSET) into sub-commands.
    /// Each tuple consists of a `Route` representing the target node for the subcommand,
    /// and a vector of argument indices from the original command that should be copied to each subcommand.
    /// The `MultiSlotArgPattern` specifies the pattern of the command’s arguments, indicating how they are organized
    /// (e.g., only keys, key-value pairs, etc).
    MultiSlot((Vec<(Route, Vec<usize>)>, MultiSlotArgPattern)),
}

impl MultipleNodeRoutingInfo {
    /// Whether [`crate::Cmd::set_allow_partial_results`] applies to a command
    /// sent to these nodes with `response_policy`: all nodes or all primaries,
    /// with the `Special` response policy or none.
    pub fn allows_partial_results(&self, response_policy: Option<ResponsePolicy>) -> bool {
        matches!(self, Self::AllNodes | Self::AllMasters)
            && ResponsePolicy::keys_replies_by_node(response_policy)
    }
}

/// Takes a routable and an iterator of indices, which is assued to be created from`MultipleNodeRoutingInfo::MultiSlot`,
/// and returns a command with the arguments matching the indices.
pub fn command_for_multi_slot_indices<'a, 'b>(
    original_cmd: &'a impl Routable,
    indices: impl Iterator<Item = &'b usize> + 'a,
) -> Cmd
where
    'b: 'a,
{
    let mut new_cmd = Cmd::new();
    let command_length = 1; // TODO - the +1 should change if we have multi-slot commands with 2 command words.
    new_cmd.arg(original_cmd.arg_idx(0));
    for index in indices {
        new_cmd.arg(original_cmd.arg_idx(index + command_length));
    }
    new_cmd
}

/// Aggreagte numeric responses.
pub fn aggregate(values: Vec<Value>, op: AggregateOp) -> RedisResult<Value> {
    let initial_value = match op {
        AggregateOp::Min => i64::MAX,
        AggregateOp::Sum => 0,
    };
    let result = values.into_iter().try_fold(initial_value, |acc, curr| {
        let int = match curr {
            Value::Int(int) => int,
            _ => {
                return RedisResult::Err(
                    (
                        ErrorKind::ResponseError,
                        "expected array of integers as response",
                    )
                        .into(),
                );
            }
        };
        let acc = match op {
            AggregateOp::Min => min(acc, int),
            AggregateOp::Sum => acc + int,
        };
        Ok(acc)
    })?;
    Ok(Value::Int(result))
}

/// Aggreagte numeric responses by a boolean operator.
pub fn logical_aggregate(values: Vec<Value>, op: LogicalAggregateOp) -> RedisResult<Value> {
    let initial_value = match op {
        LogicalAggregateOp::And => true,
    };
    let no_results: Option<Vec<bool>> = None;
    let results = values.into_iter().try_fold(no_results, |acc, curr| {
        let shard_values = match curr {
            Value::Array(shard_values) => shard_values,
            _ => {
                return RedisResult::Err(
                    (
                        ErrorKind::ResponseError,
                        "expected array of integers as response",
                    )
                        .into(),
                );
            }
        };
        let mut acc = match acc {
            None => vec![initial_value; shard_values.len()],
            Some(acc) if acc.len() != shard_values.len() => {
                return Err((
                    ErrorKind::ResponseError,
                    "expected all shards to return the same number of results",
                )
                    .into());
            }
            Some(acc) => acc,
        };
        for (index, value) in shard_values.into_iter().enumerate() {
            let int = match value {
                Value::Int(int) => int,
                _ => {
                    return Err((
                        ErrorKind::ResponseError,
                        "expected array of integers as response",
                    )
                        .into());
                }
            };
            acc[index] = match op {
                LogicalAggregateOp::And => acc[index] && (int > 0),
            };
        }
        Ok(Some(acc))
    })?;
    Ok(Value::Array(
        results
            .unwrap_or_default()
            .into_iter()
            .map(|result| Value::Int(result as i64))
            .collect(),
    ))
}

/// Aggregate array responses element-wise according to a numeric operator.
pub fn aggregate_array(values: Vec<Value>, op: ArrayAggregateOp) -> RedisResult<Value> {
    let initial_value = match op {
        ArrayAggregateOp::Min => i64::MAX,
    };
    let no_results: Option<Vec<i64>> = None;
    let results = values.into_iter().try_fold(no_results, |acc, curr| {
        let shard_values = match curr {
            Value::Array(shard_values) => shard_values,
            _ => {
                return RedisResult::Err(
                    (
                        ErrorKind::ResponseError,
                        "expected array of integers as response",
                    )
                        .into(),
                );
            }
        };
        let mut acc = match acc {
            None => vec![initial_value; shard_values.len()],
            Some(acc) if acc.len() != shard_values.len() => {
                return Err((
                    ErrorKind::ResponseError,
                    "expected all shards to return the same number of results",
                )
                    .into());
            }
            Some(acc) => acc,
        };
        for (index, value) in shard_values.into_iter().enumerate() {
            let int = match value {
                Value::Int(int) => int,
                _ => {
                    return Err((
                        ErrorKind::ResponseError,
                        "expected array of integers as response",
                    )
                        .into());
                }
            };
            acc[index] = match op {
                ArrayAggregateOp::Min => min(acc[index], int),
            };
        }
        Ok(Some(acc))
    })?;
    Ok(Value::Array(
        results
            .unwrap_or_default()
            .into_iter()
            .map(Value::Int)
            .collect(),
    ))
}
/// Aggregate array responses into a single map.
// TODO #7689: Count each channel once per node reply before summing across nodes.
pub fn combine_map_results(values: Vec<Value>) -> RedisResult<Value> {
    let mut map: HashMap<bytes::Bytes, i64> = HashMap::new();

    for value in values {
        match value {
            Value::Array(elements) => {
                let mut iter = elements.into_iter();

                while let Some(key) = iter.next() {
                    if let Value::BulkString(key_bytes) = key {
                        if let Some(Value::Int(value)) = iter.next() {
                            *map.entry(key_bytes).or_insert(0) += value;
                        } else {
                            return Err((ErrorKind::ResponseError, "expected integer value").into());
                        }
                    } else {
                        return Err((ErrorKind::ResponseError, "expected string key").into());
                    }
                }
            }
            _ => {
                return Err((
                    ErrorKind::ResponseError,
                    "expected array of values as response",
                )
                    .into());
            }
        }
    }

    let result_vec: Vec<(Value, Value)> = map
        .into_iter()
        .map(|(k, v)| (Value::BulkString(k), Value::Int(v)))
        .collect();

    Ok(Value::Map(result_vec))
}

/// Aggregate array responses into a single array.
pub fn combine_array_results(values: Vec<Value>) -> RedisResult<Value> {
    let mut results = Vec::new();

    for value in values {
        match value {
            Value::Array(values) => results.extend(values),
            _ => {
                return Err((
                    ErrorKind::ResponseError,
                    "expected array of values as response",
                )
                    .into());
            }
        }
    }

    Ok(Value::Array(results))
}

// An iterator that yields `Cow<[usize]>` representing grouped result indices according to a specified argument pattern.
// This type is used to combine multi-slot array responses.
type MultiSlotResIdxIter<'a> = std::iter::Map<
    std::slice::Iter<'a, (Route, Vec<usize>)>,
    fn(&'a (Route, Vec<usize>)) -> Cow<'a, [usize]>,
>;

/// Generates an iterator that yields a vector of result indices for each slot within the final merged results array for a multi-slot command response.
/// The indices are calculated based on the `args_pattern` and the positions of the arguments for each slot-specific request in the original multi-slot request,
/// ensuring that the results are ordered according to the structure of the initial multi-slot command.
///
/// # Arguments
/// * `route_arg_indices` - A reference to a vector where each element is a tuple containing a route and
///   the corresponding argument indices for that route.
/// * `args_pattern` - Specifies the argument pattern (e.g., `KeysOnly`, `KeyValuePairs`, ..), which defines how the indices are grouped for each slot.
///
/// # Returns
/// An iterator yielding `Cow<[usize]>` with the grouped result indices based on the specified argument pattern.
///
/// /// For example, given the command `MSET foo bar foo2 bar2 {foo}foo3 bar3` with the `KeyValuePairs` pattern:
/// - `route_arg_indices` would include:
///   - Slot of "foo" with argument indices `[0, 1, 4, 5]` (where `{foo}foo3` hashes to the same slot as "foo" due to curly braces).
///   - Slot of "foo2" with argument indices `[2, 3]`.
/// - Using the `KeyValuePairs` pattern, each key-value pair contributes a single response, yielding three responses total.
/// - Therefore, the iterator generated by this function would yield grouped result indices as follows:
///   - Slot "foo" is mapped to `[0, 2]` in the final result order.
///   - Slot "foo2" is mapped to `[1]`.
fn calculate_multi_slot_result_indices<'a>(
    route_arg_indices: &'a [(Route, Vec<usize>)],
    args_pattern: &MultiSlotArgPattern,
) -> RedisResult<MultiSlotResIdxIter<'a>> {
    let check_indices_input = |step_count: usize| {
        for (_, indices) in route_arg_indices {
            if indices.len() % step_count != 0 {
                return Err(RedisError::from((
                    ErrorKind::ClientError,
                    "Invalid indices input detected",
                    format!(
                        "Expected argument pattern with tuples of size {step_count}, but found indices: {indices:?}"
                    ),
                )));
            }
        }
        Ok(())
    };

    match args_pattern {
        MultiSlotArgPattern::KeysOnly => Ok(route_arg_indices
            .iter()
            .map(|(_, indices)| Cow::Borrowed(indices))),
        MultiSlotArgPattern::KeysAndLastArg => {
            // The last index corresponds to the path, skip it
            Ok(route_arg_indices
                .iter()
                .map(|(_, indices)| Cow::Borrowed(&indices[..indices.len() - 1])))
        }
        MultiSlotArgPattern::KeyWithTwoArgTriples => {
            // For each triplet (key, path, value) we receive a single response.
            // For example, for argument indices: [(_, [0,1,2]), (_, [3,4,5,9,10,11]), (_, [6,7,8])]
            // The resulting grouped indices would be: [0], [1, 3], [2]
            check_indices_input(3)?;
            Ok(route_arg_indices.iter().map(|(_, indices)| {
                Cow::Owned(
                    indices
                        .iter()
                        .step_by(3)
                        .map(|idx| idx / 3)
                        .collect::<Vec<usize>>(),
                )
            }))
        }
        MultiSlotArgPattern::KeyValuePairs =>
        // For each pair (key, value) we receive a single response.
        // For example, for argument indices: [(_, [0,1]), (_, [2,3,6,7]), (_, [4,5])]
        // The resulting grouped indices would be: [0], [1, 3], [2]
        {
            check_indices_input(2)?;
            Ok(route_arg_indices.iter().map(|(_, indices)| {
                Cow::Owned(
                    indices
                        .iter()
                        .step_by(2)
                        .map(|idx| idx / 2)
                        .collect::<Vec<usize>>(),
                )
            }))
        }
    }
}

/// Merges the results of a multi-slot command from the `values` field, where each entry is expected to be an array of results.
/// The combined results are ordered according to the sequence in which they appeared in the original command.
///
/// # Arguments
///
/// * `values` - A vector of `Value`s, where each `Value` is expected to be an array representing results
///   from separate slots in a multi-slot command. Each `Value::Array` within `values` corresponds to
///   the results associated with a specific slot, as indicated by `route_arg_indices`.
///
/// * `route_arg_indices` - A reference to a vector of tuples, where each tuple represents a route and a vector of
///   argument indices associated with that route. The route indicates the slot, while the indices vector
///   specifies the positions of arguments relevant to this slot. This is used to construct `sorting_order`,
///   which guides the placement of results in the final array.
///
/// * `args_pattern` - Specifies the argument pattern (e.g., `KeysOnly`, `KeyValuePairs`, ...).
///   The pattern defines how the argument indices are grouped for each slot and determines
///   the ordering of results from `values` as they are placed in the final combined array.
///
/// # Returns
///
/// Returns a `RedisResult<Value>` containing the final ordered array (`Value::Array`) of combined results.
pub(crate) fn combine_and_sort_array_results(
    values: Vec<Value>,
    route_arg_indices: &[(Route, Vec<usize>)],
    args_pattern: &MultiSlotArgPattern,
) -> RedisResult<Value> {
    let result_indices: Vec<_> =
        calculate_multi_slot_result_indices(route_arg_indices, args_pattern)?.collect();

    if values.len() != result_indices.len() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Mismatch in the number of multi-slot results compared to the expected result count.",
            format!(
                "Expected: {:?}, Found: {:?}",
                result_indices.len(),
                values.len()
            ),
        )));
    }

    let mut results = vec![Value::Nil; result_indices.iter().map(|indices| indices.len()).sum()];
    for (key_indices, value) in result_indices.into_iter().zip(values) {
        match value {
            Value::Array(values) => {
                if values.len() != key_indices.len() {
                    return Err(RedisError::from((
                        ErrorKind::ResponseError,
                        "Mismatch in the number of results returned by a shard in a multi-slot command.",
                        format!(
                            "Expected: {:?}, Found: {:?}",
                            key_indices.len(),
                            values.len()
                        ),
                    )));
                }
                for (index, value) in key_indices.iter().zip(values) {
                    results[*index] = value;
                }
            }
            _ => {
                return Err((
                    ErrorKind::ResponseError,
                    "expected array of values as response",
                )
                    .into());
            }
        }
    }

    Ok(Value::Array(results))
}

fn get_route(is_readonly: bool, key: &[u8]) -> Route {
    let slot = get_slot(key);
    if is_readonly {
        Route::new(slot, SlotAddr::ReplicaOptional)
    } else {
        Route::new(slot, SlotAddr::Master)
    }
}

/// Represents the pattern of argument structures in multi-slot commands,
/// defining how the arguments are organized in the command.
#[derive(Debug, Clone, PartialEq)]
pub enum MultiSlotArgPattern {
    /// Pattern where only keys are provided in the command.
    /// For example: `MGET key1 key2`
    KeysOnly,

    /// Pattern where each key is followed by a corresponding value.
    /// For example: `MSET key1 value1 key2 value2`
    KeyValuePairs,

    /// Pattern where a list of keys is followed by a shared parameter.
    /// For example: `JSON.MGET key1 key2 key3 path`
    KeysAndLastArg,

    /// Pattern where each key is followed by two associated arguments, forming key-argument-argument triples.
    /// For example: `JSON.MSET key1 path1 value1 key2 path2 value2`
    KeyWithTwoArgTriples,
}

/// Takes the given `routable` and creates a multi-slot routing info.
/// This is used for commands like MSET & MGET, where if the command's keys
/// are hashed to multiple slots, the command should be split into sub-commands,
/// each targetting a single slot. The results of these sub-commands are then
/// usually reassembled using `combine_and_sort_array_results`. In order to do this,
/// `MultipleNodeRoutingInfo::MultiSlot` contains the routes for each sub-command, and
/// the indices in the final combined result for each result from the sub-command.
///
/// If all keys are routed to the same slot, there's no need to split the command,
/// so a single node routing info will be returned.
///
/// # Arguments
/// * `routable` - The command or structure containing key-related data that can be routed.
/// * `cmd` - A byte slice representing the command name or opcode (e.g., `b"MGET"`).
/// * `first_key_index` - The starting index in the command where the first key is located.
/// * `args_pattern` - Specifies how keys and values are patterned in the command (e.g., `OnlyKeys`, `KeyValuePairs`).
///
/// # Returns
/// `Some(RoutingInfo)` if routing info is created, indicating the command targets multiple slots or a single slot;
/// `None` if no routing info could be derived.
fn multi_shard<R>(
    routable: &R,
    cmd: &[u8],
    first_key_index: usize,
    args_pattern: MultiSlotArgPattern,
) -> Option<RoutingInfo>
where
    R: Routable + ?Sized,
{
    let is_readonly = is_readonly_cmd(cmd);
    let mut routes = HashMap::new();
    let mut curr_arg_idx = 0;
    let incr_add_next_arg = |arg_indices: &mut Vec<usize>, mut curr_arg_idx: usize| {
        curr_arg_idx += 1;
        // Ensure there's a value following the key
        routable.arg_idx(curr_arg_idx)?;
        arg_indices.push(curr_arg_idx);
        Some(curr_arg_idx)
    };
    while let Some(arg) = routable.arg_idx(first_key_index + curr_arg_idx) {
        let route = get_route(is_readonly, arg);
        let arg_indices = routes.entry(route).or_insert(Vec::new());

        arg_indices.push(curr_arg_idx);

        match args_pattern {
            MultiSlotArgPattern::KeysOnly => {} // no additional handling needed for keys-only commands
            MultiSlotArgPattern::KeyValuePairs => {
                // Increment to the value paired with the current key and add its index
                curr_arg_idx = incr_add_next_arg(arg_indices, curr_arg_idx)?;
            }
            MultiSlotArgPattern::KeysAndLastArg => {
                // Check if the command has more keys or if the next argument is a path
                if routable
                    .arg_idx(first_key_index + curr_arg_idx + 2)
                    .is_none()
                {
                    // Last key reached; add the path argument index for each route and break
                    let path_idx = curr_arg_idx + 1;
                    for arg_indices in routes.values_mut() {
                        arg_indices.push(path_idx);
                    }
                    break;
                }
            }
            MultiSlotArgPattern::KeyWithTwoArgTriples => {
                // Increment to the first argument associated with the current key and add its index
                curr_arg_idx = incr_add_next_arg(arg_indices, curr_arg_idx)?;
                // Increment to the second argument associated with the current key and add its index
                curr_arg_idx = incr_add_next_arg(arg_indices, curr_arg_idx)?;
            }
        }
        curr_arg_idx += 1;
    }

    let mut routes: Vec<(Route, Vec<usize>)> = routes.into_iter().collect();
    if routes.is_empty() {
        return None;
    }

    Some(if routes.len() == 1 {
        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(routes.pop().unwrap().0))
    } else {
        RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::MultiSlot((routes, args_pattern)),
            ResponsePolicy::for_command(cmd),
        ))
    })
}

impl ResponsePolicy {
    /// Whether the reply to a command with `response_policy` sent to several nodes maps each
    /// node's address to that node's reply, as for the `Special` response policy or none.
    pub(crate) fn keys_replies_by_node(response_policy: Option<ResponsePolicy>) -> bool {
        matches!(response_policy, None | Some(ResponsePolicy::Special))
    }

    /// Parse the command for the matching response policy.
    pub fn for_command(cmd: &[u8]) -> Option<ResponsePolicy> {
        match cmd {
            b"SCRIPT EXISTS" => Some(ResponsePolicy::AggregateLogical(LogicalAggregateOp::And)),

            b"CLIENT KILL" | b"DBSIZE" | b"DEL" | b"EXISTS" | b"LATENCY RESET"
            | b"PUBSUB NUMPAT" | b"SLOWLOG LEN" | b"TOUCH" | b"UNLINK" => {
                Some(ResponsePolicy::Aggregate(AggregateOp::Sum))
            }

            b"WAIT" => Some(ResponsePolicy::Aggregate(AggregateOp::Min)),

            b"WAITAOF" => Some(ResponsePolicy::AggregateArray(ArrayAggregateOp::Min)),

            b"ACL SETUSER"
            | b"ACL DELUSER"
            | b"ACL LOAD"
            | b"ACL SAVE"
            | b"AUTH"
            | b"CLIENT CACHING"
            | b"CLIENT CAPA"
            | b"CLIENT IMPORT-SOURCE"
            | b"CLIENT NO-EVICT"
            | b"CLIENT NO-TOUCH"
            | b"CLIENT PAUSE"
            | b"CLIENT REPLY"
            | b"CLIENT SETNAME"
            | b"CLIENT SETINFO"
            | b"CLIENT TRACKING"
            | b"CLIENT UNPAUSE"
            | b"CONFIG SET"
            | b"CONFIG RESETSTAT"
            | b"CONFIG REWRITE"
            | b"FLUSHALL"
            | b"FLUSHDB"
            | b"FUNCTION DELETE"
            | b"FUNCTION FLUSH"
            | b"FUNCTION LOAD"
            | b"FUNCTION RESTORE"
            | b"GRAPH.CONFIG SET"
            | b"GRAPH.UDF DELETE"
            | b"GRAPH.UDF FLUSH"
            | b"GRAPH.UDF LOAD"
            | b"MEMORY PURGE"
            | b"MSET"
            | b"JSON.MSET"
            | b"PING"
            | b"SCRIPT FLUSH"
            | b"SCRIPT LOAD"
            | b"SELECT"
            | b"SLOWLOG RESET"
            | b"UNWATCH"
            | b"WATCH"
            | b"RESET"
            | b"SAVE" => Some(ResponsePolicy::AllSucceeded),

            b"CLUSTER SLOT-STATS"
            | b"KEYS"
            | b"FT._ALIASLIST"
            | b"FT._LIST"
            | b"GRAPH.LIST"
            | b"MGET"
            | b"JSON.MGET"
            | b"SLOWLOG GET"
            | b"PUBSUB CHANNELS"
            | b"PUBSUB SHARDCHANNELS" => Some(ResponsePolicy::CombineArrays),

            b"PUBSUB NUMSUB" | b"PUBSUB SHARDNUMSUB" => Some(ResponsePolicy::CombineMaps),

            b"FUNCTION KILL" | b"SCRIPT KILL" => Some(ResponsePolicy::OneSucceeded),

            // This isn't based on response_tips, but on the discussion here - https://github.com/redis/redis/issues/12410
            b"RANDOMKEY" => Some(ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty),

            b"LATENCY GRAPH" | b"LATENCY HISTOGRAM" | b"LATENCY HISTORY" | b"LATENCY DOCTOR"
            | b"LATENCY LATEST" => Some(ResponsePolicy::Special),

            b"FUNCTION STATS" => Some(ResponsePolicy::Special),

            b"MEMORY MALLOC-STATS" | b"MEMORY DOCTOR" | b"MEMORY STATS" => {
                Some(ResponsePolicy::Special)
            }

            b"INFO" => Some(ResponsePolicy::Special),

            _ => None,
        }
    }
}

/// A CLIENT TRACKING redirect targets a client ID local to one server.
pub fn is_tracking_redirect(cmd: &impl Routable) -> bool {
    if !cmd
        .arg_idx(0)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"CLIENT"))
        || !cmd
            .arg_idx(1)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"TRACKING"))
    {
        return false;
    }

    // CLIENT TRACKING ON [REDIRECT id] [BCAST] [PREFIX prefix] ...
    // A prefix can itself be the word REDIRECT.
    let mut index = 3;
    while let Some(arg) = cmd.arg_idx(index) {
        if arg.eq_ignore_ascii_case(b"REDIRECT") {
            return true;
        }
        index += if arg.eq_ignore_ascii_case(b"PREFIX") {
            2
        } else {
            1
        };
    }
    false
}

pub(crate) fn check_broadcast(cmd: &impl Routable) -> RedisResult<()> {
    if is_tracking_redirect(cmd) {
        return Err((
            ErrorKind::ClientError,
            "CLIENT TRACKING REDIRECT requires a single-node route",
        )
            .into());
    }
    Ok(())
}

fn has_cursor_option<R>(r: &R) -> bool
where
    R: Routable + ?Sized,
{
    has_search_flag(r, b"WITHCURSOR")
}

fn has_search_flag<R>(r: &R, flag: &[u8]) -> bool
where
    R: Routable + ?Sized,
{
    let mut found = false;
    r.visit_args_from(3, &mut |arg| {
        found = arg.eq_ignore_ascii_case(flag);
        !found
    });
    found
}

fn is_keyless_search_command<R>(cmd: &[u8], r: &R) -> bool
where
    R: Routable + ?Sized,
{
    if has_search_flag(r, b"LOCALONLY") {
        return false;
    }
    cmd.eq_ignore_ascii_case(b"FT.PROFILE")
        || ((cmd.eq_ignore_ascii_case(b"FT.SEARCH") || cmd.eq_ignore_ascii_case(b"FT.AGGREGATE"))
            && !has_cursor_option(r))
}

enum RouteBy {
    AllNodes,
    AllPrimaries,
    FirstKey,
    MultiShard(MultiSlotArgPattern),
    Random,
    RandomPrimary,
    SecondArg,
    SecondArgAfterKeyCount,
    SecondArgSlot,
    StreamsIndex,
    ThirdArg,
    ThirdArgAfterKeyCount,
    Undefined,
}

fn base_routing(cmd: &[u8]) -> RouteBy {
    match cmd {
        b"ACL DELUSER"
        | b"ACL LOAD"
        | b"ACL SAVE"
        | b"ACL SETUSER"
        | b"AUTH"
        | b"CLIENT CACHING"
        | b"CLIENT CAPA"
        | b"CLIENT IMPORT-SOURCE"
        | b"CLIENT KILL"
        | b"CLIENT NO-EVICT"
        | b"CLIENT NO-TOUCH"
        | b"CLIENT SETINFO"
        | b"CLIENT SETNAME"
        | b"CLIENT TRACKING"
        | b"CONFIG RESETSTAT"
        | b"CONFIG REWRITE"
        | b"CONFIG SET"
        | b"FUNCTION KILL"
        | b"FUNCTION STATS"
        // FalkorDB neither replicates nor persists its configuration.
        | b"GRAPH.CONFIG SET"
        | b"PUBSUB CHANNELS"
        | b"PUBSUB NUMPAT"
        | b"PUBSUB NUMSUB"
        | b"PUBSUB SHARDCHANNELS"
        | b"PUBSUB SHARDNUMSUB"
        | b"RESET"
        | b"SCRIPT FLUSH"
        | b"SCRIPT KILL"
        | b"SCRIPT LOAD"
        | b"SELECT"
        | b"SLOWLOG GET"
        | b"SLOWLOG LEN"
        | b"SLOWLOG RESET" => RouteBy::AllNodes,

        b"BGREWRITEAOF"
        | b"BGSAVE"
        | b"CLIENT PAUSE"
        | b"CLIENT UNPAUSE"
        | b"CLUSTER SLOT-STATS"
        | b"DBSIZE"
        | b"DEBUG"
        | b"FLUSHALL"
        | b"FLUSHDB"
        | b"FT._ALIASLIST"
        | b"FT._LIST"
        | b"FUNCTION DELETE"
        | b"FUNCTION FLUSH"
        | b"FUNCTION LOAD"
        | b"FUNCTION RESTORE"
        | b"GRAPH.LIST"
        | b"GRAPH.UDF DELETE"
        | b"GRAPH.UDF FLUSH"
        | b"GRAPH.UDF LOAD"
        | b"INFO"
        | b"KEYS"
        | b"LATENCY DOCTOR"
        | b"LATENCY GRAPH"
        | b"LATENCY HISTOGRAM"
        | b"LATENCY HISTORY"
        | b"LATENCY LATEST"
        | b"LATENCY RESET"
        | b"MEMORY DOCTOR"
        | b"MEMORY MALLOC-STATS"
        | b"MEMORY PURGE"
        | b"MEMORY STATS"
        | b"PING"
        | b"RANDOMKEY"
        | b"SAVE"
        | b"SCRIPT EXISTS"
        | b"UNWATCH"
        | b"WAIT"
        | b"WAITAOF" => RouteBy::AllPrimaries,

        b"MGET" | b"DEL" | b"EXISTS" | b"UNLINK" | b"TOUCH" | b"WATCH" | b"SUBSCRIBE"
        | b"PSUBSCRIBE" | b"SSUBSCRIBE" => RouteBy::MultiShard(MultiSlotArgPattern::KeysOnly),

        b"MSET" => RouteBy::MultiShard(MultiSlotArgPattern::KeyValuePairs),
        b"JSON.MGET" => RouteBy::MultiShard(MultiSlotArgPattern::KeysAndLastArg),
        b"JSON.MSET" => RouteBy::MultiShard(MultiSlotArgPattern::KeyWithTwoArgTriples),
        // TODO - special handling - b"SCAN"
        b"SCAN" | b"SHUTDOWN" | b"SLAVEOF" | b"REPLICAOF" => RouteBy::Undefined,

        b"BLMPOP" | b"BZMPOP" | b"EVAL" | b"EVALSHA" | b"EVALSHA_RO" | b"EVAL_RO" | b"FCALL"
        | b"FCALL_RO" => RouteBy::ThirdArgAfterKeyCount,

        b"BITOP"
        | b"MEMORY USAGE"
        | b"PFDEBUG"
        | b"XGROUP CREATE"
        | b"XGROUP CREATECONSUMER"
        | b"XGROUP DELCONSUMER"
        | b"XGROUP DESTROY"
        | b"XGROUP SETID"
        | b"XINFO CONSUMERS"
        | b"XINFO GROUPS"
        | b"XINFO STREAM"
        | b"OBJECT ENCODING"
        | b"OBJECT FREQ"
        | b"OBJECT IDLETIME"
        | b"OBJECT REFCOUNT"
        | b"JSON.DEBUG"
        // GRAPH.CONSTRAINT CREATE|DROP <key> ... and GRAPH.MEMORY USAGE <key>.
        | b"GRAPH.CONSTRAINT"
        | b"GRAPH.MEMORY" => RouteBy::SecondArg,

        // FalkorDB graph commands keyed by their first argument. They are the
        // default, listed so the graph routing reads in one place. GRAPH.COPY
        // names two keys; the server rejects them with CROSSSLOT unless both
        // share a slot. GRAPH.RO_QUERY goes to a replica under a read-from-replica
        // setting, through `is_readonly_cmd`.
        b"GRAPH.COPY" | b"GRAPH.DELETE" | b"GRAPH.EXPLAIN" | b"GRAPH.PROFILE"
        | b"GRAPH.QUERY" | b"GRAPH.RO_QUERY" => RouteBy::FirstKey,

        // FalkorDB flags GRAPH.UDF as a write, so replicas reject even its LIST.
        b"GRAPH.UDF LIST" => RouteBy::RandomPrimary,

        b"MIGRATE" => RouteBy::ThirdArg,

        // The RDMA transfer commands are of the form:
        // BLOB.RDMA_GET <key> <rkey> <remote-address> <length> [<rkey> <remote-address> <length> ...]
        // BLOB.RDMA_SET <key> <total-length> [CRC <crc32c>] <rkey> <remote-address> <length> [...]
        //
        // Both go to the key's primary: they are deliberately left out of
        // `is_readonly_cmd`, so no read-from-replica setting sends a read to a
        // replica. The large-object module does not replicate its objects yet, so a
        // replica holds none of them and would answer every read as a missing key.
        // Add `BLOB.RDMA_GET` there once the module replicates. For the same reason,
        // `is_key_routing_command` keeps both out of the random-node fallback.
        b"BLOB.RDMA_GET" | b"BLOB.RDMA_SET" => RouteBy::FirstKey,

        b"LMPOP" | b"SINTERCARD" | b"ZDIFF" | b"ZINTER" | b"ZINTERCARD" | b"ZMPOP" | b"ZUNION" => {
            RouteBy::SecondArgAfterKeyCount
        }

        b"XREAD" | b"XREADGROUP" => RouteBy::StreamsIndex,

        // keyless commands with more arguments, whose arguments might be wrongly taken to be keys.
        // TODO - double check these, in order to find better ways to route some of them.
        b"ACL DRYRUN"
        | b"ACL GENPASS"
        | b"ACL GETUSER"
        | b"ACL HELP"
        | b"ACL LIST"
        | b"ACL LOG"
        | b"ACL USERS"
        | b"ACL WHOAMI"
        | b"CLIENT GETNAME"
        | b"CLIENT GETREDIR"
        | b"CLIENT ID"
        | b"CLIENT INFO"
        | b"CLIENT LIST"
        | b"CLIENT REPLY"
        | b"CLIENT TRACKINGINFO"
        | b"CLIENT UNBLOCK"
        | b"CLUSTER COUNT-FAILURE-REPORTS"
        | b"CLUSTER INFO"
        | b"CLUSTER KEYSLOT"
        | b"CLUSTER MEET"
        | b"CLUSTER MYSHARDID"
        | b"CLUSTER NODES"
        | b"CLUSTER REPLICAS"
        | b"CLUSTER RESET"
        | b"CLUSTER SET-CONFIG-EPOCH"
        | b"CLUSTER SHARDS"
        | b"CLUSTER SLOTS"
        | b"COMMAND COUNT"
        | b"COMMAND GETKEYS"
        | b"COMMAND LIST"
        | b"COMMAND"
        | b"CONFIG GET"
        | b"ECHO"
        | b"FUNCTION LIST"
        | b"GRAPH.CONFIG GET"
        | b"LASTSAVE"
        | b"LOLWUT"
        | b"MODULE LIST"
        | b"MODULE LOAD"
        | b"MODULE LOADEX"
        | b"MODULE UNLOAD"
        | b"READONLY"
        | b"READWRITE"
        | b"SCRIPT SHOW"
        | b"TFCALL"
        | b"TFCALLASYNC"
        | b"TFUNCTION DELETE"
        | b"TFUNCTION LIST"
        | b"TFUNCTION LOAD"
        | b"TIME" => RouteBy::Random,

        b"CLUSTER ADDSLOTS"
        | b"CLUSTER COUNTKEYSINSLOT"
        | b"CLUSTER DELSLOTS"
        | b"CLUSTER DELSLOTSRANGE"
        | b"CLUSTER FLUSHSLOT"
        | b"CLUSTER GETKEYSINSLOT"
        | b"CLUSTER SETSLOT" => RouteBy::SecondArgSlot,

        // Routable::command joins a container and its subcommand with a space.
        // Argument 1 is the subcommand name, so never hash it as a key.
        _ if cmd.contains(&b' ') => RouteBy::Random,
        _ => RouteBy::FirstKey,
    }
}

impl RoutingInfo {
    /// Returns true if the `cmd` should be routed to all nodes.
    pub fn is_all_nodes(cmd: &[u8]) -> bool {
        matches!(base_routing(cmd), RouteBy::AllNodes)
    }

    /// Returns true if the `cmd` is a key-based command that triggers MOVED errors.
    /// A key-based command is one that will be accepted only by the slot owner,
    /// while other nodes will respond with a MOVED error redirecting to the relevant primary owner.
    pub fn is_key_routing_command(cmd: &[u8]) -> bool {
        match base_routing(cmd) {
            RouteBy::FirstKey
            | RouteBy::SecondArg
            | RouteBy::ThirdArg
            | RouteBy::SecondArgAfterKeyCount
            | RouteBy::ThirdArgAfterKeyCount
            | RouteBy::StreamsIndex
            | RouteBy::MultiShard(_) => {
                if matches!(cmd, b"SPUBLISH") {
                    // SPUBLISH does not return MOVED errors within the slot's shard. This means that even if READONLY wasn't sent to a replica,
                    // executing SPUBLISH FOO BAR on that replica will succeed. This behavior differs from true key-based commands,
                    // such as SET FOO BAR, where a non-readonly replica would return a MOVED error if READONLY is off.
                    // Consequently, SPUBLISH does not meet the requirement of being a command that triggers MOVED errors.
                    // TODO: remove this when PRIMARY_PREFERRED route for SPUBLISH is added
                    false
                } else if matches!(cmd, b"BLOB.RDMA_GET" | b"BLOB.RDMA_SET") {
                    // An RDMA transfer must reach the key's primary. A random node may be a
                    // replica that was sent READONLY, which answers an RDMA read itself instead
                    // of replying MOVED. The large-object module does not replicate its objects
                    // yet, so that replica would report a missing key. Failing instead makes the
                    // client refresh its slot map and retry against the primary.
                    false
                } else {
                    true
                }
            }
            // Any node runs a command routed by a slot argument, such as CLUSTER
            // COUNTKEYSINSLOT, on its own data or config instead of replying MOVED.
            RouteBy::SecondArgSlot
            | RouteBy::AllNodes
            | RouteBy::AllPrimaries
            | RouteBy::Random
            | RouteBy::RandomPrimary
            | RouteBy::Undefined => false,
        }
    }

    /// Returns true if `cmd` is routed by a slot argument, such as CLUSTER COUNTKEYSINSLOT.
    pub(crate) fn is_slot_argument_command(cmd: &[u8]) -> bool {
        matches!(base_routing(cmd), RouteBy::SecondArgSlot)
    }

    /// Returns true if `cmd` can assign a slot that has no owner.
    pub(crate) fn is_slot_assignment_command(cmd: &[u8]) -> bool {
        matches!(cmd, b"CLUSTER ADDSLOTS" | b"CLUSTER SETSLOT")
    }

    /// Which nodes other than the owner of its slot may be sent `r` when the owner has no
    /// connection. `get_connection` asks this before it sends a command to a random node, and a
    /// non-atomic batch asks it before it sends a command to the node recorded for its slot.
    pub(crate) fn other_nodes<R>(r: &R) -> OtherNodes
    where
        R: Routable + ?Sized,
    {
        let Some(name) = Routable::command(r) else {
            return OtherNodes::Redirect;
        };
        if !Self::is_key_routing_command(&name)
            || matches!(
                Self::for_routable(r),
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
            )
        {
            OtherNodes::None
        } else if is_cursor_cmd(&name) {
            OtherNodes::NotReadonly
        } else {
            OtherNodes::Redirect
        }
    }

    /// Returns true when `r` is a search query that any shard can coordinate and that
    /// is therefore routed to a random slot rather than the slot of its index name.
    pub fn is_keyless_search_query<R>(r: &R) -> bool
    where
        R: Routable + ?Sized,
    {
        r.arg_idx(0)
            .is_some_and(|cmd| is_keyless_search_command(cmd, r))
    }

    /// Returns the routing info for `r`.
    pub fn for_routable<R>(r: &R) -> Option<RoutingInfo>
    where
        R: Routable + ?Sized,
    {
        Self::for_routable_with_search_coordinator(r, false)
    }

    /// Returns the routing info for `r`. When `search_coordinator` is true, keyless search
    /// queries are routed to a random replica-eligible slot instead of the index-name slot.
    pub fn for_routable_with_search_coordinator<R>(
        r: &R,
        search_coordinator: bool,
    ) -> Option<RoutingInfo>
    where
        R: Routable + ?Sized,
    {
        let cmd = &r.command()?[..];

        if cmd.eq_ignore_ascii_case(b"FT.CURSOR") || cmd.eq_ignore_ascii_case(b"FT.HYBRID") {
            // FT.CURSOR: index name is arg 2 (arg 1 is READ/DEL), so FirstKey would hash the subcommand
            return r
                .arg_idx(if cmd.eq_ignore_ascii_case(b"FT.CURSOR") {
                    2
                } else {
                    1
                })
                .map(|key| {
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(get_route(
                        false, key,
                    )))
                });
        }
        if (cmd.eq_ignore_ascii_case(b"FT.AGGREGATE") || cmd.eq_ignore_ascii_case(b"FT.SEARCH"))
            && has_cursor_option(r)
        {
            return r.arg_idx(1).map(|key| {
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(get_route(false, key)))
            });
        }

        if search_coordinator && is_keyless_search_command(cmd, r) {
            return Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(Route::new(
                    random_slot(),
                    SlotAddr::ReplicaOptional,
                )),
            ));
        }

        match base_routing(cmd) {
            RouteBy::AllNodes => Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                ResponsePolicy::for_command(cmd),
            ))),

            RouteBy::AllPrimaries => Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllMasters,
                ResponsePolicy::for_command(cmd),
            ))),

            RouteBy::MultiShard(arg_pattern) => multi_shard(r, cmd, 1, arg_pattern),

            // Debug mode belongs to the connection. A random reset can leave another
            // connection rejecting EVALSHA. Keep YES and SYNC on a single node.
            RouteBy::Random
                if cmd == b"SCRIPT DEBUG"
                    && r.arg_idx(2)
                        .is_some_and(|mode| mode.eq_ignore_ascii_case(b"NO")) =>
            {
                Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::AllSucceeded),
                )))
            }
            RouteBy::Random => Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),

            RouteBy::RandomPrimary => Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::RandomPrimary,
            )),

            RouteBy::ThirdArgAfterKeyCount => {
                let key_count = r
                    .arg_idx(2)
                    .and_then(|x| std::str::from_utf8(x).ok())
                    .and_then(|x| x.parse::<u64>().ok())?;
                if key_count == 0 {
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
                } else {
                    r.arg_idx(3).map(|key| RoutingInfo::for_key(cmd, key))
                }
            }

            RouteBy::SecondArg => r.arg_idx(2).map(|key| RoutingInfo::for_key(cmd, key)),

            RouteBy::ThirdArg => r.arg_idx(3).map(|key| RoutingInfo::for_key(cmd, key)),

            RouteBy::SecondArgAfterKeyCount => {
                let key_count = r
                    .arg_idx(1)
                    .and_then(|x| std::str::from_utf8(x).ok())
                    .and_then(|x| x.parse::<u64>().ok())?;
                if key_count == 0 {
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
                } else {
                    r.arg_idx(2).map(|key| RoutingInfo::for_key(cmd, key))
                }
            }

            RouteBy::StreamsIndex => {
                let streams_position = r.position(b"STREAMS")?;
                r.arg_idx(streams_position + 1)
                    .map(|key| RoutingInfo::for_key(cmd, key))
            }

            // A slot past the last one has no owner: leave it unrouted, like one that does not
            // parse, so the async client sends it to an arbitrary node and the server reports it.
            RouteBy::SecondArgSlot => r
                .arg_idx(2)
                .and_then(|arg| std::str::from_utf8(arg).ok())
                .and_then(|slot| slot.parse::<u16>().ok())
                .filter(|slot| *slot < crate::cluster_topology::SLOT_SIZE)
                .map(|slot| {
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot,
                        SlotAddr::Master,
                    )))
                }),

            RouteBy::FirstKey => match r.arg_idx(1) {
                Some(key) => Some(RoutingInfo::for_key(cmd, key)),
                None => Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),
            },

            RouteBy::Undefined => None,
        }
    }

    /// Returns the first key from a routable command, if one exists.
    pub fn key_for_command<R>(r: &R) -> Option<&[u8]>
    where
        R: Routable + ?Sized,
    {
        let cmd = &r.command()?[..];
        match base_routing(cmd) {
            // These don't have specific keys
            RouteBy::AllNodes
            | RouteBy::AllPrimaries
            | RouteBy::Random
            | RouteBy::RandomPrimary
            | RouteBy::SecondArgSlot
            | RouteBy::Undefined => None,

            RouteBy::MultiShard(_) => None, //TODO: handle multi-shard commands

            RouteBy::FirstKey => r.arg_idx(1),
            RouteBy::SecondArg => r.arg_idx(2),
            RouteBy::ThirdArg => r.arg_idx(3),

            RouteBy::ThirdArgAfterKeyCount => {
                let key_count = r
                    .arg_idx(2)
                    .and_then(|x| std::str::from_utf8(x).ok())
                    .and_then(|x| x.parse::<u64>().ok())?;
                if key_count == 0 {
                    None
                } else {
                    r.arg_idx(3)
                }
            }

            RouteBy::SecondArgAfterKeyCount => {
                let key_count = r
                    .arg_idx(1)
                    .and_then(|x| std::str::from_utf8(x).ok())
                    .and_then(|x| x.parse::<u64>().ok())?;
                if key_count == 0 {
                    None
                } else {
                    r.arg_idx(2)
                }
            }

            RouteBy::StreamsIndex => {
                let streams_position = r.position(b"STREAMS")?;
                r.arg_idx(streams_position + 1)
            }
        }
    }

    fn for_key(cmd: &[u8], key: &[u8]) -> RoutingInfo {
        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(get_route(
            is_readonly_cmd(cmd) && !is_cursor_cmd(cmd),
            key,
        )))
    }
}

/// The nodes other than its slot's owner that a command may be sent to while the owner has no
/// connection, from [`RoutingInfo::other_nodes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OtherNodes {
    /// Any node: a node that does not own the slot redirects the command with MOVED. A key-based
    /// command called with a key, or a command with no name to route by.
    Redirect,
    /// Any primary, and any node not sent READONLY, as these redirect the command. A replica of
    /// its slot that was sent READONLY answers it itself, with a cursor it did not issue: a key
    /// scan.
    NotReadonly,
    /// No node: other nodes answer the command from their own data or config, as for CLUSTER
    /// COUNTKEYSINSLOT, a script called with no keys or `SCAN`. An RDMA transfer is here too,
    /// because a replica that was sent READONLY answers it itself (see
    /// [`RoutingInfo::is_key_routing_command`]).
    None,
}

/// Returns `true` for the scan commands. A cursor is only valid on the node that
/// issued it, so every call of one scan must reach the same node.
pub fn is_cursor_cmd(cmd: &[u8]) -> bool {
    [&b"SCAN"[..], b"HSCAN", b"SSCAN", b"ZSCAN"]
        .iter()
        .any(|name| cmd.eq_ignore_ascii_case(name))
}

/// Returns true if the given `routable` represents a readonly command.
pub fn is_readonly(routable: &impl Routable) -> bool {
    match routable.command() {
        Some(cmd) => is_readonly_cmd(cmd.as_slice()),
        None => false,
    }
}

/// Returns `true` if resending `routable` after an error that doesn't say whether
/// the server got it could do harm, so the cluster client must not resend it
/// immediately. Two kinds of command qualify:
/// - an RDMA transfer, which may still be using the client's memory;
/// - a graph write, which may already have been applied.
///
/// Read-only graph commands such as `GRAPH.RO_QUERY` stay resendable. The name
/// is read through [`Routable::command`], so its case doesn't matter.
pub fn is_resend_unsafe(routable: &impl Routable) -> bool {
    routable
        .command()
        .is_some_and(|cmd| is_resend_unsafe_cmd(&cmd))
}

/// [`is_resend_unsafe`] for a name in [`Routable::command`] form: upper case,
/// with a container command's subcommand, e.g. `GRAPH.UDF LOAD`. Any other
/// form returns `false`, which is why this function is private.
fn is_resend_unsafe_cmd(cmd: &[u8]) -> bool {
    lends_memory(cmd) || is_graph_write(cmd)
}

/// Returns `true` if the given `cmd` is an RDMA transfer, which lends the
/// client's memory to the server until the server replies.
fn lends_memory(cmd: &[u8]) -> bool {
    matches!(cmd, b"BLOB.RDMA_GET" | b"BLOB.RDMA_SET")
}

/// Returns `true` if the given `cmd` is a FalkorDB graph command that may change
/// data or server state, so running it twice is not the same as running it once.
///
/// The list is every `GRAPH.*` command FalkorDB 6.2.1 flags `write` in
/// `COMMAND INFO`, with three exceptions:
/// - `GRAPH.EXPLAIN` is flagged `write` but only plans its query;
/// - `GRAPH.UDF LIST` only reads, though one flag covers every `GRAPH.UDF`
///   subcommand;
/// - `GRAPH.CONFIG SET` changes server state, though `GRAPH.CONFIG` is flagged
///   `readonly`.
///
/// `GRAPH.PROFILE` is a write: it runs its query, so profiling a `CREATE` creates
/// the data. Every other graph command, such as `GRAPH.RO_QUERY` or `GRAPH.INFO`,
/// is resendable. `test_graph_write_list_matches_server_flags` in glide-core checks
/// this list against a live server, so a new `write` command fails that test until
/// it is added here or listed as an exception.
fn is_graph_write(cmd: &[u8]) -> bool {
    matches!(
        cmd,
        b"GRAPH.QUERY"
            | b"GRAPH.PROFILE"
            | b"GRAPH.DELETE"
            | b"GRAPH.COPY"
            | b"GRAPH.CONSTRAINT"
            | b"GRAPH.BULK"
            | b"GRAPH.RESTORE"
            | b"GRAPH.EFFECT"
            | b"GRAPH.RECORD"
            | b"GRAPH.DEBUG"
            | b"GRAPH.UDF LOAD"
            | b"GRAPH.UDF DELETE"
            | b"GRAPH.UDF FLUSH"
            | b"GRAPH.CONFIG SET"
    )
}

/// Returns `true` if the given `cmd` is a readonly command.
pub fn is_readonly_cmd(cmd: &[u8]) -> bool {
    matches!(
        cmd,
        b"ACL CAT"
            | b"ACL DELUSER"
            | b"ACL DRYRUN"
            | b"ACL GENPASS"
            | b"ACL GETUSER"
            | b"ACL HELP"
            | b"ACL LIST"
            | b"ACL LOAD"
            | b"ACL LOG"
            | b"ACL SAVE"
            | b"ACL SETUSER"
            | b"ACL USERS"
            | b"ACL WHOAMI"
            | b"AUTH"
            | b"BGREWRITEAOF"
            | b"BGSAVE"
            | b"BITCOUNT"
            | b"BITFIELD_RO"
            | b"BITPOS"
            | b"CLIENT ID"
            | b"CLIENT CACHING"
            | b"CLIENT CAPA"
            | b"CLIENT GETNAME"
            | b"CLIENT GETREDIR"
            | b"CLIENT HELP"
            | b"CLIENT INFO"
            | b"CLIENT KILL"
            | b"CLIENT LIST"
            | b"CLIENT NO-EVICT"
            | b"CLIENT NO-TOUCH"
            | b"CLIENT PAUSE"
            | b"CLIENT REPLY"
            | b"CLIENT SETINFO"
            | b"CLIENT SETNAME"
            | b"CLIENT TRACKING"
            | b"CLIENT TRACKINGINFO"
            | b"CLIENT UNBLOCK"
            | b"CLIENT UNPAUSE"
            | b"CLUSTER COUNT-FAILURE-REPORTS"
            | b"CLUSTER COUNTKEYSINSLOT"
            | b"CLUSTER FAILOVER"
            | b"CLUSTER GETKEYSINSLOT"
            | b"CLUSTER HELP"
            | b"CLUSTER INFO"
            | b"CLUSTER KEYSLOT"
            | b"CLUSTER LINKS"
            | b"CLUSTER MYID"
            | b"CLUSTER MYSHARDID"
            | b"CLUSTER NODES"
            | b"CLUSTER REPLICATE"
            | b"CLUSTER SAVECONFIG"
            | b"CLUSTER SHARDS"
            | b"CLUSTER SLOTS"
            | b"COMMAND COUNT"
            | b"COMMAND DOCS"
            | b"COMMAND GETKEYS"
            | b"COMMAND GETKEYSANDFLAGS"
            | b"COMMAND HELP"
            | b"COMMAND INFO"
            | b"COMMAND LIST"
            | b"CONFIG GET"
            | b"CONFIG HELP"
            | b"CONFIG RESETSTAT"
            | b"CONFIG REWRITE"
            | b"CONFIG SET"
            | b"DBSIZE"
            | b"DUMP"
            | b"ECHO"
            | b"EVAL_RO"
            | b"EVALSHA_RO"
            | b"EXISTS"
            | b"EXPIRETIME"
            | b"FCALL_RO"
            | b"FT.AGGREGATE"
            | b"FT.EXPLAIN"
            | b"FT.EXPLAINCLI"
            | b"FT.INFO"
            | b"FT.PROFILE"
            | b"FT.SEARCH"
            | b"FT._ALIASLIST"
            | b"FT._LIST"
            | b"FUNCTION DUMP"
            | b"FUNCTION HELP"
            | b"FUNCTION KILL"
            | b"FUNCTION LIST"
            | b"FUNCTION STATS"
            | b"GEODIST"
            | b"GEOHASH"
            | b"GEOPOS"
            | b"GEORADIUSBYMEMBER_RO"
            | b"GEORADIUS_RO"
            | b"GEOSEARCH"
            | b"GET"
            | b"GETBIT"
            | b"GETRANGE"
            // FalkorDB flags these readonly, so replicas accept them.
            | b"GRAPH.CONFIG GET"
            // Also in `is_graph_write`: replicas accept it, but it changes server
            // state, so it is not resent after an ambiguous I/O error.
            | b"GRAPH.CONFIG SET"
            | b"GRAPH.LIST"
            | b"GRAPH.RO_QUERY"
            | b"HELLO"
            | b"HEXISTS"
            | b"HEXPIRETIME"
            | b"HGET"
            | b"HGETALL"
            | b"HKEYS"
            | b"HLEN"
            | b"HMGET"
            | b"HPEXPIRETIME"
            | b"HPTTL"
            | b"HRANDFIELD"
            | b"HSCAN"
            | b"HSTRLEN"
            | b"HTTL"
            | b"HVALS"
            | b"JSON.ARRINDEX"
            | b"JSON.ARRLEN"
            | b"JSON.DEBUG"
            | b"JSON.GET"
            | b"JSON.OBJLEN"
            | b"JSON.OBJKEYS"
            | b"JSON.MGET"
            | b"JSON.RESP"
            | b"JSON.STRLEN"
            | b"JSON.TYPE"
            | b"INFO"
            | b"KEYS"
            | b"LASTSAVE"
            | b"LATENCY DOCTOR"
            | b"LATENCY GRAPH"
            | b"LATENCY HELP"
            | b"LATENCY HISTOGRAM"
            | b"LATENCY HISTORY"
            | b"LATENCY LATEST"
            | b"LATENCY RESET"
            | b"LCS"
            | b"LINDEX"
            | b"LLEN"
            | b"LOLWUT"
            | b"LPOS"
            | b"LRANGE"
            | b"MEMORY DOCTOR"
            | b"MEMORY HELP"
            | b"MEMORY MALLOC-STATS"
            | b"MEMORY PURGE"
            | b"MEMORY STATS"
            | b"MEMORY USAGE"
            | b"MGET"
            | b"MODULE HELP"
            | b"MODULE LIST"
            | b"MODULE LOAD"
            | b"MODULE LOADEX"
            | b"MODULE UNLOAD"
            | b"OBJECT ENCODING"
            | b"OBJECT FREQ"
            | b"OBJECT HELP"
            | b"OBJECT IDLETIME"
            | b"OBJECT REFCOUNT"
            | b"PEXPIRETIME"
            | b"PFCOUNT"
            | b"PING"
            | b"PSUBSCRIBE"
            | b"PTTL"
            | b"PUBLISH"
            | b"PUBSUB CHANNELS"
            | b"PUBSUB HELP"
            | b"PUBSUB NUMPAT"
            | b"PUBSUB NUMSUB"
            | b"PUBSUB SHARDCHANNELS"
            | b"PUBSUB SHARDNUMSUB"
            | b"PUNSUBSCRIBE"
            | b"RANDOMKEY"
            | b"REPLICAOF"
            | b"RESET"
            | b"ROLE"
            | b"SAVE"
            | b"SCAN"
            | b"SCARD"
            | b"SCRIPT DEBUG"
            | b"SCRIPT EXISTS"
            | b"SCRIPT FLUSH"
            | b"SCRIPT KILL"
            | b"SCRIPT LOAD"
            | b"SCRIPT SHOW"
            | b"SDIFF"
            | b"SELECT"
            | b"SENTINEL GET-MASTER-ADDR-BY-NAME"
            | b"SENTINEL MASTER"
            | b"SENTINEL MASTERS"
            | b"SENTINEL REPLICAS"
            | b"SENTINEL CKQUORUM"
            | b"SHUTDOWN"
            | b"SINTER"
            | b"SINTERCARD"
            | b"SISMEMBER"
            | b"SMEMBERS"
            | b"SMISMEMBER"
            | b"SLOWLOG GET"
            | b"SLOWLOG HELP"
            | b"SLOWLOG LEN"
            | b"SLOWLOG RESET"
            | b"SORT_RO"
            | b"SPUBLISH"
            | b"SRANDMEMBER"
            | b"SSCAN"
            | b"SSUBSCRIBE"
            | b"STRLEN"
            | b"SUBSCRIBE"
            | b"SUBSTR"
            | b"SUNION"
            | b"SUNSUBSCRIBE"
            | b"TIME"
            | b"TOUCH"
            | b"TTL"
            | b"TYPE"
            | b"UNSUBSCRIBE"
            | b"XINFO CONSUMERS"
            | b"XINFO GROUPS"
            | b"XINFO HELP"
            | b"XINFO STREAM"
            | b"XLEN"
            | b"XPENDING"
            | b"XRANGE"
            | b"XREAD"
            | b"XREVRANGE"
            | b"ZCARD"
            | b"ZCOUNT"
            | b"ZDIFF"
            | b"ZINTER"
            | b"ZINTERCARD"
            | b"ZLEXCOUNT"
            | b"ZMSCORE"
            | b"ZRANDMEMBER"
            | b"ZRANGE"
            | b"ZRANGEBYLEX"
            | b"ZRANGEBYSCORE"
            | b"ZRANK"
            | b"ZREVRANGE"
            | b"ZREVRANGEBYLEX"
            | b"ZREVRANGEBYSCORE"
            | b"ZREVRANK"
            | b"ZSCAN"
            | b"ZSCORE"
            | b"ZUNION"
    )
}

/// Whether `primary` (an ASCII-uppercased first argument) names a container
/// command, for which [`Routable::command`] appends the subcommand
/// (`CLIENT SETNAME`, `CONFIG GET`, ...). Exposed so callers that build the same
/// name without allocating share this one list.
pub fn is_container_command(primary: &[u8]) -> bool {
    matches!(
        primary,
        b"XGROUP"
            | b"OBJECT"
            | b"SLOWLOG"
            | b"FUNCTION"
            | b"MODULE"
            | b"COMMAND"
            | b"PUBSUB"
            | b"CONFIG"
            | b"MEMORY"
            | b"XINFO"
            | b"CLIENT"
            | b"ACL"
            | b"SCRIPT"
            | b"CLUSTER"
            | b"LATENCY"
            | b"SENTINEL"
            | b"GRAPH.CONFIG"
            | b"GRAPH.UDF"
    )
}

/// Objects that implement this trait define a request that can be routed by a cluster client to different nodes in the cluster.
pub trait Routable {
    /// Convenience function to return ascii uppercase version of the
    /// the first argument (i.e., the command).
    fn command(&self) -> Option<Vec<u8>> {
        let mut primary_command = self.arg_idx(0).map(|x| x.to_ascii_uppercase())?;
        if !is_container_command(&primary_command) {
            return Some(primary_command);
        }

        Some(match self.arg_idx(1) {
            Some(secondary_command) => {
                let previous_len = primary_command.len();
                primary_command.reserve(secondary_command.len() + 1);
                primary_command.extend(b" ");
                primary_command.extend(secondary_command);
                let current_len = primary_command.len();
                primary_command[previous_len + 1..current_len].make_ascii_uppercase();
                primary_command
            }
            None => primary_command,
        })
    }

    /// Returns a reference to the data for the argument at `idx`.
    fn arg_idx(&self, idx: usize) -> Option<&[u8]>;

    /// Returns index of argument that matches `candidate`, if it exists
    fn position(&self, candidate: &[u8]) -> Option<usize>;

    /// Calls `visit` with each argument from index `start` on, in order, until it
    /// returns false. Arguments that are not plain data are visited as empty slices.
    fn visit_args_from(&self, start: usize, visit: &mut dyn FnMut(&[u8]) -> bool) {
        for arg in (start..).map_while(|idx| self.arg_idx(idx)) {
            if !visit(arg) {
                break;
            }
        }
    }
}

impl Routable for Cmd {
    fn arg_idx(&self, idx: usize) -> Option<&[u8]> {
        self.arg_idx(idx)
    }

    fn position(&self, candidate: &[u8]) -> Option<usize> {
        self.args_iter().position(|a| match a {
            Arg::Simple(d) => d.eq_ignore_ascii_case(candidate),
            _ => false,
        })
    }

    fn visit_args_from(&self, start: usize, visit: &mut dyn FnMut(&[u8]) -> bool) {
        for arg in self.args_iter().skip(start) {
            let keep_going = match arg {
                Arg::Simple(data) => visit(data),
                _ => visit(&[]),
            };
            if !keep_going {
                break;
            }
        }
    }
}

impl Routable for Value {
    fn arg_idx(&self, idx: usize) -> Option<&[u8]> {
        match self {
            Value::Array(args) => match args.get(idx) {
                Some(Value::BulkString(ref data)) => Some(&data[..]),
                _ => None,
            },
            _ => None,
        }
    }

    fn position(&self, candidate: &[u8]) -> Option<usize> {
        match self {
            Value::Array(args) => args.iter().position(|a| match a {
                Value::BulkString(d) => d.eq_ignore_ascii_case(candidate),
                _ => false,
            }),
            _ => None,
        }
    }

    fn visit_args_from(&self, start: usize, visit: &mut dyn FnMut(&[u8]) -> bool) {
        if let Value::Array(args) = self {
            for arg in args.iter().skip(start) {
                let keep_going = match arg {
                    Value::BulkString(data) => visit(data),
                    _ => visit(&[]),
                };
                if !keep_going {
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Hash, Clone)]
pub(crate) struct Slot {
    pub(crate) start: u16,
    pub(crate) end: u16,
    pub(crate) master: String,
    pub(crate) replicas: Vec<String>,
}

impl Slot {
    pub fn new(s: u16, e: u16, m: String, r: Vec<String>) -> Self {
        Self {
            start: s,
            end: e,
            master: m,
            replicas: r,
        }
    }

    #[allow(dead_code)] // used in tests
    pub(crate) fn master(&self) -> &str {
        self.master.as_str()
    }

    #[allow(dead_code)] // used in tests
    pub fn replicas(&self) -> Vec<String> {
        self.replicas.clone()
    }
}

/// What type of node should a request be routed to, assuming read from replica is enabled.
#[derive(Eq, PartialEq, Clone, Copy, Debug, Hash, Display)]
pub enum SlotAddr {
    /// The request must be routed to primary node
    Master,
    /// The request may be routed to a replica node.
    /// For example, a GET command can be routed either to replica or primary.
    ReplicaOptional,
    /// The request must be routed to replica node, if one exists.
    /// For example, by user requested routing.
    ReplicaRequired,
}

/// Represents the result of checking a shard for the status of a node.
///
/// This enum indicates whether a given node is already the primary, has been promoted to a primary from a replica,
/// or is not found in the shard at all.
///
/// Variants:
/// - `AlreadyPrimary`: The specified node is already the primary for the shard, so no changes are needed.
/// - `Promoted`: The specified node was found as a replica and successfully promoted to primary.
/// - `NodeNotFound`: The specified node is neither the current primary nor a replica within the shard.
#[derive(PartialEq, Debug)]
pub(crate) enum ShardUpdateResult {
    AlreadyPrimary,
    Promoted,
    NodeNotFound,
}

const READ_LK_ERR_SHARDADDRS: &str = "Failed to acquire read lock for ShardAddrs";
const WRITE_LK_ERR_SHARDADDRS: &str = "Failed to acquire write lock for ShardAddrs";
/// This is just a simplified version of [`Slot`],
/// which stores only the master and [optional] replica
/// to avoid the need to choose a replica each time
/// a command is executed
#[derive(Debug)]
pub struct ShardAddrs {
    primary: RwLock<Arc<String>>,
    replicas: RwLock<Vec<Arc<String>>>,
}

impl PartialEq for ShardAddrs {
    fn eq(&self, other: &Self) -> bool {
        let self_primary = self.primary.read().expect(READ_LK_ERR_SHARDADDRS);
        let other_primary = other.primary.read().expect(READ_LK_ERR_SHARDADDRS);

        let self_replicas = self.replicas.read().expect(READ_LK_ERR_SHARDADDRS);
        let other_replicas = other.replicas.read().expect(READ_LK_ERR_SHARDADDRS);

        *self_primary == *other_primary && *self_replicas == *other_replicas
    }
}

impl Eq for ShardAddrs {}

impl PartialOrd for ShardAddrs {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ShardAddrs {
    fn cmp(&self, other: &Self) -> Ordering {
        let self_primary = self.primary.read().expect(READ_LK_ERR_SHARDADDRS);
        let other_primary = other.primary.read().expect(READ_LK_ERR_SHARDADDRS);

        let primary_cmp = self_primary.cmp(&other_primary);
        if primary_cmp == Ordering::Equal {
            let self_replicas = self.replicas.read().expect(READ_LK_ERR_SHARDADDRS);
            let other_replicas = other.replicas.read().expect(READ_LK_ERR_SHARDADDRS);
            return self_replicas.cmp(&other_replicas);
        }

        primary_cmp
    }
}

impl ShardAddrs {
    pub(crate) fn new(primary: Arc<String>, replicas: Vec<Arc<String>>) -> Self {
        let primary = RwLock::new(primary);
        let replicas = RwLock::new(replicas);
        Self { primary, replicas }
    }

    pub(crate) fn new_with_primary(primary: Arc<String>) -> Self {
        Self::new(primary, Vec::default())
    }

    /// Returns the address of the primary node for this shard.
    pub fn primary(&self) -> Arc<String> {
        self.primary.read().expect(READ_LK_ERR_SHARDADDRS).clone()
    }

    pub(crate) fn replicas(&self) -> std::sync::RwLockReadGuard<'_, Vec<Arc<String>>> {
        self.replicas.read().expect(READ_LK_ERR_SHARDADDRS)
    }

    /// Attempts to update the shard roles based on the provided `new_primary`.
    ///
    /// This function evaluates whether the specified `new_primary` node is already
    /// the primary, a replica that can be promoted to primary, or a node not present
    /// in the shard. It handles three scenarios:
    ///
    /// 1. **Already Primary**: If the `new_primary` is already the current primary,
    ///    the function returns `ShardUpdateResult::AlreadyPrimary` and no changes are made.
    ///
    /// 2. **Promoted**: If the `new_primary` is found in the list of replicas, it is promoted
    ///    to primary by swapping it with the current primary, and the function returns
    ///    `ShardUpdateResult::Promoted`.
    ///
    /// 3. **Node Not Found**: If the `new_primary` is neither the current primary nor a replica,
    ///    the function returns `ShardUpdateResult::NodeNotFound` to indicate that the node is
    ///    not part of the current shard.
    ///
    /// # Arguments:
    /// * `new_primary` - Representing the node to be promoted or checked.
    ///
    /// # Returns:
    /// * `ShardUpdateResult` - The result of the role update operation.
    pub(crate) fn attempt_shard_role_update(&self, new_primary: Arc<String>) -> ShardUpdateResult {
        let mut primary_lock = self.primary.write().expect(WRITE_LK_ERR_SHARDADDRS);
        let mut replicas_lock = self.replicas.write().expect(WRITE_LK_ERR_SHARDADDRS);

        // If the new primary is already the current primary, return early.
        if *primary_lock == new_primary {
            return ShardUpdateResult::AlreadyPrimary;
        }

        // If the new primary is found among replicas, swap it with the current primary.
        if let Some(replica_idx) = Self::replica_index(&replicas_lock, new_primary.clone()) {
            std::mem::swap(&mut *primary_lock, &mut replicas_lock[replica_idx]);
            return ShardUpdateResult::Promoted;
        }

        // If the new primary isn't part of the shard.
        ShardUpdateResult::NodeNotFound
    }

    fn replica_index(
        replicas: &RwLockWriteGuard<'_, Vec<Arc<String>>>,
        target_replica: Arc<String>,
    ) -> Option<usize> {
        replicas
            .iter()
            .position(|curr_replica| **curr_replica == *target_replica)
    }

    /// Removes the specified `replica_to_remove` from the shard's replica list if it exists.
    /// This method searches for the replica's index and removes it from the list. If the replica
    /// is not found, it returns an error.
    ///
    /// # Arguments
    /// * `replica_to_remove` - The address of the replica to be removed.
    ///
    /// # Returns
    /// * `RedisResult<()>` - `Ok(())` if the replica was successfully removed, or an error if the
    ///   replica was not found.
    pub(crate) fn remove_replica(&self, replica_to_remove: Arc<String>) -> RedisResult<()> {
        let mut replicas_lock = self.replicas.write().expect(WRITE_LK_ERR_SHARDADDRS);
        if let Some(index) = Self::replica_index(&replicas_lock, replica_to_remove.clone()) {
            replicas_lock.remove(index);
            Ok(())
        } else {
            Err(RedisError::from((
                ErrorKind::ClientError,
                "Couldn't remove replica",
                format!("Replica {replica_to_remove:?} not found"),
            )))
        }
    }
}

impl IntoIterator for &ShardAddrs {
    type Item = Arc<String>;
    type IntoIter = std::iter::Chain<Once<Arc<String>>, std::vec::IntoIter<Arc<String>>>;

    fn into_iter(self) -> Self::IntoIter {
        let primary = self.primary.read().expect(READ_LK_ERR_SHARDADDRS).clone();
        let replicas = self.replicas.read().expect(READ_LK_ERR_SHARDADDRS).clone();

        std::iter::once(primary).chain(replicas)
    }
}

/// Defines the slot and the [`SlotAddr`] to which
/// a command should be sent
#[derive(Eq, PartialEq, Clone, Copy, Debug, Hash)]
pub struct Route(u16, SlotAddr);

impl Route {
    /// Returns a new Route.
    pub fn new(slot: u16, slot_addr: SlotAddr) -> Self {
        Self(slot, slot_addr)
    }

    /// Returns the slot number of the route.
    pub fn slot(&self) -> u16 {
        self.0
    }

    /// Returns the slot address of the route.
    pub fn slot_addr(&self) -> SlotAddr {
        self.1
    }

    /// Returns a new Route for a random primary node
    pub fn new_random_primary() -> Self {
        Self::new(random_slot(), SlotAddr::Master)
    }
}

/// Choose a random slot from `0..SLOT_SIZE` (excluding)
fn random_slot() -> u16 {
    let mut rng = rand::rng();
    rng.random_range(0..crate::cluster_topology::SLOT_SIZE)
}

#[cfg(test)]
mod tests_routing {
    use super::{
        command_for_multi_slot_indices, AggregateOp, ArrayAggregateOp, LogicalAggregateOp,
        MultiSlotArgPattern, MultipleNodeRoutingInfo, ResponsePolicy, Route, RoutingInfo,
        ShardAddrs, SingleNodeRoutingInfo, SlotAddr,
    };
    use crate::cluster_routing::{
        is_graph_write, is_readonly, is_readonly_cmd, is_resend_unsafe, is_resend_unsafe_cmd,
        Routable, ShardUpdateResult,
    };
    use crate::{cluster_topology::slot, cmd, parser::parse_redis_value, Cmd, Value};
    use core::panic;
    use std::sync::{Arc, RwLock};

    /// `BLOB.RDMA_GET <key> <rkey> <remote-address> <length>`, the read half of an RDMA
    /// transfer.
    fn rdma_get(key: &str) -> crate::Cmd {
        let mut command = cmd("BLOB.RDMA_GET");
        command
            .arg(key)
            .arg("439041101") // rkey
            .arg("140229324210176") // remote-address
            .arg("262144"); // window length
        command
    }

    /// `BLOB.RDMA_SET <key> <total-length> <rkey> <remote-address> <length>`, the write half.
    fn rdma_set(key: &str) -> crate::Cmd {
        let mut command = cmd("BLOB.RDMA_SET");
        command
            .arg(key)
            .arg("262144") // payload length
            .arg("439041101") // rkey
            .arg("140229324210176") // remote-address
            .arg("262144"); // window length
        command
    }

    /// `BLOB.RDMA_SET <key> <total-length> CRC <crc32c> <rkey> <remote-address> <length>`,
    /// the write half with a checksum for the server to verify.
    fn rdma_set_with_crc(key: &str) -> crate::Cmd {
        let mut command = cmd("BLOB.RDMA_SET");
        command
            .arg(key)
            .arg("262144") // payload length
            .arg("CRC")
            .arg("3632233996") // crc32c
            .arg("439041101") // rkey
            .arg("140229324210176") // remote-address
            .arg("262144"); // window length
        command
    }

    fn rdma_cmd(name: &str, key: &str) -> crate::Cmd {
        match name {
            "BLOB.RDMA_GET" => rdma_get(key),
            "BLOB.RDMA_SET" => rdma_set(key),
            "BLOB.RDMA_SET CRC" => rdma_set_with_crc(key),
            other => panic!("not a RDMA transfer command: {other}"),
        }
    }

    fn slot_of(routable: &impl Routable) -> u16 {
        match RoutingInfo::for_routable(routable) {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                route.slot()
            }
            other => panic!("expected a single specific node, got {other:?}"),
        }
    }

    fn slot_addr_of(routable: &impl Routable) -> SlotAddr {
        match RoutingInfo::for_routable(routable) {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                route.slot_addr()
            }
            other => panic!("expected a single specific node, got {other:?}"),
        }
    }

    #[test]
    fn allows_partial_results_only_with_a_per_node_response_policy() {
        use MultipleNodeRoutingInfo::{AllMasters, AllNodes};
        assert!(AllMasters.allows_partial_results(Some(ResponsePolicy::Special)));
        assert!(AllNodes.allows_partial_results(None));
        assert!(!AllNodes.allows_partial_results(Some(ResponsePolicy::AllSucceeded)));
    }

    #[test]
    fn test_routing_info_rdma_routes_by_its_key() {
        let mut plain = cmd("GET");
        plain.arg("foo");
        let expected = slot_of(&plain);

        for name in ["BLOB.RDMA_GET", "BLOB.RDMA_SET", "BLOB.RDMA_SET CRC"] {
            assert_eq!(
                slot_of(&rdma_cmd(name, "foo")),
                expected,
                "{name} should hash the same key as GET"
            );
        }
    }

    #[test]
    fn test_routing_info_rdma_reads_are_pinned_to_the_primary() {
        // Unlike a plain GET: the large-object module does not replicate its
        // objects yet, so only the primary can answer an RDMA read.
        let mut plain_get = cmd("GET");
        plain_get.arg("foo");
        assert_eq!(slot_addr_of(&plain_get), SlotAddr::ReplicaOptional);

        assert_eq!(slot_addr_of(&rdma_get("foo")), SlotAddr::Master);
        assert_eq!(slot_addr_of(&rdma_set("foo")), SlotAddr::Master);
        assert_eq!(slot_addr_of(&rdma_set_with_crc("foo")), SlotAddr::Master);
    }

    #[test]
    fn test_routing_info_key_scans_are_pinned_to_the_primary() {
        for name in ["HSCAN", "SSCAN", "ZSCAN"] {
            let mut scan = cmd(name);
            scan.arg("foo").arg("0");
            assert_routes_to_primary_of_key(&scan, "foo");
        }
        let mut read = cmd("HGET");
        read.arg("foo").arg("field");
        assert_eq!(slot_addr_of(&read), SlotAddr::ReplicaOptional);
    }
    #[test]
    fn test_rdma_transfers_do_not_fall_back_to_a_random_node() {
        // A random node may be a READONLY replica, which would answer an RDMA read
        // itself instead of replying MOVED.
        assert!(RoutingInfo::is_key_routing_command(b"GET"));
        assert!(!RoutingInfo::is_key_routing_command(b"BLOB.RDMA_GET"));
        assert!(!RoutingInfo::is_key_routing_command(b"BLOB.RDMA_SET"));
    }

    #[test]
    fn test_slot_argument_routes_only_to_an_existing_slot() {
        let route =
            |slot: &str| RoutingInfo::for_routable(cmd("CLUSTER").arg("COUNTKEYSINSLOT").arg(slot));
        assert_eq!(
            route("16383"),
            Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(Route::new(16383, SlotAddr::Master))
            ))
        );
        assert_eq!(route("16384"), None);
    }

    #[test]
    fn test_routing_info_mixed_capatalization() {
        let mut upper = cmd("XREAD");
        upper.arg("STREAMS").arg("foo").arg(0);

        let mut lower = cmd("xread");
        lower.arg("streams").arg("foo").arg(0);

        assert_eq!(
            RoutingInfo::for_routable(&upper).unwrap(),
            RoutingInfo::for_routable(&lower).unwrap()
        );

        let mut mixed = cmd("xReAd");
        mixed.arg("StReAmS").arg("foo").arg(0);

        assert_eq!(
            RoutingInfo::for_routable(&lower).unwrap(),
            RoutingInfo::for_routable(&mixed).unwrap()
        );
    }

    #[test]
    fn test_routing_info() {
        let mut test_cmds = vec![];

        // RoutingInfo::AllMasters
        let mut test_cmd = cmd("FLUSHALL");
        test_cmd.arg("");
        test_cmds.push(test_cmd);

        // RoutingInfo::AllNodes
        test_cmd = cmd("ECHO");
        test_cmd.arg("");
        test_cmds.push(test_cmd);

        // Routing key is 2nd arg ("42")
        test_cmd = cmd("SET");
        test_cmd.arg("42");
        test_cmds.push(test_cmd);

        // Routing key is 3rd arg ("FOOBAR")
        test_cmd = cmd("XINFO");
        test_cmd.arg("GROUPS").arg("FOOBAR");
        test_cmds.push(test_cmd);

        // Routing key is 3rd or 4th arg (3rd = "0" == RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
        test_cmd = cmd("EVAL");
        test_cmd.arg("FOO").arg("0").arg("BAR");
        test_cmds.push(test_cmd);

        // Routing key is 3rd or 4th arg (3rd != "0" == RoutingInfo::Slot)
        test_cmd = cmd("EVAL");
        test_cmd.arg("FOO").arg("4").arg("BAR");
        test_cmds.push(test_cmd);

        // Routing key position is variable, 3rd arg
        test_cmd = cmd("XREAD");
        test_cmd.arg("STREAMS").arg("4");
        test_cmds.push(test_cmd);

        // Routing key position is variable, 4th arg
        test_cmd = cmd("XREAD");
        test_cmd.arg("FOO").arg("STREAMS").arg("4");
        test_cmds.push(test_cmd);

        for cmd in test_cmds {
            let value = parse_redis_value(&cmd.get_packed_command()).unwrap();
            assert_eq!(
                RoutingInfo::for_routable(&value).unwrap(),
                RoutingInfo::for_routable(&cmd).unwrap(),
            );
        }

        // Assert expected RoutingInfo explicitly:

        for cmd in [cmd("FLUSHALL"), cmd("FLUSHDB"), cmd("PING")] {
            assert_eq!(
                RoutingInfo::for_routable(&cmd),
                Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::AllSucceeded)
                )))
            );
        }

        assert_eq!(
            RoutingInfo::for_routable(&cmd("DBSIZE")),
            Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllMasters,
                Some(ResponsePolicy::Aggregate(AggregateOp::Sum))
            )))
        );

        assert_eq!(
            RoutingInfo::for_routable(&cmd("SCRIPT KILL")),
            Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::OneSucceeded)
            )))
        );

        assert_eq!(
            RoutingInfo::for_routable(&cmd("INFO")),
            Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllMasters,
                Some(ResponsePolicy::Special)
            )))
        );

        assert_eq!(
            RoutingInfo::for_routable(&cmd("KEYS")),
            Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllMasters,
                Some(ResponsePolicy::CombineArrays)
            )))
        );

        for cmd in [
            cmd("SCAN"),
            cmd("SHUTDOWN"),
            cmd("SLAVEOF"),
            cmd("REPLICAOF"),
        ] {
            assert_eq!(
                RoutingInfo::for_routable(&cmd),
                None,
                "{}",
                std::str::from_utf8(cmd.arg_idx(0).unwrap()).unwrap()
            );
        }

        for cmd in [
            cmd("EVAL").arg(r#"redis.call("PING");"#).arg(0),
            cmd("EVALSHA").arg(r#"redis.call("PING");"#).arg(0),
        ] {
            assert_eq!(
                RoutingInfo::for_routable(cmd),
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
            );
        }

        // While FCALL with N keys is expected to be routed to a specific node
        assert_eq!(
            RoutingInfo::for_routable(cmd("FCALL").arg("foo").arg(1).arg("mykey")),
            Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(Route::new(slot(b"mykey"), SlotAddr::Master))
            ))
        );

        for (cmd, expected) in [
            (
                cmd("EVAL")
                    .arg(r#"redis.call("GET, KEYS[1]");"#)
                    .arg(1)
                    .arg("foo"),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(slot(b"foo"), SlotAddr::Master)),
                )),
            ),
            (
                cmd("XGROUP")
                    .arg("CREATE")
                    .arg("mystream")
                    .arg("workers")
                    .arg("$")
                    .arg("MKSTREAM"),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot(b"mystream"),
                        SlotAddr::Master,
                    )),
                )),
            ),
            (
                cmd("XINFO").arg("GROUPS").arg("foo"),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot(b"foo"),
                        SlotAddr::ReplicaOptional,
                    )),
                )),
            ),
            (
                cmd("XREADGROUP")
                    .arg("GROUP")
                    .arg("wkrs")
                    .arg("consmrs")
                    .arg("STREAMS")
                    .arg("mystream"),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot(b"mystream"),
                        SlotAddr::Master,
                    )),
                )),
            ),
            (
                cmd("XREAD")
                    .arg("COUNT")
                    .arg("2")
                    .arg("STREAMS")
                    .arg("mystream")
                    .arg("writers")
                    .arg("0-0")
                    .arg("0-0"),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot(b"mystream"),
                        SlotAddr::ReplicaOptional,
                    )),
                )),
            ),
        ] {
            assert_eq!(
                RoutingInfo::for_routable(cmd),
                expected,
                "{}",
                std::str::from_utf8(cmd.arg_idx(0).unwrap()).unwrap()
            );
        }
    }

    #[test]
    fn test_slot_for_packed_cmd() {
        assert!(matches!(RoutingInfo::for_routable(&parse_redis_value(&[
                42, 50, 13, 10, 36, 54, 13, 10, 69, 88, 73, 83, 84, 83, 13, 10, 36, 49, 54, 13, 10,
                244, 93, 23, 40, 126, 127, 253, 33, 89, 47, 185, 204, 171, 249, 96, 139, 13, 10
            ]).unwrap()), Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route(slot, SlotAddr::ReplicaOptional)))) if slot == 964));

        assert!(matches!(RoutingInfo::for_routable(&parse_redis_value(&[
                42, 54, 13, 10, 36, 51, 13, 10, 83, 69, 84, 13, 10, 36, 49, 54, 13, 10, 36, 241,
                197, 111, 180, 254, 5, 175, 143, 146, 171, 39, 172, 23, 164, 145, 13, 10, 36, 52,
                13, 10, 116, 114, 117, 101, 13, 10, 36, 50, 13, 10, 78, 88, 13, 10, 36, 50, 13, 10,
                80, 88, 13, 10, 36, 55, 13, 10, 49, 56, 48, 48, 48, 48, 48, 13, 10
            ]).unwrap()), Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route(slot, SlotAddr::Master)))) if slot == 8352));

        assert!(matches!(RoutingInfo::for_routable(&parse_redis_value(&[
                42, 54, 13, 10, 36, 51, 13, 10, 83, 69, 84, 13, 10, 36, 49, 54, 13, 10, 169, 233,
                247, 59, 50, 247, 100, 232, 123, 140, 2, 101, 125, 221, 66, 170, 13, 10, 36, 52,
                13, 10, 116, 114, 117, 101, 13, 10, 36, 50, 13, 10, 78, 88, 13, 10, 36, 50, 13, 10,
                80, 88, 13, 10, 36, 55, 13, 10, 49, 56, 48, 48, 48, 48, 48, 13, 10
            ]).unwrap()), Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route(slot, SlotAddr::Master)))) if slot == 5210));
    }

    #[test]
    fn test_multi_shard_keys_only() {
        let mut cmd = cmd("DEL");
        cmd.arg("foo").arg("bar").arg("baz").arg("{bar}vaz");
        let routing = RoutingInfo::for_routable(&cmd);
        let mut expected = std::collections::HashMap::new();
        expected.insert(Route(4813, SlotAddr::Master), vec![2]);
        expected.insert(Route(5061, SlotAddr::Master), vec![1, 3]);
        expected.insert(Route(12182, SlotAddr::Master), vec![0]);

        assert!(
            matches!(routing.clone(), Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((vec, args_pattern)), Some(ResponsePolicy::Aggregate(AggregateOp::Sum))))) if {
                let routes = vec.clone().into_iter().collect();
                expected == routes && args_pattern == MultiSlotArgPattern::KeysOnly
            }),
            "expected={expected:?}\nrouting={routing:?}"
        );

        let mut cmd = crate::cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz").arg("{bar}vaz");
        let routing = RoutingInfo::for_routable(&cmd);
        let mut expected = std::collections::HashMap::new();
        expected.insert(Route(4813, SlotAddr::ReplicaOptional), vec![2]);
        expected.insert(Route(5061, SlotAddr::ReplicaOptional), vec![1, 3]);
        expected.insert(Route(12182, SlotAddr::ReplicaOptional), vec![0]);

        assert!(
            matches!(routing.clone(), Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((vec, args_pattern)), Some(ResponsePolicy::CombineArrays)))) if {
                let routes = vec.clone().into_iter().collect();
                expected == routes && args_pattern == MultiSlotArgPattern::KeysOnly
            }),
            "expected={expected:?}\nrouting={routing:?}"
        );
    }

    #[test]
    fn test_multi_shard_key_value_pairs() {
        let mut cmd = cmd("MSET");
        cmd.arg("foo") // key slot 12182
            .arg("bar") // value
            .arg("foo2") // key slot 1044
            .arg("bar2") // value
            .arg("{foo}foo3") // key slot 12182
            .arg("bar3"); // value
        let routing = RoutingInfo::for_routable(&cmd);
        let mut expected = std::collections::HashMap::new();
        expected.insert(Route(1044, SlotAddr::Master), vec![2, 3]);
        expected.insert(Route(12182, SlotAddr::Master), vec![0, 1, 4, 5]);

        assert!(
            matches!(routing.clone(), Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((vec, args_pattern)), Some(ResponsePolicy::AllSucceeded)))) if {
                let routes = vec.clone().into_iter().collect();
                expected == routes && args_pattern == MultiSlotArgPattern::KeyValuePairs
            }),
            "expected={expected:?}\nrouting={routing:?}"
        );
    }

    #[test]
    fn test_multi_shard_keys_and_path() {
        let mut cmd = cmd("JSON.MGET");
        cmd.arg("foo") // key slot 12182
            .arg("bar") // key slot 5061
            .arg("baz") // key slot 4813
            .arg("{bar}vaz") // key slot 5061
            .arg("$.f.a"); // path
        let routing = RoutingInfo::for_routable(&cmd);
        let mut expected = std::collections::HashMap::new();
        expected.insert(Route(4813, SlotAddr::ReplicaOptional), vec![2, 4]);
        expected.insert(Route(5061, SlotAddr::ReplicaOptional), vec![1, 3, 4]);
        expected.insert(Route(12182, SlotAddr::ReplicaOptional), vec![0, 4]);

        assert!(
            matches!(routing.clone(), Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((vec, args_pattern)), Some(ResponsePolicy::CombineArrays)))) if {
                let routes = vec.clone().into_iter().collect();
                expected == routes && args_pattern == MultiSlotArgPattern::KeysAndLastArg
            }),
            "expected={expected:?}\nrouting={routing:?}"
        );
    }

    #[test]
    fn test_multi_shard_key_with_two_arg_triples() {
        let mut cmd = cmd("JSON.MSET");
        cmd.arg("foo") // key slot 12182
            .arg("$.a") // path
            .arg("bar") // value
            .arg("foo2") // key slot 1044
            .arg("$.f.a") // path
            .arg("bar2") // value
            .arg("{foo}foo3") // key slot 12182
            .arg("$.f.a") // path
            .arg("bar3"); // value
        let routing = RoutingInfo::for_routable(&cmd);
        let mut expected = std::collections::HashMap::new();
        expected.insert(Route(1044, SlotAddr::Master), vec![3, 4, 5]);
        expected.insert(Route(12182, SlotAddr::Master), vec![0, 1, 2, 6, 7, 8]);

        assert!(
            matches!(routing.clone(), Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((vec, args_pattern)), Some(ResponsePolicy::AllSucceeded)))) if {
                let routes = vec.clone().into_iter().collect();
                expected == routes && args_pattern == MultiSlotArgPattern::KeyWithTwoArgTriples
            }),
            "expected={expected:?}\nrouting={routing:?}"
        );
    }

    #[test]
    fn test_command_creation_for_multi_shard() {
        let mut original_cmd = cmd("DEL");
        original_cmd
            .arg("foo")
            .arg("bar")
            .arg("baz")
            .arg("{bar}vaz");
        let routing = RoutingInfo::for_routable(&original_cmd);
        let expected = [vec![0], vec![1, 3], vec![2]];

        let mut indices: Vec<_> = match routing {
            Some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::MultiSlot((vec, MultiSlotArgPattern::KeysOnly)),
                _,
            ))) => vec.into_iter().map(|(_, indices)| indices).collect(),
            _ => panic!("unexpected routing: {routing:?}"),
        };
        indices.sort_by(|prev, next| prev.iter().next().unwrap().cmp(next.iter().next().unwrap())); // sorting because the `for_routable` doesn't return values in a consistent order between runs.

        for (index, indices) in indices.into_iter().enumerate() {
            let cmd = command_for_multi_slot_indices(&original_cmd, indices.iter());
            let expected_indices = &expected[index];
            assert_eq!(original_cmd.arg_idx(0), cmd.arg_idx(0));
            for (index, target_index) in expected_indices.iter().enumerate() {
                let target_index = target_index + 1;
                assert_eq!(original_cmd.arg_idx(target_index), cmd.arg_idx(index + 1));
            }
        }
    }

    #[test]
    fn test_combine_multi_shard_to_single_node_when_all_keys_are_in_same_slot() {
        let mut cmd = cmd("DEL");
        cmd.arg("foo").arg("{foo}bar").arg("{foo}baz");
        let routing = RoutingInfo::for_routable(&cmd);

        assert!(
            matches!(
                routing,
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route(12182, SlotAddr::Master))
                ))
            ),
            "{routing:?}"
        );
    }

    #[test]
    fn test_combining_results_into_single_array_only_keys() {
        // For example, `MGET foo bar baz {baz}baz2 {bar}bar2 {foo}foo2`
        let res1 = Value::Array(vec![Value::Nil, Value::Okay]);
        let res2 = Value::Array(vec![
            Value::BulkString("1".as_bytes().to_vec().into()),
            Value::BulkString("4".as_bytes().to_vec().into()),
        ]);
        let res3 = Value::Array(vec![Value::SimpleString("2".to_string()), Value::Int(3)]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2, res3],
            &[
                (Route(4813, SlotAddr::Master), vec![2, 3]),
                (Route(5061, SlotAddr::Master), vec![1, 4]),
                (Route(12182, SlotAddr::Master), vec![0, 5]),
            ],
            &MultiSlotArgPattern::KeysOnly,
        );

        assert_eq!(
            results.unwrap(),
            Value::Array(vec![
                Value::SimpleString("2".to_string()),
                Value::BulkString("1".as_bytes().to_vec().into()),
                Value::Nil,
                Value::Okay,
                Value::BulkString("4".as_bytes().to_vec().into()),
                Value::Int(3),
            ])
        );
    }

    #[test]
    fn test_combining_results_into_single_array_key_value_paires() {
        // For example, `MSET foo bar foo2 bar2 {foo}foo3 bar3`
        let res1 = Value::Array(vec![Value::Okay]);
        let res2 = Value::Array(vec![
            Value::BulkString("1".as_bytes().to_vec().into()),
            Value::Nil,
        ]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(1044, SlotAddr::Master), vec![2, 3]),
                (Route(12182, SlotAddr::Master), vec![0, 1, 4, 5]),
            ],
            &MultiSlotArgPattern::KeyValuePairs,
        );

        assert_eq!(
            results.unwrap(),
            Value::Array(vec![
                Value::BulkString("1".as_bytes().to_vec().into()),
                Value::Okay,
                Value::Nil
            ])
        );
    }

    #[test]
    fn test_combining_results_into_single_array_keys_and_path() {
        // For example, `JSON.MGET foo bar {foo}foo2 $.a`
        let res1 = Value::Array(vec![Value::Okay]);
        let res2 = Value::Array(vec![
            Value::BulkString("1".as_bytes().to_vec().into()),
            Value::Nil,
        ]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(5061, SlotAddr::Master), vec![2, 3]),
                (Route(12182, SlotAddr::Master), vec![0, 1, 3]),
            ],
            &MultiSlotArgPattern::KeysAndLastArg,
        );

        assert_eq!(
            results.unwrap(),
            Value::Array(vec![
                Value::BulkString("1".as_bytes().to_vec().into()),
                Value::Nil,
                Value::Okay,
            ])
        );
    }

    #[test]
    fn test_combining_results_into_single_array_key_with_two_arg_triples() {
        // For example, `JSON.MSET foo $.a bar foo2 $.f.a bar2 {foo}foo3 $.f bar3`
        let res1 = Value::Array(vec![Value::Okay]);
        let res2 = Value::Array(vec![
            Value::BulkString("1".as_bytes().to_vec().into()),
            Value::Nil,
        ]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(5061, SlotAddr::Master), vec![3, 4, 5]),
                (Route(12182, SlotAddr::Master), vec![0, 1, 2, 6, 7, 8]),
            ],
            &MultiSlotArgPattern::KeyWithTwoArgTriples,
        );

        assert_eq!(
            results.unwrap(),
            Value::Array(vec![
                Value::BulkString("1".as_bytes().to_vec().into()),
                Value::Okay,
                Value::Nil
            ])
        );
    }

    #[test]
    fn test_combining_results_into_single_array_missing_shard_result() {
        // For example, `MGET k1 k2` where only one shard's result is received
        let res1 = Value::Array(vec![Value::Nil]);
        let results = super::combine_and_sort_array_results(
            vec![res1],
            &[
                (Route(5061, SlotAddr::Master), vec![0]),
                (Route(12182, SlotAddr::Master), vec![1]),
            ],
            &MultiSlotArgPattern::KeysOnly,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ClientError);
        assert_eq!(err.detail(), Some("Expected: 2, Found: 1"));
    }

    #[test]
    fn test_combining_results_into_single_array_shard_with_too_few_results() {
        // For example, `MGET k1 k2 k3 k4` where the second slot's shard returns one value
        let res1 = Value::Array(vec![Value::Nil, Value::Nil]);
        let res2 = Value::Array(vec![Value::Nil]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(5061, SlotAddr::Master), vec![0, 1]),
                (Route(12182, SlotAddr::Master), vec![2, 3]),
            ],
            &MultiSlotArgPattern::KeysOnly,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_combining_results_into_single_array_shard_with_too_many_results() {
        // For example, `MGET k1 k2 k3` where the second slot's shard returns two values
        let res1 = Value::Array(vec![Value::Nil, Value::Nil]);
        let res2 = Value::Array(vec![Value::Nil, Value::Nil]);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(5061, SlotAddr::Master), vec![0, 1]),
                (Route(12182, SlotAddr::Master), vec![2]),
            ],
            &MultiSlotArgPattern::KeysOnly,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_combining_results_into_single_array_shard_with_non_array_result() {
        // For example, `MGET k1 k2` where the second slot's shard returns an integer
        let res1 = Value::Array(vec![Value::Nil]);
        let res2 = Value::Int(1);
        let results = super::combine_and_sort_array_results(
            vec![res1, res2],
            &[
                (Route(5061, SlotAddr::Master), vec![0]),
                (Route(12182, SlotAddr::Master), vec![1]),
            ],
            &MultiSlotArgPattern::KeysOnly,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_logical_aggregate() {
        // For example, `SCRIPT EXISTS sha1 sha2` where the second script is missing from the first shard
        let results = super::logical_aggregate(
            vec![
                Value::Array(vec![Value::Int(1), Value::Int(0)]),
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
            ],
            LogicalAggregateOp::And,
        )
        .unwrap();

        assert_eq!(results, Value::Array(vec![Value::Int(1), Value::Int(0)]));
    }

    #[test]
    fn test_logical_aggregate_shards_with_mismatched_response_lengths() {
        // For example, `SCRIPT EXISTS sha1` where the second shard returns two values
        let results = super::logical_aggregate(
            vec![
                Value::Array(vec![Value::Int(1)]),
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
            ],
            LogicalAggregateOp::And,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_logical_aggregate_shards_with_empty_first_response() {
        // For example, `SCRIPT EXISTS sha1` where the first shard returns no values
        let results = super::logical_aggregate(
            vec![Value::Array(vec![]), Value::Array(vec![Value::Int(1)])],
            LogicalAggregateOp::And,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_aggregate_array() {
        // For example, `WAITAOF 1 1 0` where the second shard has fewer local and replica fsyncs
        let results = super::aggregate_array(
            vec![
                Value::Array(vec![Value::Int(1), Value::Int(2)]),
                Value::Array(vec![Value::Int(0), Value::Int(1)]),
            ],
            ArrayAggregateOp::Min,
        )
        .unwrap();

        assert_eq!(results, Value::Array(vec![Value::Int(0), Value::Int(1)]));
    }

    #[test]
    fn test_aggregate_array_shards_with_mismatched_response_lengths() {
        // For example, `WAITAOF 1 1 0` where the second shard returns three values
        let results = super::aggregate_array(
            vec![
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
                Value::Array(vec![Value::Int(1), Value::Int(1), Value::Int(1)]),
            ],
            ArrayAggregateOp::Min,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    #[test]
    fn test_aggregate_array_shards_with_empty_first_response() {
        // For example, `WAITAOF 1 1 0` where the first shard returns no values
        let results = super::aggregate_array(
            vec![
                Value::Array(vec![]),
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
            ],
            ArrayAggregateOp::Min,
        );

        let err = results.unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError);
    }

    // TODO #7689: Add a case with a channel repeated within one node's reply.
    #[test]
    fn test_combine_map_results() {
        let input = vec![];
        let result = super::combine_map_results(input).unwrap();
        assert_eq!(result, Value::Map(vec![]));

        let input = vec![
            Value::Array(vec![
                Value::BulkString(b"key1".to_vec().into()),
                Value::Int(5),
                Value::BulkString(b"key2".to_vec().into()),
                Value::Int(10),
            ]),
            Value::Array(vec![
                Value::BulkString(b"key1".to_vec().into()),
                Value::Int(3),
                Value::BulkString(b"key3".to_vec().into()),
                Value::Int(15),
            ]),
        ];
        let result = super::combine_map_results(input).unwrap();
        let mut expected = vec![
            (Value::BulkString(b"key1".to_vec().into()), Value::Int(8)),
            (Value::BulkString(b"key2".to_vec().into()), Value::Int(10)),
            (Value::BulkString(b"key3".to_vec().into()), Value::Int(15)),
        ];
        expected.sort_unstable_by(|a, b| match (&a.0, &b.0) {
            (Value::BulkString(a_bytes), Value::BulkString(b_bytes)) => a_bytes.cmp(b_bytes),
            _ => std::cmp::Ordering::Equal,
        });
        let mut result_vec = match result {
            Value::Map(v) => v,
            _ => panic!("Expected Map"),
        };
        result_vec.sort_unstable_by(|a, b| match (&a.0, &b.0) {
            (Value::BulkString(a_bytes), Value::BulkString(b_bytes)) => a_bytes.cmp(b_bytes),
            _ => std::cmp::Ordering::Equal,
        });
        assert_eq!(result_vec, expected);

        let input = vec![Value::Int(5)];
        let result = super::combine_map_results(input);
        assert!(result.is_err());
    }

    fn create_shard_addrs(primary: &str, replicas: Vec<&str>) -> ShardAddrs {
        ShardAddrs {
            primary: RwLock::new(Arc::new(primary.to_string())),
            replicas: RwLock::new(
                replicas
                    .into_iter()
                    .map(|r| Arc::new(r.to_string()))
                    .collect(),
            ),
        }
    }

    #[test]
    fn test_attempt_shard_role_update_already_primary() {
        let shard_addrs = create_shard_addrs("node1:6379", vec!["node2:6379", "node3:6379"]);
        let result = shard_addrs.attempt_shard_role_update(Arc::new("node1:6379".to_string()));
        assert_eq!(result, ShardUpdateResult::AlreadyPrimary);
    }

    #[test]
    fn test_attempt_shard_role_update_promoted() {
        let shard_addrs = create_shard_addrs("node1:6379", vec!["node2:6379", "node3:6379"]);
        let result = shard_addrs.attempt_shard_role_update(Arc::new("node2:6379".to_string()));
        assert_eq!(result, ShardUpdateResult::Promoted);

        let primary = shard_addrs.primary.read().unwrap().clone();
        assert_eq!(primary.as_str(), "node2:6379");

        let replicas = shard_addrs.replicas.read().unwrap();
        assert_eq!(replicas.len(), 2);
        assert!(replicas.iter().any(|r| r.as_str() == "node1:6379"));
    }

    #[test]
    fn test_attempt_shard_role_update_node_not_found() {
        let shard_addrs = create_shard_addrs("node1:6379", vec!["node2:6379", "node3:6379"]);
        let result = shard_addrs.attempt_shard_role_update(Arc::new("node4:6379".to_string()));
        assert_eq!(result, ShardUpdateResult::NodeNotFound);
    }

    #[test]
    fn test_client_list_routing() {
        let mut cmd = cmd("CLIENT");
        cmd.arg("LIST");
        let routing = RoutingInfo::for_routable(&cmd);
        assert_eq!(
            routing,
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),
            "CLIENT LIST should be routed to a random node"
        );
    }

    #[test]
    fn test_keyless_subcommand_routing() {
        let random = RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random);
        let all_nodes = RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::AllNodes,
            Some(ResponsePolicy::AllSucceeded),
        ));
        let all_primaries = RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::AllMasters,
            Some(ResponsePolicy::CombineArrays),
        ));
        let slot_owner = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
            42,
            SlotAddr::Master,
        )));

        for (command, expected) in [
            (cmd("CLUSTER").arg("MYID"), &random),
            (cmd("CLUSTER").arg("ADDSLOTSRANGE").arg(0).arg(42), &random),
            (cmd("CLUSTER").arg("NEWSUBCOMMAND"), &random),
            (cmd("FUNCTION").arg("DUMP"), &random),
            (cmd("SCRIPT").arg("DEBUG").arg("YES"), &random),
            (cmd("SCRIPT").arg("DEBUG").arg("SYNC"), &random),
            (cmd("script").arg("debug").arg("No"), &all_nodes),
            (cmd("XGROUP").arg("HELP"), &random),
            (cmd("ACL").arg("LOAD"), &all_nodes),
            (cmd("CLIENT").arg("CACHING").arg("YES"), &all_nodes),
            (cmd("CLIENT").arg("CAPA").arg("redirect"), &all_nodes),
            (cmd("CLIENT").arg("IMPORT-SOURCE").arg("ON"), &all_nodes),
            (cmd("CLIENT").arg("NO-EVICT").arg("ON"), &all_nodes),
            (cmd("CLIENT").arg("NO-TOUCH").arg("ON"), &all_nodes),
            (cmd("CLIENT").arg("TRACKING").arg("ON"), &all_nodes),
            (
                cmd("CLUSTER")
                    .arg("SLOT-STATS")
                    .arg("SLOTSRANGE")
                    .arg(0)
                    .arg(42),
                &all_primaries,
            ),
            (cmd("CLUSTER").arg("FLUSHSLOT").arg(42), &slot_owner),
        ] {
            assert_eq!(
                RoutingInfo::for_routable(command).as_ref(),
                Some(expected),
                "{command:?}"
            );
            assert_eq!(RoutingInfo::key_for_command(command), None, "{command:?}");
        }
    }

    /// Builds a command from space-separated words, e.g. `graph("GRAPH.UDF LOAD lib code")`.
    fn graph(words: &str) -> Cmd {
        let mut words = words.split(' ');
        let mut command = cmd(words.next().unwrap());
        for word in words {
            command.arg(word);
        }
        command
    }

    #[test]
    fn test_graph_two_word_command_names() {
        for (command, name) in [
            ("GRAPH.UDF LOAD lib code", "GRAPH.UDF LOAD"),
            ("graph.udf list", "GRAPH.UDF LIST"),
            ("GRAPH.CONFIG SET TIMEOUT_DEFAULT 0", "GRAPH.CONFIG SET"),
            ("Graph.Config get TIMEOUT", "GRAPH.CONFIG GET"),
            // Other graph commands keep a one-word name: their argument 1 is a key.
            ("GRAPH.QUERY udf RETURN 1", "GRAPH.QUERY"),
            ("GRAPH.CONSTRAINT CREATE g", "GRAPH.CONSTRAINT"),
            ("GRAPH.UDF", "GRAPH.UDF"),
        ] {
            assert_eq!(
                Routable::command(&graph(command)).unwrap(),
                name.as_bytes(),
                "{command}"
            );
        }
    }

    #[test]
    fn test_graph_key_commands_route_by_their_key() {
        // (command, key, routes by the read setting)
        for (command, key, readonly) in [
            ("GRAPH.QUERY g MATCH (n) RETURN n", "g", false),
            ("GRAPH.RO_QUERY g MATCH (n) RETURN n", "g", true),
            ("graph.ro_query g MATCH (n) RETURN n", "g", true),
            ("GRAPH.DELETE g", "g", false),
            ("GRAPH.EXPLAIN g MATCH (n) RETURN n", "g", false),
            ("GRAPH.PROFILE g MATCH (n) RETURN n", "g", false),
            ("GRAPH.COPY {g}src {g}dst", "{g}src", false),
            // The key is argument 2: argument 1 is a subcommand.
            (
                "GRAPH.CONSTRAINT CREATE g UNIQUE NODE P PROPERTIES 1 v",
                "g",
                false,
            ),
            (
                "GRAPH.CONSTRAINT DROP g UNIQUE NODE P PROPERTIES 1 v",
                "g",
                false,
            ),
            ("GRAPH.MEMORY USAGE g", "g", false),
        ] {
            let routable = graph(command);
            let expected = Route::new(
                crate::cluster_topology::get_slot(key.as_bytes()),
                if readonly {
                    SlotAddr::ReplicaOptional
                } else {
                    SlotAddr::Master
                },
            );
            assert_eq!(
                RoutingInfo::for_routable(&routable),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(expected)
                )),
                "{command}"
            );
            assert_eq!(
                RoutingInfo::key_for_command(&routable),
                Some(key.as_bytes()),
                "{command}"
            );
            assert!(
                RoutingInfo::is_key_routing_command(&Routable::command(&routable).unwrap()),
                "{command}"
            );
        }
    }

    #[test]
    fn test_graph_keyless_commands_routing() {
        for (command, expected) in [
            (
                "GRAPH.LIST",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::CombineArrays),
                )),
            ),
            (
                "GRAPH.UDF LOAD lib code",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            ),
            (
                "graph.udf load REPLACE lib code",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            ),
            (
                "GRAPH.UDF DELETE lib",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            ),
            (
                "GRAPH.UDF FLUSH",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            ),
            (
                "GRAPH.UDF LIST",
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::RandomPrimary),
            ),
            (
                "GRAPH.CONFIG GET TIMEOUT",
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random),
            ),
            (
                "GRAPH.CONFIG SET TIMEOUT_DEFAULT 0",
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            ),
        ] {
            let routable = graph(command);
            assert_eq!(
                RoutingInfo::for_routable(&routable),
                Some(expected),
                "{command}"
            );
            assert_eq!(RoutingInfo::key_for_command(&routable), None, "{command}");
            assert!(
                !RoutingInfo::is_key_routing_command(&Routable::command(&routable).unwrap()),
                "{command}"
            );
        }
    }

    #[test]
    fn test_is_graph_write() {
        for name in [
            "GRAPH.QUERY",
            "GRAPH.DELETE",
            "GRAPH.COPY",
            "GRAPH.CONSTRAINT",
            "GRAPH.UDF LOAD",
            "GRAPH.UDF DELETE",
            "GRAPH.UDF FLUSH",
            "GRAPH.CONFIG SET",
            "GRAPH.BULK",
            "GRAPH.RESTORE",
            "GRAPH.EFFECT",
            "GRAPH.RECORD",
            "GRAPH.DEBUG",
            // Runs its query, which may write.
            "GRAPH.PROFILE",
        ] {
            assert!(is_graph_write(name.as_bytes()), "{name}");
        }
        for name in [
            "GRAPH.RO_QUERY",
            // Flagged `write` by the server, but only plans its query.
            "GRAPH.EXPLAIN",
            "GRAPH.LIST",
            "GRAPH.UDF LIST",
            "GRAPH.CONFIG GET",
            "GRAPH.MEMORY",
            "GRAPH.SLOWLOG",
            "GRAPH.INFO",
            // Not on the list: test_graph_write_list_matches_server_flags in
            // glide-core catches a new server command flagged `write`.
            "GRAPH.SOMETHING_NEW",
            "SET",
            "INCR",
            "BLOB.RDMA_SET",
        ] {
            assert!(!is_graph_write(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn test_is_resend_unsafe() {
        for command in [
            "BLOB.RDMA_GET k",
            "BLOB.RDMA_SET k",
            "GRAPH.QUERY g q",
            "GRAPH.PROFILE g q",
            "GRAPH.UDF LOAD lib code",
            // The name is read through `Routable::command`, so case doesn't matter.
            "graph.query g q",
            "Graph.Udf load lib code",
        ] {
            assert!(is_resend_unsafe(&graph(command)), "{command}");
        }
        for command in [
            "GRAPH.RO_QUERY g q",
            "GRAPH.EXPLAIN g q",
            "GRAPH.UDF LIST",
            "graph.udf list",
            "GRAPH.INFO",
            "GET k",
            "SET k v",
            "INCR k",
        ] {
            assert!(!is_resend_unsafe(&graph(command)), "{command}");
        }
        assert!(!is_resend_unsafe(&Cmd::new()), "no command name");
    }

    /// The byte form expects `Routable::command` form; any other form reads as
    /// resendable, which is why only the `Routable` form is public.
    #[test]
    fn test_is_resend_unsafe_cmd_expects_routable_form() {
        assert!(is_resend_unsafe_cmd(b"GRAPH.QUERY"));
        assert!(is_resend_unsafe_cmd(b"GRAPH.UDF LOAD"));
        assert!(!is_resend_unsafe_cmd(b"graph.query"));
        assert!(!is_resend_unsafe_cmd(b"GRAPH.UDF"));
    }

    #[test]
    fn test_graph_commands_replicas_accept() {
        for name in [
            "GRAPH.RO_QUERY",
            "GRAPH.LIST",
            "GRAPH.CONFIG GET",
            "GRAPH.CONFIG SET",
        ] {
            assert!(is_readonly_cmd(name.as_bytes()), "{name}");
        }
        for name in [
            "GRAPH.QUERY",
            "GRAPH.DELETE",
            "GRAPH.COPY",
            "GRAPH.CONSTRAINT",
            "GRAPH.EXPLAIN",
            "GRAPH.PROFILE",
            "GRAPH.MEMORY",
            "GRAPH.UDF LOAD",
            "GRAPH.UDF LIST",
        ] {
            assert!(!is_readonly_cmd(name.as_bytes()), "{name}");
        }
        assert!(is_readonly(&graph("graph.config get TIMEOUT")));
        assert!(!is_readonly(&graph("graph.udf list")));
    }

    /// Replicas accept `GRAPH.CONFIG SET`, since FalkorDB flags `GRAPH.CONFIG`
    /// `readonly`, but it changes server state, so it is not resent.
    #[test]
    fn test_graph_config_set_is_readonly_and_resend_unsafe() {
        assert!(is_readonly_cmd(b"GRAPH.CONFIG SET"));
        assert!(is_graph_write(b"GRAPH.CONFIG SET"));
        assert!(is_resend_unsafe(&graph("GRAPH.CONFIG SET TIMEOUT 1000")));
    }

    #[test]
    fn test_is_read_only() {
        assert!(is_readonly_cmd(b"SENTINEL MASTERS"));
        assert!(is_readonly_cmd(b"SENTINEL MASTER"));
        assert!(is_readonly_cmd(b"SENTINEL REPLICAS"));
        assert!(is_readonly_cmd(b"SENTINEL GET-MASTER-ADDR-BY-NAME"));
        assert!(is_readonly_cmd(b"SENTINEL CKQUORUM"));
        assert!(is_readonly_cmd(b"PSUBSCRIBE"));
        assert!(is_readonly_cmd(b"PUNSUBSCRIBE"));
        assert!(is_readonly_cmd(b"HTTL"));
        assert!(is_readonly_cmd(b"HPTTL"));
        assert!(is_readonly_cmd(b"HEXPIRETIME"));
        assert!(is_readonly_cmd(b"HPEXPIRETIME"));

        assert!(!is_readonly_cmd(b"SENTINEL FAILOVER"));

        let mut test_cmd = cmd("SENTINEL");
        test_cmd.arg("MASTERS").arg("my_service");
        assert!(is_readonly(&test_cmd));
        assert!(is_readonly_cmd(
            Routable::command(&test_cmd).unwrap().as_slice()
        ));

        let mut test_cmd = cmd("SENTINEL");
        test_cmd.arg("GET-MASTER-ADDR-BY-NAME").arg("my_service");
        assert!(is_readonly(&test_cmd));
        assert!(is_readonly_cmd(
            Routable::command(&test_cmd).unwrap().as_slice()
        ));

        test_cmd = cmd("SENTINEL");
        test_cmd.arg("FAILOVER").arg("my_service");
        assert!(!is_readonly(&test_cmd));
        assert!(!is_readonly_cmd(
            Routable::command(&test_cmd).unwrap().as_slice()
        ));
    }

    fn assert_routes_to_primary_of_key(cmd: &Cmd, key_arg: &str) {
        assert_routes_to_primary_of_key_with(cmd, key_arg, false);
    }

    fn assert_routes_to_primary_of_key_with(cmd: &Cmd, key_arg: &str, search_coordinator: bool) {
        let routing = RoutingInfo::for_routable_with_search_coordinator(cmd, search_coordinator);
        let expected_slot = crate::cluster_topology::get_slot(key_arg.as_bytes());
        match routing {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                assert_eq!(route.slot(), expected_slot, "routed to the wrong slot");
                assert_eq!(
                    route.slot_addr(),
                    SlotAddr::Master,
                    "must route to the primary, not a replica"
                );
            }
            other => panic!("expected SpecificNode(Master), got {other:?}"),
        }
    }

    #[test]
    fn test_ft_cursor_read_routes_to_primary() {
        let mut cmd = cmd("FT.CURSOR");
        cmd.arg("READ").arg("myindex").arg("12345");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }

    #[test]
    fn test_ft_cursor_del_routes_to_primary() {
        let mut cmd = cmd("FT.CURSOR");
        cmd.arg("DEL").arg("myindex").arg("12345");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }

    #[test]
    fn test_ft_hybrid_routes_to_primary() {
        let mut cmd = cmd("FT.HYBRID");
        cmd.arg("myindex").arg("SEARCH").arg("hello").arg("VSIM");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }

    #[test]
    fn test_ft_aggregate_withcursor_routes_to_primary() {
        let mut cmd = cmd("FT.AGGREGATE");
        cmd.arg("myindex")
            .arg("*")
            .arg("WITHCURSOR")
            .arg("COUNT")
            .arg("10");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }

    #[test]
    fn test_ft_search_withcursor_routes_to_primary() {
        let mut cmd = cmd("FT.SEARCH");
        cmd.arg("myindex")
            .arg("*")
            .arg("WITHCURSOR")
            .arg("COUNT")
            .arg("10");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }

    #[test]
    fn test_ft_aggregate_without_withcursor_still_prefers_replica() {
        let mut cmd = cmd("FT.AGGREGATE");
        cmd.arg("myindex").arg("*");
        let routing = RoutingInfo::for_routable(&cmd);
        match routing {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                assert_eq!(
                    route.slot_addr(),
                    SlotAddr::ReplicaOptional,
                    "plain FT.AGGREGATE (no WITHCURSOR) must still prefer a replica"
                );
            }
            other => panic!("expected SpecificNode(ReplicaOptional), got {other:?}"),
        }
    }

    fn assert_routes_to_random_replica_optional_slots(build: impl Fn() -> Cmd) {
        let mut slots = std::collections::HashSet::new();
        for _ in 0..200 {
            match RoutingInfo::for_routable_with_search_coordinator(&build(), true) {
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                    assert_eq!(route.slot_addr(), SlotAddr::ReplicaOptional);
                    slots.insert(route.slot());
                }
                other => panic!("expected SpecificNode(ReplicaOptional), got {other:?}"),
            }
        }
        assert!(
            slots.len() > 1,
            "routing must not be pinned to a single slot"
        );
    }

    #[test]
    fn test_ft_search_routes_to_random_slot() {
        assert_routes_to_random_replica_optional_slots(|| {
            let mut c = cmd("FT.SEARCH");
            c.arg("myindex").arg("*");
            c
        });
    }

    #[test]
    fn test_ft_profile_routes_to_random_slot() {
        assert_routes_to_random_replica_optional_slots(|| {
            let mut c = cmd("FT.PROFILE");
            c.arg("myindex").arg("SEARCH").arg("QUERY").arg("*");
            c
        });
    }

    #[test]
    fn test_ft_aggregate_without_withcursor_routes_to_random_slot() {
        assert_routes_to_random_replica_optional_slots(|| {
            let mut c = cmd("FT.AGGREGATE");
            c.arg("myindex").arg("*");
            c
        });
    }

    #[test]
    fn test_keyless_search_routes_by_index_slot_without_search_coordinator() {
        for (name, args) in [
            ("FT.SEARCH", vec!["myindex", "*"]),
            ("FT.AGGREGATE", vec!["myindex", "*"]),
            ("FT.PROFILE", vec!["myindex", "SEARCH", "QUERY", "*"]),
        ] {
            let mut c = cmd(name);
            for arg in &args {
                c.arg(*arg);
            }
            let expected_slot = crate::cluster_topology::get_slot(b"myindex");
            for _ in 0..50 {
                match RoutingInfo::for_routable(&c) {
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                        assert_eq!(route.slot(), expected_slot, "{name}");
                        assert_eq!(route.slot_addr(), SlotAddr::ReplicaOptional, "{name}");
                    }
                    other => panic!("{name}: expected SpecificNode, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_withcursor_as_query_text_is_not_a_cursor_option() {
        for name in ["FT.SEARCH", "FT.AGGREGATE"] {
            let mut c = cmd(name);
            c.arg("myindex").arg("WITHCURSOR");
            assert!(RoutingInfo::is_keyless_search_query(&c), "{name}");
            assert_routes_to_random_replica_optional_slots(|| {
                let mut c = cmd(name);
                c.arg("myindex").arg("WITHCURSOR");
                c
            });
        }
    }

    #[test]
    fn test_withcursor_option_after_query_pins_to_index_primary() {
        for name in ["FT.SEARCH", "FT.AGGREGATE"] {
            let mut c = cmd(name);
            c.arg("myindex").arg("WITHCURSOR").arg("WITHCURSOR");
            assert!(!RoutingInfo::is_keyless_search_query(&c), "{name}");
            assert_routes_to_primary_of_key(&c, "myindex");
        }
    }

    #[test]
    fn test_withcursor_option_pins_to_index_primary_with_search_coordinator() {
        for name in ["FT.SEARCH", "FT.AGGREGATE"] {
            let mut c = cmd(name);
            c.arg("myindex")
                .arg("*")
                .arg("WITHCURSOR")
                .arg("COUNT")
                .arg("10");
            assert_routes_to_primary_of_key_with(&c, "myindex", true);
            let mut c = cmd(name);
            c.arg("myindex").arg("*").arg("LOAD").arg("1");
            c.arg(b"@f".as_slice());
            c.arg("WITHCURSOR");
            assert_routes_to_primary_of_key_with(&c, "myindex", true);
        }
    }

    #[test]
    fn test_withcursor_as_query_text_routes_by_index_slot_without_search_coordinator() {
        for name in ["FT.SEARCH", "FT.AGGREGATE"] {
            let mut c = cmd(name);
            c.arg("myindex").arg("WITHCURSOR");
            let expected_slot = crate::cluster_topology::get_slot(b"myindex");
            match RoutingInfo::for_routable(&c) {
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                    assert_eq!(route.slot(), expected_slot, "{name}");
                    assert_eq!(route.slot_addr(), SlotAddr::ReplicaOptional, "{name}");
                }
                other => panic!("{name}: expected SpecificNode, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_withcursor_token_after_the_query_always_pins_to_index_primary() {
        let cases: [(&str, &[&str]); 8] = [
            ("FT.SEARCH", &["INKEYS", "1", "WITHCURSOR"]),
            ("FT.SEARCH", &["SORTBY", "WITHCURSOR", "DESC"]),
            ("FT.SEARCH", &["LIMIT", "WITHCURSOR", "10"]),
            ("FT.SEARCH", &["PARAMS", "2", "p", "WITHCURSOR"]),
            ("FT.AGGREGATE", &["LOAD", "1", "params", "WITHCURSOR"]),
            (
                "FT.AGGREGATE",
                &[
                    "GROUPBY",
                    "0",
                    "REDUCE",
                    "COUNT",
                    "0",
                    "AS",
                    "limit",
                    "WITHCURSOR",
                ],
            ),
            ("FT.AGGREGATE", &["SORTBY", "WITHCURSOR"]),
            ("FT.AGGREGATE", &["WITHCURSOR", "COUNT", "1"]),
        ];
        for (name, tail) in cases {
            let mut c = cmd(name);
            c.arg("myindex").arg("*");
            for a in tail {
                c.arg(*a);
            }
            assert!(!RoutingInfo::is_keyless_search_query(&c), "{name} {tail:?}");
            assert_routes_to_primary_of_key_with(&c, "myindex", true);
            assert_routes_to_primary_of_key_with(&c, "myindex", false);
        }
    }
    #[test]
    fn test_localonly_search_keeps_index_slot_route_with_search_coordinator() {
        let cases: [(&str, &[&str]); 4] = [
            ("FT.SEARCH", &["myindex", "*", "LOCALONLY"]),
            ("FT.AGGREGATE", &["myindex", "*", "LOCALONLY"]),
            (
                "FT.PROFILE",
                &["myindex", "SEARCH", "QUERY", "*", "LOCALONLY"],
            ),
            ("FT.SEARCH", &["myindex", "*", "INKEYS", "1", "LOCALONLY"]),
        ];
        for (name, args) in cases {
            let mut c = cmd(name);
            for a in args {
                c.arg(*a);
            }
            assert!(!RoutingInfo::is_keyless_search_query(&c), "{name} {args:?}");
            let routing = RoutingInfo::for_routable_with_search_coordinator(&c, true);
            let expected_slot = crate::cluster_topology::get_slot(b"myindex");
            match routing {
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                    assert_eq!(route.slot(), expected_slot, "{name} {args:?}");
                }
                other => panic!("{name} {args:?}: expected index slot route, got {other:?}"),
            }
        }
        let mut c = cmd("FT.SEARCH");
        c.arg("myindex").arg("@t:{LOCALONLY}");
        assert!(RoutingInfo::is_keyless_search_query(&c));
    }
    #[test]
    fn test_ft_info_still_routes_by_index_slot() {
        let mut c = cmd("FT.INFO");
        c.arg("myindex");
        let expected_slot = crate::cluster_topology::get_slot(b"myindex");
        match RoutingInfo::for_routable(&c) {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                assert_eq!(route.slot(), expected_slot);
            }
            other => panic!("expected SpecificNode, got {other:?}"),
        }
    }

    #[test]
    fn test_ft_search_commands_route_case_insensitively() {
        assert_routes_to_random_replica_optional_slots(|| {
            let mut c = cmd("ft.search");
            c.arg("myindex").arg("*");
            c
        });
        let mut c = cmd("ft.search");
        c.arg("myindex").arg("*").arg("withcursor");
        assert_routes_to_primary_of_key(&c, "myindex");
    }

    #[test]
    fn test_is_keyless_search_query_classification() {
        let search = |name: &str, extra: &[&str]| {
            let mut c = cmd(name);
            c.arg("myindex").arg("*");
            for a in extra {
                c.arg(*a);
            }
            RoutingInfo::is_keyless_search_query(&c)
        };
        assert!(search("FT.SEARCH", &[]));
        assert!(search("FT.AGGREGATE", &[]));
        assert!(search("FT.PROFILE", &[]));
        assert!(!search("FT.SEARCH", &["WITHCURSOR"]));
        assert!(!search("FT.AGGREGATE", &["WITHCURSOR"]));
        assert!(!search("FT.INFO", &[]));
        assert!(!search("GET", &[]));
    }

    #[test]
    fn test_ft_aggregate_withcursor_detection_is_not_fooled_by_other_commands() {
        let mut cmd = cmd("FT.AGGREGATE");
        cmd.arg("myindex")
            .arg("*")
            .arg("LOAD")
            .arg("1")
            .arg("NOTWITHCURSORFIELD");
        let routing = RoutingInfo::for_routable(&cmd);
        match routing {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                assert_eq!(
                    route.slot_addr(),
                    SlotAddr::ReplicaOptional,
                    "a field value that merely CONTAINS \"withcursor\" as a \
                     substring must not trigger primary pinning"
                );
            }
            other => panic!("expected SpecificNode(ReplicaOptional), got {other:?}"),
        }
    }

    #[test]
    fn test_ft_aggregate_withcursor_false_positive_from_exact_value_still_routes_to_primary() {
        let mut cmd = cmd("FT.AGGREGATE");
        cmd.arg("myindex")
            .arg("*")
            .arg("LOAD")
            .arg("1")
            .arg("WITHCURSOR");
        assert_routes_to_primary_of_key(&cmd, "myindex");
    }
}
