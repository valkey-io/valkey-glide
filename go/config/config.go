// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package config

import (
	"errors"
	"fmt"
	"math"
	"os"
	"strings"
	"time"

	"github.com/valkey-io/valkey-glide/go/v2/internal/protobuf"
	"github.com/valkey-io/valkey-glide/go/v2/internal/utils"
	"google.golang.org/protobuf/proto"
)

const (
	DefaultHost = "localhost"
	DefaultPort = 6379
)

// MaxUint32 is the largest value that fits in an unsigned 32-bit protobuf field.
// Reused by validators that need to bound a value to the uint32 wire range.
const MaxUint32 = math.MaxUint32

// NodeAddress represents the host address and port of a node in the cluster.
type NodeAddress struct {
	Host string // If not supplied, api.DefaultHost will be used.
	Port int    // If not supplied, api.DefaultPort will be used.
}

func (addr *NodeAddress) toProtobuf() *protobuf.NodeAddress {
	if addr.Host == "" {
		addr.Host = DefaultHost
	}

	if addr.Port == 0 {
		addr.Port = DefaultPort
	}

	return &protobuf.NodeAddress{Host: addr.Host, Port: uint32(addr.Port)}
}

// ServiceType represents the types of AWS services that can be used for IAM authentication.
type ServiceType int

const (
	// Amazon ElastiCache service.
	ElastiCache ServiceType = iota
	// Amazon MemoryDB service.
	MemoryDB
)

// AwsCredentials holds AWS credentials returned by a GlideCredentialProvider.
// All fields match the Java AwsCredentials class for cross-language consistency.
type AwsCredentials struct {
	// AccessKeyID is the AWS Access Key ID. Required; must not be blank.
	AccessKeyID string
	// SecretAccessKey is the AWS Secret Access Key. Required; must not be blank.
	SecretAccessKey string
	// SessionToken is the AWS Session Token. Empty string for long-term credentials.
	SessionToken string
	// ExpiresAtEpochMillis is the optional credential expiry as Unix epoch milliseconds.
	// Use 0 to indicate no expiry.
	ExpiresAtEpochMillis int64
}

// GlideCredentialProvider is a callback that supplies AWS credentials for IAM token signing.
//
// Assign a function of this type when credentials come from a custom source (e.g. HashiCorp Vault,
// a custom STS assume-role flow) instead of the default AWS credential chain.
//
// Concurrency: the core admits at most one logical credential fetch per direct client/provider.
// A large credential may still invoke this callback twice sequentially within that one fetch for
// FFI buffer negotiation, so implementations must tolerate repeated invocation and must not rely
// on exactly-once behavior. Separate clients/providers have independent admission.
//
// Promptness: return quickly and cooperate with any application cancellation mechanism. The core
// stops waiting after 10 seconds, but Go cannot forcibly stop arbitrary synchronous callback code.
// A timed-out invocation may continue on a detached background worker after the request fails or
// the client closes; Close does not wait for or retain ownership of that worker. Until that actual
// callback invocation returns, later fetches for the same direct provider fail immediately rather
// than queueing or starting more callback workers.
type GlideCredentialProvider func() (AwsCredentials, error)

// IamAuthConfig represents configuration settings for IAM authentication.
type IamAuthConfig struct {
	// The name of the ElastiCache/MemoryDB cluster.
	clusterName string
	// The type of service being used (ElastiCache or MemoryDB).
	service ServiceType
	// The AWS region where the ElastiCache/MemoryDB cluster is located.
	region string
	// Optional refresh interval in seconds for renewing IAM authentication tokens.
	// If not provided, the core will use its default value.
	refreshIntervalSeconds *uint32
	// credentialProvider is an optional custom credential provider for IAM authentication.
	// When nil, the default AWS credential chain is used.
	credentialProvider GlideCredentialProvider
}

// NewIamAuthConfig returns an [IamAuthConfig] struct with the given configuration.
func NewIamAuthConfig(clusterName string, service ServiceType, region string) *IamAuthConfig {
	return &IamAuthConfig{
		clusterName: clusterName,
		service:     service,
		region:      region,
	}
}

// WithRefreshIntervalSeconds sets the refresh interval in seconds for IAM token renewal.
func (config *IamAuthConfig) WithRefreshIntervalSeconds(seconds uint32) *IamAuthConfig {
	config.refreshIntervalSeconds = &seconds
	return config
}

// WithCredentialProvider sets a custom credential provider for IAM authentication.
// When set, this provider is invoked to retrieve AWS credentials for IAM token signing
// instead of the default AWS credential chain.
func (config *IamAuthConfig) WithCredentialProvider(provider GlideCredentialProvider) *IamAuthConfig {
	config.credentialProvider = provider
	return config
}

// GetCredentialProvider returns the configured credential provider, or nil if none is set.
func (config *IamAuthConfig) GetCredentialProvider() GlideCredentialProvider {
	return config.credentialProvider
}

func (config *IamAuthConfig) toProtobuf() *protobuf.IamCredentials {
	iamCreds := &protobuf.IamCredentials{
		ClusterName: config.clusterName,
		Region:      config.region,
	}

	if config.service == ElastiCache {
		iamCreds.ServiceType = protobuf.ServiceType_ELASTICACHE
	} else {
		iamCreds.ServiceType = protobuf.ServiceType_MEMORYDB
	}

	if config.refreshIntervalSeconds != nil {
		iamCreds.RefreshIntervalSeconds = config.refreshIntervalSeconds
	}

	return iamCreds
}

// ServerCredentials represents the credentials for connecting to servers.
// Supports two authentication modes:
//   - Password-based authentication: Use username and password
//   - IAM authentication: Use username (required) and iamConfig
//
// These modes are mutually exclusive.
type ServerCredentials struct {
	// The username that will be used for authenticating connections to the servers. If not supplied, "default"
	// will be used for password-based authentication. Required for IAM authentication.
	username string
	// The password that will be used for authenticating connections to the servers.
	// Mutually exclusive with iamConfig.
	password string
	// IAM authentication configuration. Mutually exclusive with password.
	// The client will automatically generate and refresh the authentication token based on the provided configuration.
	iamConfig *IamAuthConfig
}

// NewServerCredentials returns a [ServerCredentials] struct with the given username and password.
func NewServerCredentials(username string, password string) *ServerCredentials {
	return &ServerCredentials{username: username, password: password}
}

// NewServerCredentialsWithDefaultUsername returns a [ServerCredentials] struct with a default username of "default" and the
// given password.
func NewServerCredentialsWithDefaultUsername(password string) *ServerCredentials {
	return &ServerCredentials{password: password}
}

// NewServerCredentialsWithIam returns a [ServerCredentials] struct configured for IAM authentication.
// The username is required for IAM authentication.
func NewServerCredentialsWithIam(username string, iamConfig *IamAuthConfig) (*ServerCredentials, error) {
	if username == "" {
		return nil, errors.New("username is required for IAM authentication")
	}
	if iamConfig == nil {
		return nil, errors.New("iamConfig cannot be nil")
	}
	return &ServerCredentials{username: username, iamConfig: iamConfig}, nil
}

func (creds *ServerCredentials) toProtobuf() *protobuf.AuthenticationInfo {
	authInfo := &protobuf.AuthenticationInfo{
		Username: creds.username,
		Password: creds.password,
	}

	if creds.iamConfig != nil {
		authInfo.IamCredentials = creds.iamConfig.toProtobuf()
	}

	return authInfo
}

// IsIamAuth returns true if this credential is configured for IAM authentication.
func (creds *ServerCredentials) IsIamAuth() bool {
	return creds.iamConfig != nil
}

// ReadFrom represents the client's read from strategy.
type ReadFrom int

const (
	// Primary - Always get from primary, in order to get the freshest data.
	Primary ReadFrom = iota
	// PreferReplica - Spread the requests between all replicas in a round-robin manner. If no replica is available, route the
	// requests to the primary.
	PreferReplica
	// Spread the read requests between replicas in the same client's AZ (Aviliablity zone) in a
	// round-robin manner, falling back to other replicas or the primary if needed.
	AzAffinity
	// Spread the read requests among nodes within the client's Availability Zone (AZ) in a round
	// robin manner, prioritizing local replicas, then the local primary, and falling back to any
	// replica or the primary if needed.
	AzAffinityReplicaAndPrimary
	// ReadFromAllNodes - Spread the read requests between all nodes (primary and replicas) in a round-robin manner.
	ReadFromAllNodes
	// AzAffinityAllNodes - Spread read requests round-robin across ALL nodes (primary and replicas) in the client's
	// Availability Zone (AZ). Falls back to round-robin across all nodes when no in-AZ node is available. Unlike
	// AzAffinityReplicaAndPrimary, this strategy does not prioritize replicas over the primary within the AZ.
	AzAffinityAllNodes
)

