# `base-common-evm`

EVM implementation.

## Overview

Provides Base-specific EVM execution support. Maps upgrade activation timestamps to revm
`SpecId` values, and exposes `BaseEvm`, `BaseEvmFactory`, `BaseBlockExecutor`, and
`BaseBlockExecutorFactory` for executing blocks with the correct gas rules and precompile sets for
each upgrade. Also provides `AlloyReceiptBuilder` and `BaseReceiptBuilder` for constructing Base
receipts and
`ensure_create2_deployer` for Canyon upgrade compatibility.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-common-evm = { workspace = true }
```

```rust,ignore
use base_common_evm::{BaseEvmFactory, BasePrecompiles, BaseSpecId, BaseUpgrade};

let factory = BaseEvmFactory::default();
let precompiles = BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Beryl)).install();
```

## Deposit execution gas

Deposit transactions are exempt from the per-transaction gas limit cap. A deposit therefore
executes with its full declared gas limit, and only the gas it actually uses is reported as
used. Non-deposit transactions follow the standard transaction gas accounting unchanged.

## Gas-limit billing

Under the `GasLimitBilling` feature (gas-limit billing, activated by the Everest upgrade), the EVM
charges a non-deposit transaction for its full declared `gas_limit` instead of the
gas it consumed, so a transaction's fee is fixed by public inputs before it executes and a
high-tip transaction that reverts early costs what the execution it was sized for would have cost.
The rationale, billing rule, implementation boundaries, alternatives, and design decisions are in
[`docs/guides/GAS_LIMIT_BILLING.md`](../../../docs/guides/GAS_LIMIT_BILLING.md).

The mechanism is one hook: `BaseHandler::post_execution` spends the transaction's remaining gas and
drops its refund counter, between revm's refund step and the result gas, when the feature is active,
fee charging is enabled, and the transaction is not a deposit. Everything downstream (`ResultGas`,
the EIP-7623 floor, `reimburse_caller`, the operator-fee refund, `reward_beneficiary`) then observes
`gas_used == gas_limit` without further special cases, so the block executor, the payload builder,
and receipts agree by construction.

Immediately before the hook, the handler records the gas the transaction metered (what it would
have been billed without the feature: spent less the capped EIP-3529 refund, raised to the EIP-7623
floor) in `MeteredGas`, a per-transaction thread-local slot that the
caller of `transact` takes right after the call returns.
The payload builder reports it in its
`BUILDER_ACCEPTED` transaction event; nothing on the consensus path reads it.

| Component | Feature off | Feature on |
|---|---|---|
| Sender debit | `gas_used * effective_gas_price`; unused gas, EIP-3529 refunds and the operator-fee surplus are reimbursed | `gas_limit * effective_gas_price`; nothing is reimbursed |
| Coinbase tip, `BaseFeeVault`, `OperatorFeeVault` | on `gas_used` | on `gas_limit` |
| Receipt `gasUsed`, `cumulativeGasUsed`, header `gas_used` | metered | `gas_limit`, so `gasUsed * effectiveGasPrice` is the fee paid and receipts still sum to the header |
| `eth_call`, `eth_estimateGas`, `eth_simulateV1` with `validation=false` (`disable_fee_charge`) | metered | metered: simulation bills nothing, so estimation still finds the gas a call needs and a simulated call without `gas` does not consume the block's remaining gas |
| `eth_simulateV1` with `validation=true`, `debug_trace*` / `trace_*` replays of included transactions (fee charging on) | metered | the reserved gas, as a receipt reports it, with call frames and per-opcode trace costs still metered |
| Deposit transactions | no fee, metered gas | no fee, metered gas |
| L1 data fee, DA footprint, intrinsic gas, pool ordering | unchanged | unchanged |

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
