//! Minimum ETH/USDC balance gate and offline single-EOA delegation for validity ingress.

use std::{fmt, str::FromStr};

use alloy_primitives::{Address, B256, Signature, U256, address, keccak256};
use alloy_sol_types::SolStruct;
use reth_storage_api::{StateProviderFactory, errors::ProviderError};
use tracing::warn;

use crate::{Eip712ValidityBalanceDelegation, ValidityAuthorization, ValidityBalanceMetrics};

/// Base mainnet USDC proxy address (`FiatTokenV2_2`).
pub const BASE_MAINNET_USDC_ADDRESS: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");

/// Base Sepolia USDC proxy address (`FiatTokenV2_2`).
pub const BASE_SEPOLIA_USDC_ADDRESS: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");

/// Storage slot index of `mapping(address => uint256) balanceAndBlacklistStates` in Base
/// `FiatTokenV2_2` USDC.
pub const USDC_BALANCE_SLOT: U256 = U256::from_limbs([9, 0, 0, 0]);

/// Bit 255 blacklist flag `FiatTokenV2_2` packs into each `balanceAndBlacklistStates` entry.
pub const USDC_BLACKLIST_BIT: U256 = U256::from_limbs([0, 0, 0, 1u64 << 63]);

/// Maximum time, in seconds, a balance delegation may remain valid past the latest head (30 days).
pub const MAX_BALANCE_DELEGATION_SECS: u64 = 30 * 24 * 60 * 60;

/// Rollout mode for the validity ingress minimum-balance gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ValidityBalanceMode {
    /// Balance check disabled; supplied delegations are ignored.
    #[default]
    Off,
    /// Evaluate delegations and ETH/USDC balances and record metrics, without rejecting.
    Shadow,
    /// Reject submissions that fail delegation verification or ETH/USDC thresholds.
    Enforce,
}

impl ValidityBalanceMode {
    /// Returns the low-cardinality metric label for this mode.
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

impl fmt::Display for ValidityBalanceMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_label())
    }
}

impl FromStr for ValidityBalanceMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "shadow" => Ok(Self::Shadow),
            "enforce" => Ok(Self::Enforce),
            _ => Err("expected off, shadow, or enforce"),
        }
    }
}

/// Failure from evaluating the validity minimum-balance gate.
#[derive(Debug, thiserror::Error)]
pub enum ValidityBalanceError {
    /// The delegation's `valid_until` timestamp is already in the past.
    ///
    /// Omits the local head timestamp so callers cannot infer per-node lag.
    #[error("balance delegation expired at timestamp {valid_until}")]
    DelegationExpired {
        /// Inclusive Unix timestamp (seconds) from the delegation.
        valid_until: u64,
    },
    /// The delegation's `valid_until` is more than [`MAX_BALANCE_DELEGATION_SECS`] past the head.
    #[error(
        "balance delegation valid_until {valid_until} exceeds the maximum lifetime of {MAX_BALANCE_DELEGATION_SECS} seconds"
    )]
    DelegationTooLong {
        /// Inclusive Unix timestamp (seconds) from the delegation.
        valid_until: u64,
    },
    /// The delegation signature is malformed, non-canonical (high-s), or not signed by `funder`.
    #[error("invalid balance delegation signature")]
    InvalidDelegation,
    /// Neither the ETH nor the USDC minimum balance threshold was met.
    #[error(
        "account does not meet minimum ETH or USDC balance threshold for validity transactions"
    )]
    InsufficientBalance,
    /// Reading account or ERC-20 storage state from the local database failed.
    #[error("failed to read state for validity balance check: {0}")]
    State(#[from] ProviderError),
}

impl ValidityBalanceError {
    /// Returns the low-cardinality metric and RPC rejection reason for caller-caused failures,
    /// or `None` for local state-read errors.
    pub const fn rejection_label(&self) -> Option<&'static str> {
        match self {
            Self::DelegationExpired { .. } => Some("delegation_expired"),
            Self::DelegationTooLong { .. } => Some("delegation_too_long"),
            Self::InvalidDelegation => Some("invalid_delegation"),
            Self::InsufficientBalance => Some("insufficient_balance"),
            Self::State(_) => None,
        }
    }
}

