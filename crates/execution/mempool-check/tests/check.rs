//! Behavior of the check for every transaction type and every refusal.

use alloy_consensus::{SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxLegacy};
use alloy_eips::{
    BlockNumHash,
    eip1559::MIN_PROTOCOL_BASE_FEE,
    eip2718::{Decodable2718, Encodable2718},
    eip2930::{AccessList, AccessListItem},
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, Signature, TxKind, U256, hex};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_base_tx::{IntrinsicGas, NonceManagerSlots};
use base_common_consensus::{
    AccountChange, BasePooledTransaction, Call, Delegation, Predeploys, TxBase, TxBaseConstants,
    TxBaseSigned, TxBaseStaticError, TxBaseStructuralError, TxBaseTimestampError,
};
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_common_l1_fees::L1FeeParams;
use base_execution_base_tx::{NonceError, TxAuthError};
use base_mempool::{
    AccountState, Budget, Charge, Checked, CodeHash, FactsError, Op, Slot, StorageSlot, Window,
};
use base_mempool_check::{
    Check, CheckConfig, CheckError, Head, Invalid, PooledTx, Predicate, Retryable, State,
    StateError, Submission, Validity, ValidityError, ValiditySignatureMode,
    test_utils::MemoryState,
};

const CHAIN_ID: u64 = 8453;
const NOW_MS: u64 = 1_700_000_000_000;
const BLOCK_GAS: u64 = 60_000_000;
const GWEI: u128 = 1_000_000_000;
const BOB: Address = Address::repeat_byte(0xb0);
const HEAD: BlockNumHash = BlockNumHash { number: 10, hash: B256::repeat_byte(0x10) };

fn l1_fees() -> L1FeeParams {
    L1FeeParams {
        l1_base_fee: U256::from(20 * GWEI),
        l1_base_fee_scalar: U256::from(2_269),
        l1_blob_base_fee: Some(U256::from(3 * GWEI)),
        l1_blob_base_fee_scalar: Some(U256::from(1_055_762)),
        operator_fee_scalar: Some(U256::from(1_500)),
        operator_fee_constant: Some(U256::from(7_000)),
        da_footprint_gas_scalar: Some(U256::from(400)),
        ..L1FeeParams::default()
    }
}

fn head_at(upgrade: BaseUpgrade) -> Head {
    Head::new(HEAD, NOW_MS, BLOCK_GAS, upgrade, l1_fees()).unwrap()
}

fn head() -> Head {
    head_at(BaseUpgrade::Everest)
}

fn signer(byte: u8) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
}

fn alice() -> PrivateKeySigner {
    signer(0xa1)
}

/// What each sender and payer of these tests holds: more than any of their transactions costs.
const FUNDS: U256 = U256::from_limbs([0, 0, 1, 0]);

/// A state in which the senders and payers of these tests can pay for their transactions.
fn funded() -> MemoryState {
    let mut state = MemoryState::default();
    for account in [alice().address(), carol().address()] {
        state.fund(account, FUNDS);
    }
    state
}

const fn check() -> Check {
    Check::new(CheckConfig::new(CHAIN_ID))
}

fn sign<T>(signer: &PrivateKeySigner, tx: T) -> Bytes
where
    T: SignableTransaction<Signature>,
    alloy_consensus::Signed<T>: Into<BasePooledTransaction>,
{
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    let pooled: BasePooledTransaction = tx.into_signed(signature).into();
    pooled.encoded_2718().into()
}

fn submit(raw: Bytes) -> Submission {
    Submission { raw, sender: None, validity: Validity::default() }
}

/// Checks `submission` with `check`, and holds [`Check::shape`] to the same answer on every
/// fixture of these tests: it accepts what the check accepts, with the same sender, and refuses
/// with the check's own reason the rules it covers.
fn check_with(
    check: &Check,
    head: &Head,
    state: &MemoryState,
    submission: Submission,
) -> Result<Checked<PooledTx>, CheckError> {
    let shaped = check.shape(&submission);
    let result = check.check(head, state, submission);
    match (&shaped, &result) {
        (Ok(shaped), Ok(checked)) => assert_eq!(shaped.sender, checked.facts().sender()),
        (Err(shaped), Err(CheckError::Invalid(invalid))) => assert_eq!(shaped, invalid),
        (Ok(_), Err(_)) => {}
        (Err(shaped), _) => panic!("shape refuses ({shaped}) what the check does not"),
    }
    result
}

fn run(
    head: &Head,
    state: &MemoryState,
    submission: Submission,
) -> Result<Checked<PooledTx>, CheckError> {
    check_with(&check(), head, state, submission)
}

fn accept(submission: Submission) -> Checked<PooledTx> {
    run(&head(), &funded(), submission).expect("accepted")
}

fn refuse_with(check: &Check, head: &Head, state: &MemoryState, submission: Submission) -> Invalid {
    match check_with(check, head, state, submission) {
        Err(CheckError::Invalid(invalid)) => invalid,
        Err(error) => panic!("not final: {error}"),
        Ok(checked) => panic!("accepted {:?}", checked.facts()),
    }
}

/// The refusal of a transaction a later head may accept.
fn retry_with(head: &Head, state: &MemoryState, submission: Submission) -> Retryable {
    match run(head, state, submission) {
        Err(CheckError::Retryable(retryable)) => retryable,
        Err(error) => panic!("not retryable: {error}"),
        Ok(checked) => panic!("accepted {:?}", checked.facts()),
    }
}

fn refuse(submission: Submission) -> Invalid {
    refuse_with(&check(), &head(), &funded(), submission)
}

fn eip1559() -> TxEip1559 {
    TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 3,
        gas_limit: 50_000,
        max_fee_per_gas: 10 * GWEI,
        max_priority_fee_per_gas: GWEI,
        to: TxKind::Call(BOB),
        value: U256::from(1_000),
        ..TxEip1559::default()
    }
}

/// What execution can take from one account at most, by the protocol's own fee code: gas at
/// the fee cap on `gas`, the L1 data fee of `raw` and the operator fee on `gas`.
fn execution_fees(head: &Head, raw: &[u8], gas: u64, fee_cap: u128) -> U256 {
    let fees = l1_fees();
    let operator = if head.upgrade().is_feature_enabled(BaseFeature::OperatorFee) {
        fees.operator_fee_charge(raw, U256::from(gas), head.upgrade())
    } else {
        U256::ZERO
    };
    U256::from(gas) * U256::from(fee_cap)
        + fees.calculate_tx_l1_cost(raw, head.upgrade())
        + operator
}

