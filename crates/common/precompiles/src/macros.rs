//! Runtime helpers for wrapping native precompile dispatch.

/// Wraps a stateful native precompile body as an EVM2 [`DynPrecompile`].
///
/// `storage_features:` is required — every caller must state the fork feature set
/// the wrapper runs under, so a future feature-sensitive field cannot silently
/// inherit `StorageFeatures::Legacy`. See [`crate::UpgradeGatedStorageFeatures::from_upgrade`].
///
/// Native precompiles price storage with EVM2's default (Osaka) gas schedule, whatever the
/// active spec.
///
/// [`DynPrecompile`]: crate::DynPrecompile
#[cfg(feature = "evm2")]
macro_rules! base_precompile {
    ($id:expr, storage_features: $storage_features:expr, |$ctx:ident, $calldata:ident| $impl:expr $(,)?) => {{
        $crate::DynPrecompile::new_stateful(
            ::evm2::precompiles::PrecompileId::Custom($id.into()),
            move |evm, message, gas| {
                // Nested calls can borrow interpreter memory, so detach that input before
                // lending the host mutably to the stateful native implementation.
                let input = message.input.as_owned().cloned().unwrap_or_else(|| {
                    ::alloy_primitives::Bytes::copy_from_slice(evm.message_input(message))
                });
                let $calldata: &[u8] = &input;
                let result = ::base_precompile_storage::StorageCtx::enter_direct_call(
                    message.is_direct_call(),
                    || ::base_precompile_storage::EvmPrecompileStorageProvider::new_with_storage_features(
                        evm, message, gas.remaining(), $storage_features,
                    ),
                    |$ctx| $impl,
                );
                ::base_precompile_storage::IntoEvmPrecompileResult::into_evm(result, gas)
            },
        )
    }};
}

#[cfg(feature = "evm2")]
pub(crate) use base_precompile;

/// Decodes calldata into the requested ABI interface call or returns an unknown selector error.
macro_rules! decode_precompile_call {
    ($calldata:expr, $call_ty:ty $(,)?) => {{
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

/// Define a size-limited variant of an Ethereum cryptographic precompile.
#[cfg(feature = "evm2")]
macro_rules! capped {
    ($name:ident,$run:ident,$address:literal,$id:ident,$max:ident,$error:ident,$inner:path) => {
        /// Builds the fork-specific descriptor.
        #[cfg(feature = "evm2")]
        pub fn $name<T: evm2::EvmTypes>() -> evm2::precompiles::Precompile<T> {
            evm2::precompiles::Precompile::new(
                alloy_primitives::Address::with_last_byte($address),
                evm2::precompiles::PrecompileId::$id,
                |evm, message, gas| $run(evm.message_input(message), gas),
            )
        }
        /// Runs the Ethereum precompile after enforcing the Base calldata limit.
        #[cfg(feature = "evm2")]
        pub fn $run(
            input: &[u8],
            gas: &mut evm2::interpreter::GasTracker,
        ) -> evm2::precompiles::PrecompileResult {
            if input.len() > $max {
                return Err(evm2::PrecompileHalt::$error.into());
            }
            $inner(input, gas)
        }
    };
}
#[cfg(feature = "evm2")]
pub(crate) use capped;

#[cfg(test)]
mod tests {
    use alloy_sol_types::SolCall;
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
}
