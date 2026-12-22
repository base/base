//! Runtime helpers for wrapping native precompile dispatch.

/// Wraps a stateful native precompile body as a revm [`DynPrecompile`].
///
/// `storage_features:` is required — every caller must state the fork feature set
/// the wrapper runs under, so a future feature-sensitive field cannot silently
/// inherit `StorageFeatures::Legacy`. See [`crate::UpgradeGatedStorageFeatures::from_upgrade`].
///
/// Native precompiles price storage with revm's default (Osaka) gas schedule, whatever the
/// active spec.
///
/// This macro is the only constructor of `PrecompileId::Custom` ids in the revm precompile map.
/// Consumers rely on that: `eth_simulateV1` treats a `Custom` id as a Base native precompile bound
/// to its canonical address and rejects moving it. Build every Base native precompile through
/// this macro, and do not use `Custom` for a precompile that can be relocated.
///
/// [`DynPrecompile`]: alloy_evm::precompiles::DynPrecompile
#[cfg(feature = "revm")]
macro_rules! base_precompile {
    ($id:expr, storage_features: $storage_features:expr, |$ctx:ident, $calldata:ident| $impl:expr $(,)?) => {
        $crate::macros::base_precompile!(
            $id,
            storage_features: $storage_features,
            min_gas: 0,
            |$ctx, $calldata| $impl
        )
    };
    // `min_gas:` is the base cost every call pays, including a rejected DELEGATECALL or CALLCODE.
    // A call carrying less halts out of gas before any storage-provider setup, so a call that
    // cannot pay costs the node only the lookup. See `StorageCtx::enter_direct_call`.
    ($id:expr, storage_features: $storage_features:expr, min_gas: $min_gas:expr, |$ctx:ident, $calldata:ident| $impl:expr $(,)?) => {{
        ::alloy_evm::precompiles::DynPrecompile::new_stateful(
            ::revm::precompile::PrecompileId::Custom($id.into()),
            move |input| {
                let $calldata: &[u8] = input.data;

                ::base_precompile_storage::IntoRevmPrecompileResult::into_revm(
                    ::base_precompile_storage::StorageCtx::enter_direct_call(
                        input.is_direct_call(),
                        input.gas,
                        $min_gas,
                        || ::base_precompile_storage::EvmPrecompileStorageProvider::new_with_storage_features(
                            input,
                            ::revm::context_interface::cfg::GasParams::default(),
                            $storage_features,
                        ),
                        |$ctx| $impl,
                    ),
                )
            },
        )
    }};
}

#[cfg(feature = "revm")]
pub(crate) use base_precompile;

/// Decodes calldata into the requested ABI interface. When a context is supplied,
/// skip formatting the decoder message on forks that return only the selector.
macro_rules! decode_precompile_call {
    ($calldata:expr, $call_ty:ty $(, ctx: $ctx:expr)? $(,)?) => {{
        let calldata = $calldata;
        let selector = match calldata.get(..4) {
            Some(bytes) => {
                let mut selector = [0u8; 4];
                selector.copy_from_slice(bytes);
                selector
            }
            None => {
                return Err(
                    ::base_precompile_storage::BasePrecompileError::UnknownFunctionSelector(
                        [0u8; 4],
                    ),
                );
            }
        };

        match <$call_ty as ::alloy_sol_types::SolInterface>::abi_decode_validate(calldata) {
            Ok(call) => call,
            Err(error)
                if <$call_ty as ::alloy_sol_types::SolInterface>::valid_selector(selector) =>
            {
                $(
                    if $ctx.storage_features().selector_only_abi_decode_errors_enabled() {
                        return Err(::base_precompile_storage::BasePrecompileError::Revert(
                            selector.into(),
                        ));
                    }
                )?
                return Err(::base_precompile_storage::BasePrecompileError::AbiDecodeFailed {
                    selector,
                    error: ::alloc::string::ToString::to_string(&error),
                });
            }
            Err(_) => {
                return Err(
                    ::base_precompile_storage::BasePrecompileError::UnknownFunctionSelector(
                        selector,
                    ),
                );
            }
        }
    }};
}

pub(crate) use decode_precompile_call;

/// Rejects a call as an unknown selector, freezing the observable behavior of every version that
/// predates the selector.
macro_rules! reject_frozen_selector {
    () => {
        ::core::result::Result::Err(
            ::base_precompile_storage::BasePrecompileError::UnknownFunctionSelector([0u8; 4]),
        )
    };
}

pub(crate) use reject_frozen_selector;

/// Encodes a Solidity `bool` return value as a static 32-byte ABI word without heap allocation.
macro_rules! encode_abi_bool {
    ($value:expr) => {{
        const ABI_TRUE: [u8; 32] = [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 1,
        ];
        const ABI_FALSE: [u8; 32] = [0u8; 32];
        ::alloy_primitives::Bytes::from_static(if $value { &ABI_TRUE } else { &ABI_FALSE })
    }};
}

pub(crate) use encode_abi_bool;

#[cfg(test)]
mod tests {
    use alloy_sol_types::{SolCall, SolValue};
    use base_precompile_storage::{BasePrecompileError, Result};

    use crate::IPolicyRegistry;

    fn decode_policy_call(calldata: &[u8]) -> Result<IPolicyRegistry::IPolicyRegistryCalls> {
        Ok(decode_precompile_call!(calldata, IPolicyRegistry::IPolicyRegistryCalls,))
    }

    #[test]
    fn decode_precompile_call_rejects_short_calldata() {
        let err = decode_policy_call(&[1, 2, 3]).unwrap_err();

        assert_eq!(err, BasePrecompileError::UnknownFunctionSelector([0u8; 4]));
    }

    #[test]
    fn decode_precompile_call_preserves_unknown_selector() {
        let err = decode_policy_call(&[1, 2, 3, 4]).unwrap_err();

        assert_eq!(err, BasePrecompileError::UnknownFunctionSelector([1, 2, 3, 4]));
    }

    #[test]
    fn decode_precompile_call_classifies_known_selector_decode_failure() {
        let err = decode_policy_call(&IPolicyRegistry::createPolicyCall::SELECTOR).unwrap_err();

        assert!(matches!(
            err,
            BasePrecompileError::AbiDecodeFailed {
                selector: IPolicyRegistry::createPolicyCall::SELECTOR,
                ..
            }
        ));
    }

    #[test]
    fn decode_precompile_call_decodes_known_call() {
        let calldata = IPolicyRegistry::policyExistsCall { policyId: 0 }.abi_encode();
        let call = decode_policy_call(&calldata).unwrap();

        assert!(matches!(call, IPolicyRegistry::IPolicyRegistryCalls::policyExists(_)));
    }

    #[test]
    fn decode_precompile_call_rejects_dirty_padding_bytes() {
        // policyExists(uint64 policyId) encodes policyId as a right-aligned 32-byte word.
        // Injecting 0xFF into the high-padding byte triggers abi_decode_validate's canonical
        // check, confirming the macro uses the validating decoder.
        let mut calldata = IPolicyRegistry::policyExistsCall { policyId: 0 }.abi_encode();
        calldata[4] = 0xFF;
        let err = decode_policy_call(&calldata).unwrap_err();

        assert!(matches!(
            err,
            BasePrecompileError::AbiDecodeFailed {
                selector: IPolicyRegistry::policyExistsCall::SELECTOR,
                ..
            }
        ));
    }

    #[test]
    fn encode_abi_bool_matches_alloy_encoding() {
        for value in [true, false] {
            assert_eq!(encode_abi_bool!(value).as_ref(), value.abi_encode().as_slice());
        }
    }
}
