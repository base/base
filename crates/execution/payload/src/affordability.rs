//! Build-time checks that a pool transaction's sender can cover its costs.

use alloy_primitives::U256;
use base_common_evm::{BaseSpecId, L1BlockInfo};
use base_execution_txpool::BasePooledTx;
use revm::Database;
use tracing::warn;

/// Checks sender solvency with the current L1 fee parameters.
#[derive(Debug, Clone)]
pub struct SenderAffordability {
    l1_block_info: L1BlockInfo,
    spec: BaseSpecId,
}

impl SenderAffordability {
    /// Creates a check with `l1_block_info` under `spec`.
    pub const fn new(l1_block_info: L1BlockInfo, spec: BaseSpecId) -> Self {
        Self { l1_block_info, spec }
    }

    /// Creates a check from the L1 block info in `db` for `block_number`.
    ///
    /// Must run after the block's L1 attributes deposit has executed. A failed
    /// read prices the L1 and operator fees at zero, so a transient DB error
    /// does not drop otherwise-valid candidates.
    pub fn load<DB: Database>(db: &mut DB, block_number: u64, spec: BaseSpecId) -> Self {
        let l1_block_info = L1BlockInfo::try_fetch(db, U256::from(block_number), spec)
            .unwrap_or_else(|error| {
                warn!(
                    target: "payload_builder",
                    error = %error,
                    "failed to load L1 block info for sender affordability"
                );
                L1BlockInfo::default()
            });
        Self::new(l1_block_info, spec)
    }

    /// Returns `true` when the sender of a transaction cannot pass the
    /// balance check execution runs before any code: the L1 data and operator
    /// fees, then the gas limit at the fee cap plus the value.
    ///
    /// The sender's balance can change after admission, for example when a
    /// delegated account is called by someone else, so this reads the block's
    /// current state. The L1 fee reuses the pooled transaction's cached
    /// `FastLZ` size. Unloaded L1 block info (see [`Self::load`]), a failed
    /// account read, or a nonce other than the account's next one is left to
    /// execution, which reports those before a lack of funds.
    pub fn insolvent_sender<T, DB>(&mut self, tx: &T, db: &mut DB) -> bool
    where
        T: BasePooledTx,
        DB: Database,
    {
        if self.l1_block_info.l2_block.is_none() {
            return false;
        }
        let Ok(account) = db.basic(tx.sender()) else {
            return false;
        };
        let account = account.unwrap_or_default();
        if account.nonce != tx.nonce() {
            return false;
        }
        let encoded = tx.encoded_2718();
        self.l1_block_info.clear_tx_l1_cost();
        // Fill the L1 cost cache from the pooled `FastLZ` size, as `tx_cost_with_tx` does for
        // execution, so `tx_cost` charges the same L1 and operator fees without recompressing.
        self.l1_block_info.calculate_tx_l1_cost_with_fastlz_size(
            &encoded,
            Some(tx.fastlz_size()),
            self.spec,
        );
        let additional_cost =
            self.l1_block_info.tx_cost(&encoded, U256::from(tx.gas_limit()), self.spec);
        // Execution's order: the L1 and operator fees come off first, then gas at the
        // fee cap plus value, where an overflow is its own error, not a lack of funds.
        let Some(balance) = account.balance.checked_sub(additional_cost) else {
            return true;
        };
        u128::from(tx.gas_limit())
            .checked_mul(tx.max_fee_per_gas())
            .and_then(|gas_cost| U256::from(gas_cost).checked_add(tx.value()))
            .is_some_and(|max_spend| balance < max_spend)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::Recovered};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::BaseTxEnvelope;
    use base_common_evm::{BaseSpecId, L1BlockInfo};
    use base_execution_txpool::BasePooledTransaction;
    use revm::{
        Database,
        database::InMemoryDB,
        database_interface::DBErrorMarker,
        primitives::KECCAK_EMPTY,
        state::{AccountInfo, Bytecode},
    };

    use super::SenderAffordability;

    const SENDER: Address = Address::repeat_byte(0x11);
    const RECIPIENT: Address = Address::repeat_byte(0x22);

    #[derive(Debug, thiserror::Error)]
    #[error("test database read failed")]
    struct ReadError;

    impl DBErrorMarker for ReadError {}

    #[derive(Debug, Default)]
    struct FailingDatabase;

    impl Database for FailingDatabase {
        type Error = ReadError;

        fn basic(&mut self, _address: Address) -> Result<Option<AccountInfo>, Self::Error> {
            Err(ReadError)
        }

        fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
            Err(ReadError)
        }

        fn storage(&mut self, _address: Address, _index: U256) -> Result<U256, Self::Error> {
            Err(ReadError)
        }

