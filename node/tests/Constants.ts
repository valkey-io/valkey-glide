/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */

/**
 * Host names and addresses for tests.
 * See 'cluster_manager.py' for details.
 */
export const HOSTNAME_TLS = "valkey.glide.test.tls.com";
export const HOSTNAME_NO_TLS = "valkey.glide.test.no_tls.com";
export const IP_ADDRESS_V4 = "127.0.0.1";
export const IP_ADDRESS_V6 = "::1";

/**
 * IAM authentication test constants
 */
export const IAM_USERNAME = "default";
export const IAM_TEST_CLUSTER_NAME = "test-cluster";
export const IAM_TEST_REGION_US_EAST_1 = "us-east-1";

/**
 * Jest budget for a hook or test that starts servers with `cluster_manager.py`
 * and may run `--cluster create`. It is longer than the script's 120 s create
 * limit (`CLUSTER_CREATE_TIMEOUT_SECONDS`), so a stuck create fails in the
 * script, which reports the cause and stops its servers.
 */
export const CLUSTER_START_TIMEOUT = 180_000;
