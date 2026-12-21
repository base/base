#![doc = include_str!("../README.md")]
#![recursion_limit = "256"]

mod succinct;

pub use succinct::{
    ClusterArtifactStore, ClusterProofConfig, ClusterSessionId, ClusterZkProver,
    ClusterZkProverConfig, DEFAULT_COMPLETED_RESULT_TTL, DEFAULT_MAX_COMPLETED_RESULTS,
    DRY_RUN_SNARK_PREFIX, DRY_RUN_STARK_PREFIX, DryRunResultStore, DryRunZkProver,
    ElfArtifactCache, NetworkZkProver, NetworkZkProverConfig, OpSuccinctWitnessProvider,
    SuccinctClusterBackendConfig, SuccinctNetworkBackendConfig, SuccinctRpcConfig,
    SuccinctZkBackendConfig, SuccinctZkProverBuildError, SuccinctZkProverBuilder,
    SuccinctZkProversConfig, WitnessError, cluster_setup_vkeys, get_agg_proof_stdin,
    get_range_elf_embedded, get_sp1_stdin,
};
