# Precompile Invariants

Core security and soundness invariants for Base's stateful native precompiles, native token lifecycle, compliance policies, activation governance, and cryptographic precompile limits.

## Execution safety and activation

1. **Direct execution context**: A stateful precompile runs only in its own account context. Any call that borrows another account's execution context must be rejected.
2. **Static call immutability**: A static call to a stateful precompile cannot change persistent or transient state, deploy code, or emit logs, even during token initialization.
3. **Fork-correct execution and proof parity**: A stateful precompile exposes the operations defined for the block's protocol version and executes them under that version's rules. Later upgrades must not change the result of replaying an earlier block. For the same block, pre-state, and chain configuration, block execution and proof verification must agree on the precompile outcome, gas, logs, and state changes.
4. **Atomic precompile reverts**: A failed precompile call commits no state changes or logs from that call.
5. **Gas exhaustion and backing-store failures**: A precompile call that cannot meet a protocol gas requirement halts out of gas. If the execution engine cannot read or write required state in its backing store, execution fails without a valid EVM result. Neither failure is an application revert.
6. **Non-payable stateful precompiles**: Stateful precompiles reject calls carrying non-zero native value, with the sole historical exception of the activation registry before its non-payable rule took effect.
7. **Persistent precompile survival**: Empty-account clearing must not discard persistent precompile storage from the account that owns it.
8. **Bounded cryptographic inputs**: Protocol input limits on cryptographic precompiles are hard limits. A call exceeding an active limit must fail, and extra gas cannot buy an exception.
9. **Gas-proportional bounded native work**: Precompiles must never allow caller-controlled inputs to trigger unbounded or disproportionately expensive native computation, storage, or memory work relative to the gas charged, including on malformed inputs, reverted calls, and nested calls, while preserving historical execution results on earlier protocol versions.
10. **No calls to non-precompile contracts**: A stateful precompile never executes arbitrary EVM bytecode or calls a non-precompile contract to carry out an operation, including during token creation initialization calls and asset announcements. It may read state from or invoke only protocol-defined precompile operations.

## Native token factory and lifecycle

11. **Factory-exclusive token creation**: Only the factory can deploy a usable native token in the protocol-reserved namespace, and only while creation of its variant is active. Its address is determined by the creator, variant, and salt, and creation cannot overwrite existing code. Later disabling creation never disables existing tokens.
12. **Scoped factory bootstrap**: Only during token creation may the factory act with bootstrap authority, as itself and on the new token alone. Its exceptions cover designated initialization role checks and ordinary transfer policies. All other rules still apply, including the role checks for self-burn and seizure.

## Native token accounting and approvals

13. **Raw balance conservation and supply limits**: In raw token units, total supply equals the sum of all account balances. A transfer or seizure moves the same amount from source to recipient without changing total supply. Minting and burning change the affected account balance and total supply by the same amount. No debit may exceed its source balance, and the supply cap must stay at least the current supply and at most the protocol maximum.
14. **Forbidden token holders and destinations**: The zero address never holds tokens, grants an allowance, or receives an allowance. No mint, transfer, or seizure may credit the zero address. In protocol versions that forbid self-crediting, those operations also cannot credit the token's own address, without preventing recovery of a balance already held there.
15. **Owner-authorized spending**: Only an owner or that owner's valid permit may authorize a spender. An allowance-based transfer must stay within the debited owner's allowance for the actual caller. On success, it subtracts the transferred amount from a finite allowance and leaves an unlimited allowance unchanged. A direct transfer from the caller's own balance spends no allowance.
16. **Single-use, domain-bound permits**: A permit sets only the spender and allowance amount authorized by the non-zero owner's signature for the active chain, token, deadline, and current owner nonce. An expired permit is invalid, and successful use consumes that owner's permit nonce exactly once.

## Native token roles, compliance, and asset announcements

17. **Role-gated token privileges**: Outside factory-bootstrap exceptions, privileged token operations require the caller to hold the required active role on that token.
18. **Effective pause enforcement**: A paused token operation cannot run through any entry point, including batches, announcements, or factory bootstrap.
19. **Protected last default administrator**: Neither revocation nor ordinary role renunciation can remove a token's last default administrator. Only that sole remaining administrator can relinquish the role, through an explicit last-admin renunciation.
20. **Irreversible adminless role freeze**: Once a token has no default administrator, whether created without one or after its last default administrator renounces, no default administrator can ever be granted. Once creation is complete and no default administrator remains, role grants, admin-initiated role revocations, and role-admin changes remain permanently disabled, while existing role holders may still renounce their own roles.
21. **Operation-specific policy enforcement**: Outside factory bootstrap, an ordinary transfer must satisfy the token's sender and recipient policies, and the executor policy must authorize the caller on third-party transfers and, in protocol versions that apply it to direct owner transfers, on owner-executed transfers as well. Minting always requires an authorized mint recipient, and burning blocked funds always requires the sender policy to deny the debited account.
22. **Policy-bound seizure transfers**: A compliance seizure may debit only a non-zero account that is not exempt under the token's seizure-exemption policy. With no exemption policy configured, no account can be seized. The recipient must be different from the source, permitted as a credit destination under the active protocol version, and authorized by the token's seizure-receiver policy.
23. **Single-use, atomic asset announcements**: An asset announcement uses its token-scoped ID at most once, atomically with its operations, rejects nested announcements, and grants those operations no extra authority.

## Policy registry and activation governance

24. **Admin-gated policy mutations and two-step handoff**: Policy edits, pending-admin nominations, and admin renunciations require a non-zero caller matching the policy's current admin. An admin transfer completes only when the staged non-zero nominee accepts.
25. **Bounded, acyclic policy composition**: A composite policy may reference only a bounded number of existing custom leaf policies, or their inverses where supported, and can never contain another composite or a cycle.
26. **Live policy enforcement**: A token may attach only an existing policy to a supported operation, and enforcement evaluates that policy's current live state. Policy-registry writes require the registry to be active, and disabling the registry never stops evaluation of policies attached to tokens.
27. **Fail-closed activation authority**: Registry-controlled features start inactive. Only the current effective activation administrator may change feature availability. Where rotation is supported, only that administrator may appoint a non-zero successor, who replaces rather than supplements the previous authority. When no effective administrator exists, neither action is possible.

## Protocol execution-context boundary

28. **Read-only transaction context and native nonce interfaces**: The transaction-context and native nonce-manager precompiles are strictly read-only to EVM callers. Transaction-context queries expose only the current transaction's protocol-resolved sender, payer, and sender actor identity, and callers cannot forge, replace, or carry those identities across transactions. The native nonce interface permits queries for any account and any non-zero nonce key while giving EVM callers no authority to advance, clear, or otherwise mutate replay state.
