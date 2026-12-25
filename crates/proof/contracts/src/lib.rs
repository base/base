#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]

#[macro_use]
mod macros;

mod aggregate_verifier;
#[cfg(feature = "test-utils")]
pub use aggregate_verifier::MockAggregateVerifierClient;
pub use aggregate_verifier::{
    AggregateVerifierClient, AggregateVerifierContractClient, DisputeCall, DisputeKind, GameInfo,
    GameStatus, already_proven_selector, claim_already_resolved_selector, decode_dispute_calldata,
    describe_revert, encode_challenge_calldata, encode_claim_credit_calldata,
    encode_nullify_calldata, encode_resolve_calldata, encode_verify_proposal_proof_calldata,
    invalid_parent_game_selector, invalid_proof_selector, invalid_signer_selector,
    l1_origin_too_old_selector, parent_game_not_resolved_selector, resolve_intervals,
};

mod delayed_weth;
#[cfg(feature = "test-utils")]
pub use delayed_weth::MockDelayedWETHClient;
pub use delayed_weth::{DelayedWETHClient, DelayedWETHContractClient};

mod anchor_state_registry;
pub use anchor_state_registry::{
    AnchorPreflight, AnchorRoot, AnchorSnapshot, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, IAnchorStateRegistry, encode_set_anchor_state_calldata,
};

mod dispute_game_factory;
pub use dispute_game_factory::{
    CreateCalldata, DisputeGameFactoryClient, DisputeGameFactoryContractClient, GameAtIndex,
    GameLookupError, GameLookupKey, IDisputeGameFactory, decode_create_calldata,
    encode_create_calldata, encode_extra_data, game_already_exists_selector, game_lookup_blocks,
    game_lookup_count, game_lookup_key,
};

mod tee_prover_registry;
#[cfg(feature = "test-utils")]
pub use tee_prover_registry::MockTEEProverRegistryClient;
pub use tee_prover_registry::{
    ITEEProverRegistry, TEEProverRegistryClient, TEEProverRegistryContractClient,
    encode_register_signer_calldata,
};

mod nitro_validator;
pub use nitro_validator::{INitroValidator, NitroValidatorClient, NitroValidatorContractClient};

mod cert_manager;
pub use cert_manager::{
    CertManagerAuthorizationError, CertManagerClient, CertManagerContractClient, ICertManager,
    VerifiedCert, cert_manager_not_owner_selector, cert_manager_not_revoker_selector,
    decode_cert_manager_authorization_error, encode_revoke_cert_calldata,
    encode_verify_ca_cert_with_hints_calldata, encode_verify_client_cert_with_hints_calldata,
};

mod error;
pub use error::ContractError;

#[cfg(test)]
pub mod test_utils;