// Classic transactions.

#[test]
fn eip1559_reduces_to_its_facts_and_reads() {
    let mut state = funded();
    state.set_nonce(alice().address(), 2);
    let raw = sign(&alice(), eip1559());
    let checked = run(&head(), &state, submit(raw.clone())).unwrap();
    let facts = checked.facts();
    assert_eq!(checked.at(), HEAD);
    assert_eq!(facts.hash(), checked.tx().hash());
    assert_eq!(facts.size() as usize, raw.len());
    assert_eq!(facts.slot(), Slot::Nonce(3));
    assert_eq!(facts.sender(), alice().address());
    assert_eq!(facts.fee_payer(), alice().address());
    assert_eq!(facts.charges(), &[Charge { account: alice().address(), value: U256::from(1_000) }]);
    assert_eq!(facts.window(), Window::ANY);
    assert_eq!(facts.budget(), Budget::Regular);
    let fees = facts.fees();
    assert_eq!(
        (fees.gas_limit, fees.max_fee_per_gas, fees.max_priority_fee_per_gas),
        (50_000, 10 * GWEI, GWEI)
    );
    assert_eq!(fees.coinbase_tip, U256::ZERO);
    assert_eq!(fees.l1_units, head().l1_units(&raw));
    let reads = checked.reads();
    assert_eq!(reads.account(alice().address()).map(|state| state.nonce), Some(2));
    assert_eq!(reads.account(alice().address()).map(|state| state.balance), Some(FUNDS));
    assert_eq!(checked.tx().sender(), alice().address());
    assert_eq!(checked.tx().raw(), &raw);
}

/// The pool's cost of a classic transaction is everything execution can charge the sender:
/// gas at the fee cap, the value, the L1 data fee and the operator fee, at every fee formula.
#[test]
fn classic_cost_is_what_execution_charges() {
    for upgrade in
        [BaseUpgrade::Fjord, BaseUpgrade::Isthmus, BaseUpgrade::Jovian, BaseUpgrade::Everest]
    {
        let head = head_at(upgrade);
        let raw = sign(&alice(), eip1559());
        let checked = run(&head, &funded(), submit(raw.clone())).unwrap();
        let expected = execution_fees(&head, &raw, 50_000, 10 * GWEI) + U256::from(1_000);
        assert_eq!(checked.facts().cost(0, &head.prices()), expected, "{upgrade:?}");
    }
}

#[test]
fn legacy_and_eip2930_price_by_their_gas_price() {
    let legacy = |chain_id| TxLegacy {
        chain_id,
        nonce: 0,
        gas_price: 3 * GWEI,
        gas_limit: 21_000,
        to: TxKind::Call(BOB),
        value: U256::from(1),
        input: Bytes::new(),
    };
    for raw in [
        sign(&alice(), legacy(Some(CHAIN_ID))),
        sign(&alice(), legacy(None)),
        sign(
            &alice(),
            TxEip2930 {
                chain_id: CHAIN_ID,
                gas_price: 3 * GWEI,
                gas_limit: 30_000,
                to: TxKind::Call(BOB),
                access_list: AccessList(vec![AccessListItem {
                    address: BOB,
                    storage_keys: vec![B256::ZERO],
                }]),
                ..TxEip2930::default()
            },
        ),
    ] {
        let checked = accept(submit(raw));
        let fees = checked.facts().fees();
        assert_eq!((fees.max_fee_per_gas, fees.max_priority_fee_per_gas), (3 * GWEI, 3 * GWEI));
        assert_eq!(checked.facts().sender(), alice().address());
    }
}

fn authorization(signer: &PrivateKeySigner, chain_id: u64) -> SignedAuthorization {
    authorization_at(signer, chain_id, 0)
}

fn authorization_at(signer: &PrivateKeySigner, chain_id: u64, nonce: u64) -> SignedAuthorization {
    let authorization = Authorization { chain_id: U256::from(chain_id), address: BOB, nonce };
    let signature = signer.sign_hash_sync(&authorization.signature_hash()).unwrap();
    authorization.into_signed(signature)
}

fn eip7702(authorization_list: Vec<SignedAuthorization>) -> TxEip7702 {
    TxEip7702 {
        chain_id: CHAIN_ID,
        gas_limit: 1_000_000,
        max_fee_per_gas: 10 * GWEI,
        to: BOB,
        authorization_list,
        ..TxEip7702::default()
    }
}

/// The authorities an EIP-7702 transaction can delegate are named, each once, so their own
/// transactions see the nonce and code it changes. Authorizations execution would skip
/// (another chain, a bad signature) name nobody.
#[test]
fn eip7702_names_its_authorities() {
    let (carol, dave) = (signer(0xc0), signer(0xd0));
    let mut forged = authorization(&dave, CHAIN_ID);
    forged =
        SignedAuthorization::new_unchecked(forged.strip_signature(), 0, U256::ZERO, U256::ZERO);
    let list = vec![
        authorization(&carol, CHAIN_ID),
        authorization(&carol, 0),
        authorization(&alice(), CHAIN_ID),
        authorization(&dave, 1),
        forged,
    ];
    let checked = accept(submit(sign(&alice(), eip7702(list))));
    let accounts: Vec<Address> =
        checked.facts().charges().iter().map(|charge| charge.account).collect();
    assert_eq!(accounts, vec![alice().address(), carol.address()]);
    assert!(checked.reads().account(carol.address()).is_some());
}

