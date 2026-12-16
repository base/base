//! `BaseTime` metadata deposit transaction encoding.

use alloc::vec::Vec;

use alloy_consensus::Transaction;
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{
    Address, B256, Bytes, Sealable, Sealed, TxKind, U256, address, b256, hex, uint,
};
use base_common_genesis::{DenimTimestampSchedule, RollupConfig};

use crate::{
    BaseTimeDepositSource, BaseTransaction, DEPOSIT_TX_TYPE_ID, DepositSourceDomain, Predeploys,
    REGOLITH_SYSTEM_TX_GAS, SystemAddresses, TxDeposit,
};

/// `BaseTime` predeploy artifacts, storage layout, selectors, and decoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BaseTimePredeploy;

impl BaseTimePredeploy {
    /// The code-namespace address used by the canonical `BaseTime` proxy.
    pub const IMPLEMENTATION_ADDRESS: Address =
        address!("0xc0D3C0d3C0d3C0D3c0d3C0d3c0D3C0d3c0d30030");

    /// The expected hash of the canonical `BaseTime` runtime bytecode.
    pub const IMPLEMENTATION_CODE_HASH: B256 =
        b256!("0x9c4c8a497a69d0b8f2ba67be0bee7a1373186055978c3be6ec3068e0ec27f32a");

    /// The expected hash of the canonical predeploy proxy runtime bytecode.
    pub const PROXY_CODE_HASH: B256 =
        b256!("0xfa8c9db6c6cab7108dea276f4cd09d575674eb0852c0fa3187e59e98ef977998");

    /// The EIP-1967 proxy implementation slot.
    pub const IMPLEMENTATION_SLOT: U256 =
        uint!(0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc_U256);

    /// The EIP-1967 proxy admin slot.
    pub const ADMIN_SLOT: U256 =
        uint!(0xb53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103_U256);

    /// The selector of `setTimestampMillisPart(uint16)`.
    pub const SET_TIMESTAMP_MILLIS_PART_SELECTOR: [u8; 4] = hex!("86bdf394");

    /// The selector of `timestampMillisPart()`.
    pub const TIMESTAMP_MILLIS_PART_SELECTOR: [u8; 4] = hex!("7b2fea99");

    /// The selector of `timestampMs()`.
    pub const TIMESTAMP_MS_SELECTOR: [u8; 4] = hex!("5745a677");

    /// The slot that stores the `timestamp_millis_part` value.
    pub const TIMESTAMP_MILLIS_PART_SLOT: U256 = uint!(0_U256);

    /// Byte offset within the 32-byte storage slot of the packed `uint16` value.
    pub const TIMESTAMP_MILLIS_PART_OFFSET: usize = 30;

    /// Returns the canonical `BaseTime` runtime bytecode from `base/contracts` commit `4848ec70`.
    pub fn implementation_bytecode() -> Bytes {
        hex::decode(include_str!("bytecode/base-time.hex").trim())
            .expect("BaseTime runtime artifact must be valid hex")
            .into()
    }

    /// Returns the canonical predeploy proxy runtime from `base/contracts` commit `4848ec70`.
    pub fn proxy_bytecode() -> Bytes {
        hex::decode(include_str!("bytecode/proxy.hex").trim())
            .expect("proxy runtime artifact must be valid hex")
            .into()
    }

    /// Decodes the packed low `uint16` millisecond component from a storage word.
    pub const fn decode_timestamp_millis_part(value: U256) -> u16 {
        let slot = value.to_be_bytes::<32>();
        u16::from_be_bytes([
            slot[Self::TIMESTAMP_MILLIS_PART_OFFSET],
            slot[Self::TIMESTAMP_MILLIS_PART_OFFSET + 1],
        ])
    }
}

/// Versioned calldata for the `BaseTime` metadata deposit.
///
/// # Execution ordering
///
/// From Denim onward, this deposit occupies `tx[1]`, immediately after the
/// L1-info deposit and before user deposits and sequencer transactions.
/// Its execution makes the current block's millisecond component available
/// to subsequent transactions.
///
/// `BaseTime` is not guaranteed to reflect the current block during `tx[0]`.
/// Before this update, `timestampMs()` combines the current block's seconds
/// with the previous stored millisecond component. For consecutive 200ms
/// blocks, this is 200ms behind within a second and 800ms ahead at rollover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BaseTimeUpdateTx {
    /// The sub-second millisecond component for the block timestamp.
    timestamp_millis_part: u16,
}

