/* Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
#pragma once
#define GLIDE_POOL_SUPPORT

#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

/**
 * IMPORTANT: This enum is mirrored in python/glide-shared/src/lib.rs (fast response parser,
 * `convert` function) and declared in the CFFI definitions in
 * python/glide-shared/glide_shared/_glide_ffi.py. Any changes here must be reflected in both.
 */
typedef enum ResponseType {
  Null = 0,
  Int = 1,
  Float = 2,
  Bool = 3,
  String = 4,
  Array = 5,
  Map = 6,
  Sets = 7,
  Ok = 8,
  Error = 9,
} ResponseType;

typedef enum RequestErrorType {
  Unspecified = 0,
  ExecAbort = 1,
  Timeout = 2,
  Disconnect = 3,
  CircuitBreakerOpen = 4,
  Closing = 5,
} RequestErrorType;

/**
 * The kind of error a [`ConnectionResponse`] carries, so the wrapper can raise a matching exception.
 *
 */
typedef enum ConnectionErrorType {
  /**
   * Any other failure, including failing to connect or authenticate.
   */
  ConnectionErrorType_Unspecified = 0,
  /**
   * The connection request was rejected by validation, before any connection was attempted.
   */
  ConnectionErrorType_Configuration = 1,
} ConnectionErrorType;

typedef enum PushKind {
  PushDisconnection,
  PushOther,
  PushInvalidate,
  PushMessage,
  PushPMessage,
  PushSMessage,
  PushUnsubscribe,
  PushPUnsubscribe,
  PushSUnsubscribe,
  PushSubscribe,
  PushPSubscribe,
  PushSSubscribe,
} PushKind;

typedef enum RequestType {
  /**
   * Invalid request type
   */
  InvalidRequest = 0,
  /**
   * An unknown command, where all arguments are defined by the user.
   */
  CustomCommand = 1,
  BitCount = 101,
  BitField = 102,
  BitFieldReadOnly = 103,
  BitOp = 104,
  BitPos = 105,
  GetBit = 106,
  SetBit = 107,
  Asking = 201,
  ClusterAddSlots = 202,
  ClusterAddSlotsRange = 203,
  ClusterBumpEpoch = 204,
  ClusterCountFailureReports = 205,
  ClusterCountKeysInSlot = 206,
  ClusterDelSlots = 207,
  ClusterDelSlotsRange = 208,
  ClusterFailover = 209,
  ClusterFlushSlots = 210,
  ClusterForget = 211,
  ClusterGetKeysInSlot = 212,
  ClusterInfo = 213,
  ClusterKeySlot = 214,
  ClusterLinks = 215,
  ClusterMeet = 216,
  ClusterMyId = 217,
  ClusterMyShardId = 218,
  ClusterNodes = 219,
  ClusterReplicas = 220,
  ClusterReplicate = 221,
  ClusterReset = 222,
  ClusterSaveConfig = 223,
  ClusterSetConfigEpoch = 224,
  ClusterSetslot = 225,
  ClusterShards = 226,
  ClusterSlaves = 227,
  ClusterSlots = 228,
  ReadOnly = 229,
  ReadWrite = 230,
  Auth = 301,
  ClientCaching = 302,
  ClientGetName = 303,
  ClientGetRedir = 304,
  ClientId = 305,
  ClientInfo = 306,
  ClientKillSimple = 307,
  ClientKill = 308,
  ClientList = 309,
  ClientNoEvict = 310,
  ClientNoTouch = 311,
  ClientPause = 312,
  ClientReply = 313,
  ClientSetInfo = 314,
  ClientSetName = 315,
  ClientTracking = 316,
  ClientTrackingInfo = 317,
  ClientUnblock = 318,
  ClientUnpause = 319,
  Echo = 320,
  Hello = 321,
  Ping = 322,
  Quit = 323,
  Reset = 324,
  Select = 325,
  Copy = 401,
  Del = 402,
  Dump = 403,
  Exists = 404,
  Expire = 405,
  ExpireAt = 406,
  ExpireTime = 407,
  Keys = 408,
  Migrate = 409,
  Move = 410,
  ObjectEncoding = 411,
  ObjectFreq = 412,
  ObjectIdleTime = 413,
  ObjectRefCount = 414,
  Persist = 415,
  PExpire = 416,
  PExpireAt = 417,
  PExpireTime = 418,
  PTTL = 419,
  RandomKey = 420,
  Rename = 421,
  RenameNX = 422,
  Restore = 423,
  Scan = 424,
  Sort = 425,
  SortReadOnly = 426,
  Touch = 427,
  TTL = 428,
  Type = 429,
  Unlink = 430,
  Wait = 431,
  WaitAof = 432,
  GeoAdd = 501,
  GeoDist = 502,
  GeoHash = 503,
  GeoPos = 504,
  GeoRadius = 505,
  GeoRadiusReadOnly = 506,
  GeoRadiusByMember = 507,
  GeoRadiusByMemberReadOnly = 508,
  GeoSearch = 509,
  GeoSearchStore = 510,
  HDel = 601,
  HExists = 602,
  HGet = 603,
  HGetAll = 604,
  HIncrBy = 605,
  HIncrByFloat = 606,
  HKeys = 607,
  HLen = 608,
  HMGet = 609,
  HMSet = 610,
  HRandField = 611,
  HScan = 612,
  HSet = 613,
  HSetNX = 614,
  HStrlen = 615,
  HVals = 616,
  HSetEx = 617,
  HGetEx = 618,
  HExpire = 619,
  HExpireAt = 620,
  HPExpire = 621,
  HPExpireAt = 622,
  HPersist = 623,
  HTtl = 624,
  HPTtl = 625,
  HExpireTime = 626,
  HPExpireTime = 627,
  HGetDel = 628,
  PfAdd = 701,
  PfCount = 702,
  PfMerge = 703,
  BLMove = 801,
  BLMPop = 802,
  BLPop = 803,
  BRPop = 804,
  BRPopLPush = 805,
  LIndex = 806,
  LInsert = 807,
  LLen = 808,
  LMove = 809,
  LMPop = 810,
  LPop = 811,
  LPos = 812,
  LPush = 813,
  LPushX = 814,
  LRange = 815,
  LRem = 816,
  LSet = 817,
  LTrim = 818,
  RPop = 819,
  RPopLPush = 820,
  RPush = 821,
  RPushX = 822,
  PSubscribe = 901,
  Publish = 902,
  PubSubChannels = 903,
  PubSubNumPat = 904,
  PubSubNumSub = 905,
  PubSubShardChannels = 906,
  PubSubShardNumSub = 907,
  PUnsubscribe = 908,
  SPublish = 909,
  SSubscribe = 910,
  Subscribe = 911,
  SUnsubscribe = 912,
  Unsubscribe = 913,
  SubscribeBlocking = 914,
  UnsubscribeBlocking = 915,
  PSubscribeBlocking = 916,
  PUnsubscribeBlocking = 917,
  SSubscribeBlocking = 918,
  SUnsubscribeBlocking = 919,
  GetSubscriptions = 920,
  Eval = 1001,
  EvalReadOnly = 1002,
  EvalSha = 1003,
  EvalShaReadOnly = 1004,
  FCall = 1005,
  FCallReadOnly = 1006,
  FunctionDelete = 1007,
  FunctionDump = 1008,
  FunctionFlush = 1009,
  FunctionKill = 1010,
  FunctionList = 1011,
  FunctionLoad = 1012,
  FunctionRestore = 1013,
  FunctionStats = 1014,
  ScriptDebug = 1015,
  ScriptExists = 1016,
  ScriptFlush = 1017,
  ScriptKill = 1018,
  ScriptLoad = 1019,
  ScriptShow = 1020,
  AclCat = 1101,
  AclDelUser = 1102,
  AclDryRun = 1103,
  AclGenPass = 1104,
  AclGetUser = 1105,
  AclList = 1106,
  AclLoad = 1107,
  AclLog = 1108,
  AclSave = 1109,
  AclSetUser = 1110,
  AclUsers = 1111,
  AclWhoami = 1112,
  BgRewriteAof = 1113,
  BgSave = 1114,
  Command_ = 1115,
  CommandCount = 1116,
  CommandDocs = 1117,
  CommandGetKeys = 1118,
  CommandGetKeysAndFlags = 1119,
  CommandInfo = 1120,
  CommandList = 1121,
  ConfigGet = 1122,
  ConfigResetStat = 1123,
  ConfigRewrite = 1124,
  ConfigSet = 1125,
  DBSize = 1126,
  FailOver = 1127,
  FlushAll = 1128,
  FlushDB = 1129,
  Info = 1130,
  LastSave = 1131,
  LatencyDoctor = 1132,
  LatencyGraph = 1133,
  LatencyHistogram = 1134,
  LatencyHistory = 1135,
  LatencyLatest = 1136,
  LatencyReset = 1137,
  Lolwut = 1138,
  MemoryDoctor = 1139,
  MemoryMallocStats = 1140,
  MemoryPurge = 1141,
  MemoryStats = 1142,
  MemoryUsage = 1143,
  ModuleList = 1144,
  ModuleLoad = 1145,
  ModuleLoadEx = 1146,
  ModuleUnload = 1147,
  Monitor = 1148,
  PSync = 1149,
  ReplConf = 1150,
  ReplicaOf = 1151,
  RestoreAsking = 1152,
  Role = 1153,
  Save = 1154,
  ShutDown = 1155,
  SlaveOf = 1156,
  SlowLogGet = 1157,
  SlowLogLen = 1158,
  SlowLogReset = 1159,
  SwapDb = 1160,
  Sync = 1161,
  Time = 1162,
  SAdd = 1201,
  SCard = 1202,
  SDiff = 1203,
  SDiffStore = 1204,
  SInter = 1205,
  SInterCard = 1206,
  SInterStore = 1207,
  SIsMember = 1208,
  SMembers = 1209,
  SMIsMember = 1210,
  SMove = 1211,
  SPop = 1212,
  SRandMember = 1213,
  SRem = 1214,
  SScan = 1215,
  SUnion = 1216,
  SUnionStore = 1217,
  BZMPop = 1301,
  BZPopMax = 1302,
  BZPopMin = 1303,
  ZAdd = 1304,
  ZCard = 1305,
  ZCount = 1306,
  ZDiff = 1307,
  ZDiffStore = 1308,
  ZIncrBy = 1309,
  ZInter = 1310,
  ZInterCard = 1311,
  ZInterStore = 1312,
  ZLexCount = 1313,
  ZMPop = 1314,
  ZMScore = 1315,
  ZPopMax = 1316,
  ZPopMin = 1317,
  ZRandMember = 1318,
  ZRange = 1319,
  ZRangeByLex = 1320,
  ZRangeByScore = 1321,
  ZRangeStore = 1322,
  ZRank = 1323,
  ZRem = 1324,
  ZRemRangeByLex = 1325,
  ZRemRangeByRank = 1326,
  ZRemRangeByScore = 1327,
  ZRevRange = 1328,
  ZRevRangeByLex = 1329,
  ZRevRangeByScore = 1330,
  ZRevRank = 1331,
  ZScan = 1332,
  ZScore = 1333,
  ZUnion = 1334,
  ZUnionStore = 1335,
  XAck = 1401,
  XAdd = 1402,
  XAutoClaim = 1403,
  XClaim = 1404,
  XDel = 1405,
  XGroupCreate = 1406,
  XGroupCreateConsumer = 1407,
  XGroupDelConsumer = 1408,
  XGroupDestroy = 1409,
  XGroupSetId = 1410,
  XInfoConsumers = 1411,
  XInfoGroups = 1412,
  XInfoStream = 1413,
  XLen = 1414,
  XPending = 1415,
  XRange = 1416,
  XRead = 1417,
  XReadGroup = 1418,
  XRevRange = 1419,
  XSetId = 1420,
  XTrim = 1421,
  Append = 1501,
  Decr = 1502,
  DecrBy = 1503,
  Get = 1504,
  GetDel = 1505,
  GetEx = 1506,
  GetRange = 1507,
  GetSet = 1508,
  Incr = 1509,
  IncrBy = 1510,
  IncrByFloat = 1511,
  LCS = 1512,
  MGet = 1513,
  MSet = 1514,
  MSetNX = 1515,
  PSetEx = 1516,
  Set = 1517,
  SetEx = 1518,
  SetNX = 1519,
  SetRange = 1520,
  Strlen = 1521,
  Substr = 1522,
  DelIfEq = 1523,
  DelEx = 1524,
  Discard = 1601,
  Exec = 1602,
  Multi = 1603,
  UnWatch = 1604,
  Watch = 1605,
  JsonArrAppend = 2001,
  JsonArrIndex = 2002,
  JsonArrInsert = 2003,
  JsonArrLen = 2004,
  JsonArrPop = 2005,
  JsonArrTrim = 2006,
  JsonClear = 2007,
  JsonDebug = 2008,
  JsonDel = 2009,
  JsonForget = 2010,
  JsonGet = 2011,
  JsonMGet = 2012,
  JsonNumIncrBy = 2013,
  JsonNumMultBy = 2014,
  JsonObjKeys = 2015,
  JsonObjLen = 2016,
  JsonResp = 2017,
  JsonSet = 2018,
  JsonStrAppend = 2019,
  JsonStrLen = 2020,
  JsonToggle = 2021,
  JsonType = 2022,
  FtList = 2101,
  FtAggregate = 2102,
  FtAliasAdd = 2103,
  FtAliasDel = 2104,
  FtAliasList = 2105,
  FtAliasUpdate = 2106,
  FtCreate = 2107,
  FtCursorDel = 2116,
  FtCursorRead = 2115,
  FtDropIndex = 2108,
  FtExplain = 2109,
  FtExplainCli = 2110,
  FtHybrid = 2114,
  FtInfo = 2111,
  FtProfile = 2112,
  FtSearch = 2113,
} RequestType;