/// An authorization names its authority only if execution would apply it at the head: its
/// nonce is the authority's current nonce, and the authority holds no code but a delegation.
/// A replayed or stale authorization names nobody, so it cannot fill another account's quota.
#[test]
fn eip7702_names_only_authorities_it_can_apply() {
    let (carol, dave, erin, frank) = (signer(0xc0), signer(0xd0), signer(0xe0), signer(0xf0));
    let mut state = funded();
    state.set_nonce(carol.address(), 1);
    state.set_nonce(dave.address(), 1);
    state.set_code(erin.address(), Bytes::from_static(&[0x60, 0x00]));
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(BOB.as_slice());
    state.set_code(frank.address(), designator.into());
    let list = vec![
        authorization_at(&carol, CHAIN_ID, 0),
        authorization_at(&dave, CHAIN_ID, 2),
        authorization_at(&dave, CHAIN_ID, 1),
        authorization(&erin, CHAIN_ID),
        authorization(&frank, CHAIN_ID),
    ];
    let checked = run(&head(), &state, submit(sign(&alice(), eip7702(list)))).unwrap();
    let accounts: Vec<Address> =
        checked.facts().charges().iter().map(|charge| charge.account).collect();
    assert_eq!(accounts, vec![alice().address(), dave.address(), frank.address()]);
}

#[test]
fn eip7702_rules() {
    let one = vec![authorization(&signer(0xc0), CHAIN_ID)];
    let isthmus = head_at(BaseUpgrade::Isthmus);
    assert!(run(&isthmus, &funded(), submit(sign(&alice(), eip7702(one.clone())))).is_ok());
    let jovian_raw = sign(&alice(), eip7702(one));
    let holocene = head_at(BaseUpgrade::Holocene);
    assert_eq!(retry_with(&holocene, &funded(), submit(jovian_raw)), Retryable::TypeNotActive);
    assert_eq!(
        refuse(submit(sign(&alice(), eip7702(Vec::new())))),
        Invalid::EmptyAuthorizationList
    );
    let full: Vec<_> = (0..Check::MAX_AUTHORIZATIONS as u8)
        .map(|i| authorization(&signer(i + 1), CHAIN_ID))
        .collect();
    assert_eq!(accept(submit(sign(&alice(), eip7702(full.clone())))).facts().charges().len(), 16);
    let mut over = full;
    over.push(authorization(&signer(0xee), CHAIN_ID));
    assert_eq!(refuse(submit(sign(&alice(), eip7702(over)))), Invalid::TooManyAuthorizations);
}

#[test]
fn senders_hold_no_code_but_a_delegation() {
    let mut state = funded();
    let raw = sign(&alice(), eip1559());
    // A node reporting the hash of empty code for an account without code.
    state.accounts.entry(alice().address()).or_default().code_hash = CodeHash::new(KECCAK256_EMPTY);
    run(&head(), &state, submit(raw.clone())).unwrap();
    state.set_code(alice().address(), Bytes::from_static(&[0x60, 0x00]));
    assert_eq!(refuse_with(&check(), &head(), &state, submit(raw.clone())), Invalid::SenderHasCode);
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(BOB.as_slice());
    state.set_code(alice().address(), designator.into());
    let checked = run(&head(), &state, submit(raw.clone())).unwrap();
    assert!(checked.reads().account(alice().address()).unwrap().code_hash.has_code());
    let holocene = head_at(BaseUpgrade::Holocene);
    assert_eq!(refuse_with(&check(), &holocene, &state, submit(raw)), Invalid::SenderHasCode);
}

#[test]
fn sizes_are_bounded_before_decoding() {
    let limit = CheckConfig::DEFAULT_MAX_TX_BYTES;
    let garbage = Bytes::from(vec![0xff; limit + 1]);
    assert_eq!(refuse(submit(garbage)), Invalid::Oversized { size: limit + 1, limit });
    let big = TxEip1559 { input: vec![1; limit].into(), gas_limit: 5_000_000, ..eip1559() };
    let raw = sign(&alice(), big);
    assert_eq!(refuse(submit(raw.clone())), Invalid::Oversized { size: raw.len(), limit });
    let mut validity = Validity::default();
    let pred = Predicate::BlockNumber { op: Op::Le, value: U256::from(20) };
    validity.predicates = vec![pred; Validity::MAX_PREDICATES + 1];
    let undecodable = Submission { raw: Bytes::from_static(&[0xff]), sender: None, validity };
    assert_eq!(
        refuse(undecodable),
        Invalid::Validity(ValidityError::TooMany),
        "counted before decoding"
    );
}

#[test]
fn only_one_canonical_encoding_of_a_poolable_type_decodes() {
    let mut trailing = sign(&alice(), eip1559()).to_vec();
    trailing.push(0);
    assert_eq!(refuse(submit(trailing.into())), Invalid::Undecodable);
    let blob = Bytes::from_static(&[0x03, 0xc0]);
    assert_eq!(refuse(submit(blob)), Invalid::Undecodable);
    assert_eq!(refuse(submit(Bytes::new())), Invalid::Undecodable);
}

#[test]
fn classic_stateless_rules() {
    let refuse_tx = |tx: TxEip1559| refuse(submit(sign(&alice(), tx)));
    assert_eq!(refuse_tx(TxEip1559 { chain_id: 1, ..eip1559() }), Invalid::ChainId);
    assert_eq!(refuse_tx(TxEip1559 { nonce: u64::MAX, ..eip1559() }), Invalid::NonceSaturated);
    let create = TxEip1559 {
        to: TxKind::Create,
        gas_limit: 15_000_000,
        input: vec![1; 49_153].into(),
        ..eip1559()
    };
    assert_eq!(refuse_tx(create.clone()), Invalid::InitCodeTooLarge);
    assert!(
        run(
            &head(),
            &funded(),
            submit(sign(&alice(), TxEip1559 { input: vec![1; 49_152].into(), ..create }))
        )
        .is_ok()
    );
    assert_eq!(
        refuse_tx(TxEip1559 { max_priority_fee_per_gas: 11 * GWEI, ..eip1559() }),
        Invalid::Facts(FactsError::TipAboveFeeCap)
    );
    assert_eq!(
        refuse_tx(TxEip1559 { gas_limit: 20_999, ..eip1559() }),
        Invalid::IntrinsicGasTooLow
    );
    // From Prague (Isthmus), the gas limit must also cover the calldata floor.
    let calldata =
        TxEip1559 { input: vec![1; 1_000].into(), gas_limit: 21_000 + 16_000, ..eip1559() };
    assert_eq!(refuse_tx(calldata.clone()), Invalid::IntrinsicGasTooLow);
    assert!(
        run(&head_at(BaseUpgrade::Holocene), &funded(), submit(sign(&alice(), calldata.clone())))
            .is_ok()
    );
    assert!(
        run(
            &head(),
            &funded(),
            submit(sign(&alice(), TxEip1559 { gas_limit: 21_000 + 40_000, ..calldata }))
        )
        .is_ok()
    );
}

