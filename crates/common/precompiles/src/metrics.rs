//! Low-cardinality metadata for observing native precompile calls.

use alloc::borrow::Cow;
#[cfg(feature = "metrics")]
use std::time::Instant;

use alloy_primitives::Bytes;
use alloy_sol_types::{SolCall, SolError};
use base_precompile_storage::{
    BasePrecompileError, PrecompileError, PrecompileOutput, PrecompileResult, Result, StorageCtx,
};

use crate::{IActivationRegistry, IB20, IB20Asset, IB20Factory, IB20Stablecoin, IPolicyRegistry};

/// Low-cardinality metadata for one native precompile call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecompileCallMetric {
    /// Precompile surface, such as `factory`, `activation`, `policy`, or `b20`.
    pub precompile: &'static str,
    /// ABI method name or `unknown`.
    pub method: Cow<'static, str>,
    /// Optional variant label. Dynamic B-20 calls use `asset` or `stablecoin`.
    pub variant: Option<&'static str>,
    /// Calldata byte length.
    pub input_bytes: usize,
}

impl PrecompileCallMetric {
    /// Creates a call metric descriptor.
    pub fn new(
        precompile: &'static str,
        method: impl Into<Cow<'static, str>>,
        variant: Option<&'static str>,
        input_bytes: usize,
    ) -> Self {
        Self { precompile, method: method.into(), variant, input_bytes }
    }

    /// Creates a call metric descriptor without a variant.
    pub fn singleton(
        precompile: &'static str,
        method: impl Into<Cow<'static, str>>,
        input_bytes: usize,
    ) -> Self {
        Self::new(precompile, method, None, input_bytes)
    }

    /// Creates a call metric descriptor for a dynamic B-20 token call.
    pub fn b20(
        variant: &'static str,
        method: impl Into<Cow<'static, str>>,
        input_bytes: usize,
    ) -> Self {
        Self::new("b20", method, Some(variant), input_bytes)
    }

    /// Returns the variant label used by metrics backends for calls without a variant.
    pub fn variant_label(&self) -> &'static str {
        self.variant.unwrap_or("none")
    }
}

/// Bounded terminal status for a native precompile call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrecompileCallStatus {
    /// The call completed successfully.
    Success,
    /// The call returned an EVM revert.
    Revert,
    /// The call halted without returning an EVM revert.
    Halt,
    /// The call returned a fatal precompile error.
    Fatal,
}

impl PrecompileCallStatus {
    /// Returns the metric label for this status.
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Revert => "revert",
            Self::Halt => "halt",
            Self::Fatal => "fatal",
        }
    }

    /// Classifies a [`PrecompileResult`] into a bounded status.
    pub const fn from_result(result: &PrecompileResult) -> Self {
        match result {
            Ok(output) if output.is_success() => Self::Success,
            Ok(output) if output.is_revert() => Self::Revert,
            Ok(_) => Self::Halt,
            Err(_) => Self::Fatal,
        }
    }
}

/// Final outcome for one native precompile call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrecompileCallOutcome {
    /// Terminal call status.
    pub status: PrecompileCallStatus,
    /// Regular gas used by the precompile.
    pub gas_used: u64,
    /// State gas used by the precompile.
    pub state_gas_used: i64,
    /// Gas refunded by the precompile.
    pub gas_refunded: i64,
    /// Total time spent in the precompile dispatch wrapper, in seconds.
    pub duration_seconds: Option<f64>,
    /// Optional bounded error class.
    pub error: Option<PrecompileErrorKind>,
}

impl PrecompileCallOutcome {
    /// Creates a call outcome from a [`PrecompileResult`].
    pub fn from_result(
        result: &PrecompileResult,
        duration_seconds: Option<f64>,
        error: Option<PrecompileErrorKind>,
    ) -> Self {
        match result {
            Ok(output) => Self::from_output(output, duration_seconds, error),
            Err(error) => Self {
                status: PrecompileCallStatus::Fatal,
                gas_used: 0,
                state_gas_used: 0,
                gas_refunded: 0,
                duration_seconds,
                error: Some(PrecompileErrorKind::from_precompile_error(error)),
            },
        }
    }

