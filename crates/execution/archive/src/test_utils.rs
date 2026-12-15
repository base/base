//! Hermetic fixtures for archive tests: a signed OP chain across the Canyon fork and a node
//! that serves it.
//!
//! [`FixtureNode`] is hand-rolled rather than a `mockall` mock because it serves one
//! internally consistent chain (blocks, changesets, and replayed state) across every
//! [`BlockSource`] and [`NodeState`] method.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use alloy_consensus::{
    Eip658Value, Header, Receipt, SignableTransaction, TxEip1559, TxReceipt,
    constants::{EMPTY_ROOT_HASH, KECCAK_EMPTY},
    proofs::calculate_transaction_root,
};
use alloy_eips::eip4895::Withdrawals;
use alloy_primitives::{
    Address, B256, Bloom, Bytes as AlloyBytes, Log, Sealable, TxKind, U256, keccak256,
};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use async_trait::async_trait;
use base_common_consensus::{BaseReceipt, BaseTxEnvelope, DepositReceipt, TxDeposit};
use base_common_genesis::BaseUpgrade;
use base_execution_chainspec::BaseChainSpec;
use base_execution_consensus::calculate_receipt_root_no_memo;

use crate::{
    AccountChange, AccountInfo, ArchiveError, BlockBody, BlockData, BlockSource, BlockVerifier,
    LocalAvailability, NodeState, StorageChange,
};

/// Timestamp of the fixture genesis block.
pub const GENESIS_TIMESTAMP: u64 = 1_700_000_000;
/// Seconds between fixture blocks.
pub const BLOCK_TIME: u64 = 2;
/// Blocks per segment used by most tests.
pub const TEST_N: u64 = 8;
/// Blocks at which the sparse account and sparse slot change.
pub const SPARSE_BLOCKS: [u64; 4] = [8, 12, 31, 32];
/// Slot of `contracts[1]` that changes only at [`SPARSE_BLOCKS`].
pub const SPARSE_SLOT: B256 = B256::with_last_byte(0x55);
/// Fixture contract bytecode.
pub const CONTRACT_CODE: [u8; 4] = [0x60, 0x00, 0x60, 0x00];
/// Per-test network budget.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Accounts and storage after a block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FixtureState {
    /// Existing accounts.
    pub accounts: BTreeMap<Address, AccountInfo>,
    /// Storage slots that were ever written.
    pub storage: BTreeMap<(Address, B256), U256>,
}

/// A signed OP chain with deposits, transfers, logs, and storage writes straddling Canyon.
#[derive(Debug, Clone)]
pub struct ChainFixture {
    /// Blocks `0..len`.
    pub blocks: Vec<BlockData>,
    /// State after each block.
    pub states: Vec<FixtureState>,
    /// Chain spec with Canyon at [`Self::canyon_block`].
    pub chain_spec: Arc<BaseChainSpec>,
    /// First block with Canyon active.
    pub canyon_block: u64,
    /// Transaction signers.
    pub senders: Vec<Address>,
    /// Deposit sender.
    pub depositor: Address,
    /// Recipient of every transfer.
    pub recipient: Address,
    /// Account that changes only at [`SPARSE_BLOCKS`].
    pub sparse: Address,
    /// Log-emitting contracts.
    pub contracts: [Address; 3],
    /// Event signatures used as topic 0.
    pub events: [B256; 2],
}

