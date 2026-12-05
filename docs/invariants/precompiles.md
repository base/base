# Precompiles Invariants

Core security, conservation, isolation, and access-control invariants for Base's enshrined stateful precompiles (B20 token factory and tokens, policy registry, activation registry, nonce manager, and transaction context) and bounded cryptographic precompiles.

## Execution isolation and bounded cryptography

1. **Direct-call execution only.** Every stateful precompile rejects calls running in another account's storage context before accessing storage, preventing precompile logic from acting on a borrowed caller identity or foreign storage.
2. **Static-call write isolation.** In a static call context, every persistent storage write, transient storage write, bytecode write, and log emission inside a stateful precompile fails, even under factory initialization privileges.
3. **Per-account storage isolation.** A stateful precompile modifies only its own account, except that the token factory may initialize the token account it creates.
4. **Atomic failure without gas refunds.** A failed precompile call commits no state changes or logs and earns no gas refund.
5. **Preserved failure categories.** Nested precompile operations preserve failure categories: out-of-gas halts the call, and database failures remain fatal rather than becoming application reverts.
6. **Bounded cryptographic precompile inputs.** Where active, variable-input elliptic-curve pairing and multi-scalar multiplication precompiles halt before curve arithmetic whenever calldata exceeds the active byte-length cap, regardless of gas forwarded.

## Feature activation and token creation

7. **Exclusive non-zero activation admin.** Only the effective non-zero activation administrator can change feature activation or, when rotation is enabled, appoint a non-zero successor.
8. **Deterministic token creation without overwrite.** Only the token factory deploys B20 tokens, for an active variant at a code-empty address determined by variant, creator, and salt.
9. **No public dispatch on undeployed tokens.** A token address with no code cannot serve public token operations.
10. **Narrow factory initialization privileges.** Bootstrap privileges apply only during factory creation with the factory as caller and never bypass pause state, balances, allowances, supply caps, mint-receiver policy, or seizure restrictions.

## Token conservation, authorization, and controls

11. **Exact token supply conservation.** Total supply changes only through checked mint and burn by the exact amount credited or debited. Transfers and seizures conserve supply, and no transfer, seizure, or burn can debit more than the source balance, even on a self-transfer.
12. **Bounded token supply caps.** No mint can raise total supply above the token's supply cap, and cap updates can never set the cap below current supply or above the protocol maximum.
13. **Delegated spending allowances.** Delegated transfers require the owner's allowance for the caller to cover the transfer amount, decrementing finite allowances by the exact moved amount while leaving unlimited allowances unchanged.
14. **Single-use, domain-bound permits.** A token permit grants only the spender and amount authorized by a non-zero owner's signature over the token's current typed-data domain, current nonce, and unexpired deadline; an expired permit or a nonce that cannot advance is invalid.
15. **Role-gated token operations.** Outside factory initialization, privileged token operations require their assigned role, and supply-cap and policy updates require the default administrator.
16. **Protected last admin and irreversible adminless freeze.** Ordinary revocation and renunciation can never remove a token's last recorded default admin; only explicit sole-admin renunciation can remove it. Once no default admins remain, all external role grants, administrative revocations, and role-admin changes are permanently disabled.
17. **Policy-gated transfers and mints.** Outside factory initialization, transfers enforce sender and receiver policies (and executor policy where applicable). Every mint enforces the mint-receiver policy, including during initialization.
18. **Policy-gated blocked-account burns.** A blocked-account burn requires the source to be denied by the transfer-sender policy.
19. **Default-closed seizure.** Seizure requires a non-exempt source and a distinct permitted destination; without a configured exemption policy, no source is seizable.
20. **Single-use, non-reentrant asset announcements.** Outside factory initialization, asset announcements require the operator role, cannot nest, grant no privilege to internal calls, and commit or revert atomically with per-token ID consumption.

## Policy registry integrity

21. **Admin-controlled policy edits and two-step handoff.** Policy edits, pending-admin nomination, and renunciation require the caller to match the policy's recorded admin, and an admin transfer completes only when the staged non-zero nominee accepts.
22. **Bounded acyclic policy composition.** A composite policy combines a bounded number of existing custom leaf policies or their supported inversions, never built-ins or other composites, so policy graphs stay acyclic.
23. **Fail-closed, read-only policy inversion.** An inverted policy is read-only and cannot be targeted by mutations; it denies when its base policy does not exist and otherwise negates the base decision.

## Protocol nonces and transaction context

24. **Protocol-only write boundary.** The nonce manager and transaction context expose only read-only getters to EVM callers; all nonce increments, replay-set updates, and transaction-context writes are reserved exclusively for protocol transaction execution.
25. **Isolated, non-wrapping keyed nonce channels.** Keyed nonce consumption advances exactly one account-and-key sequence without wrapping; transactions using the protocol nonce or nonce-free mode do not consume a keyed sequence.
26. **Live-entry-preserving replay protection.** Replay protection never admits a duplicate of, or evicts, an unexpired replay record.