    /// Creates a call outcome from a successful, reverted, or halted precompile output.
    pub fn from_output(
        output: &PrecompileOutput,
        duration_seconds: Option<f64>,
        mut error: Option<PrecompileErrorKind>,
    ) -> Self {
        let status = if output.is_success() {
            PrecompileCallStatus::Success
        } else if output.is_revert() {
            if error.is_none() {
                error = Some(PrecompileErrorKind::from_revert_bytes(&output.bytes));
            }
            PrecompileCallStatus::Revert
        } else {
            PrecompileCallStatus::Halt
        };

        Self {
            status,
            gas_used: output.gas_used,
            state_gas_used: output.state_gas_used,
            gas_refunded: output.gas_refunded,
            duration_seconds,
            error,
        }
    }
}

/// Bounded error-class label for precompile failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrecompileErrorKind {
    /// State mutation was attempted during a static call.
    StaticWrite,
    /// Calldata did not contain a known selector.
    UnknownSelector,
    /// Calldata used a known selector but failed ABI decoding.
    AbiDecode,
    /// The feature was inactive in the activation registry.
    FeatureInactive,
    /// The caller did not have the required permission.
    Unauthorized,
    /// A policy denied the attempted operation.
    PolicyDenied,
    /// A referenced policy does not exist.
    PolicyMissing,
    /// The token feature was paused.
    Paused,
    /// Factory creation targeted an already-created token address.
    DuplicateCreate,
    /// Inputs were invalid.
    InvalidInput,
    /// An internal call failed.
    InternalCallFailed,
    /// The precompile ran out of gas.
    OutOfGas,
    /// The precompile returned a Solidity panic.
    Panic,
    /// The precompile hit an unrecoverable internal error.
    Fatal,
    /// The precompile hit a storage-slot overflow.
    SlotOverflow,
    /// The revert did not match a more specific bounded class.
    OtherRevert,
}