impl ChainFixture {
    /// Builds `len` blocks with Canyon activating at `canyon_block`.
    pub fn new(len: u64, canyon_block: u64) -> Self {
        let mut spec = BaseChainSpec::sepolia();
        assert!(spec.set_hardfork_activation_timestamp(BaseUpgrade::Regolith, 0), "regolith set");
        assert!(
            spec.set_hardfork_activation_timestamp(
                BaseUpgrade::Canyon,
                GENESIS_TIMESTAMP + BLOCK_TIME * canyon_block
            ),
            "canyon set"
        );
        let chain_spec = Arc::new(spec);
        let signers: Vec<PrivateKeySigner> = (1u8..=3)
            .map(|i| PrivateKeySigner::from_bytes(&B256::with_last_byte(i)).expect("valid key"))
            .collect();
        let senders: Vec<Address> = signers.iter().map(PrivateKeySigner::address).collect();
        let depositor = Address::with_last_byte(0xde);
        let recipient = Address::with_last_byte(0xee);
        let sparse = Address::with_last_byte(0x5a);
        let contracts = [
            Address::with_last_byte(0xc0),
            Address::with_last_byte(0xc1),
            Address::with_last_byte(0xc2),
        ];
        let events = [keccak256("Transfer"), keccak256("Approval")];
        let code_hash = keccak256(CONTRACT_CODE);

        let mut state = FixtureState::default();
        for sender in &senders {
            state.accounts.insert(
                *sender,
                AccountInfo {
                    nonce: 0,
                    balance: U256::from(10u64.pow(18)),
                    code_hash: KECCAK_EMPTY,
                },
            );
        }
        state.accounts.insert(
            depositor,
            AccountInfo { nonce: 0, balance: U256::ZERO, code_hash: KECCAK_EMPTY },
        );
        for contract in contracts {
            state
                .accounts
                .insert(contract, AccountInfo { nonce: 1, balance: U256::ZERO, code_hash });
        }
        let genesis = Header {
            number: 0,
            timestamp: GENESIS_TIMESTAMP,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            ..Default::default()
        };
        let mut blocks = vec![BlockData {
            header: genesis,
            body: BlockBody::default(),
            senders: vec![],
            receipts: vec![],
            account_changes: vec![],
            storage_changes: vec![],
        }];
        let mut states = vec![state.clone()];

        for number in 1..len {
            let before = state.clone();
            let timestamp = GENESIS_TIMESTAMP + BLOCK_TIME * number;
            let canyon = number >= canyon_block;
            let mut transactions = Vec::new();
            let mut tx_senders = Vec::new();
            let mut receipts = Vec::new();
            let mut gas = 0;

            let deposit = TxDeposit {
                source_hash: keccak256(number.to_be_bytes()),
                from: depositor,
                to: TxKind::Call(Address::with_last_byte(0x15)),
                mint: 0,
                value: U256::ZERO,
                gas_limit: 1_000_000,
                is_system_transaction: false,
                input: AlloyBytes::from(number.to_be_bytes().to_vec()),
            };
            transactions.push(BaseTxEnvelope::Deposit(deposit.seal_slow()));
            tx_senders.push(depositor);
            gas += 50_000;
            let depositor_account = state.accounts.get_mut(&depositor).expect("depositor");
            receipts.push(BaseReceipt::Deposit(DepositReceipt {
                inner: Receipt {
                    status: Eip658Value::Eip658(true),
                    cumulative_gas_used: gas,
                    logs: vec![],
                },
                deposit_nonce: Some(depositor_account.nonce),
                deposit_receipt_version: canyon.then_some(1),
            }));
            depositor_account.nonce += 1;

            let mut transfers: Vec<(usize, Address, U256, Vec<Log>)> = Vec::new();
            for j in 1..=2u64 {
                let (address, topic0) = if number % 7 == 5 {
                    if j == 1 { (contracts[0], events[1]) } else { (contracts[1], events[0]) }
                } else {
                    (contracts[((number + j) % 3) as usize], events[((number * j) % 2) as usize])
                };
                let log = Log::new_unchecked(
                    address,
                    vec![topic0, B256::from(U256::from(number))],
                    AlloyBytes::from(number.to_be_bytes().to_vec()),
                );
                transfers.push((
                    ((number + j) % 3) as usize,
                    recipient,
                    U256::from(1_000 + number),
                    vec![log],
                ));
            }
            if SPARSE_BLOCKS.contains(&number) {
                transfers.push(((number % 3) as usize, sparse, U256::from(7), vec![]));
            }
            for (idx, to, value, logs) in transfers {
                let account = state.accounts.get_mut(&senders[idx]).expect("sender");
                let tx = TxEip1559 {
                    chain_id: chain_spec.chain.id(),
                    nonce: account.nonce,
                    gas_limit: 21_000,
                    max_fee_per_gas: 1,
                    max_priority_fee_per_gas: 0,
                    to: TxKind::Call(to),
                    value,
                    ..Default::default()
                };
                let signature = signers[idx].sign_hash_sync(&tx.signature_hash()).expect("signs");
                transactions.push(BaseTxEnvelope::Eip1559(tx.into_signed(signature)));
                tx_senders.push(senders[idx]);
                account.nonce += 1;
                account.balance -= value;
                state
                    .accounts
                    .entry(to)
                    .or_insert(AccountInfo {
                        nonce: 0,
                        balance: U256::ZERO,
                        code_hash: KECCAK_EMPTY,
                    })
                    .balance += value;
                gas += 21_000;
                receipts.push(BaseReceipt::Eip1559(Receipt {
                    status: Eip658Value::Eip658(true),
                    cumulative_gas_used: gas,
                    logs,
                }));
            }
            state
                .storage
                .insert((contracts[0], B256::from(U256::from(number % 3))), U256::from(number));
            if SPARSE_BLOCKS.contains(&number) {
                state.storage.insert((contracts[1], SPARSE_SLOT), U256::from(number));
            }

            let account_changes = state
                .accounts
                .iter()
                .filter(|(address, info)| before.accounts.get(*address) != Some(*info))
                .map(|(address, _)| AccountChange {
                    address: *address,
                    before: before.accounts.get(address).copied(),
                })
                .collect();
            let storage_changes = state
                .storage
                .iter()
                .filter(|(key, value)| before.storage.get(*key) != Some(*value))
                .map(|((address, slot), _)| StorageChange {
                    address: *address,
                    slot: *slot,
                    before: before.storage.get(&(*address, *slot)).copied().unwrap_or_default(),
                })
                .collect();
            let body = BlockBody { transactions, withdrawals: canyon.then(Withdrawals::default) };
            let parent = blocks.last().expect("parent");
            let header = Header {
                parent_hash: parent.hash(),
                number,
                timestamp,
                gas_limit: 30_000_000,
                gas_used: gas,
                base_fee_per_gas: Some(1),
                state_root: keccak256(number.to_be_bytes()),
                transactions_root: calculate_transaction_root(&body.transactions),
                receipts_root: calculate_receipt_root_no_memo(
                    &receipts,
                    chain_spec.as_ref(),
                    timestamp,
                ),
                logs_bloom: receipts.iter().fold(Bloom::ZERO, |bloom, r| bloom | r.bloom()),
                withdrawals_root: canyon.then_some(EMPTY_ROOT_HASH),
                ..Default::default()
            };
            blocks.push(BlockData {
                header,
                body,
                senders: tx_senders,
                receipts,
                account_changes,
                storage_changes,
            });
            states.push(state.clone());
        }
        Self {
            blocks,
            states,
            chain_spec,
            canyon_block,
            senders,
            depositor,
            recipient,
            sparse,
            contracts,
            events,
        }
    }

