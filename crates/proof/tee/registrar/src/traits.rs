//! Abstraction traits for the registration driver.

use std::{collections::HashSet, future::Future};

use url::Url;

use crate::{DiscoveryResult, Result};

/// Discovers active prover instances from the infrastructure layer.
///
/// The primary implementation is
/// [`AwsTargetGroupDiscovery`](crate::AwsTargetGroupDiscovery), which queries
/// an ALB target group via the AWS SDK. Other implementations (e.g., a static
/// list for local testing) can be substituted.
pub trait InstanceDiscovery: Send + Sync {
    /// Return the current set of resolved prover instances and any unresolved target IDs.
    fn discover_instances(&self) -> impl Future<Output = Result<DiscoveryResult>> + Send + '_;
}

/// Communicates with a prover instance endpoint.
///
/// The primary implementation is [`ProverClient`](crate::ProverClient), which
/// sends readiness and signer JSON-RPC requests to a discovered endpoint
/// [`Url`]. Test code can substitute a mock to avoid real HTTP calls.
///
/// Implementations must return public keys and attestations in the same stable
/// signer order across calls for a given endpoint. The registrar pairs each
/// attestation response with the public-key response by index.
///
/// The `endpoint` parameter is a [`Url`] (e.g. `http://10.0.1.5:8000/`).
pub trait EnclaveEndpointClient: Send + Sync {
    /// Probes whether the host is accepting requests (`readyz`).
    ///
    /// Unlike `healthz`, readiness does not require onchain registration, so the
    /// registrar can bootstrap new instances without a circular dependency.
    fn readyz<'a>(&'a self, endpoint: &'a Url) -> impl Future<Output = Result<()>> + Send + 'a;

    /// Fetches the SEC1-encoded public key for each enclave signer at the given endpoint.
    fn signer_public_key<'a>(
        &'a self,
        endpoint: &'a Url,
    ) -> impl Future<Output = Result<Vec<Vec<u8>>>> + Send + 'a;

    /// Fetches the raw Nitro attestation document for each enclave signer at the given endpoint.
    ///
    /// The optional `nonces` vector must have one entry per signer in the same
    /// order returned by [`signer_public_key`](Self::signer_public_key).
    fn signer_attestation<'a>(
        &'a self,
        endpoint: &'a Url,
        nonces: Option<Vec<Vec<u8>>>,
    ) -> impl Future<Output = Result<Vec<Vec<u8>>>> + Send + 'a;

    /// Drops any cached per-endpoint state for URLs not present in `endpoints`.
    ///
    /// Implementations without per-endpoint caches can rely on the default no-op.
    fn retain_endpoints(&self, _endpoints: &HashSet<Url>) {}
}
