#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]

mod cli;
pub use cli::{
    AdminArgs, Cli, HealthArgs, LogArgs, MetricsArgs, ProposerArgs, SignerCli, TxManagerCli,
};

mod config;
pub use config::ProposerConfig;

mod output_proposer;
pub use output_proposer::{
    DryRunProposer, GAME_CREATION_GAS_ESTIMATE_MARGIN_PERCENT, OutputProposer, ProposalOutcome,
    ProposalSubmitter,
};

mod proof_adapter;
pub use proof_adapter::{ProposerProofAdapter, TeeSessionKey};

mod proposal_intervals;
pub use proposal_intervals::{IntervalResolver, Intervals};

mod proof_target;
pub use proof_target::ProofTarget;

mod proof_recovery;
pub use proof_recovery::{ProofRecovery, ProofRecoveryCache, ProofRecoveryConfig};

mod proof_collector;
pub use proof_collector::{
    CollectorOutcome, CollectorTick, PollOutcome, ProofCollector, SubmitOutcome,
};

mod proof_dispatcher;
pub use proof_dispatcher::{DispatcherCursor, ProofDispatcher};

mod proof_submitter;
pub use proof_submitter::{ProofSubmitter, SubmitAction, SubmitSuccess};

mod driver;
pub use driver::{
    DriverConfig, DriverControlError, PipelineHandle, PipelineSession, ProposerDriverControl,
    ProposerReadiness, ReadinessState, RecoveredState,
};

mod pipeline;
pub use pipeline::{PipelinePanic, ProvingPipeline, RecoverySnapshot};

mod error;
pub use error::ProposerError;

mod admin;
pub use admin::{BoundAdminServer, ProposerAdminApiServerImpl};

mod metrics;
pub use metrics::Metrics;

mod service;
pub use service::ProposerService;

#[cfg(test)]
pub mod test_utils;
