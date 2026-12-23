#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

pub use base_snapshot_manifest::{
    ChunkFilename, ChunkedArchive, ComponentManifest, ManifestGenerationParams, OutputFileChecksum,
    ProgressDisplay, SingleArchive, SnapshotArchiveSink, SnapshotArchiveWriter, SnapshotGenerator,
    SnapshotManifest, SnapshotManifestExt,
};

mod config;
pub use config::{
    DEFAULT_MAX_STREAMING_PART_UPLOADS, DEFAULT_TIP_THRESHOLD_SECS, S3ConfigType, SnapshotterConfig,
};

mod container;
pub use container::{ContainerManager, DockerContainerManager};

mod tip;
pub use tip::{RpcTipChecker, TipChecker, TipStatus};

mod upload;
pub use upload::{SnapshotRun, SnapshotUploader, StreamingMultipartUpload, StreamingS3ArchiveSink};

mod orchestrator;
pub use orchestrator::Snapshotter;