impl BaseTimeUpdateTx {
    /// Milliseconds between consecutive `BaseTime` slots.
    pub const BLOCK_INTERVAL_MILLIS: u16 = {
        assert!(RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS <= 65_535);
        RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS as u16
    };

    /// The selector for `setTimestampMillisPart(uint16)`.
    pub const SELECTOR: [u8; 4] = [0x86, 0xbd, 0xf3, 0x94];

    /// The ABI calldata length.
    pub const CALLDATA_LEN: usize = 4 + 32;

    /// Returns whether a millisecond component is aligned to a `BaseTime` slot.
    pub const fn is_valid_timestamp_millis_part(timestamp_millis_part: u16) -> bool {
        timestamp_millis_part < 1_000
            && timestamp_millis_part.is_multiple_of(Self::BLOCK_INTERVAL_MILLIS)
    }

    /// Creates a new [`BaseTimeUpdateTx`].
    pub const fn new(timestamp_millis_part: u16) -> Result<Self, BaseTimeUpdateError> {
        if !Self::is_valid_timestamp_millis_part(timestamp_millis_part) {
            return Err(BaseTimeUpdateError::InvalidTimestampMillisPart(timestamp_millis_part));
        }

        Ok(Self { timestamp_millis_part })
    }

    /// Returns the validated sub-second millisecond component for the block timestamp.
    pub const fn timestamp_millis_part(&self) -> u16 {
        self.timestamp_millis_part
    }

    /// Encodes the transaction calldata using standard ABI encoding.
    pub fn encode_calldata(&self) -> Bytes {
        let mut calldata = Vec::with_capacity(Self::CALLDATA_LEN);
        calldata.extend_from_slice(&Self::SELECTOR);
        calldata.extend_from_slice(&[0; 30]);
        calldata.extend_from_slice(&self.timestamp_millis_part.to_be_bytes());
        calldata.into()
    }

    /// Decodes a [`BaseTimeUpdateTx`] from standard ABI calldata.
    pub fn decode_calldata(calldata: &[u8]) -> Result<Self, BaseTimeUpdateDecodeError> {
        if calldata.len() < 4 {
            return Err(BaseTimeUpdateDecodeError::MissingSelector);
        }
        if calldata[..4] != Self::SELECTOR {
            return Err(BaseTimeUpdateDecodeError::InvalidSelector);
        }
        if calldata.len() != Self::CALLDATA_LEN {
            return Err(BaseTimeUpdateDecodeError::InvalidLength(
                Self::CALLDATA_LEN,
                calldata.len(),
            ));
        }
        if calldata[4..34].iter().any(|byte| *byte != 0) {
            return Err(BaseTimeUpdateDecodeError::NonZeroPadding);
        }

        let timestamp_millis_part = u16::from_be_bytes([calldata[34], calldata[35]]);
        Self::new(timestamp_millis_part)
            .map_err(BaseTimeUpdateDecodeError::InvalidTimestampMillisPart)
    }

    /// Extracts and validates the `BaseTime` metadata deposit at `tx[1]`.
    pub fn extract_from_transactions<T: BaseTransaction>(
        transactions: &[T],
        block_number: u64,
    ) -> Result<Self, BaseTimeMetadataError> {
        let transaction = transactions.get(1).ok_or(BaseTimeMetadataError::Missing)?;
        let deposit = transaction.as_deposit().ok_or(BaseTimeMetadataError::NotDeposit)?;
        let base_time = Self::validate_deposit(deposit, block_number)?;

        Ok(base_time)
    }

    /// Extracts the block timestamp in milliseconds from its transactions and header fields.
    pub fn extract_timestamp_ms<T: BaseTransaction>(
        transactions: &[T],
        block_number: u64,
        timestamp: u64,
    ) -> Result<u64, BaseTimeMetadataError> {
        let base_time = Self::extract_from_transactions(transactions, block_number)?;
        Ok(timestamp.wrapping_mul(1_000).wrapping_add(u64::from(base_time.timestamp_millis_part())))
    }

