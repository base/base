//! Configuration types for load tests and workloads.

mod workload;
pub use workload::WorkloadConfig;

mod parsing;
pub(crate) use parsing::{
    ensure_nonzero, ensure_nonzero_when_set, ensure_ratio, require_address, validate_rpc_urls,
    validate_timing,
};

mod precompile;
pub use precompile::PrecompileTarget;

mod real_token;
pub use real_token::{RealTokenAcquisitionConfig, RealTokenPairTokenConfig, RealTokenSetupConfig};

mod test_config;
pub use test_config::{OsakaTarget, ReverseAmounts, TestConfig, TxTypeConfig, WeightedTxType};

mod validity;
pub use validity::{ValidityConfig, ValiditySigningMode};