        fn block_hash(&mut self, _number: u64) -> Result<B256, Self::Error> {
            Err(ReadError)
        }
    }

    fn without_l1_fees() -> SenderAffordability {
        SenderAffordability::new(
            L1BlockInfo { l2_block: Some(U256::ONE), ..Default::default() },
            BaseSpecId::new(BaseUpgrade::Isthmus),
        )
    }

    /// Non-zero L1 data and operator fee parameters.
    fn l1_block_info_with_fees() -> L1BlockInfo {
        L1BlockInfo {
            l1_base_fee: U256::from(1_000_000_000u64),
            l1_base_fee_scalar: U256::from(1_000_000u64),
            l1_blob_base_fee: Some(U256::from(1u64)),
            l1_blob_base_fee_scalar: Some(U256::from(1u64)),
            operator_fee_scalar: Some(U256::from(1_000_000u64)),
            operator_fee_constant: Some(U256::from(500u64)),
            l2_block: Some(U256::ONE),
            ..Default::default()
        }
    }

    /// An EIP-1559 transfer from [`SENDER`] with `calldata_len` non-zero bytes
    /// of calldata, so the L1 data fee is a large part of its cost.
    fn standard_transfer(nonce: u64, calldata_len: usize) -> BasePooledTransaction {
        standard_transfer_with_fee(nonce, calldata_len, 300_000_000)
    }

    fn standard_transfer_with_fee(
        nonce: u64,
        calldata_len: usize,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 5_000_000,
                max_fee_per_gas,
                max_priority_fee_per_gas: 5_000_000,
                to: TxKind::Call(RECIPIENT),
                value: U256::from(7u64),
                input: Bytes::from(vec![0xab; calldata_len]),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, SENDER), encoded_len)
    }

    /// Gas at the fee cap plus value for [`standard_transfer`].
    const STANDARD_MAX_SPEND: u128 = 5_000_000 * 300_000_000 + 7;

    fn set_sender(db: &mut InMemoryDB, balance: U256, nonce: u64, code: Option<Bytecode>) {
        let code_hash = code.as_ref().map_or(KECCAK_EMPTY, Bytecode::hash_slow);
        db.insert_account_info(
            SENDER,
            AccountInfo { balance, nonce, code_hash, code, ..Default::default() },
        );
    }

    /// A delegated sender's balance can be moved after admission. The check
    /// must flag it exactly when execution's balance check would fail: below
    /// gas at the fee cap plus value plus the L1 and operator fees.
    #[test]
    fn standard_sender_must_cover_max_cost_plus_l1_fees() {
        let spec = BaseSpecId::new(BaseUpgrade::Isthmus);
        let tx = standard_transfer(1, 4_096);
        let l1_fees =
            l1_block_info_with_fees().tx_cost(tx.encoded_2718(), U256::from(5_000_000u64), spec);
        assert!(!l1_fees.is_zero(), "fixture must charge L1 fees");
        let required = U256::from(STANDARD_MAX_SPEND) + l1_fees;
        let mut affordability = SenderAffordability::new(l1_block_info_with_fees(), spec);
        let delegation = Some(Bytecode::new_eip7702(Address::repeat_byte(0x33)));
        let mut db = InMemoryDB::default();

        set_sender(&mut db, required, 1, delegation.clone());
        assert!(!affordability.insolvent_sender(&tx, &mut db));
        set_sender(&mut db, required - U256::from(1u64), 1, delegation.clone());
        assert!(affordability.insolvent_sender(&tx, &mut db));
        set_sender(&mut db, U256::from(STANDARD_MAX_SPEND), 1, delegation);
        assert!(
            affordability.insolvent_sender(&tx, &mut db),
            "gas and value alone leave nothing for the L1 fees"
        );
        assert!(
            !affordability.insolvent_sender(&standard_transfer(0, 4_096), &mut db),
            "an already-used nonce is left to execution"
        );
        assert!(
            !affordability.insolvent_sender(&standard_transfer(2, 4_096), &mut db),
            "a nonce gap is left to execution, which rejects it on the nonce first"
        );
        assert!(!affordability.insolvent_sender(&tx, &mut FailingDatabase));
    }

    /// When the block's L1 fee parameters fail to load, execution fails on the
    /// same read, so the check must not flag the sender on zero-priced fees.
    #[test]
    fn standard_check_leaves_unloaded_l1_block_info_to_execution() {
        let mut affordability = SenderAffordability::load(
            &mut FailingDatabase,
            1,
            BaseSpecId::new(BaseUpgrade::Isthmus),
        );
        let mut db = InMemoryDB::default();
        assert!(!affordability.insolvent_sender(&standard_transfer(0, 0), &mut db));
        assert!(
            without_l1_fees().insolvent_sender(&standard_transfer(0, 0), &mut db),
            "the same unfunded sender is flagged once L1 block info is loaded"
        );
    }

    /// Execution reports a gas cost that overflows `u128` as an overflow, not
    /// a lack of funds, so the check leaves it to execution.
    #[test]
    fn standard_check_leaves_overflowing_gas_cost_to_execution() {
        let mut db = InMemoryDB::default();
        let mut affordability = without_l1_fees();
        let largest = u128::MAX / 5_000_000;
        assert!(
            affordability.insolvent_sender(&standard_transfer_with_fee(0, 0, largest), &mut db)
        );
        assert!(
            !affordability
                .insolvent_sender(&standard_transfer_with_fee(0, 0, largest + 1), &mut db)
        );
    }

    /// Before Isthmus execution charges no operator fee, so the check must not
    /// require one even when the operator fee parameters are set.
    #[test]
    fn standard_check_charges_no_operator_fee_before_isthmus() {
        let spec = BaseSpecId::new(BaseUpgrade::Holocene);
        let tx = standard_transfer(0, 4_096);
        let l1_fee = l1_block_info_with_fees().calculate_tx_l1_cost(tx.encoded_2718(), spec);
        assert!(!l1_fee.is_zero(), "fixture must charge an L1 fee");
        let required = U256::from(STANDARD_MAX_SPEND) + l1_fee;
        let mut affordability = SenderAffordability::new(l1_block_info_with_fees(), spec);
        let mut db = InMemoryDB::default();

        set_sender(&mut db, required, 0, None);
        assert!(!affordability.insolvent_sender(&tx, &mut db));
        set_sender(&mut db, required - U256::from(1u64), 0, None);
        assert!(affordability.insolvent_sender(&tx, &mut db));
    }
}