/// The gas a transaction reserves fits the block, the protocol's per-transaction cap from
/// Azul, and the node's cap.
#[test]
fn gas_caps() {
    let at = |gas_limit| sign(&alice(), TxEip1559 { gas_limit, ..eip1559() });
    let cap = 16_777_216;
    assert_eq!(refuse(submit(at(cap + 1))), Invalid::GasAboveTxCap { gas: cap + 1, cap });
    assert!(run(&head(), &funded(), submit(at(cap))).is_ok());
    let jovian = head_at(BaseUpgrade::Jovian);
    assert!(run(&jovian, &funded(), submit(at(cap + 1))).is_ok());
    assert_eq!(
        retry_with(&jovian, &funded(), submit(at(BLOCK_GAS + 1))),
        Retryable::GasAboveBlockLimit { gas: BLOCK_GAS + 1, limit: BLOCK_GAS }
    );
    let node = Check::new(CheckConfig { max_tx_gas: Some(40_000), ..CheckConfig::new(CHAIN_ID) });
    assert_eq!(
        refuse_with(&node, &head(), &funded(), submit(at(50_000))),
        Invalid::GasAboveTxCap { gas: 50_000, cap: 40_000 }
    );
}

#[test]
fn minimum_priority_fee() {
    let node = Check::new(CheckConfig { min_priority_fee: 2 * GWEI, ..CheckConfig::new(CHAIN_ID) });
    let state = funded();
    let tip = |max_priority_fee_per_gas| {
        submit(sign(&alice(), TxEip1559 { max_priority_fee_per_gas, ..eip1559() }))
    };
    assert_eq!(refuse_with(&node, &head(), &state, tip(GWEI)), Invalid::PriorityFeeBelowMinimum);
    assert!(check_with(&node, &head(), &state, tip(2 * GWEI)).is_ok());
}

/// No block's base fee is below the protocol minimum, so a fee cap under it is refused for
/// good, by [`Check::shape`] already, whatever the type; a fee cap at it is accepted.
#[test]
fn fee_cap_below_the_minimum_base_fee() {
    let floor = u128::from(MIN_PROTOCOL_BASE_FEE);
    let below = |fee_cap| Invalid::FeeCapBelowMinimumBaseFee { fee_cap };
    let eip1559_at = |max_fee_per_gas| {
        let tx = TxEip1559 { max_fee_per_gas, max_priority_fee_per_gas: 0, ..eip1559() };
        submit(sign(&alice(), tx))
    };
    assert_eq!(refuse(eip1559_at(0)), below(0));
    assert_eq!(refuse(eip1559_at(floor - 1)), below(floor - 1));
    assert!(run(&head(), &funded(), eip1559_at(floor)).is_ok());
    let legacy = TxLegacy {
        chain_id: Some(CHAIN_ID),
        gas_price: floor - 1,
        gas_limit: 21_000,
        to: TxKind::Call(BOB),
        ..TxLegacy::default()
    };
    assert_eq!(refuse(submit(sign(&alice(), legacy))), below(floor - 1));
    let base_at = |max_fee_per_gas| {
        let tx = TxBase { max_fee_per_gas, max_priority_fee_per_gas: 0, ..base_tx() };
        submit(encode(eoa(tx)))
    };
    assert_eq!(refuse(base_at(0)), below(0));
    assert!(run(&head(), &funded(), base_at(floor)).is_ok());
}

