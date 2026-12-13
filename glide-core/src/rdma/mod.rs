// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! RDMA configuration, handshake errors, and cancelling transfers by revoking
//! their regions.
//!
//! RDMA is opt-in at build time through the `rdma` feature.
//!
//! In every build:
//! - `setting`: [`RdmaSetting`] and [`RdmaUnavailable`], what a request asked
//!   for and why it may not be honored.
//! - `guard`: refusing `BLOB.RDMA_*` sent other than by the client's RDMA
//!   methods.
//!
//! With the `rdma` feature only:
//! - `handshake`: what a failed `BLOB.RDMA_HELLO` means, and which failed
//!   transfers leave the server done with their buffer.
//! - `regions`: every registered region, closing them, and cancellation errors.
//! - `protocol`: the RESP side of the RDMA commands.

mod guard;
#[cfg(feature = "rdma")]
mod handshake;
#[cfg(feature = "rdma")]
pub(crate) mod protocol;
#[cfg(feature = "rdma")]
mod regions;
mod setting;

pub(crate) use guard::{refuse_direct, refuse_direct_command, refuse_direct_in_batch};
#[cfg(feature = "rdma")]
pub(crate) use handshake::{
    handshake_refused, handshake_unsettled, looks_built_locally, malformed_handshake, never_sent,
    server_is_done_with, session_not_opened,
};
#[cfg(feature = "rdma")]
pub(crate) use regions::{CancelCause, Regions, cancellation, cancelled_if};
pub use setting::{IncompatibleSetting, RdmaSetting, RdmaUnavailable};

#[cfg(feature = "rdma")]
pub use glide_rdma::{FabricConfig, Provider};

/// The fabric a client's connections handshake with.
///
/// A new type rather than the fabric itself so that the plumbing carrying it
/// from `Client::new` down to connection setup is ordinary parameters instead of
/// conditional ones and so that `glide-rdma` stays out of signatures that don't
/// need it.
#[cfg(feature = "rdma")]
#[derive(Clone, Debug)]
pub struct Fabric(glide_rdma::RdmaFabric);

#[cfg(feature = "rdma")]
impl Fabric {
    /// The fabric itself, for the connection layer that advertises it.
    pub(crate) fn opened(self) -> glide_rdma::RdmaFabric {
        self.0
    }

    /// The fabric itself, for the client that registers memory with it.
    pub(crate) fn get(&self) -> &glide_rdma::RdmaFabric {
        &self.0
    }
}

/// Uninhabited without the `rdma` feature, so `Option<Fabric>` can only ever be
/// `None` there. The type still exists, which is what lets every signature that
/// carries one stay the same in both builds.
#[cfg(not(feature = "rdma"))]
#[derive(Clone, Debug)]
pub enum Fabric {}

/// Open the local fabric endpoint, if one was requested.
///
/// `Ok(None)` means RDMA was not requested. Without the `rdma` feature a request
/// can only have been rejected, so this never opens anything there. The returned
/// fabric must be retained for the client's lifetime: dropping it tears down the
/// endpoint the server RMAs into. A fabric of a group is torn down once its last
/// holder, from any client of the group, drops it.
pub fn open(setting: &RdmaSetting) -> Result<Option<Fabric>, RdmaUnavailable> {
    match setting {
        RdmaSetting::Absent => Ok(None),
        RdmaSetting::Rejected(reason) => Err(reason.clone()),
        #[cfg(feature = "rdma")]
        RdmaSetting::Configured(config) => Ok(Some(Fabric(glide_rdma::RdmaFabric::open(config)?))),
        #[cfg(feature = "rdma")]
        RdmaSetting::Shared { group, config } => Ok(Some(Fabric(
            glide_rdma::RdmaFabric::try_open_in_group(group, config).map_err(|err| match err {
                glide_rdma::OpenGroupError::GroupConfiguration(message) => {
                    RdmaUnavailable::GroupConfiguration(message)
                }
                glide_rdma::OpenGroupError::Fabric(err) => RdmaUnavailable::Fabric(err),
            })?,
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_setting_opens_nothing() {
        assert!(matches!(open(&RdmaSetting::Absent), Ok(None)));
    }

    #[test]
    fn not_compiled_in_names_the_remedy() {
        let setting = RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn);
        let error = open(&setting).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("built from source"), "{message}");
        assert!(message.contains("`rdma` feature"), "{message}");
    }

    #[cfg(feature = "rdma-tcp-dev")]
    #[test]
    fn a_shared_setting_opens_its_groups_fabric() {
        let address =
            |fabric: &Option<Fabric>| fabric.as_ref().unwrap().get().local_address().to_vec();
        let shared = RdmaSetting::Shared {
            // Unique to this test, as groups are process-wide.
            group: "core-test-group".to_string(),
            config: FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1"),
        };
        let first = open(&shared).expect("opens");
        assert_eq!(address(&first), address(&open(&shared).expect("opens")));
    }
}