typedef enum RouteType {
  AllNodes = 0,
  AllPrimaries,
  Random,
  SlotId,
  SlotKey,
  ByAddress,
} RouteType;

/**
 * A mirror of [`SlotAddr`]
 */
typedef enum SlotType {
  Primary = 0,
  Replica,
} SlotType;

typedef enum Level {
  ERROR = 0,
  WARN = 1,
  INFO = 2,
  DEBUG = 3,
  TRACE = 4,
  OFF = 5,
} Level;

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Whether the counts in a [`PoolMetrics`] were read.
 *
 * Mirrored in the CFFI declarations in
 * python/glide-shared/glide_shared/_glide_ffi.py; a change here must be
 * reflected there.
 */
typedef enum PoolMetricsStatus {
#if defined(GLIDE_POOL_SUPPORT)
  /**
   * The counts were read under the pool lock.
   */
  Read = 0,
#endif
#if defined(GLIDE_POOL_SUPPORT)
  /**
   * No pool has this id.
   */
  UnknownPool = 1,
#endif
} PoolMetricsStatus;
#endif

/**
 * Whether [`rdma_set`] asks the server to check what it read against a CRC-32c
 * before storing it. With a checksum, the server refuses to store bytes whose
 * CRC-32c differs.
 */
typedef enum RdmaSetChecksumMode {
  /**
   * Send no checksum. The server stores whatever it read.
   */
  Skip = 0,
  /**
   * Compute the CRC-32c of the window before sending, which reads every byte
   * of the window once.
   */
  Compute = 1,
  /**
   * Send the `checksum` argument, a CRC-32c the caller already knows for the
   * window's bytes.
   */
  Known = 2,
} RdmaSetChecksumMode;

/**
 * Which credentials a connection's `AUTH` was built from. A credential source
 * (this module's handle, or `IAMTokenManager::token_generation`) advances its
 * generation on every accepted change; a connection keeps the generation it
 * last authenticated at and re-AUTHs when the source has moved past it.
 */
typedef struct AuthGeneration AuthGeneration;

/**
 * What [`free_rdma_region`] hands back when the fabric still holds the caller's
 * memory. There are two reasons, and they end differently:
 *
 * * Parked: a transfer ended before the server was known to be done with the
 *   memory, and the region closed, but on the tcp provider closing a region
 *   does not stop a write already accepted. The fabric lets go of the memory
 *   once it closes, which is after [`close_client`] has been called and every
 *   region registered through that client has been freed. Only tcp parks
 *   memory: on efa-direct, closing the region also stops writes in flight.
 * * Leaked: the region failed to close, which takes a device or driver error.
 *   The server might still reach the memory, so it is never let go of, on any
 *   provider.
 *
 * [`rdma_memory_leaked`] says which. The caller must keep the memory alive until
 * [`rdma_memory_released`] returns true, which for leaked memory is never, and
 * free this with [`free_rdma_memory_hold`] either way.
 */
typedef struct RdmaMemoryHold RdmaMemoryHold;

typedef struct RdmaMemoryHold RdmaMemoryHold;

/**
 * A registered region of caller-owned memory.
 *
 * Not thread-safe: a transfer takes the region exclusively, so two threads must
 * not use one region concurrently. That includes freeing it: free it with
 * [`free_rdma_region`] only after every transfer using it has returned, even
 * one that [`rdma_close_regions`] cancelled.
 */
typedef struct RdmaRegion RdmaRegion;

/**
 * Placeholder type for a registered region of caller-owned memory
 * when the `rdma` feature is not enabled.
 */
typedef struct RdmaRegion RdmaRegion;

/**
 * Arena that owns all CommandResponse nodes and string buffers for a single response tree.
 * Freed in one shot via `free_response_arena`.
 */
typedef struct ResponseArena ResponseArena;

typedef struct ScriptHashBuffer {
  uint8_t *ptr;
  uintptr_t len;
  uintptr_t capacity;
} ScriptHashBuffer;

/**
 * The struct represents the response of the command.
 *
 * It will have one of the value populated depending on the return type of the command.
 *
 * The struct is freed by the external caller by using `free_command_response` to avoid memory leaks.
 * TODO: Add a type enum to validate what type of response is being sent in the CommandResponse.
 *
 * # Changing this struct
 *
 * This struct's layout is relied upon by multiple consumers across languages.
 * When adding, removing, or reordering fields you MUST update all of the following:
 *
 * 1. **CFFI declarations** — `python/glide-shared/glide_shared/_glide_ffi.py`
 *    (the `typedef struct CommandResponse { ... }` block)
 * 2. **Fast response parser** — `python/glide-shared/src/lib.rs`
 *    (field offset reads via raw pointer arithmetic)
 * 3. **Layout test** — `ffi/tests/test_command_response_layout.rs`
 *    (update expected size and field offsets to match the new layout)
 */
typedef struct CommandResponse {
  enum ResponseType response_type;
  /**
   * The integer of an `Int` response. For an `Error` response (an error
   * nested in a reply, such as a failed node in a partial-results map),
   * [`RequestErrorType::Timeout`] for a node that did not answer in time,
   * [`RequestErrorType::Disconnect`] for a node the client lost or could not
   * connect to, else 0.
   */
  int64_t int_value;
  double float_value;
  bool bool_value;
  /**
   * Below two values are related to each other.
   * `string_value` represents the string.
   * `string_value_len` represents the length of the string.
   *
   * Despite the `*mut` type (kept for C ABI compatibility), callers MUST
   * treat this memory as **read-only**: for arena-allocated responses it
   * points into a refcounted buffer shared with every other string in the
   * same response (a zero-copy slice of the decoded network frame), so
   * writing through it corrupts sibling values. It is valid only until
   * `free_command_response` / `free_response_arena`; the backing buffer is
   * recycled afterwards, so a stale pointer reads (or corrupts) unrelated
   * future response data rather than faulting.
   */
  char *string_value;
  int64_t string_value_len;
  /**
   * Below two values are related to each other.
   * `array_value` represents the array of CommandResponse.
   * `array_value_len` represents the length of the array.
   */
  struct CommandResponse *array_value;
  int64_t array_value_len;
  /**
   * Below two values represent the Map structure inside CommandResponse.
   * The map is transformed into an array of (map_key: CommandResponse, map_value: CommandResponse) and passed to the foreign language.
   * These are represented as pointers as the map can be null (optionally present).
   */
  struct CommandResponse *map_key;
  struct CommandResponse *map_value;
  /**
   * Below two values are related to each other.
   * `sets_value` represents the set of CommandResponse.
   * `sets_value_len` represents the length of the set.
   */
  struct CommandResponse *sets_value;
  int64_t sets_value_len;
  /**
   * Pointer to the `ResponseArena` that owns this response tree.
   * Non-null when this response was allocated via the arena allocator.
   * Callers must free the arena via `free_response_arena(arena_ptr)` after
   * processing the response, or use `free_command_response` which handles
   * both arena and box-allocated responses automatically.
   */
  void *arena_ptr;
} CommandResponse;

/**
 * Represents an error returned from a command execution.
 *
 * This struct is returned as part of a [`CommandResult`] when a command fails in synchronous operations.
 * It contains both the error type and a message explaining the cause.
 *
 * # Fields
 *
 * - `command_error_message`: A null-terminated C string describing the error.
 * - `command_error_type`: An enum identifying the type of error. See [`RequestErrorType`] for details.
 *
 * # Safety
 *
 * The pointer `command_error_message` must remain valid and not be freed until after
 * [`free_command_result`] is called.
 *
 */
typedef struct CommandError {
  const char *command_error_message;
  enum RequestErrorType command_error_type;
} CommandError;

/**
 * Represents the result of executing a command, either a successful response or an error.
 *
 * This is the  return type for FFI functions that execute commands synchronously (e.g. with a SyncClient).
 * It is a tagged struct containing either a valid [`CommandResponse`] or a [`CommandError`].
 * If `command_error` is non-null, then `response` is guaranteed to be null and vice versa.
 *
 * # Fields
 *
 * - `response`: A pointer to a [`CommandResponse`] if the command was successful. Null if there was an error.
 * - `command_error`: A pointer to a [`CommandError`] if the command failed. Null if the command succeeded.
 *
 * # Ownership
 *
 * The returned pointer to `CommandResult` must be freed using [`free_command_result`] to avoid memory leaks.
 * This will recursively free both the response or the error, depending on which is set.
 *
 * # Safety
 *
 * The caller must check which field is non-null before accessing its contents.
 * Only one of the two fields (`response` or `command_error`) will be set.
 */
typedef struct CommandResult {
  struct CommandResponse *response;
  struct CommandError *command_error;
  /**
   * Opaque pointer to the ResponseArena that owns the response tree.
   * If non-null, freeing this frees all response nodes and strings at once.
   */
  struct ResponseArena *arena;
} CommandResult;

/**
 * The connection response.
 *
 * It contains either a connection or an error. It is represented as a struct instead of a union for ease of use in the wrapper language.
 *
 * The struct is freed by the external caller by using `free_connection_response` to avoid memory leaks.
 */
typedef struct ConnectionResponse {
  const void *conn_ptr;
  const char *connection_error_message;
  /**
   * The kind of error in `connection_error_message`; [`ConnectionErrorType::Unspecified`] on success.
   * Appended last so callers built against the two-field layout still read the first two fields.
   */
  enum ConnectionErrorType connection_error_type;
} ConnectionResponse;

/**
 * Success callback that is called when a command succeeds.
 *
 * The success callback needs to copy the given string synchronously, since it will be dropped by Rust once the callback returns. The callback should be offloaded to a separate thread in order not to exhaust the client's thread pool.
 *
 * `index_ptr` is a baton-pass back to the caller language to uniquely identify the promise.
 * `message` is the value returned by the command. The 'message' is managed by Rust and is freed when the callback returns control back to the caller.
 *
 * # Safety
 * `message` must be a valid pointer to a `CommandResponse` and must be freed using [`free_command_response`].
 */
typedef void (*SuccessCallback)(uintptr_t index_ptr, const struct CommandResponse *message);

/**
 * Failure callback that is called when a command fails.
 *
 * The failure callback needs to copy the given string synchronously, since it will be dropped by Rust once the callback returns. The callback should be offloaded to a separate thread in order not to exhaust the client's thread pool.
 *
 * `index_ptr` is a baton-pass back to the caller language to uniquely identify the promise.
 * `error_message` is the error message returned by server for the failed command. The 'error_message' is managed by Rust and is freed when the callback returns control back to the caller.
 * `error_type` is the type of error returned by glide-core, depending on the `RedisError` returned.
 *
 * # Safety
 * `error_message` must be a valid pointer to a `c_char`.
 */
typedef void (*FailureCallback)(uintptr_t index_ptr,
                                const char *error_message,
                                enum RequestErrorType error_type);

/**
 * Specifies the type of client used to execute commands.
 *
 * This enum distinguishes between synchronous and asynchronous client modes.
 * It is passed from the calling language (e.g. Go or Python) to determine how
 * command execution should be handled.
 *
 * # Variants
 *
 * - `AsyncClient`: Executes commands asynchronously. Includes callbacks for success and failure
 *   that will be invoked once the command completes.
 * - `SyncClient`: Executes commands synchronously and returns a result directly.
 */
typedef enum ClientType_Tag {
  AsyncClient,
  SyncClient,
} ClientType_Tag;

typedef struct AsyncClient_Body {
  SuccessCallback success_callback;
  FailureCallback failure_callback;
  /**
   * When true, the success callback may receive a pointer to a stack-allocated
   * CommandResponse for simple types (Nil, Int, Float, Bool, String, Ok).
   * The callback must copy all data before returning and must NOT free the pointer.
   * When false, all responses are heap-allocated via the arena and the caller
   * is responsible for freeing them (e.g. via free_command_response).
   */
  bool allow_stack_response;
} AsyncClient_Body;

typedef struct ClientType {
  ClientType_Tag tag;
  union {
    AsyncClient_Body async_client;
  };
} ClientType;

/**
 * Nullable PubSub callback. C represents this as the same typed function pointer,
 * where `NULL` disables callback delivery.
 */
typedef void (*PubSubCallback)(uintptr_t client_ptr,
                               enum PushKind kind,
                               const uint8_t *message,
                               int64_t message_len,
                               const uint8_t *channel,
                               int64_t channel_len,
                               const uint8_t *pattern,
                               int64_t pattern_len);

/**
 * Nullable address resolver callback. C represents this as the same typed
 * function pointer, where `NULL` selects the built-in resolver.
 *
 * # Threads
 * While an FFI call blocks its caller on the client's work, the callback runs on the thread of
 * a caller blocked on the client. That covers creating the client, a lazy client's first
 * command, and every resolution made while a command, batch or script of a synchronous client
 * waits, such as for a redirect or a topology refresh. When several threads are blocked on one
 * client, it runs on one of them, not necessarily the one whose call needed it. Otherwise, for
 * example during a periodic topology check between commands, an RDMA transfer, or a command of
 * an asynchronous client, it runs on a GLIDE runtime thread.
 *
 * The callback must not call back into GLIDE. On a blocked caller's thread, creating a client
 * with a `create_client` function, or running a command, batch or script on a synchronous
 * client, from inside it fails with an error; other calls are not checked. It should also
 * return quickly, since the client waits for it.
 */
