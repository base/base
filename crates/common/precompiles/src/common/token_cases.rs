// Anvil/Hardhat account 0 — well-known test key, never used in production.
const PRIVATE_KEY: [u8; 32] =
    alloy_primitives::hex!("ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

/// Grants `role` to `account` and keeps the admin member-count consistent.
fn grant(tok: &mut Tok, role: B256, account: Address) {
    tok.accounting_mut().set_role(role, account, true).unwrap();
    let next = tok.accounting().role_member_count(role).unwrap() + U256::ONE;
    tok.accounting_mut().set_role_member_count(role, next).unwrap();
}

/// Credits `account` with `amount` and grows total supply to match.
fn fund(tok: &mut Tok, account: Address, amount: U256) {
    let bal = tok.accounting().balance_of(account).unwrap();
    tok.accounting_mut().set_balance(account, bal + amount).unwrap();
    let supply = tok.accounting().total_supply().unwrap();
    tok.accounting_mut().set_total_supply(supply + amount).unwrap();
}

fn last_event_sig(tok: &Tok) -> B256 {
    tok.accounting().events.last().unwrap().topics()[0]
}

fn anvil_owner() -> Address {
    let key = SigningKey::from_slice(&PRIVATE_KEY).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
}

/// Produces a validly-signed `PermitArgs` for the token's current domain and `owner` nonce.
fn signed_permit(
    tok: &Tok,
    owner: Address,
    spender: Address,
    value: U256,
    deadline: U256,
) -> PermitArgs {
    let domain_sep = LOGIC.domain_separator(tok, CHAIN_ID).unwrap();
    let nonce = tok.accounting().nonce(owner).unwrap();
    let mut args =
        PermitArgs { owner, spender, value, deadline, v: 0, r: B256::ZERO, s: B256::ZERO };
    let signing_hash = args.signing_hash(domain_sep, nonce);
    let key = SigningKey::from_slice(&PRIVATE_KEY).unwrap();
    let (sig, recid) = key.sign_prehash_recoverable(signing_hash.as_slice()).unwrap();
    let bytes = sig.to_bytes();
    args.r = B256::from_slice(&bytes[..32]);
    args.s = B256::from_slice(&bytes[32..]);
    args.v = if recid.is_y_odd() { 28 } else { 27 };
    args
}

// --- transfer ---

#[test]
fn transfer_moves_balance_and_emits_transfer() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(30u64), true).unwrap();
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(70u64));
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
    assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
}

#[test]
fn transfer_reverts_when_paused() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(10u64));
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::TRANSFER], true).unwrap();
    let err = LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(1u64), true).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ContractPaused {
            feature: IB20::PausableFeature::TRANSFER,
        })
    );
}

// --- transfer_from ---

#[test]
fn transfer_from_decrements_finite_allowance() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(40u64)).unwrap();
    LOGIC.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
    assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(10u64));
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
}

#[test]
fn transfer_from_infinite_allowance_is_not_decremented() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    tok.accounting_mut().set_allowance(ALICE, BOB, U256::MAX).unwrap();
    LOGIC.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
    assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::MAX);
}

// --- approve ---

#[test]
fn approve_sets_allowance_and_emits() {
    let mut tok = token();
    LOGIC.approve(&mut tok, ALICE, BOB, U256::from(50u64)).unwrap();
    assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(50u64));
    assert_eq!(last_event_sig(&tok), IB20::Approval::SIGNATURE_HASH);
}

#[test]
fn mint_reverts_over_supply_cap() {
    let mut tok = token();
    tok.accounting_mut().set_supply_cap(U256::from(50u64)).unwrap();
    let err = LOGIC.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::SupplyCapExceeded {
            cap: U256::from(50u64),
            attempted: U256::from(100u64),
        })
    );
}

#[test]
fn burn_blocked_destroys_from_unauthorized_account() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::TransferSender.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
    LOGIC.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(40u64), true).unwrap();
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
    assert_eq!(last_event_sig(&tok), IB20::BurnedBlocked::SIGNATURE_HASH);
}

// --- roles ---

#[test]
fn grant_role_privileged_grants_and_emits() {
    let mut tok = token();
    LOGIC.grant_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
    assert!(tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
    assert_eq!(last_event_sig(&tok), IB20::RoleGranted::SIGNATURE_HASH);
}

#[test]
fn revoke_last_admin_is_rejected() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN);
    let err = LOGIC
        .revoke_role(&mut tok, ADMIN, B20TokenRole::DefaultAdmin.id(), ADMIN, true)
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
}

#[test]
fn grant_role_unchecked_bumps_admin_count() {
    let mut tok = token();
    LOGIC.grant_role_unchecked(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN).unwrap();
    assert!(tok.accounting().has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
    assert_eq!(
        tok.accounting().role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(),
        U256::ONE
    );
}

// --- policy ---

#[test]
fn update_policy_sets_new_id() {
    let mut tok = token();
    tok.policy_storage_mut().create_existing_policy(7);
    LOGIC.update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 7, true).unwrap();
    assert_eq!(tok.accounting().policy_id(B20PolicyType::TransferSender.id()).unwrap(), 7);
}

#[test]
fn policy_id_rejects_unsupported_scope() {
    let tok = token();
    let scope = B256::repeat_byte(0xEE);
    let err = LOGIC.policy_id(&tok, scope).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
    );
}

// --- permit ---

#[test]
fn permit_sets_allowance_and_increments_nonce() {
    let mut tok = token();
    let owner = anvil_owner();
    let args = signed_permit(&tok, owner, BOB, U256::from(500u64), U256::MAX);
    LOGIC.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();
    assert_eq!(tok.accounting().allowance(owner, BOB).unwrap(), U256::from(500u64));
    assert_eq!(tok.accounting().nonce(owner).unwrap(), U256::ONE);
}

#[test]
fn permit_reverts_when_expired() {
    let mut tok = token();
    let owner = anvil_owner();
    let args = signed_permit(&tok, owner, BOB, U256::from(1u64), U256::from(10u64));
    let err = LOGIC.permit(&mut tok, CHAIN_ID, U256::from(11u64), args).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ExpiredSignature { deadline: U256::from(10u64) })
    );
}

#[test]
fn is_initialized_reflects_storage() {
    let mut tok = token();
    assert!(LOGIC.is_initialized(&tok).unwrap());
    tok.accounting_mut().initialized = false;
    assert!(!LOGIC.is_initialized(&tok).unwrap());
}

/// Pins this version's frozen EIP-712 domain typehash to the exact type string it must hash.
/// The constant is duplicated per version so each fork's wire surface stays independently
/// frozen; without this check a typo in one copy would silently change that version's digest.
#[test]
fn domain_typehash_matches_eip712_domain_type() {
    let domain_type =
        b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
    assert_eq!(super::DOMAIN_TYPEHASH, keccak256(domain_type));
    assert_eq!(super::VERSION, b"1");
}
