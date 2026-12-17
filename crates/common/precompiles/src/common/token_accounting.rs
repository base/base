//! `TokenAccounting` — the driven port all token storage adapters implement.
use alloc::string::String;

use alloy_primitives::{Address, B256, LogData, U256};
use base_precompile_storage::{BasePrecompileError, Result};

/// Maximum total supply for a B-20 token.
pub const B20_MAX_SUPPLY_CAP: U256 = U256::from_limbs([u64::MAX, u64::MAX, 0, 0]);

/// The three transfer policy ids read together from their shared packed slot.
///
/// The sender/receiver/executor ids all live in one storage word, so a transfer needs only a single
/// SLOAD to fetch all three. See [`TokenAccounting::transfer_policy_ids`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferPolicyIds {
    /// `TRANSFER_SENDER_POLICY` id.
    pub sender: u64,
    /// `TRANSFER_RECEIVER_POLICY` id.
    pub receiver: u64,
    /// `TRANSFER_EXECUTOR_POLICY` id.
    pub executor: u64,
}

impl TransferPolicyIds {
    /// Reads each id with a separate [`TokenAccounting::policy_id`] call.
    ///
    /// The fallback for adapters that have no packed-slot fast path (e.g. in-memory test doubles);
    /// EVM-backed adapters implement [`TokenAccounting::transfer_policy_ids`] with a single SLOAD
    /// instead. Depends only on the port interface, so it never touches EVM storage directly.
    pub fn read_individually<T: TokenAccounting + ?Sized>(accounting: &T) -> Result<Self> {
        Ok(Self {
            sender: accounting.policy_id(crate::B20PolicyType::TransferSender.id())?,
            receiver: accounting.policy_id(crate::B20PolicyType::TransferReceiver.id())?,
            executor: accounting.policy_id(crate::B20PolicyType::TransferExecutor.id())?,
        })
    }
}

/// Outbound port: all data reads and writes the core business logic requires.
///
/// Each token variant's `#[contract]` storage struct implements this trait.
/// Capability trait default implementations only depend on this interface, never on EVM storage
/// directly.
pub trait TokenAccounting {
    /// Returns the on-chain address backing this token's storage.
    fn token_address(&self) -> Address;

    /// Returns whether marker bytecode is deployed at this token's address.
    fn is_initialized(&self) -> Result<bool>;

    // --- Balances ---

