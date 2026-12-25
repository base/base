//! `DelayedWETH` contract bindings.
//!
//! Used to read the withdrawal delay from the `DelayedWETH` contract. The
//! bond lifecycle in `AggregateVerifier` requires waiting this delay between
//! the first `claimCredit()` call (which triggers `unlock()`) and the second
//! call (which triggers `withdraw()`).

use std::time::Duration;

use alloy_primitives::{Address, U256};
use alloy_provider::RootProvider;
use async_trait::async_trait;

use crate::ContractError;

alloy_sol_types::sol! {
    /// `DelayedWETH` contract interface (read-only subset).
    #[sol(rpc)]
    interface IDelayedWETH {
        /// Returns the withdrawal delay in seconds.
        function delay() external view returns (uint256);

        /// Returns the unlocked withdrawal request for an owner/sub-account pair.
        function withdrawals(address owner, address guy) external view returns (uint256 amount, uint256 timestamp);
    }
}

/// Async trait for querying `DelayedWETH` contracts across arbitrary addresses.
#[cfg_attr(feature = "test-utils", mockall::automock)]
#[async_trait]
pub trait DelayedWETHClient: Send + Sync {
    /// Returns the withdrawal delay enforced between `unlock()` and `withdraw()`.
    async fn delay(&self, weth_address: Address) -> Result<Duration, ContractError>;

    /// Returns the timestamp at which `owner` unlocked withdrawals for `guy` (`0` if not unlocked).
    async fn withdrawal_timestamp(
        &self,
        weth_address: Address,
        owner: Address,
        guy: Address,
    ) -> Result<u64, ContractError>;
}

/// Shared-provider implementation of [`DelayedWETHClient`] backed by Alloy's
/// sol-generated contract bindings.
///
/// Holds a single [`RootProvider`] and binds to each `DelayedWETH` contract
/// address per call instead of constructing a new HTTP provider per request.
#[derive(Debug, Clone)]
pub struct DelayedWETHContractClient {
    provider: RootProvider,
}

impl DelayedWETHContractClient {
    /// Creates a new client backed by the given shared L1 provider.
    pub const fn new(provider: RootProvider) -> Self {
        Self { provider }
    }

    const fn contract(
        &self,
        weth_address: Address,
    ) -> IDelayedWETH::IDelayedWETHInstance<&RootProvider> {
        IDelayedWETH::new(weth_address, &self.provider)
    }
}

#[async_trait]
impl DelayedWETHClient for DelayedWETHContractClient {
    async fn delay(&self, weth_address: Address) -> Result<Duration, ContractError> {
        let delay_u256: U256 =
            contract_call!(self.contract(weth_address).delay().call(), "delay failed")?;

        let delay_secs: u64 =
            delay_u256.try_into().map_err(|_| ContractError::validation("delay overflows u64"))?;

        Ok(Duration::from_secs(delay_secs))
    }

    async fn withdrawal_timestamp(
        &self,
        weth_address: Address,
        owner: Address,
        guy: Address,
    ) -> Result<u64, ContractError> {
        let withdrawal = contract_call!(
            self.contract(weth_address).withdrawals(owner, guy).call(),
            "withdrawals failed"
        )?;

        withdrawal
            .timestamp
            .try_into()
            .map_err(|_| ContractError::validation("withdrawal timestamp overflows u64"))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{address, hex};
    use alloy_sol_types::SolCall;
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::test_utils::{call_input, mock_rpc_sequence};

    const WETH_A: Address = address!("0x1111111111111111111111111111111111111111");
    const WETH_B: Address = address!("0x2222222222222222222222222222222222222222");
    const GAME: Address = address!("0x3333333333333333333333333333333333333333");
    const RECIPIENT: Address = address!("0x4444444444444444444444444444444444444444");

    #[tokio::test]
    async fn shared_provider_routes_delay_and_withdrawal_across_addresses() {
        let server = MockServer::start_async().await;
        let delay_a = hex::encode_prefixed(IDelayedWETH::delayCall::abi_encode_returns(
            &U256::from(604_800u64),
        ));
        let withdrawal_b = hex::encode_prefixed(IDelayedWETH::withdrawalsCall::abi_encode_returns(
            &IDelayedWETH::withdrawalsReturn {
                amount: U256::from(1_000_000_000_000_000_000u128),
                timestamp: U256::from(1_700_000_123u64),
            },
        ));
        let (eth_calls, other_requests) = mock_rpc_sequence(
            &server,
            vec![json!({ "result": delay_a }), json!({ "result": withdrawal_b })],
        )
        .await;

        let client = DelayedWETHContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let delay = client.delay(WETH_A).await.unwrap();
        let timestamp = client.withdrawal_timestamp(WETH_B, GAME, RECIPIENT).await.unwrap();

        other_requests.assert_calls_async(0).await;
        assert_eq!(delay, Duration::from_secs(604_800));
        assert_eq!(timestamp, 1_700_000_123);

        let eth_calls = eth_calls.lock().unwrap();
        assert_eq!(eth_calls.len(), 2);
        assert_eq!(eth_calls[0]["params"][0]["to"], json!(WETH_A));
        assert_eq!(call_input(&eth_calls[0]), IDelayedWETH::delayCall::SELECTOR);

        assert_eq!(eth_calls[1]["params"][0]["to"], json!(WETH_B));
        let decoded =
            IDelayedWETH::withdrawalsCall::abi_decode(&call_input(&eth_calls[1])).unwrap();
        assert_eq!(decoded.owner, GAME);
        assert_eq!(decoded.guy, RECIPIENT);
    }

    #[tokio::test]
    async fn delay_rejects_u64_overflow() {
        let server = MockServer::start_async().await;
        let overflow =
            hex::encode_prefixed(IDelayedWETH::delayCall::abi_encode_returns(&U256::MAX));
        let (_, other_requests) =
            mock_rpc_sequence(&server, vec![json!({ "result": overflow })]).await;
        let client = DelayedWETHContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let error = client.delay(WETH_A).await.unwrap_err();

        other_requests.assert_calls_async(0).await;
        assert!(error.to_string().contains("delay overflows u64"), "{error}");
    }

    #[tokio::test]
    async fn withdrawal_timestamp_rejects_overflow_and_propagates_revert() {
        let server = MockServer::start_async().await;
        let overflow = hex::encode_prefixed(IDelayedWETH::withdrawalsCall::abi_encode_returns(
            &IDelayedWETH::withdrawalsReturn { amount: U256::from(1u64), timestamp: U256::MAX },
        ));
        let revert =
            json!({ "error": { "code": 3, "message": "execution reverted", "data": "0x" } });
        let (_, other_requests) =
            mock_rpc_sequence(&server, vec![json!({ "result": overflow }), revert]).await;
        let client = DelayedWETHContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let overflow_err = client.withdrawal_timestamp(WETH_A, GAME, RECIPIENT).await.unwrap_err();
        assert!(
            overflow_err.to_string().contains("withdrawal timestamp overflows u64"),
            "{overflow_err}"
        );

        let revert_err = client.withdrawal_timestamp(WETH_A, GAME, RECIPIENT).await.unwrap_err();
        assert!(revert_err.to_string().starts_with("withdrawals failed"), "{revert_err}");
        other_requests.assert_calls_async(0).await;
    }
}
