//! Build-time checks that a pool transaction's sender, and a declared Base
//! transaction coinbase tip, can be paid.

use alloy_primitives::{Address, U256};
use base_common_chains::{BaseFeature, BaseUpgrade};
use base_common_consensus::Predeploys;
use base_common_evm2::L1Block;
use base_common_l1_fees::L1FeeParams;
use base_execution_base_tx::FeeCheck;
use base_execution_txpool::BasePooledTx;
use evm2::evm::DynDatabase;
use tracing::warn;

/// Whether a statically decoded coinbase tip can be paid after the payer's
/// prepay, priced with the L1 fee parameters and base fee of the block being
/// built.
#[derive(Debug, Clone)]
pub struct CoinbaseTipAffordability {
    l1_fee_params: Option<L1FeeParams>,
    upgrade: BaseUpgrade,
    base_fee: u128,
}

impl CoinbaseTipAffordability {
    /// Creates a check pricing prepay with `l1_fee_params` under `upgrade` at
    /// `base_fee`.
    pub const fn new(l1_fee_params: L1FeeParams, upgrade: BaseUpgrade, base_fee: u128) -> Self {
        Self { l1_fee_params: Some(l1_fee_params), upgrade, base_fee }
    }

    /// Creates a check from the `L1Block` predeploy state in `db`.
    ///
    /// Must run after the block's L1 attributes deposit has executed. A failed
    /// read prices the L1 and operator fees at zero, so a transient DB error
    /// does not drop otherwise-valid candidates.
    pub fn load(
        db: &mut (impl DynDatabase + ?Sized),
        upgrade: BaseUpgrade,
        base_fee: u128,
    ) -> Self {
        let l1_fee_params = match L1Block::read_fee_params(upgrade, |slot| {
            db.get_storage(&Predeploys::L1_BLOCK_INFO, &slot)
        }) {
            Ok(params) => Some(params),
            Err(error) => {
                warn!(
                    target: "payload_builder",
                    error = %error,
                    "failed to load L1 block info for coinbase tip affordability"
                );
                None
            }
        };
        Self { l1_fee_params, upgrade, base_fee }
    }

