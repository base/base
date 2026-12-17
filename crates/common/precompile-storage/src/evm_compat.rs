//! Conversion of native call output to EVM2 frame gas and return data.
use evm2::{
    AccountInfo as EvmAccountInfo,
    bytecode::Bytecode as EvmBytecode,
    interpreter::GasTracker,
    precompile::PrecompileOutput as Output,
    precompiles::{
        PrecompileError as Error, PrecompileHalt as EvmPrecompileHalt,
        PrecompileResult as EvmResult,
    },
};

use crate::{
    AccountInfo, BasePrecompileError, Bytecode, PrecompileError, PrecompileHalt, PrecompileResult,
    PrecompileStatus,
};
impl From<&EvmAccountInfo> for AccountInfo {
    fn from(value: &EvmAccountInfo) -> Self {
        Self { balance: value.balance, nonce: value.nonce, code_hash: value.code_hash }
    }
}

impl From<&EvmBytecode> for Bytecode {
    fn from(value: &EvmBytecode) -> Self {
        value.eip7702_address().map_or_else(|| Self::Legacy(value.original_bytes()), Self::Eip7702)
    }
}

impl From<Bytecode> for EvmBytecode {
    fn from(value: Bytecode) -> Self {
        match value {
            Bytecode::Legacy(raw) => Self::new_legacy(raw),
            Bytecode::Eip7702(delegate) => Self::new_eip7702(delegate),
        }
    }
}

impl From<PrecompileHalt> for EvmPrecompileHalt {
    fn from(value: PrecompileHalt) -> Self {
        match value {
            PrecompileHalt::OutOfGas => Self::OutOfGas,
        }
    }
}

/// Apply native call gas and outcome to the enclosing EVM2 frame.
pub trait IntoEvmPrecompileResult {
    /// Charges the call, preserving revert data and exceptional halts.
    fn into_evm(self, gas: &mut GasTracker) -> EvmResult;
}
impl IntoEvmPrecompileResult for PrecompileResult {
    fn into_evm(self, gas: &mut GasTracker) -> EvmResult {
        let output = self.map_err(|PrecompileError::Fatal(reason)| {
            Error::fatal(BasePrecompileError::Fatal(reason))
        })?;
        gas.spend(output.gas_used).map_err(|_| EvmPrecompileHalt::OutOfGas)?;
        match output.status {
            PrecompileStatus::Success => {
                gas.record_refund(output.gas_refunded);
                gas.add_state_gas_spent(output.state_gas_used);
                gas.add_state_gas_spilled(output.state_gas_spilled);
                Ok(Output::new(output.bytes))
            }
            PrecompileStatus::Revert => Err(Error::Revert(output.bytes)),
            PrecompileStatus::Halt(reason) => Err(Error::Halt(reason.into())),
        }
    }
}
#[cfg(test)]
mod tests {
    use alloy_primitives::{Bytes, KECCAK256_EMPTY, U256, address};

    use super::*;
    use crate::PrecompileOutput;
    #[test]
    fn output_preserves_gas_and_status() {
        let mut gas = GasTracker::new(1000);
        let mut out = PrecompileOutput::new(500, Bytes::new(), 0);
        out.gas_refunded = 200;
        Ok(out).into_evm(&mut gas).unwrap();
        assert_eq!(gas.remaining(), 500);
        assert_eq!(gas.refunded(), 200);
        assert!(matches!(
            Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, 0)).into_evm(&mut gas),
            Err(Error::Halt(EvmPrecompileHalt::OutOfGas))
        ));
    }
    #[test]
    fn account_info_reads_match_evm2() {
        let evm2 = EvmAccountInfo {
            balance: U256::from(42u64),
            nonce: 7,
            code_hash: KECCAK256_EMPTY,
            code: None,
            ..EvmAccountInfo::default()
        };
        let base = AccountInfo::from(&evm2);
        assert_eq!(base.balance, U256::from(42u64));
        assert_eq!(base.nonce, 7);
        assert!(base.is_empty_code_hash());
    }

    #[test]
    fn bytecode_round_trip_preserves_code_and_hash() {
        let delegate = address!("0x00000000000000000000000000000000000000dd");
        for evm2 in [
            EvmBytecode::default(),
            EvmBytecode::new_legacy(Bytes::from_static(&[0xef])),
            EvmBytecode::new_raw(Bytes::from_static(&[0x60, 0x00])),
            EvmBytecode::new_eip7702(delegate),
        ] {
            let base = Bytecode::from(&evm2);
            assert_eq!(base.original_bytes(), evm2.original_bytes());
            assert_eq!(base.hash_slow(), evm2.hash_slow());
            assert_eq!(base.len(), evm2.len());

            let back = EvmBytecode::from(base);
            assert_eq!(back.original_bytes(), evm2.original_bytes());
            assert_eq!(back.kind(), evm2.kind());
        }
    }
}
