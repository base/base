# Precompiles Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **Direct execution context.** A stateful precompile runs only in its own account context. Any call that borrows another account's execution context must be rejected.
2. **Static call immutability.** A static call to a stateful precompile cannot change persistent or transient state, deploy code, or emit logs, even during token initialization.
3. **Version-bound operations.** A stateful precompile exposes only the operations defined by the active protocol version.
4. **Atomic precompile reverts.** A failed precompile call commits no state changes or logs from that call.
5. **Faithful precompile failure semantics.** Running out of gas in a precompile is an out-of-gas halt, not an application revert. If required state cannot be read, the call produces no valid execution result.
6. **Bounded cryptographic inputs.** A size-capped cryptographic precompile must reject inputs above its active size limit no matter how much gas is supplied.

## Native token factory and lifecycle

7. **Factory-exclusive token creation.** Only successful factory creation can deploy a usable token in the protocol-reserved namespace, at the deterministic address derived from creator, variant, and salt, without overwriting existing code. Creating a token requires its variant to be runtime-enabled, and later disabling creation never disables existing tokens.
8. **Bounded factory bootstrap authority.** Bootstrap privilege applies only to the token being created. It skips only the role and transfer-policy checks explicitly exempted during factory init, while balance, allowance, supply, pause, mint-receiver, and seizure rules still apply.

## Native token accounting and approvals

9. **Supply and balance conservation.** In raw token units, total supply equals the sum of all account balances. Only mint and burn change supply and total balances by the same amount, transfers and seizures keep both unchanged, and no debit can exceed its source balance.
10. **Non-zero token principals.** The zero address is neither a token holder nor an allowance party. Mint and transfer cannot credit it, transfers cannot come from it, and neither party to an approval can be zero.
11. **Allowance-bounded delegated transfers.** A transfer using an owner's allowance cannot exceed that allowance. A successful transfer reduces a finite allowance by the exact amount moved and leaves an infinite allowance unchanged.
12. **Single-use, domain-bound permits.** A permit sets only the allowance signed by its non-zero owner for that token, chain, nonce, and deadline. It stays valid through its deadline and consumes the owner's nonce exactly once without wrapping.

## Native token roles, compliance, and asset announcements

13. **Role-gated token privileges.** Outside factory-bootstrap exceptions, privileged token operations require the caller to hold the required active role on that token.
14. **Effective pause enforcement.** A paused token operation cannot run through any entry point, including batches, announcements, or factory init.
15. **Protected last default administrator.** A token's last default administrator can be removed only through explicit renunciation by that sole remaining admin.
16. **Irreversible adminless role freeze.** Once a token has no default administrator, external role grants, admin revocations, and role-admin changes stay permanently disabled.
17. **Operation-specific policy enforcement.** Outside factory-bootstrap transfer exemptions, ordinary transfers must satisfy sender and receiver policies, and delegated transfers must also satisfy the executor policy. Mint checks the recipient's mint policy, and blocked-account burn requires the source to be denied by the transfer-sender policy.
18. **Policy-bound seizure transfers.** A compliance seizure may debit only a non-zero source that is not exempt under the token's seizure-exemption policy, and may credit only a different non-zero recipient authorized by the token's seizure-receiver policy. Once self-credit exclusion is active, the token's own address is also forbidden as a destination.
19. **Single-use, atomic asset announcements.** An asset announcement uses its token-scoped ID at most once, atomically with its operations, rejects nested announcements, and grants those operations no extra authority.

## Policy registry and activation governance

20. **Admin-gated policy mutations and two-step handoff.** Policy edits, pending-admin nominations, and admin renunciations require a non-zero caller matching the policy's current admin. An admin transfer completes only when the staged non-zero nominee accepts.
21. **Bounded, acyclic policy composition.** A composite policy may reference only a bounded number of existing custom leaf policies, or their inverses where supported, and can never contain another composite or a cycle.
22. **Continuous policy enforcement.** Policy-registry writes require the registry to be active. Disabling the registry never stops enforcement of policies already attached to tokens.
23. **Fail-closed activation administration.** Only the effective non-zero activation admin may toggle a feature key or rotate that admin, and the admin can never be set to the zero address. If no admin is configured, all admin mutations fail closed.

## Protocol execution-context boundary

24. **Read-only transaction context and native nonce interfaces.** The transaction-context and native nonce-manager precompiles are read-only to EVM callers. Contracts cannot overwrite the current transaction's published identities or directly modify native replay state.
