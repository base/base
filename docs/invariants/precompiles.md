# Precompile Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **Direct execution context.** A stateful precompile runs only in its own account context. Any call that borrows another account's execution context must be rejected.
2. **Static call immutability.** A static call to a stateful precompile cannot change persistent or transient state, deploy code, or emit logs, even during token initialization.
3. **Version-bound operations.** A stateful precompile exposes only the operations defined by the active protocol version.
4. **Atomic precompile reverts.** A failed precompile call commits no state changes or logs from that call.
5. **Faithful precompile failure semantics.** Running out of gas in a precompile is an out-of-gas halt, not an application revert. If required underlying state cannot be read, the call produces no valid execution result.
6. **Bounded cryptographic inputs.** When the active protocol version imposes an input limit on a cryptographic precompile, a call exceeding that limit must fail and extra gas cannot override it. Where modular exponentiation enforces per-operand limits, they apply separately to the declared lengths of the base, exponent, and modulus.

## Native token factory and lifecycle

7. **Factory-exclusive token creation.** Only successful factory creation can deploy a usable token in the protocol-reserved namespace, at the deterministic address derived from creator, variant, and salt, without overwriting existing code. Creating a token requires its variant to be runtime-enabled, and later disabling creation never disables existing tokens.
8. **Bounded factory bootstrap authority.** During creation, the factory calls only the new token and acts as itself. It may set up roles and bypass ordinary transfer policies, but it cannot bypass balance checks, allowances, supply limits, pauses, or the policies for minting, burning blocked funds, and seizure. Burning its own balance and seizing funds still require their respective roles, and the factory cannot revoke the last default administrator.

## Native token accounting and approvals

9. **Supply cap and balance conservation.** In raw token units, total supply equals the sum of all account balances. Only mint and burn change supply and total balances by the same amount, transfers and seizures keep both unchanged, and no debit can exceed its source balance. Minting cannot raise supply above the token's cap, and the cap cannot fall below current supply or rise above the protocol maximum.
10. **Token holders and approvals.** The zero address is neither a token holder nor an allowance party, so mint and transfer cannot credit it, transfers cannot come from it, and neither party to an approval can be zero. When the protocol forbids credits to the token's own address, no mint, transfer, or seizure may credit that address.
11. **Allowance-bounded delegated transfers.** A transfer that uses an allowance cannot exceed it. On success, the token subtracts the transfer amount from a finite allowance and leaves an unlimited allowance unchanged. A direct transfer does not spend an allowance.
12. **Single-use, domain-bound permits.** A permit sets the allowance for the spender and amount signed by the non-zero owner. The signature must match the current chain, token address, token name, signing version, and owner nonce. The deadline has not expired at the deadline itself, and only a successful permit advances the nonce, by one and without wrapping.

## Native token roles, compliance, and asset announcements

13. **Role-gated token privileges.** Outside factory-bootstrap exceptions, privileged token operations require the caller to hold the required active role on that token.
14. **Effective pause enforcement.** A paused token operation cannot run through any entry point, including batches, announcements, or factory init.
15. **Protected last default administrator.** A token's last default administrator can be removed only through explicit renunciation by that sole remaining admin.
16. **Irreversible adminless role freeze.** Once a token has no default administrator, external role grants, admin revocations, and role-admin changes stay permanently disabled.
17. **Operation-specific policy enforcement.** Outside factory initialization, an ordinary transfer must satisfy the sender and recipient policies. A caller moving someone else's funds must also satisfy the executor policy, and when the protocol applies that policy to all transfers, the owner must satisfy it too. Minting requires an authorized mint recipient, and burning blocked funds requires the sender policy to deny the account being debited.
18. **Policy-bound seizure transfers.** A compliance seizure may debit only a non-zero source that is not exempt under the token's seizure-exemption policy, and may credit only a different non-zero recipient authorized by the token's seizure-receiver policy. Once self-credit exclusion is active, the token's own address is also forbidden as a destination.
19. **Single-use, atomic asset announcements.** An asset announcement uses its token-scoped ID at most once, atomically with its operations, rejects nested announcements, and grants those operations no extra authority.

## Policy registry and activation governance

20. **Admin-gated policy mutations and two-step handoff.** Policy edits, pending-admin nominations, and admin renunciations require a non-zero caller matching the policy's current admin. An admin transfer completes only when the staged non-zero nominee accepts.
21. **Bounded, acyclic policy composition.** A composite policy may reference only a bounded number of existing custom leaf policies, or their inverses where supported, and can never contain another composite or a cycle.
22. **Continuous policy enforcement.** Policy-registry writes require the registry to be active. Disabling the registry never stops enforcement of policies already attached to tokens.
23. **Fail-closed activation administration.** Only the current activation admin can enable or disable a feature, and when admin rotation is supported, only that admin can name a non-zero successor. The recorded admin takes precedence over chain configuration when rotation is supported, and if neither source supplies an effective admin, no one can change features or the admin.

## Protocol execution-context boundary

24. **Read-only transaction context and native nonce interfaces.** The transaction-context and native nonce-manager precompiles are read-only to EVM callers, so contracts cannot overwrite the current transaction's published identities or directly modify native replay state. The sender, payer, and sender identity are published together for the current transaction only, with getters falling back to transaction origin when no context is published. A keyed nonce cannot wrap, and recording a new replay identifier must never evict one that is still valid.
