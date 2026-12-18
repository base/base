#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

pub use base_comp::{BrotliLevel, CompressionError};

mod submission;
pub use submission::{
    BatchSubmission, BlobPayload, DaType, FrameEncoder, SubmissionId, SubmissionPayload,
};

mod config;
pub use config::{EncoderConfig, EncoderConfigError};

mod composer;
pub use composer::{BatchComposeError, BatchComposer};

mod channel;
pub use channel::{
    Channel, ChannelAddOutcome, ChannelCloseReason, ChannelError, ChannelLimit, ChannelProof,
    SidecarSource,
};

mod artifact;
pub use artifact::{ArtifactId, ArtifactState, DaArtifact, DaArtifactPayload, DaArtifacts};

mod egress;
pub use egress::DaEgress;

mod pipeline;
pub use pipeline::{BatchPipeline, DerivationReconciliation, ReorgError, StepError, StepResult};

mod buffered_block;
pub use buffered_block::BufferedBlock;

mod encoder;
pub use encoder::BatchEncoder;

mod metrics;
pub use metrics::BatcherMetrics;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