impl PrecompileErrorKind {
    /// Returns the metric label for this error kind.
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::StaticWrite => "static_write",
            Self::UnknownSelector => "unknown_selector",
            Self::AbiDecode => "abi_decode",
            Self::FeatureInactive => "feature_inactive",
            Self::Unauthorized => "unauthorized",
            Self::PolicyDenied => "policy_denied",
            Self::PolicyMissing => "policy_missing",
            Self::Paused => "paused",
            Self::DuplicateCreate => "duplicate_create",
            Self::InvalidInput => "invalid_input",
            Self::InternalCallFailed => "internal_call_failed",
            Self::OutOfGas => "out_of_gas",
            Self::Panic => "panic",
            Self::Fatal => "fatal",
            Self::SlotOverflow => "slot_overflow",
            Self::OtherRevert => "other_revert",
        }
    }

    /// Classifies a Base precompile error into a bounded metric label.
    pub fn from_base_error(error: &BasePrecompileError) -> Self {
        match error {
            BasePrecompileError::StaticCallViolation => Self::StaticWrite,
            BasePrecompileError::UnknownFunctionSelector(_) => Self::UnknownSelector,
            BasePrecompileError::AbiDecodeFailed { .. } => Self::AbiDecode,
            BasePrecompileError::OutOfGas => Self::OutOfGas,
            BasePrecompileError::Panic(_) => Self::Panic,
            BasePrecompileError::Fatal(_) => Self::Fatal,
            BasePrecompileError::SlotOverflow => Self::SlotOverflow,
            BasePrecompileError::Revert(bytes) => Self::from_revert_bytes(bytes),
        }
    }

    /// Classifies a raw precompile error into a bounded metric label.
    pub const fn from_precompile_error(error: &PrecompileError) -> Self {
        match error {
            PrecompileError::Fatal(_) => Self::Fatal,
        }
    }

    /// Classifies ABI-encoded revert bytes into a bounded metric label.
    pub fn from_revert_bytes(bytes: &Bytes) -> Self {
        let Some(selector) = PrecompileSelector::selector(bytes.as_ref()) else {
            return Self::OtherRevert;
        };

        if PrecompileErrorClassifier::is_error_selector::<IActivationRegistry::StaticCallNotAllowed>(
            selector,
        ) {
            return Self::StaticWrite;
        }
        if PrecompileErrorClassifier::is_error_selector::<IActivationRegistry::FeatureNotActivated>(
            selector,
        ) {
            return Self::FeatureInactive;
        }
        if PrecompileErrorClassifier::is_error_selector::<IActivationRegistry::Unauthorized>(
            selector,
        ) || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::Unauthorized>(
            selector,
        ) || PrecompileErrorClassifier::is_error_selector::<IB20::Unauthorized>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::AccessControlUnauthorizedAccount>(
                selector,
            )
        {
            return Self::Unauthorized;
        }
        if PrecompileErrorClassifier::is_error_selector::<IB20::PolicyForbids>(selector) {
            return Self::PolicyDenied;
        }
        if PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::PolicyNotFound>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::PolicyNotFound>(selector)
        {
            return Self::PolicyMissing;
        }
        if PrecompileErrorClassifier::is_error_selector::<IB20::ContractPaused>(selector) {
            return Self::Paused;
        }
        if PrecompileErrorClassifier::is_error_selector::<IB20Factory::TokenAlreadyExists>(selector)
        {
            return Self::DuplicateCreate;
        }
        if PrecompileErrorClassifier::is_error_selector::<IB20Factory::InitCallFailed>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::InternalCallFailed>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::InternalCallMalformed>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::AnnouncementInProgress>(
                selector,
            )
        {
            return Self::InternalCallFailed;
        }
        if PrecompileErrorClassifier::is_error_selector::<IB20Factory::InvalidVariant>(selector)
            || PrecompileErrorClassifier::is_error_selector::<
                IActivationRegistry::AdminStorageNotEnabled,
            >(selector)
            || PrecompileErrorClassifier::is_error_selector::<IActivationRegistry::ZeroAdminAddress>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Factory::UnsupportedVersion>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Factory::MissingRequiredField>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Factory::InvalidCurrency>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Factory::InvalidDecimals>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::IncompatiblePolicyType>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::ZeroAddress>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::BatchSizeTooLarge>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::NoPendingAdmin>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<
                IPolicyRegistry::ChildPoliciesOutsideOfRange,
            >(selector)
            || PrecompileErrorClassifier::is_error_selector::<IPolicyRegistry::InvalidChildPolicy>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::AnnouncementIdAlreadyUsed>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::InvalidMetadataKey>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::InvalidMultiplier>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::EffectiveAtInPast>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::EffectiveAtTooFar>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::UIMultiplierUpdateExists>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<
                IB20Asset::UIMultiplierUpdateDoesNotExist,
            >(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::LengthMismatch>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20Asset::EmptyBatch>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidSender>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidReceiver>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidApprover>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidSpender>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidAmount>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::EmptyFeatureSet>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidSupplyCap>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::SupplyCapExceeded>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InsufficientAllowance>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InsufficientBalance>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::AccountNotBlocked>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::AccountNotSeizable>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::ExpiredSignature>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::InvalidSigner>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::LastAdminCannotRenounce>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20::NotSoleAdmin>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::AccessControlBadConfirmation>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<IB20::UnsupportedPolicyType>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IB20::NonPayable>(selector)
            || PrecompileErrorClassifier::is_error_selector::<IActivationRegistry::AlreadyActivated>(
                selector,
            )
            || PrecompileErrorClassifier::is_error_selector::<
                IActivationRegistry::DelegateCallNotAllowed,
            >(selector)
        {
            return Self::InvalidInput;
        }

        Self::OtherRevert
    }
}

/// Helpers for extracting ABI selectors from encoded data.
#[derive(Debug, Clone, Copy)]
pub struct PrecompileSelector;

impl PrecompileSelector {
    /// Returns the ABI selector from encoded data, if present.
    pub fn selector(bytes: &[u8]) -> Option<[u8; 4]> {
        let bytes = bytes.get(..4)?;
        let mut selector = [0u8; 4];
        selector.copy_from_slice(bytes);
        Some(selector)
    }
}

/// Helpers for working with ABI error selectors.
#[derive(Debug, Clone, Copy)]
pub struct PrecompileErrorClassifier;

