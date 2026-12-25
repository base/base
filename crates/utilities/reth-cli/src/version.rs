//! Reth version initialization utilities.

use reth_node_core::version::{RethCliVersionConsts, try_init_version_metadata};

/// Reth version initialization for Base execution layer binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Version;

impl Version {
    /// Initializes Reth's global version metadata using the binary's build-stamped metadata and
    /// package info.
    ///
    /// This sets up the client name, P2P version string, and extra data fields
    /// that Reth uses for network identification and logging.
    ///
    /// ### Panics
    ///
    /// Panics if unable to initialize version metadata.
    pub fn init_reth(default: RethCliVersionConsts, version: &'static str, pkg_name: &'static str) {
        let client_version = format!("base/v{version}");

        try_init_version_metadata(RethCliVersionConsts {
            name_client: pkg_name.to_string().into(),
            cargo_pkg_version: format!("{}/{}", default.cargo_pkg_version, version).into(),
            p2p_client_version: format!("{}/{}", default.p2p_client_version, client_version).into(),
            extra_data: format!("{}/{}", default.extra_data, client_version).into(),
            ..default
        })
        .expect("Unable to init version metadata");
    }
}

/// Initializes Reth's global version metadata.
///
/// Use this in execution layer binaries (base-node-reth, base-builder) that need
/// Reth's global version metadata initialized for P2P identification and logging.
///
/// This macro must be called from a binary crate whose `build.rs` calls
/// `reth_node_version_build::emit_version_metadata`.
#[macro_export]
macro_rules! init_reth {
    () => {
        $crate::Version::init_reth(
            $crate::reth_node_core::reth_version_metadata!(),
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_NAME"),
        )
    };
}