func mapReadFrom(readFrom ReadFrom) protobuf.ReadFrom {
	if readFrom == PreferReplica {
		return protobuf.ReadFrom_PreferReplica
	}

	if readFrom == AzAffinity {
		return protobuf.ReadFrom_AZAffinity
	}

	if readFrom == AzAffinityReplicaAndPrimary {
		return protobuf.ReadFrom_AZAffinityReplicasAndPrimary
	}

	if readFrom == ReadFromAllNodes {
		return protobuf.ReadFrom_AllNodes
	}

	if readFrom == AzAffinityAllNodes {
		return protobuf.ReadFrom_AZAffinityAllNodes
	}

	return protobuf.ReadFrom_Primary
}

// NodeDiscoveryMode controls how the client discovers node roles and topology in standalone mode.
type NodeDiscoveryMode int32

const (
	// NodeDiscoveryModeStandard verifies node roles via INFO REPLICATION, uses only provided addresses.
	NodeDiscoveryModeStandard NodeDiscoveryMode = 0
	// NodeDiscoveryModeStatic skips role detection. Trusts provided addresses as-is; first is primary.
	// Use when connecting through a proxy (e.g., Envoy) or when the topology is known and static.
	// Note: Do not set clientName when using this mode with a proxy.
	NodeDiscoveryModeStatic NodeDiscoveryMode = 1
	// NodeDiscoveryModeDiscoverAll discovers full topology (primary + all replicas) from any starting node.
	// Provide any single node address and the client will find and connect to all other nodes.
	NodeDiscoveryModeDiscoverAll NodeDiscoveryMode = 2
)

// AddressResolver is a callback interface for resolving server addresses before connection.
//
// When provided to a client configuration, this callback is invoked for each configured address
// during connection establishment and during cluster topology refreshes. The callback receives
// the configured host and port, and should return the actual host and port to use for the connection.
//
// Use cases:
//   - Custom DNS resolution for service discovery
//   - Address translation for proxy setups
//   - Dynamic endpoint resolution for cloud environments
//
// The resolver must be safe for concurrent use, as it may be called from multiple goroutines
// during connection and topology refresh.
type AddressResolver func(host string, port int) (string, int)

// resolveLibName validates and composes the library name reported to the server.
func resolveLibName(libName, clientInfoTag string) (string, error) {
	for _, value := range []struct {
		field string
		value string
	}{
		{field: "libName", value: libName},
		{field: "clientInfoTag", value: clientInfoTag},
	} {
		for _, r := range value.value {
			if r < '!' || r > '~' || r == '(' || r == ')' {
				return "", fmt.Errorf(
					"%s must contain only printable ASCII characters from '!' through '~', excluding '(' and ')'",
					value.field,
				)
			}
		}
	}

	if libName == "" {
		libName = "GlideGo"
	}
	if clientInfoTag != "" {
		libName += "(" + clientInfoTag + ")"
	}
	return libName, nil
}

type baseClientConfiguration struct {
	addresses             []NodeAddress
	useTLS                bool
	credentials           *ServerCredentials
	readFrom              ReadFrom
	requestTimeout        time.Duration
	clientName            string
	clientAZ              string
	libName               string
	clientInfoTag         string
	reconnectStrategy     *BackoffStrategy
	lazyConnect           bool
	DatabaseId            *int `json:"database_id,omitempty"`
	compressionConfig     *CompressionConfiguration
	clientSideCache       *ClientSideCache
	addressResolver       AddressResolver
	inflightRequestsLimit uint32
	clientCircuitBreaker  *ClientCircuitBreakerConfiguration
}

func (config *baseClientConfiguration) toProtobuf() (*protobuf.ConnectionRequest, error) {
	request := protobuf.ConnectionRequest{}
	for _, address := range config.addresses {
		request.Addresses = append(request.Addresses, address.toProtobuf())
	}

	if config.useTLS {
		request.TlsMode = protobuf.TlsMode_SecureTls
	} else {
		request.TlsMode = protobuf.TlsMode_NoTls
	}

	if config.credentials != nil {
		request.AuthenticationInfo = config.credentials.toProtobuf()
	}

	request.ReadFrom = mapReadFrom(config.readFrom)
	if config.requestTimeout != 0 {
		requestTimeout, err := utils.DurationToMilliseconds(config.requestTimeout)
		if err != nil {
			return nil, fmt.Errorf("setting request timeout returned an error: %w", err)
		}
		request.RequestTimeout = requestTimeout
	}

	if config.clientName != "" {
		request.ClientName = config.clientName
	}

	if config.clientAZ != "" {
		request.ClientAz = config.clientAZ
	}

	libName, err := resolveLibName(config.libName, config.clientInfoTag)
	if err != nil {
		return nil, err
	}
	request.LibName = libName

	if request.ReadFrom == protobuf.ReadFrom_AZAffinity ||
		request.ReadFrom == protobuf.ReadFrom_AZAffinityReplicasAndPrimary ||
		request.ReadFrom == protobuf.ReadFrom_AZAffinityAllNodes {
		if config.clientAZ == "" {
			return nil, errors.New(
				"client AZ must be set when using AZ affinity, AZ affinity with replicas and primary, or AZ affinity across all nodes",
			)
		}
	}

	if config.reconnectStrategy != nil {
		retryStrategyPb, err := config.reconnectStrategy.toProtobuf()
		if err != nil {
			return nil, fmt.Errorf("invalid reconnect strategy: %w", err)
		}
		request.ConnectionRetryStrategy = retryStrategyPb
	}

	if config.lazyConnect {
		request.LazyConnect = config.lazyConnect
	}

	if config.DatabaseId != nil {
		request.DatabaseId = uint32(*config.DatabaseId)
	}

	if config.compressionConfig != nil {
		compressionPb, err := config.compressionConfig.toProtobuf()
		if err != nil {
			return nil, fmt.Errorf("invalid compression configuration: %w", err)
		}
		request.CompressionConfig = compressionPb
	}

	if config.clientSideCache != nil {
		request.ClientSideCache = config.clientSideCache.toProtobuf()
	}

	if config.clientCircuitBreaker != nil {
		cbPb, err := config.clientCircuitBreaker.toProtobuf()
		if err != nil {
			return nil, fmt.Errorf("invalid circuit breaker configuration: %w", err)
		}
		request.ClientCircuitBreaker = cbPb
	}

	if config.inflightRequestsLimit != 0 {
		request.InflightRequestsLimit = config.inflightRequestsLimit
	}

	return &request, nil
}

// BackoffStrategy defines how and when the client should attempt to reconnect after a connection failure.
// The time between retry attempts increases exponentially according to the formula:
//
//	rand(0 ... factor * (exponentBase ^ N))
//
// where N is the number of failed attempts. The `rand(...)` component applies a jitter of up to `jitterPercent%`
// to introduce randomness and reduce retry storms.
//
// Once the maximum retry interval is reached, that interval will be reused for all subsequent retries until
// a successful connection is established. The client retries indefinitely.
//
// If no strategy is explicitly provided, a default backoff strategy will be used.
//
// A factor or exponent base of 0 is not used verbatim: the core substitutes its own default
// (factor 100, exponent base 2). A retry count of 0 is honored as-is.
type BackoffStrategy struct {
	// Number of retry attempts that the client should perform when disconnected from the server, where the time
	// between retries increases. Once the retries have reached the maximum value, the time between retries will remain
	// constant until a reconnect attempt is successful.
	numOfRetries uint32
	// The multiplier that will be applied to the waiting time between each retry.
	// This value is specified in milliseconds. A value of 0 means the core default (100) is used.
	factor uint32
	// The exponent base configured for the strategy. A value of 0 means the core default (2) is used.
	exponentBase uint32
	// The Jitter percent on the calculated duration, between 0 and 100. If not set, a default value will be used.
	jitterPercent *uint32
	// Out-of-range values seen by the setters, indexed like backoffFields. An array keeps the struct
	// comparable and makes a value copy independent of its source.
	invalid [len(backoffFields)]error
}

const (
	// maxBackoffValue is the largest retry count, factor and exponent base the core accepts, which
	// it represents as a uint32.
	maxBackoffValue = int64(math.MaxUint32)
	// maxJitterPercent is the largest jitter the core accepts: it derives the jitter bounds as
	// 1 ± jitterPercent/100, so anything above 100 makes the lower bound negative.
	maxJitterPercent = int64(100)
)

// backoffFields lists the settable fields in report order, so a configuration error names them
// deterministically.
var backoffFields = [...]string{"numOfRetries", "factor", "exponentBase", "jitterPercent"}

// Indexes into backoffFields.
const (
	numOfRetriesField = iota
	factorField
	exponentBaseField
	jitterPercentField
)

// NewBackoffStrategy returns a [BackoffStrategy] with the given configuration parameters.
//
// Each parameter must be between 0 and 2^32 - 1. Using a value outside that range leads to an
// invalid configuration, reported as an error when the client is created.
func NewBackoffStrategy(numOfRetries int, factor int, exponentBase int) *BackoffStrategy {
	strategy := &BackoffStrategy{}
	strategy.numOfRetries = strategy.toUint32(numOfRetriesField, numOfRetries, maxBackoffValue)
	strategy.factor = strategy.toUint32(factorField, factor, maxBackoffValue)
	strategy.exponentBase = strategy.toUint32(exponentBaseField, exponentBase, maxBackoffValue)
	return strategy
}