#[test]
fn da_footprint_fits_the_block() {
    let input: Vec<u8> =
        (0..2_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let raw = sign(&alice(), TxEip1559 { input: input.into(), gas_limit: 150_000, ..eip1559() });
    let small = Head::new(HEAD, NOW_MS, 200_000, BaseUpgrade::Everest, l1_fees()).unwrap();
    let footprint = small.da_footprint(&raw);
    assert!(footprint > 200_000);
    assert_eq!(
        retry_with(&small, &funded(), submit(raw.clone())),
        Retryable::DaFootprint { footprint, limit: 200_000 }
    );
    let isthmus = Head::new(HEAD, NOW_MS, 200_000, BaseUpgrade::Isthmus, l1_fees()).unwrap();
    assert!(run(&isthmus, &funded(), submit(raw)).is_ok());
}

/// A malleable (high-`s`) signature does not recover a sender.
#[test]
fn malleable_signatures_are_refused() {
    let tx = eip1559();
    let signature = alice().sign_hash_sync(&tx.signature_hash()).unwrap();
    let n = U256::from_be_slice(&hex!(
        "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"
    ));
    let high_s = Signature::new(signature.r(), n - signature.s(), !signature.v());
    let pooled: BasePooledTransaction = tx.into_signed(high_s).into();
    assert_eq!(refuse(submit(pooled.encoded_2718().into())), Invalid::Signature);
}

/// A sender recovered by a trusted caller (the ingress or a peer) is taken as is: the sequencer does not
/// recover classic signatures again.
#[test]
fn trusted_senders_are_not_recovered_again() {
    let raw = sign(&alice(), eip1559());
    let forwarded = Submission { sender: Some(BOB), ..submit(raw) };
    let mut state = funded();
    state.fund(BOB, FUNDS);
    let checked = run(&head(), &state, forwarded).unwrap();
    assert_eq!(checked.facts().sender(), BOB);
    assert!(checked.reads().account(BOB).is_some());
}

/// A pooled transaction checks again at another head as a trusted submission, to the same
/// facts.
#[test]
fn pooled_transactions_resubmit_to_the_same_facts() {
    for raw in [sign(&alice(), eip1559()), encode(eoa(base_tx()))] {
        let checked = accept(submit(raw));
        let again = accept(checked.tx().resubmission());
        assert_eq!(again.facts(), checked.facts());
    }
}

// Base transactions (type 0x79).

fn k1(signer: &PrivateKeySigner, hash: B256) -> Vec<u8> {
    signer.sign_hash_sync(&hash).unwrap().as_bytes().to_vec()
}

fn named_k1(signer: &PrivateKeySigner, hash: B256) -> Bytes {
    [TxBaseConstants::K1_AUTHENTICATOR.as_slice(), &k1(signer, hash)].concat().into()
}

fn base_tx() -> TxBase {
    TxBase {
        chain_id: CHAIN_ID,
        max_priority_fee_per_gas: GWEI,
        max_fee_per_gas: 10 * GWEI,
        gas_limit: 200_000,
        calls: vec![vec![Call { to: BOB, value: U256::from(500), data: Bytes::new() }]],
        ..TxBase::default()
    }
}

fn encode(signed: TxBaseSigned) -> Bytes {
    BasePooledTransaction::from(signed).encoded_2718().into()
}

/// `tx` signed by Alice as a recovered (EOA) sender, paying for herself.
fn eoa(tx: TxBase) -> TxBaseSigned {
    let sender_auth = k1(&alice(), tx.sender_signature_hash());
    TxBaseSigned::new(tx, sender_auth.into(), Bytes::new())
}

/// `tx` signed by Alice, with fees paid by `payer`, named in the transaction.
fn sponsored(tx: TxBase, payer: &PrivateKeySigner) -> TxBaseSigned {
    let tx = TxBase { payer: Some(payer.address()), ..tx };
    let payer_auth = named_k1(payer, tx.payer_signature_hash(alice().address()));
    let sender_auth = k1(&alice(), tx.sender_signature_hash());
    TxBaseSigned::new(tx, sender_auth.into(), payer_auth)
}

fn carol() -> PrivateKeySigner {
    signer(0xc0)
}

#[test]
fn base_transaction_reduces_to_its_facts_and_reads() {
    let mut state = funded();
    state.set_nonce(alice().address(), 4);
    let tx = TxBase {
        nonce_sequence: 4,
        valid_after: NOW_MS / 1_000,
        valid_before: NOW_MS + 10_000,
        ..base_tx()
    };
    let checked = run(&head(), &state, submit(encode(eoa(tx)))).unwrap();
    let facts = checked.facts();
    assert_eq!(facts.slot(), Slot::Nonce(4));
    assert_eq!(facts.charges(), &[Charge { account: alice().address(), value: U256::ZERO }]);
    assert_eq!(facts.fee_payer(), alice().address());
    assert_eq!(facts.fees().gas_limit, 200_000);
    assert_eq!(
        facts.window(),
        Window { first_ms: NOW_MS, last_ms: NOW_MS + 10_000 },
        "seconds and milliseconds normalize, and a sequenced window ends inclusive"
    );
    assert_eq!(checked.reads().account(alice().address()).map(|state| state.nonce), Some(4));
    assert_eq!(checked.tx().ty(), 0x79);
}

/// A sponsored transaction charges the payer every fee on the gas limit plus the payer
/// authentication, and the sender the coinbase tip: exactly what execution prepays from each.
/// Call values are not charged: a call the sender cannot fund reverts, and the transaction is
/// still included.
#[test]
fn sponsored_cost_is_what_execution_charges_each_account() {
    let tx = TxBase {
        calls: vec![
            vec![Call {
                to: Predeploys::SEQUENCER_FEE_VAULT,
                value: U256::from(777),
                data: Bytes::new(),
            }],
            vec![Call { to: BOB, value: U256::from(500), data: Bytes::new() }],
        ],
        ..base_tx()
    };
    let signed = sponsored(tx, &carol());
    let payer_auth_cost = IntrinsicGas::compute(&signed, alice().address()).payer_auth_cost;
    assert!(payer_auth_cost > 0);
    let raw = encode(signed);
    let checked = run(&head(), &funded(), submit(raw.clone())).unwrap();
    let facts = checked.facts();
    let prices = head().prices();
    let gas = 200_000 + payer_auth_cost;
    assert_eq!(facts.fees().gas_limit, gas);
    assert_eq!(facts.fees().coinbase_tip, U256::from(777));
    assert_eq!(facts.fee_payer(), carol().address());
    assert_eq!(facts.cost(0, &prices), U256::from(777), "the sender prepays the tip only");
    assert_eq!(facts.cost(1, &prices), execution_fees(&head(), &raw, gas, 10 * GWEI));
    assert!(checked.reads().account(carol().address()).is_some());
}

#[test]
fn open_payers_are_recovered() {
    let tx = TxBase { payer: Some(TxBaseConstants::OPEN_PAYER), ..base_tx() };
    let payer_auth = k1(&carol(), tx.payer_signature_hash(alice().address()));
    let sender_auth = k1(&alice(), tx.sender_signature_hash());
    let signed = TxBaseSigned::new(tx, sender_auth.into(), payer_auth.into());
    assert_eq!(accept(submit(encode(signed))).facts().fee_payer(), carol().address());
}

#[test]
fn named_senders_sign_with_their_own_key() {
    let tx = TxBase { sender: Some(alice().address()), ..base_tx() };
    let signed = |signer: &PrivateKeySigner| {
        TxBaseSigned::new(tx.clone(), named_k1(signer, tx.sender_signature_hash()), Bytes::new())
    };
    assert_eq!(accept(submit(encode(signed(&alice())))).facts().sender(), alice().address());
    assert_eq!(
        refuse(submit(encode(signed(&carol())))),
        Invalid::Auth(TxAuthError::SignerMismatch)
    );
}

/// A nonce key other than the account nonce and nonce-free is a nonce channel, which the pool
/// refuses for good, before recovering any signature.
#[test]
fn nonce_channels_are_refused() {
    for nonce_key in [U256::from(1), TxBaseConstants::NONCE_KEY_MAX - U256::from(1)] {
        assert_eq!(
            refuse(submit(encode(eoa(TxBase { nonce_key, ..base_tx() })))),
            Invalid::NonceKey
        );
    }
    let tx = TxBase { nonce_key: U256::from(1), ..base_tx() };
    let garbage = TxBaseSigned::new(tx, Bytes::from(vec![1; 65]), Bytes::new());
    assert_eq!(refuse(submit(encode(garbage))), Invalid::NonceKey);
}

/// A nonce-free transaction is consumed by its one-time id, until the last millisecond
/// before `valid_before`, which must be within the nonce manager's expiry window.
#[test]
fn nonce_free_transactions_use_their_one_time_id() {
    let window = TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW;
    let nonce_free = |valid_before| TxBase {
        nonce_key: TxBaseConstants::NONCE_KEY_MAX,
        valid_before,
        ..base_tx()
    };
    let tx = nonce_free(NOW_MS + window);
    let id = tx.replay_id(alice().address());
    let checked = accept(submit(encode(eoa(tx))));
    assert_eq!(checked.facts().slot(), Slot::Once(id));
    assert_eq!(checked.facts().window(), Window { first_ms: 0, last_ms: NOW_MS + window - 1 });

    let too_far = submit(encode(eoa(nonce_free(NOW_MS + window + 1))));
    assert_eq!(retry_with(&head(), &funded(), too_far.clone()), Retryable::NonceFreeExpiryTooFar);
    let later = Head::new(HEAD, NOW_MS + 1, BLOCK_GAS, BaseUpgrade::Everest, l1_fees()).unwrap();
    assert!(run(&later, &funded(), too_far).is_ok(), "a later head accepts it");
    let malformed = Invalid::Window(TxBaseTimestampError::NonceFreeMalformed);
    assert_eq!(refuse(submit(encode(eoa(nonce_free(0))))), malformed);
    let sequenced = TxBase { nonce_sequence: 1, ..nonce_free(NOW_MS + 1_000) };
    assert_eq!(refuse(submit(encode(eoa(sequenced)))), malformed);
}

/// A nonce a block already consumed is refused for good by the check, for every type that
/// takes the account nonce; a nonce-free transaction takes none.
#[test]
fn a_consumed_nonce_is_refused() {
    let mut state = funded();
    state.set_nonce(alice().address(), 4);
    let classic = |nonce| submit(sign(&alice(), TxEip1559 { nonce, ..eip1559() }));
    assert_eq!(
        refuse_with(&check(), &head(), &state, classic(3)),
        Invalid::NonceTooLow { nonce: 3, next: 4 }
    );
    assert!(run(&head(), &state, classic(4)).is_ok());
    let base = |nonce_sequence| submit(encode(eoa(TxBase { nonce_sequence, ..base_tx() })));
    assert_eq!(
        refuse_with(&check(), &head(), &state, base(3)),
        Invalid::NonceTooLow { nonce: 3, next: 4 }
    );
    assert!(run(&head(), &state, base(4)).is_ok());
    let nonce_free = TxBase {
        nonce_key: TxBaseConstants::NONCE_KEY_MAX,
        valid_before: NOW_MS + 1_000,
        ..base_tx()
    };
    assert!(run(&head(), &state, submit(encode(eoa(nonce_free)))).is_ok());
}

#[test]
fn recorded_one_time_ids_are_refused_until_they_expire() {
    let tx = TxBase {
        nonce_key: TxBaseConstants::NONCE_KEY_MAX,
        valid_before: NOW_MS + 1_000,
        ..base_tx()
    };
    let seen = NonceManagerSlots::expiring_nonce_seen_slot(tx.replay_id(alice().address()));
    let raw = encode(eoa(tx));
    let mut state = funded();
    state.set_storage(NonceManagerSlots::ADDRESS, seen, U256::from(NOW_MS + 1));
    assert_eq!(refuse_with(&check(), &head(), &state, submit(raw.clone())), Invalid::Replayed);
    state.set_storage(NonceManagerSlots::ADDRESS, seen, U256::from(NOW_MS));
    assert!(run(&head(), &state, submit(raw)).is_ok());
}

#[test]
fn delegations() {
    let delegation = vec![AccountChange::Delegation(Delegation { target: BOB })];
    let tx = TxBase { account_changes: delegation, ..base_tx() };
    let raw = encode(eoa(tx.clone()));
    let mut state = funded();
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(Address::repeat_byte(0xdd).as_slice());
    state.set_code(alice().address(), designator.into());
    assert!(
        run(&head(), &state, submit(raw.clone())).is_ok(),
        "a delegation replaces a delegation"
    );
    state.set_code(alice().address(), Bytes::from_static(&[0x60, 0x00]));
    assert_eq!(refuse_with(&check(), &head(), &state, submit(raw)), Invalid::DelegationOverCode);
    let nonce_free =
        TxBase { nonce_key: TxBaseConstants::NONCE_KEY_MAX, valid_before: NOW_MS + 1_000, ..tx };
    assert_eq!(
        refuse(submit(encode(eoa(nonce_free)))),
        Invalid::Nonce(NonceError::DelegationRequiresProtocolNonce)
    );
}

#[test]
fn base_transaction_rules() {
    let refuse_tx = |tx: TxBase| refuse(submit(encode(eoa(tx))));
    let jovian = head_at(BaseUpgrade::Jovian);
    assert_eq!(
        retry_with(&jovian, &funded(), submit(encode(eoa(base_tx())))),
        Retryable::TypeNotActive
    );
    assert_eq!(
        refuse_tx(TxBase { chain_id: 1, ..base_tx() }),
        Invalid::Static(TxBaseStaticError::ChainIdMismatch)
    );
    assert_eq!(
        refuse_tx(TxBase { max_priority_fee_per_gas: 11 * GWEI, ..base_tx() }),
        Invalid::Static(TxBaseStaticError::TipAboveFeeCap)
    );
    assert_eq!(
        refuse_tx(TxBase { nonce_sequence: u64::MAX, ..base_tx() }),
        Invalid::NonceSaturated
    );
    assert_eq!(refuse_tx(TxBase { gas_limit: 21_000, ..base_tx() }), Invalid::IntrinsicGasTooLow);
    assert_eq!(
        refuse_tx(TxBase {
            valid_after: NOW_MS + 2_000,
            valid_before: NOW_MS + 1_000,
            ..base_tx()
        }),
        Invalid::Facts(FactsError::EmptyWindow)
    );
    let unsigned_payer = TxBaseSigned::new(
        base_tx(),
        k1(&alice(), base_tx().sender_signature_hash()).into(),
        Bytes::from_static(&[1]),
    );
    assert_eq!(
        refuse(submit(encode(unsigned_payer))),
        Invalid::Structure(TxBaseStructuralError::MalformedPayerAuth)
    );
}

/// The per-transaction gas cap applies to what the payer can be charged, the gas limit plus
/// the payer authentication, as in execution.
#[test]
fn the_gas_cap_includes_payer_authentication() {
    let cap = 16_777_216;
    let signed = sponsored(TxBase { gas_limit: cap, ..base_tx() }, &carol());
    let payer_auth_cost = IntrinsicGas::compute(&signed, alice().address()).payer_auth_cost;
    assert_eq!(
        refuse(submit(encode(signed))),
        Invalid::GasAboveTxCap { gas: cap + payer_auth_cost, cap }
    );
    assert!(
        run(&head(), &funded(), submit(encode(eoa(TxBase { gas_limit: cap, ..base_tx() }))))
            .is_ok()
    );
}

/// A forwarded Base transaction is still authorized, and must name the sender it authorizes.
#[test]
fn forwarded_base_transactions_are_authorized() {
    let raw = encode(eoa(base_tx()));
    let forwarded = |sender| Submission { sender: Some(sender), ..submit(raw.clone()) };
    assert_eq!(accept(forwarded(alice().address())).facts().sender(), alice().address());
    assert_eq!(refuse(forwarded(BOB)), Invalid::SenderMismatch);
}

// Validity predicates.

fn predicates() -> Vec<Predicate> {
    vec![
        Predicate::Balance {
            address: Address::repeat_byte(0x22),
            op: Op::Ge,
            value: U256::from(10),
        },
        Predicate::Nonce { address: Address::repeat_byte(0x23), op: Op::Eq, value: U256::from(1) },
        Predicate::Storage {
            address: Address::repeat_byte(0x33),
            slot: U256::from(7),
            mask: U256::from(0xff),
            op: Op::Eq,
            value: U256::from(1),
        },
        Predicate::BlockNumber { op: Op::Le, value: U256::from(20) },
    ]
}

/// Predicates become conditions in the validity budget, and the check reads every key they
/// name at its head.
#[test]
fn predicates_become_conditions_with_their_reads() {
    let mut state = funded();
    state.fund(Address::repeat_byte(0x22), U256::from(11));
    state.set_storage(Address::repeat_byte(0x33), U256::from(7), U256::from(0x101));
    for raw in [sign(&alice(), eip1559()), encode(eoa(base_tx()))] {
        let validity = Validity { predicates: predicates(), signature: None };
        let checked = run(&head(), &state, Submission { raw, sender: None, validity }).unwrap();
        assert_eq!(checked.facts().budget(), Budget::Validity);
        assert!(!checked.facts().preds().is_empty());
        let reads = checked.reads();
        assert_eq!(
            reads.account(Address::repeat_byte(0x22)).map(|state| state.balance),
            Some(U256::from(11))
        );
        assert_eq!(reads.account(Address::repeat_byte(0x23)), Some(&AccountState::default()));
        let slot = StorageSlot { address: Address::repeat_byte(0x33), slot: U256::from(7) };
        assert_eq!(reads.storage, vec![(slot, U256::from(0x101))]);
        assert_eq!(checked.tx().validity().predicates, predicates());
    }
}

/// Predicates must expire within the window, measured from the next block: one with no block
/// bound would wait in the pool until evicted.
#[test]
fn predicates_without_a_near_block_bound_are_refused() {
    let funds = Predicate::Balance { address: Address::ZERO, op: Op::Ge, value: U256::from(1) };
    let with = |predicates| Submission {
        validity: Validity { predicates, signature: None },
        ..submit(sign(&alice(), eip1559()))
    };
    assert_eq!(refuse(with(vec![funds])), Invalid::Validity(ValidityError::MissingExpiry));
    let window = Validity::MAX_EXPIRY_SECS * 1_000 / head().block_interval_ms();
    let late = HEAD.number + 1 + window + 1;
    let late = Predicate::BlockNumber { op: Op::Le, value: U256::from(late) };
    assert_eq!(
        retry_with(&head(), &funded(), with(vec![funds, late])),
        Retryable::ValidityExpiryTooFar { index: 1 }
    );
}

/// Malformed predicates are refused at their position.
#[test]
fn malformed_predicates_are_refused() {
    let flashblock = Predicate::FlashblockIndex { op: Op::Le, value: U256::from(3) };
    let validity = Validity { predicates: vec![predicates()[0], flashblock], signature: None };
    let submission = Submission { validity, ..submit(sign(&alice(), eip1559())) };
    assert_eq!(refuse(submission), Invalid::Validity(ValidityError::FlashblockIndex { index: 1 }));
    let expiry = predicates()[3];
    let never = Predicate::BlockNumber { op: Op::Gt, value: U256::from(20) };
    let validity = Validity { predicates: vec![expiry, never], signature: None };
    let submission = Submission { validity, ..submit(sign(&alice(), eip1559())) };
    assert_eq!(refuse(submission), Invalid::Facts(FactsError::NeverHolds));
}

/// A node requiring signed predicates verifies the sender's signature over them and the
/// transaction hash, except from a trusted caller (the ingress or a peer).
#[test]
fn signed_predicates() {
    let node = Check::new(CheckConfig {
        signature_mode: ValiditySignatureMode::Required,
        ..CheckConfig::new(CHAIN_ID)
    });
    let state = funded();
    for (signed_by, raw) in
        [(alice(), sign(&alice(), eip1559())), (alice(), encode(eoa(base_tx())))]
    {
        let hash = *BasePooledTransaction::decode_2718_exact(&raw).unwrap().hash();
        let digest = Validity::signing_hash(CHAIN_ID, hash, &predicates());
        let signature = signed_by.sign_hash_sync(&digest).unwrap();
        let with = |signature| Submission {
            validity: Validity { predicates: predicates(), signature },
            ..submit(raw.clone())
        };
        assert!(check_with(&node, &head(), &state, with(Some(signature))).is_ok());
        assert_eq!(
            refuse_with(&node, &head(), &state, with(None)),
            Invalid::Validity(ValidityError::MissingSignature)
        );
        let forged = carol().sign_hash_sync(&digest).unwrap();
        assert_eq!(
            refuse_with(&node, &head(), &state, with(Some(forged))),
            Invalid::Validity(ValidityError::InvalidSignature)
        );
        let forwarded = Submission { sender: Some(alice().address()), ..with(Some(forged)) };
        assert!(
            check_with(&node, &head(), &state, forwarded).is_ok(),
            "trusted forwards are not re-verified"
        );
    }
}

/// State that cannot be read: a check that gets past its stateless rules fails on it.
struct Unreadable;

impl State for Unreadable {
    fn account(&self, _address: Address) -> Result<AccountState, StateError> {
        Err(StateError("unreadable".into()))
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Err(StateError("unreadable".into()))
    }

    fn storage(&self, _slot: StorageSlot) -> Result<U256, StateError> {
        Err(StateError("unreadable".into()))
    }
}

/// State whose storage cannot be read.
struct NoStorage(MemoryState);

impl State for NoStorage {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        self.0.account(address)
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        self.0.code(address)
    }

    fn storage(&self, _slot: StorageSlot) -> Result<U256, StateError> {
        Err(StateError("unreadable".into()))
    }
}

