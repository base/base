//! Umbrella external archive CLI arguments across all compiled storage backends.

use std::sync::Arc;

use base_archive::ArchiveError;

use crate::ArchiveBackend;
#[cfg(feature = "exoware")]
use crate::{ExowareArchiveArgs, RemoteArchiveArgs};

/// External historical archive CLI arguments.
///
/// Each compiled storage backend flattens its own flags here (for example `--archive.exoware.*`
/// and `--archive.remote.*` when the `exoware` feature is enabled). Leaving all backend URLs unset
/// disables archive routing and leaves the node unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct ArchiveArgs {
    /// Exoware archive (`--archive.exoware.*`) arguments.
    #[cfg(feature = "exoware")]
    #[command(flatten)]
    pub exoware: ExowareArchiveArgs,

    /// Remote standalone archive reader (`--archive.remote.*`) arguments.
    #[cfg(feature = "exoware")]
    #[command(flatten)]
    pub remote: RemoteArchiveArgs,
}

impl ArchiveArgs {
    /// Whether any external archive backend is enabled at runtime.
    pub const fn enabled(&self) -> bool {
        #[cfg(feature = "exoware")]
        if self.exoware.enabled() || self.remote.enabled() {
            return true;
        }
        false
    }

    /// Resolves the active [`ArchiveBackend`], or `Ok(None)` when archive routing is disabled.
    ///
    /// Fails with [`ArchiveError::InvalidConfig`] if more than one backend is enabled at once.
    pub fn backend(&self) -> Result<Option<Arc<dyn ArchiveBackend>>, ArchiveError> {
        let selected: Vec<Arc<dyn ArchiveBackend>> = Vec::new();
        #[cfg(feature = "exoware")]
        let mut selected = selected;
        #[cfg(feature = "exoware")]
        if self.exoware.enabled() {
            selected.push(Arc::new(self.exoware.clone()));
        }
        #[cfg(feature = "exoware")]
        if self.remote.enabled() {
            selected.push(Arc::new(self.remote.clone()));
        }
        match selected.len() {
            0 => Ok(None),
            1 => Ok(selected.into_iter().next()),
            _ => Err(ArchiveError::InvalidConfig {
                reason:
                    "multiple external archive backends configured simultaneously; enable only one"
                        .to_string(),
            }),
        }
    }
}