// WithJitterPercent sets the jitter percent.
//
// The jitter must be between 0 and 100. Using a value outside that range leads to an invalid
// configuration, reported as an error when the client is created.
func (strategy *BackoffStrategy) WithJitterPercent(jitter int) *BackoffStrategy {
	jitterPercent := strategy.toUint32(jitterPercentField, jitter, maxJitterPercent)
	strategy.jitterPercent = &jitterPercent
	return strategy
}

// toUint32 narrows a parameter to the uint32 the core expects. An out-of-range value is recorded
// instead of being wrapped around silently, because the setters cannot report it themselves. A valid
// value clears the field's earlier error, so the reported error always describes the current state.
func (strategy *BackoffStrategy) toUint32(field int, value int, maxValue int64) uint32 {
	strategy.invalid[field] = nil
	if value < 0 || int64(value) > maxValue {
		strategy.invalid[field] = fmt.Errorf(
			"%s must be between 0 and %d, got %d", backoffFields[field], maxValue, value,
		)
		return 0
	}
	return uint32(value)
}

func (strategy *BackoffStrategy) toProtobuf() (*protobuf.ConnectionRetryStrategy, error) {
	// Report every invalid field at once, in backoffFields order.
	if err := errors.Join(strategy.invalid[:]...); err != nil {
		return nil, err
	}

	protoStrategy := &protobuf.ConnectionRetryStrategy{
		NumberOfRetries: strategy.numOfRetries,
		Factor:          strategy.factor,
		ExponentBase:    strategy.exponentBase,
	}

	if strategy.jitterPercent != nil {
		protoStrategy.JitterPercent = proto.Uint32(*strategy.jitterPercent)
	}

	return protoStrategy, nil
}

// ClientConfiguration represents the configuration settings for a Standalone client.
type ClientConfiguration struct {
	baseClientConfiguration
	subscriptionConfig *StandaloneSubscriptionConfig
	AdvancedClientConfiguration
	// readOnly enables read-only mode for the standalone client.
	// When enabled, the client will skip primary node detection during connection initialization
	// and will reject write commands. This is useful for connecting to replica-only deployments.
	readOnly          bool
	nodeDiscoveryMode NodeDiscoveryMode
}

// NewClientConfiguration returns a [ClientConfiguration] with default configuration settings. For further
// configuration, use the [ClientConfiguration] With* methods.
func NewClientConfiguration() *ClientConfiguration {
	return &ClientConfiguration{}
}

// applyClientCertAndKey copies mTLS client cert/key state from tlsConfig onto request.
// The WithMutualTLS* methods validate their inputs, so this function trusts them:
// at most one of (bytes, paths) is set, and byte pairs are never empty.
//
// Byte mode sets request.ClientCert and ClientKey (proto fields 22/23).
// Path mode sets request.ClientCertPath and ClientKeyPath (fields 31/32) plus
// request.CertReload with Enabled=true and an optional IntervalSeconds (field 33).
func applyClientCertAndKey(tlsConfig *TlsConfiguration, request *protobuf.ConnectionRequest) {
	if len(tlsConfig.clientCertificate) > 0 {
		request.ClientCert = tlsConfig.clientCertificate
		request.ClientKey = tlsConfig.clientKey
		return
	}

	if len(tlsConfig.clientCertPath) > 0 {
		request.ClientCertPath = proto.String(tlsConfig.clientCertPath)
		request.ClientKeyPath = proto.String(tlsConfig.clientKeyPath)

		reload := &protobuf.ClientCertReloadConfig{Enabled: true}
		if tlsConfig.certReloadInterval > 0 {
			// certReloadInterval is a uint32 seconds value validated by
			// WithMutualTLSFromFiles; forward it straight to the wire field.
			reload.IntervalSeconds = proto.Uint32(tlsConfig.certReloadInterval)
		}
		request.CertReload = reload
	}
}

// applyTlsConfig copies TLS state onto request: insecure-TLS mode, root certificates,
// and (through applyClientCertAndKey) the mTLS client cert/key. Both ToProtobuf sites
// call it, so the standalone and cluster paths stay in sync.
func applyTlsConfig(tlsConfig *TlsConfiguration, request *protobuf.ConnectionRequest) error {
	// Handle insecure TLS mode
	if tlsConfig.UseInsecureTLS {
		if request.TlsMode == protobuf.TlsMode_NoTls {
			return errors.New("UseInsecureTLS cannot be enabled when UseTLS is disabled")
		}
		// Override SecureTls mode to InsecureTls when user explicitly requests it
		request.TlsMode = protobuf.TlsMode_InsecureTls
	}

	// Handle root certificates
	if tlsConfig.RootCertificates != nil {
		if len(tlsConfig.RootCertificates) == 0 {
			return errors.New("root certificates cannot be an empty byte array; use nil to use platform verifier")
		}
		request.RootCerts = [][]byte{tlsConfig.RootCertificates}
	}

	// Handle client certificate and key for mutual TLS
	applyClientCertAndKey(tlsConfig, request)
	return nil
}

func (config *ClientConfiguration) ToProtobuf() (*protobuf.ConnectionRequest, error) {
	request, err := config.baseClientConfiguration.toProtobuf()
	if err != nil {
		return nil, err
	}
	request.ClusterModeEnabled = false

	// Handle read-only mode validation and configuration
	if config.readOnly {
		// Validate that read-only mode is not combined with AZAffinity strategies
		if request.ReadFrom == protobuf.ReadFrom_AZAffinity ||
			request.ReadFrom == protobuf.ReadFrom_AZAffinityReplicasAndPrimary ||
			request.ReadFrom == protobuf.ReadFrom_AZAffinityAllNodes {
			return nil, errors.New("read-only mode is not compatible with AZAffinity strategies")
		}
		request.ReadOnly = proto.Bool(config.readOnly)
	}

	if config.nodeDiscoveryMode != NodeDiscoveryModeStandard {
		request.NodeDiscoveryMode = protobuf.NodeDiscoveryMode(config.nodeDiscoveryMode)
	}

	// TODO #7683: Confirm glide-core's error for Pub/Sub with RESP2 surfaces as a configuration error.
	if config.subscriptionConfig != nil {
		request.PubsubSubscriptions = config.subscriptionConfig.toProtobuf()
	}

	if config.AdvancedClientConfiguration.connectionTimeout != 0 {
		connectionTimeout, err := utils.DurationToMilliseconds(config.AdvancedClientConfiguration.connectionTimeout)
		if err != nil {
			return nil, fmt.Errorf("setting connection timeout returned an error: %w", err)
		}
		request.ConnectionTimeout = connectionTimeout
	}

	// Handle TCP_NODELAY configuration
	if config.AdvancedClientConfiguration.tcpNoDelay != nil {
		request.TcpNodelay = config.AdvancedClientConfiguration.tcpNoDelay
	}

	// Handle PubSub reconciliation interval
	if config.AdvancedClientConfiguration.pubsubReconciliationIntervalMs != nil {
		request.PubsubReconciliationIntervalMs = proto.Uint32(
			uint32(*config.AdvancedClientConfiguration.pubsubReconciliationIntervalMs),
		)
	}

	if config.AdvancedClientConfiguration.unresponsiveNodeThreshold != nil {
		threshold, err := utils.DurationToMilliseconds(*config.AdvancedClientConfiguration.unresponsiveNodeThreshold)
		if err == nil && threshold == 0 {
			err = errors.New("the threshold must be at least 1 millisecond")
		}
		if err != nil {
			return nil, fmt.Errorf("setting unresponsive node threshold returned an error: %w", err)
		}
		request.UnresponsiveNodeThresholdMs = proto.Uint32(threshold)
	}

	// Handle TLS configuration
	if config.AdvancedClientConfiguration.tlsConfig != nil {
		if err := applyTlsConfig(config.AdvancedClientConfiguration.tlsConfig, request); err != nil {
			return nil, err
		}
	}

	return request, nil
}

// WithAddress adds an address for a known node in the cluster to this configuration's list of addresses. WithAddress can be
// called multiple times to add multiple addresses to the list. If the server is in cluster mode the list can be partial, as
// the client will attempt to map out the cluster and find all nodes. If the server is in standalone mode, only nodes whose
// addresses were provided will be used by the client.
//
// For example:
//
//	config := NewClientConfiguration().
//	    WithAddress(&NodeAddress{
//	        Host: "sample-address-0001.use1.cache.amazonaws.com", Port: api.DefaultPort}).
//	    WithAddress(&NodeAddress{
//	        Host: "sample-address-0002.use1.cache.amazonaws.com", Port: api.DefaultPort})
func (config *ClientConfiguration) WithAddress(address *NodeAddress) *ClientConfiguration {
	config.addresses = append(config.addresses, *address)
	return config
}

// WithUseTLS configures the TLS settings for this configuration. Set to true if communication with the cluster should use
// Transport Level Security. This setting should match the TLS configuration of the server/cluster, otherwise the connection
// attempt will fail.
func (config *ClientConfiguration) WithUseTLS(useTLS bool) *ClientConfiguration {
	config.useTLS = useTLS
	return config
}

