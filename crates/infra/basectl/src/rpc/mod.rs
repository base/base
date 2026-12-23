//! RPC clients, pollers, and data types used by basectl.

mod admin;
pub use admin::{
    pause_sequencer_node, start_sequencer_node, stop_sequencer_node, unpause_sequencer_node,
};

mod batcher;
pub use batcher::{BatcherClient, BatcherStatus};

mod consensus;
pub use consensus::ConsensusClient;

mod conductor;
pub use conductor::{
    ConductorClusterSnapshot, ConductorControl, ConductorFanoutAction, ConductorFanoutReport,
    ConductorNodeFailure, ConductorNodeStatus, ConductorPollUpdate, PausedPeers,
    conductor_pause_all_nodes, conductor_pause_node, conductor_resume_all_nodes,
    conductor_resume_node, restart_conductor_node, run_conductor_poller, transfer_conductor_leader,
};

mod connection;
pub use connection::ConnectionMode;

mod endpoint;
pub use endpoint::RpcEndpoint;

mod el;
pub use el::{
    BacklogFetchResult, BacklogProgress, BlockDaInfo, HeadCursor, InitialBacklog, L2HeadFeed,
    TxSummary, fetch_block, fetch_block_transactions, fetch_initial_backlog_with_progress,
    fetch_l2_block_number, fetch_l2_chain_id, run_block_fetcher,
};

mod games;
pub use games::{
    EXPECTED_RESOLUTION_NEVER, GameDetails, GameListFilter, GameStatus, GameSummary, GamesClient,
};

mod l1;
pub use l1::{
    L1BlobScanner, L1BlockInfo, fetch_full_system_config, fetch_l1_block_number,
    run_l1_blob_watcher,
};

mod p2p;
pub use p2p::{
    ClInfoReport, ClNodeIdentity, DiscoveryInfo, ElInfoReport, ElNodeIdentity, NodeEndpoint,
    NodeInfoReport, PeerDirection, PeerListReport, PeerStatsReport, PeerSummary, RawInfoReport,
    RawPeerCounts, RawPeersReport, add_peer, ban_el_peer, el_peer_is_trusted, fetch_cl_info,
    fetch_connected_peers, fetch_el_info, fetch_info, fetch_raw_info, fetch_raw_peers, remove_peer,
    unban_el_peer,
};

mod pods;
pub use pods::{PodGroupStatus, PodStatus, PodsPoller, PodsSnapshot, run_pods_poller};

mod prover;
pub use prover::{ProofProposeRequest, ProofsClient};

mod rollup;
pub use rollup::{
    LatestProposal, ProofsSnapshot, SyncStatusReport, ValidatorNodeStatus, fetch_safe_and_latest,
    fetch_sync_status, run_proofs_poller, run_rollup_config_poller, run_safe_head_poller,
    run_validator_poller,
};

mod submit;
pub use submit::{ProposalProofSubmitter, SnarkPlonkProofBytes, SubmittedProof, SubmitterKey};

mod gate;
pub use gate::{
    ExecuteResponse, GateClient, GateError, GateOutcomeKind, GateSettings, Lenient,
    ProposalStatusResponse, ProposeResponse, ReviewApproval, TransferAction, TransferOutcome,
};

mod gate_cluster;
#[cfg(test)]
pub use gate_cluster::MockClusterSource;
#[cfg(test)]
pub use gate_cluster::test_utils as gate_cluster_fixtures;
pub use gate_cluster::{
    ClusterConductorState, ClusterHeads, ClusterResponse, ClusterSequencerState, ClusterServer,
    ClusterSource, ConductorFeed, GateClusterPoller,
};

mod gate_login;
pub use gate_login::{LoginListener, ReceivedToken};

mod gate_token;
#[cfg(test)]
pub use gate_token::MockTokenPrompter;
pub use gate_token::{BrowserLogin, NoPrompt, TerminalPrompter, TokenCache, TokenPrompter};

mod telemetry;
pub use telemetry::{
    ReachabilityOutcome, ReachabilityResponse, TelemetryApiError, TelemetryClient,
    TelemetryClientError, TelemetryErrorResponse,
};

mod txpool;
pub use txpool::{
    BaseTxpoolContent, BaseTxpoolContentFrom, TxpoolClient, TxpoolCounts, TxpoolReport,
    TxpoolScope, TxpoolSenderSummary, TxpoolTransactionPool, TxpoolTransactionRow,
};
