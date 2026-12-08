# Precompiles Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **Direct execution context.** A stateful precompile executes only in its own account context. Any call that borrows another account's execution context must be rejected.
2. **Static call immutability.** A static invocation of a stateful precompile cannot change persistent or transaction-scoped state, install code, or emit logs, even during token initialization.
3. **Version-bound operations.** A stateful precompile exposes only the operations defined by the active protocol version.
4. **Atomic precompile reverts.** A failed precompile call commits no state changes or logs from that call.
5. **Faithful precompile failure semantics.** Exhausting a precompile's gas budget is an out-of-gas halt rather than an application revert. If required state cannot be determined, the invocation yields no valid execution result.
6. **Bounded cryptographic inputs.** A size-capped cryptographic precompile must reject inputs above its active size limit regardless of the gas supplied.

## Native token factory and lifecycle

7. **Factory-exclusive token creation.** Only successful factory creation can establish a usable token in the protocol-reserved namespace, at the deterministic address derived from its creator, variant, and salt, without replacing existing code. Creating a token requires its variant to be runtime-enabled, and later disabling creation never disables existing tokens.
8. **Bounded factory bootstrap authority.** Bootstrap authority is confined to the token being created. It waives only the role and transfer-policy checks expressly exempted during factory initialization, while balance, allowance, supply, pause, mint-receiver, and seizure restrictions still apply.

## Native token accounting and approvals

9. **Supply and balance conservation.** In raw token units, token supply equals the sum of account balances. Only mint and burn change supply and aggregate balances by the same amount, transfers and seizures conserve both, and no debit may exceed its source balance.
10. **Non-zero token principals.** The zero address is neither a token holder nor an allowance principal. Mint and transfer cannot credit it, transfers cannot originate from it, and neither party to an approval may be zero.
11. **Allowance-bounded delegated transfers.** A transfer executed against an owner's allowance cannot exceed that allowance. A successful transfer reduces a finite allowance by the exact amount transferred and leaves an infinite allowance unchanged.
12. **Single-use, domain-bound permits.** A permit sets only the allowance signed by its non-zero owner for that token, chain, nonce, and deadline. It is valid through its deadline and consumes the owner's nonce exactly once without wrapping.

## Native token roles, compliance, and asset announcements

13. **Role-gated token privileges.** Outside the defined factory-bootstrap exceptions, privileged token operations require the caller to hold the required active role on that token.
14. **Effective pause enforcement.** A paused token operation cannot take effect through any entry point, including batches, announcements, or factory initialization.
15. **Protected last default administrator.** A token's last default administrator can be removed only by explicit renunciation by that sole remaining administrator.
16. **Irreversible adminless role freeze.** Once a token has no default administrator, external role grants, administrative revocations, and changes of role administration remain permanently disabled.
17. **Operation-specific policy enforcement.** Outside factory-bootstrap transfer exemptions, an ordinary transfer must satisfy the applicable sender and receiver policies, and a delegated transfer must also satisfy the applicable executor policy. Mint checks the recipient's mint policy, and blocked-account burn requires the source to be denied by the transfer-sender policy.
18. **Policy-bound seizure transfers.** A compliance seizure may debit only a non-zero source not exempt under the token's seizure-exemption policy, and may credit only a distinct non-zero destination authorized by its seizure-receiver policy. Once self-credit exclusion is active, the token's own address is also ineligible as a destination.
19. **Single-use, atomic asset announcements.** An asset announcement consumes its token-scoped identifier at most once, atomically with its operations, rejects nested announcements, and grants those operations no additional authority.

## Policy registry and activation governance

20. **Admin-gated policy mutations and two-step handoff.** Policy edits, pending-admin nomination, and renunciation require a non-zero caller matching the policy's recorded admin, and an admin transfer completes only when the staged non-zero nominee accepts.
21. **Bounded, acyclic policy composition.** A composite policy may reference only a bounded number of existing custom leaf policies, or their inverses where supported, and must never contain another composite or a cycle.
22. **Continuous policy enforcement.** Policy-registry mutations require the registry to be active. Disabling the registry never suspends enforcement of policies already attached to tokens.
23. **Fail-closed activation administration.** Only the effective non-zero activation administrator may change a feature key's activation state or rotate that administrator, and the administrator can never be set to the zero address. If no administrator is configured, all administrative mutations fail closed.

## Protocol execution-context boundary

24. **Read-only transaction context and native nonce interfaces.** The transaction-context and native nonce-manager interfaces are read-only to EVM callers. Contract calls cannot overwrite the current transaction's published identities or directly mutate native replay protection.