impl PrecompileErrorClassifier {
    /// Returns whether `selector` belongs to the ABI error type `E`.
    pub fn is_error_selector<E>(selector: [u8; 4]) -> bool
    where
        E: SolError,
    {
        selector == E::SELECTOR
    }
}

/// Method-label helpers for native precompile call observation.
#[derive(Debug, Clone, Copy)]
pub struct PrecompileMetricLabels;

impl PrecompileMetricLabels {
    /// Returns a B-20 method label from an existing stable call label.
    pub fn b20_method(label: &'static str) -> Cow<'static, str> {
        Cow::Borrowed(
            label
                .strip_prefix("precompile-b20-asset-")
                .or_else(|| label.strip_prefix("precompile-b20-stablecoin-"))
                .or_else(|| label.strip_prefix("precompile-b20-"))
                .unwrap_or(label),
        )
    }

    /// Returns the metric method label for an unknown method.
    pub const fn unknown() -> Cow<'static, str> {
        Cow::Borrowed("unknown")
    }

    /// Returns call metadata for factory calldata.
    pub fn factory_call(calldata: &[u8]) -> PrecompileCallMetric {
        PrecompileCallMetric::singleton("factory", Self::factory_method(calldata), calldata.len())
    }

    /// Returns the metric method label for factory calldata.
    pub fn factory_method(calldata: &[u8]) -> Cow<'static, str> {
        match PrecompileSelector::selector(calldata) {
            Some(IB20Factory::createB20Call::SELECTOR) => Cow::Borrowed("createB20"),
            Some(IB20Factory::getB20AddressCall::SELECTOR) => Cow::Borrowed("getB20Address"),
            Some(IB20Factory::isB20Call::SELECTOR) => Cow::Borrowed("isB20"),
            Some(IB20Factory::isB20InitializedCall::SELECTOR) => Cow::Borrowed("isB20Initialized"),
            _ => Self::unknown(),
        }
    }

    /// Returns call metadata for activation-registry calldata.
    pub fn activation_call(calldata: &[u8]) -> PrecompileCallMetric {
        PrecompileCallMetric::singleton(
            "activation",
            Self::activation_method(calldata),
            calldata.len(),
        )
    }

    /// Returns the metric method label for activation-registry calldata.
    pub fn activation_method(calldata: &[u8]) -> Cow<'static, str> {
        match PrecompileSelector::selector(calldata) {
            Some(IActivationRegistry::isActivatedCall::SELECTOR) => Cow::Borrowed("isActivated"),
            Some(IActivationRegistry::checkActivatedCall::SELECTOR) => {
                Cow::Borrowed("checkActivated")
            }
            Some(IActivationRegistry::adminCall::SELECTOR) => Cow::Borrowed("admin"),
            Some(IActivationRegistry::setAdminCall::SELECTOR) => Cow::Borrowed("setAdmin"),
            Some(IActivationRegistry::activateCall::SELECTOR) => Cow::Borrowed("activate"),
            Some(IActivationRegistry::deactivateCall::SELECTOR) => Cow::Borrowed("deactivate"),
            _ => Self::unknown(),
        }
    }

    /// Returns call metadata for policy-registry calldata.
    pub fn policy_call(calldata: &[u8]) -> PrecompileCallMetric {
        PrecompileCallMetric::singleton("policy", Self::policy_method(calldata), calldata.len())
    }

    /// Returns the metric method label for policy-registry calldata.
    pub fn policy_method(calldata: &[u8]) -> Cow<'static, str> {
        let Some(selector) = PrecompileSelector::selector(calldata) else {
            return Self::unknown();
        };
        if let Some(method) = IPolicyRegistry::IPolicyRegistryCalls::name_by_selector(selector) {
            return Cow::Borrowed(method);
        }
        Self::unknown()
    }

    /// Returns call metadata for asset B-20 calldata.
    pub fn b20_asset_call(calldata: &[u8]) -> PrecompileCallMetric {
        PrecompileCallMetric::b20("asset", Self::b20_asset_method(calldata), calldata.len())
    }

    /// Returns the metric method label for asset B-20 calldata.
    pub fn b20_asset_method(calldata: &[u8]) -> Cow<'static, str> {
        let Some(selector) = PrecompileSelector::selector(calldata) else {
            return Self::unknown();
        };
        if let Some(method) = IB20Asset::IB20AssetCalls::name_by_selector(selector) {
            return Cow::Borrowed(method);
        }
        if let Some(method) = IB20::IB20Calls::name_by_selector(selector) {
            return Cow::Borrowed(method);
        }
        Self::unknown()
    }

    /// Returns call metadata for stablecoin B-20 calldata.
    pub fn b20_stablecoin_call(calldata: &[u8]) -> PrecompileCallMetric {
        PrecompileCallMetric::b20(
            "stablecoin",
            Self::b20_stablecoin_method(calldata),
            calldata.len(),
        )
    }

    /// Returns the metric method label for stablecoin B-20 calldata.
    pub fn b20_stablecoin_method(calldata: &[u8]) -> Cow<'static, str> {
        let Some(selector) = PrecompileSelector::selector(calldata) else {
            return Self::unknown();
        };
        if let Some(method) = IB20Stablecoin::IB20StablecoinCalls::name_by_selector(selector) {
            return Cow::Borrowed(method);
        }
        if let Some(method) = IB20::IB20Calls::name_by_selector(selector) {
            return Cow::Borrowed(method);
        }
        Self::unknown()
    }
}

