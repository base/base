//! Version 2 of the stablecoin B-20 precompile logic, activated at Cobalt.

use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};

use alloy_primitives::{Address, B256, FixedBytes, U256, b256};
use alloy_sol_types::{SolEvent, SolValue};
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    B20_MAX_SUPPLY_CAP, B20Guards, B20PausableFeature, B20PolicyType, B20StablecoinToken,
    B20TokenRole, Eip712Domain, IB20, NonZeroAddress, PermitArgs, PolicyAccounting, Stablecoin,
    StablecoinAccounting, Token, TransferPolicyIds,
};

/// `keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)")`
const DOMAIN_TYPEHASH: B256 =
    b256!("8b73c3c69bb8fe3d512ecc4cf759cc79239f7b179b0ffacaa9a75d522b39400f");

/// EIP-712 domain version string pinned to `"1"`.
const VERSION: &[u8] = b"1";

/// Second stablecoin B-20 implementation. Activated at Cobalt, behavior-identical to V1 (scaffold seam
/// for future changes).
#[derive(Debug, Default, Clone, Copy)]
pub struct StablecoinV2;

impl StablecoinV2 {
    const PAUSABLE_FEATURES: &[IB20::PausableFeature] = &[
        IB20::PausableFeature::TRANSFER,
        IB20::PausableFeature::MINT,
        IB20::PausableFeature::BURN,
        IB20::PausableFeature::SEIZE,
    ];

    /// Balance-moving core of `transfer`/`transferFrom`, without the pause check.
    ///
    /// `from` / `to` are [`NonZeroAddress`]: callers validate zero addresses (and choose the
    /// typed revert) before any policy SLOAD. `policies` carries the sender/receiver ids
    /// pre-read from their shared slot by the caller; `Some` enforces both (unprivileged
    /// path), `None` skips them (factory-privileged path).
    fn transfer_inner<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        from: NonZeroAddress,
        to: NonZeroAddress,
        amount: U256,
        policies: Option<&TransferPolicyIds>,
    ) -> Result<()> {
        let from = from.get();
        let to = to.get();
        if let Some(policies) = policies {
            B20Guards::ensure_authorized_by_id(
                token,
                B20PolicyType::TransferSender.id(),
                policies.sender,
                from,
            )?;
            B20Guards::ensure_authorized_by_id(
                token,
                B20PolicyType::TransferReceiver.id(),
                policies.receiver,
                to,
            )?;
        }
        self.move_balance(token, from, to, amount)
    }

    /// Debits `from`, credits `to`, and emits `Transfer(from, to, amount)`.
    ///
    /// The shared balance-move primitive: no policy, allowance, pause, or zero-address checks —
    /// callers apply their own guards first. Both [`Self::transfer_inner`] and the seize path use
    /// this, so seize never has to reuse the policy-bearing `transfer_inner` (nor the factory
    /// privileged bypass).
    fn move_balance<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
    fn burn_inner<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
    fn revoke_role_unchecked<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
    fn ensure_role_admin_mutations_available<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &B20StablecoinToken<S, A>,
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

    /// Ensures `policy_scope` names a built-in B-20 policy slot available on the V2 (Cobalt) common
    /// surface, which adds the seize scopes (`SEIZE_EXEMPT_POLICY` / `SEIZE_RECEIVER_POLICY`) on top
    /// of V1.
    ///
    /// The match is exhaustive on purpose: a policy scope added to `B20PolicyType` for a future fork
    /// must not silently widen this frozen V2 surface — it should fail to compile until V2's stance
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
}