typedef uint16_t (*AddressResolverCallback)(uintptr_t client_id,
                                            const uint8_t *host,
                                            uintptr_t host_len,
                                            uint16_t port,
                                            uint8_t *resolved_host_buf,
                                            uintptr_t resolved_host_buf_len,
                                            uintptr_t *resolved_host_len);

/**
 * Nullable custom AWS credential-provider callback accepted by
 * [`create_client_with_credential_provider`] and [`create_client_from_uri`]. Pass `None`/`NULL`
 * to use the default AWS credential chain.
 *
 * The Rust core invokes the callback whenever it needs fresh credentials to generate an IAM
 * token, possibly many times while the client is active. All string outputs must be UTF-8. The
 * provider must remain callable for the client's lifetime and produce a complete, coherent set of
 * credentials on every invocation. Buffer negotiation may cause two invocations for one
 * credential fetch, and credentials may change between them.
 *
 * Each invocation has a 10-second client-observed deadline. Tokio cannot forcibly stop arbitrary
 * synchronous user code, so a callback that exceeds the deadline may continue on a detached
 * blocking worker after the request fails or the client closes. While that invocation is still
 * running, this provider rejects new logical fetches immediately instead of invoking or queueing
 * another callback; callback admission resumes only after the timed-out invocation returns.
 * Providers must return promptly or cooperate with their own cancellation mechanism. Client close
 * does not wait for such workers, and they no longer remain owned by the closed client's runtime.
 *
 * The callback status values are:
 *
 * * `0` - failure; no retry is made.
 * * `1` - success; every reported length must be the exact number of bytes written to that buffer.
 * * `2` - buffer too small; do not write to any credential buffer. Set all three reported lengths
 *   to the exact required byte lengths. Each required length and their sum must be no greater than
 *   1,048,576 bytes. The callback is retried at most once, with the full 1,048,576-byte capacity
 *   for every credential buffer. A second `2` status fails the credential fetch.
 *
 * All other status values are invalid.
 *
 * # Parameters
 * * `client_id` - The client identifier passed to the client creation function.
 * * `access_key_id_buf` - Buffer to write the AWS Access Key ID into.
 * * `access_key_id_buf_len` - Capacity of `access_key_id_buf`.
 * * `access_key_id_len` - Output: actual or required byte length of the AWS Access Key ID.
 * * `secret_access_key_buf` - Buffer to write the AWS Secret Access Key into.
 * * `secret_access_key_buf_len` - Capacity of `secret_access_key_buf`.
 * * `secret_access_key_len` - Output: actual or required byte length of the AWS Secret Access Key.
 * * `session_token_buf` - Buffer to write the optional Session Token into (may be left empty).
 * * `session_token_buf_len` - Capacity of `session_token_buf`.
 * * `session_token_len` - Output: actual or required byte length of the Session Token. Write 0 for no token.
 * * `expires_at_epoch_millis` - Output: optional expiry as Unix epoch milliseconds. Write any value less than or equal to 0 to indicate no expiry.
 *
 * # Safety
 * The callback function pointer must remain valid while the client is active and until every
 * already-entered invocation has returned. A timed-out invocation may still be running after
 * `close_client`. All pointer parameters passed to the callback are valid only for the duration
 * of that invocation.
 */
typedef uint8_t (*CredentialProviderCallback)(uintptr_t client_id,
                                              uint8_t *access_key_id_buf,
                                              uintptr_t access_key_id_buf_len,
                                              uintptr_t *access_key_id_len,
                                              uint8_t *secret_access_key_buf,
                                              uintptr_t secret_access_key_buf_len,
                                              uintptr_t *secret_access_key_len,
                                              uint8_t *session_token_buf,
                                              uintptr_t session_token_buf_len,
                                              uintptr_t *session_token_len,
                                              int64_t *expires_at_epoch_millis);

typedef struct CmdInfo {
  enum RequestType request_type;
  const uint8_t *const *args;
  uintptr_t arg_count;
  const uintptr_t *args_len;
} CmdInfo;

typedef struct BatchInfo {
  uintptr_t cmd_count;
  const struct CmdInfo *const *cmds;
  bool is_atomic;
} BatchInfo;

/**
 * A structure which represents a route. To avoid extra pointer mandgling, it has fields for all route types.
 * Depending on [`RouteType`], the struct stores:
 * * Only `route_type` is filled, if route is a simple route;
 * * `route_type`, `slot_id` and `slot_type`, if route is a Slot ID route;
 * * `route_type`, `slot_key` and `slot_type`, if route is a Slot key route;
 * * `route_type`, `hostname` and `port`, if route is a Address route;
 */
typedef struct RouteInfo {
  enum RouteType route_type;
  int32_t slot_id;
  /**
   * zero pointer is valid, means no slot key is given (`None`)
   */
  const char *slot_key;
  enum SlotType slot_type;
  /**
   * zero pointer is valid, means no hostname is given (`None`)
   */
  const char *hostname;
  int32_t port;
} RouteInfo;

typedef struct BatchOptionsInfo {
  bool retry_server_error;
  bool retry_connection_error;
  bool has_timeout;
  uint32_t timeout;
  const struct RouteInfo *route_info;
} BatchOptionsInfo;

/**
 * Configuration for exporting OpenTelemetry traces.
 *
 * - `endpoint`: The endpoint to which trace data will be exported. Expected format:
 *   - For gRPC: `grpc://host:port`
 *   - For HTTP: `http://host:port` or `https://host:port`
 *   - For file exporter: `file:///absolute/path/to/folder/file.json`
 * - `has_sample_percentage`: Whether sample percentage is specified
 * - `sample_percentage`: The percentage of requests to sample and create a span for, used to measure command duration. Only valid if has_sample_percentage is true.
 */
typedef struct OpenTelemetryTracesConfig {
  /**
   * The endpoint to which trace data will be exported, `null` if not specified.
   */
  const char *endpoint;
  /**
   * Whether sample percentage is specified
   */
  bool has_sample_percentage;
  /**
   * The percentage of requests to sample and create a span for, used to measure command duration. Only valid if has_sample_percentage is true.
   */
  uint32_t sample_percentage;
} OpenTelemetryTracesConfig;

/**
 * Configuration for exporting OpenTelemetry metrics.
 *
 * - `endpoint`: The endpoint to which metrics data will be exported. Expected format:
 *   - For gRPC: `grpc://host:port`
 *   - For HTTP: `http://host:port` or `https://host:port`
 *   - For file exporter: `file:///absolute/path/to/folder/file.json`
 */
typedef struct OpenTelemetryMetricsConfig {
  /**
   * The endpoint to which metrics data will be exported, `null` if not specified.
   */
  const char *endpoint;
} OpenTelemetryMetricsConfig;

/**
 * Configuration for OpenTelemetry integration in the Node.js client.
 *
 * This struct allows you to configure how telemetry data (traces and metrics) is exported to an OpenTelemetry collector.
 * - `traces`: Optional configuration for exporting trace data. If `None`, trace data will not be exported.
 * - `metrics`: Optional configuration for exporting metrics data. If `None`, metrics data will not be exported.
 * - `flush_interval_ms`: Optional interval in milliseconds between consecutive exports of telemetry data. If `None`, a default value will be used.
 *
 * At least one of traces or metrics must be provided.
 */
typedef struct OpenTelemetryConfig {
  /**
   * Configuration for exporting trace data. Only valid if has_traces is true.
   */
  const struct OpenTelemetryTracesConfig *traces;
  /**
   * Configuration for exporting metrics data. Only valid if has_metrics is true.
   */
  const struct OpenTelemetryMetricsConfig *metrics;
  /**
   * Whether flush interval is specified
   */
  bool has_flush_interval_ms;
  /**
   * Interval in milliseconds between consecutive exports of telemetry data. Only valid if has_flush_interval_ms is true.
   */
  int64_t flush_interval_ms;
} OpenTelemetryConfig;

/**
 * Represents the result of a logging operation.
 *
 * This struct is used to communicate both success/failure status and relevant data
 * across the FFI boundary. For initialization operations, it contains the log level
 * that was set. For other operations, it primarily indicates success or failure.
 *
 * # Fields
 *
 * - `log_error`: A pointer to a null-terminated C string containing an error message.
 *   This field is `null` if the operation succeeded, or points to an error description
 *   if the operation failed.
 * - `level`: The log level value. For initialization operations, this contains the
 *   actual level that was set by the logger. For other operations, this field may
 *   be ignored when there's an error.
 *
 * # Safety
 *
 * The returned `LogResult` must be freed using [`free_log_result`] to avoid memory leaks.
 * This will properly deallocate both the struct itself and any error message it contains.
 *
 * - The `log_error` field must either be null or point to a valid, null-terminated C string
 * - The struct must be freed exactly once using [`free_log_result`]
 * - The error string must not be accessed after the struct has been freed
 * - The `level` field is only meaningful when `log_error` is null (success case)
 */
typedef struct LogResult {
  char *log_error;
  enum Level level;
} LogResult;

/**
 * Statistics structure containing telemetry data.
 *
 * This struct provides compression and connection statistics for the client.
 * All fields use fixed-width integers to preserve counters and timestamps on Windows.
 */
typedef struct Statistics {
  /**
   * Total number of connections opened to Valkey
   */
  uint64_t total_connections;
  /**
   * Total number of GLIDE clients
   */
  uint64_t total_clients;
  /**
   * Total number of values compressed
   */
  uint64_t total_values_compressed;
  /**
   * Total number of values decompressed
   */
  uint64_t total_values_decompressed;
  /**
   * Total original bytes before compression
   */
  uint64_t total_original_bytes;
  /**
   * Total bytes after compression
   */
  uint64_t total_bytes_compressed;
  /**
   * Total bytes after decompression
   */
  uint64_t total_bytes_decompressed;
  /**
   * Number of times compression was skipped
   */
  uint64_t compression_skipped_count;
  /**
   * Number of times subscriptions were out of sync during reconciliation
   */
  uint64_t subscription_out_of_sync_count;
  /**
   * Timestamp of last successful subscription sync (milliseconds since epoch)
   */
  uint64_t subscription_last_sync_timestamp;
} Statistics;

/**
 * Callback invoked for each parsed MONITOR line.
 * `client_ptr` is the opaque pointer returned in `ConnectionResponse.conn_ptr`.
 * String fields are UTF-8, not null-terminated. `args_json` is a JSON array string.
 *
 * # Safety
 * The string pointers (`client_addr`, `command`, `args_json`) are only valid for
 * the duration of the callback invocation. They must not be stored or accessed
 * after the callback returns.
 */
typedef void (*MonitorCallback)(uintptr_t client_ptr,
                                double timestamp,
                                int64_t db,
                                const uint8_t *client_addr,
                                int64_t client_addr_len,
                                const uint8_t *command,
                                int64_t command_len,
                                const uint8_t *args_json,
                                int64_t args_json_len);

#if defined(GLIDE_POOL_SUPPORT)
/**
 * The result of [`glide_pool_metrics`]: the counts and whether they were
 * read, in one value, so a caller cannot take the counts without the status
 * in hand. When `status` is not `Read`, the counts are zero and mean nothing.
 *
 * Mirrored in the CFFI declarations beside [`PoolMetricsStatus`].
 */
typedef struct PoolMetrics {
  enum PoolMetricsStatus status;
  uint32_t idle;
  uint32_t active;
  uint32_t total;
} PoolMetrics;
#endif

/**
 * The outcome of [`register_rdma_region`].
 *
 * Exactly one field is set: `region` on success, `error_message` on failure.
 * Free it with [`free_rdma_registration`], which also frees the message. The
 * region outlives the registration and is freed separately.
 */
typedef struct RdmaRegistration {
  /**
   * Null on success, otherwise an owned C string describing the failure.
   */
  const char *error_message;
  /**
   * Null on failure, otherwise the registered region.
   */
  struct RdmaRegion *region;
} RdmaRegistration;

/**
 * The outcome of an RDMA transfer.
 *
 * On success `error_message` is null. Free it with [`free_rdma_result`].
 */
typedef struct RdmaResult {
  /**
   * Null on success, otherwise an owned C string describing the failure.
   */
  const char *error_message;
  /**
   * How to classify the failure. Meaningless when `error_message` is null.
   */
  enum RequestErrorType error_type;
  /**
   * Read only: whether the key existed. A read of a missing key succeeds
   * with this false and nothing written.
   */
  bool found;
  /**
   * Read only: bytes the server transferred into the region.
   */
  uintptr_t bytes_written;
  /**
   * Read only: whether `checksum` carries a value.
   */
  bool has_checksum;
  /**
   * Read only: the CRC-32c the server reported over the transferred bytes.
   */
  uint32_t checksum;
  /**
   * Whether the region can no longer be used for a transfer, because a transfer
   * ended before the server was known to be done with the memory, or the region
   * was revoked. Free it with [`free_rdma_region`] and register the memory
   * again. Any error may come with this set or not, so check this rather than
   * the error type.
   */
  bool region_closed;
} RdmaResult;



/**
 * Store a Lua script in the script cache and return its SHA1 hash.
 *
 * # Parameters
 *
 * * `script_bytes`: Pointer to the script bytes.
 * * `script_len`: Length of the script in bytes.
 *
 * # Returns
 *
 * A C string containing the SHA1 hash of the script. The caller is responsible for freeing this memory.
 * We can free the memory using [`drop_script`].
 *
 * # Safety
 *
 * * `script_bytes` must point to `script_len` consecutive properly initialized bytes.
 * * The returned buffer must be freed by the caller using [`free_script_hash_buffer`].
 */