/// Call timer used by precompile call recorders.
///
/// Wall-clock timing is gated on `metrics`. zkVM guests leave that feature off.
#[derive(Debug)]
pub struct PrecompileCallTimer {
    #[cfg(feature = "metrics")]
    start: Option<Instant>,
}

impl PrecompileCallTimer {
    /// Starts a new call timer.
    #[cfg(feature = "metrics")]
    pub fn start() -> Self {
        Self { start: Some(Instant::now()) }
    }

    /// Starts a new no-op call timer.
    #[cfg(not(feature = "metrics"))]
    pub const fn start() -> Self {
        Self {}
    }

    /// Creates a disabled timer that performs no clock reads.
    pub const fn disabled() -> Self {
        Self {
            #[cfg(feature = "metrics")]
            start: None,
        }
    }

    /// Returns elapsed wall-clock time in seconds when metrics timing is available.
    #[cfg(feature = "metrics")]
    pub fn elapsed_seconds(&self) -> Option<f64> {
        self.start.map(|start| start.elapsed().as_secs_f64())
    }

    /// Returns no elapsed wall-clock time when metrics timing is unavailable.
    #[cfg(not(feature = "metrics"))]
    pub const fn elapsed_seconds(&self) -> Option<f64> {
        None
    }
}

/// Per-word calldata ingestion cost charged by native precompile dispatchers.
///
/// Emulates the cost a Solidity predeploy would incur reading its calldata:
/// `G_copy` (3 gas/word) + `G_memory` (3 gas/word) = 6 gas/word.
/// Part of the receipts/gas-used commitment: must be identical across all Base execution clients.
pub const CALLDATA_WORD_GAS: u64 = 6;

/// Per-call recorder for native precompile observations.
#[derive(Debug)]
pub struct PrecompileCallRecorder<O> {
    observer: O,
    timer: PrecompileCallTimer,
    call: PrecompileCallMetric,
    error: Option<PrecompileErrorKind>,
}