// WithLazyConnect configures whether the client should establish connections lazily. When set to true,
// the client will only establish connections when needed for the first operation, rather than
// immediately upon client creation.
func (config *ClientConfiguration) WithLazyConnect(lazyConnect bool) *ClientConfiguration {
	config.lazyConnect = lazyConnect
	return config
}

// WithCredentials sets the credentials for the authentication process. If none are set, the client will not authenticate
// itself with the server.
func (config *ClientConfiguration) WithCredentials(credentials *ServerCredentials) *ClientConfiguration {
	config.credentials = credentials
	return config
}

// WithReadFrom sets the client's [ReadFrom] strategy. If not set, [Primary] will be used.
func (config *ClientConfiguration) WithReadFrom(readFrom ReadFrom) *ClientConfiguration {
	config.readFrom = readFrom
	return config
}

// WithRequestTimeout sets the duration that the client should wait for a request to complete. This duration
// encompasses sending the request, awaiting for a response from the server, and any required reconnections or retries. If the
// specified timeout is exceeded for a pending request, it will result in a timeout error. If not set, a default value will be
// used.
//
// Using a negative value or a value that exceeds the max duration of 2^32 - 1 milliseconds will lead to an invalid
// configuration.
func (config *ClientConfiguration) WithRequestTimeout(requestTimeout time.Duration) *ClientConfiguration {
	config.requestTimeout = requestTimeout
	return config
}

// WithClientName sets the client name to be used for the client. Will be used with CLIENT SETNAME command during connection
// establishment.
func (config *ClientConfiguration) WithClientName(clientName string) *ClientConfiguration {
	config.clientName = clientName
	return config
}

// WithClientAZ sets the client's Availability Zone (AZ) to be used for the client. Surrounding whitespace is
// trimmed, so a whitespace-only AZ counts as unset.
func (config *ClientConfiguration) WithClientAZ(clientAZ string) *ClientConfiguration {
	config.clientAZ = strings.TrimSpace(clientAZ)
	return config
}

// WithLibName sets an optional library-name override sent with CLIENT SETINFO LIB-NAME during connection
// establishment. An empty value uses the default "GlideGo". When [WithClientInfoTag] is also configured, the tag
// is appended in parentheses (for example, "custom-lib(my-tag)"). Every character in a non-empty value must be
// printable ASCII from '!' (U+0021) through '~' (U+007E), inclusive, excluding '(' and ')'; validation occurs at
// client creation time.
// See [validateClientAttr].
// [validateClientAttr]: https://github.com/valkey-io/valkey/blob/4e98093b208f956050fb441d89e1e2d7f91ac466/src/networking.c
func (config *ClientConfiguration) WithLibName(libName string) *ClientConfiguration {
	config.libName = libName
	return config
}

// WithClientInfoTag sets an optional attribution tag appended to the effective library name in parentheses.
// For example, configuring the tag "framework:1.2" results in the library name "GlideGo(framework:1.2)".
// An empty value adds no suffix. Every character in a non-empty value must be printable ASCII from '!' (U+0021)
// through '~' (U+007E), inclusive, excluding '(' and ')'; validation occurs at client creation time.
// See [validateClientAttr].
// [validateClientAttr]: https://github.com/valkey-io/valkey/blob/4e98093b208f956050fb441d89e1e2d7f91ac466/src/networking.c
func (config *ClientConfiguration) WithClientInfoTag(clientInfoTag string) *ClientConfiguration {
	config.clientInfoTag = clientInfoTag
	return config
}

// WithReconnectStrategy sets the [BackoffStrategy] used to determine how and when to reconnect, in case of connection
// failures. If not set, a default backoff strategy will be used.
func (config *ClientConfiguration) WithReconnectStrategy(strategy *BackoffStrategy) *ClientConfiguration {
	config.reconnectStrategy = strategy
	return config
}

// WithDatabaseId sets the index of the logical database to connect to.
func (config *ClientConfiguration) WithDatabaseId(id int) *ClientConfiguration {
	config.DatabaseId = &id
	return config
}

// WithCompressionConfiguration sets the compression configuration for the client.
// When configured, values sent to the server will be automatically compressed if they
// meet the minimum size threshold. Compressed values are decompressed on retrieval. See [CompressionConfiguration].
func (config *ClientConfiguration) WithCompressionConfiguration(
	compressionConfig *CompressionConfiguration,
) *ClientConfiguration {
	config.compressionConfig = compressionConfig
	return config
}

// WithAdvancedConfiguration sets the advanced configuration settings for the client.
func (config *ClientConfiguration) WithAdvancedConfiguration(
	advancedConfig *AdvancedClientConfiguration,
) *ClientConfiguration {
	config.AdvancedClientConfiguration = *advancedConfig
	return config
}

// WithSubscriptionConfig sets the subscription configuration for the client.
func (config *ClientConfiguration) WithSubscriptionConfig(
	subscriptionConfig *StandaloneSubscriptionConfig,
) *ClientConfiguration {
	config.subscriptionConfig = subscriptionConfig
	return config
}

// WithReadOnly enables read-only mode for the standalone client.
// When enabled, the client will skip primary node detection during connection initialization
// and will reject write commands. This is useful for connecting to replica-only deployments.
//
// Note: Read-only mode is not compatible with AzAffinity, AzAffinityReplicaAndPrimary, or
// AzAffinityAllNodes read strategies. Attempting to use these combinations will result in an
// error during client creation.
func (config *ClientConfiguration) WithReadOnly(readOnly bool) *ClientConfiguration {
	config.readOnly = readOnly
	return config
}

// WithClientSideCache sets the client-side cache configuration for the client.
// When provided, the client will use local caching to reduce network round-trips
// and server load for cacheable read commands.
func (config *ClientConfiguration) WithClientSideCache(
	clientSideCache *ClientSideCache,
) *ClientConfiguration {
	config.clientSideCache = clientSideCache
	return config
}

// WithNodeDiscoveryMode sets the node discovery mode for the standalone client.
// See [NodeDiscoveryMode] for available modes.
func (config *ClientConfiguration) WithNodeDiscoveryMode(mode NodeDiscoveryMode) *ClientConfiguration {
	config.nodeDiscoveryMode = mode
	return config
}

// WithAddressResolver sets a custom address resolver for the standalone client.
// The resolver is called during connection establishment and topology refresh to translate
// addresses before connecting. Return the original host and port to use them unchanged.
func (config *ClientConfiguration) WithAddressResolver(resolver AddressResolver) *ClientConfiguration {
	config.addressResolver = resolver
	return config
}

// WithClientCircuitBreaker sets the client-wide circuit breaker configuration.
func (config *ClientConfiguration) WithClientCircuitBreaker(
	cb *ClientCircuitBreakerConfiguration,
) *ClientConfiguration {
	config.clientCircuitBreaker = cb
	return config
}

// WithInflightRequestsLimit sets the maximum number of concurrent requests allowed to be in-flight (sent but not yet
// completed). This limit is used to control memory usage and prevent the client from overwhelming the server or getting
// stuck in case of a queue backlog. If not set, a default value of 1000 will be used.
func (config *ClientConfiguration) WithInflightRequestsLimit(limit uint32) *ClientConfiguration {
	config.inflightRequestsLimit = limit
	return config
}

func (config *ClientConfiguration) GetAddressResolver() AddressResolver {
	return config.addressResolver
}

func (config *ClientConfiguration) GetCredentialProvider() GlideCredentialProvider {
	if config.credentials != nil && config.credentials.iamConfig != nil {
		return config.credentials.iamConfig.credentialProvider
	}
	return nil
}

// HasIamAuthentication reports whether IAM authentication is configured.
func (config *ClientConfiguration) HasIamAuthentication() bool {
	return config.credentials != nil && config.credentials.iamConfig != nil
}

func (config *ClientConfiguration) HasSubscription() bool {
	return config.subscriptionConfig != nil
}

func (config *ClientConfiguration) GetSubscription() *StandaloneSubscriptionConfig {
	if config.HasSubscription() {
		return config.subscriptionConfig
	}
	return nil
}

// ClusterClientConfiguration represents the configuration settings for a Cluster Glide client.
// Note: Currently, the reconnection strategy in cluster mode is not configurable, and exponential backoff with fixed values is
// used.
type ClusterClientConfiguration struct {
	baseClientConfiguration
	subscriptionConfig        *ClusterSubscriptionConfig
	recoveryRequestsQueueSize *uint32
	searchCoordinator         bool
	AdvancedClusterClientConfiguration
}

// NewClusterClientConfiguration returns a [ClusterClientConfiguration] with default configuration settings. For
// further configuration, use the [ClientConfiguration] With* methods.
func NewClusterClientConfiguration() *ClusterClientConfiguration {
	return &ClusterClientConfiguration{
		baseClientConfiguration:            baseClientConfiguration{},
		AdvancedClusterClientConfiguration: AdvancedClusterClientConfiguration{},
	}
}

