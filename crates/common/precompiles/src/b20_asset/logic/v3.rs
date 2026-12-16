//! Version 3 of the asset B-20 precompile logic, activated at Denim.
//!
//! V3 is a self-contained copy of V2 that enforces `TRANSFER_EXECUTOR_POLICY` on every transfer
//! path. Every other method carries V2's verbatim body; V3 does not call into V2. Storage is
//! append-only, so a token created under V1 or V2 upgrades in place with no migration.

use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};

use alloy_primitives::{Address, B256, FixedBytes, U256, b256};
use alloy_sol_types::{SolEvent, SolValue};
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    Asset, AssetAccounting, B20_MAX_SUPPLY_CAP, B20AssetStorage, B20AssetToken, B20CreditRecipient,
    B20CreditRecipientStrategy, B20Guards, B20PausableFeature, B20PolicyType, B20TokenRole,
    Eip712Domain, IB20, IB20Asset, NonZeroAddress, PermitArgs, PolicyAccounting, Token,
    TransferPolicyIds,
};

/// `keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)")`
const DOMAIN_TYPEHASH: B256 =
    b256!("8b73c3c69bb8fe3d512ecc4cf759cc79239f7b179b0ffacaa9a75d522b39400f");

/// EIP-712 domain version string pinned to `"1"`.
const VERSION: &[u8] = b"1";

/// Third asset B-20 implementation. Activated at Denim; applies the transfer-executor policy to
/// every transfer path on top of the frozen V2 surface.
#[derive(Debug, Default, Clone, Copy)]
pub struct AssetV3;

/// One token movement: `caller` sends `amount` from `from` to `to`.
///
/// `from` is [`NonZeroAddress`] and `to` is [`B20CreditRecipient`], so callers validate their
/// asymmetric sender/receiver rules (and choose the typed revert) before any policy SLOAD.
/// `policies` carries all three transfer policy ids pre-read from their shared slot; `Some`
/// enforces them (unprivileged path), `None` skips them (factory-privileged path).
struct TokenTransfer<'a> {
    caller: Address,
    from: NonZeroAddress,
    to: B20CreditRecipient,
    amount: U256,
    policies: Option<&'a TransferPolicyIds>,
}

impl AssetV3 {
    const PAUSABLE_FEATURES: &[IB20::PausableFeature] = &[
        IB20::PausableFeature::TRANSFER,
        IB20::PausableFeature::MINT,
        IB20::PausableFeature::BURN,
        IB20::PausableFeature::SEIZE,
    ];

    /// Role identifier for asset operators: `keccak256("OPERATOR_ROLE")`.
    ///
    /// Asset-specific (not part of [`B20TokenRole`]); kept inherent to V3 so it stays frozen with
    /// this version. Required for `announce` and `updateMultiplier`.
    pub(crate) const OPERATOR_ROLE: B256 =
        b256!("97667070c54ef182b0f5858b034beac1b6f3089aa2d3188bb1e8929f4fa9b929");

    /// Upper bound the multiplier setters accept: `type(uint128).max`. With supply capped at
    /// `type(uint128).max`, a `uint128` multiplier keeps `balance * multiplier` inside `uint256`,
    /// so balance-derived reads never overflow. Single source of truth for the setter guards and
    /// the `MAX_UI_MULTIPLIER()` getter.
    pub const MAX_UI_MULTIPLIER: U256 = U256::from_limbs([u64::MAX, u64::MAX, 0, 0]);