struct ScriptHashBuffer *store_script(const uint8_t *script_bytes,
                                      uintptr_t script_len);

/**
 * Free a `ScriptHashBuffer` obtained from [`store_script`].
 *
 * # Parameters
 *
 * * `buffer`: Pointer to the `ScriptHashBuffer`.
 *
 * # Safety
 *
 * * `buffer` must be a pointer returned from [`store_script`].
 */
void free_script_hash_buffer(struct ScriptHashBuffer *buffer);

/**
 * Remove a script from the script cache.
 *
 * Returns a null pointer if it succeeds and a C string error message if it fails.
 *
 * # Parameters
 *
 * * `hash`: The SHA1 hash of the script to remove as a byte array.
 * * `len`: The length of `hash`.
 *
 * # Safety
 *
 * * `hash` must be a valid pointer to a UTF-8 string obtained from [`store_script`].
 */
char *drop_script(uint8_t *hash, uintptr_t len);

/**
 * Free an error message from a failed drop_script call.
 *
 * # Parameters
 *
 * * `error`: The error to free.
 *
 * # Safety
 *
 * * `error` must be an error returned by [`drop_script`].
 */
void free_drop_script_error(char *error);

/**
 *
 * This function frees both the `CommandResult` itself and its internal components if preset.
 *
 * # Behavior
 *
 * - If the provided `command_result_ptr` is null, the function returns immediately.
 * - If either `response` or `command_error` is non-null, they are deallocated accordingly.
 *
 * # Safety
 *
 * * `free_command_result` must only be called **once** for any given `CommandResult`.
 *   Calling it multiple times is undefined behavior and may lead to double-free errors.
 * * The `command_result_ptr` must be a valid pointer returned by a function that creates a `CommandResult`.
 * * The memory behind `command_result_ptr` must remain valid until this function is called.
 * * If `command_error.command_error_message` is non-null, it must be a valid pointer obtained from Rust
 *   and must outlive the `CommandError` itself.
 */
void free_command_result(struct CommandResult *command_result_ptr);

/**
 * No-op success callback — safe to call from any thread (no GIL needed).
 */
void noop_success_callback(uintptr_t _index, const struct CommandResponse *_msg);

/**
 * No-op failure callback — safe to call from any thread (no GIL needed).
 */
void noop_failure_callback(uintptr_t _index, const char *_msg, enum RequestErrorType _err_type);

/**
 * Free a heap-allocated pubsub payload buffer (pointer-mode frame).
 *
 * # Safety
 * `ptr` must be a valid pointer from a pointer-mode pubsub frame, or null.
 * `len` must be the original payload length.
 */
void free_pubsub_pointer_payload(uint8_t *ptr, uintptr_t len);

/**
 * Free an error string delivered via the shared pipe error frame.
 *
 * # Safety
 * `ptr` must be a valid pointer returned in a pipe error frame, or null.
 */
void free_pipe_error_string(char *ptr);

/**
 * Initialize the process-wide shared pipe for async response delivery.
 * Spawns a dedicated OS flush thread with adaptive batching.
 *
 * This function is idempotent within a single process — calling it multiple
 * times with the same or different fd is safe (only the first call takes effect).
 * After `fork()`, call [`reinit_async_pipe`] instead to create a fresh pipe
 * and flush thread in the child process.
 *
 * # Safety
 *
 * * `pipe_write_fd` must be a valid writable pipe file descriptor.
 */
void init_async_pipe(int32_t pipe_write_fd);

/**
 * Reinitialize the async pipe after `fork()`.
 *
 * After `fork()`, the flush thread from the parent process is gone but the
 * `ASYNC_PIPE` state is inherited. This function replaces the stale pipe
 * writer with a fresh one backed by the new `pipe_write_fd`, and spawns a
 * new flush thread.
 *
 * The old `SharedPipeWriter` is intentionally leaked (not dropped) because
 * the parent's Mutex/Condvar state is in an undefined state post-fork.
 *
 * # Safety
 *
 * * `pipe_write_fd` must be a valid writable pipe file descriptor.
 * * Must only be called once per child process, before any commands are issued.
 */
void reinit_async_pipe(int32_t pipe_write_fd);

/**
 * Allocate a client id from core's one global sequence, shared by pooled
 * clients and every id-keyed registry. Bindings must draw pipe/registry ids
 * from here rather than a local counter, or ids collide across the process.
 */
uint64_t glide_allocate_client_id(void);

/**
 * Creates a direct client using the stable legacy six-argument C ABI.
 *
 * This entrypoint never installs a custom credential provider.
 *
 * # Safety
 * The pointer and callback requirements of the original direct-client API apply.
 */
const struct ConnectionResponse *create_client(const uint8_t *connection_request_bytes,
                                               uintptr_t connection_request_len,
                                               const struct ClientType *client_type,
                                               PubSubCallback pubsub_callback,
                                               AddressResolverCallback address_resolver,
                                               uintptr_t client_id);

/**
 * Creates a direct client with an optional custom IAM credential provider.
 *
 * This additive ABI preserves the complete six-argument [`create_client`] prefix and appends the
 * provider callback. A non-null provider requires IAM configuration and must satisfy the callback
 * lifetime and buffer contracts documented by [`CredentialProviderCallback`].
 *
 * # Safety
 * The [`create_client`] safety contract applies. The provider must remain callable until all
 * already-entered invocations return, including an invocation that times out and outlives close.
 */
const struct ConnectionResponse *create_client_with_credential_provider(const uint8_t *connection_request_bytes,
                                                                        uintptr_t connection_request_len,
                                                                        const struct ClientType *client_type,
                                                                        PubSubCallback pubsub_callback,
                                                                        AddressResolverCallback address_resolver,
                                                                        uintptr_t client_id,
                                                                        CredentialProviderCallback credential_provider);

/**
 * Creates a new client from a URI string and optional JSON configuration.
 *
 * This is an alternative to [`create_client`] that accepts a connection URI instead of protobuf bytes.
 * The URI parsing and configuration building happens in Rust, making it easier to add new connection
 * options without changing FFI signatures across all language bindings.
 *
 * # Parameters
 *
 * * `uri_str`: A null-terminated C string containing the connection URI.
 *   Preferred format: `valkey://` (or `valkey+unix://` for Unix sockets) and `valkeys://` for TLS. `redis://`, `redis+unix://`, `unix://`, and `rediss://` are accepted for compatibility.
 *   Examples:
 *   - `valkey://localhost:6379`
 *   - `valkeys://:password@example.com:6380/0`
 *   - `valkey://user:pass@localhost:6379/1`
 *   - `redis://localhost:6379` (Redis-compatible alias)
 *   - `valkey+unix:///run/valkey/valkey.sock?db=1&user=name&pass=secret` (Unix domain socket, standalone only)
 *
 * * `extra_options_json`: Optional null-terminated C string containing additional connection options as JSON.
 *   Can be null if no extra options are needed. Supported options include:
 *   - `request_timeout`: Request timeout in milliseconds (u32)
 *   - `connection_timeout`: Connection timeout in milliseconds (u32)
 *   - `client_name`: Client name string (string)
 *   - `cluster_mode_enabled`: Boolean for cluster mode (bool)
 *   - `refresh_topology_from_initial_nodes`: When cluster mode is enabled, refresh topology using only the initial seed nodes (bool)
 *   - `protocol`: Protocol version - "RESP2" or "RESP3" (string)
 *   - `read_from`: Read routing - "Primary", "PreferReplica", "LowestLatency", "AZAffinity", "AZAffinityReplicasAndPrimary", "AllNodes", or "AZAffinityAllNodes" (string)
 *   - `connection_retry_strategy`: Retry configuration with `number_of_retries`, `factor`, `exponent_base`, and optional `jitter_percent` (object)
 *   - `root_certs`: Array of PEM-encoded CA certificates for TLS (array of strings)
 *   - `client_az`: Client availability zone for AZ affinity routing (string)
 *   - `database_id`: Database number to select (u32, overrides URI database)
 *   - `inflight_requests_limit`: Maximum concurrent requests (u32)
 *   - `tls_mode`: TLS mode - "NoTls", "SecureTls", or "InsecureTls" (string, overrides URI scheme)
 *   - `client_cert`: PEM-encoded client certificate for mutual TLS (string)
 *   - `client_key`: PEM-encoded client private key for mutual TLS (string)
 *   - `lib_name`: Library name identifier (string)
 *   - `tcp_nodelay`: Enable TCP_NODELAY option (bool)
 *   - `lazy_connect`: Delay connection until first command (bool)
 *   - `search_coordinator`: Route cluster `FT.SEARCH`, `FT.AGGREGATE` and `FT.PROFILE` to a random slot, with `read_from` still picking the node in that shard; queries with `WITHCURSOR` or `LOCALONLY` keep the index-slot route; requires the search module loaded with `--use-coordinator` on every shard, without which queries fail or return one shard's results (bool)
 *   - `read_only`: Standalone read-only client mode (bool)
 *   - `pubsub_reconciliation_interval_ms`: Interval for pub/sub reconnection checks in milliseconds (u32)
 *   - `compression_config`: Compression settings with `enabled` (bool), `backend` ("ZSTD" or "LZ4"), optional `compression_level` (i32), and `min_compression_size` (u32) (object)
 *   - `periodic_checks`: Health check configuration with either `manual_interval` (object with `duration_in_sec`) or `disabled` (bool) (object)
 *   - `iam_credentials`: AWS IAM authentication with `cluster_name`, `region`, `service_type` ("ELASTICACHE" or "MEMORYDB"), and optional `refresh_interval_seconds` (object)
 *   - `pubsub_subscriptions`: Pre-subscribe to channels on connection - map of channel type (0=Exact, 1=Pattern, 2=Sharded) to array of channel names (object)
 *   - `client_side_cache`: Client-side caching configuration with `max_cache_kb` (u64, required), `entry_ttl_ms` (u64, required, 0 = no expiration), optional `eviction_policy` ("LRU" or "LFU", defaults to LRU), and optional `enable_metrics` (bool, defaults to false). The `cache_id` is auto-generated internally. (object)
 *
 * * `client_type`: Type of client to create (sync/async).
 *
 * * `pubsub_callback`: Optional callback function for pub/sub messages (0 for none).
 *
 * * `client_id`: Passed to `credential_provider`. Allocate it with [`glide_allocate_client_id`]
 *   (cast to `usize`); pass 0 when there is no provider.
 *
 * * `credential_provider`: Optional custom AWS credential provider. Pass `NULL` to use the default
 *   AWS credential chain. A non-null provider requires `iam_credentials` in `extra_options_json`
 *   and must satisfy the [`CredentialProviderCallback`] contract.
 *
 * # Returns
 *
 * A pointer to a `ConnectionResponse`. The caller must call [`free_connection_response`] when done.
 *
 * # Examples
 *
 * ```c
 * // Simple URI
 * create_client_from_uri("valkey://localhost:6379", NULL, &client_type, 0, 0, NULL);
 *
 * // URI with basic options
 * const char* basic_opts = "{\"request_timeout\": 5000, \"client_name\": \"myapp\"}";
 * create_client_from_uri("valkey://localhost:6379", basic_opts, &client_type, 0, 0, NULL);
 *
 * // URI with advanced options
 * const char* advanced_opts = "{"
 *     "\"request_timeout\": 5000,"
 *     "\"client_name\": \"myapp\","
 *     "\"read_from\": \"PreferReplica\","
 *     "\"connection_retry_strategy\": {"
 *         "\"number_of_retries\": 5,"
 *         "\"factor\": 2,"
 *         "\"exponent_base\": 2"
 *     "},"
 *     "\"client_az\": \"us-west-2a\""
 * "}";
 * create_client_from_uri("valkey://localhost:6379", advanced_opts, &client_type, 0, 0, NULL);
 *
 * // TLS with custom CA certificates
 * const char* tls_opts = "{"
 *     "\"root_certs\": [\"-----BEGIN CERTIFICATE-----\\n...\"],"
 *     "\"client_cert\": \"-----BEGIN CERTIFICATE-----\\n...\","
 *     "\"client_key\": \"-----BEGIN PRIVATE KEY-----\\n...\""
 * "}";
 * create_client_from_uri("valkeys://secure.example.com:6380", tls_opts, &client_type, 0, 0, NULL);
 *
 * // Compression and periodic checks
 * const char* compression_opts = "{"
 *     "\"compression_config\": {"
 *         "\"enabled\": true,"
 *         "\"backend\": \"ZSTD\","
 *         "\"compression_level\": 3,"
 *         "\"min_compression_size\": 1024"
 *     "},"
 *     "\"periodic_checks\": {"
 *         "\"manual_interval\": {\"duration_in_sec\": 30}"
 *     "}"
 * "}";
 * create_client_from_uri("valkey://localhost:6379", compression_opts, &client_type, 0, 0, NULL);
 *
 * // AWS IAM authentication
 * const char* iam_opts = "{"
 *     "\"iam_credentials\": {"
 *         "\"cluster_name\": \"my-cluster\","
 *         "\"region\": \"us-east-1\","
 *         "\"service_type\": \"ELASTICACHE\","
 *         "\"refresh_interval_seconds\": 900"
 *     "}"
 * "}";
 * create_client_from_uri("valkey://my-cluster.aws.com:6379", iam_opts, &client_type, 0, 0, NULL);
 *
 * // Pre-subscribe to pub/sub channels
 * const char* pubsub_opts = "{"
 *     "\"pubsub_subscriptions\": {"
 *         "\"0\": [\"news\", \"updates\"],"  // Exact channels
 *         "\"1\": [\"events:*\"],"          // Pattern
 *         "\"2\": [\"shard-channel\"]"      // Sharded
 *     "}"
 * "}";
 * create_client_from_uri("valkey://localhost:6379", pubsub_opts, &client_type, 0, 0, NULL);
 *
 * // Client-side caching
 * const char* cache_opts = "{"
 *     "\"client_side_cache\": {"
 *         "\"max_cache_kb\": 2048,"
 *         "\"entry_ttl_ms\": 60000,"
 *         "\"eviction_policy\": \"LRU\","
 *         "\"enable_metrics\": true"
 *     "}"
 * "}";
 * create_client_from_uri("valkey://localhost:6379", cache_opts, &client_type, 0, 0, NULL);
 * ```
 *
 * # Safety
 *
 * * `uri_str` must be a valid null-terminated C string pointer.
 * * If `extra_options_json` is non-null, it must be a valid null-terminated C string containing valid JSON.
 * * `client_type` must be a valid pointer to a `ClientType`.
 * * If `pubsub_callback` is non-zero, it must be a valid function pointer that lives while the client is open/active.
 * * If `credential_provider` is non-null, the [`CredentialProviderCallback`] safety contract applies.
 */