func (config *ClusterClientConfiguration) ToProtobuf() (*protobuf.ConnectionRequest, error) {
	request, err := config.baseClientConfiguration.toProtobuf()
	if err != nil {
		return nil, err
	}

	request.ClusterModeEnabled = true
	if config.AdvancedClusterClientConfiguration.connectionTimeout != 0 {
		connectionTimeout, err := utils.DurationToMilliseconds(config.AdvancedClusterClientConfiguration.connectionTimeout)
		if err != nil {
			return nil, fmt.Errorf("setting connection timeout returned an error: %w", err)
		}
		request.ConnectionTimeout = connectionTimeout
	}
	// TODO #7683: Confirm glide-core's error for Pub/Sub with RESP2 surfaces as a configuration error.
	if config.subscriptionConfig != nil {
		request.PubsubSubscriptions = config.subscriptionConfig.toProtobuf()
	}
	request.RefreshTopologyFromInitialNodes = config.AdvancedClusterClientConfiguration.refreshTopologyFromInitialNodes

	// Handle periodic topology checks configuration
	if config.AdvancedClusterClientConfiguration.periodicChecks != nil {
		switch v := config.AdvancedClusterClientConfiguration.periodicChecks.(type) {
		case PeriodicChecksDisabled:
			request.PeriodicChecks = &protobuf.ConnectionRequest_PeriodicChecksDisabled{
				PeriodicChecksDisabled: &protobuf.PeriodicChecksDisabled{},
			}
		case PeriodicChecksManualInterval:
			request.PeriodicChecks = &protobuf.ConnectionRequest_PeriodicChecksManualInterval{
				PeriodicChecksManualInterval: &protobuf.PeriodicChecksManualInterval{
					DurationInSec: v.DurationInSec,
				},
			}
		case PeriodicChecksEnabled:
			// Default behavior - no need to set anything in protobuf
		}
	}

	// Handle TCP_NODELAY configuration
	if config.AdvancedClusterClientConfiguration.tcpNoDelay != nil {
		request.TcpNodelay = config.AdvancedClusterClientConfiguration.tcpNoDelay
	}

	// Handle PubSub reconciliation interval
	if config.AdvancedClusterClientConfiguration.pubsubReconciliationIntervalMs != nil {
		request.PubsubReconciliationIntervalMs = proto.Uint32(
			uint32(*config.AdvancedClusterClientConfiguration.pubsubReconciliationIntervalMs),
		)
	}

	if config.AdvancedClusterClientConfiguration.unresponsiveNodeThreshold != nil {
		threshold, err := utils.DurationToMilliseconds(*config.AdvancedClusterClientConfiguration.unresponsiveNodeThreshold)
		if err == nil && threshold == 0 {
			err = errors.New("the threshold must be at least 1 millisecond")
		}
		if err != nil {
			return nil, fmt.Errorf("setting unresponsive node threshold returned an error: %w", err)
		}
		request.UnresponsiveNodeThresholdMs = proto.Uint32(threshold)
	}

	// Handle TLS configuration
	if config.AdvancedClusterClientConfiguration.tlsConfig != nil {
		if err := applyTlsConfig(config.AdvancedClusterClientConfiguration.tlsConfig, request); err != nil {
			return nil, err
		}
	}

	if config.recoveryRequestsQueueSize != nil {
		request.RecoveryRequestsQueueSize = config.recoveryRequestsQueueSize
	}

	if config.searchCoordinator {
		request.SearchCoordinator = config.searchCoordinator
	}

	return request, nil
}

// WithAddress adds an address for a known node in the cluster to this configuration's list of addresses. WithAddress can be
// called multiple times to add multiple addresses to the list. If the server is in cluster mode the list can be partial, as
// the client will attempt to map out the cluster and find all nodes. If the server is in standalone mode, only nodes whose
// addresses were provided will be used by the client.
//
// For example:
//
//	config := NewClusterClientConfiguration().
//	    WithAddress(&NodeAddress{
//	        Host: "sample-address-0001.use1.cache.amazonaws.com", Port: api.DefaultPort}).
//	    WithAddress(&NodeAddress{
//	        Host: "sample-address-0002.use1.cache.amazonaws.com", Port: api.DefaultPort})
func (config *ClusterClientConfiguration) WithAddress(address *NodeAddress) *ClusterClientConfiguration {
	config.addresses = append(config.addresses, *address)
	return config
}

// WithUseTLS configures the TLS settings for this configuration. Set to true if communication with the cluster should use
// Transport Level Security. This setting should match the TLS configuration of the server/cluster, otherwise the connection
// attempt will fail.
func (config *ClusterClientConfiguration) WithUseTLS(useTLS bool) *ClusterClientConfiguration {
	config.useTLS = useTLS
	return config
}

// WithLazyConnect configures whether the client should establish connections lazily. When set to true,
// the client will only establish connections when needed for the first operation, rather than
// immediately upon client creation.
func (config *ClusterClientConfiguration) WithLazyConnect(lazyConnect bool) *ClusterClientConfiguration {
	config.lazyConnect = lazyConnect
	return config
}

// WithSearchCoordinator configures whether the client routes FT.SEARCH, FT.AGGREGATE and FT.PROFILE (without WITHCURSOR or
// LOCALONLY) to a random slot instead of the slot of the index name, so queries spread across shards. It changes only the
// slot; the configured ReadFrom strategy still picks the node within that shard. Defaults to false.
//
// Requires the valkey-search coordinator (the module loaded with `--use-coordinator`) to be running on every shard. Without
// it, queries fail with "Index not found" on shards that do not hold the index, or, when the index exists on every primary,
// return only the documents of the shard they reach.
func (config *ClusterClientConfiguration) WithSearchCoordinator(searchCoordinator bool) *ClusterClientConfiguration {
	config.searchCoordinator = searchCoordinator
	return config
}

// WithCredentials sets the credentials for the authentication process. If none are set, the client will not authenticate
// itself with the server.
func (config *ClusterClientConfiguration) WithCredentials(
	credentials *ServerCredentials,
) *ClusterClientConfiguration {
	config.credentials = credentials
	return config
}

// WithReadFrom sets the client's [ReadFrom] strategy. If not set, [Primary] will be used.
func (config *ClusterClientConfiguration) WithReadFrom(readFrom ReadFrom) *ClusterClientConfiguration {
	config.readFrom = readFrom
	return config
}

// WithRequestTimeout sets the duration that the client should wait for a request to complete. This duration
// encompasses sending the request, awaiting a response from the server, and any required reconnections or retries. If the
// specified timeout is exceeded for a pending request, it will result in a timeout error. If not set, a default value will be
// used.
//
// Using a negative value or a value that exceeds the max duration of 2^32 - 1 milliseconds will lead to an invalid
// configuration.
func (config *ClusterClientConfiguration) WithRequestTimeout(requestTimeout time.Duration) *ClusterClientConfiguration {
	config.requestTimeout = requestTimeout
	return config
}

// WithClientName sets the client name to be used for the client. Will be used with CLIENT SETNAME command during connection
// establishment.
func (config *ClusterClientConfiguration) WithClientName(clientName string) *ClusterClientConfiguration {
	config.clientName = clientName
	return config
}

// WithClientAZ sets the client's Availability Zone (AZ) to be used for the client. Surrounding whitespace is
// trimmed, so a whitespace-only AZ counts as unset.
func (config *ClusterClientConfiguration) WithClientAZ(clientAZ string) *ClusterClientConfiguration {
	config.clientAZ = strings.TrimSpace(clientAZ)
	return config
}

// WithLibName sets an optional library-name override sent with CLIENT SETINFO LIB-NAME during connection
// establishment. An empty value uses the default "GlideGo". When [WithClientInfoTag] is also configured, the tag
// is appended in parentheses (for example, "custom-lib(my-tag)"). Every character in a non-empty value must be
// printable ASCII from '!' (U+0021) through '~' (U+007E), inclusive, excluding '(' and ')'; validation occurs at
// client creation time.
// See [validateClientAttr].
// [validateClientAttr]: https://github.com/valkey-io/valkey/blob/4e98093b208f956050fb441d89e1e2d7f91ac466/src/networking.c
func (config *ClusterClientConfiguration) WithLibName(libName string) *ClusterClientConfiguration {
	config.libName = libName
	return config
}

// WithClientInfoTag sets an optional attribution tag appended to the effective library name in parentheses.
// For example, configuring the tag "framework:1.2" results in the library name "GlideGo(framework:1.2)".
// An empty value adds no suffix. Every character in a non-empty value must be printable ASCII from '!' (U+0021)
// through '~' (U+007E), inclusive, excluding '(' and ')'; validation occurs at client creation time.
// See [validateClientAttr].
// [validateClientAttr]: https://github.com/valkey-io/valkey/blob/4e98093b208f956050fb441d89e1e2d7f91ac466/src/networking.c
func (config *ClusterClientConfiguration) WithClientInfoTag(clientInfoTag string) *ClusterClientConfiguration {
	config.clientInfoTag = clientInfoTag
	return config
}

// WithReconnectStrategy sets the [BackoffStrategy] used to determine how and when to reconnect, in case of connection
// failures. If not set, a default backoff strategy will be used.
func (config *ClusterClientConfiguration) WithReconnectStrategy(
	strategy *BackoffStrategy,
) *ClusterClientConfiguration {
	config.reconnectStrategy = strategy
	return config
}

