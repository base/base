//! The two token traits have the same operations but distinct concrete token types.
//! Bind only the operations used in these cases, leaving the production traits independent.
use alloc::{vec, vec::Vec};

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::SolEvent;
use base_precompile_storage::{BasePrecompileError, Result};
use k256::ecdsa::SigningKey;

use crate::{
    Asset, B20AssetToken, B20PolicyType, B20StablecoinToken, B20TokenRole, B20Variant,
    FakePolicyAccounting, IB20, InMemoryTokenAccounting, PermitArgs, PolicyRegistryStorage,
    Stablecoin, Token, TokenAccounting, macros::test_group,
};

pub(crate) const ADMIN: Address = Address::repeat_byte(0xAD);
pub(crate) const ALICE: Address = Address::repeat_byte(0xA1);
pub(crate) const BOB: Address = Address::repeat_byte(0xB0);
pub(crate) const MEMO: B256 = B256::repeat_byte(0x77);
pub(crate) const CHAIN_ID: u64 = 8453;

pub(crate) struct Cases<L, T> {
    pub(crate) logic: L,
    pub(crate) token: fn() -> T,
    pub(crate) address: Address,
}

// The token type distinguishes the two blanket implementations, even if the same
// logic type were to implement both production traits.
macro_rules! token_ops {
    ($($op:ident($($arg:ident: $ty:ty),*) -> $out:ty;)+) => {
        pub(crate) trait TokenOps {
            type Tok;
            $(fn $op(&self, $($arg: $ty),*) -> Result<$out>;)+
        }

        impl<L: Asset<InMemoryTokenAccounting, FakePolicyAccounting>> TokenOps for Cases<L, AssetToken> {
            type Tok = AssetToken;
            $(fn $op(&self, $($arg: $ty),*) -> Result<$out> {
                Asset::$op(&self.logic, $($arg),*)
            })+
        }

        impl<L: Stablecoin<InMemoryTokenAccounting, FakePolicyAccounting>> TokenOps for Cases<L, StableToken> {
            type Tok = StableToken;
            $(fn $op(&self, $($arg: $ty),*) -> Result<$out> {
                Stablecoin::$op(&self.logic, $($arg),*)
            })+
        }
    };
}

type AssetToken = B20AssetToken<InMemoryTokenAccounting, FakePolicyAccounting>;
type StableToken = B20StablecoinToken<InMemoryTokenAccounting, FakePolicyAccounting>;

token_ops! {
    transfer(t: &mut Self::Tok, caller: Address, to: Address, amount: U256, privileged: bool) -> ();
    transfer_from(t: &mut Self::Tok, caller: Address, from: Address, to: Address, amount: U256, privileged: bool) -> ();
    approve(t: &mut Self::Tok, caller: Address, spender: Address, amount: U256) -> ();
    mint(t: &mut Self::Tok, caller: Address, to: Address, amount: U256, privileged: bool) -> ();
    burn_blocked(t: &mut Self::Tok, caller: Address, from: Address, amount: U256, privileged: bool) -> ();
    seize_with_memo(t: &mut Self::Tok, caller: Address, from: Address, to: Address, amount: U256, memo: B256) -> ();
    pause(t: &mut Self::Tok, caller: Address, features: Vec<IB20::PausableFeature>, privileged: bool) -> ();
    grant_role(t: &mut Self::Tok, caller: Address, role: B256, account: Address, privileged: bool) -> ();
    revoke_role(t: &mut Self::Tok, caller: Address, role: B256, account: Address, privileged: bool) -> ();
    grant_role_unchecked(t: &mut Self::Tok, role: B256, account: Address, sender: Address) -> ();
    update_policy(t: &mut Self::Tok, caller: Address, scope: B256, id: u64, privileged: bool) -> ();
    policy_id(t: &Self::Tok, scope: B256) -> u64;
    permit(t: &mut Self::Tok, chain_id: u64, now: U256, args: PermitArgs) -> ();
    domain_separator(t: &Self::Tok, chain_id: u64) -> B256;
    is_initialized(t: &Self::Tok) -> bool;
}

