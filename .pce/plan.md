# IMMF-212: Include native persistent storage in `eth_createAccessList`

## Outcome

`pr` — plan only, against `protocols/base-base` `releases/v1.6.0` at `c3fe94a0d`. The proposed fix changes the access list produced by one RPC, not how a transaction executes. It is an alternative to [#113](https://coinbase.ghe.com/protocols/base-base/pull/113), not a patch stacked on it.

## Requirements

1. Report persistent slots actually loaded for reads or writes at installed native precompile storage addresses in the **first** simulation, including loads in reverted frames.
2. Keep Reth’s opcode-derived entries, treatment of caller entries and address exclusions, ordering and deduplication. Include native slots even when their owner is already warm.
3. Install the merged list before Reth’s gas replay. Preserve request preparation, validation and the distinction between an RPC error and an execution error in a result.
4. Keep collection local to the request. No shared storage-provider hook, fork change, third execution, or upstream dependency change.

## Execution consensus

No block, builder or validation path calls the RPC override. Bedrock, Regolith, Canyon, Delta, Ecotone, Fjord, Granite, Holocene, the Sepolia Pectra blob schedule, Isthmus, Jovian, Azul, Beryl, Cobalt and Denim therefore keep the same success/revert, bytes, logs, gas and state for every block input. Everest is unset on mainnet and Sepolia (`crates/common/chains/src/config.rs`); test it on its local genesis only. No handler or precompile implementation changes on any fork.

## Design

Base inherits `EthCall::create_access_list_with` in `crates/execution/rpc/src/eth/call.rs`. Pinned Reth `2b20e42`, `rpc-eth-api/src/helpers/call.rs:481–526`, uses `AccessListInspector::step` (`revm-inspectors 0.44.3`, `src/access_list.rs`). It sees bytecode `SLOAD`/`SSTORE`, not `EvmPrecompileStorageProvider::{sload,sstore}` (`crates/common/precompile-storage/src/evm.rs`). Keep the inspector. Add only what it cannot see:

1. Override **`create_access_list_with` only** in `impl EthCall for BaseEthApi`. Mirror the pinned body, including `prepare_call_env`, state overrides and the first non-committing `transact` with the original caller list. Leave `create_access_list_at`, block resolution and pending forecasts alone.
2. After that call returns, take `AccessListInspector::into_touched_slots()`. For each account in `result.state` with nonempty `account.storage`, ask **this EVM’s** `precompiles().get(address)`. For each match, insert every storage key (32-byte big endian) into that address’s slot set, regardless of warmth, changed value or account touched flag. Do not use the tx destination, frame address, static warm set or a hard-coded prefix as the filter.
3. Convert the merged map to one entry per address and `AccessList::sort()` as upstream does. Keep inspector-only empty entries; add no address for empty journal storage. Do not re-seed the map: the inspector already removed excluded caller entries (sender, destination/created address, static precompiles and eligible 7702 authorities). Actual slots can re-add those addresses.
4. Set this list on `tx_env` before the existing success check. A first-pass revert/halt returns the merged list with **first-pass** gas and embedded error; no replay. On success, disable inspection and run the unchanged second `transact` against uncommitted state with the emitted list. Report **second-pass** gas and its optional execution error, never union its state. Either `transact` returning `Err` propagates as a JSON-RPC error without a result.

**Why not #113?** At `36304a961` its feature-gated `NativeStorageAccesses` captures address/key events in scoped thread-local storage around the synchronous inspected run. This gives attribution at source and survives rollback, even if a future journal prunes slots. But an RPC-enabled build puts a TLS check in the common provider’s per-access path, and recording before read admission can count an attempted load that never happened. The proposed scan instead runs once per RPC over first-pass accounts plus matching slots; there is no TLS check in ordinary execution. It trades event provenance for the following pinned invariants.

### Assumptions and stop conditions

- **Retention.** `BaseEvm::transact_raw` uses `InspectEvm::inspect_tx` for ordinary inspected transactions. `revm-context 43.0.3` `journal/inner.rs::finalize` takes the account map, not a changed-slot diff. `revm-context-interface 43.0.2` `journaled_state/entry.rs` restores values or cold flags on storage rollback without deleting the key. Prove a read-only load and a rolled-back write reach the RPC output.
- **Precision.** Warming the caller list sets a separate access map (`journal.rs::warm_access_list`); Alloy `0.39.0` `overrides.rs` commits overrides into the simulation DB, not the journal. `journaled_state/account.rs::sload_concrete_error` rejects a skipped vacant cold slot before insertion. Confirm with unused-slot and skipped-load controls below; a slot genuinely loaded earlier remains in scope even if a later attempt is skipped.
- **Ownership.** `BasePrecompiles::install_with_observer` installs static handlers and `BerylLookup`; Alloy `PrecompilesMap::get` handles both. This is an **address filter, not a provenance trace**. Check the supported native persistent paths’ storage owners (including cross-precompile reads) against the installed map; check that request preparation/handler activity cannot materialize unrelated slots at those addresses. Do not claim coverage for arbitrary storage at non-precompile addresses.
- If these checks fail on the pin, or the returned state is unavailable, pruned or prepopulated, **stop and bring the counterexample to review**. Do not silently broaden to all accounts, weaken the assertions, or fall back to #113. Recheck the copied Reth flow and these invariants on pin changes.

## Fork routing

No new fork, resolver arm or resolver test. Use the requested block’s installed precompiles: no Base stateful precompile before Beryl; Beryl adds dynamic B20s and static factory, policy and activation handlers; Cobalt adds the nonce manager. Existing routing selects subsequent versions. TxContext transient storage is not persistent storage.

## Wire surface

No new RPC, parameter, response field, selector, ABI, error type or event. Only list contents and any consequent replay gas/outcome may change. Existing Base-transaction rejection stays in place. No changes to tracing, `eth_call`, `eth_estimateGas` or `eth_simulateV1`.

## Storage and gas

No committed writes, storage-layout change or change to intrinsic gas, precompile metering, admission, warmth or refunds. Native account/code/balance-only accesses, `TLOAD`/`TSTORE`, unused DB overrides and cold accesses rejected **before** load do not add keys. A longer list can increase intrinsic gas or change the replay path. This is neither a gas-minimizing list nor a fixed-point algorithm.

## Files

This draft changes only `.pce/plan.md`. After separate approval, limit implementation to:

- `crates/execution/rpc/src/eth/call.rs`: trait override and local union logic. Read the initial list with `request.as_ref().access_list.clone().unwrap_or_default()`. Pinned Reth’s `RpcTypes::TransactionRequest` implements `AsRef<alloy_rpc_types_eth::TransactionRequest>` (`rpc-convert/src/rpc.rs`); that request’s `access_list` field is public. The `alloy-network 2.5.0` `TransactionBuilder::access_list()` getter used by #113 just borrows that field. Use the field here, and import `reth_evm::TransactionEnvMut` for `tx_env.set_access_list(...)` on replay. Neither requires an RPC manifest change.
- `crates/execution/runner/tests/rpc_native_access_list.rs`: new wire tests and test-local fixtures using `TestHarness` (pattern in `rpc_simulate.rs`).
- `crates/execution/runner/Cargo.toml`: `[[test]]` for `rpc_native_access_list`, `required-features = ["test-utils"]`; add existing workspace `base-common-precompiles` and `alloy-sol-types` as dev-dependencies for typed calls. `Cargo.lock`: runner dependency membership only. No shared crate edits, features, version bumps or external fixtures.

## Tests

Use a pinned test block and known account state. Reuse #113’s initialized stablecoin genesis fixture and typed ABI calls; compute expected keys from the frozen layouts in `common/core_storage.rs` and `activation/storage.rs` under `crates/common/precompiles/src`, not from the RPC or its journal. Compare exact key sets, owners and multiplicities, not just non-emptiness.

| Runner case | Required observation |
| --- | --- |
| `balance_of_by_fork` | Pin separate genesis blocks at Azul, Beryl, Cobalt, Denim and local Everest. Use the same B20 stablecoin address, seeded holder balance (42), `balanceOf(holder)` calldata and empty caller list on each. Give the token one byte of `STOP` code on **all** forks: its nonempty code hash satisfies `ContractStorage::is_initialized`; before Beryl the bytecode simply stops. On Beryl, Cobalt, Denim and Everest, `eth_call` must decode to 42 and `eth_createAccessList` must succeed with exactly one token entry whose only key is `keccak256(abi.encode(holder, balances_slot))`. On Azul, assert empty return bytes, no embedded error and no entry for that same token. For Beryl and Denim, derive test-local genesis configs from `build_test_genesis_cobalt`, retaining `activationAdminAddress` and enabling only forks through the one under test. |
| `direct_b20_transfer` | At Everest, a successful ordinary `transfer` between distinct holders with default policies lists exactly both balance keys, the pause word and packed transfer-policy word under the token. |
| `static_registry` | `isActivated(feature)` lists exactly `features[feature]` at `ActivationRegistryStorage::ADDRESS`; no admin slot. Derive the mapping key from the feature ID and offset 0 of `base.activation_registry`. For B20 use balances at offset 4, allowances at 5, packed policies at 9 and pause at 11 of `base.b20`. |
| `disabled_policy_cross_owner` | At Cobalt, leave `features[ActivationFeature::PolicyRegistry.id()]` unset. Send a well-formed `createPolicy(holder, BLOCKLIST)` with zero value and ample gas directly to `PolicyRegistryStorage::ADDRESS`. `eth_call` must revert with `FeatureNotActivated(feature)` bytes for that ID (`policy/dispatch.rs` gates writes before routing). With no caller list, `eth_createAccessList` must return an embedded execution error and exactly the `features[feature]` key under `ActivationRegistryStorage::ADDRESS`, with no entry under the policy registry. This pins the native load’s owner even on revert; a policy view would bypass the gate. |
| `routed_b20` | A test-local bytecode caller performs an ordinary finite-allowance `transferFrom` with default policies. Expect the four transfer keys plus the owner/spender allowance at the **token**, not at the caller; also retain an independent opcode-read slot of the caller. |
| `reverted_frame` | A child successfully exercises native writes, then reverts; its parent catches the revert and completes. Expect the same native keys, including a write unique to the child, with the pre-call balance visible afterward. This distinguishes accesses from committed changes. |
| `unused_override` | Override two distinct balance slots at the same token, read only one, and verify its overridden value independently. Only the read key is returned. An unused prewarmed slot at an inspector-excluded destination must not reappear via the journal. |
| `skipped_cold` | At Everest read admission, exercise a single fresh registry feature slot. Verify the operation reaches the storage admission boundary: a matched warm-slot control succeeds with the same post-intrinsic execution budget, a generously funded cold control lists the slot, and the skipped cold run halts without that key. An intrinsic failure or pre-dispatch failure does not pass. |
| `compatibility` | On Azul and Cobalt compare an ordinary opcode/account-access fixture with pinned inspector behavior. Check caller entries at non-excluded addresses survive, unused excluded entries stay out, and repeated/native-overlapping entries sort and deduplicate. |
| `first_pass_error` | For a completed top-level revert or halt after a native load, check the merged list, embedded error and gas against a single execution with the original list. A first-pass validation failure instead produces no result. |
| `gas_replay` | Compare success gas and omitted `error` with independent uninspected execution of the emitted list on identical state/env. Also distinguish replay revert/halt (replay gas and embedded error) from replay validation failure (JSON-RPC error only). Establish first-pass success independently in both replay-failure fixtures. |

For the gas oracle, use one unvalidated `eth_simulateV1` call at Cobalt with the same parent state, active spec, overrides, gas limit and caller or emitted list as appropriate. Use a block-environment-independent fixture, and establish that the two lists meter different gas on success so reporting the wrong pass would fail the test. Do not use `eth_estimateGas` as exact gas used. If an independent pass or cold-admission control cannot be established with this harness, flag the missing evidence before implementation approval rather than substituting a synthetic map assertion.

Run the new runner target with `cargo nextest run --locked -p base-node-runner --all-features --test rpc_native_access_list`; rerun runner `rpc_simulate`, `rpc_timestamp_ms`, `rpc_gas_limit_billing` and `create_access_list_rejects_base_tx_request` in `base-execution-base-tx-rpc-node`. Run formatting, locked Clippy for the affected crates and `etc/scripts/ci/check-crate-deps.sh`. These are future acceptance checks, not test results.

## Golden tests

None change: no ABI fingerprint, fork golden or expected execution result should be re-blessed.