    /// Returns what execution debits the payer before the calls run: the
    /// chargeable gas at the effective gas price plus the L1 data fee and the
    /// operator fee.
    pub fn prepay(
        &self,
        encoded: &[u8],
        gas_limit: u64,
        payer_auth: u64,
        max_fee: u128,
        max_priority_fee: u128,
    ) -> U256 {
        let gas_price = FeeCheck::effective_gas_price(max_fee, max_priority_fee, self.base_fee);
        let max_gas = FeeCheck::max_chargeable_gas(gas_limit, payer_auth);
        let (l1_cost, operator_cost) =
            self.l1_fee_params.as_ref().map_or((U256::ZERO, U256::ZERO), |params| {
                let l1_cost = params.calculate_tx_l1_cost(encoded, self.upgrade);
                let operator_cost = if self.upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
                    params.operator_fee_charge(encoded, U256::from(max_gas), self.upgrade)
                } else {
                    U256::ZERO
                };
                (l1_cost, operator_cost)
            });
        FeeCheck::max_fee_charge(gas_limit, payer_auth, gas_price)
            .saturating_add(l1_cost)
            .saturating_add(operator_cost)
    }

    /// Returns `true` when `payer` cannot cover `prepay` or `sender` cannot
    /// then cover `tip` from the balances currently in `db`.
    ///
    /// A failed account read is treated as affordable so a transient DB error
    /// does not drop an otherwise-valid candidate.
    pub fn unaffordable_tip(
        sender: Address,
        payer: Address,
        prepay: U256,
        tip: U256,
        db: &mut (impl DynDatabase + ?Sized),
    ) -> bool {
        let Ok(payer_info) = db.get_account(&payer) else {
            return false;
        };
        let payer_balance = payer_info.map_or(U256::ZERO, |info| info.balance);
        let sender_balance = if payer == sender {
            payer_balance
        } else {
            let Ok(sender_info) = db.get_account(&sender) else {
                return false;
            };
            sender_info.map_or(U256::ZERO, |info| info.balance)
        };
        FeeCheck::validate_gas_and_tip(payer_balance, sender_balance, payer == sender, prepay, tip)
            .is_err()
    }

    /// Returns `true` when the transaction declares a static coinbase tip that
    /// the sender and gas payer cannot cover together with the prepay.
    ///
    /// Transactions without a statically decoded tip are treated as affordable.
    pub fn unaffordable<T: BasePooledTx>(
        &self,
        tx: &T,
        payer_auth: u64,
        db: &mut (impl DynDatabase + ?Sized),
    ) -> bool {
        let Some(signed) = tx.as_base_tx() else {
            return false;
        };
        let Some(tip) = tx.coinbase_tip() else {
            return false;
        };
        let sender = tx.sender();
        // Admission already resolved the payer (recovering it in open payer
        // mode), so reuse it rather than recovering the signature again for
        // every build attempt. Without a classification, an open payer whose
        // signature does not recover cannot be priced and is skipped.
        let payer = match tx.limit_class() {
            Some(class) => class.payer,
            None => {
                let Ok(payer) = signed.resolved_payer(sender) else {
                    return true;
                };
                payer
            }
        };
        let prepay = self.prepay(
            &tx.encoded_2718(),
            tx.gas_limit(),
            payer_auth,
            tx.max_fee_per_gas(),
            tx.max_priority_fee_per_gas().unwrap_or_default(),
        );
        Self::unaffordable_tip(sender, payer, prepay, tip, db)
    }

    /// Returns `true` when the sender cannot cover the transaction's prepay alone, before any
    /// coinbase tip, from the balance currently in `db`.
    ///
    /// Only meaningful for a self-paid transaction, whose sender is its gas payer. Admission
    /// does not require the tip, so a sender that covers the prepay but not the tip is held
    /// by the pool until it funds the tip. A failed account read is treated as affordable.
    pub fn unaffordable_prepay<T: BasePooledTx>(
        &self,
        tx: &T,
        payer_auth: u64,
        db: &mut (impl DynDatabase + ?Sized),
    ) -> bool {
        let prepay = self.prepay(
            &tx.encoded_2718(),
            tx.gas_limit(),
            payer_auth,
            tx.max_fee_per_gas(),
            tx.max_priority_fee_per_gas().unwrap_or_default(),
        );
        db.get_account(&tx.sender())
            .is_ok_and(|info| info.map_or(U256::ZERO, |info| info.balance) < prepay)
    }

    /// Returns `true` when the sender of a non-Base transaction cannot pass the
    /// balance check execution runs before any code: the L1 data and operator
    /// fees, then the gas limit at the fee cap plus the value.
    ///
    /// The sender's balance can change after admission, for example when a
    /// delegated account is called by someone else, so this reads the block's
    /// current state. The L1 fee reuses the pooled transaction's cached
    /// `FastLZ` size. Unloaded L1 block info (see [`Self::load`]), a failed
    /// account read, or a nonce other than the account's next one is left to
    /// execution, which reports those before a lack of funds.
    pub fn insolvent_sender<T: BasePooledTx>(
        &self,
        tx: &T,
        db: &mut (impl DynDatabase + ?Sized),
    ) -> bool {
        if tx.as_base_tx().is_some() {
            return false;
        }
        let Some(l1_fee_params) = self.l1_fee_params.as_ref() else {
            return false;
        };
        let Ok(account) = db.get_account(&tx.sender()) else {
            return false;
        };
        let account = account.unwrap_or_default();
        if account.nonce != tx.nonce() {
            return false;
        }
        let encoded = tx.encoded_2718();
        let l1_cost = if self.upgrade.is_feature_enabled(BaseFeature::FastLzL1Fees) {
            l1_fee_params.calculate_tx_l1_cost_fjord_with_fastlz_size(&encoded, tx.fastlz_size())
        } else {
            l1_fee_params.calculate_tx_l1_cost(&encoded, self.upgrade)
        };
        let operator_cost = if self.upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
            l1_fee_params.operator_fee_charge(&encoded, U256::from(tx.gas_limit()), self.upgrade)
        } else {
            U256::ZERO
        };
        let additional_cost = l1_cost.saturating_add(operator_cost);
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
    use alloy_primitives::{
        Address, B256, Bytes, KECCAK256_EMPTY as KECCAK_EMPTY, Signature, TxKind, U256,
    };
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::{
        BaseTxEnvelope, Call, Predeploys, TxBase, TxBaseConstants, TxBaseSigned,
    };
    use base_common_l1_fees::L1FeeParams;
    use base_execution_txpool::{BasePooledTransaction, BasePooledTx, LimitClass};
    use evm2::{
        DatabaseError,
        bytecode::Bytecode,
        evm::{AccountInfo, DbResult, DynDatabase, InMemoryDB},
        interpreter::Word,
    };

    use super::CoinbaseTipAffordability;

    const SENDER: Address = Address::repeat_byte(0x11);
    const PAYER: Address = Address::repeat_byte(0x22);
    const TIP: U256 = U256::from_limbs([1_000, 0, 0, 0]);
    const GAS_LIMIT: u64 = 21_000;
    /// [`GAS_LIMIT`] gas at `2` wei.
    const GAS_CHARGE: U256 = U256::from_limbs([42_000, 0, 0, 0]);
    /// Equal to the test transactions' fee caps, so the effective gas price is
    /// the fee cap.
    const BASE_FEE: u128 = 2;

    #[derive(Debug, thiserror::Error)]
    #[error("test database read failed")]
    struct ReadError;

    #[derive(Debug, Default)]
    struct FailingDatabase;

    impl FailingDatabase {
        fn error() -> DatabaseError {
            DatabaseError::new(ReadError, false)
        }
    }

    impl DynDatabase for FailingDatabase {
        fn get_account(&mut self, _address: &Address) -> DbResult<Option<AccountInfo>> {
            Err(Self::error())
        }

        fn get_code_by_hash(&mut self, _code_hash: &B256) -> DbResult<Bytecode> {
            Err(Self::error())
        }

        fn get_storage(&mut self, _address: &Address, _key: &Word) -> DbResult<Word> {
            Err(Self::error())
        }

        fn get_block_hash(&mut self, _number: &Word) -> DbResult<B256> {
            Err(Self::error())
        }
    }

    fn without_l1_fees() -> CoinbaseTipAffordability {
        CoinbaseTipAffordability::new(L1FeeParams::default(), BaseUpgrade::Isthmus, BASE_FEE)
    }

    fn fund(db: &mut InMemoryDB, address: Address, balance: U256) {
        db.insert_account_info(&address, AccountInfo::default().with_balance(balance));
    }

    #[test]
    fn missing_account_cannot_cover_gas_plus_tip() {
        let mut db = InMemoryDB::default();
        assert!(CoinbaseTipAffordability::unaffordable_tip(
            SENDER, SENDER, GAS_CHARGE, TIP, &mut db
        ));
    }

    #[test]
    fn funded_self_pay_covers_gas_plus_tip() {
        let mut db = InMemoryDB::default();
        // gas = 21_000 * 2 = 42_000; tip = 1_000.
        fund(&mut db, SENDER, U256::from(43_000u64));
        assert!(!CoinbaseTipAffordability::unaffordable_tip(
            SENDER, SENDER, GAS_CHARGE, TIP, &mut db
        ));
    }

    #[test]
    fn self_pay_short_one_wei_is_unaffordable() {
        let mut db = InMemoryDB::default();
        fund(&mut db, SENDER, U256::from(42_999u64));
        assert!(CoinbaseTipAffordability::unaffordable_tip(
            SENDER, SENDER, GAS_CHARGE, TIP, &mut db
        ));
    }

    #[test]
    fn sponsored_tip_needs_sender_balance() {
        let mut db = InMemoryDB::default();
        fund(&mut db, PAYER, U256::from(42_000u64));
        fund(&mut db, SENDER, U256::from(999u64));
        assert!(CoinbaseTipAffordability::unaffordable_tip(
            SENDER, PAYER, GAS_CHARGE, TIP, &mut db
        ));
    }

    #[test]
    fn sponsored_gas_and_tip_are_affordable_when_split() {
        let mut db = InMemoryDB::default();
        fund(&mut db, PAYER, U256::from(42_000u64));
        fund(&mut db, SENDER, U256::from(1_000u64));
        assert!(!CoinbaseTipAffordability::unaffordable_tip(
            SENDER, PAYER, GAS_CHARGE, TIP, &mut db
        ));
    }

    /// An open-payer transaction tipping the fee vault, whose `payer_auth` is
    /// 65 zero bytes (`v = 0`), which never recovers.
    fn unrecoverable_open_payer_tip() -> BasePooledTransaction {
        let tx = TxBase {
            gas_limit: 21_000,
            max_fee_per_gas: 2,
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call {
                to: Predeploys::SEQUENCER_FEE_VAULT,
                value: TIP,
                data: Bytes::new(),
            }]],
            ..Default::default()
        };
        let envelope = BaseTxEnvelope::Base(TxBaseSigned::new(
            tx,
            Bytes::from(vec![0u8; 65]),
            Bytes::from(vec![0u8; 65]),
        ));
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, SENDER), encoded_len)
    }

    /// Block building prices an open payer from the payer admission resolved,
    /// without recovering `payer_auth` again. Without a classification the
    /// payer must be recovered, and an unrecoverable one is skipped.
    #[test]
    fn open_payer_uses_the_admission_resolved_payer() {
        let mut db = InMemoryDB::default();
        fund(&mut db, PAYER, U256::from(42_000u64));
        fund(&mut db, SENDER, U256::from(1_000u64));
        let tx = unrecoverable_open_payer_tip();
        assert!(
            without_l1_fees().unaffordable(&tx, 0, &mut db),
            "an unclassified open payer that does not recover is unaffordable"
        );

        tx.set_limit_class(LimitClass {
            sender: SENDER,
            payer: PAYER,
            classification_generation: 0,
            payer_allowlisted: false,
            payer_balance: U256::from(42_000u64),
            max_cost: U256::from(42_000u64),
        });
        assert!(
            !without_l1_fees().unaffordable(&tx, 0, &mut db),
            "the classified payer covers gas and the sender covers the tip"
        );
    }

    #[test]
    fn database_read_errors_fail_open() {
        assert!(!CoinbaseTipAffordability::unaffordable_tip(
            SENDER,
            SENDER,
            GAS_CHARGE,
            TIP,
            &mut FailingDatabase
        ));
    }

    /// Non-zero L1 data and operator fee parameters.
    fn l1_fee_params_with_fees() -> L1FeeParams {
        L1FeeParams {
            l1_base_fee: U256::from(1_000_000_000u64),
            l1_base_fee_scalar: U256::from(1_000_000u64),
            l1_blob_base_fee: Some(U256::from(1u64)),
            l1_blob_base_fee_scalar: Some(U256::from(1u64)),
            operator_fee_scalar: Some(U256::from(1_000_000u64)),
            operator_fee_constant: Some(U256::from(500u64)),
            ..Default::default()
        }
    }

    /// A self-paid transaction tipping the fee vault.
    fn self_paid_tip(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        let tx = TxBase {
            gas_limit: GAS_LIMIT,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            calls: vec![vec![Call {
                to: Predeploys::SEQUENCER_FEE_VAULT,
                value: TIP,
                data: Bytes::new(),
            }]],
            ..Default::default()
        };
        let envelope =
            BaseTxEnvelope::Base(TxBaseSigned::new(tx, Bytes::from(vec![0u8; 65]), Bytes::new()));
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, SENDER), encoded_len)
    }

    /// Execution debits a self-paying sender the L1 data and operator fees
    /// before the tip phase, so a balance of exactly gas plus the tip cannot
    /// pay the tip, and the builder must skip the transaction.
    #[test]
    fn self_pay_must_cover_l1_and_operator_fees_before_the_tip() {
        let upgrade = BaseUpgrade::Isthmus;
        let tx = self_paid_tip(BASE_FEE, BASE_FEE);
        let encoded = tx.encoded_2718();
        let params = l1_fee_params_with_fees();
        let l1_fee = params.calculate_tx_l1_cost(encoded, upgrade);
        let operator_fee = params.operator_fee_charge(encoded, U256::from(GAS_LIMIT), upgrade);
        assert!(!l1_fee.is_zero() && !operator_fee.is_zero(), "fixture must charge both fees");
        let affordability = CoinbaseTipAffordability::new(params, upgrade, BASE_FEE);

        let mut db = InMemoryDB::default();
        let gas_plus_tip = GAS_CHARGE + TIP;
        fund(&mut db, SENDER, gas_plus_tip);
        assert!(
            affordability.unaffordable(&tx, 0, &mut db),
            "gas plus the tip leaves nothing for the L1 and operator fees"
        );

        let full = gas_plus_tip + l1_fee + operator_fee;
        fund(&mut db, SENDER, full);
        assert!(!affordability.unaffordable(&tx, 0, &mut db));
        fund(&mut db, SENDER, full - U256::from(1u64));
        assert!(affordability.unaffordable(&tx, 0, &mut db));
    }

    /// Execution prepays gas at the block's effective gas price, so a sender
    /// funded for that and the tip is affordable even below its fee cap.
    #[test]
    fn gas_is_priced_at_the_effective_gas_price() {
        // min(max_fee = 10, base_fee + priority = 2 + 1) = 3 wei per gas.
        let tx = self_paid_tip(10, 1);
        let mut db = InMemoryDB::default();
        let balance = U256::from(GAS_LIMIT * 3) + TIP;
        fund(&mut db, SENDER, balance);
        assert!(!without_l1_fees().unaffordable(&tx, 0, &mut db));
        fund(&mut db, SENDER, balance - U256::from(1u64));
        assert!(without_l1_fees().unaffordable(&tx, 0, &mut db));
    }

    /// A self-paying sender that covers the prepay but not the tip is short only on the tip,
    /// which admission does not require.
    #[test]
    fn tip_only_shortfall_still_covers_the_prepay() {
        // min(max_fee = 10, base_fee + priority = 2 + 1) = 3 wei per gas.
        let tx = self_paid_tip(10, 1);
        let prepay = U256::from(GAS_LIMIT * 3);
        let mut db = InMemoryDB::default();
        db.insert_account_info(&SENDER, AccountInfo { balance: prepay, ..Default::default() });
        let affordability = without_l1_fees();
        assert!(affordability.unaffordable(&tx, 0, &mut db));
        assert!(!affordability.unaffordable_prepay(&tx, 0, &mut db));

        db.insert_account_info(
            &SENDER,
            AccountInfo { balance: prepay - U256::from(1u64), ..Default::default() },
        );
        assert!(affordability.unaffordable_prepay(&tx, 0, &mut db));
        assert!(!affordability.unaffordable_prepay(&tx, 0, &mut FailingDatabase));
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
                to: TxKind::Call(PAYER),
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
            &SENDER,
            AccountInfo { balance, nonce, code_hash, code, ..Default::default() },
        );
    }

    /// A delegated sender's balance can be moved after admission. The check
    /// must flag it exactly when execution's balance check would fail: below
    /// gas at the fee cap plus value plus the L1 and operator fees.
    #[test]
    fn standard_sender_must_cover_max_cost_plus_l1_fees() {
        let upgrade = BaseUpgrade::Isthmus;
        let tx = standard_transfer(1, 4_096);
        let params = l1_fee_params_with_fees();
        let encoded = tx.encoded_2718();
        let l1_fees = params.calculate_tx_l1_cost(encoded, upgrade)
            + params.operator_fee_charge(encoded, U256::from(5_000_000u64), upgrade);
        assert!(!l1_fees.is_zero(), "fixture must charge L1 fees");
        let required = U256::from(STANDARD_MAX_SPEND) + l1_fees;
        let affordability = CoinbaseTipAffordability::new(params, upgrade, BASE_FEE);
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
        let affordability =
            CoinbaseTipAffordability::load(&mut FailingDatabase, BaseUpgrade::Isthmus, BASE_FEE);
        let mut db = InMemoryDB::default();
        assert!(!affordability.insolvent_sender(&standard_transfer(0, 0), &mut db));
        assert!(
            without_l1_fees().insolvent_sender(&standard_transfer(0, 0), &mut db),
            "the same unfunded sender is flagged once L1 block info is loaded"
        );
    }

    /// Base transactions are checked by `unaffordable`, which accounts for a
    /// payer, so the sender-only check must not flag one.
    #[test]
    fn standard_check_skips_base_transactions() {
        let mut db = InMemoryDB::default();
        let affordability = without_l1_fees();
        assert!(
            affordability.insolvent_sender(&standard_transfer(0, 0), &mut db),
            "an unfunded sender fails the check at its next nonce"
        );
        assert!(!affordability.insolvent_sender(&self_paid_tip(BASE_FEE, BASE_FEE), &mut db));
    }

    /// Execution reports a gas cost that overflows `u128` as an overflow, not
    /// a lack of funds, so the check leaves it to execution.
    #[test]
    fn standard_check_leaves_overflowing_gas_cost_to_execution() {
        let mut db = InMemoryDB::default();
        let affordability = without_l1_fees();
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
        let upgrade = BaseUpgrade::Holocene;
        let tx = standard_transfer(0, 4_096);
        let params = l1_fee_params_with_fees();
        let l1_fee = params.calculate_tx_l1_cost(tx.encoded_2718(), upgrade);
        assert!(!l1_fee.is_zero(), "fixture must charge an L1 fee");
        let required = U256::from(STANDARD_MAX_SPEND) + l1_fee;
        let affordability = CoinbaseTipAffordability::new(params, upgrade, BASE_FEE);
        let mut db = InMemoryDB::default();

        set_sender(&mut db, required, 0, None);
        assert!(!affordability.insolvent_sender(&tx, &mut db));
        set_sender(&mut db, required - U256::from(1u64), 0, None);
        assert!(affordability.insolvent_sender(&tx, &mut db));
    }
}