/// Optional offline proof that a single funding EOA vouches for a sender's balance check.
///
/// The funding EOA signs the EIP-712 `ValidityBalanceDelegation(address sender,uint64 validUntil)`
/// message using domain `{ name: "Base Transaction Validity", version: "1", chainId }`.
/// A funder may vouch for any number of senders; the gate admits based on balance, not volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValidityBalanceDelegation {
    /// Funding EOA whose balance is checked; must match the signature's recovered signer.
    pub funder: Address,
    /// Inclusive Unix timestamp (seconds) through which this delegation remains valid.
    pub valid_until: u64,
    /// Canonical secp256k1 signature by the funding EOA.
    pub signature: Signature,
}

impl ValidityBalanceDelegation {
    /// Returns the EIP-712 digest the funding EOA signs to authorize `sender` through `valid_until`.
    pub fn signing_hash(chain_id: u64, sender: Address, valid_until: u64) -> B256 {
        let message = Eip712ValidityBalanceDelegation { sender, validUntil: valid_until };
        message.eip712_signing_hash(&ValidityAuthorization::domain(chain_id))
    }

    /// Checks the validity window and that `funder` signed this delegation for `sender`.
    pub fn verify(
        &self,
        chain_id: u64,
        sender: Address,
        latest_timestamp: u64,
    ) -> Result<(), ValidityBalanceError> {
        if self.valid_until < latest_timestamp {
            return Err(ValidityBalanceError::DelegationExpired { valid_until: self.valid_until });
        }
        if self.valid_until > latest_timestamp.saturating_add(MAX_BALANCE_DELEGATION_SECS) {
            return Err(ValidityBalanceError::DelegationTooLong { valid_until: self.valid_until });
        }
        if self.signature.normalize_s().is_some() {
            return Err(ValidityBalanceError::InvalidDelegation);
        }
        let digest = Self::signing_hash(chain_id, sender, self.valid_until);
        match self.signature.recover_address_from_prehash(&digest) {
            Ok(signer) if signer == self.funder => Ok(()),
            _ => Err(ValidityBalanceError::InvalidDelegation),
        }
    }
}

/// Configuration and evaluator for the minimum ETH/USDC balance gate on validity ingress.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ValidityBalanceConfig {
    /// Rollout mode (`off`, `shadow`, or `enforce`).
    pub mode: ValidityBalanceMode,
    /// Independent minimum native ETH balance in wei (`None` disables the ETH branch).
    pub min_eth_wei: Option<U256>,
    /// Independent minimum USDC balance in 6-decimal base units (`None` disables the USDC branch).
    pub min_usdc_units: Option<U256>,
}

