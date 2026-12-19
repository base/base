//! `NitroValidator` contract bindings.
//!
//! The Registrar discovers `CertManager` through the validator configured on
//! the Registry instead of accepting an independently configured address.

use alloy_primitives::Address;
use alloy_provider::RootProvider;
use alloy_sol_types::sol;
use async_trait::async_trait;

use crate::ContractError;

sol! {
    /// `NitroValidator` discovery interface.
    #[sol(rpc)]
    interface INitroValidator {
        /// Returns the `CertManager` configured immutably on this validator.
        function certManager() external view returns (address);
    }
}

/// Discovers `CertManager` from the `NitroValidator` selected by the Registry.
#[async_trait]
pub trait NitroValidatorClient: Send + Sync + std::fmt::Debug {
    /// Returns the `CertManager` address configured on this validator.
    async fn cert_manager(&self) -> Result<Address, ContractError>;
}

/// Concrete implementation backed by Alloy's sol-generated contract bindings.
#[derive(Debug)]
pub struct NitroValidatorContractClient {
    contract: INitroValidator::INitroValidatorInstance<RootProvider>,
}

impl NitroValidatorContractClient {
    /// Creates a client for the validator returned by the Registry.
    pub fn new(address: Address, l1_rpc_url: url::Url) -> Self {
        Self::from_provider(address, RootProvider::new_http(l1_rpc_url))
    }

    /// Creates a client for the validator backed by an existing L1 provider.
    pub const fn from_provider(address: Address, provider: RootProvider) -> Self {
        let contract = INitroValidator::INitroValidatorInstance::new(address, provider);
        Self { contract }
    }
}

#[async_trait]
impl NitroValidatorClient for NitroValidatorContractClient {
    async fn cert_manager(&self) -> Result<Address, ContractError> {
        contract_call!(self.contract.certManager().call(), "certManager()")
    }
}

#[cfg(test)]
mod tests {
    use alloy_sol_types::SolCall as _;

    use super::*;

    #[test]
    fn cert_manager_selector_matches_final_contract_abi() {
        assert_eq!(INitroValidator::certManagerCall::SELECTOR, [0x73, 0x9e, 0x84, 0x84]);
    }

    #[tokio::test]
    async fn from_provider_uses_supplied_provider() {
        let server = httpmock::MockServer::start();
        let expected = Address::repeat_byte(0x77);
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST);
            then.status(200).header("content-type", "application/json").json_body(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "result": format!("0x{:064x}", alloy_primitives::U256::from_be_slice(expected.as_slice())),
                }),
            );
        });
        let provider = RootProvider::new_http(server.url("/").parse().unwrap());
        let client =
            NitroValidatorContractClient::from_provider(Address::repeat_byte(0x11), provider);
        assert_eq!(client.cert_manager().await.unwrap(), expected);
        mock.assert_calls(1);
    }
}