    /// Returns the token balance of `account`.
    fn balance_of(&self, account: Address) -> Result<U256>;
    /// Overwrites the token balance of `account`.
    fn set_balance(&mut self, account: Address, balance: U256) -> Result<()>;
    /// Debits `from` and credits `to` by `amount`, reverting `InsufficientBalance` if `from`'s
    /// balance is below `amount`. EVM-backed adapters override this to reuse each derived balance
    /// slot across its read and write.
    fn move_balance(&mut self, from: Address, to: Address, amount: U256) -> Result<()> {
        let from_balance = self.balance_of(from)?;
        if from_balance < amount {
            return Err(BasePrecompileError::revert(crate::IB20::InsufficientBalance {
                sender: from,
                balance: from_balance,
                needed: amount,
            }));
        }
        let new_from_balance =
            from_balance.checked_sub(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        self.set_balance(from, new_from_balance)?;
        let to_balance = self.balance_of(to)?;
        let new_to_balance =
            to_balance.checked_add(amount).ok_or_else(BasePrecompileError::under_overflow)?;
        self.set_balance(to, new_to_balance)
    }

    // --- Allowances ---

    /// Returns the allowance granted by `owner` to `spender`.
    fn allowance(&self, owner: Address, spender: Address) -> Result<U256>;
    /// Overwrites the allowance granted by `owner` to `spender`.
    fn set_allowance(&mut self, owner: Address, spender: Address, amount: U256) -> Result<()>;

    // --- Supply ---

    /// Returns the total token supply currently in circulation.
    fn total_supply(&self) -> Result<U256>;
    /// Overwrites the total supply.
    fn set_total_supply(&mut self, supply: U256) -> Result<()>;
    /// Returns the maximum total supply enforced on mint.
    fn supply_cap(&self) -> Result<U256>;
    /// Overwrites the supply cap.
    fn set_supply_cap(&mut self, cap: U256) -> Result<()>;

    // --- Metadata ---

    /// Returns the token name.
    fn name(&self) -> Result<String>;
    /// Overwrites the token name.
    fn set_name(&mut self, name: String) -> Result<()>;
    /// Returns the token symbol.
    fn symbol(&self) -> Result<String>;
    /// Overwrites the token symbol.
    fn set_symbol(&mut self, symbol: String) -> Result<()>;
    /// Returns the number of decimal places.
    fn decimals(&self) -> Result<u8>;

    // --- Pause ---

    /// Returns the current paused-vector bitmask.
    fn paused(&self) -> Result<U256>;
    /// Overwrites the paused-vector bitmask.
    fn set_paused(&mut self, vectors: U256) -> Result<()>;

    // --- Permit nonces ---

    /// Returns the current EIP-2612 permit nonce for `owner`.
    fn nonce(&self, owner: Address) -> Result<U256>;
    /// Increments the EIP-2612 permit nonce for `owner` by one.
    fn increment_nonce(&mut self, owner: Address) -> Result<()>;

    // --- Contract URI ---

    /// Returns the off-chain metadata URI for this token (ERC-7572).
    fn contract_uri(&self) -> Result<String>;
    /// Overwrites the contract URI.
    fn set_contract_uri(&mut self, uri: String) -> Result<()>;

    // --- Roles ---

    /// Returns whether `account` has `role`.
    fn has_role(&self, role: B256, account: Address) -> Result<bool>;
    /// Sets whether `account` has `role`.
    fn set_role(&mut self, role: B256, account: Address, enabled: bool) -> Result<()>;
    /// Returns the number of accounts holding `role`.
    fn role_member_count(&self, role: B256) -> Result<U256>;
    /// Overwrites the number of accounts holding `role`.
    fn set_role_member_count(&mut self, role: B256, count: U256) -> Result<()>;
    /// Returns the admin role for `role`.
    fn role_admin(&self, role: B256) -> Result<B256>;
    /// Overwrites the admin role for `role`.
    fn set_role_admin(&mut self, role: B256, admin_role: B256) -> Result<()>;

    // --- Policies ---

    /// Returns the policy ID assigned to `policy_scope`.
    fn policy_id(&self, policy_scope: B256) -> Result<u64>;
    /// Overwrites the policy ID assigned to `policy_scope`.
    fn set_policy_id(&mut self, policy_scope: B256, policy_id: u64) -> Result<()>;

    /// Returns the sender/receiver/executor transfer policy ids together.
    ///
    /// The three ids share one storage word, so EVM-backed adapters implement this as a single
    /// SLOAD (see the `TokenAccounting` derive). Adapters without a packed-slot fast path (e.g.
    /// in-memory test doubles) delegate to [`TransferPolicyIds::read_individually`], which is
    /// behaviorally identical.
    fn transfer_policy_ids(&self) -> Result<TransferPolicyIds>;

    // --- Event emission ---

    /// Publishes a pre-encoded EVM event log from this token's address.
    fn emit_event(&mut self, log: LogData) -> Result<()>;

    // --- Gas metering ---

    /// Computes `keccak256(data)` and charges the EVM keccak schedule
    /// (`KECCAK256 + KECCAK256WORD * ceil(len / 32)`) against remaining gas.
    ///
    /// Used where the logic hashes attacker-controlled input (e.g. EIP-712 permit digests) so the
    /// native charge reflects the hashing work, matching what the equivalent Solidity `keccak256`
    /// would pay. Returns `OutOfGas` before hashing when the charge exceeds remaining gas.
    fn metered_keccak256(&self, data: &[u8]) -> Result<B256>;

    /// Deducts `gas` from remaining gas, returning `OutOfGas` when insufficient.
    ///
    /// Used to charge fixed native costs that have no storage or event footprint, such as the
    /// secp256k1 recovery in `permit` (priced to the EVM `ECRECOVER` precompile).
    fn deduct_gas(&self, gas: u64) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;

    use super::B20_MAX_SUPPLY_CAP;

    #[test]
    fn max_supply_cap_equals_two_to_128_minus_one() {
        let expected = U256::from(2u64).pow(U256::from(128u64)) - U256::ONE;

        assert_eq!(B20_MAX_SUPPLY_CAP, expected);
    }
}
