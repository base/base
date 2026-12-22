//! Synthetic deposits submitted through `dev_impersonateTransaction`.

use std::{
    collections::{HashSet, VecDeque, hash_map::RandomState},
    hash::BuildHasher,
    sync::{Arc, Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use alloy_consensus::Sealed;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use base_common_consensus::TxDeposit;
use base_common_genesis::BaseUpgrade;
use jsonrpsee_reth::{
    RpcModule,
    types::{
        ErrorObjectOwned,
        error::{CALL_EXECUTION_FAILED_CODE, INVALID_PARAMS_CODE},
    },
};
use serde::Deserialize;

/// Parameters of `dev_impersonateTransaction`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImpersonationRequest {
    /// Account the deposit executes as. No key or signature is needed.
    pub from: Address,
    /// Call target; omit it to create a contract.
    #[serde(default)]
    pub to: Option<Address>,
    /// Calldata, or init code when `to` is omitted.
    #[serde(default)]
    pub input: Bytes,
    /// Wei transferred from `from` to `to`.
    #[serde(default)]
    pub value: U256,
    /// Gas limit of the deposit.
    #[serde(with = "alloy_serde::quantity")]
    pub gas: u64,
    /// Wei minted to `from` before execution.
    #[serde(default, with = "alloy_serde::quantity")]
    pub mint: u128,
}

/// Bounded queue of impersonation deposits shared by the RPC endpoint and the standalone
/// attributes builder.
///
/// Every request gets a source hash from per-process entropy and a request counter, so identical
/// requests are distinct transactions and a request keeps its hash when a build is retried. A
/// request leaves the queue only when an acknowledged canonical payload contains it. Pending
/// requests live only in memory.
#[derive(Debug, Clone)]
pub struct StandaloneImpersonationQueue {
    entropy: B256,
    state: Arc<Mutex<StandaloneImpersonationState>>,
}

/// State shared by every clone of a [`StandaloneImpersonationQueue`].
#[derive(Debug, Default)]
pub struct StandaloneImpersonationState {
    /// Largest request gas limit and the Base upgrade used to validate requests; unset until the
    /// sequencer starts.
    pub limits: Option<(u64, BaseUpgrade)>,
    /// Number of accepted requests, which numbers source hashes.
    pub accepted: u64,
    /// Accepted deposits not yet acknowledged in a canonical payload, oldest first.
    pub pending: VecDeque<Sealed<TxDeposit>>,
}

impl Default for StandaloneImpersonationQueue {
    fn default() -> Self {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let random = RandomState::new().hash_one(time);
        Self {
            entropy: keccak256([time.to_be_bytes(), u128::from(random).to_be_bytes()].concat()),
            state: Default::default(),
        }
    }
}

impl StandaloneImpersonationQueue {
    /// JSON-RPC method name.
    pub const METHOD: &str = "dev_impersonateTransaction";
    /// Maximum number of pending requests.
    pub const MAX_PENDING: usize = 256;
    /// Maximum calldata length of a call request.
    pub const MAX_INPUT_BYTES: usize = 128 * 1024;
    /// Maximum initcode length of a contract creation request (EIP-3860: `2 * MAX_CODE_SIZE`).
    pub const MAX_INITCODE_SIZE: usize = 2 * 24_576;

    /// Starts accepting requests with gas limits up to `max_gas`, validated under `upgrade`.
    pub fn activate(&self, max_gas: u64, upgrade: BaseUpgrade) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).limits = Some((max_gas, upgrade));
    }

    /// Validates and queues a request, returning its deposit transaction hash.
    pub fn submit(&self, request: ImpersonationRequest) -> Result<B256, ImpersonationError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (max_gas, upgrade) = state.limits.ok_or(ImpersonationError::NotReady)?;
        if request.gas > max_gas {
            return Err(ImpersonationError::GasAboveLimit { gas: request.gas, limit: max_gas });
        }
        let max_input =
            if request.to.is_some() { Self::MAX_INPUT_BYTES } else { Self::MAX_INITCODE_SIZE };
        if request.input.len() > max_input {
            return Err(ImpersonationError::InputTooLarge {
                len: request.input.len(),
                limit: max_input,
            });
        }
        let to = request.to.map_or(TxKind::Create, TxKind::Call);
        Self::validate_gas(request.input.as_ref(), to.is_create(), request.gas, upgrade)?;
        if state.pending.len() >= Self::MAX_PENDING {
            return Err(ImpersonationError::QueueFull);
        }

        let source_hash =
            keccak256([self.entropy.as_slice(), &state.accepted.to_be_bytes()].concat());
        state.accepted += 1;
        let deposit = Sealed::new(TxDeposit {
            source_hash,
            from: request.from,
            to,
            mint: request.mint,
            value: request.value,
            gas_limit: request.gas,
            is_system_transaction: false,
            input: request.input,
        });
        let hash = deposit.hash();
        state.pending.push_back(deposit);
        Ok(hash)
    }

    /// Returns the oldest pending deposits, in order, whose gas limits fit within `gas`.
    pub fn select(&self, mut gas: u64) -> Vec<Bytes> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .iter()
            .map_while(|deposit| {
                gas = gas.checked_sub(deposit.gas_limit)?;
                Some(deposit.encoded_2718().into())
            })
            .collect()
    }

    /// Removes pending deposits contained in an acknowledged canonical payload.
    pub fn retire(&self, transactions: &[Bytes]) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.pending.is_empty() {
            let included: HashSet<_> = transactions.iter().map(keccak256).collect();
            state.pending.retain(|deposit| !included.contains(&deposit.hash()));
        }
    }

    /// Returns an RPC module serving [`Self::METHOD`] from this queue.
    pub fn into_rpc(self) -> RpcModule<Self> {
        let mut module = RpcModule::new(self);
        module
            .register_method(Self::METHOD, |params, queue| {
                queue.submit(params.one()?).map_err(|error| {
                    let code = match error {
                        ImpersonationError::NotReady | ImpersonationError::QueueFull => {
                            CALL_EXECUTION_FAILED_CODE
                        }
                        _ => INVALID_PARAMS_CODE,
                    };
                    ErrorObjectOwned::owned(code, error.to_string(), None::<()>)
                })
            })
            .expect("method is registered once");
        module
    }

    /// Validates intrinsic and EIP-7623 floor gas for a deposit impersonation transaction.
    ///
    /// Impersonation requests carry no access list or EIP-7702 authorization list, and all Base
    /// upgrades run on Merge or later (Istanbul calldata cost + EIP-3860 from Canyon/Shanghai +
    /// EIP-7623 floor gas from Isthmus/Prague).
    pub fn validate_gas(
        input: &[u8],
        is_create: bool,
        gas_limit: u64,
        upgrade: BaseUpgrade,
    ) -> Result<(), ImpersonationError> {
        const TX_BASE_GAS: u64 = 21_000;
        const TX_CREATE_GAS: u64 = 32_000;
        const CALLDATA_TOKEN_COST: u64 = 4;
        const CALLDATA_FLOOR_TOKEN_COST: u64 = 10;
        const INITCODE_WORD_COST: u64 = 2;

        let zero_bytes = input.iter().filter(|&&b| b == 0).count() as u64;
        let non_zero_bytes = (input.len() as u64).saturating_sub(zero_bytes);
        let tokens = zero_bytes.saturating_add(non_zero_bytes.saturating_mul(4));

        let mut initial_gas =
            TX_BASE_GAS.saturating_add(tokens.saturating_mul(CALLDATA_TOKEN_COST));
        if is_create {
            initial_gas = initial_gas.saturating_add(TX_CREATE_GAS);
            if !matches!(upgrade, BaseUpgrade::Bedrock | BaseUpgrade::Regolith) {
                let initcode_words = (input.len() as u64).div_ceil(32);
                initial_gas =
                    initial_gas.saturating_add(initcode_words.saturating_mul(INITCODE_WORD_COST));
            }
        }
        if initial_gas > gas_limit {
            return Err(ImpersonationError::InitialGasTooLow { gas_limit, initial_gas });
        }
        if !matches!(
            upgrade,
            BaseUpgrade::Bedrock
                | BaseUpgrade::Regolith
                | BaseUpgrade::Canyon
                | BaseUpgrade::Delta
                | BaseUpgrade::Ecotone
                | BaseUpgrade::Fjord
                | BaseUpgrade::Granite
                | BaseUpgrade::Holocene
                | BaseUpgrade::PectraBlobSchedule
        ) {
            let gas_floor =
                TX_BASE_GAS.saturating_add(tokens.saturating_mul(CALLDATA_FLOOR_TOKEN_COST));
            if gas_floor > gas_limit {
                return Err(ImpersonationError::FloorGasTooLow { gas_limit, gas_floor });
            }
        }
        Ok(())
    }
}