/// The funds rule comes before the predicates' subjects are read, so a transaction nobody pays
/// for costs no storage read.
#[test]
fn funds_come_before_predicate_reads() {
    let validity = Validity { predicates: predicates(), signature: None };
    let submission = Submission { validity, ..submit(sign(&alice(), eip1559())) };
    assert!(matches!(
        check().check(&head(), &NoStorage(MemoryState::default()), submission),
        Err(CheckError::Retryable(Retryable::InsufficientFunds { .. }))
    ));
}

/// State in which only Alice's account can be read.
struct OnlyAlice(MemoryState);

impl State for OnlyAlice {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        if address != alice().address() {
            return Err(StateError("unreadable".into()));
        }
        self.0.account(address)
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        self.0.code(address)
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        self.0.storage(slot)
    }
}

/// The sender's funds come before an EIP-7702 transaction's authorities are recovered and
/// read, so a transaction its sender cannot pay for costs no signature recovery.
#[test]
fn funds_come_before_authorities() {
    let raw = sign(&alice(), eip7702(vec![authorization(&carol(), CHAIN_ID)]));
    assert!(matches!(
        check().check(&head(), &OnlyAlice(MemoryState::default()), submit(raw.clone())),
        Err(CheckError::Retryable(Retryable::InsufficientFunds { .. }))
    ));
    assert!(
        matches!(
            check().check(&head(), &OnlyAlice(funded()), submit(raw)),
            Err(CheckError::State(_))
        ),
        "a funded sender's authorities are read"
    );
}