impl<S: StablecoinAccounting, A: PolicyAccounting> Stablecoin<S, A> for StablecoinV2 {
    fn transfer(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::TRANSFER)?;
        let to = NonZeroAddress::new(to)
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }))?;
        let from = NonZeroAddress::new(caller)
            .map_err(|_| BasePrecompileError::revert(IB20::InvalidSender { sender: caller }))?;
        if privileged {
            return self.transfer_inner(token, from, to, amount, None);
        }
        let policies = token.accounting().transfer_policy_ids()?;
        self.transfer_inner(token, from, to, amount, Some(&policies))
    }

    fn transfer_from(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        from: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::TRANSFER)?;
        // Validate before allowance / transfer-policy-id SLOADs.
        let to = NonZeroAddress::new(to)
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
            self.transfer_inner(token, from, to, amount, None)?;
        } else {
            // One SLOAD fetches all transfer policy ids, reused for the executor and
            // sender/receiver checks.
            let policies = token.accounting().transfer_policy_ids()?;
            if caller != from.get() {
                B20Guards::ensure_authorized_by_id(
                    token,
                    B20PolicyType::TransferExecutor.id(),
                    policies.executor,
                    caller,
                )?;
            }
            self.transfer_inner(token, from, to, amount, Some(&policies))?;
        }
        if is_infinite {
            return Ok(());
        }
        token.accounting_mut().set_allowance(from.get(), caller, allowance - amount)
    }

    fn approve(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        memo: B256,
    ) -> Result<()> {
        token.accounting_mut().emit_event(IB20::Memo { caller, memo }.encode_log_data())
    }

    fn mint(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        to: Address,
        amount: U256,
        privileged: bool,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::MINT)?;
        if !privileged {
            B20Guards::ensure_token_role(token, caller, B20TokenRole::Mint)?;
        }
        if to == Address::ZERO {
            return Err(BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }));
        }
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

    fn burn(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        amount: U256,
    ) -> Result<()> {
        // Self-burn: `from == caller`, never factory-privileged.
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::BURN)?;
        B20Guards::ensure_token_role(token, caller, B20TokenRole::Burn)?;
        self.burn_inner(token, caller, amount)
    }

    fn burn_blocked(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
        from: Address,
        to: Address,
        amount: U256,
        memo: B256,
    ) -> Result<()> {
        B20Guards::ensure_not_paused(token, IB20::PausableFeature::SEIZE)?;
        B20Guards::ensure_token_role(token, caller, B20TokenRole::Seize)?;
        // `to != 0` guards against a disguised burn; `from != 0` guards against a disguised mint
        // (`Transfer(0x0, to, ...)`), matching `transfer_inner`.
        if to == Address::ZERO {
            return Err(BasePrecompileError::revert(IB20::InvalidReceiver { receiver: to }));
        }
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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

    fn renounce_last_admin(
        &self,
        token: &mut B20StablecoinToken<S, A>,
        caller: Address,
    ) -> Result<()> {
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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

    fn is_paused(
        &self,
        token: &B20StablecoinToken<S, A>,
        feature: IB20::PausableFeature,
    ) -> Result<bool> {
        B20PausableFeature::ensure_one_of(feature, Self::PAUSABLE_FEATURES)?;
        Ok((token.accounting().paused()? & B20PausableFeature::mask(feature)) != U256::ZERO)
    }

    fn paused_features(
        &self,
        token: &B20StablecoinToken<S, A>,
    ) -> Result<Vec<IB20::PausableFeature>> {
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

    fn policy_id(&self, token: &B20StablecoinToken<S, A>, policy_scope: B256) -> Result<u64> {
        Self::ensure_supported_policy_type(policy_scope)?;
        token.accounting().policy_id(policy_scope)
    }

    fn domain_separator(&self, token: &B20StablecoinToken<S, A>, chain_id: u64) -> Result<B256> {
        let name = token.accounting().name()?;
        let name_hash = token.accounting().metered_keccak256(name.as_bytes())?;
        let version_hash = token.accounting().metered_keccak256(VERSION)?;
        let encoded =
            (DOMAIN_TYPEHASH, name_hash, version_hash, U256::from(chain_id), token.token_address())
                .abi_encode();
        token.accounting().metered_keccak256(&encoded)
    }

    fn eip712_domain(
        &self,
        token: &B20StablecoinToken<S, A>,
        chain_id: u64,
    ) -> Result<Eip712Domain> {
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

    fn currency(&self, token: &B20StablecoinToken<S, A>) -> Result<String> {
        token.accounting().currency()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec, vec::Vec};

    use alloy_primitives::{Address, B256, U256, keccak256};
    use alloy_sol_types::SolEvent;
    use base_precompile_storage::{BasePrecompileError, Result};
    use k256::ecdsa::SigningKey;
    use rstest::rstest;

    use crate::{
        B20PolicyType, B20StablecoinToken, B20TokenRole, FakePolicyAccounting, IB20,
        InMemoryTokenAccounting, PermitArgs, PolicyRegistryStorage, PolicyVersion, Stablecoin,
        StablecoinV2, Token, TokenAccounting,
    };

    const TOKEN: Address = Address::repeat_byte(0x22);
    const ADMIN: Address = Address::repeat_byte(0xAD);
    const ALICE: Address = Address::repeat_byte(0xA1);
    const BOB: Address = Address::repeat_byte(0xB0);
    const MEMO: B256 = B256::repeat_byte(0x77);
    const CHAIN_ID: u64 = 8453;
    const LOGIC: StablecoinV2 = StablecoinV2;

    include!("../../common/token_cases.rs");
    include!("../../common/token_v2_plus_cases.rs");
    include!("../../common/seize_receiver_cases.rs");
    include!("stablecoin_cases.rs");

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

    #[rstest]
    #[case::transfer_reverts_on_zero_receiver(
        10,
        |tok: &mut Tok| LOGIC.transfer(tok, ALICE, Address::ZERO, U256::from(1u64), true),
        BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
    )]
    #[case::transfer_reverts_on_insufficient_balance(
        10,
        |tok: &mut Tok| LOGIC.transfer(tok, ALICE, BOB, U256::from(50u64), true),
        BasePrecompileError::revert(IB20::InsufficientBalance {
            sender: ALICE,
            balance: U256::from(10u64),
            needed: U256::from(50u64),
        })
    )]
    #[case::approve_reverts_on_zero_spender(
        0,
        |tok: &mut Tok| LOGIC.approve(tok, ALICE, Address::ZERO, U256::from(1u64)),
        BasePrecompileError::revert(IB20::InvalidSpender { spender: Address::ZERO })
    )]
    #[case::burn_blocked_reverts_when_account_not_blocked(
        100,
        |tok: &mut Tok| LOGIC.burn_blocked(tok, ADMIN, ALICE, U256::from(1u64), true),
        BasePrecompileError::revert(IB20::AccountNotBlocked { account: ALICE })
    )]
    #[case::seize_reverts_on_zero_receiver(
        0,
        |tok: &mut Tok| {
            make_seizable(tok);
            grant(tok, B20TokenRole::Seize.id(), ADMIN);
            LOGIC.seize_with_memo(tok, ADMIN, ALICE, Address::ZERO, U256::from(1u64), MEMO)
        },
        BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
    )]
    #[case::update_supply_cap_reverts_below_current_supply(
        500,
        |tok: &mut Tok| LOGIC.update_supply_cap(tok, ADMIN, U256::from(100u64), true),
        BasePrecompileError::revert(IB20::InvalidSupplyCap {
            currentSupply: U256::from(500u64),
            proposedCap: U256::from(100u64),
        })
    )]
    fn invalid_operation_reverts(
        #[case] balance: u64,
        #[case] operation: fn(&mut Tok) -> Result<()>,
        #[case] expected_error: BasePrecompileError,
    ) {
        let mut token = token();
        fund(&mut token, ALICE, U256::from(balance));
        assert_eq!(operation(&mut token).unwrap_err(), expected_error);
    }

    #[test]
    fn paused_features_reports_active_set() {
        let mut tok = token();
        LOGIC
            .pause(
                &mut tok,
                ADMIN,
                vec![
                    IB20::PausableFeature::MINT,
                    IB20::PausableFeature::BURN,
                    IB20::PausableFeature::SEIZE,
                ],
                true,
            )
            .unwrap();
        let features = LOGIC.paused_features(&tok).unwrap();
        assert_eq!(features.len(), 3);
        assert!(features.contains(&IB20::PausableFeature::SEIZE));
        assert!(LOGIC.is_paused(&tok, IB20::PausableFeature::SEIZE).unwrap());
    }
}