    /// Decodes a block's timestamp in milliseconds from the `BaseTime` update
    /// calldata at `tx[1]`, for callers that hold only generic transactions.
    ///
    /// Unlike [`Self::extract_timestamp_ms`], this does not check that `tx[1]` is
    /// the system deposit, so only pass blocks consensus has already accepted as
    /// Denim blocks. Returns `None` when `tx[1]` is not a `BaseTime` update.
    pub fn decode_timestamp_ms<T: Transaction>(transactions: &[T], timestamp: u64) -> Option<u64> {
        let update = Self::decode_calldata(transactions.get(1)?.input()).ok()?;
        Some(
            timestamp
                .saturating_mul(1_000)
                .saturating_add(u64::from(update.timestamp_millis_part())),
        )
    }

    /// Validates a Denim block's timestamp against the absolute rollup schedule.
    pub fn validate_block_timestamp<T: BaseTransaction>(
        rollup_config: &RollupConfig,
        transactions: &[T],
        block_number: u64,
        timestamp: u64,
    ) -> Result<(), BaseTimeScheduleError> {
        let Some(schedule) = rollup_config.denim_timestamp_schedule() else {
            return Ok(());
        };
        Self::validate_timestamp_schedule(&schedule, transactions, block_number, timestamp)
    }

    /// Validates a Denim block's timestamp against a shared timestamp schedule.
    pub fn validate_timestamp_schedule<T: BaseTransaction>(
        schedule: &DenimTimestampSchedule,
        transactions: &[T],
        block_number: u64,
        timestamp: u64,
    ) -> Result<(), BaseTimeScheduleError> {
        Self::validate_timestamp_schedule_with(schedule, block_number, timestamp, || {
            Self::extract_from_transactions(transactions, block_number)
        })
    }

    /// Validates a Denim block's timestamp directly from raw EIP-2718 encoded transactions,
    /// decoding only `tx[1]` instead of every transaction in the block.
    pub fn validate_raw_block_timestamp(
        rollup_config: &RollupConfig,
        raw_transactions: &[Bytes],
        block_number: u64,
        timestamp: u64,
    ) -> Result<(), BaseTimeScheduleError> {
        let Some(schedule) = rollup_config.denim_timestamp_schedule() else {
            return Ok(());
        };
        Self::validate_timestamp_schedule_with(&schedule, block_number, timestamp, || {
            let raw = raw_transactions.get(1).ok_or(BaseTimeMetadataError::Missing)?;
            if raw.first() != Some(&DEPOSIT_TX_TYPE_ID) {
                return Err(BaseTimeMetadataError::NotDeposit);
            }
            let deposit = TxDeposit::decode_2718_exact(raw.as_ref())
                .map_err(|_| BaseTimeMetadataError::NotDeposit)?;
            Self::validate_deposit(&deposit, block_number)
        })
    }

    fn validate_timestamp_schedule_with(
        schedule: &DenimTimestampSchedule,
        block_number: u64,
        timestamp: u64,
        extract_base_time: impl FnOnce() -> Result<Self, BaseTimeMetadataError>,
    ) -> Result<(), BaseTimeScheduleError> {
        if !schedule.is_subsecond_active_at_block(block_number) {
            return Ok(());
        }

        let (expected_timestamp, expected_millis_part) =
            schedule.block_timestamp_parts(block_number);
        if timestamp != expected_timestamp {
            return Err(BaseTimeScheduleError::InvalidTimestamp {
                expected: expected_timestamp,
                actual: timestamp,
            });
        }

        let actual_millis_part = extract_base_time()?.timestamp_millis_part();
        if actual_millis_part != expected_millis_part {
            return Err(BaseTimeScheduleError::InvalidTimestampMillisPart {
                expected: expected_millis_part,
                actual: actual_millis_part,
            });
        }

        Ok(())
    }

    /// Validates and decodes a `BaseTime` metadata deposit.
    pub fn validate_deposit(
        deposit: &TxDeposit,
        block_number: u64,
    ) -> Result<Self, BaseTimeMetadataError> {
        let expected_source_hash =
            DepositSourceDomain::BaseTime(BaseTimeDepositSource { block_number }).source_hash();
        if deposit.source_hash != expected_source_hash {
            return Err(BaseTimeMetadataError::InvalidSourceHash);
        }
        if deposit.from != SystemAddresses::DEPOSITOR_ACCOUNT {
            return Err(BaseTimeMetadataError::InvalidSender);
        }
        if deposit.to != TxKind::Call(Predeploys::BASE_TIME) {
            return Err(BaseTimeMetadataError::InvalidRecipient);
        }
        if deposit.mint != 0 {
            return Err(BaseTimeMetadataError::NonZeroMint);
        }
        if deposit.value != U256::ZERO {
            return Err(BaseTimeMetadataError::NonZeroValue);
        }
        if deposit.gas_limit != REGOLITH_SYSTEM_TX_GAS {
            return Err(BaseTimeMetadataError::InvalidGasLimit);
        }
        if deposit.is_system_transaction {
            return Err(BaseTimeMetadataError::SystemTransaction);
        }

        Self::decode_calldata(&deposit.input).map_err(BaseTimeMetadataError::InvalidCalldata)
    }

