//! Version 3 of the stablecoin B-20 precompile logic, activated at Denim.

use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};

use alloy_primitives::{Address, B256, FixedBytes, U256, b256};
use alloy_sol_types::{SolEvent, SolValue};
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    B20_MAX_SUPPLY_CAP, B20CreditRecipient, B20CreditRecipientStrategy, B20Guards,
    B20PausableFeature, B20PolicyType, B20StablecoinToken, B20TokenRole, Eip712Domain, IB20,
    NonZeroAddress, PermitArgs, PolicyAccounting, Stablecoin, StablecoinAccounting, Token,
    TransferPolicyIds,
};

/// `keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)")`
const DOMAIN_TYPEHASH: B256 =
    b256!("8b73c3c69bb8fe3d512ecc4cf759cc79239f7b179b0ffacaa9a75d522b39400f");

/// EIP-712 domain version string pinned to `"1"`.
const VERSION: &[u8] = b"1";

/// Third stablecoin B-20 implementation. Activated at Denim; applies the transfer-executor policy
/// to every transfer path on top of the frozen V2 surface.
#[derive(Debug, Default, Clone, Copy)]
pub struct StablecoinV3;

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

impl StablecoinV3 {
    const PAUSABLE_FEATURES: &[IB20::PausableFeature] = &[
        IB20::PausableFeature::TRANSFER,
        IB20::PausableFeature::MINT,
        IB20::PausableFeature::BURN,
        IB20::PausableFeature::SEIZE,
    ];

    /// Balance-moving core of `transfer`/`transferFrom`, without the pause check.
    fn transfer_inner<S: StablecoinAccounting, A: PolicyAccounting>(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
}

impl<S: StablecoinAccounting, A: PolicyAccounting> Stablecoin<S, A> for StablecoinV3 {
    fn transfer(
        &self,
        token: &mut B20StablecoinToken<S, A>,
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
        token: &mut B20StablecoinToken<S, A>,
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
    use alloy_primitives::{Address, U256};
    use base_precompile_storage::BasePrecompileError;

    use super::super::tests::{TOKEN, token};
    use crate::{
        B20PolicyType, B20TokenRole, IB20, Stablecoin, StablecoinV3, Token, TokenAccounting,
        common::test_utils::fixtures::{
            ADMIN, ALICE, BOB, MEMO, check_domain, fund, grant, make_seizable, other_b20_address,
        },
    };

    #[test]
    fn domain_typehash_matches_eip712_domain_type() {
        check_domain(super::DOMAIN_TYPEHASH, super::VERSION);
    }

    #[test]
    fn transfer_reverts_on_token_receiver() {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));

        let err =
            StablecoinV3.transfer(&mut tok, ALICE, TOKEN, U256::from(1u64), true).unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(10u64));
    }

    #[test]
    fn transfer_allows_another_b20_receiver() {
        let mut tok = token();
        let receiver = other_b20_address();
        fund(&mut tok, ALICE, U256::from(10u64));

        StablecoinV3.transfer(&mut tok, ALICE, receiver, U256::from(1u64), true).unwrap();

        assert_eq!(tok.accounting().balance_of(receiver).unwrap(), U256::ONE);
    }

    // Executor, then sender, then receiver. Each call allows the account the previous gate
    // checks, so the next PolicyForbids names the next gate.
    #[test]
    fn transfer_policy_order_executor_then_sender_then_receiver() {
        let mut tok = token();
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

        let err = StablecoinV3.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: EXECUTOR_POLICY,
            })
        );

        tok.policy_storage_mut().allow(EXECUTOR_POLICY, ALICE);
        let err = StablecoinV3.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferSender.id(),
                policyId: SENDER_POLICY,
            })
        );

        tok.policy_storage_mut().allow(SENDER_POLICY, ALICE);
        let err = StablecoinV3.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferReceiver.id(),
                policyId: RECEIVER_POLICY,
            })
        );
    }

    #[test]
    fn transfer_from_reverts_on_token_receiver_before_allowance() {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));

        let err = StablecoinV3
            .transfer_from(&mut tok, BOB, ALICE, TOKEN, U256::from(1u64), true)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    #[test]
    fn mint_reverts_on_token_receiver() {
        let mut tok = token();

        let err = StablecoinV3.mint(&mut tok, ADMIN, TOKEN, U256::from(1u64), true).unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::ZERO);
    }

    #[test]
    fn seize_reverts_on_token_receiver_before_sender_validation() {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = StablecoinV3
            .seize_with_memo(&mut tok, ADMIN, Address::ZERO, TOKEN, U256::from(1u64), MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    #[test]
    fn seize_can_recover_a_balance_from_the_token_address() {
        let mut tok = token();
        fund(&mut tok, TOKEN, U256::from(10u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        StablecoinV3.seize_with_memo(&mut tok, ADMIN, TOKEN, BOB, U256::from(10u64), MEMO).unwrap();

        assert_eq!(tok.accounting().balance_of(TOKEN).unwrap(), U256::ZERO);
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
    }
}