// WithDatabaseId sets the index of the logical database to connect to.
func (config *ClusterClientConfiguration) WithDatabaseId(id int) *ClusterClientConfiguration {
	config.DatabaseId = &id
	return config
}

// WithCompressionConfiguration sets the compression configuration for the cluster client.
// When configured, values sent to the server will be automatically compressed if they
// meet the minimum size threshold. Compressed values are decompressed on retrieval. See [CompressionConfiguration].
func (config *ClusterClientConfiguration) WithCompressionConfiguration(
	compressionConfig *CompressionConfiguration,
) *ClusterClientConfiguration {
	config.compressionConfig = compressionConfig
	return config
}

// WithAdvancedConfiguration sets the advanced configuration settings for the client.
func (config *ClusterClientConfiguration) WithAdvancedConfiguration(
	advancedConfig *AdvancedClusterClientConfiguration,
) *ClusterClientConfiguration {
	config.AdvancedClusterClientConfiguration = *advancedConfig
	return config
}

// WithSubscriptionConfig sets the subscription configuration for the client.
func (config *ClusterClientConfiguration) WithSubscriptionConfig(
	subscriptionConfig *ClusterSubscriptionConfig,
) *ClusterClientConfiguration {
	config.subscriptionConfig = subscriptionConfig
	return config
}

// WithClientSideCache sets the client-side cache configuration for the cluster client.
// When provided, the client will use local caching to reduce network round-trips
// and server load for cacheable read commands.
func (config *ClusterClientConfiguration) WithClientSideCache(
	clientSideCache *ClientSideCache,
) *ClusterClientConfiguration {
	config.clientSideCache = clientSideCache
	return config
}

// WithAddressResolver sets a custom address resolver for the cluster client.
// The resolver is called during connection establishment and topology refresh to translate
// addresses before connecting. Return the original host and port to use them unchanged.
func (config *ClusterClientConfiguration) WithAddressResolver(resolver AddressResolver) *ClusterClientConfiguration {
	config.addressResolver = resolver
	return config
}

// WithClientCircuitBreaker sets the client-wide circuit breaker configuration.
func (config *ClusterClientConfiguration) WithClientCircuitBreaker(
	cb *ClientCircuitBreakerConfiguration,
) *ClusterClientConfiguration {
	config.clientCircuitBreaker = cb
	return config
}

// WithInflightRequestsLimit sets the maximum number of concurrent requests allowed to be in-flight (sent but not yet
// completed). This limit is used to control memory usage and prevent the client from overwhelming the server or getting
// stuck in case of a queue backlog. If not set, a default value of 1000 will be used.
func (config *ClusterClientConfiguration) WithInflightRequestsLimit(limit uint32) *ClusterClientConfiguration {
	config.inflightRequestsLimit = limit
	return config
}

// WithRecoveryRequestsQueueSize sets the maximum number of requests to buffer in the
// recovery queue when a cluster reconnect is in progress. Buffered requests are retried
// transparently after reconnection. Requests beyond this limit are failed immediately.
// Set to 0 to disable the recovery queue and use fail-fast behavior.
// If not set, a default value of 1000 will be used.
func (config *ClusterClientConfiguration) WithRecoveryRequestsQueueSize(size uint32) *ClusterClientConfiguration {
	config.recoveryRequestsQueueSize = &size
	return config
}

func (config *ClusterClientConfiguration) HasSubscription() bool {
	return config.subscriptionConfig != nil
}

func (config *ClusterClientConfiguration) GetAddressResolver() AddressResolver {
	return config.addressResolver
}

func (config *ClusterClientConfiguration) GetCredentialProvider() GlideCredentialProvider {
	if config.credentials != nil && config.credentials.iamConfig != nil {
		return config.credentials.iamConfig.credentialProvider
	}
	return nil
}

func (config *ClusterClientConfiguration) GetSubscription() *ClusterSubscriptionConfig {
	if config.HasSubscription() {
		return config.subscriptionConfig
	}
	return nil
}

// ClientCircuitBreakerConfiguration configures the client-wide circuit breaker.
// The circuit breaker detects sustained error rates and rejects requests before they enter the core.
type ClientCircuitBreakerConfiguration struct {
	// Sliding window duration in milliseconds for error rate calculation. Default: 10000.
	WindowSizeMs uint32
	// Error rate (0.0-1.0) within the window to trip the breaker. Default: 0.5.
	FailureRateThreshold float32
	// Minimum errors within window before rate is evaluated. Default: 50.
	MinErrors uint32
	// Time in milliseconds in Open state before allowing a probe. Default: 5000.
	OpenTimeoutMs uint32
	// Whether timeouts count toward tripping. Default: false.
	CountTimeouts bool
	// Consecutive successful probes needed before closing. Default: 3.
	ConsecutiveSuccesses uint32
}

func (config *ClientCircuitBreakerConfiguration) toProtobuf() (*protobuf.ClientCircuitBreakerConfig, error) {
	if config.FailureRateThreshold != 0 && (config.FailureRateThreshold <= 0.0 || config.FailureRateThreshold > 1.0) {
		return nil, errors.New("FailureRateThreshold must be between 0.0 (exclusive) and 1.0 (inclusive)")
	}
	return &protobuf.ClientCircuitBreakerConfig{
		WindowSizeMs:         config.WindowSizeMs,
		FailureRateThreshold: config.FailureRateThreshold,
		MinErrors:            config.MinErrors,
		OpenTimeoutMs:        config.OpenTimeoutMs,
		CountTimeouts:        config.CountTimeouts,
		ConsecutiveSuccesses: config.ConsecutiveSuccesses,
	}, nil
}

// TlsConfiguration represents TLS-specific configuration settings.
//
// Use RootCertificates and UseInsecureTLS to control server verification.
//
// For mutual TLS, pick one of [TlsConfiguration.WithMutualTLS] (in-memory PEM
// bytes) or [TlsConfiguration.WithMutualTLSFromFiles] (paths on disk; the GLIDE
// core re-reads them periodically to pick up rotated material).
//
// Example: static byte-based mTLS loaded once at startup.
//
//	cert, key, err := config.LoadClientCertificateAndKeyFromFile(
//	    "/etc/glide/client.pem", "/etc/glide/client.key")
//	if err != nil {
//	    return err
//	}
//	tls, err := config.NewTlsConfiguration().WithMutualTLS(cert, key)
//	if err != nil {
//	    return err
//	}
//	advCfg := config.NewAdvancedClientConfiguration().WithTlsConfiguration(tls)
//	cfg := config.NewClientConfiguration().
//	    WithAddress(&config.NodeAddress{Host: "cache.example", Port: 6379}).
//	    WithUseTLS(true).
//	    WithAdvancedConfiguration(advCfg)
//	client, err := glide.NewClient(cfg)
//
// Example: path-based mTLS with automatic reload every 60 seconds.
//
//	tls, err := config.NewTlsConfiguration().WithMutualTLSFromFiles(
//	    "/etc/glide/client.pem", "/etc/glide/client.key",
//	    config.WithReloadInterval(60))
//	if err != nil {
//	    return err
//	}
type TlsConfiguration struct {
	// RootCertificates contains custom root certificate data for TLS connections in PEM format.
	//
	// When provided, these certificates will be used instead of the system's default trust store.
	// If set to an empty byte array (non-nil but length 0), an error will be returned.
	// If nil, the system's default certificate trust store will be used (platform verifier).
	//
	// The certificate data should be in PEM format as a byte array.
	RootCertificates []byte

	// TODO #7707: Document that RootCertificates or IAM authentication with UseInsecureTLS
	// is rejected.

	// UseInsecureTLS bypasses TLS certificate verification when set to true.
	//
	// When enabled, the client skips certificate validation. This is useful when connecting
	// to servers or clusters using self-signed certificates, or when DNS entries (e.g., CNAMEs)
	// don't match certificate hostnames.
	//
	// This setting is typically used in development or testing environments. It is strongly
	// discouraged in production, as it introduces security risks such as man-in-the-middle attacks.
	//
	// Only valid if TLS is already enabled in the base client configuration.
	// Enabling it without TLS will result in an error.
	//
	// Default: false (verification is enforced).
	UseInsecureTLS bool

	// Unexported mTLS state. Only the WithMutualTLS* methods write these fields, and
	// each writes a consistent pair, so callers cannot reach an invalid combination.
	//
	// State 1 (no mTLS): all five fields zero.
	// State 2 (static bytes): clientCertificate and clientKey are non-nil and non-empty;
	//                         path fields empty; certReloadInterval zero.
	// State 3 (path + reload): clientCertPath and clientKeyPath non-empty; byte fields nil;
	//                          certReloadInterval is zero (core default cadence) or a
	//                          positive uint32 seconds value from WithReloadInterval.
	clientCertificate  []byte
	clientKey          []byte
	clientCertPath     string
	clientKeyPath      string
	certReloadInterval uint32
}