    /// Balance-moving core of `transfer`/`transferFrom`, without the pause check.
    fn transfer_inner<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20AssetToken<S, A>,
        transfer: TokenTransfer<'_>,
    ) -> Result<()> {
        let from = transfer.from.get();
        let to = transfer.to.get();
        if let Some(policies) = transfer.policies {
            B20Guards::ensure_authorized_by_id(
                token,
                B20PolicyType::TransferExecutor.id(),
                policies.executor,
                transfer.caller,
            )?;
            let should_check_sender_policy =
                transfer.caller != from || policies.executor != policies.sender;
            if should_check_sender_policy {
                B20Guards::ensure_authorized_by_id(
                    token,
                    B20PolicyType::TransferSender.id(),
                    policies.sender,
                    from,
                )?;
            }
            B20Guards::ensure_authorized_by_id(
                token,
                B20PolicyType::TransferReceiver.id(),
                policies.receiver,
                to,
            )?;
        }
        self.move_balance(token, from, to, transfer.amount)
    }

    /// Debits `from`, credits `to`, and emits `Transfer(from, to, amount)`.
    ///
    /// The shared balance-move primitive: no policy, allowance, pause, or zero-address checks —
    /// callers apply their own guards first. Both [`Self::transfer_inner`] and the seize path use
    /// this, so seize never has to reuse the policy-bearing `transfer_inner` (nor the factory
    /// privileged bypass).
    fn move_balance<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20AssetToken<S, A>,
        from: Address,
        to: Address,
        amount: U256,
    ) -> Result<()> {
        let from_balance = token.accounting().balance_of(from)?;
        if from_balance < amount {
            return Err(BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: from,
                balance: from_balance,
                needed: amount,
            }));
        }
        let new_from_balance =
            from_balance.checked_sub(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        token.accounting_mut().set_balance(from, new_from_balance)?;
        let to_balance = token.accounting().balance_of(to)?;
        let new_to_balance =
            to_balance.checked_add(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        token.accounting_mut().set_balance(to, new_to_balance)?;
        token.accounting_mut().emit_event(IB20::Transfer { from, to, amount }.encode_log_data())
    }

    /// Supply-reducing core of the burn operations, without pause or role checks.
    fn burn_inner<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20AssetToken<S, A>,
        from: Address,
        amount: U256,
    ) -> Result<()> {
        let balance = token.accounting().balance_of(from)?;
        if balance < amount {
            return Err(BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: from,
                balance,
                needed: amount,
            }));
        }
        token.accounting_mut().set_balance(from, balance - amount)?;
        let supply = token.accounting().total_supply()?;
        let new_supply =
            supply.checked_sub(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        token.accounting_mut().set_total_supply(new_supply)?;
        token
            .accounting_mut()
            .emit_event(IB20::Transfer { from, to: Address::ZERO, amount }.encode_log_data())
    }

    /// Revokes `role` from `account` without checking caller authorization.
    fn revoke_role_unchecked<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20AssetToken<S, A>,
        role: B256,
        account: Address,
        sender: Address,
    ) -> Result<()> {
        if !token.accounting().has_role(role, account)? {
            return Ok(());
        }
        token.accounting_mut().set_role(role, account, false)?;
        if role == B20TokenRole::DefaultAdmin.id() {
            let current = token.accounting().role_member_count(role)?;
            let next =
                current.checked_sub(U256::ONE).ok_or_else(BasePrecompileError::under_overflow)?;
            token.accounting_mut().set_role_member_count(role, next)?;
        }
        token
            .accounting_mut()
            .emit_event(IB20::RoleRevoked { role, account, sender }.encode_log_data())
    }

    /// Ensures role-admin mutations are still reachable.
    fn ensure_role_admin_mutations_available<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &B20AssetToken<S, A>,
        caller: Address,
    ) -> Result<()> {
        let admin_role = B20TokenRole::DefaultAdmin.id();
        if token.accounting().role_member_count(admin_role)? == U256::ZERO {
            return Err(BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: caller,
                neededRole: admin_role,
            }));
        }
        Ok(())
    }

    /// Ensures `policy_scope` names a built-in B-20 policy slot available on the V3 (Denim) common
    /// surface, which retains the Cobalt seize scopes (`SEIZE_EXEMPT_POLICY` / `SEIZE_RECEIVER_POLICY`) on top
    /// of V1.
    ///
    /// The match is exhaustive on purpose: a policy scope added to `B20PolicyType` for a future fork
    /// must not silently widen this frozen V3 surface — it should fail to compile until V3's stance
    /// on it is decided explicitly.
    fn ensure_supported_policy_type(policy_scope: B256) -> Result<()> {
        match B20PolicyType::from_id(policy_scope) {
            Some(
                B20PolicyType::TransferSender
                | B20PolicyType::TransferReceiver
                | B20PolicyType::TransferExecutor
                | B20PolicyType::MintReceiver
                | B20PolicyType::SeizeExempt
                | B20PolicyType::SeizeReceiver,
            ) => Ok(()),
            None => Err(BasePrecompileError::revert(IB20::UnsupportedPolicyType {
                policyScope: policy_scope,
            })),
        }
    }

    /// Ensures the caller holds the asset operator role (unless privileged).
    fn ensure_operator_role<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &B20AssetToken<S, A>,
        caller: Address,
        privileged: bool,
    ) -> Result<()> {
        if privileged { Ok(()) } else { B20Guards::ensure_role(token, caller, Self::OPERATOR_ROLE) }
    }

    /// Ensures the caller holds the metadata role (unless privileged).
    fn ensure_metadata_role<S: AssetAccounting, A: PolicyAccounting>(
        &self,
        token: &B20AssetToken<S, A>,
        caller: Address,
        privileged: bool,
    ) -> Result<()> {
        if privileged {
            Ok(())
        } else {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Metadata)
        }
    }
}