    /// Converts this update into a typed deposit transaction for inclusion at `tx[1]`.
    ///
    /// Callers are responsible for activation gating.
    pub fn into_deposit_tx(self, l2_block_number: u64) -> Sealed<TxDeposit> {
        let source =
            DepositSourceDomain::BaseTime(BaseTimeDepositSource { block_number: l2_block_number });

        let deposit_tx = TxDeposit {
            source_hash: source.source_hash(),
            from: SystemAddresses::DEPOSITOR_ACCOUNT,
            to: TxKind::Call(Predeploys::BASE_TIME),
            mint: 0,
            value: U256::ZERO,
            // BaseTime only activates on post-Regolith chains, so this deposit always uses the
            // ordinary-deposit semantics introduced there.
            gas_limit: REGOLITH_SYSTEM_TX_GAS,
            is_system_transaction: false,
            input: self.encode_calldata(),
        };

        deposit_tx.seal_slow()
    }
}

/// An error building a `BaseTime` metadata deposit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BaseTimeUpdateError {
    /// The millis part is not aligned to 200ms slots.
    #[error("invalid BaseTime timestamp millis part: {0}")]
    InvalidTimestampMillisPart(u16),
}

/// An error decoding `BaseTime` metadata calldata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BaseTimeUpdateDecodeError {
    /// The calldata is shorter than the selector.
    #[error("the provided calldata is too short, missing the 4 selector bytes")]
    MissingSelector,
    /// The selector does not match the `BaseTime` setter ABI.
    #[error("invalid BaseTime transaction selector")]
    InvalidSelector,
    /// The calldata length does not match the ABI shape.
    #[error("invalid BaseTime calldata length. Expected {0}, got {1}")]
    InvalidLength(usize, usize),
    /// The ABI padding for the `uint16` argument must be zero.
    #[error("invalid BaseTime calldata padding")]
    NonZeroPadding,
    /// The encoded millis part is not aligned to 200ms slots.
    #[error("invalid BaseTime timestamp millis part: {0}")]
    InvalidTimestampMillisPart(BaseTimeUpdateError),
}

/// An error extracting or validating a `BaseTime` metadata deposit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BaseTimeMetadataError {
    /// The block does not contain a transaction at `tx[1]`.
    #[error("missing BaseTime metadata deposit at tx[1]")]
    Missing,
    /// The transaction at `tx[1]` is not a deposit transaction.
    #[error("BaseTime metadata transaction is not a deposit")]
    NotDeposit,
    /// The deposit source hash does not commit to the block number and `BaseTime` domain.
    #[error("invalid BaseTime metadata source hash")]
    InvalidSourceHash,
    /// The deposit sender is not the protocol depositor.
    #[error("invalid BaseTime metadata sender")]
    InvalidSender,
    /// The deposit does not call the `BaseTime` predeploy.
    #[error("invalid BaseTime metadata recipient")]
    InvalidRecipient,
    /// The deposit mints ETH.
    #[error("BaseTime metadata deposit has non-zero mint")]
    NonZeroMint,
    /// The deposit transfers ETH.
    #[error("BaseTime metadata deposit has non-zero value")]
    NonZeroValue,
    /// The deposit gas limit does not match the protocol constant.
    #[error("invalid BaseTime metadata gas limit")]
    InvalidGasLimit,
    /// The deposit uses pre-Regolith system-transaction semantics.
    #[error("BaseTime metadata deposit is a system transaction")]
    SystemTransaction,
    /// The deposit calldata is not a canonical `BaseTime` setter call.
    #[error("invalid BaseTime metadata calldata: {0}")]
    InvalidCalldata(BaseTimeUpdateDecodeError),
}

