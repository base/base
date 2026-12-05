# Precompiles Invariants

Security, conservation, access-control, and isolation invariants for Base's enshrined stateful precompiles (B20 token factory, B20 asset and stablecoin tokens, policy registry, activation registry, nonce manager, and transaction context) and bounded cryptographic precompiles.

## Execution context, storage isolation, and bounded crypto

1. **Upgrade-bound precompile surface.** Each enshrined stateful precompile exposes only the interface and implementation bound to the active protocol upgrade. Unknown selectors and undecodable arguments revert before executing the requested operation.
2. **Direct-call execution only.** Every stateful precompile rejects calls running in another account's storage context before accessing storage, preventing precompile logic from acting on a borrowed caller identity or foreign storage.
3. **Static-call write isolation.** In a static call context, every persistent storage write, transient storage write, bytecode write, and log emission inside a stateful precompile fails, even under factory initialization privileges.
4. **Non-payable stateful precompiles.** Stateful precompiles reject calls carrying native value before executing logic, except that the activation registry retains its historical payable behavior until value rejection activates.
5. **Call-stipend guard and metered storage.** Within a non-static metered precompile call, any persistent storage write halts out-of-gas unless remaining gas strictly exceeds the EVM call stipend, and an unaffordable storage write leaves storage unchanged.
6. **Per-account storage isolation.** Each stateful precompile writes storage, code, and logs only under its own address, except when the token factory initializes a newly created token's address. Persistent precompile accounts are protected against empty-account pruning.
7. **Atomic failure without gas refunds.** A failed precompile call commits no state changes or logs and earns no gas refund.
8. **Fatal errors are never swallowed.** Out-of-gas and database failures in nested or batched precompile operations propagate directly and are never converted into application reverts.
9. **Bounded cryptographic precompile inputs.** Where active, variable-input elliptic-curve pairing and multi-scalar multiplication precompiles halt before curve arithmetic whenever calldata exceeds the active byte-length cap, regardless of gas forwarded.

## Feature activation and token creation

10. **Exclusive non-zero activation admin.** Only the effective non-zero activation administrator can activate or deactivate features, and a zero caller or unset administrator is always unauthorized.
11. **Admin rotation precedence.** Where administrator rotation is enabled, only the current administrator can appoint a non-zero successor, and a stored successor takes precedence over the configured fallback.
12. **Non-disruptive feature toggling.** A feature toggle must change the feature's current state. Disabling a token variant prevents new creation without freezing existing tokens, and disabling the policy registry prevents mutations without disabling reads.
13. **Deterministic token creation without overwrite.** Only the token factory can deploy a B20 token, deriving its address from variant, immediate creator, and salt, and requiring an activated variant and a target address holding no code. Public token dispatch reverts on any supported variant address that holds no code.
14. **Atomic token creation.** Token code installation, initial state, optional initial admin grant, and all initialization calls commit together or revert together.
15. **Narrow factory initialization privileges.** Bootstrap privileges apply only during factory creation with the factory as caller. They waive only selected role checks, the adminless lock for non-default roles, and ordinary transfer policies, never pause state, balances, allowances, supply caps, mint-receiver policy, or seizure restrictions.

## Token conservation, authorization, and controls