const struct ConnectionResponse *create_client_from_uri(const char *uri_str,
                                                        const char *extra_options_json,
                                                        const struct ClientType *client_type,
                                                        PubSubCallback pubsub_callback,
                                                        uintptr_t client_id,
                                                        CredentialProviderCallback credential_provider);

/**
 * Closes the given `GlideClient`, freeing it from the heap.
 *
 * `client_adapter_ptr` is a pointer to a valid `GlideClient` returned in the `ConnectionResponse` from [`create_client`].
 *
 * With RDMA, this also revokes every region the client registered, as
 * `rdma_close_regions` does, and only logs a region that fails to close. It
 * does not free the regions: the caller still owns each one and frees it with
 * `free_rdma_region`.
 *
 * This is not a way to cancel a transfer, since it frees the client the
 * transfer may still be using. To cancel one, call `rdma_close_regions` from
 * another thread, and call this only once every `rdma_get` and `rdma_set` on
 * the client has returned.
 *
 * # Panics
 *
 * This function panics when called with a null `client_adapter_ptr`.
 *
 * # Safety
 *
 * * `close_client` can only be called once per client. Calling it twice is undefined behavior, since the address will be freed twice.
 * * `close_client` must be called after `free_connection_response` has been called to avoid creating a dangling pointer in the `ConnectionResponse`.
 * * `client_adapter_ptr` must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be valid until `close_client` is called.
 * * No `rdma_get`, `rdma_set`, `register_rdma_region`, or `rdma_close_regions`
 *   call on the client may be running or start after this is called.
 */
void close_client(const void *client_adapter_ptr);

/**
 * Deallocates a `ConnectionResponse`.
 *
 * This function also frees the contained error. If the contained error is a null pointer, the function returns and only the `ConnectionResponse` is freed.
 *
 * # Panics
 *
 * This function panics when called with a null `ConnectionResponse` pointer.
 *
 * # Safety
 *
 * * `free_connection_response` can only be called once per `ConnectionResponse`. Calling it twice is undefined behavior, since the address will be freed twice.
 * * `connection_response_ptr` must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `connection_response_ptr` must be valid until `free_connection_response` is called.
 * * The contained `connection_error_message` must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * The contained `connection_error_message` must be valid until `free_connection_response` is called and it must outlive the `ConnectionResponse` that contains it.
 */
void free_connection_response(struct ConnectionResponse *connection_response_ptr);

/**
 * Deallocates a `CommandResponse`.
 *
 * This function also frees the contained string_value and array_value. If the string_value and array_value are null pointers, the function returns and only the `CommandResponse` is freed.
 *
 * # Safety
 *
 * * `free_command_response` can only be called once per `CommandResponse`. Calling it twice is undefined behavior, since the address will be freed twice.
 * * `command_response_ptr` must be obtained from the `CommandResponse` returned in [`SuccessCallback`] from [`command`].
 * * `command_response_ptr` must be valid until `free_command_response` is called.
 */
void free_command_response(struct CommandResponse *command_response_ptr);

/**
 * Free an arena-allocated response tree in one shot.
 *
 * # Safety
 * `arena_ptr` must have been returned by `valkey_value_to_arena_response`.
 */
void free_response_arena(struct ResponseArena *arena_ptr);

/**
 * Executes a command.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`]. See the safety documentation of [`std::sync::Arc::from_raw`].
 * * `request_id` must be a request ID from the foreign language and must be valid until either `success_callback` or `failure_callback` is finished.
 * * `args` is an optional bytes pointers array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `args_len` is an optional bytes length array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `arg_count` the number of elements in `args` and `args_len`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `arg_count` must be 0 if `args` and `args_len` are null.
 * * `args` and `args_len` must either be both null or be both not null.
 * * `route_bytes` is an optional array of bytes that will be parsed into a Protobuf `Routes` object. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `route_bytes_len` is the number of bytes in `route_bytes`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `route_bytes_len` must be 0 if `route_bytes` is null.
 * * `span_ptr` is a valid pointer to [`Arc<GlideSpan>`], a span created by [`create_otel_span`] or `0`. The span must be valid until the command is finished.
 * * This function should only be called should with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *command(const void *client_adapter_ptr,
                              uintptr_t request_id,
                              enum RequestType command_type,
                              unsigned long arg_count,
                              const uintptr_t *args,
                              const unsigned long *args_len,
                              const uint8_t *route_bytes,
                              uintptr_t route_bytes_len,
                              uint64_t span_ptr);

/**
 * Same as [`command`], but a command sent to all nodes or all primaries whose
 * reply is a map keyed by node address (such as `INFO`) returns an entry for
 * every target node instead of failing on the first node error. A failed
 * node's entry is an `Error` response whose `int_value` is `Timeout` if the
 * node did not answer in time, `Disconnect` if the client lost its connection
 * to the node or could not connect to it, and `Unspecified` otherwise. A node
 * has not answered in time when it has not answered by the request timeout
 * minus a margin of a tenth of it, kept between 2 ms and 100 ms (a quarter of
 * it under 8 ms), and the call itself fails with a timeout if it has not
 * finished by the request timeout plus the same margin. Node failures fail the
 * call only when the client has no connection to any target node; otherwise
 * every target node gets an entry, even when all of them fail. Other routes
 * behave as with [`command`].
 *
 * # Safety
 *
 * Same contract as [`command`].
 */
struct CommandResult *command_with_partial_results(const void *client_adapter_ptr,
                                                   uintptr_t request_id,
                                                   enum RequestType command_type,
                                                   unsigned long arg_count,
                                                   const uintptr_t *args,
                                                   const unsigned long *args_len,
                                                   const uint8_t *route_bytes,
                                                   uintptr_t route_bytes_len,
                                                   uint64_t span_ptr);

/**
 * Executes a command, optionally copying a BulkString response directly into a
 * caller-provided buffer instead of returning it as a heap-allocated value.
 *
 * When `response_buf` is null (and `response_buf_len` is 0), behaves identically
 * to [`command`] — the response flows through the normal `execute_request` path.
 *
 * When `response_buf` is non-null, the response is written directly into the buffer:
 * - `response.string_value` = number of bytes written as a string, or Nil response for missing keys.
 * - Errors if the value exceeds `response_buf_len`.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`]. See the safety documentation of [`std::sync::Arc::from_raw`].
 * * `request_id` must be a request ID from the foreign language and must be valid until either `success_callback` or `failure_callback` is finished.
 * * `args` is an optional bytes pointers array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `args_len` is an optional bytes length array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `arg_count` the number of elements in `args` and `args_len`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `arg_count` must be 0 if `args` and `args_len` are null.
 * * `args` and `args_len` must either be both null or be both not null.
 * * `route_bytes` is an optional array of bytes that will be parsed into a Protobuf `Routes` object. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `route_bytes_len` is the number of bytes in `route_bytes`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `route_bytes_len` must be 0 if `route_bytes` is null.
 * * When non-null, `response_buf` must point to a writable buffer of at least `response_buf_len` bytes.
 * * `response_buf_len` must be 0 if `response_buf` is null.
 * * `span_ptr` is a valid pointer to [`Arc<GlideSpan>`], a span created by [`create_otel_span`] or `0`. The span must be valid until the command is finished.
 * * This function should only be called with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *command_with_buffer(const void *client_adapter_ptr,
                                          uintptr_t request_id,
                                          enum RequestType command_type,
                                          unsigned long arg_count,
                                          const uintptr_t *args,
                                          const unsigned long *args_len,
                                          const uint8_t *route_bytes,
                                          uintptr_t route_bytes_len,
                                          uint8_t *response_buf,
                                          uintptr_t response_buf_len,
                                          uint64_t span_ptr);

/**
 * MGET-style variant of [`command_with_buffer`] that writes each element of an
 * array response into its own caller-provided buffer (zero-copy multi-key GET).
 *
 * `response_bufs` / `response_buf_lens` are parallel arrays of
 * `response_buf_count` writable buffers; element `i` of the array response is
 * copied into buffer `i`. A `Nil` element (e.g. a missing key) leaves its
 * buffer untouched and is reported as a null response. The command response
 * carries the number of bytes written per element instead of the value bytes.
 *
 * Intended for commands whose reply is a flat array of bulk strings (e.g.
 * `MGET`) or a scalar bulk string. If an element's value is larger than its
 * buffer, the whole command fails with a client error. A null buffer entry, or
 * fewer buffers than reply elements, makes the affected elements fall back to a
 * normal heap-allocated response (no zero-copy) rather than erroring.
 *
 * # Safety
 * Same contract as [`command_with_buffer`]. When non-null, `response_bufs` and
 * `response_buf_lens` must each point to `response_buf_count` valid entries.
 * Each buffer must remain valid and writable until the command **completes**:
 * for sync clients that is until this call returns; for async clients it is
 * until the success/failure callback fires (the copy happens off-thread).
 */
struct CommandResult *command_with_buffers(const void *client_adapter_ptr,
                                           uintptr_t request_id,
                                           enum RequestType command_type,
                                           unsigned long arg_count,
                                           const uintptr_t *args,
                                           const unsigned long *args_len,
                                           const uint8_t *route_bytes,
                                           uintptr_t route_bytes_len,
                                           uint8_t *const *response_bufs,
                                           const uintptr_t *response_buf_lens,
                                           uintptr_t response_buf_count,
                                           uint64_t span_ptr);

/**
 * Allows the client to request a cluster scan command to be executed.
 *
 * `client_adapter_ptr` is a pointer to a valid `GlideClusterClient` returned in the `ConnectionResponse` from [`create_client`].
 * `request_id` is a unique identifier for a valid payload buffer which is created in the client.
 * `cursor` is a cursor string.
 * `arg_count` keeps track of how many option arguments are passed in the client.
 * `args` is a pointer to C string representation of the string args.
 * `args_len` is a pointer to the lengths of the C string representation of the string args.
 * `success_callback` is the callback that will be called when a command succeeds.
 * `failure_callback` is the callback that will be called when a command fails.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be valid until `close_client` is called.
 * * `request_id` must be valid until it is passed in a call to [`free_command_response`].
 * * `cursor` must not be null. It must point to a valid C string ([`CStr`]). See the safety documentation of [`CStr::from_ptr`].
 * * `cursor` must remain valid until the end of this call. The caller is responsible for freeing the memory allocated for this string.
 * * Both the `success_callback` and `failure_callback` function pointers need to live while the client is open/active. The caller is responsible for freeing both callbacks.
 */
struct CommandResult *request_cluster_scan(const void *client_adapter_ptr,
                                           uintptr_t request_id,
                                           const char *cursor,
                                           unsigned long arg_count,
                                           const uintptr_t *args,
                                           const unsigned long *args_len);

/**
 * Remove a cluster scan cursor from the container.
 *
 * `cursor_id` is the cursor ID returned by a previous cluster scan operation.
 *
 * # Safety
 * * `cursor_id` must point to a valid C string.
 */
void remove_cluster_scan_cursor(const char *cursor_id);

/**
 * Allows the client to request an update to the connection password.
 *
 * `client_adapter_ptr` is a pointer to a valid `GlideClusterClient` returned in the `ConnectionResponse` from [`create_client`].
 * `request_id` is a unique identifier for a valid payload buffer which is created in the client.
 * `password` is a pointer to C string representation of the password.
 * `immediate_auth` is a boolean flag to indicate if the password should be updated immediately.
 * `success_callback` is the callback that will be called when a command succeeds.
 * `failure_callback` is the callback that will be called when a command fails.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be valid until `close_client` is called.
 * * `request_id` must be valid until it is passed in a call to [`free_command_response`].
 * * Both the `success_callback` and `failure_callback` function pointers need to live while the client is open/active. The caller is responsible for freeing both callbacks.
 */
struct CommandResult *update_connection_password(const void *client_adapter_ptr,
                                                 uintptr_t request_id,
                                                 const char *password,
                                                 bool immediate_auth);