/// An error validating a Denim block timestamp against the rollup schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BaseTimeScheduleError {
    /// The whole-second timestamp does not match the scheduled timestamp.
    #[error("invalid L2 block timestamp: expected {expected}, got {actual}")]
    InvalidTimestamp {
        /// The scheduled timestamp.
        expected: u64,
        /// The block's timestamp.
        actual: u64,
    },
    /// The `BaseTime` metadata deposit is invalid.
    #[error(transparent)]
    InvalidMetadata(#[from] BaseTimeMetadataError),
    /// The millisecond component does not match the scheduled timestamp.
    #[error("invalid BaseTime timestamp millis part: expected {expected}, got {actual}")]
    InvalidTimestampMillisPart {
        /// The scheduled millisecond component.
        expected: u16,
        /// The block's millisecond component.
        actual: u16,
    },
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{Sealable, TxLegacy};
    use alloy_primitives::{Address, B256, Signature, TxKind, U256};
    use rstest::rstest;

    use super::{
        BaseTimeMetadataError, BaseTimeScheduleError, BaseTimeUpdateDecodeError,
        BaseTimeUpdateError, BaseTimeUpdateTx,
    };
    use crate::{
        BaseTransactionSigned, BaseTypedTransaction, Predeploys, REGOLITH_SYSTEM_TX_GAS,
        SystemAddresses, TxDeposit, test_utils::denim_rollup_config,
    };

    fn base_time_deposit(block_number: u64, timestamp_millis_part: u16) -> TxDeposit {
        BaseTimeUpdateTx::new(timestamp_millis_part)
            .unwrap()
            .into_deposit_tx(block_number)
            .into_inner()
    }

    fn user_transaction() -> BaseTransactionSigned {
        let tx = TxLegacy {
            chain_id: Some(1),
            nonce: 0,
            gas_price: 1,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            value: U256::ZERO,
            input: Default::default(),
        };
        BaseTransactionSigned::new_unhashed(
            BaseTypedTransaction::Legacy(tx),
            Signature::new(U256::ZERO, U256::ZERO, false),
        )
    }

    #[test]
    fn base_time_update_roundtrips() {
        let base_time = BaseTimeUpdateTx::new(400).unwrap();
        let decoded = BaseTimeUpdateTx::decode_calldata(&base_time.encode_calldata()).unwrap();

        assert_eq!(decoded, base_time);
    }

    #[test]
    fn base_time_update_rejects_invalid_millis_part() {
        assert_eq!(
            BaseTimeUpdateTx::new(100),
            Err(BaseTimeUpdateError::InvalidTimestampMillisPart(100))
        );
    }

    #[test]
    fn validates_timestamp_millis_lattice() {
        for value in [0, 200, 400, 600, 800] {
            assert!(BaseTimeUpdateTx::is_valid_timestamp_millis_part(value));
        }

        for value in [1, 100, 199, 201, 999, 1_000] {
            assert!(!BaseTimeUpdateTx::is_valid_timestamp_millis_part(value));
        }
    }

    #[test]
    fn base_time_update_rejects_non_zero_padding() {
        let mut calldata = BaseTimeUpdateTx::new(200).unwrap().encode_calldata().to_vec();
        calldata[4] = 1;

        assert_eq!(
            BaseTimeUpdateTx::decode_calldata(&calldata),
            Err(BaseTimeUpdateDecodeError::NonZeroPadding)
        );
    }

    #[test]
    fn base_time_update_builds_deposit_tx() {
        let l2_block_number = 9;
        let base_time = BaseTimeUpdateTx::new(600).unwrap();
        let deposit_tx = base_time.into_deposit_tx(l2_block_number);

        assert_eq!(deposit_tx.from, SystemAddresses::DEPOSITOR_ACCOUNT);
        assert_eq!(deposit_tx.to, TxKind::Call(Predeploys::BASE_TIME));
        assert_eq!(deposit_tx.mint, 0);
        assert_eq!(deposit_tx.value, U256::ZERO);
        assert_eq!(deposit_tx.gas_limit, REGOLITH_SYSTEM_TX_GAS);
        assert!(!deposit_tx.is_system_transaction);
        assert_eq!(deposit_tx.input, base_time.encode_calldata());
    }

    #[test]
    fn extracts_valid_base_time_metadata_at_tx_one() {
        let transactions: Vec<BaseTransactionSigned> = vec![
            TxDeposit::default().seal_slow().into(),
            base_time_deposit(9, 600).seal_slow().into(),
        ];

        let base_time = BaseTimeUpdateTx::extract_from_transactions(&transactions, 9).unwrap();

        assert_eq!(base_time.timestamp_millis_part(), 600);
    }

    #[test]
    fn extracts_timestamp_ms() {
        let transactions: Vec<BaseTransactionSigned> = vec![
            TxDeposit::default().seal_slow().into(),
            base_time_deposit(9, 600).seal_slow().into(),
        ];

        assert_eq!(BaseTimeUpdateTx::extract_timestamp_ms(&transactions, 9, 42), Ok(42_600));
    }

    #[test]
    fn decodes_timestamp_ms_from_the_base_time_update_calldata() {
        let denim: Vec<BaseTransactionSigned> = vec![
            TxDeposit::default().seal_slow().into(),
            base_time_deposit(9, 600).seal_slow().into(),
        ];
        let pre_denim: Vec<BaseTransactionSigned> =
            vec![TxDeposit::default().seal_slow().into(), user_transaction()];

        assert_eq!(BaseTimeUpdateTx::decode_timestamp_ms(&denim, 42), Some(42_600));
        assert_eq!(BaseTimeUpdateTx::decode_timestamp_ms(&pre_denim, 42), None);
        assert_eq!(BaseTimeUpdateTx::decode_timestamp_ms(&denim[..1], 42), None);
    }

    #[test]
    fn validates_denim_block_timestamp_against_absolute_schedule() {
        let config = denim_rollup_config();
        let transactions = |block_number, millis_part| -> Vec<BaseTransactionSigned> {
            vec![
                TxDeposit::default().seal_slow().into(),
                base_time_deposit(block_number, millis_part).seal_slow().into(),
            ]
        };

        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(2, 0), 2, 14),
            Ok(())
        );
        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(3, 200), 3, 14),
            Ok(())
        );
        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(7, 0), 7, 15),
            Ok(())
        );
        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(3, 200), 3, 15),
            Err(BaseTimeScheduleError::InvalidTimestamp { expected: 14, actual: 15 })
        );
        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(3, 400), 3, 14),
            Err(BaseTimeScheduleError::InvalidTimestampMillisPart { expected: 200, actual: 400 })
        );
        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp(&config, &transactions(7, 800), 7, 15),
            Err(BaseTimeScheduleError::InvalidTimestampMillisPart { expected: 0, actual: 800 })
        );
    }

    #[test]
    fn skips_schedule_validation_before_denim() {
        let config = denim_rollup_config();

        assert_eq!(
            BaseTimeUpdateTx::validate_block_timestamp::<BaseTransactionSigned>(
                &config,
                &[],
                1,
                u64::MAX,
            ),
            Ok(())
        );
    }

    #[test]
    fn rejects_missing_or_mispositioned_base_time_metadata() {
        let l1_info: BaseTransactionSigned = TxDeposit::default().seal_slow().into();
        assert_eq!(
            BaseTimeUpdateTx::extract_from_transactions(&[l1_info], 9),
            Err(BaseTimeMetadataError::Missing)
        );

        let transactions = vec![
            TxDeposit::default().seal_slow().into(),
            user_transaction(),
            base_time_deposit(9, 600).seal_slow().into(),
        ];
        assert_eq!(
            BaseTimeUpdateTx::extract_from_transactions(&transactions, 9),
            Err(BaseTimeMetadataError::NotDeposit)
        );
    }

    #[rstest]
    #[case::source_hash(
        |d: &mut TxDeposit| d.source_hash = B256::ZERO,
        BaseTimeMetadataError::InvalidSourceHash,
    )]
    #[case::sender(|d: &mut TxDeposit| d.from = Address::ZERO, BaseTimeMetadataError::InvalidSender)]
    #[case::recipient(
        |d: &mut TxDeposit| d.to = TxKind::Call(Address::ZERO),
        BaseTimeMetadataError::InvalidRecipient,
    )]
    #[case::mint(|d: &mut TxDeposit| d.mint = 1, BaseTimeMetadataError::NonZeroMint)]
    #[case::value(
        |d: &mut TxDeposit| d.value = U256::from(1),
        BaseTimeMetadataError::NonZeroValue,
    )]
    #[case::gas_limit(|d: &mut TxDeposit| d.gas_limit -= 1, BaseTimeMetadataError::InvalidGasLimit)]
    #[case::system_transaction(
        |d: &mut TxDeposit| d.is_system_transaction = true,
        BaseTimeMetadataError::SystemTransaction,
    )]
    #[case::selector(
        |d: &mut TxDeposit| {
            let mut input = d.input.to_vec();
            input[0] ^= 0xff;
            d.input = input.into();
        },
        BaseTimeMetadataError::InvalidCalldata(BaseTimeUpdateDecodeError::InvalidSelector),
    )]
    #[case::millis_part(
        |d: &mut TxDeposit| {
            let mut input = d.input.to_vec();
            input[34..].copy_from_slice(&100_u16.to_be_bytes());
            d.input = input.into();
        },
        BaseTimeMetadataError::InvalidCalldata(
            BaseTimeUpdateDecodeError::InvalidTimestampMillisPart(
                BaseTimeUpdateError::InvalidTimestampMillisPart(100)
            )
        ),
    )]
    #[case::truncated_selector(
        |d: &mut TxDeposit| d.input = d.input[..3].to_vec().into(),
        BaseTimeMetadataError::InvalidCalldata(BaseTimeUpdateDecodeError::MissingSelector),
    )]
    #[case::trailing_byte(
        |d: &mut TxDeposit| {
            let mut input = d.input.to_vec();
            input.push(0);
            d.input = input.into();
        },
        BaseTimeMetadataError::InvalidCalldata(BaseTimeUpdateDecodeError::InvalidLength(36, 37)),
    )]
    fn rejects_invalid_base_time_deposit(
        #[case] mutate: fn(&mut TxDeposit),
        #[case] expected: BaseTimeMetadataError,
    ) {
        let mut deposit = base_time_deposit(9, 600);
        mutate(&mut deposit);
        assert_eq!(BaseTimeUpdateTx::validate_deposit(&deposit, 9), Err(expected));
    }

    #[test]
    fn raw_and_decoded_denim_timestamp_validation_match() {
        let rollup_config = base_common_genesis::RollupConfig {
            block_time: 2,
            upgrades: base_common_genesis::UpgradeConfig {
                base: base_common_genesis::BaseUpgradeConfig {
                    denim: Some(2),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let l1_info: BaseTransactionSigned = TxDeposit::default().seal_slow().into();
        let non_deposit: BaseTransactionSigned = alloy_consensus::Signed::new_unchecked(
            alloy_consensus::TxLegacy::default(),
            alloy_primitives::Signature::test_signature(),
            B256::ZERO,
        )
        .into();
        let encode = |txs: &[BaseTransactionSigned]| -> Vec<alloy_primitives::Bytes> {
            txs.iter().map(|tx| alloy_eips::Encodable2718::encoded_2718(tx).into()).collect()
        };

        // Block 1 activates Denim at timestamp 2, millis 0; block 2 is timestamp 2, millis 200.
        let cases: Vec<(u64, u64, Vec<BaseTransactionSigned>, Result<(), BaseTimeScheduleError>)> = vec![
            // Valid Denim block
            (2, 2, vec![l1_info.clone(), base_time_deposit(2, 200).seal_slow().into()], Ok(())),
            // Wrong whole-second timestamp
            (
                2,
                3,
                vec![l1_info.clone(), base_time_deposit(2, 200).seal_slow().into()],
                Err(BaseTimeScheduleError::InvalidTimestamp { expected: 2, actual: 3 }),
            ),
            // Wrong millis part
            (
                2,
                2,
                vec![l1_info.clone(), base_time_deposit(2, 400).seal_slow().into()],
                Err(BaseTimeScheduleError::InvalidTimestampMillisPart {
                    expected: 200,
                    actual: 400,
                }),
            ),
            // Missing tx[1]
            (2, 2, vec![l1_info.clone()], Err(BaseTimeMetadataError::Missing.into())),
            // Non-deposit tx[1]
            (2, 2, vec![l1_info, non_deposit], Err(BaseTimeMetadataError::NotDeposit.into())),
        ];

        for (block_num, ts, txs, expected) in cases {
            let raw = encode(&txs);
            let decoded_res =
                BaseTimeUpdateTx::validate_block_timestamp(&rollup_config, &txs, block_num, ts);
            let raw_res =
                BaseTimeUpdateTx::validate_raw_block_timestamp(&rollup_config, &raw, block_num, ts);
            assert_eq!(decoded_res, expected);
            assert_eq!(raw_res, decoded_res);
        }
    }
}