16. **Exact token supply conservation.** Total supply changes only through mint and burn using checked arithmetic, increasing by the exact total credited and decreasing by the exact total debited. Transfers and seizures move balances without changing supply, and no transfer, seizure, or burn can debit more than the source balance, even on a self-transfer.
17. **Bounded token supply caps.** No mint can raise total supply above the token's supply cap. Cap updates can never set the cap below current supply or above the protocol maximum.
18. **Valid credit recipients and debit senders.** Every credit requires a non-zero recipient, and once self-credit rejection activates, the token's own address is also ineligible. Transfers and seizures require a non-zero source.
19. **Direct transfers and approvals.** Direct transfers debit only the immediate caller, and approvals require non-zero owner and spender addresses.
20. **Delegated spending allowances.** Delegated transfers require the owner's allowance for the caller to cover the transfer amount, decrementing finite allowances by the exact moved amount while leaving unlimited allowances unchanged.
21. **Single-use, domain-bound permits.** Token permits require a non-zero recovered owner signing over the token's typed-data domain (current name, version, chain ID, token address), spender, value, current owner nonce, and an unexpired deadline. Valid permits increment the owner's nonce once without wraparound before granting the allowance.
22. **Role-gated token operations.** Outside factory initialization, minting, blocked-account burning, pausing, unpausing, metadata updates, and asset operator actions each require their dedicated role, while cap updates and policy binding require the default admin role. Self-burning and seizing never bypass their dedicated roles.
23. **Role administration and self-renunciation.** Outside factory initialization, granting, revoking, or changing a role's admin role requires holding the target role's current admin role. Accounts can renounce only their own roles, with self-confirmation.
24. **Protected last admin and irreversible adminless freeze.** Ordinary revocation and renunciation can never remove a token's last recorded default admin; only explicit sole-admin renunciation can remove it. Once no default admins remain, all external role grants, administrative revocations, and role-admin changes are permanently disabled.
25. **Feature-scoped pausing.** Pausing transfers, mints, burns, or seizures blocks only that operation, including during factory initialization.
26. **Policy-gated transfers and mints.** Outside factory initialization, transfers enforce sender and receiver policies (and executor policy where applicable). Every mint enforces the mint-receiver policy, including during initialization.
27. **Default-closed seizure and blocked-account burns.** Blocked-account burns require the source to fail the transfer-sender policy. Seizure requires a non-exempt source and a distinct permitted destination; until the exemption policy is configured, all accounts are exempt and no account can be seized.
28. **Display-only asset multipliers.** Asset multiplier updates must be strictly positive, and capped at the protocol maximum once scheduled multipliers are enabled, affecting only scaled display values without altering raw balances or supply. Where scheduling is supported, at most one future change may be pending at a time and an effective change cannot be cancelled.
29. **Single-use, non-reentrant asset announcements.** Outside factory initialization, asset announcements require the operator role, and internal calls inherit the caller's existing privileges without escalation. An announcement cannot nest another announcement, and its calls and per-token ID consumption commit or revert atomically.

## Policy registry integrity

30. **Permanent policy identifiers and valid token bindings.** Each custom policy starts with a non-zero initial admin and receives a permanent, unique, type-tagged identifier whose allocation fails rather than wrapping. A token can bind only a supported scope to an existing policy.
31. **Admin-controlled policy edits.** Edits, pending-admin nomination, and renunciation require the caller to match the policy's recorded admin address. Membership edits must match the policy type and stay within the batch cap.
32. **Two-step policy admin handoff.** An admin transfer completes only when the staged non-zero nominee accepts. Both acceptance and renunciation clear any pending nomination.
33. **Fixed built-in policies.** The built-in allow-all and block-all policies always return their fixed decisions.
34. **Bounded acyclic policy composition.** A composite policy combines a bounded number of existing custom leaf policies or their supported inversions, never built-ins or other composites. Unions permit if any child permits; intersections require every child to permit.
35. **Fail-closed, read-only policy inversion.** An inverted policy is read-only and cannot be targeted by mutations. It denies when its base policy does not exist and otherwise negates the base decision.

## Protocol nonces and transaction context

36. **Protocol-only write boundary.** The nonce manager and transaction context expose only read-only getters to EVM callers. All nonce increments, replay-set updates, and transaction-context writes are reserved exclusively for the protocol transaction execution layer.
37. **Isolated, non-wrapping 2D nonce channels.** Each account and key nonce channel advances strictly by one and rejects overflow rather than wrapping. Neither the protocol nonce key nor the nonce-free sentinel key is a keyed channel, and the protocol nonce key is not readable through the nonce manager.
38. **Live-entry-preserving expiring replay protection.** Atomic replay recording requires a non-zero replay ID and an expiry strictly in the future within the permitted replay window. Live duplicates are rejected, and a live record is never evicted to admit another.
39. **Atomic single-transaction context publication.** A native Base transaction publishes its non-zero sender, payer, and actor ID atomically into transient storage scoped to that transaction. When unset, getters fall back deterministically to the transaction origin.