    /// Standard fixture: 41 blocks (5 segments of [`TEST_N`] + 1 block), Canyon at block 13.
    pub fn standard() -> Self {
        Self::new(5 * TEST_N + 1, 13)
    }

    /// Replaces the deposit input of block `number` with `len` zero bytes and relinks headers.
    pub fn with_deposit_input(mut self, number: u64, len: usize) -> Self {
        let block = &mut self.blocks[number as usize];
        let BaseTxEnvelope::Deposit(deposit) = &block.body.transactions[0] else {
            panic!("block {number} starts with a deposit");
        };
        let mut deposit = deposit.inner().clone();
        deposit.input = AlloyBytes::from(vec![0u8; len]);
        block.body.transactions[0] = BaseTxEnvelope::Deposit(deposit.seal_slow());
        block.header.transactions_root = calculate_transaction_root(&block.body.transactions);
        for next in number as usize + 1..self.blocks.len() {
            self.blocks[next].header.parent_hash = self.blocks[next - 1].hash();
        }
        self
    }

    /// Verifier for this chain.
    pub fn verifier(&self) -> BlockVerifier {
        BlockVerifier::new(Arc::clone(&self.chain_spec))
    }
}

/// [`BlockSource`] and [`NodeState`] over a [`ChainFixture`].
#[derive(Debug)]
pub struct FixtureNode {
    /// Underlying chain.
    pub fixture: Arc<ChainFixture>,
    /// Finalized block number.
    pub finalized: Mutex<Option<u64>>,
    /// Simulated local availability.
    pub availability: Mutex<LocalAvailability>,
    /// Whether `canonical_hash` answers (false forces linkage verification).
    pub serve_canonical_hashes: Mutex<bool>,
}

impl FixtureNode {
    /// Unpruned node with the whole fixture finalized.
    pub fn new(fixture: Arc<ChainFixture>) -> Self {
        let last = fixture.blocks.len() as u64 - 1;
        Self {
            fixture,
            finalized: Mutex::new(Some(last)),
            availability: Mutex::new(LocalAvailability::default()),
            serve_canonical_hashes: Mutex::new(true),
        }
    }

    /// Block `number` from the fixture.
    pub fn block(&self, number: u64) -> Option<&BlockData> {
        self.fixture.blocks.get(number as usize)
    }
}

impl BlockSource for FixtureNode {
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
        Ok(*self.finalized.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
        Ok(*self.availability.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        Ok(self.block(number).map(|b| b.header.clone()))
    }

    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
        Ok(self.block(number).map(|b| b.body.clone()))
    }

    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
        Ok(self.block(number).map(|b| b.receipts.clone()))
    }

    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
        let avail = self.availability()?;
        if avail.senders > number {
            return Ok(None);
        }
        Ok(self.block(number).map(|b| b.senders.clone()))
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        Ok(self.block(number).map(|b| b.account_changes.clone()).unwrap_or_default())
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        Ok(self.block(number).map(|b| b.storage_changes.clone()).unwrap_or_default())
    }
}

#[async_trait]
impl NodeState for FixtureNode {
    async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError> {
        if !*self.serve_canonical_hashes.lock().unwrap_or_else(PoisonError::into_inner) {
            return Ok(None);
        }
        Ok(self.block(number).map(BlockData::hash))
    }

    async fn account_at(
        &self,
        block: u64,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        Ok(self.fixture.states.get(block as usize).and_then(|s| s.accounts.get(&address).copied()))
    }

    async fn storage_at(
        &self,
        block: u64,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        Ok(self
            .fixture
            .states
            .get(block as usize)
            .and_then(|s| s.storage.get(&(address, slot)).copied())
            .unwrap_or_default())
    }

    async fn bytecode(&self, code_hash: B256) -> Result<Option<AlloyBytes>, ArchiveError> {
        Ok((code_hash == keccak256(CONTRACT_CODE)).then(|| AlloyBytes::from_static(&CONTRACT_CODE)))
    }
}
