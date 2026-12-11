//! ETH transfer logs for `eth_simulateV1` with `traceTransfers` enabled.
//!
//! The inspector records one ERC-20 style `Transfer` log per ETH transfer, as the
//! [execution-apis spec](https://github.com/ethereum/execution-apis/blob/main/docs-api/docs/ethsimulatev1-notes.mdx)
//! for `eth_simulateV1` requires:
//!
//! - A log is returned only for a transfer that commits. When the frame that made
//!   the transfer reverts or fails — a callee reverting, a caller without
//!   balance, a depth-limit hit — its transfer leaves no log, even if the
//!   parent frame succeeds. revm invokes the `call`/`create` hooks before the
//!   frame takes its journal checkpoint, so a log journaled there survives the
//!   frame's revert. The log is therefore journaled only after the frame's
//!   checkpoint exists: when the frame's interpreter starts, or when the frame
//!   ends successfully without running code.
//! - A selfdestruct that moves ETH to another account produces a log.
//! - Unlike EIP-7708 logs, these logs are not part of the receipts: they are
//!   filtered out before the simulated block's receipts, logsBloom and
//!   receiptsRoot are computed, so those fields do not depend on the flag.

use alloy_primitives::{Address, Log, LogData, U256};
use revm::{
    Inspector,
    context::JournalTr,
    context_interface::ContextTr,
    interpreter::{
        CallInputs, CallOutcome, CreateInputs, CreateOutcome, CreateScheme, Interpreter,
    },
};
use revm_inspectors::transfer::{TRANSFER_EVENT_TOPIC, TRANSFER_LOG_EMITTER};

/// A non-zero ETH transfer made by a frame or a selfdestruct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthTransfer {
    /// Account the value is taken from.
    pub from: Address,
    /// Account the value is credited to.
    pub to: Address,
    /// Transferred amount in wei.
    pub value: U256,
}

impl EthTransfer {
    /// Returns the ERC-20 style `Transfer` log that `eth_simulateV1` reports for this transfer.
    pub fn log(&self) -> Log {
        Log {
            address: TRANSFER_LOG_EMITTER,
            data: LogData::new_unchecked(
                vec![TRANSFER_EVENT_TOPIC, self.from.into_word(), self.to.into_word()],
                alloy_primitives::Bytes::copy_from_slice(&self.value.to_be_bytes::<32>()),
            ),
        }
    }

    /// Returns `true` for the synthetic transfer logs this module produces, so callers can keep
    /// them out of the simulated block's receipts.
    pub fn is_synthetic_transfer_log(log: &Log) -> bool {
        log.address == TRANSFER_LOG_EMITTER
            && log.data.topics().first() == Some(&TRANSFER_EVENT_TOPIC)
    }
}

/// Inserts an `eth_simulateV1` transfer log for every committed non-zero ETH transfer.
///
/// Frames push their pending transfer in `call`/`create`, and the log is journaled once the
/// frame's checkpoint is known to survive its revert: in `initialize_interp`, or in
/// `call_end`/`create_end` for frames that finish without running code. Selfdestruct transfers
/// are journaled by the `selfdestruct` hook, inside the frame's checkpoint.
#[derive(Debug, Default)]
pub struct CommittedTransferInspector {
    /// One entry per open frame; holds the frame's transfer until its log is journaled.
    pending: Vec<Option<EthTransfer>>,
}

impl<CTX: ContextTr> Inspector<CTX> for CommittedTransferInspector {
    fn initialize_interp(&mut self, _interp: &mut Interpreter, context: &mut CTX) {
        if let Some(transfer) = self.pending.last_mut().and_then(Option::take) {
            context.journal_mut().log(transfer.log());
        }
    }

    fn call(&mut self, _context: &mut CTX, inputs: &mut CallInputs) -> Option<CallOutcome> {
        let transfer = inputs.transfer_value().filter(|value| !value.is_zero()).map(|value| {
            EthTransfer { from: inputs.transfer_from(), to: inputs.transfer_to(), value }
        });
        self.pending.push(transfer);
        None
    }

    fn call_end(&mut self, context: &mut CTX, _inputs: &CallInputs, outcome: &mut CallOutcome) {
        if let Some(transfer) = self.pending.pop().flatten()
            && outcome.result.is_ok()
        {
            context.journal_mut().log(transfer.log());
        }
    }

    fn create(&mut self, context: &mut CTX, inputs: &mut CreateInputs) -> Option<CreateOutcome> {
        let value = inputs.value();
        let transfer = if value.is_zero() || matches!(inputs.scheme(), CreateScheme::Custom { .. })
        {
            None
        } else {
            context.journal_mut().load_account(inputs.caller()).ok().map(|account| EthTransfer {
                from: inputs.caller(),
                to: inputs.created_address(account.data.info.nonce),
                value,
            })
        };
        self.pending.push(transfer);
        None
    }

    fn create_end(
        &mut self,
        context: &mut CTX,
        _inputs: &CreateInputs,
        outcome: &mut CreateOutcome,
    ) {
        if let Some(transfer) = self.pending.pop().flatten()
            && outcome.result.is_ok()
        {
            context.journal_mut().log(transfer.log());
        }
    }