// NewTlsConfiguration returns a new [TlsConfiguration] with default settings (uses platform verifier).
func NewTlsConfiguration() *TlsConfiguration {
	return &TlsConfiguration{}
}

// WithRootCertificates sets custom root certificates for TLS connections.
// The certificates should be in PEM format.
// Pass nil to use the system's default trust store (default behavior).
// Passing an empty byte array will result in an error during connection.
func (config *TlsConfiguration) WithRootCertificates(rootCerts []byte) *TlsConfiguration {
	config.RootCertificates = rootCerts
	return config
}

// WithInsecureTLS enables or disables insecure TLS mode.
//
// When enabled (true), TLS certificate verification is bypassed. This is useful for development
// and testing with self-signed certificates, but should never be used in production.
//
// Only valid if TLS is already enabled in the base client configuration.
// Attempting to enable insecure TLS without TLS enabled will result in an error during connection.
//
// Default: false (verification is enforced).
func (config *TlsConfiguration) WithInsecureTLS(insecure bool) *TlsConfiguration {
	config.UseInsecureTLS = insecure
	return config
}

// MutualTLSOption is an optional argument to [TlsConfiguration.WithMutualTLSFromFiles].
// Options are variadic and applied in order.
//
// The only way to get one is through the exported constructors (currently
// [WithReloadInterval]). applyMutualTLS is unexported, so packages outside
// this one cannot implement the interface.
type MutualTLSOption interface {
	applyMutualTLS(*mtlsSettings)
}

// mtlsSettings collects option values before they are validated and applied
// to the TlsConfiguration.
type mtlsSettings struct {
	// reloadInterval is a pointer so we can tell "option not passed" (nil,
	// use the core default cadence) apart from an explicit
	// WithReloadInterval(0) (a value we then validate and reject).
	reloadInterval *uint32
}

// reloadIntervalOption is the concrete option produced by [WithReloadInterval].
type reloadIntervalOption struct{ interval uint32 }

func (o reloadIntervalOption) applyMutualTLS(s *mtlsSettings) {
	d := o.interval
	s.reloadInterval = &d
}

// WithReloadInterval overrides the cert reload cadence for
// [TlsConfiguration.WithMutualTLSFromFiles]. The value is a whole number of
// seconds and must be positive; WithMutualTLSFromFiles rejects zero.
//
// The protobuf field is uint32 seconds, so the parameter is uint32. That
// removes any risk of rounding or truncation at the API boundary and makes
// the [MaxUint32] upper bound and non-negativity guaranteed by the type.
func WithReloadInterval(seconds uint32) MutualTLSOption {
	return reloadIntervalOption{interval: seconds}
}

// WithMutualTLS enables mutual TLS with an in-memory PEM cert and key loaded
// once at connection time. The material is static; nothing is reloaded later.
// For automatic rotation of on-disk material, use
// [TlsConfiguration.WithMutualTLSFromFiles].
//
// Both clientCert and clientKey must be non-empty PEM byte slices. If either
// is nil or empty, this returns an error and leaves the receiver unchanged.
//
// Use [LoadClientCertificateAndKeyFromFile] to read PEM material off disk:
//
//	cert, key, err := config.LoadClientCertificateAndKeyFromFile(
//	    "/path/to/client-cert.pem", "/path/to/client-key.pem")
//	if err != nil {
//	    return err
//	}
//	tls, err := config.NewTlsConfiguration().WithMutualTLS(cert, key)
//	if err != nil {
//	    return err
//	}
//
// Calling this after [TlsConfiguration.WithMutualTLSFromFiles] replaces the
// path-based state with the new byte-based state.
func (config *TlsConfiguration) WithMutualTLS(clientCert, clientKey []byte) (*TlsConfiguration, error) {
	if len(clientCert) == 0 {
		return nil, fmt.Errorf("WithMutualTLS: clientCert must be non-empty; got %d-byte slice", len(clientCert))
	}
	if len(clientKey) == 0 {
		return nil, fmt.Errorf("WithMutualTLS: clientKey must be non-empty; got %d-byte slice", len(clientKey))
	}
	config.clientCertificate = clientCert
	config.clientKey = clientKey
	config.clientCertPath = ""
	config.clientKeyPath = ""
	config.certReloadInterval = 0
	return config, nil
}

// WithMutualTLSFromFiles enables mutual TLS by pointing at cert and key files
// on disk. The GLIDE core reads them at connect time and re-reads them
// periodically so rotated material is picked up. If no [WithReloadInterval]
// option is passed, the cadence is the core's default (currently 300 seconds).
// Pass [WithReloadInterval](seconds) to override it.
//
// Both certPath and keyPath must be non-empty. A reload interval, if passed,
// must be positive. The value is uint32 seconds; the underlying protobuf field
// cannot represent sub-second cadences.
//
// Calling this after [TlsConfiguration.WithMutualTLS] replaces the byte-based
// state with the new path-based state.
func (config *TlsConfiguration) WithMutualTLSFromFiles(
	certPath, keyPath string, opts ...MutualTLSOption,
) (*TlsConfiguration, error) {
	if len(certPath) == 0 {
		return nil, fmt.Errorf("WithMutualTLSFromFiles: certPath must be non-empty; got %q", certPath)
	}
	if len(keyPath) == 0 {
		return nil, fmt.Errorf("WithMutualTLSFromFiles: keyPath must be non-empty; got %q", keyPath)
	}

	var settings mtlsSettings
	for _, opt := range opts {
		opt.applyMutualTLS(&settings)
	}

	// interval is zero when the caller did not pass WithReloadInterval; any
	// user-supplied value is validated to be positive.
	// applyClientCertAndKey relies on that: it treats certReloadInterval == 0
	// as "not specified" and only emits IntervalSeconds when the value is > 0.
	var interval uint32
	if settings.reloadInterval != nil {
		if *settings.reloadInterval == 0 {
			return nil, fmt.Errorf(
				"WithMutualTLSFromFiles: reload interval must be positive; got 0")
		}
		interval = *settings.reloadInterval
	}

	config.clientCertificate = nil
	config.clientKey = nil
	config.clientCertPath = certPath
	config.clientKeyPath = keyPath
	config.certReloadInterval = interval
	return config, nil
}

// LoadRootCertificatesFromFile reads a PEM-encoded certificate file and returns its contents as a byte array.
// This is a convenience function for loading custom root certificates from disk.
//
// Parameters:
//   - path: The file path to the PEM-encoded certificate file
//
// Returns:
//   - []byte: The certificate data in PEM format
//   - error: An error if the file cannot be read
//
// Example usage:
//
//	certs, err := config.LoadRootCertificatesFromFile("/path/to/ca-cert.pem")
//	if err != nil {
//	    log.Fatal(err)
//	}
//	tlsConfig := config.NewTlsConfiguration().WithRootCertificates(certs)
//	advancedConfig := config.NewAdvancedClientConfiguration().WithTlsConfiguration(tlsConfig)
func LoadRootCertificatesFromFile(path string) ([]byte, error) {
	return loadPEMFile(path, "certificate")
}

// loadPEMFile reads a PEM-encoded file and returns its contents. label is used
// in error messages ("certificate", "client certificate", "client key") so
// callers can report which file failed.
func loadPEMFile(path, label string) ([]byte, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("failed to read %s file: %w", label, err)
	}

	if len(data) == 0 {
		return nil, fmt.Errorf("%s file is empty: %s", label, path)
	}

	return data, nil
}

// LoadClientCertificateAndKeyFromFile reads PEM-encoded client cert and key
// files and returns their contents as byte slices, ready to pass to
// [TlsConfiguration.WithMutualTLS]. It mirrors [crypto/tls.LoadX509KeyPair]:
// one call reads both files with a single error path.
//
// If either file is missing, unreadable, or empty, both return slices are nil
// and the error names the file that failed.
//
// Example:
//
//	cert, key, err := config.LoadClientCertificateAndKeyFromFile(
//	    "/path/to/client-cert.pem", "/path/to/client-key.pem")
//	if err != nil {
//	    return err
//	}
//	tlsConfig, err := config.NewTlsConfiguration().WithMutualTLS(cert, key)
//	if err != nil {
//	    return err
//	}
func LoadClientCertificateAndKeyFromFile(certPath, keyPath string) (cert, key []byte, err error) {
	cert, err = loadPEMFile(certPath, "client certificate")
	if err != nil {
		return nil, nil, err
	}
	key, err = loadPEMFile(keyPath, "client key")
	if err != nil {
		return nil, nil, err
	}
	return cert, key, nil
}

// Represents advanced configuration settings for a Standalone client used in [ClientConfiguration].
type AdvancedClientConfiguration struct {
	connectionTimeout              time.Duration
	tlsConfig                      *TlsConfiguration
	tcpNoDelay                     *bool
	pubsubReconciliationIntervalMs *int
	unresponsiveNodeThreshold      *time.Duration
}

// NewAdvancedClientConfiguration returns a new [AdvancedClientConfiguration] with default settings.
func NewAdvancedClientConfiguration() *AdvancedClientConfiguration {
	return &AdvancedClientConfiguration{}
}