/// The predicates' signature is verified before any state read, so a forged one costs no read.
#[test]
fn predicate_signatures_are_verified_before_state() {
    let node = Check::new(CheckConfig {
        signature_mode: ValiditySignatureMode::Required,
        ..CheckConfig::new(CHAIN_ID)
    });
    for raw in [sign(&alice(), eip1559()), encode(eoa(base_tx()))] {
        let hash = *BasePooledTransaction::decode_2718_exact(&raw).unwrap().hash();
        let digest = Validity::signing_hash(CHAIN_ID, hash, &predicates());
        let forged = carol().sign_hash_sync(&digest).unwrap();
        let submission = Submission {
            validity: Validity { predicates: predicates(), signature: Some(forged) },
            ..submit(raw)
        };
        assert!(matches!(
            node.check(&head(), &Unreadable, submission),
            Err(CheckError::Invalid(Invalid::Validity(ValidityError::InvalidSignature)))
        ));
    }
}

// The stateless part, and funds.

/// The rules that need neither head nor state come first, so a transaction that breaks one of
/// them and a rule of the head is refused for good: an unauthorized Base transaction or an
/// empty EIP-7702 authorization list before their fork, and a forged predicate signature on a
/// transaction above the block gas limit.
#[test]
fn stateless_rules_come_before_the_head() {
    let tx = TxBase { sender: Some(alice().address()), ..base_tx() };
    let forged =
        TxBaseSigned::new(tx.clone(), named_k1(&carol(), tx.sender_signature_hash()), Bytes::new());
    let jovian = head_at(BaseUpgrade::Jovian);
    assert_eq!(
        refuse_with(&check(), &jovian, &funded(), submit(encode(forged))),
        Invalid::Auth(TxAuthError::SignerMismatch)
    );
    let holocene = head_at(BaseUpgrade::Holocene);
    assert_eq!(
        refuse_with(&check(), &holocene, &funded(), submit(sign(&alice(), eip7702(Vec::new())))),
        Invalid::EmptyAuthorizationList
    );
    let node = Check::new(CheckConfig {
        signature_mode: ValiditySignatureMode::Required,
        ..CheckConfig::new(CHAIN_ID)
    });
    let raw = sign(&alice(), TxEip1559 { gas_limit: BLOCK_GAS + 1, ..eip1559() });
    let hash = *BasePooledTransaction::decode_2718_exact(&raw).unwrap().hash();
    let digest = Validity::signing_hash(CHAIN_ID, hash, &predicates());
    let validity = Validity {
        predicates: predicates(),
        signature: Some(carol().sign_hash_sync(&digest).unwrap()),
    };
    assert_eq!(
        refuse_with(&node, &head(), &funded(), Submission { validity, ..submit(raw) }),
        Invalid::Validity(ValidityError::InvalidSignature)
    );
}

