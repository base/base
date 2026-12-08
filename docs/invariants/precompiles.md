# Precompiles Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **No delegated execution context.** A stateful precompile cannot be invoked through a call that borrows another account's execution context.
2. **Static call immutability.** A static invocation of a stateful precompile cannot change persistent or transaction-scoped state, install code, or emit logs, even during token initialization.
3. **Protocol-version and runtime activation gates.** A stateful precompile exposes only the operations defined by the active protocol version; creating a token requires its variant to be runtime-enabled—without disabling existing tokens when creation is later disabled—and policy-registry writes require registry activation.
4. **Atomic precompile reverts.** A failed precompile call commits no state changes or logs.
5. **No masking of gas exhaustion or state failures.** A precompile cannot turn exhaustion of its gas budget into an application revert or an inability to determine state into a valid execution result.
6. **Bounded cryptographic inputs.** A size-capped cryptographic precompile must reject inputs above its active size limit regardless of the gas supplied.

## Native token factory and lifecycle

7. **Factory-exclusive token creation in the reserved namespace.** Only successful factory creation of an active token variant establishes a usable token at the deterministic address—within the protocol-reserved token namespace—derived from its creator, variant, and salt, without replacing existing code.
8. **Bounded factory bootstrap authority.** Bootstrap authority is confined to the token being created; it waives only the role and transfer-policy checks expressly exempted during factory initialization, while balance, allowance, supply, pause, mint-receiver, and seizure restrictions still apply.

## Native token accounting and approvals

9. **Supply and balance conservation.** In raw token units, token supply equals the sum of account balances: only mint and burn change supply and aggregate balances by the same amount, transfers and seizures conserve both, and no debit may exceed its source balance.
10. **Zero-address exclusion.** The zero address is neither a token holder nor an allowance principal: mint and transfer cannot credit it, transfers cannot originate from it, and neither party to an approval may be zero.
11. **Allowance-bounded delegated transfers.** A transfer executed against an owner's allowance cannot exceed that allowance; a successful transfer reduces a finite allowance by the exact amount transferred and leaves an infinite allowance unchanged.
12. **Single-use, domain-bound permits.** A permit sets only the allowance signed by its non-zero owner for that token, chain, nonce, and deadline; it is valid through its deadline and consumes the owner's nonce exactly once without wrapping.

## Native token roles, compliance, and asset announcements

13. **Role-gated token privileges.** Outside the defined factory-bootstrap exceptions, privileged token operations require the caller to hold the required active role on that token; a holder may renounce its own role subject to the last-administrator protection.
14. **Effective pause enforcement.** A paused token operation cannot take effect through any entry point, including batches, announcements, or factory initialization.
15. **Protected last default administrator.** A token's last default administrator can be removed only by explicit renunciation by that sole remaining administrator.
16. **Irreversible adminless role freeze.** Once a token has no default administrator, external role grants, administrative revocations, and changes of role administration remain permanently disabled.
17. **Operation-specific policy enforcement.** Outside factory-bootstrap transfer exemptions, each token operation enforces its applicable policy scopes: ordinary transfers check the required transfer parties, mint checks its recipient, and blocked-account burn requires the source to be denied by the transfer-sender policy.
18. **Non-seizable exempt holders.** A compliance seizure may debit only a non-zero source that is not exempt under the token's seizure-exemption policy.
19. **Authorized seizure destination.** Seized funds may move only to a non-zero recipient distinct from the source (and from the token itself once self-credit exclusion is active), authorized by the token's seizure-receiver policy.
20. **Single-use, atomic asset announcements.** An asset announcement consumes its token-scoped identifier at most once, atomically with its operations, rejects nested announcements, and grants those operations no additional authority.

## Policy registry and activation governance

21. **Admin-gated policy mutations and two-step handoff.** Policy edits, pending-admin nomination, and renunciation require a non-zero caller matching the policy's recorded admin, and an admin transfer completes only when the staged non-zero nominee accepts.
22. **Bounded, acyclic policy composition.** A composite policy may reference only a bounded number of existing custom leaf policies—or their inverses where supported—and must never contain another composite or cycle.
23. **Policy enforcement survives registry disable.** Disabling the policy registry prevents policy mutations but never disables enforcement of policies already attached to tokens.
24. **Fail-closed activation administration.** Only the effective non-zero activation administrator may change a feature key's activation state or rotate that administrator, and the administrator can never be set to the zero address; if no administrator is configured, all administrative mutations fail closed.

## Protocol execution-context boundary

25. **Read-only transaction context and native nonce interfaces.** The transaction-context and native nonce-manager interfaces are read-only to EVM callers: contract calls cannot overwrite the current transaction's published identities or directly mutate native replay protection.