// WithConnectionTimeout sets the duration to wait for a TCP/TLS connection to complete.
// The duration in milliseconds to wait for a TCP/TLS connection to complete. This applies both
// during initial client creation and any reconnection that may occur during request processing.
// Note: A high connection timeout may lead to prolonged blocking of the entire command
// pipeline. If not explicitly set, a default value of 2000 milliseconds will be used.
//
// Using a negative value or a value that exceeds the max duration of 2^32 - 1 milliseconds will lead to an invalid
// configuration.
func (config *AdvancedClientConfiguration) WithConnectionTimeout(
	connectionTimeout time.Duration,
) *AdvancedClientConfiguration {
	config.connectionTimeout = connectionTimeout
	return config
}

// WithTlsConfiguration sets the TLS configuration for the client.
// This allows customization of TLS behavior, such as providing custom root certificates.
func (config *AdvancedClientConfiguration) WithTlsConfiguration(
	tlsConfig *TlsConfiguration,
) *AdvancedClientConfiguration {
	config.tlsConfig = tlsConfig
	return config
}

// WithTcpNoDelay sets the TCP_NODELAY socket option for the client connections.
// When enabled (true), TCP_NODELAY disables Nagle's algorithm, which can reduce latency
// for small messages by sending them immediately rather than buffering.
// When disabled (false), Nagle's algorithm is enabled, which may improve throughput for
// bulk operations by buffering small packets.
// If not set, the default behavior (enabled) will be used.
func (config *AdvancedClientConfiguration) WithTcpNoDelay(
	tcpNoDelay bool,
) *AdvancedClientConfiguration {
	config.tcpNoDelay = &tcpNoDelay
	return config
}

// WithPubSubReconciliationIntervalMs sets the interval in milliseconds between PubSub subscription
// reconciliation attempts. The reconciliation process ensures that the client's desired subscriptions
// match the actual subscriptions on the server.
func (config *AdvancedClientConfiguration) WithPubSubReconciliationIntervalMs(
	intervalMs int,
) *AdvancedClientConfiguration {
	config.pubsubReconciliationIntervalMs = &intervalMs
	return config
}

// WithUnresponsiveNodeThreshold sets how long the oldest request on a node's connection may wait
// for a reply before reads stop going to that node.
//
// A node that stops answering but keeps its connection open (a frozen process or VM, a half-open
// network path) otherwise keeps its share of reads, and each of them fails after the full request
// timeout until the connection closes. With this set, a read strategy other than [Primary] skips
// such a node, as it skips a disconnected one, and uses it again as soon as it answers. If every
// candidate node is skipped, the read goes to the primary. Writes and commands routed to a
// specific node are not affected. The request timeout is a good value.
//
// If not set, reads are not moved off a node that stopped answering. Using a value that is not
// positive or that exceeds 2^32 - 1 milliseconds will lead to an invalid configuration.
func (config *AdvancedClientConfiguration) WithUnresponsiveNodeThreshold(
	threshold time.Duration,
) *AdvancedClientConfiguration {
	config.unresponsiveNodeThreshold = &threshold
	return config
}

// PeriodicChecksConfig is an interface implemented by [PeriodicChecksEnabled],
// [PeriodicChecksDisabled], and [PeriodicChecksManualInterval] to configure
// periodic topology checks for cluster clients.
type PeriodicChecksConfig interface {
	isPeriodicChecksConfig()
}

// PeriodicChecksEnabled enables periodic topology checks with the default interval.
// This is the default behavior when no periodic checks configuration is set.
type PeriodicChecksEnabled struct{}

func (PeriodicChecksEnabled) isPeriodicChecksConfig() {}

// PeriodicChecksDisabled disables periodic topology checks.
type PeriodicChecksDisabled struct{}

func (PeriodicChecksDisabled) isPeriodicChecksConfig() {}

// PeriodicChecksManualInterval configures periodic topology checks with a custom interval.
type PeriodicChecksManualInterval struct {
	// DurationInSec is the interval in seconds between periodic topology checks.
	DurationInSec uint32
}

func (PeriodicChecksManualInterval) isPeriodicChecksConfig() {}

// Represents advanced configuration settings for a Cluster client used in
// [ClusterClientConfiguration].
type AdvancedClusterClientConfiguration struct {
	connectionTimeout               time.Duration
	refreshTopologyFromInitialNodes bool
	periodicChecks                  PeriodicChecksConfig
	tlsConfig                       *TlsConfiguration
	tcpNoDelay                      *bool
	pubsubReconciliationIntervalMs  *int
	unresponsiveNodeThreshold       *time.Duration
}

// NewAdvancedClusterClientConfiguration returns a new [AdvancedClusterClientConfiguration] with default settings.
func NewAdvancedClusterClientConfiguration() *AdvancedClusterClientConfiguration {
	return &AdvancedClusterClientConfiguration{}
}

// WithConnectionTimeout sets the duration to wait for a TCP/TLS connection to complete.
//
// Using a negative value or a value that exceeds the max duration of 2^32 - 1 milliseconds will lead to an invalid
// configuration.
func (config *AdvancedClusterClientConfiguration) WithConnectionTimeout(
	connectionTimeout time.Duration,
) *AdvancedClusterClientConfiguration {
	config.connectionTimeout = connectionTimeout
	return config
}

// WithRefreshTopologyFromInitialNodes enables refreshing the cluster topology using only the initial nodes.
//
// When this option is enabled, all topology updates (both the periodic checks and on-demand
// refreshes triggered by topology changes) will query only the initial nodes provided when
// creating the client, rather than using the internal cluster view.
//
// If not set, defaults to false (uses internal cluster view for topology refresh).
func (config *AdvancedClusterClientConfiguration) WithRefreshTopologyFromInitialNodes(
	refreshTopologyFromInitialNodes bool,
) *AdvancedClusterClientConfiguration {
	config.refreshTopologyFromInitialNodes = refreshTopologyFromInitialNodes
	return config
}

// WithPeriodicChecks configures the periodic topology checks for the cluster client.
// These checks evaluate changes in the cluster's topology, triggering a slot refresh when detected.
// Periodic checks ensure a quick and efficient process by querying a limited number of nodes.
//
// Accepted values:
//   - [PeriodicChecksEnabled]: Enables periodic checks with the default interval (this is the default).
//   - [PeriodicChecksDisabled]: Disables periodic topology checks.
//   - [PeriodicChecksManualInterval]: Enables periodic checks with a custom interval in seconds.
//
// If not set, defaults to enabled with the default interval.
func (config *AdvancedClusterClientConfiguration) WithPeriodicChecks(
	periodicChecks PeriodicChecksConfig,
) *AdvancedClusterClientConfiguration {
	config.periodicChecks = periodicChecks
	return config
}

// WithTlsConfiguration sets the TLS configuration for the cluster client.
// This allows customization of TLS behavior, such as providing custom root certificates.
func (config *AdvancedClusterClientConfiguration) WithTlsConfiguration(
	tlsConfig *TlsConfiguration,
) *AdvancedClusterClientConfiguration {
	config.tlsConfig = tlsConfig
	return config
}

// WithTcpNoDelay sets the TCP_NODELAY socket option for the cluster client connections.
// When enabled (true), TCP_NODELAY disables Nagle's algorithm, which can reduce latency
// for small messages by sending them immediately rather than buffering.
// When disabled (false), Nagle's algorithm is enabled, which may improve throughput for
// bulk operations by buffering small packets.
// If not set, the default behavior (enabled) will be used.
func (config *AdvancedClusterClientConfiguration) WithTcpNoDelay(
	tcpNoDelay bool,
) *AdvancedClusterClientConfiguration {
	config.tcpNoDelay = &tcpNoDelay
	return config
}

// WithPubSubReconciliationIntervalMs sets the interval in milliseconds between PubSub subscription
// reconciliation attempts. The reconciliation process ensures that the client's desired subscriptions
// match the actual subscriptions on the server.
func (config *AdvancedClusterClientConfiguration) WithPubSubReconciliationIntervalMs(
	intervalMs int,
) *AdvancedClusterClientConfiguration {
	config.pubsubReconciliationIntervalMs = &intervalMs
	return config
}

// WithUnresponsiveNodeThreshold sets how long the oldest request on a node's connection may wait
// for a reply before reads stop going to that node.
//
// A node that stops answering but keeps its connection open (a frozen process or VM, a half-open
// network path) otherwise keeps its share of reads, and each of them fails after the full request
// timeout until the connection closes. With this set, a read strategy other than [Primary] skips
// such a node, as it skips a disconnected one, and uses it again as soon as it answers. If every
// candidate node is skipped, the read goes to the primary. Writes and commands routed to a
// specific node are not affected. The request timeout is a good value.
//
// If not set, reads are not moved off a node that stopped answering. Using a value that is not
// positive or that exceeds 2^32 - 1 milliseconds will lead to an invalid configuration.
func (config *AdvancedClusterClientConfiguration) WithUnresponsiveNodeThreshold(
	threshold time.Duration,
) *AdvancedClusterClientConfiguration {
	config.unresponsiveNodeThreshold = &threshold
	return config
}