impl<O> PrecompileCallRecorder<O>
where
    O: crate::PrecompileCallObserver,
{
    /// Starts a recorder for a precompile call.
    #[inline]
    pub fn start(observer: O, call: PrecompileCallMetric) -> Self {
        let timer = if O::RECORDS_CALLS && O::RECORDS_DURATION {
            PrecompileCallTimer::start()
        } else {
            PrecompileCallTimer::disabled()
        };
        Self { observer, timer, call, error: None }
    }

    /// Returns the current call metadata.
    pub const fn call(&self) -> &PrecompileCallMetric {
        &self.call
    }

    /// Computes the calldata gas cost for the given calldata slice.
    pub const fn calldata_gas_cost(calldata: &[u8]) -> u64 {
        (calldata.len() as u64).div_ceil(32).saturating_mul(CALLDATA_WORD_GAS)
    }

    /// Deducts the common calldata gas charged by native precompile dispatch.
    pub fn deduct_calldata_gas(&self, ctx: StorageCtx<'_>, calldata: &[u8]) -> Result<()> {
        ctx.deduct_gas(Self::calldata_gas_cost(calldata))
    }

    /// Records a Base precompile error before it is converted to a [`PrecompileResult`].
    #[inline]
    pub fn record_base_error(&mut self, error: &BasePrecompileError) {
        if O::RECORDS_CALLS {
            self.error = Some(PrecompileErrorKind::from_base_error(error));
        }
    }

    /// Records the final result of the precompile call.
    #[inline]
    pub fn record_result(&mut self, result: &PrecompileResult) {
        if !O::RECORDS_CALLS {
            return;
        }
        let outcome =
            PrecompileCallOutcome::from_result(result, self.timer.elapsed_seconds(), self.error);
        self.observer.record_call(&self.call, &outcome);
    }

    /// Converts and records a Base precompile result.
    pub fn record_base_result<T>(
        &mut self,
        ctx: StorageCtx<'_>,
        result: Result<T>,
        encode_ok: impl FnOnce(T) -> Bytes,
    ) -> PrecompileResult {
        if let Err(error) = &result {
            self.record_base_error(error);
        }
        let result = ctx.result_output(result, encode_ok);
        self.record_result(&result);
        result
    }

    /// Converts and records a Base precompile error.
    pub fn record_base_error_result(
        &mut self,
        ctx: StorageCtx<'_>,
        error: BasePrecompileError,
    ) -> PrecompileResult {
        self.record_base_error(&error);
        let result = ctx.error_result(error);
        self.record_result(&result);
        result
    }
}

/// Helper methods for observer-only precompile metric families.
#[derive(Debug, Clone, Copy)]
pub struct PrecompileAuxiliaryMetrics;

impl PrecompileAuxiliaryMetrics {
    /// Creates a singleton call descriptor for auxiliary metric recording.
    pub fn singleton(precompile: &'static str, method: &'static str) -> PrecompileCallMetric {
        PrecompileCallMetric::singleton(precompile, method, 0)
    }

    /// Creates a B-20 call descriptor for auxiliary metric recording.
    pub fn b20(variant: &'static str, method: &'static str) -> PrecompileCallMetric {
        PrecompileCallMetric::b20(variant, method, 0)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256, Bytes, U256};
    use alloy_sol_types::{SolCall, SolError, SolInterface};
    use base_precompile_storage::{BasePrecompileError, PrecompileError, PrecompileOutput};

    #[cfg(not(feature = "metrics"))]
    use crate::PrecompileCallTimer;
    use crate::{
        CALLDATA_WORD_GAS, IActivationRegistry, IB20, IB20Asset, IB20Factory, IPolicyRegistry,
        NoopPrecompileCallObserver, PrecompileCallRecorder, PrecompileCallStatus,
        PrecompileErrorKind, PrecompileMetricLabels, PrecompileSelector,
    };

    #[cfg(not(feature = "metrics"))]
    #[test]
    fn call_timer_is_noop_without_metrics() {
        assert_eq!(PrecompileCallTimer::start().elapsed_seconds(), None);
    }

    #[test]
    fn b20_method_labels_strip_precompile_prefixes() {
        assert_eq!(PrecompileMetricLabels::b20_method("precompile-b20-transfer"), "transfer");
        assert_eq!(
            PrecompileMetricLabels::b20_method("precompile-b20-stablecoin-currency"),
            "currency"
        );
    }

    #[test]
    fn selector_method_labels_are_stable() {
        let factory = IB20Factory::getB20AddressCall {
            variant: IB20Factory::B20Variant::ASSET,
            sender: Address::ZERO,
            salt: B256::ZERO,
        }
        .abi_encode();
        assert_eq!(PrecompileMetricLabels::factory_method(&factory), "getB20Address");

        let b20 = IB20::transferCall { to: Address::ZERO, amount: U256::ZERO }.abi_encode();
        assert_eq!(PrecompileMetricLabels::b20_asset_method(&b20), "transfer");
    }