/**
 * Manually refresh the IAM authentication token.
 *
 * This function triggers an immediate refresh of the IAM token and updates the connection.
 * It is only available if the client was created with IAM authentication.
 *
 * # Parameters
 *
 * * `client_adapter_ptr`: Pointer to a valid client returned from [`create_client`].
 * * `request_id`: Unique identifier for a valid payload buffer created in the calling language.
 *
 * # Returns
 *
 * * A pointer to a [`CommandResult`] containing "OK" on success, or an error if:
 *   - The client is not using IAM authentication
 *   - Token generation fails
 *   - Authentication with the new token fails
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`].
 * * `request_id` must be valid until it is passed in a call to [`free_command_response`].
 * * This function should only be called with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *refresh_iam_token(const void *client_adapter_ptr,
                                        uintptr_t request_id);

/**
 * Get cache metrics for the client.
 *
 * This function retrieves cache performance metrics such as hit rate, miss rate,
 * entry count, evictions, expirations and total lookups based on the specified metrics type.
 *
 * # Parameters
 *
 * * `client_adapter_ptr`: Pointer to a valid client returned from [`create_client`].
 * * `request_id`: Unique identifier for a valid payload buffer created in the calling language.
 * * `metrics_type`: Integer representing the type of cache metrics to retrieve:
 *   - 0: HitRate - Cache hit rate as a double (0.0 to 1.0)
 *   - 1: MissRate - Cache miss rate as a double (0.0 to 1.0)
 *   - 2: EntryCount - Number of entries in cache as an integer
 *   - 3: Evictions - Number of cache evictions as an integer
 *   - 4: Expirations - Number of cache expirations as an integer
 *   - 5: TotalLookups - Total cache lookups as an integer
 *
 * # Returns
 *
 * * A pointer to a [`CommandResult`] containing the requested metric value on success, or an error if:
 *   - Client-side caching is not enabled
 *   - Metrics tracking is disabled
 *   - Invalid metrics type is specified
 *   - Client is closed or invalid
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`].
 * * `request_id` must be valid until it is passed in a call to [`free_command_response`].
 * * This function should only be called with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *get_cache_metrics(const void *client_adapter_ptr,
                                        uintptr_t request_id,
                                        int32_t metrics_type);

/**
 * Executes a Lua script.
 *
 * # Parameters
 *
 * * `client_adapter_ptr`: Pointer to a valid `GlideClusterClient` returned from [`create_client`].
 * * `request_id`: Unique identifier for a valid payload buffer created in the calling language.
 * * `hash`: SHA1 hash of the script for script caching.
 * * `keys_count`: Number of keys in the keys array.
 * * `keys`: Array of keys used by the script.
 * * `keys_len`: Array of lengths for each key.
 * * `args_count`: Number of arguments in the args array.
 * * `args`: Array of arguments to pass to the script.
 * * `args_len`: Array of lengths for each argument.
 * * `route_bytes`: Optional array of bytes for routing information.
 * * `route_bytes_len`: Length of the route_bytes array.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`].
 * * `request_id` must be valid until either `success_callback` or `failure_callback` is finished.
 * * `hash` must be a valid null-terminated C string.
 * * `keys` is an optional bytes pointers array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `keys_len` is an optional bytes length array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `keys_count` must be 0 if `keys` and `keys_len` are null.
 * * `keys` and `keys_len` must either be both null or be both not null.
 * * `args` is an optional bytes pointers array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `args_len` is an optional bytes length array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `args_count` must be 0 if `args` and `args_len` are null.
 * * `args` and `args_len` must either be both null or be both not null.
 * * `route_bytes` is an optional array of bytes that will be parsed into a Protobuf `Routes` object. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `route_bytes_len` is the number of bytes in `route_bytes`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `route_bytes_len` must be 0 if `route_bytes` is null.
 * * `span_ptr` is a valid pointer to [`Arc<GlideSpan>`], a span created by [`create_otel_span`] or `0`. The span must be valid until the command is finished.
 * * This function should only be called with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *invoke_script(const void *client_adapter_ptr,
                                    uintptr_t request_id,
                                    const char *hash,
                                    unsigned long keys_count,
                                    const uintptr_t *keys,
                                    const unsigned long *keys_len,
                                    unsigned long args_count,
                                    const uintptr_t *args,
                                    const unsigned long *args_len,
                                    const uint8_t *route_bytes,
                                    uintptr_t route_bytes_len,
                                    uint64_t span_ptr);

/**
 * Execute a batch.
 *
 * # Safety
 * * `client_ptr` must not be `null`.
 * * `client_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`]. See the safety documentation of [`Box::from_raw`].
 * * This function should only be called should with a pointer created by [`create_client`], before [`close_client`] was called with the pointer.
 * * `batch_ptr` must not be `null`.
 * * `batch_ptr` must be able to be safely casted to a valid [`BatchInfo`]. See the safety documentation of [`create_pipeline`].
 * * `options_ptr` could be `null`, but if it is not `null`, it must be a valid [`BatchOptionsInfo`] pointer. See the safety documentation of [`get_pipeline_options`].
 */
struct CommandResult *batch(const void *client_ptr,
                            uintptr_t callback_index,
                            const struct BatchInfo *batch_ptr,
                            bool raise_on_error,
                            const struct BatchOptionsInfo *options_ptr,
                            uint64_t span_ptr);

/**
 * Creates an OpenTelemetry span with the given name and returns a pointer to the span as u64.
 */
uint64_t create_otel_span(enum RequestType request_type);

/**
 * Creates an OpenTelemetry span with a fixed name "batch" and returns a pointer to the span as u64.
 *
 */
uint64_t create_batch_otel_span(void);

/**
 * Creates an OpenTelemetry batch span with a parent span and returns a pointer to the span as u64.
 * This function creates a child span with the name "Batch" under the provided parent span.
 * Returns 0 on failure.
 *
 * # Parameters
 * * `parent_span_ptr`: A u64 pointer to the parent span created by create_otel_span, create_named_otel_span, or create_batch_otel_span
 *
 * # Returns
 * * A u64 pointer to the created child batch span, or 0 if creation fails
 *
 * # Safety
 * * `parent_span_ptr` must be a valid pointer to a [`Arc<GlideSpan>`] span created by [`create_otel_span`], [`create_named_otel_span`], or [`create_batch_otel_span`], or 0.
 * * If `parent_span_ptr` is 0 or invalid, the function will create an independent batch span as fallback.
 */
uint64_t create_batch_otel_span_with_parent(uint64_t parent_span_ptr);

/**
 * Creates an OpenTelemetry span with a custom name and returns a pointer to the span as u64.
 * This function is intended for creating parent spans that can be used with create_otel_span_with_parent.
 * Returns 0 on failure.
 *
 * # Parameters
 * * `span_name`: A null-terminated C string containing the name for the span
 *
 * # Returns
 * * A u64 pointer to the created span, or 0 if creation fails
 *
 * # Safety
 * * `span_name` must be a valid pointer to a null-terminated C string
 * * The string must be valid UTF-8
 * * The caller is responsible for eventually calling drop_otel_span with the returned pointer
 */
uint64_t create_named_otel_span(const char *span_name);

/**
 * Creates an OpenTelemetry span with the given request type as a child of the provided parent span.
 * Returns a pointer to the child span as u64, or 0 on failure.
 *
 * # Parameters
 * * `request_type`: The type of request to create a span for
 * * `parent_span_ptr`: A pointer to the parent span (created by create_otel_span or create_named_otel_span)
 *
 * # Returns
 * * A u64 pointer to the created child span, or 0 if creation fails
 *
 * # Safety
 * * `parent_span_ptr` must be a valid pointer to a [`Arc<GlideSpan>`] span created by [`create_otel_span`], [`create_named_otel_span`], or [`create_batch_otel_span`], or 0.
 * * If `parent_span_ptr` is 0 or invalid, the function will create an independent span as fallback.
 */
uint64_t create_otel_span_with_parent(enum RequestType request_type,
                                      uint64_t parent_span_ptr);

/**
 * Creates an OpenTelemetry span with the given request type as a child of a remote span context.
 * Invalid remote context falls back to creating an independent span.
 *
 * # Safety
 * * `trace_id`, `span_id`, and `trace_state` may be null.
 * * Any non-null string pointer must point to a valid, null-terminated UTF-8 C string.
 */
uint64_t create_otel_span_with_trace_context(enum RequestType request_type,
                                             const char *trace_id,
                                             const char *span_id,
                                             uint8_t trace_flags,
                                             const char *trace_state);

/**
 * Creates an OpenTelemetry span with a custom name as a child of a remote span context.
 * Invalid remote context falls back to creating an independent span.
 * Returns 0 if `span_name` is rejected.
 *
 * This is the remote context counterpart of [`create_named_otel_span`], for callers that
 * name spans themselves rather than deriving the name from a [`RequestType`].
 *
 * # Safety
 * * `span_name`, `trace_id`, `span_id`, and `trace_state` may be null.
 * * Any non-null string pointer must point to a valid, null-terminated UTF-8 C string.
 * * The caller is responsible for eventually calling [`drop_otel_span`] with the returned pointer.
 */
uint64_t create_named_otel_span_with_trace_context(const char *span_name,
                                                   const char *trace_id,
                                                   const char *span_id,
                                                   uint8_t trace_flags,
                                                   const char *trace_state);

/**
 * Creates an OpenTelemetry batch span as a child of a remote span context.
 * Invalid remote context falls back to creating an independent batch span.
 *
 * # Safety
 * * `trace_id`, `span_id`, and `trace_state` may be null.
 * * Any non-null string pointer must point to a valid, null-terminated UTF-8 C string.
 */
uint64_t create_batch_otel_span_with_trace_context(const char *trace_id,
                                                   const char *span_id,
                                                   uint8_t trace_flags,
                                                   const char *trace_state);

/**
 * Drops an OpenTelemetry span given its pointer as u64.
 *
 * # Safety
 * * `span_ptr` must be a valid pointer to a [`Arc<GlideSpan>`] span created by [`create_otel_span`] or `0`.
 */
void drop_otel_span(uint64_t span_ptr);

/**
 * Initializes OpenTelemetry with the given configuration.
 *
 * # Safety
 * * `open_telemetry_config` and its underlying traces and metrics pointers must be valid until the function returns.
 */
const char *init_open_telemetry(const struct OpenTelemetryConfig *open_telemetry_config);

/**
 * Frees a C string.
 *
 * # Safety
 * * `s` must be a valid pointer to a C string or `null`.
 */
void free_c_string(char *s);

/**
 * Logs a message using the logger backend.
 *
 * # Parameters
 *
 * * `level` - The severity level of the current message (e.g., Error, Warn, Info).
 * * `identifier` - A pointer to a null-terminated C string identifying the source of the log message.
 * * `message` - A pointer to a null-terminated C string containing the actual log message.
 *
 * # Safety
 *
 *  The returned pointer must be freed using [`free_log_result`].
 *
 * * `identifier` must be a valid, non-null pointer to a null-terminated UTF-8 encoded C string.
 * * `message` must be a valid, non-null pointer to a null-terminated UTF-8 encoded C string.
 *
 * # Note
 *
 * The caller (Python Sync wrapper, Go wrapper, etc.) is responsible for filtering log messages according to the logger's current log level.
 * This function will log any message it receives.
 */
struct LogResult *glide_log(enum Level level,
                            const char *identifier,
                            const char *message);

/**
 * Initializes the logger with the provided log level and optional log file path.
 *
 * Success is indicated by a `LogResult` with a null `log_error` field and the actual
 * log level set in the `level` field. Failure is indicated by a `LogResult` with a non-null
 * `log_error` field containing an error message, and the `level` field should be ignored.
 *
 * # Parameters
 *
 * * `level` - A pointer to a `Level` enum value that sets the maximum log level. If null, a WARN level will be used.
 * * `file_name` - A pointer to a null-terminated C string representing the desired log file path.
 *
 * # Returns
 *
 * A pointer to a `LogResult` struct containing either:
 * - Success: `log_error` is null, `level` contains the actual log level that was set
 * - Error: `log_error` contains the error message, `level` should be ignored
 *
 *
 * # Safety
 *
 * The returned pointer must be freed using [`free_log_result`].
 *
 * * `level` may be null. If not null, it must point to a valid instance of the `Level` enum.
 * * `file_name` may be null. If not null, it must point to a valid, null-terminated C string.
 *   If the string contains invalid UTF-8, an error will be returned instead of panicking.
 */
struct LogResult *init(const enum Level *level,
                       const char *file_name);

/**
 * Frees a log result.
 *
 * This function deallocates a `LogResult` struct and any error message it contains.
 *
 * # Parameters
 *
 * * `result_ptr` - A pointer to the `LogResult` to free, or null.
 *
 * # Safety
 *
 * * `result_ptr` must be a valid pointer to a `LogResult` returned by [`glide_log`] or [`init`], or null.
 * * This function must be called exactly once for each `LogResult`.
 */
void free_log_result(struct LogResult *result_ptr);

/**
 * Get compression and connection statistics.
 *
 * Returns a `Statistics` struct containing current telemetry data.
 * This function is thread-safe and can be called at any time.
 *
 * # Returns
 *
 * A `Statistics` struct with the current statistics values.
 */
struct Statistics get_statistics(void);

/**
 * Returns the smallest value accepted for the compression `min_compression_size` setting.
 *
 * This constant is the lower bound for the configurable minimum compression size; the default
 * threshold is 64 bytes. It is calculated as `HEADER_SIZE + 1` to ensure that compressed data is
 * always larger than just the compression header itself.
 *
 * This function allows language bindings to validate compression configuration without
 * hardcoding the constant, ensuring consistency with the Rust core implementation.
 *
 * # Returns
 *
 * The smallest accepted `min_compression_size` in bytes (currently 6 bytes: 5-byte header + 1 byte
 * data).
 */
