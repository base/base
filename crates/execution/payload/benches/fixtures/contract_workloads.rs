//! One block of contract calls for the wall-clock build-loop benchmark, complementing the plain
//! transfers of `native_build_loop.rs`.

use alloy_primitives::{Address, Bytes};
use base_execution_payload_builder::{
    REJECTION_CACHE_MAX_CAPACITY, REJECTION_CACHE_TTL, RejectionCache,
};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, InMemoryDB},
    interpreter::op,
};

use crate::fixture::{Ctx, Pool, payload_context_with_gas_limit, transaction};

/// What each transaction of a block executes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Workload {
    /// Plain value transfers.
    Transfers,
    /// Arithmetic and jumps, with no state access.
    Instructions,
    /// Storage reads and writes, hashing and nested calls.
    Mixed,
}

impl Workload {
    pub(crate) const ALL: [Self; 3] = [Self::Transfers, Self::Instructions, Self::Mixed];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Transfers => "transfers",
            Self::Instructions => "instructions",
            Self::Mixed => "mixed",
        }
    }

    /// Transactions per block.
    pub(crate) const fn transactions(self) -> usize {
        match self {
            Self::Transfers => 1_000,
            Self::Instructions => 100,
            Self::Mixed => 200,
        }
    }

    const fn gas_limit(self) -> u64 {
        match self {
            Self::Transfers => 21_000,
            Self::Instructions | Self::Mixed => 1_000_000,
        }
    }

    /// Loop iterations per transaction and the loop body, which keeps the counter on the stack.
    fn program(self) -> Option<(u16, Vec<u8>)> {
        match self {
            Self::Transfers => None,
            Self::Instructions => Some((10_000, Vec::new())),
            Self::Mixed => {
                // Increment the storage slot numbered by the counter.
                let mut body = vec![op::DUP1, op::SLOAD, op::PUSH1, 1, op::ADD];
                body.extend([op::DUP2, op::SSTORE]);
                // Hash the counter.
                body.extend([op::DUP1, op::PUSH0, op::MSTORE]);
                body.extend([op::PUSH1, 32, op::PUSH0, op::KECCAK256, op::POP]);
                // Call a contract that returns immediately.
                body.extend([op::PUSH0; 5]);
                body.push(op::PUSH20);
                body.extend(Self::CALLEE);
                body.extend([op::GAS, op::CALL, op::POP]);
                Some((10, body))
            }
        }
    }

    const CONTRACT: Address = Address::repeat_byte(0xc0);
    const CALLEE: Address = Address::repeat_byte(0xc1);

    /// Admits one block of this workload's transactions and deploys the contracts they call.
    pub(crate) fn pool(self) -> (Pool, InMemoryDB) {
        let mut db = InMemoryDB::default();
        if let Some((iterations, body)) = self.program() {
            const LOOP_START: u8 = 3;
            let mut code = vec![op::PUSH2];
            code.extend(iterations.to_be_bytes());
            code.push(op::JUMPDEST);
            code.extend(body);
            code.extend([op::PUSH1, 1, op::SWAP1, op::SUB]);
            code.extend([op::DUP1, op::PUSH1, LOOP_START, op::JUMPI, op::STOP]);
            for (address, code) in [(Self::CONTRACT, code), (Self::CALLEE, vec![op::STOP])] {
                let code = Bytecode::new_legacy(Bytes::from(code));
                db.insert_account_info(&address, AccountInfo::default().with_code(code));
            }
        }
        let transactions = (0..self.transactions())
            .map(|index| transaction(index, Self::CONTRACT, self.gas_limit(), 1, Vec::new()))
            .collect();
        (Pool::admit(transactions, &mut db), db)
    }

    /// A payload context whose block fits every transaction's gas limit.
    pub(crate) fn context(self) -> Ctx {
        payload_context_with_gas_limit(
            RejectionCache::new(REJECTION_CACHE_MAX_CAPACITY, REJECTION_CACHE_TTL),
            self.transactions() as u64 * self.gas_limit(),
        )
    }
}