impl<S: AssetAccounting, A: PolicyAccounting> Asset<S, A> for AssetV3 {
    fn transfer(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::TRANSFER)?;
        let to = B20CreditRecipientStrategy::ExcludingZeroAndSelf
            .recipient(to, token.token_address())
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }))?;
        let from = NonZeroAddress::new(caller)
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidSender { sender: caller }))?;
        if privileged {
            return self
                .transfer_inner(token, TokenTransfer { caller, from, to, amount, policies: None });
        }
        let policies = token.accounting().transfer_policy_ids()?;
        self.transfer_inner(
            token,
            TokenTransfer { caller, from, to, amount, policies: Some(&policies) },
        )
    }

    fn transfer_from(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        from: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::TRANSFER)?;
        // Validate before allowance / transfer-policy-id SLOADs.
        let to = B20CreditRecipientStrategy::ExcludingZeroAndSelf
            .recipient(to, token.token_address())
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }))?;
        let from = NonZeroAddress::new(from)
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidSender { sender: from }))?;
        let allowance = token.accounting().allowance(from.get(), caller)?;
        let is_infinite = allowance == U256::MAX;
        if !is_infinite && allowance < amount {
            return Err(BasePrecompileError::revert(IB20::InsufficientAllowance {
                spender: caller,
                allowance,
                needed: amount,
            }));
        }
        if privileged {
            self.transfer_inner(token, TokenTransfer { caller, from, to, amount, policies: None })?;
        } else {
            // One SLOAD fetches all transfer policy ids for the shared transfer checks.
            let policies = token.accounting().transfer_policy_ids()?;
            self.transfer_inner(
                token,
                TokenTransfer { caller, from, to, amount, policies: Some(&policies) },
            )?;
        }
        if is_infinite {
            return Ok(());
        }
        token.accounting_mut().set_allowance(from.get(), caller, allowance - amount)
    }

    fn approve(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        spender: Address,
        amount: U256,
    ) -> Result<()> {
        if caller == Address::ZERO {
            return Err(BasePrecompileError::revert(IB20::InvalidApprover { approver: caller }));
        }
        if spender == Address::ZERO {
            return Err(BasePrecompileError::revert(IB20::InvalidSpender { spender }));
        }
        token.accounting_mut().set_allowance(caller, spender, amount)?;
        token
            .accounting_mut()
            .emit_event(IB20::Approval { owner: caller, spender, amount }.encode_log_data())
    }

    fn emit_memo(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        memo: B256,
    ) -> Result<()> {
        token.accounting_mut().emit_event(IB20::Memo { caller, memo }.encode_log_data())
    }

    fn mint(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::MINT)?;
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Mint)?;
        }
        B20CreditRecipientStrategy::ExcludingZeroAndSelf
            .recipient(to, token.token_address())
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }))?;
        B20Guards::ensure_policy_type(token, B20PolicyType::MintReceiver, to)?;
        let supply = token.accounting().total_supply()?;
        let cap = token.accounting().supply_cap()?;
        let new_supply =
            supply.checked_add(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        if new_supply > cap {
            return Err(BasePrecompileError::revert(IB20::SupplyCapExceeded {
                cap,
                attempted: new_supply,
            }));
        }
        token.accounting_mut().set_total_supply(new_supply)?;
        let to_balance = token.accounting().balance_of(to)?;
        let new_balance =
            to_balance.checked_add(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        token.accounting_mut().set_balance(to, new_balance)?;
        token
            .accounting_mut()
            .emit_event(IB20::Transfer { from: Address::ZERO, to, amount }.encode_log_data())
    }

    fn burn(&self, token: &mut B20AssetToken<S, A>, caller: Address, amount: U256) -> Result<()> {
        // Self-burn: `from == caller`, never factory-privileged.
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::BURN)?;
        B20Guards::ensure_token_role(token, caller, B20TokenRole::Burn)?;
        self.burn_inner(token, caller, amount)
    }

    fn burn_blocked(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        from: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::BURN)?;
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::BurnBlocked)?;
        }
        B20Guards::ensure_blocked(token, from)?;
        self.burn_inner(token, from, amount)?;
        token
            .accounting_mut()
            .emit_event(IB20::BurnedBlocked { caller, from, amount }.encode_log_data())
    }

    fn seize_with_memo(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        from: Address,
        to: Address,
        amount: U256,
        memo: B256,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::SEIZE)?;
        B20Guards::ensure_token_role(token, caller, B20TokenRole::Seize)?;
        // A valid recipient guards against a disguised burn or a balance stranded on this token;
        // `from != 0` guards against a disguised mint, matching `transfer_inner`.
        B20CreditRecipientStrategy::ExcludingZeroAndSelf
            .recipient(to, token.token_address())
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }))?;
        if from == Address::ZERO {
            return Err(BasePrecompileError::revert(IB20::InvalidSender { sender: from }));
        }
        if from == to {
            return Err(BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }));
        }
        B20Guards::ensure_seizable(token, from)?;
        // Gate the destination like `mint` gates `MintReceiver`: an unset scope is always-allow, so a
        // treasury need not be allowlisted by default.
        B20Guards::ensure_policy_type(token, B20PolicyType::SeizeReceiver, to)?;
        self.move_balance(token, from, to, amount)?;
        // `Memo` must immediately follow the `Transfer` (from `move_balance`), before `Seized`.
        self.emit_memo(token, caller, memo)?;
        token
            .accounting_mut()
            .emit_event(IB20::Seized { caller, from, to, amount }.encode_log_data())
    }

    fn pause(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        features: Vec<IB20::PausableFeature>,
        privileged: bool,
    ) -> Result<()> {
        for feature in &features {
            B20PausableFeature::ensure_one_of(*feature, Self::PAUSABLE_FEATURES)?;
        }
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Pause)?;
        }
        if features.is_empty() {
            return Err(BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
        }
        let mut next = token.accounting().paused()?;
        for feature in &features {
            next |= B20PausableFeature::mask(*feature);
        }
        token.accounting_mut().set_paused(next)?;
        token
            .accounting_mut()
            .emit_event(IB20::Paused { updater: caller, features }.encode_log_data())
    }

    fn unpause(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        features: Vec<IB20::PausableFeature>,
        privileged: bool,
    ) -> Result<()> {
        for feature in &features {
            B20PausableFeature::ensure_one_of(*feature, Self::PAUSABLE_FEATURES)?;
        }
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Unpause)?;
        }
        if features.is_empty() {
            return Err(BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
        }
        let mut next = token.accounting().paused()?;
        for feature in &features {
            next &= !B20PausableFeature::mask(*feature);
        }
        token.accounting_mut().set_paused(next)?;
        token
            .accounting_mut()
            .emit_event(IB20::Unpaused { updater: caller, features }.encode_log_data())
    }

    fn update_supply_cap(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        new_cap: U256,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::DefaultAdmin)?;
        }
        let supply = token.accounting().total_supply()?;
        if new_cap < supply || new_cap > B20_MAX_SUPPLY_CAP {
            return Err(BasePrecompileError::revert(IB20::InvalidSupplyCap {
                currentSupply: supply,
                proposedCap: new_cap,
            }));
        }
        let old = token.accounting().supply_cap()?;
        token.accounting_mut().set_supply_cap(new_cap)?;
        token.accounting_mut().emit_event(
            IB20::SupplyCapUpdated { updater: caller, oldSupplyCap: old, newSupplyCap: new_cap }
                .encode_log_data(),
        )
    }

    fn update_name(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        name: String,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Metadata)?;
        }
        token.accounting_mut().set_name(name.clone())?;
        token
            .accounting_mut()
            .emit_event(IB20::NameUpdated { updater: caller, newName: name }.encode_log_data())?;
        token.accounting_mut().emit_event(IB20::EIP712DomainChanged {}.encode_log_data())
    }

    fn update_symbol(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        symbol: String,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Metadata)?;
        }
        token.accounting_mut().set_symbol(symbol.clone())?;
        token.accounting_mut().emit_event(
            IB20::SymbolUpdated { updater: caller, newSymbol: symbol }.encode_log_data(),
        )
    }

    fn update_contract_uri(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        uri: String,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Metadata)?;
        }
        token.accounting_mut().set_contract_uri(uri)?;
        token.accounting_mut().emit_event(IB20::ContractURIUpdated {}.encode_log_data())
    }

    fn grant_role(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        role: B256,
        account: Address,
        privileged: bool,
    ) -> Result<()> {
        if role == B20TokenRole::DefaultAdmin.id() || !privileged {
            self.ensure_role_admin_mutations_available(token, caller)?;
        }
        if !privileged {
            let admin = token.accounting().role_admin(role)?;
            B20Guards::ensure_role(token, caller, admin)?;
        }
        self.grant_role_unchecked(token, role, account, caller)
    }

    fn grant_role_unchecked(
        &self,
        token: &mut B20AssetToken<S, A>,
        role: B256,
        account: Address,
        sender: Address,
    ) -> Result<()> {
        if token.accounting().has_role(role, account)? {
            return Ok(());
        }
        token.accounting_mut().set_role(role, account, true)?;
        if role == B20TokenRole::DefaultAdmin.id() {
            let current = token.accounting().role_member_count(role)?;
            let next =
                current.checked_add(U256::ONE).ok_or_else(BasePrecompileError::under_overflow)?;
            token.accounting_mut().set_role_member_count(role, next)?;
        }
        token
            .accounting_mut()
            .emit_event(IB20::RoleGranted { role, account, sender }.encode_log_data())
    }

    fn revoke_role(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        role: B256,
        account: Address,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            self.ensure_role_admin_mutations_available(token, caller)?;
            let admin = token.accounting().role_admin(role)?;
            B20Guards::ensure_role(token, caller, admin)?;
        }
        if role == B20TokenRole::DefaultAdmin.id()
            && token.accounting().has_role(role, account)?
            && token.accounting().role_member_count(role)? == U256::ONE
        {
            return Err(BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
        }
        self.revoke_role_unchecked(token, role, account, caller)
    }

    fn renounce_role(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        role: B256,
        confirmation: Address,
    ) -> Result<()> {
        if confirmation != caller {
            return Err(BasePrecompileError::revert(IB20::AccessControlBadConfirmation {}));
        }
        if role == B20TokenRole::DefaultAdmin.id()
            && token.accounting().has_role(role, caller)?
            && token.accounting().role_member_count(role)? == U256::ONE
        {
            return Err(BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
        }
        self.revoke_role_unchecked(token, role, caller, caller)
    }

    fn renounce_last_admin(&self, token: &mut B20AssetToken<S, A>, caller: Address) -> Result<()> {
        let admin_role = B20TokenRole::DefaultAdmin.id();
        B20Guards::ensure_role(token, caller, admin_role)?;
        if token.accounting().role_member_count(admin_role)? != U256::ONE {
            return Err(BasePrecompileError::revert(IB20::NotSoleAdmin {}));
        }
        self.revoke_role_unchecked(token, admin_role, caller, caller)?;
        token
            .accounting_mut()
            .emit_event(IB20::LastAdminRenounced { previousAdmin: caller }.encode_log_data())
    }

    fn set_role_admin(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        role: B256,
        new_admin_role: B256,
        privileged: bool,
    ) -> Result<()> {
        let previous_admin_role = token.accounting().role_admin(role)?;
        if !privileged {
            self.ensure_role_admin_mutations_available(token, caller)?;
            B20Guards::ensure_role(token, caller, previous_admin_role)?;
        }
        token.accounting_mut().set_role_admin(role, new_admin_role)?;
        token.accounting_mut().emit_event(
            IB20::RoleAdminChanged {
                role,
                previousAdminRole: previous_admin_role,
                newAdminRole: new_admin_role,
            }
            .encode_log_data(),
        )
    }

    fn update_policy(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        policy_scope: B256,
        new_policy_id: u64,
        privileged: bool,
    ) -> Result<()> {
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::DefaultAdmin)?;
        }
        Self::ensure_supported_policy_type(policy_scope)?;
        if !token.policy().policy_exists(token.policy_storage(), new_policy_id)? {
            return Err(BasePrecompileError::revert(IB20::PolicyNotFound {
                policyId: new_policy_id,
            }));
        }
        let old_policy_id = token.accounting().policy_id(policy_scope)?;
        token.accounting_mut().set_policy_id(policy_scope, new_policy_id)?;
        token.accounting_mut().emit_event(
            IB20::PolicyUpdated {
                policyScope: policy_scope,
                oldPolicyId: old_policy_id,
                newPolicyId: new_policy_id,
            }
            .encode_log_data(),
        )
    }

    fn permit(
        &self,
        token: &mut B20AssetToken<S, A>,
        chain_id: u64,
        now: U256,
        args: PermitArgs,
    ) -> Result<()> {
        if now > args.deadline {
            return Err(BasePrecompileError::revert(IB20::ExpiredSignature {
                deadline: args.deadline,
            }));
        }
        let domain_sep = self.domain_separator(token, chain_id)?;
        let nonce = token.accounting().nonce(args.owner)?;
        let signing_hash = args.metered_signing_hash(token.accounting(), domain_sep, nonce)?;
        let recovered = args.metered_recover_signer(token.accounting(), signing_hash)?;
        PermitArgs::validate_recovered_address(recovered, args.owner)?;
        token.accounting_mut().increment_nonce(args.owner)?;
        self.approve(token, args.owner, args.spender, args.value)
    }

    // --- Asset-specific mutations ---

    /// Instantaneous failsafe. Writes the current multiplier immediately, clearing any pending
    /// update and (for a still-live schedule) emitting `UIMultiplierUpdateCancelled`. Emits BOTH
    /// the deprecated V1 `MultiplierUpdated` event (kept for backward compatibility with existing
    /// indexers) and the ERC-8056 `UIMultiplierUpdated` event.
    fn update_multiplier(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        new_multiplier: U256,
        privileged: bool,
    ) -> Result<()> {
        let now = token.accounting().timestamp()?;
        self.ensure_operator_role(token, caller, privileged)?;
        if new_multiplier.is_zero() || new_multiplier > Self::MAX_UI_MULTIPLIER {
            return Err(BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
        }
        let pending_multiplier = U256::from(token.accounting().pending_multiplier()?);
        let pending_effective_at = U256::from(token.accounting().pending_effective_at()?);
        let live_pending = pending_effective_at > now;

        let old = self.effective_multiplier(token)?;
        token.accounting_mut().set_multiplier(new_multiplier)?;
        if pending_effective_at != U256::ZERO {
            token.accounting_mut().clear_pending_multiplier_and_effective_at()?;
        }
        if live_pending {
            token.accounting_mut().emit_event(
                IB20Asset::UIMultiplierUpdateCancelled {
                    cancelledMultiplier: pending_multiplier,
                    cancelledEffectiveAt: pending_effective_at,
                }
                .encode_log_data(),
            )?;
        }
        // Emit the deprecated V1 event alongside the ERC-8056 event so indexers watching the legacy
        // `MultiplierUpdated` topic keep working through the transition.
        token.accounting_mut().emit_event(
            IB20Asset::MultiplierUpdated { multiplier: new_multiplier }.encode_log_data(),
        )?;
        token.accounting_mut().emit_event(
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: old,
                newMultiplier: new_multiplier,
                effectiveAtTimestamp: now,
            }
            .encode_log_data(),
        )
    }

    fn update_extra_metadata(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        key: String,
        value: String,
        privileged: bool,
    ) -> Result<()> {
        self.ensure_metadata_role(token, caller, privileged)?;
        if key.is_empty() {
            return Err(BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
        }
        token.accounting_mut().set_extra_metadata_value(key.as_str(), value.clone())?;
        token
            .accounting_mut()
            .emit_event(IB20Asset::ExtraMetadataUpdated { key, value }.encode_log_data())
    }

    fn batch_mint(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        recipients: Vec<Address>,
        amounts: Vec<U256>,
        privileged: bool,
    ) -> Result<()> {
        // The pause and role guards below are the sole authorization gate for the batch: the inner
        // mints run privileged to avoid re-checking per recipient. Do not remove or conditionalize
        // these guards. Check order: PAUSE -> ROLE -> INPUT -> BUSINESS.
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::MINT)?;
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Mint)?;
        }
        if recipients.len() != amounts.len() {
            return Err(BasePrecompileError::revert(IB20Asset::LengthMismatch {
                leftLen: U256::from(recipients.len()),
                rightLen: U256::from(amounts.len()),
            }));
        }
        if recipients.is_empty() {
            return Err(BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
        }
        for (recipient, amount) in recipients.into_iter().zip(amounts) {
            self.mint(token, caller, recipient, amount, true)?;
        }
        Ok(())
    }

    fn begin_announce(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        id: String,
        description: String,
        uri: String,
        privileged: bool,
    ) -> Result<()> {
        self.ensure_operator_role(token, caller, privileged)?;
        if token.accounting().is_announcement_id_used(id.as_str())? {
            return Err(BasePrecompileError::revert(IB20Asset::AnnouncementIdAlreadyUsed { id }));
        }
        token.accounting_mut().mark_announcement_id_used(id.as_str())?;
        token
            .accounting_mut()
            .emit_event(IB20Asset::Announcement { caller, id, description, uri }.encode_log_data())
    }

    fn end_announce(&self, token: &mut B20AssetToken<S, A>, id: String) -> Result<()> {
        token.accounting_mut().emit_event(IB20Asset::EndAnnouncement { id }.encode_log_data())
    }

    // --- Computed reads ---

    fn is_paused(
        &self,
        token: &B20AssetToken<S, A>,
        feature: IB20::PausableFeature,
    ) -> Result<bool> {
        B20PausableFeature::ensure_one_of(feature, Self::PAUSABLE_FEATURES)?;
        Ok((token.accounting().paused()? & B20PausableFeature::mask(feature)) != U256::ZERO)
    }

    fn paused_features(&self, token: &B20AssetToken<S, A>) -> Result<Vec<IB20::PausableFeature>> {
        let paused = token.accounting().paused()?;
        let mut features = Vec::new();
        for feature in [
            IB20::PausableFeature::TRANSFER,
            IB20::PausableFeature::MINT,
            IB20::PausableFeature::BURN,
            IB20::PausableFeature::SEIZE,
        ] {
            if (paused & B20PausableFeature::mask(feature)) != U256::ZERO {
                features.push(feature);
            }
        }
        Ok(features)
    }

    fn policy_id(&self, token: &B20AssetToken<S, A>, policy_scope: B256) -> Result<u64> {
        Self::ensure_supported_policy_type(policy_scope)?;
        token.accounting().policy_id(policy_scope)
    }

    fn domain_separator(&self, token: &B20AssetToken<S, A>, chain_id: u64) -> Result<B256> {
        let name = token.accounting().name()?;
        let name_hash = token.accounting().metered_keccak256(name.as_bytes())?;
        let version_hash = token.accounting().metered_keccak256(VERSION)?;
        let encoded =
            (DOMAIN_TYPEHASH, name_hash, version_hash, U256::from(chain_id), token.token_address())
                .abi_encode();
        token.accounting().metered_keccak256(&encoded)
    }

    fn eip712_domain(&self, token: &B20AssetToken<S, A>, chain_id: u64) -> Result<Eip712Domain> {
        let name = token.accounting().name()?;
        Ok((
            // bits 0+1+2+3: name + version + chainId + verifyingContract
            FixedBytes::<1>::from([0x0f]),
            name,
            "1".to_string(),
            U256::from(chain_id),
            token.token_address(),
            B256::ZERO,
            vec![],
        ))
    }

    fn to_scaled_balance(&self, token: &B20AssetToken<S, A>, balance: U256) -> Result<U256> {
        let multiplier = self.effective_multiplier(token)?;
        let product =
            balance.checked_mul(multiplier).ok_or_else(BasePrecompileError::under_overflow)?;
        Ok(product / B20AssetStorage::WAD)
    }

    fn to_raw_balance(&self, token: &B20AssetToken<S, A>, balance: U256) -> Result<U256> {
        let multiplier = self.effective_multiplier(token)?;
        let product = balance
            .checked_mul(B20AssetStorage::WAD)
            .ok_or_else(BasePrecompileError::under_overflow)?;
        Ok(product / multiplier)
    }

    fn scaled_balance_of(&self, token: &B20AssetToken<S, A>, account: Address) -> Result<U256> {
        let balance = token.accounting().balance_of(account)?;
        self.to_scaled_balance(token, balance)
    }

    fn operator_role(&self) -> B256 {
        Self::OPERATOR_ROLE
    }

    // --- ERC-8056 scheduled multiplier (introduced at AssetV2, Cobalt) ---

    /// Lazy current multiplier: flips to a matured pending target once `now >= effectiveAt`.
    fn multiplier(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        self.effective_multiplier(token)
    }

    fn effective_multiplier(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        let now = token.accounting().timestamp()?;
        let effective_at = token.accounting().pending_effective_at()?;
        if effective_at != 0 && now >= U256::from(effective_at) {
            let pending = token.accounting().pending_multiplier()?;
            // Both setters reject zero, so a stored pending is never zero. Do not fall back to WAD:
            // the Solidity reference also returns the raw pending value.
            debug_assert!(pending != 0, "matured pending multiplier must be non-zero");
            return Ok(U256::from(pending));
        }
        token.accounting().multiplier()
    }

    fn ui_multiplier(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        self.multiplier(token)
    }

    fn new_ui_multiplier(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        let now = token.accounting().timestamp()?;
        let effective_at = token.accounting().pending_effective_at()?;
        if U256::from(effective_at) > now {
            return Ok(U256::from(token.accounting().pending_multiplier()?));
        }
        self.multiplier(token)
    }

    fn effective_at(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        Ok(U256::from(token.accounting().pending_effective_at()?))
    }

    fn balance_of_ui(&self, token: &B20AssetToken<S, A>, account: Address) -> Result<U256> {
        self.scaled_balance_of(token, account)
    }

    fn total_supply_ui(&self, token: &B20AssetToken<S, A>) -> Result<U256> {
        let multiplier = self.effective_multiplier(token)?;
        let supply = token.accounting().total_supply()?;
        let product =
            supply.checked_mul(multiplier).ok_or_else(BasePrecompileError::under_overflow)?;
        Ok(product / B20AssetStorage::WAD)
    }

    fn update_ui_multiplier(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        new_multiplier: U256,
        effective_at: U256,
        privileged: bool,
    ) -> Result<()> {
        let now = token.accounting().timestamp()?;
        self.ensure_operator_role(token, caller, privileged)?;
        if new_multiplier.is_zero() || new_multiplier > Self::MAX_UI_MULTIPLIER {
            return Err(BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
        }
        if effective_at <= now {
            return Err(BasePrecompileError::revert(IB20Asset::EffectiveAtInPast {
                effectiveAt: effective_at,
            }));
        }
        if effective_at > U256::from(u64::MAX) {
            return Err(BasePrecompileError::revert(IB20Asset::EffectiveAtTooFar {
                effectiveAt: effective_at,
            }));
        }

        let pending_effective_at = token.accounting().pending_effective_at()?;
        // A live pending blocks a new schedule.
        if U256::from(pending_effective_at) > now {
            return Err(BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists {
                effectiveAt: U256::from(pending_effective_at),
            }));
        }
        // Fold a matured pending into the current multiplier before overwriting it.
        if pending_effective_at != 0 {
            let matured = U256::from(token.accounting().pending_multiplier()?);
            token.accounting_mut().set_multiplier(matured)?;
        }

        let old = token.accounting().multiplier()?;
        // Narrowing is safe because the guards above enforce the storage field bounds.
        token
            .accounting_mut()
            .set_pending_and_effective_at(new_multiplier.to::<u128>(), effective_at.to::<u64>())?;
        token.accounting_mut().emit_event(
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: old,
                newMultiplier: new_multiplier,
                effectiveAtTimestamp: effective_at,
            }
            .encode_log_data(),
        )
    }

    fn cancel_ui_multiplier_update(
        &self,
        token: &mut B20AssetToken<S, A>,
        caller: Address,
        privileged: bool,
    ) -> Result<()> {
        let now = token.accounting().timestamp()?;
        self.ensure_operator_role(token, caller, privileged)?;
        let pending_multiplier = U256::from(token.accounting().pending_multiplier()?);
        let pending_effective_at = U256::from(token.accounting().pending_effective_at()?);
        // A pending maturing at exactly `now` has already taken effect and is not cancellable.
        if pending_effective_at <= now {
            return Err(BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
        }
        token.accounting_mut().clear_pending_multiplier_and_effective_at()?;
        token.accounting_mut().emit_event(
            IB20Asset::UIMultiplierUpdateCancelled {
                cancelledMultiplier: pending_multiplier,
                cancelledEffectiveAt: pending_effective_at,
            }
            .encode_log_data(),
        )
    }

    fn supports_interface(&self, interface_id: FixedBytes<4>) -> Result<bool> {
        Ok(interface_id == crate::ERC165_INTERFACE_ID
            || crate::ERC8056_INTERFACE_IDS.contains(&interface_id))
    }

    fn max_ui_multiplier(&self) -> Result<U256> {
        Ok(Self::MAX_UI_MULTIPLIER)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{
        string::{String, ToString},
        vec,
        vec::Vec,
    };

    use alloy_primitives::{Address, B256, FixedBytes, LogData, U256, keccak256};
    use alloy_sol_types::SolEvent;
    use base_precompile_storage::BasePrecompileError;
    use k256::ecdsa::SigningKey;

    use crate::{
        Asset, AssetAccounting, AssetV3, B20AssetStorage, B20AssetToken, B20PolicyType,
        B20TokenRole, B20Variant, FakePolicyAccounting, IB20, IB20Asset, InMemoryTokenAccounting,
        PermitArgs, PolicyRegistryStorage, PolicyVersion, Token, TokenAccounting,
    };

    const TOKEN: Address = Address::repeat_byte(0x21);
    const ADMIN: Address = Address::repeat_byte(0xAD);
    const ALICE: Address = Address::repeat_byte(0xA1);
    const BOB: Address = Address::repeat_byte(0xB0);
    const MEMO: B256 = B256::repeat_byte(0x77);
    const CHAIN_ID: u64 = 8453;
    const LOGIC: AssetV3 = AssetV3;

    include!("../../common/token_cases.rs");
    include!("asset_cases.rs");
    include!("asset_v2_plus_cases.rs");
    include!("../../common/token_v2_plus_cases.rs");
    include!("../../common/token_v3_cases.rs");
    include!("../../common/seize_receiver_cases.rs");

    #[test]
    fn transfer_reverts_on_zero_receiver() {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        let err =
            LOGIC.transfer(&mut tok, ALICE, Address::ZERO, U256::from(1u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    #[test]
    fn seize_reverts_on_zero_receiver() {
        let mut tok = token();
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        let err = LOGIC
            .seize_with_memo(&mut tok, ADMIN, ALICE, Address::ZERO, U256::from(1u64), MEMO)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    // --- role identifiers ---

    #[test]
    fn operator_role_matches_solidity_hash() {
        assert_eq!(AssetV3::OPERATOR_ROLE, keccak256("OPERATOR_ROLE"));
    }

    #[test]
    fn transfer_from_reverts_on_zero_receiver() {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));

        let err = LOGIC
            .transfer_from(&mut tok, BOB, ALICE, Address::ZERO, U256::from(1u64), true)
            .unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    #[test]
    fn mint_unprivileged_requires_mint_role() {
        let mut tok = token();
        let err = LOGIC.mint(&mut tok, ALICE, BOB, U256::from(1u64), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );
    }

    #[test]
    fn mint_reverts_on_zero_receiver() {
        let mut tok = token();

        let err = LOGIC.mint(&mut tok, ADMIN, Address::ZERO, U256::from(1u64), true).unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::ZERO);
    }

    #[test]
    fn seize_reverts_on_token_receiver() {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = LOGIC
            .seize_with_memo(&mut tok, ADMIN, ALICE, TOKEN, U256::from(1u64), MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(10u64));
    }

    #[test]
    fn update_multiplier_requires_operator_role() {
        let mut tok = token();
        let err =
            LOGIC.update_multiplier(&mut tok, ALICE, B20AssetStorage::WAD, false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: AssetV3::OPERATOR_ROLE,
            })
        );
    }

    #[test]
    fn batch_mint_requires_mint_role() {
        let mut tok = token();
        let err = LOGIC
            .batch_mint(&mut tok, ALICE, vec![BOB], vec![U256::from(1u64)], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );
    }

    #[test]
    fn batch_mint_reverts_on_the_token_recipient() {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);

        let err = LOGIC
            .batch_mint(
                &mut tok,
                ALICE,
                vec![BOB, TOKEN],
                vec![U256::from(1u64), U256::from(1u64)],
                false,
            )
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    #[test]
    fn batch_mint_reverts_on_zero_recipient() {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);

        let err = LOGIC
            .batch_mint(
                &mut tok,
                ALICE,
                vec![BOB, Address::ZERO],
                vec![U256::from(1u64), U256::from(1u64)],
                false,
            )
            .unwrap_err();

        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    #[test]
    fn update_extra_metadata_requires_metadata_role() {
        let mut tok = token();
        let err = LOGIC
            .update_extra_metadata(&mut tok, ALICE, "k".to_string(), "v".to_string(), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Metadata.id(),
            })
        );
    }

    #[test]
    fn begin_announce_requires_operator_role() {
        let mut tok = token();
        let err = LOGIC
            .begin_announce(&mut tok, ALICE, "id".to_string(), String::new(), String::new(), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: AssetV3::OPERATOR_ROLE,
            })
        );
    }

    #[test]
    fn update_ui_multiplier_requires_operator_role() {
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let err = LOGIC
            .update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: AssetV3::OPERATOR_ROLE,
            })
        );
        // Once granted, the same call succeeds.
        grant(&mut tok, AssetV3::OPERATOR_ROLE, ALICE);
        LOGIC.update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false).unwrap();
    }

    #[test]
    fn supports_interface_advertises_claimed_ids_only() {
        // IERC165, IScaledUIAmount, IScaledUIAmountNewUIMultiplier, IScaledUIAmountBalances, and the
        // IScaledUIAmountConversion extension (0x57854fc3), claimed by the interface review.
        for id in [
            [0x01, 0xff, 0xc9, 0xa7],
            [0xa6, 0x0b, 0xf1, 0x3d],
            [0x4b, 0xd2, 0x76, 0x48],
            [0xd8, 0x90, 0xfd, 0x71],
            [0x57, 0x85, 0x4f, 0xc3],
        ] {
            assert!(
                <AssetV3 as Asset<InMemoryTokenAccounting, FakePolicyAccounting>>::supports_interface(
                    &LOGIC,
                    FixedBytes::new(id)
                )
                .unwrap()
            );
        }
        // An arbitrary id is not advertised.
        for id in [[0xde, 0xad, 0xbe, 0xef], [0xff, 0xff, 0xff, 0xff]] {
            assert!(
                !<AssetV3 as Asset<InMemoryTokenAccounting, FakePolicyAccounting>>::supports_interface(
                    &LOGIC,
                    FixedBytes::new(id)
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn max_ui_multiplier_getter_returns_uint128_max() {
        // Pins the const definition (the U256 limbs must equal type(uint128).max, the value the
        // setter guards enforce) and the getter that exposes it.
        assert_eq!(AssetV3::MAX_UI_MULTIPLIER, U256::from(u128::MAX));
        let value =
            <AssetV3 as Asset<InMemoryTokenAccounting, FakePolicyAccounting>>::max_ui_multiplier(
                &LOGIC,
            )
            .unwrap();
        assert_eq!(value, U256::from(u128::MAX));
    }
}