    #[test]
    fn base_errors_are_classified() {
        assert_eq!(
            PrecompileErrorKind::from_base_error(&BasePrecompileError::UnknownFunctionSelector(
                [0; 4]
            )),
            PrecompileErrorKind::UnknownSelector
        );
        assert_eq!(
            PrecompileErrorKind::from_base_error(&BasePrecompileError::StaticCallViolation),
            PrecompileErrorKind::StaticWrite
        );
    }

    #[test]
    fn revert_bytes_are_classified() {
        let unauthorized = IB20::Unauthorized {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&unauthorized),
            PrecompileErrorKind::Unauthorized
        );

        let policy_not_found = IPolicyRegistry::PolicyNotFound {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&policy_not_found),
            PrecompileErrorKind::PolicyMissing
        );

        let admin_storage_disabled =
            IActivationRegistry::AdminStorageNotEnabled {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&admin_storage_disabled),
            PrecompileErrorKind::InvalidInput
        );

        let zero_admin = IActivationRegistry::ZeroAdminAddress {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&zero_admin),
            PrecompileErrorKind::InvalidInput
        );
    }

    #[test]
    fn selector_extracts_revert_selector() {
        let bytes = IB20::Unauthorized {}.abi_encode();
        assert_eq!(
            PrecompileSelector::selector(&bytes),
            Some(<IB20::Unauthorized as SolError>::SELECTOR)
        );
    }

    #[test]
    fn result_outcomes_are_classified() {
        let success = Ok(PrecompileOutput::new(1, Default::default(), 0));
        let revert = Ok(PrecompileOutput::revert(1, Default::default(), 0));
        let fatal = Err(PrecompileError::Fatal("boom".into()));

        assert_eq!(PrecompileCallStatus::from_result(&success), PrecompileCallStatus::Success);
        assert_eq!(PrecompileCallStatus::from_result(&revert), PrecompileCallStatus::Revert);
        assert_eq!(PrecompileCallStatus::from_result(&fatal), PrecompileCallStatus::Fatal);
    }

    #[test]
    fn deduct_calldata_cost_gas_formula() {
        type Recorder = PrecompileCallRecorder<NoopPrecompileCallObserver>;

        // 32 bytes = 1 word => CALLDATA_WORD_GAS
        assert_eq!(Recorder::calldata_gas_cost(&[0u8; 32]), CALLDATA_WORD_GAS);

        // 36 bytes (4-byte selector + 32-byte arg) = ceil(36/32) = 2 words => 2 * CALLDATA_WORD_GAS
        assert_eq!(Recorder::calldata_gas_cost(&[0u8; 36]), 2 * CALLDATA_WORD_GAS);
    }

    #[test]
    fn policy_method_labels_every_canonical_selector() {
        for selector in IPolicyRegistry::IPolicyRegistryCalls::selectors() {
            let label = PrecompileMetricLabels::policy_method(&selector);
            assert_ne!(
                label,
                PrecompileMetricLabels::unknown(),
                "policy selector {selector:?} ({}) fell through to unknown",
                IPolicyRegistry::IPolicyRegistryCalls::name_by_selector(selector)
                    .unwrap_or("<unnamed>"),
            );
        }
    }

    #[test]
    fn cobalt_policy_method_labels_are_stable() {
        assert_eq!(
            PrecompileMetricLabels::policy_method(
                &IPolicyRegistry::createCompositePolicyCall::SELECTOR
            ),
            "createCompositePolicy"
        );
        assert_eq!(
            PrecompileMetricLabels::policy_method(&IPolicyRegistry::updateCompositeCall::SELECTOR),
            "updateComposite"
        );
        assert_eq!(
            PrecompileMetricLabels::policy_method(
                &IPolicyRegistry::compositePolicyChildIdsCall::SELECTOR
            ),
            "compositePolicyChildIds"
        );
        assert_eq!(
            PrecompileMetricLabels::policy_method(
                &IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall::SELECTOR
            ),
            "MIN_COMPOSITE_CHILD_POLICIES"
        );
        assert_eq!(
            PrecompileMetricLabels::policy_method(
                &IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall::SELECTOR
            ),
            "MAX_COMPOSITE_CHILD_POLICIES"
        );
    }

    #[test]
    fn cobalt_errors_classify_as_invalid_input() {
        let child_range = IPolicyRegistry::ChildPoliciesOutsideOfRange {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&child_range),
            PrecompileErrorKind::InvalidInput
        );

        let invalid_child =
            IPolicyRegistry::InvalidChildPolicy { childPolicyId: 0 }.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&invalid_child),
            PrecompileErrorKind::InvalidInput
        );

        let effective_past =
            IB20Asset::EffectiveAtInPast { effectiveAt: U256::ZERO }.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&effective_past),
            PrecompileErrorKind::InvalidInput
        );

        let effective_far =
            IB20Asset::EffectiveAtTooFar { effectiveAt: U256::ZERO }.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&effective_far),
            PrecompileErrorKind::InvalidInput
        );

        let update_exists =
            IB20Asset::UIMultiplierUpdateExists { effectiveAt: U256::ZERO }.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&update_exists),
            PrecompileErrorKind::InvalidInput
        );

        let update_missing = IB20Asset::UIMultiplierUpdateDoesNotExist {}.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&update_missing),
            PrecompileErrorKind::InvalidInput
        );

        let not_seizable = IB20::AccountNotSeizable { account: Address::ZERO }.abi_encode().into();
        assert_eq!(
            PrecompileErrorKind::from_revert_bytes(&not_seizable),
            PrecompileErrorKind::InvalidInput
        );
    }

    #[test]
    fn recorded_abi_errors_are_not_other_revert() {
        fn assert_classified(name: &str, selector: [u8; 4]) {
            let bytes = Bytes::from(selector.to_vec());
            assert_ne!(
                PrecompileErrorKind::from_revert_bytes(&bytes),
                PrecompileErrorKind::OtherRevert,
                "error selector {selector:?} ({name}) fell through to OtherRevert",
            );
        }

        for selector in IPolicyRegistry::IPolicyRegistryErrors::selectors() {
            assert_classified(
                IPolicyRegistry::IPolicyRegistryErrors::name_by_selector(selector)
                    .unwrap_or("<unnamed>"),
                selector,
            );
        }
        for selector in IB20::IB20Errors::selectors() {
            assert_classified(
                IB20::IB20Errors::name_by_selector(selector).unwrap_or("<unnamed>"),
                selector,
            );
        }
        for selector in IB20Asset::IB20AssetErrors::selectors() {
            assert_classified(
                IB20Asset::IB20AssetErrors::name_by_selector(selector).unwrap_or("<unnamed>"),
                selector,
            );
        }
        for selector in IB20Factory::IB20FactoryErrors::selectors() {
            assert_classified(
                IB20Factory::IB20FactoryErrors::name_by_selector(selector).unwrap_or("<unnamed>"),
                selector,
            );
        }
        for selector in IActivationRegistry::IActivationRegistryErrors::selectors() {
            assert_classified(
                IActivationRegistry::IActivationRegistryErrors::name_by_selector(selector)
                    .unwrap_or("<unnamed>"),
                selector,
            );
        }
    }

    #[test]
    fn b20_method_labels_are_borrowed_and_disabled_timer_reports_none() {
        let transfer = IB20::transferCall {
            to: alloy_primitives::Address::ZERO,
            amount: alloy_primitives::U256::ZERO,
        }
        .abi_encode();
        assert!(matches!(
            PrecompileMetricLabels::b20_asset_method(&transfer),
            alloc::borrow::Cow::Borrowed("transfer")
        ));
        assert!(matches!(
            PrecompileMetricLabels::b20_stablecoin_method(&transfer),
            alloc::borrow::Cow::Borrowed("transfer")
        ));
        assert_eq!(crate::PrecompileCallTimer::disabled().elapsed_seconds(), None);
        const {
            assert!(
                !<crate::NoopPrecompileCallObserver as crate::PrecompileCallObserver>::RECORDS_CALLS
            );
        }
    }
}
