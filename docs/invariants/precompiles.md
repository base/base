# Precompiles Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **No delegated execution context.** A stateful precompile cannot be invoked through a call that borrows another account's execution context.
2. **Static call immutability.** A static invocation of a stateful precompile cannot change persistent or transaction-scoped state, install code, or emit logs, even during token initialization.
3. **Activation-gated surface.** No stateful precompile mutator or token variant is callable before its protocol fork and runtime activation gate are both active, and inactive selectors are rejected.
4. **Atomic precompile reverts.** A failed precompile call commits no state changes or logs.
5. **No masking of gas exhaustion or state failures.** A precompile cannot turn exhaustion of its gas budget into an application revert or an inability to determine state into a valid execution result.
6. **Bounded cryptographic inputs.** A capped pairing or multi-scalar multiplication precompile must reject inputs above its active size limit regardless of the gas supplied.

## Native token factory and lifecycle

7. **Reserved factory namespace.** Deterministic native token deployment is permitted only inside the protocol-reserved token address namespace.
8. **Factory-exclusive token creation.** Only successful factory creation of an active token variant establishes a usable token at the address determined by its creator, variant, and salt, without replacing existing code.
9. **Bounded factory privilege.** Factory-only privileges apply solely to initialization of the token being created and cannot bypass its balance, allowance, supply, pause, mint-receiver, or seizure restrictions.

## Native token accounting and approvals

10. **Supply and balance conservation.** Token supply equals the sum of balances: only mint and burn change both by the same amount, and every debit requires the source account to cover the amount debited.
11. **Zero-address exclusion.** Native tokens never mint to, burn from, transfer from or to, approve for, or debit the zero address.
12. **Allowance-bounded delegated spends.** Delegated transfers and delegated burns cannot exceed the spender's current allowance from the owner, and non-infinite allowances decrement by the exact amount spent.
13. **Single-use, domain-bound permits.** A permit may set only the allowance authorized by the non-zero owner's canonical, non-malleable signature for that token and chain, before or at its deadline, and must consume the signed nonce exactly once without wrapping.

## Native token roles, compliance, and asset announcements

14. **Role-gated token privileges.** Minting, burning, pausing, unpausing, clawback, role changes, policy updates, and announcements are permitted only for callers holding the required active role on that token.
15. **Effective pause enforcement.** A paused token operation cannot take effect through any entry point, including batches, announcements, or factory initialization.
16. **Protected last default administrator.** A token's last default administrator can be removed only by explicit renunciation by that sole remaining administrator.
17. **Irreversible adminless role freeze.** Once a token has no default administrator, external role grants, administrative revocations, and changes of role administration remain permanently disabled.
18. **Mandatory policy enforcement.** Token actions that are subject to transfer, mint, or burn compliance policies succeed only when every participating account satisfies the token's attached policy.
19. **Non-seizable exempt holders.** A compliance seizure cannot debit a zero-address, non-restricted, or seizure-exempt account.
20. **Authorized seizure destination.** Funds seized by a compliance clawback can move only to a non-zero account authorized by the token's mint policy, and never back to the seized source account.
21. **Single-use, atomic asset announcements.** An asset announcement can consume its token-scoped identifier only once, atomically with its non-nested operations, without granting those operations any additional authority.

## Policy registry and activation governance

22. **Admin-gated policy mutations and two-step handoff.** Policy edits, pending-admin nomination, and renunciation require a non-zero caller matching the policy's recorded admin, and an admin transfer completes only when the staged non-zero nominee accepts.
23. **Bounded, acyclic policy composition.** Policy composition must have a protocol-bounded, acyclic evaluation over existing authorized leaf-policy forms.
24. **Policy enforcement survives registry disable.** Disabling the policy registry prevents policy mutations but never disables enforcement of policies already attached to tokens.
25. **Fail-closed activation administration.** Feature activation and deactivation require an initialized non-zero activation admin and a matching caller, and only known features can be toggled.

## Protocol execution-context boundary

26. **Protected transaction context and replay state.** EVM callers cannot forge a transaction's authenticated identities or alter protocol nonce and replay state except by executing an authorized protocol transaction.
