# Accepted server names for TLS: verifying through aliases, tunnels and DR CNAMEs

A TLS setting that lets the client accept a server certificate issued for a
configured name, in addition to the host it dialed, with full chain
verification left on. Tracking issue: #6706.

- Status: proposed, for review. The core change is prototyped and tested
  against self-hosted Valkey, ElastiCache with cluster mode enabled and
  disabled, and ElastiCache Serverless. No client code exists yet.
- Scope: `glide-core` (redis-rs TLS verifier, protobuf, cert reload, scopes)
  and one new optional setting in each of the 8 clients.
- Related: #2379 (SSH tunnel), #7707 (reject credentials sent to unverified
  servers), #7734 (seed re-resolution), #7693 (MonitorClient TLS), #7692 (TLS
  errors reported as `timed out`), #7665 (configuration error type), #8158
  (topology refresh from a single seed).

---

## 1. Problem and who hits it

rustls uses one `ServerName` for SNI, for the certificate name check and as
the session cache key. GLIDE builds it from the host it dials
(`glide-core/redis-rs/redis/src/aio/tokio.rs`, `connect_tcp_tls`), so the certificate must
name that exact host. Three groups of users dial a host the certificate does
not name:

| Who | Setup | Today |
|---|---|---|
| CNAME in front of a managed endpoint (#6706) | A stable internal alias points at an ElastiCache or MemoryDB endpoint. The provider issues the certificate for its own endpoint name and accepts no extra SANs | `invalid peer certificate: certificate not valid for name "<alias>"` |
| DR repoint (#6706, later comment) | The alias is moved to a cluster in another region during disaster recovery, so applications follow it without a config change | Same error for the alias. A config that names only the primary endpoint also fails after the move, because the DR certificate names a different cluster |
| SSH tunnel (#2379) | The client dials `localhost:<port>`, forwarded to a remote node | Same error for `localhost` |

Cluster clients report the name error shown in the table at creation.
Standalone clients do too since #8350. Before it, they retried until
`connection_timeout` and then failed with
``Received error for address `<alias>:<port>`: timed out``: with
valkey-glide-sync 2.7.0, dialing `localhost` against a certificate issued only
for `primary.valkey.example` failed that way after 2.01 s, while insecure TLS
and dialing `primary.valkey.example` both connected. On `main` the same
standalone client fails in 4 ms with the name error.

The TLS mode has three values (`NoTls`, `SecureTls`, `InsecureTls`) and no name
setting, so the only way to connect is insecure TLS. Insecure TLS installs a
verifier that accepts any certificate and skips handshake signature checks
(`NoCertificateVerification` in `glide-core/redis-rs/redis/src/connection.rs`),
and it turns SNI off (`create_rustls_config`, same file). Anyone on the network path can then impersonate the
server and read every password and IAM token the client sends.

A custom `AddressResolver` (Java, Node, Python) can rewrite the alias to the
provider name before the handshake, which keeps verification on. But it either
hard-codes the provider name, losing the indirection the alias exists for, or
looks the CNAME up at runtime, which trusts DNS for identity (section 6). For
cluster seeds it also runs only at creation (#7734).

## 2. Goals and non-goals

Goals:

1. Verified TLS through an alias, a tunnel or a DR CNAME, with chain and
   signature checks unchanged.
2. One behaviour for standalone and cluster, with no seed-versus-node rule for
   users to reason about.
3. The names survive reconnects, topology refresh, failover, cert reload, and a
   DR repoint in which the old endpoint goes away.
4. Nothing changes when the setting is unset. When it is set there is no
   per-request cost and no measurable connect or memory cost.
5. One protobuf field and the same rules in all 8 clients.
6. Contradictory or malformed settings fail at client creation.

Non-goals:

- Following an alias that moves while the old cluster stays healthy. Live
  connections stay on the old cluster until they drop; re-resolving seeds is
  #7734. The two compose: with both names listed, the client verifies
  whichever cluster it reaches.
- Wildcards or patterns in the configured names (`*.example.com`). Certificates
  may contain wildcards, as today. Configured names may not.
- Per-node overrides or a host-to-name map.
- Changing SNI.
- A CA-only mode or any other way to skip the name check.
- MonitorClient support before #7693 lands (section 5.6).

## 3. Proposed behaviour

The new optional setting `acceptedServerNames` is a list of names the server
certificate may be issued for. They are accepted in addition to the dialed
host.

On every TLS handshake the client:

1. Verifies the certificate against the dialed host, as today.
2. Only if that fails with a name mismatch (`NotValidForName` or
   `NotValidForNameContext`), verifies it again against each configured name in
   list order, stopping at the first match.
3. Returns any other error unchanged: unknown issuer, bad signature, expired,
   wrong key usage. If no name matches, it returns the dial-host error from
   step 1.

The names apply to every connection the client opens. Adding a name can never
make a valid handshake fail, so there is no reason to limit them. The one
behaviour it changes is a scope on a lazy parent that has not connected yet
(section 5.4).

| Connection | Gets the names |
|---|---|
| Standalone seed and `DiscoverAll` nodes | Yes |
| Cluster seed, including a configuration endpoint that expands to several IPs | Yes |
| Cluster nodes discovered through CLUSTER SLOTS, whether announced by hostname, by IP, or with an empty endpoint (dialed by the answering node's address, `parse_and_count_slots` in `cluster_topology.rs`) | Yes |
| Reconnects, reconnect to initial nodes, topology refresh (periodic, after failover, from initial nodes) | Yes |
| Pub/sub, exact and sharded | Yes |
| Standalone and cluster scopes | Yes |
| Connections after a client certificate reload | Yes |
| MonitorClient | After #7693 |

SNI stays the dialed host: byte for byte what a secure connection through the
alias sends today, and nothing for an IP literal. Valkey ignores client SNI.
ElastiCache node-based and Serverless endpoints neither route on SNI nor
require it. Handshakes with SNI set to the endpoint, the alias, an unrelated
name, or no SNI at all succeeded 144 of 144 times on Serverless and for all
four variants on node-based clusters.

What is verified:

- The chain leads to a trusted root: the configured `root_certs`, or the
  platform store when none are set. The same verifier as today checks
  validity dates and key usage.
- The handshake signature, by the same verifier.
- The certificate is valid for the dialed host or for at least one configured
  name. Matching is standard DNS-ID matching (a wildcard in the certificate
  covers one label) and IP-ID matching for IP names.
- mTLS client certificates are presented as today.

What is not verified:

- The DNS path from alias to server. No CNAME chain is inspected.
- Which configured name a given connection should match. Any accepted name is
  valid for any connection of the client.
- Which cluster sits under a provider wildcard. On node-based ElastiCache, any
  name under the cluster's own wildcard matches. On Serverless the certificate
  is a regional wildcard (section 6).
- Topology content. Nodes announced by CLUSTER SLOTS are trusted as today, then
  verified under their own names or a configured name.

## 4. API per binding

Each client adds one optional list next to its existing TLS settings, named in
that client's current style.

| Client | Existing TLS style | New setting | Where |
|---|---|---|---|
| Java | `TlsAdvancedConfiguration.builder().useInsecureTLS(..).rootCertificates(..)` | `.acceptedServerNames(List<String>)` | `TlsAdvancedConfiguration.java` (builder fields and `validate()`), `TlsConfigHelper.java`, `ConnectionManager.java` (`buildConnectionRequest`, which clients and `ClientPool` both use), and `MonitorClient.java` (`serializeConfig`), which builds its own request |
| Node | `tlsAdvancedConfiguration: { insecure, rootCertificates }` | `acceptedServerNames?: string[]` | `BaseClient.ts` (`AdvancedBaseClientConfiguration.tlsAdvancedConfiguration` and `applyTlsAdvancedConfiguration`) |
| Python (async and sync) | `TlsAdvancedConfiguration(use_insecure_tls=.., root_pem_cacerts=..)` | `accepted_server_names: Optional[List[str]]` | `glide_shared/config.py` (`TlsAdvancedConfiguration` and the shared `_apply_tls_config`) |
| Go | `config.NewTlsConfiguration().WithRootCertificates(..).WithInsecureTLS(..)` | field `AcceptedServerNames []string` and `WithAcceptedServerNames(names ...string)` | `go/config/config.go` (`TlsConfiguration` and `applyTlsConfig`) |
| Rust client | `.tls(TlsConfig::SecureTls).tls_ca_cert(pem)`, repeatable | `.tls_accepted_server_name(name)`, repeatable like `tls_ca_cert` (with a `with_` prefix if the #7702 rename lands first) | `rust/src/config/common.rs` (the `tls` and `tls_ca_cert` builder methods) and the lowering into `ConnectionRequest` |
| C# | `WithTls()`, `WithInsecureTls()`, `WithTrustedCertificate(..)` | `WithAcceptedServerNames(params string[] names)` | `ConnectionConfiguration.cs`, plus the C struct in `FFI.structs.cs` and `ConnectionConfig` in `rust/src/ffi.rs` (C# does not use protobuf) |
| PHP | `advanced_config['tls_config']` with keys `use_insecure_tls`, `root_certs`, ... | `'accepted_server_names' => [...]` | the `VALKEY_GLIDE_*` TLS key constants in `common.h`, `_build_advanced_tls_config` in `valkey_glide.c`, a protobuf-c repeated string |
| Ruby | `ssl_params: { ca_file:, cert:, key:, root_certs: }` | `ssl_params: { accepted_server_names: [...] }` | the `ssl_params` handling in `Valkey#initialize` (`lib/valkey.rb`), sent as the proto field through `create_client_from_json` in this repo's `ffi`, which parses ProtoJSON of `ConnectionRequest` and needs no change for it |

Core and protocol:

- Protobuf: `repeated string tls_accepted_server_names = 39;` in
  `ConnectionRequest` (`connection_request.proto`, after
  `connect_in_background = 38`).
  A list costs no more than a string on the wire. Starting with a single string
  and widening it later would be an API break in every client.
- `glide-core`: `ConnectionRequest.tls_accepted_server_names: Vec<String>`
  (`client/types.rs`, next to `root_certs`, converted in `From<protobuf::ConnectionRequest>`).
- redis-rs: `TlsConnParams::set_accepted_server_names(&[String]) ->
  RedisResult<()>`, public for direct redis-rs users.
- Ruby: no new `ffi` code. `create_client_from_json` accepts the field under
  ProtoJSON's names, `tls_accepted_server_names` or `tlsAcceptedServerNames`.
  Ruby still calls the deprecated `create_client_from_uri` today, whose
  separate JSON-options parser (`is_known_connection_options_json_key` and
  `apply_json_options` in `ffi/src/lib.rs`) is not extended, so Ruby moves to
  `create_client_from_json` to get the setting.

Validation rules. `glide-core` owns them, so all 8 clients reject the same
inputs with the same message:

1. Unset or an empty list means no change.
2. Each entry must parse as a rustls `ServerName`: a DNS name, or an IPv4 or
   IPv6 literal. Uppercase and a trailing dot are accepted. The prototype
   rejects all 15 malformed forms tried, among them `*`, `*.valkey.example`,
   `""`, `" "`, `a..b`, `-a.b`, a 64-character label, a URL, `host:port`,
   `host/path`, `[::1]` and `1.2.3.4.5`. One bad entry fails the whole
   configuration.
3. Names with `InsecureTls` fail with "TLS accepted server names cannot be used
   with insecure TLS, which checks no name".
4. Names with `NoTls` fail with "TLS accepted server names provided but TLS is
   disabled", matching the existing certificate check.
5. The checks run in `Client::new` (`client/mod.rs`), beside the retry
   strategy check and `validate_unix_socket_addresses`, and before the lazy
   branch, which both `lazy_connect` and `connect_in_background` take. A lazy
   client therefore fails at creation, not at its first command. They return
   `ConnectionError::Configuration`, the type #7665 asks for.
6. Clients that already validate TLS settings when the config is built (Java
   `validate()`) also reject names with insecure TLS there. Name syntax stays in
   the core, so there are not 8 parsers to keep in step.

Docs in every client say that the names add to the dialed host, that SNI does
not change, that every listed name is trusted equally, and that on Serverless a
name proves only "a Serverless cache in this region".
The insecure TLS docs in Java, Node, Python and Go suggest insecure TLS when a
CNAME does not match the certificate (`useInsecureTLS` in
`TlsAdvancedConfiguration.java`, `insecure` in `BaseClient.ts`,
`use_insecure_tls` in `glide_shared/config.py`, `UseInsecureTLS` in
`go/config/config.go`). That advice is replaced with a pointer to the new
setting.

## 5. Core design

### 5.1 Where the names enter

| Step | Location on `main` | Change |
|---|---|---|
| Protobuf and request | `connection_request.proto`; `ConnectionRequest` and its `From<protobuf::ConnectionRequest>` in `client/types.rs` | New field, copied into `ConnectionRequest` |
| Validation | `Client::new`, `client/mod.rs` | Rules 2 to 4 of section 4, before the lazy branch |
| Logging | `sanitized_request_string`, `client/mod.rs` | Log the names. They are not secret, and the startup log then shows what a mismatch was checked against |
| Params type | `TlsConnParams`, `redis-rs/redis/src/tls.rs` | Gains `accepted_server_names: Vec<ServerName<'static>>` and a config cache (5.3) |
| Standalone, inline certificates | TLS setup in `StandaloneClient::create_client_with_rdma`, `standalone_client.rs`, before the `InheritedCertMaterial` snapshot and `discovery_tls_params` | Attach the names to the params that every node and scope inherits |
| Cluster, inline certificates | `create_cluster_client`, `client/mod.rs`, before the snapshot and the TLS builder calls | Attach the names. `builder.certs(..)` makes `ClusterClientBuilder` re-parse the raw bytes (`ClusterParams::from`, `cluster_client.rs`) and would drop them, so with names the builder gets the parsed params through `tls_params(..)` |
| No certificate material, both modes | The same two functions, which set `tls_params` to `None` when no certificates are configured | With names, create a `TlsConnParams` that holds only the names (platform roots, no client certificate), so nodes, scopes and reconnects get them like any other params. This is the common ElastiCache case |
| Path-based certificates and reload | `glide-core/src/tls_reload/mod.rs`: `ClientCertReloadState`, `CertReloadManager::new`, `handle_reload`, `CertReloadHandle::current_params` | Holds the names and attaches them to every params value it produces (5.4) |
| Verifier | `create_rustls_config`, `connection.rs` | Builds the wrapped verifier when names are set (5.2) |
| Connect | `tls_connect_with_cert_retry` and `connect_tcp_tls`, `aio/tokio.rs` | Uses the per-params cached config (5.3). `ServerName::try_from(hostname)` in `connect_tcp_tls` is untouched, so SNI is untouched |
| MonitorClient | `MonitorClient::new`, `monitor_client.rs`, which sets `tls_params: None` | Inherits the names once #7693 passes the parent's params (5.6) |
| Ruby | `create_client_from_json`, `ffi/src/lib.rs` | None. Its ProtoJSON parser reads the new proto field |

Every production connection, in every client and mode, ends in
`connect_tcp_tls`. The cluster connect layer (`get_connection_addr`
in `cluster.rs`) receives only a host string and the cluster-wide params;
there is no seed bit to key on. Keeping the names in `TlsConnParams` is what
gets them to seeds, discovered nodes, reconnects and scopes without code in
each path.

### 5.2 Verifier wrapper

`AcceptedNamesVerifier` implements the rustls `ServerCertVerifier` trait
around an inner verifier: a `WebPkiServerVerifier` over the custom roots, or
`rustls_platform_verifier::Verifier` when there are none.

- `verify_server_cert` runs the algorithm in section 3. It retries only on
  `NotValidForName` and `NotValidForNameContext`. The macOS and Windows
  platform verifiers map their OS name errors (`errSecHostNameMismatch`,
  `CERT_E_CN_NO_MATCH`, `CERT_E_INVALID_NAME`) to `NotValidForName`, so the
  same rule holds there. I read this in the crate source but did not run it.
- `verify_tls12_signature`, `verify_tls13_signature`,
  `supported_verify_schemes` and `root_hint_subjects` delegate to the inner
  verifier unchanged.
- `create_rustls_config` returns this config early when names are set and TLS
  is secure. Otherwise, with platform roots, the existing code would first
  build a platform verifier through `with_platform_verifier()` (the two
  platform-root arms of `create_rustls_config`) and the wrapper would build a
  second one, loading the system root store twice.

### 5.3 One rustls config per `TlsConnParams`

`tls_connect_with_cert_retry` reuses the process-wide default config
(`TLS_CONFIG_DEFAULT` in `aio/tokio.rs`) only when there are no custom
params. With custom params it calls `create_rustls_config` on every connect
(the `has_custom_params` branch). If names simply counted as custom params, every connect would
rebuild the verifier, reload the platform root store and start with an empty
session cache. Measured on real ElastiCache through the alias, that raised
connect p50 from 4.9 to 17.7 ms with cluster mode disabled, 5.0 to 54.4 ms with
cluster mode enabled, and 52.8 to 126.5 ms on Serverless, and it added 75 to
97 KiB per connection (section 8).

So `TlsConnParams` carries a lazily built, shared config:

- `accepted_names_config: Arc<RwLock<Option<Arc<rustls::ClientConfig>>>>`.
  Clones share it, so all connections of a client (seeds, nodes, reconnects,
  scopes) use one config, one root store and one session cache.
- `tls_connect_with_cert_retry` picks this config before it looks at
  `has_custom_params`. Params with only names have neither custom roots nor a
  client certificate, so they count as default params today. Without that
  order, a names-only client would read, fill or invalidate
  `TLS_CONFIG_DEFAULT`, which `get_cached_tls_config` builds from the first
  caller's params and shares with every default-TLS client in the process.
  Its names would then be accepted by clients that never configured them.
- `set_accepted_server_names` resets it. Each reload produces new params with
  a fresh cache, so a rotated client certificate is picked up.
- With platform roots, a certificate error invalidates the cache once and
  retries, like the default path does (`invalidate_if_stale` in
  `tls_connect_with_cert_retry`), so rotated
  system roots are picked up too.
- Its `Debug` output says only whether the config is built, because the config
  holds the client key.

With the cache, cost matches `main` on every server type tested.

### 5.4 Cert reload and scopes

The names are client configuration, not file content. Anything that rebuilds
`TlsConnParams` from certificate files has to re-attach them.

- `ClientCertReloadState` (`glide-core/src/tls_reload/mod.rs`) stores the
  names. `CertReloadManager::set_accepted_server_names` applies them to the
  adopted params right after `CertReloadManager::new`. Both
  `build_cert_material_manager` (`standalone_client.rs`) and
  `build_cluster_cert_material_manager` (`client/mod.rs`) call it.
- `handle_reload` re-applies them after each `load_and_validate`.
- Every reader of `CertReloadHandle::current_params()` then sees the names:
  standalone reconnects through `Client::update_tls_params`
  (`redis-rs/redis/src/client.rs`), cluster
  `refresh_cert_params_in_cluster_params` (`cluster_async/mod.rs`), and scopes
  through `inherited_tls_params` (`glide-core/src/scope.rs`), which prefers
  the reload handle over the snapshot.
- For direct redis-rs users, `update_tls_params` and
  `refresh_cert_params_in_cluster_params` also carry the previous names over
  to params that arrive without any.

The scope case is easy to miss. In the prototype, before this handling, a scope
on a client using path-based mTLS with reload lost the names. Standalone and
cluster scopes never connected, and the caller saw
`DeadlineExceeded { last: Pending }` after the 10 s acquire deadline instead
of a certificate error.

A lazy parent that has not connected yet has neither a reload handle nor a
snapshot, because both come from the `cert_material` cell that its first
command fills. For certificates, `build_scope_connection` (`scope.rs`) catches
this and fails the acquire with `ParentCertMaterialUnavailable`. That guard
reads `request_configures_cert_material` (`client/mod.rs`), which looks only at
the certificate fields, so a parent with names and platform roots would slip
past it and its scope would dial the alias with no names. Names therefore count
as configured material in `request_configures_cert_material`, and such a scope
fails with `ParentCertMaterialUnavailable` exactly as it does for certificates.
Without names, the same scope connects on platform roots, so with names and no
certificates a lazy parent hands out scopes only after its first command.

### 5.5 Errors

A connection that matches no name fails with the dial-host
`NotValidForNameContext` error, which lists the names the certificate does
cover. With the configured names in the startup log, that is enough to spot
the mismatch. Client creation reports it in both modes (section 1). During
reconnects, until #7692 is fixed, a standalone client still hides it behind
`timed out` and a cluster client behind `Connection in recovery`, as the DR
tests in section 9 show.

### 5.6 MonitorClient

`MonitorClient::new` (`monitor_client.rs`) takes no TLS parameters and
builds `TcpTls { tls_params: None }`, so it already ignores root and
client certificates (#7693). Through an alias it fails with `NotValidForName`
and has no way to receive names. The FFI, Java and Node entry points all go
through this constructor. Once #7693 passes the parent's `TlsConnParams` in,
the names come with them and MonitorClient needs no code of its own for this.

## 6. Security analysis

What it protects:

- The chain must still lead to a trusted root, and handshake signatures are
  still verified. Only the set of acceptable names grows, and only by names the
  operator configured.
- RFC 9525 section 6.1.1 allows a DNS-ID reference identifier that is
  "explicitly associated with the source domain by means of user
  configuration". This setting is that configuration.
- An attacker who controls DNS for the alias, or the tunnel endpoint, still
  has to present a certificate that chains to a trusted root and is valid for
  a configured name. On node-based ElastiCache and MemoryDB the certificate is
  a per-cluster wildcard (for example
  `*.<cluster>.<id>.use1.cache.amazonaws.com`), so no one can obtain one for
  someone else's cluster. In testing, another cluster's endpoint name was
  rejected.
- Compared with insecure TLS, which these users run today, it restores server
  authentication, signature checks and SNI.

What it does not protect:

- The weakest name. RFC 9525 section 7.5 notes that the names in one
  certificate are only as strong as "the weakest of those servers that offer
  the names". The same holds in reverse here: a client is only as safe as the
  least trusted server that can present a certificate for any accepted name.
  Listing a DR endpoint means a compromised DR cluster could impersonate the
  primary. Both are the customer's own clusters, so I consider this an
  acceptable trade-off, and the docs state it.
- The Serverless regional wildcard. ElastiCache Serverless presents
  `CN=*.serverless.use1.cache.amazonaws.com`, with the bare regional name also
  in the SAN. Every Serverless cache in the region shares it, across accounts.
  In testing, both another cache's name and the name of a cache that does not
  exist were accepted, so a DNS attacker can redirect the client to any other
  Serverless cache in the region. Dialing the endpoint name directly has the
  same limit, so this is not a regression, but the docs must say it.
- Topology. A compromised node can still announce hosts, as today.

Rejected: trusting the CNAME chain.

- RFC 9525 section 6.1.1 says names that DNS resolution produces along the way
  "are not reference identifiers and MUST NOT be treated as such", unless the
  application authenticates them. Browsers do not trust them either.
- Without DNSSEC validated end to end, which private zones usually lack,
  whoever can spoof or change the CNAME chooses the identity. Anyone with an
  AWS account can create a cluster whose certificate is valid and point the
  alias at it.
- `getaddrinfo` does not expose the chain, so this would also need a new DNS
  resolver dependency and a DNS round trip on every connect.

Rejected: a CA-only mode, as in Lettuce and Jedis `SslVerifyMode.CA`. With a
public root such as Amazon's, every customer's ElastiCache certificate passes.
It proves "some ElastiCache cluster", not yours.

## 7. Alternatives considered

| Option | Security | DR coverage | Runtime cost | API shape | Prior art |
|---|---|---|---|---|---|
| List of accepted names, added to the dialed host, on every connection (chosen) | Full verification, with the weakest-name caveat | Yes. List primary and DR; reconnects verify whichever answers | One extra verification pass per non-matching name, on connect only. Within noise in measurements (section 8) | `acceptedServerNames: string[]` in the TLS config; `repeated string` in protobuf | hiredis `verify_name` and SqlClient `HostNameInCertificate` keep SNI separate from the verified name |
| Single override that replaces the name, seed only (the original proposal) | Full verification for that one name | No. After a DR move the DR certificate names another cluster, so every reconnect fails until someone changes the config and restarts | Same as the list | `hostNameInCertificate: string` | SqlClient `HostNameInCertificate`; StackExchange.Redis `sslHost`; go-redis `TLSConfig.ServerName`, which applied the seed's name to every node and broke self-hosted clusters (go-redis #4129, fixed by #4145, which verifies each node under its own host) |
| Trust the names in the resolved CNAME chain | Unsafe without DNSSEC (section 6) | Yes, insecurely | A CNAME-aware lookup on every connect, plus a new resolver dependency | Boolean flag | None. RFC 9525 forbids it unless the intermediate names are authenticated |
| Per-node map from host to expected name | Same as the list | Only with a list per entry | A map lookup per connect | A map type in 8 clients. Discovered nodes cannot be listed in advance | go-redis `tls_verify_node_host` does the reverse (each node under its own host), which GLIDE already does |
| Verifier callback into the application | As strong as the user's code, and `return true` is one line away | Yes | The highest. The handshake runs on Tokio threads and would call into JNI (thread attach), NAPI (a threadsafe function the Rust side must block on, which risks deadlock), cgo or Python (GIL) on every connect | A different callback type per client | StackExchange.Redis `CertificateValidation`, Node `checkServerIdentity`, Go `VerifyConnection`, Jedis `HostnameVerifier`. Reasonable later, for the Rust client only |
| Docs only: dial the provider name | Strongest on paper | No | None | None | AWS guidance for RDS says a CNAME does not work with certificate verification. Lettuce answered the same request (#1460) with the weaker CA-only mode. In practice users fall back to insecure TLS, which is worse |

## 8. Runtime cost, measured

Method:

- Release build of the prototype with the harness
  `test_tls_accepted_names_perf.rs`. The `main` build is the same harness with
  the names modes compiled out.
- The client ran on a Linux EC2 instance in us-east-1; the caches were in two
  other AZs of the same region. Local runs used the same host against Valkey
  9.0.1 on loopback.
- Modes: `main` dialing a name in the certificate, with no names (today);
  names set and dialing the endpoint, so the first pass matches; names set and
  dialing the alias, so the first pass fails on the name and the second
  matches. The last one is the real use case.
- Connect: `get_multiplexed_async_connection` (TCP, TLS and connection setup),
  one at a time, 1000 per mode in 10 interleaved rounds after a warm-up.
- Request: a GLIDE client (standalone for cluster mode disabled, cluster for
  the other two) running sequential GETs of a 64-byte value, with 1000 warm-up
  and 20,000 measured, modes interleaved in batches of 500.
- Memory: one mode per process, 20 warm-up connections, then 500 held open.
  The RSS delta from `/proc/self/statm`, divided by 500.
- ElastiCache used the platform verifier with the system store. Local runs
  used custom roots, and also the platform verifier with `SSL_CERT_FILE` set to
  the full system bundle plus the test CA.
- Each server type ran once per build. A repeat run against the cluster mode
  enabled cache landed within 0.3 ms and 1.5 KiB of the first.

ElastiCache:

| Server | Mode | Connect p50 / p99 (ms) | Memory per connection (KiB) | GET p50 / p99 (ms) |
|---|---|---|---|---|
| Cluster mode disabled | `main`, endpoint | 4.93 / 10.51 | 23.5 | 0.30 / 0.71 |
| | names, endpoint | 5.06 / 7.60 | 23.8 | 0.32 / 0.72 |
| | names, alias | 4.72 / 5.62 | 23.2 | 0.29 / 0.70 |
| Cluster mode enabled | `main`, endpoint | 4.96 / 10.11 | 24.9 | 0.99 / 1.63 |
| | names, endpoint | 4.83 / 7.07 | 24.8 | 0.96 / 1.42 |
| | names, alias | 4.44 / 5.38 | 25.2 | 0.94 / 1.53 |
| Serverless | `main`, endpoint | 52.76 / 65.94 | 24.0 | 2.30 / 2.70 |
| | names, endpoint | 53.15 / 65.83 | 24.6 | 0.63 / 0.93 |
| | names, alias | 52.07 / 65.54 | 23.4 | 2.29 / 2.66 |

Serverless GETs fall into two groups, about 0.6 to 0.9 ms and 2.2 to 2.3 ms,
in every build and mode. Each client lands on one of the endpoint's IPs, which
span AZs, so the split comes from placement, not from names.

Self-hosted Valkey 9.0.1 on loopback, one node of a 3-node TLS cluster:

| Trust | Mode | Connect p50 / p99 (µs) | Memory per connection (KiB) | GET p50 / p99 (µs) |
|---|---|---|---|---|
| Custom roots | `main`, direct | 830 / 1432 | 33.6 | 32 / 42 |
| | names, direct | 352 / 454 | 19.2 | 33 / 44 |
| | names, alias | 369 / 639 | 20.5 | 33 / 42 |
| Platform roots | `main`, direct | 350 / 445 | 20.9 | 33 / 43 |
| | names, direct | 350 / 524 | 20.9 | 33 / 44 |
| | names, alias | 374 / 613 | 20.3 | 33 / 43 |

Without the per-params config cache of section 5.3 (names, alias):

| Server | Connect p50 / p99 | Memory per connection |
|---|---|---|
| Cluster mode disabled | 17.65 / 18.85 ms | 120.7 KiB |
| Cluster mode enabled | 54.42 / 55.67 ms | 110.1 KiB |
| Serverless | 126.47 / 139.99 ms | 99.8 KiB |
| Loopback, platform roots | 2203 / 3060 µs | 117.9 KiB |

What the numbers show:

- Per-request latency does not change on any server type.
- The second verification pass costs about 20 to 30 µs per connect on loopback
  and is lost in the noise on ElastiCache. Each further non-matching name adds
  one more pass, on connect only.
- With custom roots, names come out cheaper than `main`. `main` rebuilds the
  config on every connect for any custom params, while the cached config is
  built once and also resumes TLS sessions. Open question 5 asks whether to
  extend the cache to all custom params.
- macOS and Windows were not measured. There the platform verifier calls the
  OS once per pass.

## 9. Test plan

CI, as `glide-core` integration tests against local TLS Valkey, plus one
redis-rs unit test of the verifier. The server certificates name only
`primary.valkey.example` (or `dr.valkey.example`), and the client dials an
alias: `localhost`, or a dotted alias from a private hosts file.

| Scenario | Expected |
|---|---|
| Standalone through the alias with no names, a wrong name, the right name | Mismatch, mismatch, PONG |
| Wrong CA with the right name, standalone | Chain error |
| Verifier rule, as a redis-rs unit test: `AcceptedNamesVerifier` over a stub inner verifier that returns `UnknownIssuer` for the dialed host and accepts the configured name | `UnknownIssuer`. No connect can show this: a real verifier returns the same chain error for every name |
| Names add and never replace: the certificate names the dialed host and the only configured name is wrong, standalone | Connects |
| IP-literal, trailing-dot and uppercase names | Match |
| Cluster seed through the alias, with nodes announced by IP, by hostname, and with an empty endpoint | All primaries answer. Without names, mismatch |
| mTLS with byte certificates and names | Connects |
| mTLS reload keeps the names, standalone and cluster (Valkey 9 `tls-auth-clients-user CN`, so `ACL WHOAMI` shows which certificate was used) | Reconnects through the alias as the new identity |
| Standalone server restart; cluster node restart | Reconnects |
| DR repoint, standalone and cluster: stop the primary, start a DR server on the same port with a DR certificate | `[primary, dr]` recovers, `[primary]` stays down, a new `[primary]` client fails with a mismatch |
| Pub/sub: standalone exact, cluster exact, cluster sharded | Messages arrive |
| Topology refresh after `CLUSTER FAILOVER`, with default refresh and with refresh from initial nodes | The slot map moves to the promoted replica |
| Standalone and cluster scopes, with inline certificates and with a reload handle | PONG |
| Scope on a lazy parent with names and no certificates, before the parent connects | `ParentCertMaterialUnavailable`, as with certificates |
| Config rejection in both modes: insecure TLS, TLS off, each malformed name, a list mixing good and bad names, and each of these with `lazy_connect` | Configuration error before any connect |
| Platform verifier: CA trusted through `SSL_CERT_FILE`, no `root_certs`. In one process, in this order: the right name, then no names, then a wrong name | PONG, mismatch, mismatch. The right name goes first so it would be the client that builds `TLS_CONFIG_DEFAULT`, and the client with no names then shows the names stayed out of it. It needs its own process, so it runs as a separate CI step |
| Config cache built once: two connects with the same params, with platform and with custom roots | The same `Arc<ClientConfig>`, a deterministic guard for section 5.3 |
| MonitorClient through the alias with names | Connects. Added with #7693 |

The core tests above cover every rejection and both modes, so each client tests
only what it adds: a unit test that the setting reaches the protobuf field (or
the C struct for C#, or the ProtoJSON for Ruby), a rejection test only where
the client validates the setting itself (Java's `validate()`), and one connect,
in one mode, through a name the certificate does not contain, which proves the
whole path from the client's API to the verifier. That connect needs a
`utils/cluster_manager.py` option to issue the server certificate for a chosen
SAN. Today's certificate names `localhost`, both loopback IPs and the TLS test
hostname (`OPENSSL_CONFIG_CONTENTS` in `cluster_manager.py`), so there is no
name to dial that it leaves out.

Manual, against AWS, kept as an `#[ignore]` harness that runs only when
endpoints are passed in:

- ElastiCache with cluster mode enabled and disabled. The alias with no names
  fails. The right name connects, and every discovered node verifies under its
  own hostname. Wrong names fail: another cluster's endpoint, or the DR name
  alone. The client reconnects after `CLIENT KILL` and survives
  `test-failover`. For the DR repoint with the primary cluster deleted, the
  two-name client recovered within 3 s with cluster mode enabled and within the
  same second with cluster mode disabled; the one-name client stayed down.
- Serverless. The alias with names connects. Another cache's name and a
  nonexistent cache's name are both accepted (the regional wildcard). SNI
  probe.
- The runtime cost harness of section 8.

Mutation checks, to run on the PR. Each mutation must turn at least one test
red:

| Mutation | Test that must fail |
|---|---|
| Retry on any verification error, not only on name mismatches | Verifier rule |
| Skip the first pass against the dialed host (replace instead of add) | Names add and never replace |
| Accept a configured name without calling the inner verifier | Standalone through the alias, the wrong name; wrong CA with the right name |
| Apply names to the seed only, or keep `builder.certs(..)` when names are set | Cluster through the alias |
| Drop the names in `handle_reload`, or skip `set_accepted_server_names` on the manager | mTLS reload; scope with a reload handle |
| Remove the insecure or TLS-off rejection | Config rejection |
| Move validation below the lazy-connect branch | Config rejection with `lazy_connect` |
| Rebuild the config on every connect | Config cache built once |
| A names-only client reads or fills `TLS_CONFIG_DEFAULT` | Platform verifier, the client with no names |
| Create no params for names without certificates | Platform verifier, the right name |
| Leave names out of `request_configures_cert_material` | Scope on a lazy parent with names |

## 10. Rollout

1. One PR with the core change and the Java client. Java goes first because
   the issue's examples lead with it and its builder already validates TLS
   settings. The PR carries the core tests above, the cache guard, docs and a
   CHANGELOG entry.
2. When that PR opens, I file one issue per remaining client (Node, Python, Go
   and the Rust client here; C#, PHP and Ruby in their own repos), as #6706
   asked, so no client is left behind. Ruby gets the setting once it creates
   clients through `create_client_from_json`, with no `ffi` change here.
3. The C# repo gets notice before the core change merges. Its
   `create_connection_request` in `rust/src/ffi.rs` builds `glide_core::client::ConnectionRequest` as an
   exhaustive struct literal, so the next core bump stops compiling even if C#
   never exposes the setting. The fix there is one field
   (`tls_accepted_server_names: Vec::new()`) or `..Default::default()`.
4. Release order. #7707 item 2 rejects IAM authentication with insecure TLS
   (the `TODO #7707` in `create_iam_token_manager`, `client/mod.rs`). Users
   who reach ElastiCache through a CNAME with IAM have only insecure TLS today,
   so item 2 on its own breaks them and leaves them no secure option. This
   change ships in the same release as item 2 or an earlier one, and the #7707
   error message points to the new setting.
5. #7692 should ship in the same release or earlier. Until it does, a wrong
   name list shows up as `timed out` or `Connection in recovery` on reconnect,
   which looks like a network problem.
6. MonitorClient support arrives with #7693, with no new API.

Testing this design also turned up a separate bug that has nothing to do with
names. With `refresh_topology_from_initial_nodes` and a single seed, a cluster
of 6 or more nodes never refreshes its slot map:
`calculate_topology_from_random_nodes` queries only the seed but measures
agreement against the full query count (its `calculate_topology` call in
`cluster_async/mod.rs`), so 1/6 falls below `MIN_AGREEMENT_RATE`
(`calculate_topology` in `cluster_topology.rs`) on every check. This is
issue #8158. CNAME users are the most likely to run with one alias as the only
seed, so it should be fixed ahead of this work.

## 11. Open questions

1. Every connection or seed only? The comment on #6706 suggested seed only. I
   propose every connection: with add semantics it cannot break a node, it
   covers the empty-endpoint and IP-announced cases a seed-only override
   misses, and the connect layer has no notion of a seed to key on.
2. Name: `acceptedServerNames` (proposed; "accepted" says the names add to the
   dialed host, and "server name" is the TLS and rustls term),
   `hostNamesInCertificate` in the SqlClient style, or `expectedServerNames`?
3. MonitorClient before #7693: if this ships first, should MonitorClient reject
   a configuration with names up front, or connect without them and fail with
   a name mismatch as it does today?
4. First client: Java (proposed) or Node?
5. Cache for all custom params: the per-params config cache could serve every
   custom-root and mTLS client, not only those with names. Locally that took
   custom-root connects from 830 to 352 µs p50 and from 33.6 to 19.2 KiB per
   connection. Should that be a separate PR, measured on its own?
6. PHP compatibility: should PHP also map phpredis's
   `context['ssl']['peer_name']` to the list? phpredis replaces the name while
   this setting adds one, so the mapping would be slightly more permissive than
   phpredis.