impl ValidityBalanceConfig {
    /// Validates startup configuration invariants.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.min_eth_wei == Some(U256::ZERO) {
            return Err("validity min ETH balance threshold must be greater than zero");
        }
        if self.min_usdc_units == Some(U256::ZERO) {
            return Err("validity min USDC balance threshold must be greater than zero");
        }
        if self.mode != ValidityBalanceMode::Off
            && self.min_eth_wei.is_none()
            && self.min_usdc_units.is_none()
        {
            return Err(
                "validity balance mode requires at least one ETH or USDC minimum threshold",
            );
        }
        Ok(())
    }

    /// Validates the gate against the chain it runs on.
    ///
    /// Rejects a USDC-only gate on chains without a known USDC address, which would reject
    /// every submission.
    pub fn validate_for_node(&self, chain_id: u64) -> Result<(), &'static str> {
        self.validate()?;
        if self.mode == ValidityBalanceMode::Off {
            return Ok(());
        }
        if self.min_eth_wei.is_none() && Self::usdc_address(chain_id).is_none() {
            return Err(
                "validity USDC balance threshold requires a chain with a known USDC address; set --validity-min-eth-wei",
            );
        }
        Ok(())
    }

    /// Returns the known `FiatTokenV2_2` USDC address for Base mainnet or Base Sepolia.
    pub const fn usdc_address(chain_id: u64) -> Option<Address> {
        match chain_id {
            8453 => Some(BASE_MAINNET_USDC_ADDRESS),
            84532 => Some(BASE_SEPOLIA_USDC_ADDRESS),
            _ => None,
        }
    }

    /// Computes the Solidity `mapping(address => uint256)` storage slot for `account` in USDC.
    #[must_use]
    pub fn usdc_balance_storage_key(account: Address) -> B256 {
        let mut buf = [0u8; 64];
        buf[12..32].copy_from_slice(account.as_slice());
        buf[32..64].copy_from_slice(&USDC_BALANCE_SLOT.to_be_bytes::<32>());
        keccak256(buf)
    }

    /// Applies the configured rollout policy (`off`, `shadow`, or `enforce`) and records metrics.
    pub fn check<P: StateProviderFactory>(
        &self,
        provider: &P,
        chain_id: u64,
        sender: Address,
        delegation: Option<&ValidityBalanceDelegation>,
        latest_timestamp: u64,
    ) -> Result<(), ValidityBalanceError> {
        if self.mode == ValidityBalanceMode::Off {
            return Ok(());
        }

        let mode_label = self.mode.as_label();
        let source_label = if delegation.is_some() { "delegated" } else { "sender" };
        // ponytail: uncached per-request `provider.latest()` read; reth already serves account
        // lookups from canonical state / MDBX page cache. Add a block-scoped cache only if shadow
        // mode shows state-read latency on the validity RPC path.
        match self.evaluate(provider, chain_id, sender, delegation, latest_timestamp) {
            Ok(asset) => {
                ValidityBalanceMetrics::accepted(mode_label, source_label, asset).increment(1);
                Ok(())
            }
            Err(error) => {
                if let Some(reason) = error.rejection_label() {
                    ValidityBalanceMetrics::rejected(mode_label, source_label, reason).increment(1);
                } else {
                    ValidityBalanceMetrics::state_read_failed(mode_label).increment(1);
                    warn!(error = %error, mode = %self.mode, "validity balance state read failed");
                }
                if self.mode == ValidityBalanceMode::Enforce { Err(error) } else { Ok(()) }
            }
        }
    }

    /// Evaluates delegation and independent ETH/USDC thresholds, returning `"eth"` or `"usdc"`.
    fn evaluate<P: StateProviderFactory>(
        &self,
        provider: &P,
        chain_id: u64,
        sender: Address,
        delegation: Option<&ValidityBalanceDelegation>,
        latest_timestamp: u64,
    ) -> Result<&'static str, ValidityBalanceError> {
        let account = match delegation {
            Some(delegation) => {
                delegation.verify(chain_id, sender, latest_timestamp)?;
                delegation.funder
            }
            None => sender,
        };

        let state = provider.latest()?;
        if let Some(min_eth_wei) = self.min_eth_wei {
            let eth_balance =
                state.basic_account(&account)?.map_or(U256::ZERO, |info| info.balance);
            if eth_balance >= min_eth_wei {
                return Ok("eth");
            }
        }
        if let Some(min_usdc_units) = self.min_usdc_units
            && let Some(usdc_address) = Self::usdc_address(chain_id)
        {
            let slot = Self::usdc_balance_storage_key(account);
            let raw = state.storage(usdc_address, slot)?.unwrap_or(U256::ZERO);
            // Blacklisted USDC accounts have frozen funds and bit 255 set; never treat them as funded.
            if (raw & USDC_BLACKLIST_BIT).is_zero() && raw >= min_usdc_units {
                return Ok("usdc");
            }
        }
        Err(ValidityBalanceError::InsufficientBalance)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_consensus::BasePrimitives;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};

    use super::*;

    fn sign_delegation(
        funder: &PrivateKeySigner,
        chain_id: u64,
        sender: Address,
        valid_until: u64,
    ) -> ValidityBalanceDelegation {
        let digest = ValidityBalanceDelegation::signing_hash(chain_id, sender, valid_until);
        ValidityBalanceDelegation {
            funder: funder.address(),
            valid_until,
            signature: funder.sign_hash_sync(&digest).unwrap(),
        }
    }

    fn assert_invalid(result: Result<(), ValidityBalanceError>) {
        assert!(matches!(result, Err(ValidityBalanceError::InvalidDelegation)), "{result:?}");
    }

    #[test]
    fn config_validation_requires_positive_threshold_when_active() {
        assert!(ValidityBalanceConfig::default().validate().is_ok());
        for mode in [ValidityBalanceMode::Shadow, ValidityBalanceMode::Enforce] {
            assert!(ValidityBalanceConfig { mode, ..Default::default() }.validate().is_err());
            assert!(
                ValidityBalanceConfig { mode, min_eth_wei: Some(U256::ZERO), min_usdc_units: None }
                    .validate()
                    .is_err()
            );
            assert!(
                ValidityBalanceConfig { mode, min_eth_wei: None, min_usdc_units: Some(U256::ZERO) }
                    .validate()
                    .is_err()
            );
            assert!(
                ValidityBalanceConfig {
                    mode,
                    min_eth_wei: Some(U256::from(1)),
                    min_usdc_units: None,
                }
                .validate()
                .is_ok()
            );
        }
    }

    #[test]
    fn node_validation_rejects_invalid_thresholds_and_unknown_chains() {
        let missing_thresholds = ValidityBalanceConfig {
            mode: ValidityBalanceMode::Enforce,
            min_eth_wei: None,
            min_usdc_units: None,
        };
        assert!(missing_thresholds.validate_for_node(8453).is_err());

        let usdc_only = ValidityBalanceConfig {
            mode: ValidityBalanceMode::Shadow,
            min_eth_wei: None,
            min_usdc_units: Some(U256::from(1)),
        };
        assert!(usdc_only.validate_for_node(8453).is_ok());
        assert!(usdc_only.validate_for_node(84532).is_ok());
        assert!(usdc_only.validate_for_node(84538453).is_err());

        let with_eth = ValidityBalanceConfig { min_eth_wei: Some(U256::from(1)), ..usdc_only };
        assert!(with_eth.validate_for_node(84538453).is_ok());

        let off = ValidityBalanceConfig { mode: ValidityBalanceMode::Off, ..usdc_only };
        assert!(off.validate_for_node(84538453).is_ok());
    }

    #[test]
    fn delegation_signing_hash_matches_pinned_eip712_vector() {
        // Independently verified with `cast` against EIP-712 domain
        // `{ name: "Base Transaction Validity", version: "1", chainId: 8453 }` and
        // `ValidityBalanceDelegation(address sender,uint64 validUntil)`.
        let expected: B256 =
            "0x3387a74860636c0a80ea705787ad84611bd17896ce918499620dd80cdfccbf4e".parse().unwrap();
        assert_eq!(
            ValidityBalanceDelegation::signing_hash(8453, Address::repeat_byte(0x11), 1_000),
            expected
        );
    }

    #[test]
    fn delegation_verifies_funder_sender_chain_window_and_canonical_s() {
        let funder = PrivateKeySigner::random();
        let sender = Address::repeat_byte(0x11);
        let delegation = sign_delegation(&funder, 8453, sender, 1_000);

        assert!(delegation.verify(8453, sender, 900).is_ok());
        assert!(delegation.verify(8453, sender, 1_000).is_ok());
        assert_invalid(delegation.verify(8453, Address::repeat_byte(0x22), 900));
        assert_invalid(delegation.verify(84532, sender, 900));
        assert_invalid(
            ValidityBalanceDelegation { funder: Address::repeat_byte(0x33), ..delegation }
                .verify(8453, sender, 900),
        );
        assert!(matches!(
            delegation.verify(8453, sender, 1_001),
            Err(ValidityBalanceError::DelegationExpired { valid_until: 1_000 })
        ));

        let far = sign_delegation(&funder, 8453, sender, 100 + MAX_BALANCE_DELEGATION_SECS + 1);
        assert!(matches!(
            far.verify(8453, sender, 100),
            Err(ValidityBalanceError::DelegationTooLong { .. })
        ));
        assert!(far.verify(8453, sender, 101).is_ok());

        let curve_order: U256 =
            "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141".parse().unwrap();
        let malleable = ValidityBalanceDelegation {
            signature: Signature::new(
                delegation.signature.r(),
                curve_order - delegation.signature.s(),
                !delegation.signature.v(),
            ),
            ..delegation
        };
        assert_invalid(malleable.verify(8453, sender, 900));
    }

    #[test]
    fn usdc_balance_rejects_blacklisted_accounts() {
        let provider = MockEthProvider::<BasePrimitives>::new();
        let blacklisted_empty = Address::repeat_byte(0x01);
        let blacklisted_funded = Address::repeat_byte(0x02);
        let clean_funded = Address::repeat_byte(0x03);
        let min_usdc = U256::from(5_000_000_000u64);
        provider.add_account(
            BASE_MAINNET_USDC_ADDRESS,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([
                (
                    ValidityBalanceConfig::usdc_balance_storage_key(blacklisted_empty),
                    USDC_BLACKLIST_BIT,
                ),
                (
                    ValidityBalanceConfig::usdc_balance_storage_key(blacklisted_funded),
                    USDC_BLACKLIST_BIT | min_usdc,
                ),
                (ValidityBalanceConfig::usdc_balance_storage_key(clean_funded), min_usdc),
            ]),
        );
        let config = ValidityBalanceConfig {
            mode: ValidityBalanceMode::Enforce,
            min_eth_wei: None,
            min_usdc_units: Some(min_usdc),
        };

        assert!(matches!(
            config.check(&provider, 8453, blacklisted_empty, None, 100),
            Err(ValidityBalanceError::InsufficientBalance)
        ));
        assert!(matches!(
            config.check(&provider, 8453, blacklisted_funded, None, 100),
            Err(ValidityBalanceError::InsufficientBalance)
        ));
        assert!(config.check(&provider, 8453, clean_funded, None, 100).is_ok());
    }

    #[test]
    fn enforce_and_shadow_evaluate_eth_usdc_and_delegation() {
        let provider = MockEthProvider::<BasePrimitives>::new();
        let eth_sender = Address::repeat_byte(0x01);
        let worker_a = Address::repeat_byte(0xaa);
        let worker_b = Address::repeat_byte(0xbb);
        let funder = PrivateKeySigner::random();

        let min_eth = U256::from(3_000_000_000_000_000_000u128);
        let min_usdc = U256::from(5_000_000_000u64);

        provider.add_account(eth_sender, ExtendedAccount::new(0, min_eth));
        let funder_slot = ValidityBalanceConfig::usdc_balance_storage_key(funder.address());
        provider.add_account(
            BASE_MAINNET_USDC_ADDRESS,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([(funder_slot, min_usdc)]),
        );

        let config = ValidityBalanceConfig {
            mode: ValidityBalanceMode::Enforce,
            min_eth_wei: Some(min_eth),
            min_usdc_units: Some(min_usdc),
        };

        assert!(config.check(&provider, 8453, eth_sender, None, 100).is_ok());
        assert!(matches!(
            config.check(&provider, 8453, worker_a, None, 100),
            Err(ValidityBalanceError::InsufficientBalance)
        ));

        let del_a = sign_delegation(&funder, 8453, worker_a, 1_000);
        let del_b = sign_delegation(&funder, 8453, worker_b, 1_000);
        assert!(config.check(&provider, 8453, worker_a, Some(&del_a), 100).is_ok());
        assert!(config.check(&provider, 8453, worker_b, Some(&del_b), 100).is_ok());
        // Worker B cannot reuse Worker A's delegation.
        assert_invalid(config.check(&provider, 8453, worker_b, Some(&del_a), 100));

        let shadow = ValidityBalanceConfig { mode: ValidityBalanceMode::Shadow, ..config };
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            assert!(shadow.check(&provider, 8453, worker_a, None, 100).is_ok());
        });
        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(key, _, _, value)| {
            key.key().name() == "txpool.validity_balance.rejected"
                && key.key().labels().any(|l| l.key() == "mode" && l.value() == "shadow")
                && key.key().labels().any(|l| l.key() == "source" && l.value() == "sender")
                && key
                    .key()
                    .labels()
                    .any(|l| l.key() == "reason" && l.value() == "insufficient_balance")
                && matches!(value, metrics_util::debugging::DebugValue::Counter(1))
        }));
    }
}