/// Reason a `dev_impersonateTransaction` request was not queued.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImpersonationError {
    /// The sequencer has not started; retry later.
    #[error("development chain is not sequencing yet")]
    NotReady,
    /// Too many requests are pending; retry after some are included.
    #[error("impersonation queue is full")]
    QueueFull,
    /// The gas limit cannot fit in a block beside the system deposits.
    #[error("gas {gas} exceeds the per-request limit {limit}")]
    GasAboveLimit {
        /// Requested gas limit.
        gas: u64,
        /// Largest accepted gas limit.
        limit: u64,
    },
    /// The input is too long.
    #[error("input of {len} bytes exceeds the {limit}-byte limit")]
    InputTooLarge {
        /// Input length.
        len: usize,
        /// Largest accepted input length.
        limit: usize,
    },
    /// The gas limit is below the intrinsic transaction gas cost.
    #[error("gas limit {gas_limit} is less than initial gas {initial_gas}")]
    InitialGasTooLow {
        /// Requested gas limit.
        gas_limit: u64,
        /// Minimum intrinsic gas required.
        initial_gas: u64,
    },
    /// The gas limit is below the EIP-7623 calldata floor gas cost.
    #[error("gas limit {gas_limit} is less than calldata floor gas {gas_floor}")]
    FloorGasTooLow {
        /// Requested gas limit.
        gas_limit: u64,
        /// Minimum EIP-7623 calldata floor gas required.
        gas_floor: u64,
    },
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, Bytes, TxKind, U256, keccak256};
    use base_common_genesis::BaseUpgrade;
    use evm2::{SpecId, Version, ethereum::intrinsic_and_floor_gas};

    use super::{ImpersonationError, ImpersonationRequest, StandaloneImpersonationQueue};

    #[test]
    fn selects_oldest_requests_that_fit_until_retired() {
        let queue = StandaloneImpersonationQueue::default();
        let request = ImpersonationRequest {
            from: Address::repeat_byte(1),
            to: Some(Address::repeat_byte(2)),
            input: Bytes::new(),
            value: U256::ZERO,
            gas: 30_000,
            mint: 0,
        };
        assert_eq!(queue.submit(request.clone()), Err(ImpersonationError::NotReady));
        queue.activate(30_000, BaseUpgrade::Denim);
        let first = queue.submit(request.clone()).unwrap();
        let second = queue.submit(request.clone()).unwrap();
        queue.submit(ImpersonationRequest { gas: 21_000, ..request.clone() }).unwrap();
        assert_ne!(first, second);

        // A later request that fits does not overtake an earlier one that does not.
        let selected = queue.select(51_000);
        assert_eq!(selected.iter().map(keccak256).collect::<Vec<_>>(), [first]);
        assert_eq!(queue.select(51_000), selected);

        queue.retire(&selected);
        let remaining = queue.select(u64::MAX);
        assert_eq!(remaining.len(), 2);
        assert_eq!(keccak256(&remaining[0]), second);

        for _ in 2..StandaloneImpersonationQueue::MAX_PENDING {
            queue.submit(request.clone()).unwrap();
        }
        assert_eq!(queue.submit(request.clone()), Err(ImpersonationError::QueueFull));
        queue.retire(&remaining[..1]);
        queue.submit(request).unwrap();
    }

    #[test]
    fn impersonation_gas_matches_evm2_across_specs() {
        for upgrade in BaseUpgrade::EXECUTION_VARIANTS {
            let spec = match upgrade {
                BaseUpgrade::Bedrock | BaseUpgrade::Regolith => SpecId::MERGE,
                BaseUpgrade::Canyon | BaseUpgrade::Delta => SpecId::SHANGHAI,
                BaseUpgrade::Ecotone
                | BaseUpgrade::Fjord
                | BaseUpgrade::Granite
                | BaseUpgrade::Holocene
                | BaseUpgrade::PectraBlobSchedule => SpecId::CANCUN,
                BaseUpgrade::Isthmus | BaseUpgrade::Jovian => SpecId::PRAGUE,
                _ => SpecId::OSAKA,
            };
            for is_create in [false, true] {
                for input in [&[][..], &[0u8; 64][..], &[1u8; 65][..], &[0, 1, 2, 0, 3][..]] {
                    let (initial_gas, floor_gas) = intrinsic_and_floor_gas(
                        Version::base(spec),
                        Address::ZERO,
                        if is_create { TxKind::Create } else { TxKind::Call(Address::ZERO) },
                        &Bytes::copy_from_slice(input),
                        0,
                        0,
                        U256::ZERO,
                    );
                    let probes = [
                        0,
                        initial_gas.saturating_sub(1),
                        initial_gas,
                        initial_gas + 1,
                        floor_gas.saturating_sub(1),
                        floor_gas,
                        floor_gas + 1,
                    ];
                    for gas_limit in probes {
                        let evm2_ok = gas_limit >= initial_gas.max(floor_gas);
                        let local_ok = StandaloneImpersonationQueue::validate_gas(
                            input, is_create, gas_limit, upgrade,
                        )
                        .is_ok();
                        assert_eq!(
                            local_ok,
                            evm2_ok,
                            "mismatch for {upgrade:?} create={is_create} len={} gas={gas_limit}",
                            input.len()
                        );
                    }
                }
            }
        }
    }
}
