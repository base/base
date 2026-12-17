//! Shared L2 funding and receipt waits.

use std::time::Duration;

use alloy_primitives::Address;
use alloy_provider::RootProvider;
use base_common_network::Base;
use base_system_tests::SystemTestProviderExt;
use eyre::Result;

/// Receipt wait used by B-20, registry, and Base transaction tests.
pub(crate) const TX_RECEIPT_TIMEOUT: Duration = Duration::from_secs(60);

/// Polls until `address` has a non-zero ETH balance on the L2.
pub(crate) async fn wait_for_balance(
    provider: &RootProvider<Base>,
    address: Address,
) -> Result<()> {
    provider.wait_for_balance(address, Duration::from_secs(15)).await
}