unsigned long get_min_compressed_size(void);

/**
 * Register a pubsub callback for an existing client.
 *
 * # Safety
 * * `client_adapter_ptr` must be a valid client pointer from create_client
 * * `pubsub_callback` must be a valid function pointer that lives while the client is active
 */
const char *register_pubsub_callback(const void *client_adapter_ptr,
                                     PubSubCallback pubsub_callback);

/**
 * Unregister pubsub callback for a client.
 *
 * # Safety
 * * `client_adapter_ptr` must be a valid client pointer from create_client
 */
const char *unregister_pubsub_callback(const void *client_adapter_ptr);

/**
 * Create a MonitorClient connected to the first address in `connection_request_bytes`.
 *
 * Returns a `ConnectionResponse`. On success, `conn_ptr` is the monitor client handle
 * and `connection_error_message` is null. On failure, `conn_ptr` is null and
 * `connection_error_message` contains the error. The caller must free the returned
 * `ConnectionResponse` by calling `free_connection_response`.
 *
 * # Safety
 * - `connection_request_bytes` must point to `connection_request_len` valid bytes
 *   containing a serialized `ConnectionRequest` protobuf.
 * - `monitor_callback` must be a valid function pointer that remains valid for the
 *   lifetime of the returned client.
 * - The returned `ConnectionResponse` must be freed with `free_connection_response`.
 */
const struct ConnectionResponse *create_monitor_client(const uint8_t *connection_request_bytes,
                                                       uintptr_t connection_request_len,
                                                       MonitorCallback monitor_callback);

/**
 * Stop and free a MonitorClient created by `create_monitor_client`.
 *
 * # Safety
 * - `client_ptr` must be a `conn_ptr` returned by `create_monitor_client`.
 * - Must not be called more than once for the same pointer. Calling it twice
 *   is undefined behaviour (double-free). The caller is responsible for
 *   nulling or discarding the pointer after this call.
 * - Must not be called concurrently with any active monitor callback.
 */
void close_monitor_client(const void *client_ptr);

/**
 * Execute a command with routing using a [`RouteInfo`] C-struct pointer
 * instead of protobuf-encoded route bytes.
 *
 * Behaves identically to [`command_with_buffer`] otherwise, including the
 * buffer-response behavior: when `response_buf` is null, the response flows
 * through the normal `execute_request` path; when non-null, the response is
 * written directly into the buffer.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must not be `null` and must be obtained from the `ConnectionResponse` returned from [`create_client`].
 * * `client_adapter_ptr` must be able to be safely casted to a valid [`Arc<ClientAdapter>`] via [`Arc::from_raw`]. See the safety documentation of [`std::sync::Arc::from_raw`].
 * * `request_id` must be a request ID from the foreign language and must be valid until either `success_callback` or `failure_callback` is finished.
 * * `args` is an optional bytes pointers array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `args_len` is an optional bytes length array. The array must be allocated by the caller and subsequently freed by the caller after this function returns.
 * * `arg_count` the number of elements in `args` and `args_len`. It must also not be greater than the max value of a signed pointer-sized integer.
 * * `arg_count` must be 0 if `args` and `args_len` are null.
 * * `args` and `args_len` must either be both null or be both not null.
 * * `route_info` could be `null`, which means no route (equivalent to an unset `route_bytes`); if not `null`, it must be a valid pointer to a [`RouteInfo`] struct for the duration of this call.
 * * When non-null, `response_buf` must point to a writable buffer of at least `response_buf_len` bytes.
 * * `response_buf_len` must be 0 if `response_buf` is null.
 * * `span_ptr` is a valid pointer to [`Arc<GlideSpan>`], a span created by [`create_otel_span`] or `0`. The span must be valid until the command is finished.
 * * This function should only be called with a `client_adapter_ptr` created by [`create_client`], before [`close_client`] was called with the pointer.
 */
struct CommandResult *command_with_route_info(const void *client_adapter_ptr,
                                              uintptr_t request_id,
                                              enum RequestType command_type,
                                              unsigned long arg_count,
                                              const uintptr_t *args,
                                              const unsigned long *args_len,
                                              const struct RouteInfo *route_info,
                                              uint8_t *response_buf,
                                              uintptr_t response_buf_len,
                                              uint64_t span_ptr);

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Create a new client-instance pool.
 *
 * Creates pooled clients of the specified type. All languages use this single
 * entry point — pass the appropriate ClientType:
 * - Python sync/Ruby: `ClientType { tag: SyncClient }`
 * - Go/Java: `ClientType { tag: AsyncClient, success_callback, failure_callback }`
 * - Python async: `ClientType { tag: AsyncClient }` with pipe (no callbacks needed)
 *
 * Returns pool_id (positive) on success, -1 on invalid config, -2 on other errors.
 *
 * # Safety
 * `connection_request_ptr` must point to `connection_request_len` valid bytes.
 * `client_type` must be a valid pointer to a `ClientType`.
 */
int64_t glide_pool_create(uint32_t max_size,
                          uint32_t min_idle,
                          uint64_t idle_timeout_ms,
                          uint64_t request_timeout_ms,
                          uint64_t abandon_timeout_ms,
                          const uint8_t *connection_request_ptr,
                          uintptr_t connection_request_len,
                          const struct ClientType *client_type);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Non-blocking acquire. Returns the borrow's lease id >= 0 (see
 * [`glide_pool_lease_client`]), -1 if closed, -3 if exhausted, -2 if invalid pool.
 */