    fn selfdestruct(&mut self, contract: Address, target: Address, value: U256) {
        // The hook runs inside the frame's checkpoint: a frame that reverts takes its
        // selfdestruct log with it, and a zero balance moves no ETH and leaves no log.
        if value.is_zero() {
            return;
        }
        self.pending
            .last_mut()
            .expect("selfdestruct runs inside an open frame")
            .get_or_insert(EthTransfer { from: contract, to: target, value });
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Bytes, address};
    use revm::{
        Context, InspectEvm, MainBuilder, MainContext, bytecode::Bytecode, context::TxEnv,
        context_interface::result::ExecutionResult, database::InMemoryDB, primitives::TxKind,
        state::AccountInfo,
    };

    use super::*;

    const CALLER: Address = address!("0x00000000000000000000000000000000000ca11e");
    const PROBE: Address = address!("0x0000000000000000000000000000000000000b0b");
    const REVERTER: Address = address!("0x00000000000000000000000000000000000c0de1");
    const FORWARDER: Address = address!("0x000000000000000000000000000000000000f0f0");
    const SUICIDE: Address = address!("0x0000000000000000000000000000000000500c1d");
    const RECIPIENT: Address = address!("0x000000000000000000000000000000000000c0c0");

    /// `CALL(gas, to, value, 0, 0, 0, 0)` followed by `POP`, ignoring the call result.
    fn call_with_value(to: Address, value: u8) -> Vec<u8> {
        let mut code = vec![0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, value, 0x73];
        code.extend_from_slice(to.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1, 0x50]);
        code
    }

    fn account(code: Vec<u8>, balance: u64) -> AccountInfo {
        AccountInfo {
            balance: U256::from(balance),
            ..AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from(code)))
        }
    }

    /// `SELFDESTRUCT(RECIPIENT)`.
    fn selfdestruct_code() -> Vec<u8> {
        let mut code = vec![0x73];
        code.extend_from_slice(RECIPIENT.as_slice());
        code.extend_from_slice(&[0xff]);
        code
    }

    /// Runs one call from `CALLER` to `PROBE` with `value` wei and returns its logs.
    fn traced_logs(probe_code: Vec<u8>, value: u64) -> Vec<Log> {
        // Sends 1 wei to the recipient, then reverts its own frame.
        let mut reverter_code = call_with_value(RECIPIENT, 1);
        reverter_code.extend_from_slice(&[0x60, 0, 0x60, 0, 0xfd]);

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            CALLER,
            AccountInfo { balance: U256::from(100), ..Default::default() },
        );
        db.insert_account_info(PROBE, account(probe_code, 10));
        db.insert_account_info(REVERTER, account(reverter_code, 10));
        // Sends 1 wei to the recipient and returns.
        db.insert_account_info(FORWARDER, account(call_with_value(RECIPIENT, 1), 0));
        // Self-destructs to RECIPIENT, carrying its whole balance.
        db.insert_account_info(SUICIDE, account(selfdestruct_code(), 2));

        let mut evm = Context::mainnet()
            .with_db(db)
            .build_mainnet_with_inspector(CommittedTransferInspector::default());
        let tx = TxEnv::builder()
            .caller(CALLER)
            .kind(TxKind::Call(PROBE))
            .value(U256::from(value))
            .gas_limit(1_000_000)
            .gas_price(0)
            .build()
            .unwrap();
        match evm.inspect_tx(tx).unwrap().result {
            ExecutionResult::Success { logs, .. } => logs,
            other => panic!("call did not succeed: {other:?}"),
        }
    }

    fn transfer(from: Address, to: Address, value: u64) -> Log {
        EthTransfer { from, to, value: U256::from(value) }.log()
    }

    #[test]
    fn logs_only_committed_transfers() {
        // The reverter frame fails, so neither its transfer nor the transfer it made leaves a
        // log; the transfers of the still-committing frames do.
        let mut probe_code = call_with_value(REVERTER, 1);
        probe_code.extend(call_with_value(RECIPIENT, 2));
        assert_eq!(
            traced_logs(probe_code, 3),
            vec![transfer(CALLER, PROBE, 3), transfer(PROBE, RECIPIENT, 2)]
        );
    }

    #[test]
    fn skips_transfer_without_balance() {
        // 0xff wei exceeds PROBE's balance, so that call fails and leaves no log.
        let mut probe_code = call_with_value(RECIPIENT, 0xff);
        probe_code.extend(call_with_value(RECIPIENT, 4));
        assert_eq!(traced_logs(probe_code, 0), vec![transfer(PROBE, RECIPIENT, 4)]);
    }

    #[test]
    fn transfer_log_precedes_callee_logs() {
        // A frame's transfer log comes before any log its callee emits.
        assert_eq!(
            traced_logs(call_with_value(FORWARDER, 2), 0),
            vec![transfer(PROBE, FORWARDER, 2), transfer(FORWARDER, RECIPIENT, 1)]
        );
    }

    #[test]
    fn logs_selfdestruct_transfer() {
        // The top-level call carries no value, so the only transfer is the selfdestruct of
        // PROBE's whole balance to RECIPIENT.
        assert_eq!(traced_logs(selfdestruct_code(), 0), vec![transfer(PROBE, RECIPIENT, 10)]);
    }
}