/// An account that cannot pay for the transaction alone at the head is refused for now, with
/// what it holds and what the transaction can take; the sponsor of a Base transaction is held
/// to its fees, and a balance of exactly the cost is enough.
#[test]
fn accounts_that_cannot_pay_are_refused_for_now() {
    let raw = sign(&alice(), eip1559());
    let needed = execution_fees(&head(), &raw, 50_000, 10 * GWEI) + U256::from(1_000);
    let mut state = MemoryState::default();
    state.fund(alice().address(), needed - U256::from(1));
    assert_eq!(
        retry_with(&head(), &state, submit(raw.clone())),
        Retryable::InsufficientFunds {
            account: alice().address(),
            needed,
            available: needed - U256::from(1),
        }
    );
    state.fund(alice().address(), needed);
    assert!(run(&head(), &state, submit(raw)).is_ok());

    let signed = sponsored(base_tx(), &carol());
    let gas = 200_000 + IntrinsicGas::compute(&signed, alice().address()).payer_auth_cost;
    let raw = encode(signed);
    let mut state = MemoryState::default();
    assert!(
        matches!(
            retry_with(&head(), &state, submit(raw.clone())),
            Retryable::InsufficientFunds { account, .. } if account == carol().address()
        ),
        "the sender owes no tip, the sponsor its fees"
    );
    state.fund(carol().address(), execution_fees(&head(), &raw, gas, 10 * GWEI));
    assert!(run(&head(), &state, submit(raw)).is_ok());
}
