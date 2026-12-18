//! Runtime helpers for precompile dispatch.

/// Define a size-limited variant of an Ethereum cryptographic precompile.
#[cfg(feature = "evm2")]
macro_rules! capped {
    ($name:ident, $run:ident, $address:literal, $id:ident, $max:ident, $error:ident, $inner:path) => {
        /// Builds the fork-specific precompile descriptor.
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