// Anvil/Hardhat account 0 — well-known test key, never used in production.
const PRIVATE_KEY: [u8; 32] =
    alloy_primitives::hex!("ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

/// Grants `role` to `account` and keeps the admin member-count consistent.
pub(crate) fn grant(
    tok: &mut impl Token<Accounting = InMemoryTokenAccounting>,
    role: B256,
    account: Address,
) {
    tok.accounting_mut().set_role(role, account, true).unwrap();
    let next = tok.accounting().role_member_count(role).unwrap() + U256::ONE;
    tok.accounting_mut().set_role_member_count(role, next).unwrap();
}

/// Credits `account` with `amount` and grows total supply to match.
pub(crate) fn fund(
    tok: &mut impl Token<Accounting = InMemoryTokenAccounting>,
    account: Address,
    amount: U256,
) {
    let bal = tok.accounting().balance_of(account).unwrap();
    tok.accounting_mut().set_balance(account, bal + amount).unwrap();
    let supply = tok.accounting().total_supply().unwrap();
    tok.accounting_mut().set_total_supply(supply + amount).unwrap();
}

pub(crate) fn last_event_sig(tok: &impl Token<Accounting = InMemoryTokenAccounting>) -> B256 {
    tok.accounting().events.last().unwrap().topics()[0]
}

pub(crate) fn anvil_owner() -> Address {
    let key = SigningKey::from_slice(&PRIVATE_KEY).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
}

/// Pins this version's frozen EIP-712 domain typehash to the exact type string it must hash.
/// The constant is duplicated per version so each fork's wire surface stays independently
/// frozen; without this check a typo in one copy would silently change that version's digest.
pub(crate) fn check_domain(hash: B256, version: &[u8]) {
    let domain_type =
        b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
    assert_eq!(hash, keccak256(domain_type));
    assert_eq!(version, b"1");
}

// --- seize ---

/// Points `SEIZE_EXEMPT_POLICY` at the always-block policy, making every account seizable.
pub(crate) fn make_seizable(tok: &mut impl Token<Accounting = InMemoryTokenAccounting>) {
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::SeizeExempt.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
}

pub(crate) fn event_sigs(tok: &impl Token<Accounting = InMemoryTokenAccounting>) -> Vec<B256> {
    tok.accounting().events.iter().map(|e| e.topics()[0]).collect()
}

/// Returns a B-20 address other than the fixture token.
pub(crate) fn other_b20_address() -> Address {
    B20Variant::compute_address_for_discriminant(ALICE, u8::MAX, B256::repeat_byte(0x42)).0
}

impl<L, T> Cases<L, T>
where
    Self: TokenOps<Tok = T>,
    T: Token<Accounting = InMemoryTokenAccounting, PolicyAccounting = FakePolicyAccounting>,
{
    pub(crate) fn seize_ignores_receiver_policy_on_to(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // A normal transfer to BOB would revert on this; seize does not consult it.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::TransferReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    pub(crate) fn seize_reverts_when_receiver_policy_forbids(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::SeizeReceiver.id(),
                policyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            })
        );
    }

    pub(crate) fn seize_unset_receiver_policy_allows_any_destination(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_RECEIVER_POLICY left unset => ALWAYS_ALLOW => any destination is allowed.
        self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    pub(crate) fn seize_succeeds_with_configured_receiver_policy_allow(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_ALLOW_ID,
            )
            .unwrap();
        self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    pub(crate) fn seize_requires_role(&self) {
        let mut tok = (self.token)();
        make_seizable(&mut tok);
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ADMIN,
                neededRole: B20TokenRole::Seize.id(),
            })
        );
    }

    /// Produces a validly-signed `PermitArgs` for the token's current domain and `owner` nonce.
    pub(crate) fn signed_permit(
        &self,
        tok: &T,
        owner: Address,
        spender: Address,
        value: U256,
        deadline: U256,
    ) -> PermitArgs {
        let domain_sep = self.domain_separator(tok, CHAIN_ID).unwrap();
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

    pub(crate) fn transfer_moves_balance_and_emits_transfer(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        self.transfer(&mut tok, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(70u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    pub(crate) fn transfer_reverts_when_paused(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(10u64));
        self.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::TRANSFER], true).unwrap();
        let err = self.transfer(&mut tok, ALICE, BOB, U256::from(1u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::TRANSFER,
            })
        );
    }

    // --- transfer_from ---

    pub(crate) fn transfer_from_decrements_finite_allowance(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(40u64)).unwrap();
        self.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(10u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
    }

    pub(crate) fn transfer_from_infinite_allowance_is_not_decremented(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::MAX).unwrap();
        self.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::MAX);
    }

    // --- approve ---

    pub(crate) fn approve_sets_allowance_and_emits(&self) {
        let mut tok = (self.token)();
        self.approve(&mut tok, ALICE, BOB, U256::from(50u64)).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(50u64));
        assert_eq!(last_event_sig(&tok), IB20::Approval::SIGNATURE_HASH);
    }

    pub(crate) fn mint_reverts_over_supply_cap(&self) {
        let mut tok = (self.token)();
        tok.accounting_mut().set_supply_cap(U256::from(50u64)).unwrap();
        let err = self.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::SupplyCapExceeded {
                cap: U256::from(50u64),
                attempted: U256::from(100u64),
            })
        );
    }

    pub(crate) fn burn_blocked_destroys_from_unauthorized_account(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::TransferSender.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        self.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(40u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(last_event_sig(&tok), IB20::BurnedBlocked::SIGNATURE_HASH);
    }

    // --- roles ---

    pub(crate) fn grant_role_privileged_grants_and_emits(&self) {
        let mut tok = (self.token)();
        self.grant_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
        assert!(tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
        assert_eq!(last_event_sig(&tok), IB20::RoleGranted::SIGNATURE_HASH);
    }

    pub(crate) fn revoke_last_admin_is_rejected(&self) {
        let mut tok = (self.token)();
        grant(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN);
        let err = self
            .revoke_role(&mut tok, ADMIN, B20TokenRole::DefaultAdmin.id(), ADMIN, true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
    }

    pub(crate) fn grant_role_unchecked_bumps_admin_count(&self) {
        let mut tok = (self.token)();
        self.grant_role_unchecked(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN, self.address)
            .unwrap();
        assert!(tok.accounting().has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
        assert_eq!(
            tok.accounting().role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(),
            U256::ONE
        );
    }

    // --- policy ---

    pub(crate) fn update_policy_sets_new_id(&self) {
        let mut tok = (self.token)();
        tok.policy_storage_mut().create_existing_policy(7);
        self.update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 7, true).unwrap();
        assert_eq!(tok.accounting().policy_id(B20PolicyType::TransferSender.id()).unwrap(), 7);
    }

    pub(crate) fn policy_id_rejects_unsupported_scope(&self) {
        let tok = (self.token)();
        let scope = B256::repeat_byte(0xEE);
        let err = self.policy_id(&tok, scope).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
        );
    }

    // --- permit ---

    pub(crate) fn permit_sets_allowance_and_increments_nonce(&self) {
        let mut tok = (self.token)();
        let owner = anvil_owner();
        let args = self.signed_permit(&tok, owner, BOB, U256::from(500u64), U256::MAX);
        self.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();
        assert_eq!(tok.accounting().allowance(owner, BOB).unwrap(), U256::from(500u64));
        assert_eq!(tok.accounting().nonce(owner).unwrap(), U256::ONE);
    }

    pub(crate) fn permit_reverts_when_expired(&self) {
        let mut tok = (self.token)();
        let owner = anvil_owner();
        let args = self.signed_permit(&tok, owner, BOB, U256::from(1u64), U256::from(10u64));
        let err = self.permit(&mut tok, CHAIN_ID, U256::from(11u64), args).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ExpiredSignature { deadline: U256::from(10u64) })
        );
    }

    pub(crate) fn is_initialized_reflects_storage(&self) {
        let mut tok = (self.token)();
        assert!(self.is_initialized(&tok).unwrap());
        tok.accounting_mut().initialized = false;
        assert!(!self.is_initialized(&tok).unwrap());
    }

    pub(crate) fn mint_unprivileged_requires_mint_role(&self) {
        let mut tok = (self.token)();
        let err = self.mint(&mut tok, ALICE, BOB, U256::from(1u64), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );
    }

    pub(crate) fn seize_reverts_on_zero_receiver(&self) {
        let mut tok = (self.token)();
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        let err = self
            .seize_with_memo(&mut tok, ADMIN, ALICE, Address::ZERO, U256::from(1u64), MEMO)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn transfer_reverts_on_zero_receiver(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(10u64));
        let err =
            self.transfer(&mut tok, ALICE, Address::ZERO, U256::from(1u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn seize_moves_balance_and_emits_transfer_memo_event(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        let supply = tok.accounting().total_supply().unwrap();

        self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(40u64), MEMO).unwrap();

        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(40u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), supply, "seize is a transfer");
        assert_eq!(
            event_sigs(&tok),
            vec![
                IB20::Transfer::SIGNATURE_HASH,
                IB20::Memo::SIGNATURE_HASH,
                IB20::Seized::SIGNATURE_HASH,
            ]
        );
    }

    pub(crate) fn seize_reverts_when_account_not_seizable(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_EXEMPT_POLICY unset => ALWAYS_ALLOW => ALICE authorized (exempt) => not seizable.
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
    }

    pub(crate) fn seize_reverts_on_zero_from(&self) {
        let mut tok = (self.token)();
        // A non-default `SeizeExempt` (here ALWAYS_BLOCK via `make_seizable`) treats the zero
        // address as seizable, so without the `from != 0` guard a zero-amount seize from the zero
        // address would emit a misleading `Transfer(0x0, to, 0)` that indexers read as a mint.
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = self
            .seize_with_memo(&mut tok, ADMIN, Address::ZERO, BOB, U256::ZERO, MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
        assert!(
            event_sigs(&tok).is_empty(),
            "no misleading Transfer/Memo/Seized on a rejected zero-from seize"
        );
    }

    pub(crate) fn seize_reverts_on_self_seize(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = self
            .seize_with_memo(&mut tok, ADMIN, ALICE, ALICE, U256::from(1u64), MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: ALICE }));
        assert_eq!(
            tok.accounting().balance_of(ALICE).unwrap(),
            U256::from(100u64),
            "balance unchanged"
        );
        assert!(
            event_sigs(&tok).is_empty(),
            "no misleading Transfer/Memo/Seized on a rejected self-seize"
        );
    }

    pub(crate) fn seize_exempt_policy_beats_receiver_policy(&self) {
        let mut tok = (self.token)();
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_EXEMPT unset => ALICE not seizable; SEIZE_RECEIVER blocks BOB. Exempt check fires first.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
    }

    pub(crate) fn seize_receiver_policy_beats_balance(&self) {
        let mut tok = (self.token)();
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // ALICE is seizable and has zero balance, but the receiver policy forbids BOB first.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::SeizeReceiver.id(),
                policyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            })
        );
    }

    pub(crate) fn seize_reverts_when_seize_paused(&self) {
        let mut tok = (self.token)();
        make_seizable(&mut tok);
        self.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
        let err =
            self.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::SEIZE
            })
        );
    }

    pub(crate) fn permit_charges_metered_hashing_and_fixed_recovery(&self) {
        let mut tok = (self.token)();
        let owner = anvil_owner();
        let args = self.signed_permit(&tok, owner, BOB, U256::from(500u64), U256::MAX);

        // `signed_permit` computes the domain separator during setup, so measure deltas.
        let keccak_before = tok.accounting().keccak_charges.get();
        let gas_before = tok.accounting().gas_deducted.get();

        self.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();

        // domain separator (name, version, encoded) + signing digest (struct hash, digest) = 5.
        assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5);
        // Fixed ECRECOVER-comparable recovery charge, applied exactly once.
        assert_eq!(tok.accounting().gas_deducted.get() - gas_before, PermitArgs::RECOVER_GAS);
    }

    pub(crate) fn caught_revert_permit_loop_charges_each_iteration(&self) {
        let mut tok = (self.token)();
        let owner = anvil_owner();
        // Realistic DoS shape: a valid, recoverable signature but an unrelated `owner`, so every
        // call performs the full EIP-712 hashing and secp256k1 recovery and then reverts
        // `InvalidSigner` (before the nonce is bumped, so the same args replays each iteration).
        let mut args = self.signed_permit(&tok, owner, BOB, U256::from(1u64), U256::MAX);
        args.owner = Address::repeat_byte(0xcc);

        const ITERATIONS: u64 = 8;
        let keccak_before = tok.accounting().keccak_charges.get();
        let gas_before = tok.accounting().gas_deducted.get();
        for _ in 0..ITERATIONS {
            assert!(self.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).is_err());
        }

        // A caught-revert loop no longer runs for free: hashing and recovery metering scale
        // linearly with the number of calls.
        assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5 * ITERATIONS);
        assert_eq!(
            tok.accounting().gas_deducted.get() - gas_before,
            PermitArgs::RECOVER_GAS * ITERATIONS
        );
    }

    pub(crate) fn transfer_reverts_on_token_receiver(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(10u64));

        let err = self.transfer(&mut tok, ALICE, self.address, U256::from(1u64), true).unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: self.address })
        );
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(10u64));
    }

    pub(crate) fn transfer_allows_another_b20_receiver(&self) {
        let mut tok = (self.token)();
        let receiver = other_b20_address();
        fund(&mut tok, ALICE, U256::from(10u64));

        self.transfer(&mut tok, ALICE, receiver, U256::from(1u64), true).unwrap();

        assert_eq!(tok.accounting().balance_of(receiver).unwrap(), U256::ONE);
    }

    // Executor, then sender, then receiver. Each call allows the account the previous gate
    // checks, so the next PolicyForbids names the next gate.
    pub(crate) fn transfer_policy_order_executor_then_sender_then_receiver(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(100));

        // Counters 0 and 1 are reserved for ALWAYS_ALLOW / ALWAYS_BLOCK sentinels.
        const EXECUTOR_POLICY: u64 = (1u64 << 56) | 3;
        const SENDER_POLICY: u64 = (1u64 << 56) | 4;
        const RECEIVER_POLICY: u64 = (1u64 << 56) | 5;

        tok.accounting_mut()
            .set_policy_id(B20PolicyType::TransferExecutor.id(), EXECUTOR_POLICY)
            .unwrap();
        tok.accounting_mut()
            .set_policy_id(B20PolicyType::TransferSender.id(), SENDER_POLICY)
            .unwrap();
        tok.accounting_mut()
            .set_policy_id(B20PolicyType::TransferReceiver.id(), RECEIVER_POLICY)
            .unwrap();

        let err = self.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: EXECUTOR_POLICY,
            })
        );

        tok.policy_storage_mut().allow(EXECUTOR_POLICY, ALICE);
        let err = self.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferSender.id(),
                policyId: SENDER_POLICY,
            })
        );

        tok.policy_storage_mut().allow(SENDER_POLICY, ALICE);
        let err = self.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferReceiver.id(),
                policyId: RECEIVER_POLICY,
            })
        );
    }

    pub(crate) fn transfer_from_reverts_on_token_receiver_before_allowance(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, ALICE, U256::from(10u64));

        let err = self
            .transfer_from(&mut tok, BOB, ALICE, self.address, U256::from(1u64), true)
            .unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: self.address })
        );
    }

    pub(crate) fn mint_reverts_on_token_receiver(&self) {
        let mut tok = (self.token)();

        let err = self.mint(&mut tok, ADMIN, self.address, U256::from(1u64), true).unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: self.address })
        );
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::ZERO);
    }

    pub(crate) fn seize_reverts_on_token_receiver_before_sender_validation(&self) {
        let mut tok = (self.token)();
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = self
            .seize_with_memo(&mut tok, ADMIN, Address::ZERO, self.address, U256::from(1u64), MEMO)
            .unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: self.address })
        );
    }

    pub(crate) fn seize_can_recover_a_balance_from_the_token_address(&self) {
        let mut tok = (self.token)();
        fund(&mut tok, self.address, U256::from(10u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        self.seize_with_memo(&mut tok, ADMIN, self.address, BOB, U256::from(10u64), MEMO).unwrap();

        assert_eq!(tok.accounting().balance_of(self.address).unwrap(), U256::ZERO);
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
    }
}

test_group!(
    seize_receiver_tests,
    seize_ignores_receiver_policy_on_to,
    seize_reverts_when_receiver_policy_forbids,
    seize_unset_receiver_policy_allows_any_destination,
    seize_succeeds_with_configured_receiver_policy_allow,
    seize_requires_role,
);

test_group!(
    token_tests,
    transfer_moves_balance_and_emits_transfer,
    transfer_reverts_when_paused,
    transfer_from_decrements_finite_allowance,
    transfer_from_infinite_allowance_is_not_decremented,
    approve_sets_allowance_and_emits,
    mint_reverts_over_supply_cap,
    burn_blocked_destroys_from_unauthorized_account,
    grant_role_privileged_grants_and_emits,
    revoke_last_admin_is_rejected,
    grant_role_unchecked_bumps_admin_count,
    update_policy_sets_new_id,
    policy_id_rejects_unsupported_scope,
    permit_sets_allowance_and_increments_nonce,
    permit_reverts_when_expired,
    is_initialized_reflects_storage,
);

test_group!(
    token_v2_plus_tests,
    seize_moves_balance_and_emits_transfer_memo_event,
    seize_reverts_when_account_not_seizable,
    seize_reverts_on_zero_from,
    seize_reverts_on_self_seize,
    seize_exempt_policy_beats_receiver_policy,
    seize_receiver_policy_beats_balance,
    seize_reverts_when_seize_paused,
    permit_charges_metered_hashing_and_fixed_recovery,
    caught_revert_permit_loop_charges_each_iteration,
);

test_group!(
    token_v3_tests,
    transfer_reverts_on_token_receiver,
    transfer_allows_another_b20_receiver,
    transfer_policy_order_executor_then_sender_then_receiver,
    transfer_from_reverts_on_token_receiver_before_allowance,
    mint_reverts_on_token_receiver,
    seize_reverts_on_token_receiver_before_sender_validation,
    seize_can_recover_a_balance_from_the_token_address,
);