int64_t glide_pool_try_acquire(uint64_t pool_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Blocking acquire with timeout. Waits on a condvar until a client becomes
 * available or the timeout expires.
 *
 * Returns the borrow's lease id >= 0 on success, -1 on timeout, -2 on invalid pool.
 * This eliminates the polling loop in language bindings — single FFI call
 * instead of N retries.
 */
int64_t glide_pool_acquire_blocking(uint64_t pool_id, uint64_t timeout_ms);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Release a borrow back to the pool. The lease ends before this returns; the
 * connection-state reset is a server round-trip, so it runs on the pool
 * runtime and the client rejoins idle when that finishes. A lease whose
 * borrow already ended is ignored.
 */
int32_t glide_pool_release(uint64_t pool_id, uint64_t lease_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Destroy a pool.
 */
int32_t glide_pool_destroy(uint64_t pool_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * The `ClientAdapter` of a current borrow, for `command()` dispatch, or null
 * once that borrow has ended. Writes the pooled client's id (its pipe
 * client id) to `client_id_out`.
 *
 * The pointer carries its own reference, so the adapter outlives a pool
 * discard while the binding still holds it; give it back once with
 * [`glide_pool_release_client_ref`].
 *
 * # Safety
 * `client_id_out` must be null or point to a writable `u64`.
 */
const void *glide_pool_lease_client(uint64_t pool_id, uint64_t lease_id, uint64_t *client_id_out);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Give back a reference taken by [`glide_pool_lease_client`].
 *
 * # Safety
 * `adapter_ptr` must come from `glide_pool_lease_client` and be given back once.
 */
void glide_pool_release_client_ref(const void *adapter_ptr);
#endif

#if defined(GLIDE_POOL_SUPPORT)
struct PoolMetrics glide_pool_metrics(uint64_t pool_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Execute a command on a scoped connection (async — non-blocking, fires callback).
 *
 * Same wire format as `glide_scope_execute`, but returns immediately and calls
 * `success_callback(request_id, response)` or `failure_callback(request_id, error, type)`
 * when the command completes.
 *
 * Suitable for Go/Java where blocking an OS thread is expensive.
 *
 * # Safety
 * `command_ptr` must point to `command_len` valid bytes.
 * `success_callback` and `failure_callback` must be valid function pointers.
 */
int32_t glide_scope_execute_async(uint64_t scope_id,
                                  const uint8_t *command_ptr,
                                  uintptr_t command_len,
                                  uintptr_t request_id,
                                  SuccessCallback success_callback,
                                  FailureCallback failure_callback);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Acquire a scope from the client's scope pool (async — non-blocking, fires callback).
 *
 * Waits inside the core for up to `timeout_ms` for a retryable cause to clear.
 * The success response is an `Int` holding the scope id. The error type is
 * `Timeout` when the deadline passes, `Disconnect` when the parent client is
 * closed, `Unspecified` for a configuration problem the message describes.
 *
 * The timeout watchdog is armed one second past `timeout_ms` as a backstop, so
 * a deadline still fires when the runtime is too starved to run the core's
 * timer; the callback then carries a `Timeout` without the core's cause text.
 * Delivering that callback needs one poll of this task, so the backstop helps
 * while any worker is alive and cannot help a fully stalled runtime.
 *
 * Returns 0 once the acquire is queued; -2 if the arguments are invalid, in which
 * case no callback fires.
 *
 * `routing_slot` is read only when `has_routing_slot` is true; it is then the
 * cluster hash slot the scope's commands must target. When `has_routing_slot` is
 * false the caller supplied no routing key and the slot is ignored (any primary is
 * acceptable), mirroring the `has_timeout`/`has_sample_percentage` optional-field
 * convention elsewhere in this ABI.
 *
 * # Safety
 * `connection_request_ptr` must point to `connection_request_len` valid bytes.
 * `success_callback` and `failure_callback` must be valid function pointers.
 */
int32_t glide_scope_acquire_async(uint64_t client_id,
                                  const uint8_t *connection_request_ptr,
                                  uintptr_t connection_request_len,
                                  bool has_routing_slot,
                                  uint16_t routing_slot,
                                  uint64_t timeout_ms,
                                  uintptr_t request_id,
                                  SuccessCallback success_callback,
                                  FailureCallback failure_callback);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Acquire a scope and deliver the outcome as a frame on the shared async pipe.
 *
 * Same acquire as [`glide_scope_acquire_async`]; only the delivery differs.
 * The Python async client reads every command result from the pipe on its
 * event loop, so an acquire delivered the same way costs no thread while it
 * waits, and the deadline is core's alone. Blocking on an executor thread
 * instead puts a second queue in front of core's: once every worker in the
 * executor is parked in an acquire, the next caller waits for a thread before
 * its deadline even starts. The success frame carries an `Int` response whose
 * value is the scope id, built in an arena so the reader frees it with
 * `free_response_arena`; the error frame carries core's error type and
 * message.
 *
 * Returns 0 once the acquire is queued; -2 if the arguments are invalid; -3 if
 * no pipe is registered (`init_async_pipe` has not run), in which case no
 * frame is written.
 *
 * # Safety
 * `connection_request_ptr` must point to `connection_request_len` valid bytes.
 */
int32_t glide_scope_acquire_pipe(uint64_t client_id,
                                 const uint8_t *connection_request_ptr,
                                 uintptr_t connection_request_len,
                                 bool has_routing_slot,
                                 uint16_t routing_slot,
                                 uint64_t timeout_ms,
                                 uintptr_t request_id,
                                 uint64_t pipe_client_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Acquire a scope from the client's scope pool (synchronous — blocks until result).
 *
 * Same semantics as [`glide_scope_acquire_async`], returned as a `CommandResult`
 * whose `response` is an `Int` holding the scope id, or whose `command_error`
 * carries the failure. Used by the Python sync client. Because the calling
 * thread polls the future itself, the watchdog backstop returns here even when
 * every runtime worker is stalled.
 *
 * # Safety
 * `connection_request_ptr` must point to `connection_request_len` valid bytes.
 * The returned pointer must be freed by the caller via `free_command_result`.
 */
struct CommandResult *glide_scope_acquire_blocking(uint64_t client_id,
                                                   const uint8_t *connection_request_ptr,
                                                   uintptr_t connection_request_len,
                                                   bool has_routing_slot,
                                                   uint16_t routing_slot,
                                                   uint64_t timeout_ms);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Release a scope back to the pool. Waits for the pool lock; the scope is
 * back in idle (or discarded) when this returns. A dirty connection's cleanup
 * round-trip still runs on the pool runtime afterwards.
 *
 * Returns 0 on success, -1 on error (invalid scope/client).
 */
int32_t glide_scope_release(uint64_t scope_id, uint64_t client_id);
#endif

#if defined(GLIDE_POOL_SUPPORT)
/**
 * Execute a command on a scoped connection (synchronous — blocks until result).
 *
 * Used by Python async scopes via `run_in_executor` (blocking FFI call in a thread pool).
 * Go uses `glide_scope_execute_async` instead.
 *
 * # Safety
 * `command_ptr` must point to `command_len` valid bytes.
 * The returned pointer must be freed by the caller via `free_command_result`.
 */
struct CommandResult *glide_scope_execute(uint64_t scope_id,
                                          const uint8_t *command_ptr,
                                          uintptr_t command_len);
#endif

/**
 * Whether this build has RDMA compiled in via the `rdma` feature.
 */
bool rdma_available(void);

/**
 * Whether this build has RDMA compiled in and can load a compatible libfabric
 * on this machine.
 *
 * It does not look for fabric hardware, so creating a client can still fail,
 * for example with efa-direct on a machine without an EFA device.
 */
bool rdma_usable(void);

/**
 * CRC-32c of `length` bytes at `data`.
 *
 * # Returns
 *
 * True with the checksum in `out`. False when this build has no RDMA support,
 * or when the arguments do not describe readable bytes, leaving `out` untouched.
 *
 * # Safety
 *
 * * `data` must point to `length` initialized bytes, or be null when `length`
 *   is 0.
 * * `out` must point to a writable `uint32_t`.
 */
bool rdma_checksum(const uint8_t *data, uintptr_t length, uint32_t *out);

/**
 * Register caller-owned memory so the server can transfer data into or out of it.
 *
 * # Returns
 *
 * A [`RdmaRegistration`] the caller frees with [`free_rdma_registration`]. On
 * success it carries a region the caller frees with [`free_rdma_region`].
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be a pointer from [`create_client`] that
 *   [`close_client`] has not been called on.
 * * `memory` must point to `length` writable, initialized bytes.
 * * The allocation must stay alive and at the same address until
 *   [`free_rdma_region`] says it may be freed.
 * * The caller may read and write the memory through its own pointer between
 *   transfers, for example to fill a window before [`rdma_set`] or read one
 *   after [`rdma_get`], but not while either is running on this region; see
 *   [`rdma_get`].
 * * The returned pointer must be freed with [`free_rdma_registration`].
 */
struct RdmaRegistration *register_rdma_region(const void *client_adapter_ptr,
                                              uint8_t *memory,
                                              uintptr_t length);

/**
 * Register caller-owned CUDA memory so the server can
 * transfer data into or out of it directly, without a copy through host memory.
 *
 * The client must have been created with `device_memory` set in its RDMA
 * configuration. Nothing in this library reads or writes the memory, so on the
 * region it returns:
 *
 * * [`rdma_set`] refuses [`RdmaSetChecksumMode::Compute`]; pass `Skip`, or
 *   `Known` with a CRC-32c the caller computed.
 * * [`rdma_get`] does not check the bytes that landed: [`RdmaResult::checksum`]
 *   is the server's CRC-32c of them, for the caller to check if it wants to.
 *
 * The NIC reaches the memory directly, and nothing here synchronizes with the
 * device:
 *
 * * Device work that writes a window must have finished before [`rdma_set`] of
 *   it, for example by synchronizing its stream. `cudaMemset`, or `cudaMemcpy`
 *   from pageable host memory, can return before their writes land, unless the
 *   allocation has `CU_POINTER_ATTRIBUTE_SYNC_MEMOPS` set.
 * * Device work must not touch a window while [`rdma_get`] of it runs. Device
 *   work that reads the landed bytes must be submitted after it returns, since
 *   work already running may see stale ones. On a device whose
 *   `CU_DEVICE_ATTRIBUTE_GPU_DIRECT_RDMA_WRITES_ORDERING` does not order them, the
 *   caller first calls `cuFlushGPUDirectRDMAWrites`, which is a no-op where the
 *   device does.
 *
 * Every other function takes the region as it takes one from
 * [`register_rdma_region`], and [`free_rdma_region`] frees it.
 *
 * Make the primary context of the memory's GPU current on the calling thread
 * first, for example with `cudaSetDevice`. libfabric uses that context to look up
 * the memory and never sets one itself.
 *
 * Without it, registration over dmabuf fails, and libfabric logs
 * `CUDA_ERROR_INVALID_CONTEXT`. libfabric 2.6.0 also fails when another GPU's
 * context is current. After a failed dmabuf registration, libfabric may stop using
 * dmabuf for the rest of the process. The peer memory path
 * (`FI_HMEM_CUDA_USE_DMABUF=0`) does not need a context.
 *
 * # Returns
 *
 * As [`register_rdma_region`].
 *
 * # Safety
 *
 * As [`register_rdma_region`], except that `memory` must point to `length` bytes
 * of CUDA device memory, such as from `cudaMalloc`, rather than host memory, and
 * the caller must not write it while a transfer of it runs. Which GPU it is on
 * needs no argument: CUDA's unified addressing makes the pointer name it.
 */
struct RdmaRegistration *register_rdma_cuda_region(const void *client_adapter_ptr,
                                                   uint8_t *memory,
                                                   uintptr_t length);

/**
 * Read a value directly into the `[offset, offset + length)` window of a
 * registered region.
 *
 * Has no timeout, waits for the server to complete the transfer so memory
 * is not left in an undefined state. Because it blocks the calling thread, a
 * call from a thread running a tokio runtime is rejected and the region stays
 * usable.
 *
 * To cancel a transfer, call [`rdma_close_regions`] from another thread to
 * revoke registered regions so the server can no longer reach them. This call
 * then returns shortly after, with [`RdmaResult::region_closed`] set. Bytes that
 * landed before the revoke stay, so the window then holds an unknown mix of old
 * and new bytes. The region cannot be used for another transfer; free it with
 * [`free_rdma_region`], but only once this call has returned. Do not cancel with
 * [`close_client`]: it frees the client, which this call may still be using.
 *
 * If libfabric cannot close the region, [`rdma_close_regions`] cannot cancel
 * this call, which keeps waiting until the server replies or the connection
 * fails; see [`rdma_close_regions`].
 *
 * After an error the server sent, or one raised before the command was sent
 * such as reaching the in-flight request limit, the region can be used again.
 * If the transfer ends any other way, such as a lost connection, the server
 * might still be using the memory, so the region is revoked first and cannot
 * be used again either. [`RdmaResult::region_closed`] says which happened.
 *
 * On a region from [`register_rdma_cuda_region`], the landed bytes are not
 * checked against the server's checksum; see there.
 *
 * # Returns
 *
 * A [`RdmaResult`] the caller frees with [`free_rdma_result`].
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be a pointer from [`create_client`] that
 *   [`close_client`] has not been called on, and [`close_client`] must not be
 *   called on it until this call returns.
 * * `key` must point to `key_len` initialized bytes, which must stay valid for
 *   the duration of the call.
 * * `region` must be a region from [`register_rdma_region`] or
 *   [`register_rdma_cuda_region`] that [`free_rdma_region`] has not been
 *   called on, and no other thread may use it for the duration of the call.
 * * The caller must not read or write the region's memory until this call
 *   returns. If it returns with [`RdmaResult::region_closed`] set, the server
 *   may still write into the memory until [`free_rdma_region`] says it may be
 *   freed, so the bytes there cannot be relied on.
 * * The returned pointer must be freed with [`free_rdma_result`].
 */
struct RdmaResult *rdma_get(const void *client_adapter_ptr,
                            const uint8_t *key,
                            uintptr_t key_len,
                            struct RdmaRegion *region,
                            uintptr_t offset,
                            uintptr_t length);

/**
 * Store a value the server reads directly out of the
 * `[offset, offset + length)` window of a registered region.
 *
 * Like [`rdma_get`], it has no timeout, and calling [`rdma_close_regions`] from
 * another thread cancels it, with the same rules for freeing the region
 * afterwards.
 *
 * `checksum_mode` decides whether the server checks the bytes it read before
 * storing them; see [`RdmaSetChecksumMode`]. `checksum` is read only for
 * [`RdmaSetChecksumMode::Known`]. A mismatch fails with the server's error,
 * stores nothing, and leaves the region usable.
 *
 * # Returns
 *
 * A [`RdmaResult`] the caller frees with [`free_rdma_result`].
 *
 * # Safety
 *
 * Same contract as [`rdma_get`]. The region is read, not written, but the
 * caller must still hold it exclusively and leave its memory alone for the
 * duration of the call.
 * `checksum_mode` must be one of the [`RdmaSetChecksumMode`] values.
 */
struct RdmaResult *rdma_set(const void *client_adapter_ptr,
                            const uint8_t *key,
                            uintptr_t key_len,
                            struct RdmaRegion *region,
                            uintptr_t offset,
                            uintptr_t length,
                            enum RdmaSetChecksumMode checksum_mode,
                            uint32_t checksum);

/**
 * Cancel every RDMA transfer in flight on the client, and refuse every later
 * registration and transfer on it.
 *
 * Revokes every region the client registered, so the server can no longer reach
 * that memory. Each cancelled [`rdma_get`] or [`rdma_set`] then returns shortly
 * after on its own thread, with [`RdmaResult::region_closed`] set. This returns
 * once the regions are revoked, without waiting for those calls. It does not free
 * the regions: free each one with [`free_rdma_region`] once every transfer using
 * it has returned.
 *
 * Unlike [`close_client`], this never frees the client, so it is safe to call
 * from another thread while transfers on the client are starting or running.
 * The client keeps serving every other command. Calling it again does nothing,
 * unless a region failed to close the first time; the error is then returned again.
 *
 * # Returns
 *
 * Null once every region is revoked, and also in a build without RDMA support,
 * where no region can exist. Otherwise an error message, which the caller frees
 * with [`free_c_string`]. An error means libfabric could not close at least one
 * region, which takes a device or driver error. A transfer using that region is
 * not cancelled: it keeps waiting until the server replies or its connection
 * fails, since the server could still reach the memory. That memory is kept for
 * the life of the process, so [`free_rdma_region`] returns a hold that is never
 * released. Every other region is still revoked.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be a pointer from [`create_client`] that
 *   [`close_client`] has not been called on.
 */
char *rdma_close_regions(const void *client_adapter_ptr);

/**
 * Deregister a region, releasing the pinned pages.
 *
 * Blocks until the region has closed, which can take milliseconds for a large
 * region on efa. The caller's memory is never freed here: it was never owned
 * here.
 *
 * # Returns
 *
 * Null when the caller may free or reuse the memory as soon as this returns. A
 * hold when the fabric still keeps it, because the memory is parked or leaked;
 * see [`RdmaMemoryHold`]. The caller must then keep the memory alive until
 * [`rdma_memory_released`] returns true, and free the hold with
 * [`free_rdma_memory_hold`]. Null is a no-op that returns null.
 *
 * # Safety
 *
 * * `region` must be null or a region from [`register_rdma_region`] or
 *   [`register_rdma_cuda_region`].
 * * `free_rdma_region` may be called only once per region.
 * * No transfer against the region may be in flight, including one that
 *   [`rdma_close_regions`] cancelled but that has not returned yet.
 */
struct RdmaMemoryHold *free_rdma_region(struct RdmaRegion *region);

/**
 * Whether the fabric has let go of the memory a [`RdmaMemoryHold`] keeps. Once
 * true, it stays true, and the caller may free the memory. True for null.
 *
 * Parked memory is let go of only once [`close_client`] has been called and
 * every region registered through that client has been freed, so polling this
 * while still holding another region of the same client never returns true.
 * Leaked memory is never let go of; check [`rdma_memory_leaked`] before polling.
 *
 * # Safety
 *
 * * `hold` must be null or a live hold from [`free_rdma_region`].
 */
bool rdma_memory_released(const struct RdmaMemoryHold *hold);

/**
 * Whether the memory a [`RdmaMemoryHold`] keeps is leaked: its region failed to
 * close, so it is never let go of and the caller must keep it for the rest of
 * the process. False for parked memory, which is let go of later, and for null.
 *
 * # Safety
 *
 * * `hold` must be null or a live hold from [`free_rdma_region`].
 */
bool rdma_memory_leaked(const struct RdmaMemoryHold *hold);

/**
 * How many bytes of caller memory the client's fabric holds after transfers that
 * ended before the server was known to be done with them: memory that is parked
 * or leaked, from regions freed or not; see [`RdmaMemoryHold`].
 *
 * Parked memory only accumulates while the client is open. If this passes a
 * threshold of your own, create a new client, register your memory again, then
 * close the old client and free its regions.
 *
 * # Returns
 *
 * True with the count in `out`. False when the client was created without an
 * RDMA configuration, when this build has no RDMA support, or when a pointer is
 * null, leaving `out` untouched.
 *
 * # Safety
 *
 * * `client_adapter_ptr` must be null or a pointer from [`create_client`] that
 *   [`close_client`] has not been called on.
 * * `out` must be null or point to a writable `size_t`.
 */
bool rdma_parked_bytes(const void *client_adapter_ptr, uintptr_t *out);

/**
 * How many bytes of caller memory the client's fabric can never let go of
 * because their regions failed to close; see [`rdma_memory_leaked`].
 *
 * A failed close takes a device or driver error, so this should stay at zero.
 * Once it is not, the server might still write into that memory, and the
 * client's parked memory can no longer be let go of either. Each failure is
 * also logged at error level. Watch this against a threshold of your own, and
 * restart the process once it is passed.
 *
 * # Returns
 *
 * As for [`rdma_parked_bytes`].
 *
 * # Safety
 *
 * As for [`rdma_parked_bytes`].
 */
bool rdma_leaked_bytes(const void *client_adapter_ptr, uintptr_t *out);

/**
 * Free a hold from [`free_rdma_region`]. This does not free the caller's memory,
 * and is safe whether or not it has been released. Null is a no-op.
 *
 * # Safety
 *
 * * `hold` must be null or a hold from [`free_rdma_region`], freed only once.
 */
void free_rdma_memory_hold(struct RdmaMemoryHold *hold);

/**
 * Deallocate a [`RdmaRegistration`] and the error message it carries.
 *
 * The region it carries is not freed: it outlives the registration and is
 * freed with [`free_rdma_region`]. Null is a no-op.
 *
 * # Safety
 *
 * * `registration` must be null or a pointer from [`register_rdma_region`] or
 *   [`register_rdma_cuda_region`].
 * * `free_rdma_registration` may be called only once per registration.
 */
void free_rdma_registration(struct RdmaRegistration *registration);

/**
 * Deallocate a [`RdmaResult`] and the error message it carries.
 *
 * Null is a no-op.
 *
 * # Safety
 *
 * * `result` must be null or a pointer from [`rdma_get`] or [`rdma_set`].
 * * `free_rdma_result` may be called only once per result.
 */
void free_rdma_result(struct RdmaResult *result);
