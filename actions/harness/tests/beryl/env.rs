//! Shared test environment for Base Beryl action tests.

use alloy_consensus::TxReceipt;
use alloy_primitives::{Address, B256, Bytes, LogData, TxKind, U256, hex, keccak256, uint};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_action_harness::{
    ActionL2Source, ActionTestHarness, Batcher, BatcherConfig, L1MinerConfig, L2Sequencer,
    SharedL1Chain, TEST_ACCOUNT_ADDRESS, TestAccount, TestRollupConfigBuilder, TestRollupNode,
    VerifierPipeline,
};
use base_batcher_encoder::{DaType, EncoderConfig};
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};
use base_common_precompiles::{
    ActivationFeature, ActivationRegistryStorage, B20FactoryStorage, B20Variant,
    IActivationRegistry, IB20, IB20Factory, IPolicyRegistry,
};
use base_precompile_storage::StorageKey;
use base_test_utils::Account;

/// L2 timestamp where the Beryl fork activates in these tests.
const BERYL_ACTIVATION_TIMESTAMP: u64 = 4;

/// L2 timestamp where the Cobalt fork activates in tests that opt into it.
const COBALT_ACTIVATION_TIMESTAMP: u64 = 8;

/// B-20 token storage slot for `total_supply`.
const B20_TOTAL_SUPPLY_SLOT: U256 =
    uint!(0xc78b71fee795ddd74aff64ea9b2474194c938c3196430e10bb5f01ed48434003_U256);

/// B-20 token storage slot for `balances`.
const B20_BALANCES_SLOT: U256 =
    uint!(0xc78b71fee795ddd74aff64ea9b2474194c938c3196430e10bb5f01ed48434004_U256);

/// B-20 token storage slot for `allowances`.
const B20_ALLOWANCES_SLOT: U256 =
    uint!(0xc78b71fee795ddd74aff64ea9b2474194c938c3196430e10bb5f01ed48434005_U256);

/// Storage slot where staticcall probes store the call success flag.
const PROBE_CALL_SUCCESS_SLOT: U256 = U256::ZERO;

/// Storage slot where staticcall probes store the first returned word.
const PROBE_RETURN_WORD_SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);

/// Storage slot where staticcall probes store the returned byte length.
const PROBE_RETURN_SIZE_SLOT: U256 = U256::from_limbs([2, 0, 0, 0]);

/// Storage slot where staticcall probes store `keccak256(returndata)`.
const PROBE_RETURN_HASH_SLOT: U256 = U256::from_limbs([3, 0, 0, 0]);

/// Test environment preconfigured to cross Base Beryl at L2 block 2.
///
/// Every block built through [`Self::build_block`] or [`Self::build_empty_block`] is recorded so
/// [`Self::derive`] can replay the whole chain through the verifier.
pub(crate) struct BerylTestEnv {
    /// Sequencer used to build Beryl precompile blocks. Private so every block goes through
    /// [`Self::build_block`] and is replayed by [`Self::derive`].
    sequencer: L2Sequencer,
    harness: ActionTestHarness,
    batcher_cfg: BatcherConfig,
    node: TestRollupNode<VerifierPipeline>,
    chain: SharedL1Chain,
    chain_id: u64,
    bob_account: TestAccount,
    blocks: Vec<BaseBlock>,
}

impl BerylTestEnv {
    /// Gas limit used for B-20 precompile transactions.
    const B20_GAS_LIMIT: u64 = 10_000_000;

    /// Gas limit used for B-20 staticcall probe transactions.
    const B20_PROBE_GAS_LIMIT: u64 = 1_000_000;

    /// Fixed decimals for the default B-20 token variant.
    pub(crate) const B20_DECIMALS: u8 = 6;

    /// Name for the default B-20 token variant.
    pub(crate) const B20_NAME: &str = "Action B20";

    /// Symbol for the default B-20 token variant.
    pub(crate) const B20_SYMBOL: &str = "AB20";

    /// Fixed decimals for the stablecoin B-20 token variant.
    pub(crate) const B20_STABLECOIN_DECIMALS: u8 = 6;

    /// Name for the stablecoin B-20 token variant.
    pub(crate) const B20_STABLECOIN_NAME: &str = "Action USD";

    /// Symbol for the stablecoin B-20 token variant.
    pub(crate) const B20_STABLECOIN_SYMBOL: &str = "AUSD";

    /// ISO 4217 currency code for the stablecoin B-20 token variant.
    pub(crate) const B20_STABLECOIN_CURRENCY: &str = "USD";

    /// Fixed decimals for the asset B-20 token variant.
    pub(crate) const B20_ASSET_DECIMALS: u8 = 6;

    /// Name for the asset B-20 token variant.
    pub(crate) const B20_ASSET_NAME: &str = "Action Asset";

    /// Symbol for the asset B-20 token variant.
    pub(crate) const B20_ASSET_SYMBOL: &str = "AAST";

    /// Initial B-20 supply minted to Alice.
    pub(crate) const B20_INITIAL_SUPPLY: u64 = 1_000_000;

    /// Amount transferred from Alice to Bob.
    pub(crate) const B20_BOB_TRANSFER: u64 = 100_000;

    /// Amount transferred from Bob to Carol.
    pub(crate) const B20_CAROL_TRANSFER: u64 = 25_000;

    /// Allowance Alice approves for Bob.
    pub(crate) const B20_BOB_ALLOWANCE: u64 = 50_000;

    /// Amount Bob transfers from Alice to Carol using allowance.
    pub(crate) const B20_TRANSFER_FROM_CAROL: u64 = 40_000;

    /// Alternate salt for a second token creation used in deactivation/re-activation tests.
    pub(crate) const ALT_SALT: B256 = B256::repeat_byte(0x43);

    /// Creates an environment with all forks through Azul active at genesis
    /// and Base Beryl active at timestamp 4.
    pub(crate) fn new() -> Self {
        Self::with_cobalt_activation(None)
    }

    /// Creates an environment with Base Beryl and Cobalt scheduled.
    pub(crate) fn new_with_cobalt() -> Self {
        Self::with_cobalt_activation(Some(COBALT_ACTIVATION_TIMESTAMP))
    }

    /// Creates an environment, crosses the Beryl boundary with an empty block, and activates
    /// every feature in `features` in the next block.
    pub(crate) async fn with_features(features: &[B256]) -> Self {
        let mut env = Self::new();
        env.build_empty_block().await;

        let activations =
            features.iter().map(|feature| env.activate_feature_tx(*feature)).collect();
        let block = env.build_block(activations).await;
        for index in 0..features.len() {
            assert!(
                env.user_tx_succeeded(&block, index),
                "feature activation {index} must succeed"
            );
        }
        env
    }

    fn with_cobalt_activation(cobalt_activation: Option<u64>) -> Self {
        let batcher_cfg = BatcherConfig {
            encoder: EncoderConfig { da_type: DaType::Calldata, ..EncoderConfig::default() },
            ..Default::default()
        };

        let mut rollup_cfg_builder = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
            .through_isthmus()
            .with_jovian_at(0)
            .with_azul_at(0)
            .with_beryl_at(BERYL_ACTIVATION_TIMESTAMP);
        if let Some(cobalt_activation) = cobalt_activation {
            rollup_cfg_builder = rollup_cfg_builder.with_cobalt_at(cobalt_activation);
        }
        let rollup_cfg = rollup_cfg_builder.build();
        let chain_id = rollup_cfg.l2_chain_id.id();
        let harness = ActionTestHarness::new(L1MinerConfig::default(), rollup_cfg);

        let l1_chain = SharedL1Chain::from_blocks(harness.l1.chain().to_vec());
        let mut sequencer = harness.create_l2_sequencer(l1_chain);

        let (node, chain) = harness.create_test_rollup_node_from_sequencer(
            &mut sequencer,
            SharedL1Chain::from_blocks(harness.l1.chain().to_vec()),
        );

        let bob_account = TestAccount::new(Account::Bob.signer_b256());

        Self {
            sequencer,
            harness,
            batcher_cfg,
            node,
            chain,
            chain_id,
            bob_account,
            blocks: Vec::new(),
        }
    }

    /// Returns the funded test account that creates and holds the B-20 supply.
    pub(crate) const fn alice() -> Address {
        TEST_ACCOUNT_ADDRESS
    }

    /// Returns Bob's recipient address for B-20 transfer assertions.
    pub(crate) const fn bob() -> Address {
        Account::Bob.address()
    }

    /// Returns Carol's recipient address for B-20 transfer assertions.
    pub(crate) const fn carol() -> Address {
        Account::Charlie.address()
    }

    /// Returns the L2 chain ID used by the Beryl test environment.
    pub(crate) const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// Activation registry feature ID for the B-20 asset precompile.
    pub(crate) const fn b20_asset_feature() -> B256 {
        ActivationFeature::B20Asset.id()
    }

    /// Activation registry feature ID for the B-20 stablecoin precompile.
    pub(crate) const fn b20_stablecoin_feature() -> B256 {
        ActivationFeature::B20Stablecoin.id()
    }

    /// Activation registry feature ID for the policy registry precompile.
    pub(crate) const fn policy_registry_feature() -> B256 {
        ActivationFeature::PolicyRegistry.id()
    }

    /// Computes the expected policy ID for a custom policy.
    ///
    /// IDs are encoded as `(type_discriminant << 56) | counter` where the counter is a
    /// global monotonic sequence. Counters 0 and 1 are reserved for the built-in policies,
    /// so the first custom policy always gets counter 2.
    pub(crate) const fn policy_id(policy_type: IPolicyRegistry::PolicyType, counter: u64) -> u64 {
        (policy_type as u64) << 56 | counter
    }

    /// ABI-encodes `address` as a returned word.
    pub(crate) fn address_word(address: Address) -> U256 {
        U256::from_be_slice(address.into_word().as_slice())
    }

    /// Returns the deterministic salt used to create the B-20 token.
    pub(crate) const fn b20_token_salt() -> B256 {
        B256::repeat_byte(0x42)
    }

    /// Returns the deterministic salt used to create the B-20 stablecoin token.
    pub(crate) const fn b20_stablecoin_salt() -> B256 {
        B256::repeat_byte(0x45)
    }

    /// Returns the deterministic salt used to create the B-20 security token.
    pub(crate) const fn b20_security_salt() -> B256 {
        B256::repeat_byte(0x46)
    }

    /// Returns the deterministic B-20 token address created by Alice.
    pub(crate) fn b20_token_address(&self) -> Address {
        B20Variant::Asset.compute_address(Self::alice(), Self::b20_token_salt()).0
    }

    /// Returns the deterministic B-20 stablecoin address created by Alice.
    pub(crate) fn b20_stablecoin_address(&self) -> Address {
        B20Variant::Stablecoin.compute_address(Self::alice(), Self::b20_stablecoin_salt()).0
    }

    /// Returns the deterministic B-20 security token address created by Alice.
    pub(crate) fn b20_security_address(&self) -> Address {
        B20Variant::Asset.compute_address(Self::alice(), Self::b20_security_salt()).0
    }

    /// Creation parameters for the default B-20 token.
    pub(crate) fn b20_token_params() -> IB20Factory::B20AssetCreateParams {
        IB20Factory::B20AssetCreateParams {
            version: B20Variant::Asset.supported_version(),
            name: Self::B20_NAME.to_string(),
            symbol: Self::B20_SYMBOL.to_string(),
            initialAdmin: Self::alice(),
            decimals: Self::B20_DECIMALS,
        }
    }

    /// Creation parameters for the stablecoin B-20 token.
    pub(crate) fn b20_stablecoin_params() -> IB20Factory::B20StablecoinCreateParams {
        IB20Factory::B20StablecoinCreateParams {
            version: B20Variant::Stablecoin.supported_version(),
            name: Self::B20_STABLECOIN_NAME.to_string(),
            symbol: Self::B20_STABLECOIN_SYMBOL.to_string(),
            initialAdmin: Self::alice(),
            currency: Self::B20_STABLECOIN_CURRENCY.to_string(),
        }
    }

    /// Init call that mints the initial supply to Alice.
    fn mint_initial_supply_call() -> Bytes {
        IB20::mintCall { to: Self::alice(), amount: U256::from(Self::B20_INITIAL_SUPPLY) }
            .abi_encode()
            .into()
    }

    /// Builds and records the next L2 block with `transactions`.
    pub(crate) async fn build_block(&mut self, transactions: Vec<BaseTxEnvelope>) -> BaseBlock {
        let block = self.sequencer.build_next_block_with_transactions(transactions).await;
        self.blocks.push(block.clone());
        block
    }

    /// Builds and records the next L2 block without user transactions.
    pub(crate) async fn build_empty_block(&mut self) -> BaseBlock {
        self.build_block(Vec::new()).await
    }

    /// Returns whether `address` has deployed code at the sequencer head.
    pub(crate) fn has_code(&self, address: Address) -> bool {
        self.sequencer.has_code(address)
    }

    /// Creates and signs a test-account transaction.
    fn create_tx(&self, to: TxKind, input: Bytes, gas_limit: u64) -> BaseTxEnvelope {
        let account = self.sequencer.test_account();
        let mut account = account.lock().expect("test account lock");
        account.create_tx(self.chain_id, to, input, U256::ZERO, gas_limit)
    }

    /// Creates a transaction from Alice that sends `call` to `target`.
    pub(crate) fn call_tx(&self, target: Address, call: impl SolCall) -> BaseTxEnvelope {
        self.create_tx(TxKind::Call(target), call.abi_encode().into(), Self::B20_GAS_LIMIT)
    }

    /// Creates a transaction from Bob that sends `call` to `target`.
    pub(crate) fn bob_call_tx(&mut self, target: Address, call: impl SolCall) -> BaseTxEnvelope {
        self.bob_account.create_tx(
            self.chain_id,
            TxKind::Call(target),
            call.abi_encode().into(),
            U256::ZERO,
            Self::B20_GAS_LIMIT,
        )
    }

    /// Creates a B-20 factory `createB20` transaction.
    pub(crate) fn create_b20_tx(
        &self,
        variant: IB20Factory::B20Variant,
        salt: B256,
        params: Bytes,
        init_calls: Vec<Bytes>,
    ) -> BaseTxEnvelope {
        self.call_tx(
            B20FactoryStorage::ADDRESS,
            IB20Factory::createB20Call { variant, salt, params, initCalls: init_calls },
        )
    }

    /// Creates a transaction that calls the B-20 token factory with the default salt.
    pub(crate) fn create_b20_token_tx(&self) -> BaseTxEnvelope {
        self.create_b20_token_with_salt_tx(Self::b20_token_salt())
    }

    /// Creates a transaction that calls the B-20 token factory with the given `salt`.
    pub(crate) fn create_b20_token_with_salt_tx(&self, salt: B256) -> BaseTxEnvelope {
        self.create_b20_token_with_init_calls_tx(salt, Vec::new())
    }

    /// Creates the default B-20 token at `salt`, running `init_calls` before the initial mint.
    pub(crate) fn create_b20_token_with_init_calls_tx(
        &self,
        salt: B256,
        mut init_calls: Vec<Bytes>,
    ) -> BaseTxEnvelope {
        init_calls.push(Self::mint_initial_supply_call());
        self.create_b20_tx(
            IB20Factory::B20Variant::ASSET,
            salt,
            Self::b20_token_params().abi_encode().into(),
            init_calls,
        )
    }

    /// Creates a transaction that calls the B-20 token factory for a stablecoin.
    pub(crate) fn create_b20_stablecoin_tx(&self) -> BaseTxEnvelope {
        self.create_b20_tx(
            IB20Factory::B20Variant::STABLECOIN,
            Self::b20_stablecoin_salt(),
            Self::b20_stablecoin_params().abi_encode().into(),
            vec![Self::mint_initial_supply_call()],
        )
    }

    /// Creates a transaction that calls the B-20 token factory for a security token.
    pub(crate) fn create_b20_security_tx(&self) -> BaseTxEnvelope {
        let params = IB20Factory::B20AssetCreateParams {
            version: B20Variant::Asset.supported_version(),
            name: Self::B20_ASSET_NAME.to_string(),
            symbol: Self::B20_ASSET_SYMBOL.to_string(),
            initialAdmin: Self::alice(),
            decimals: Self::B20_ASSET_DECIMALS,
        };
        self.create_b20_tx(
            IB20Factory::B20Variant::ASSET,
            Self::b20_security_salt(),
            params.abi_encode().into(),
            vec![Self::mint_initial_supply_call()],
        )
    }

    /// Builds a block with `create_tx` and asserts it deployed `token` with the initial supply
    /// minted to Alice.
    pub(crate) async fn create_token(
        &mut self,
        token: Address,
        create_tx: BaseTxEnvelope,
    ) -> BaseBlock {
        let block = self.build_block(vec![create_tx]).await;
        assert!(self.user_tx_succeeded(&block, 0), "B-20 creation transaction must succeed");
        assert!(self.has_code(token), "B-20 token code must be deployed");
        self.assert_transfer_log(
            &block,
            0,
            token,
            Address::ZERO,
            Self::alice(),
            Self::B20_INITIAL_SUPPLY,
        );
        self.assert_total_supply(token, Self::B20_INITIAL_SUPPLY);
        self.assert_balances(token, Self::B20_INITIAL_SUPPLY, 0, 0);
        block
    }

    /// Creates and signs a transaction that deploys a staticcall probe for `target`.
    pub(crate) fn deploy_staticcall_probe_tx(&self, target: Address) -> (Address, BaseTxEnvelope) {
        let account = self.sequencer.test_account();
        let mut account = account.lock().expect("test account lock");
        let address = account.address().create(account.nonce());
        let tx = account.create_tx(
            self.chain_id,
            TxKind::Create,
            Self::staticcall_probe_init_code(target),
            U256::ZERO,
            Self::B20_PROBE_GAS_LIMIT,
        );
        (address, tx)
    }

    /// Creates a transaction that calls a deployed staticcall probe with arbitrary calldata.
    pub(crate) fn call_staticcall_probe_tx(&self, probe: Address, input: Bytes) -> BaseTxEnvelope {
        self.create_tx(TxKind::Call(probe), input, Self::B20_PROBE_GAS_LIMIT)
    }

    /// Creates an activation registry `activate(feature)` transaction signed by the admin.
    ///
    /// The test rollup config sets `TEST_ACCOUNT_ADDRESS` as the activation admin.
    pub(crate) fn activate_feature_tx(&self, feature: B256) -> BaseTxEnvelope {
        self.call_tx(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::activateCall { feature },
        )
    }

    /// Creates an activation registry `deactivate(feature)` transaction signed by the admin.
    pub(crate) fn deactivate_feature_tx(&self, feature: B256) -> BaseTxEnvelope {
        self.call_tx(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::deactivateCall { feature },
        )
    }

    /// Creates an activation registry `setAdmin(newAdmin)` transaction signed by the admin.
    pub(crate) fn set_activation_admin_tx(&self, new_admin: Address) -> BaseTxEnvelope {
        self.call_tx(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::setAdminCall { newAdmin: new_admin },
        )
    }

    /// Deploys one staticcall probe per case in one block, executes every case in the next block,
    /// and asserts the full returndata payload of each.
    pub(crate) async fn assert_staticcall_cases(
        &mut self,
        target: Address,
        cases: Vec<StaticcallCase>,
    ) {
        let (probes, deployments): (Vec<_>, Vec<_>) =
            cases.iter().map(|_| self.deploy_staticcall_probe_tx(target)).unzip();

        let deploy_block = self.build_block(deployments).await;
        for index in 0..cases.len() {
            assert!(
                self.user_tx_succeeded(&deploy_block, index),
                "staticcall probe deployment {index} must succeed"
            );
        }

        let calls = probes
            .iter()
            .zip(&cases)
            .map(|(probe, case)| {
                self.call_staticcall_probe_tx(*probe, Bytes::from(case.input.clone()))
            })
            .collect();
        let call_block = self.build_block(calls).await;

        for (index, (probe, case)) in probes.iter().zip(&cases).enumerate() {
            assert!(
                self.user_tx_succeeded(&call_block, index),
                "{} probe transaction must succeed",
                case.label
            );
            assert!(self.probe_call_succeeded(*probe), "{} staticcall must succeed", case.label);
            assert_eq!(
                self.probe_return_word(*probe),
                case.expected_word,
                "{} staticcall must return the expected first word",
                case.label
            );
            assert_eq!(
                self.probe_return_size(*probe),
                U256::from(case.expected_returndata.len()),
                "{} staticcall must return the expected byte length",
                case.label
            );
            assert_eq!(
                self.probe_return_hash(*probe),
                keccak256(&case.expected_returndata),
                "{} staticcall must return the expected ABI payload",
                case.label
            );
        }
    }

    /// Reads the B-20 token's total supply from storage.
    fn b20_total_supply(&self, token: Address) -> U256 {
        self.sequencer.storage_at(token, B20_TOTAL_SUPPLY_SLOT)
    }

    /// Reads a B-20 account balance from storage.
    fn b20_balance(&self, token: Address, account: Address) -> U256 {
        self.sequencer.storage_at(token, account.mapping_slot(B20_BALANCES_SLOT))
    }

    /// Reads a B-20 allowance from storage.
    fn b20_allowance(&self, token: Address, owner: Address, spender: Address) -> U256 {
        let slot = spender.mapping_slot(owner.mapping_slot(B20_ALLOWANCES_SLOT));
        self.sequencer.storage_at(token, slot)
    }

    /// Asserts a token's total supply from storage.
    #[track_caller]
    pub(crate) fn assert_total_supply(&self, token: Address, expected: u64) {
        assert_eq!(
            self.b20_total_supply(token),
            U256::from(expected),
            "B-20 total supply must match expected value"
        );
    }

    /// Asserts one account's token balance from storage.
    #[track_caller]
    pub(crate) fn assert_balance(&self, token: Address, account: Address, expected: u64) {
        assert_eq!(
            self.b20_balance(token, account),
            U256::from(expected),
            "B-20 balance for {account} must match expected value"
        );
    }

    /// Asserts the Alice, Bob, and Carol token balances from storage.
    #[track_caller]
    pub(crate) fn assert_balances(&self, token: Address, alice: u64, bob: u64, carol: u64) {
        self.assert_balance(token, Self::alice(), alice);
        self.assert_balance(token, Self::bob(), bob);
        self.assert_balance(token, Self::carol(), carol);
    }

    /// Asserts a token allowance from storage.
    #[track_caller]
    pub(crate) fn assert_allowance(
        &self,
        token: Address,
        owner: Address,
        spender: Address,
        expected: u64,
    ) {
        assert_eq!(
            self.b20_allowance(token, owner, spender),
            U256::from(expected),
            "B-20 allowance must match expected value"
        );
    }

    /// Reads whether a staticcall probe's most recent call succeeded.
    pub(crate) fn probe_call_succeeded(&self, probe: Address) -> bool {
        self.sequencer.storage_at(probe, PROBE_CALL_SUCCESS_SLOT) == U256::ONE
    }

    /// Reads the first returned word from a staticcall probe's most recent call.
    pub(crate) fn probe_return_word(&self, probe: Address) -> U256 {
        self.sequencer.storage_at(probe, PROBE_RETURN_WORD_SLOT)
    }

    /// Reads the returned byte length from a staticcall probe's most recent call.
    fn probe_return_size(&self, probe: Address) -> U256 {
        self.sequencer.storage_at(probe, PROBE_RETURN_SIZE_SLOT)
    }

    /// Reads `keccak256(returndata)` from a staticcall probe's most recent call.
    fn probe_return_hash(&self, probe: Address) -> B256 {
        B256::from(self.sequencer.storage_at(probe, PROBE_RETURN_HASH_SLOT).to_be_bytes::<32>())
    }

    /// Returns whether a user transaction in `block` succeeded.
    pub(crate) fn user_tx_succeeded(&self, block: &BaseBlock, user_tx_index: usize) -> bool {
        self.user_tx_receipt(block, user_tx_index).status()
    }

    /// Returns the receipt for a non-deposit transaction in `block`.
    fn user_tx_receipt(&self, block: &BaseBlock, user_tx_index: usize) -> BaseReceipt {
        let deposit_count = block
            .body
            .transactions
            .iter()
            .take_while(|tx| matches!(tx, BaseTxEnvelope::Deposit(_)))
            .count();
        let receipts = self
            .sequencer
            .receipts_at(block.header.number)
            .unwrap_or_else(|| panic!("receipts must exist for L2 block {}", block.header.number));
        receipts
            .into_iter()
            .nth(deposit_count + user_tx_index)
            .unwrap_or_else(|| panic!("user tx receipt {user_tx_index} must exist"))
    }

    /// Returns whether a user transaction emitted `expected` from `emitter`.
    pub(crate) fn log_emitted(
        &self,
        block: &BaseBlock,
        user_tx_index: usize,
        emitter: Address,
        expected: &LogData,
    ) -> bool {
        self.user_tx_receipt(block, user_tx_index)
            .logs()
            .iter()
            .any(|log| log.address == emitter && log.data == *expected)
    }

    /// Asserts that a user transaction emitted `expected` from `emitter`.
    #[track_caller]
    pub(crate) fn assert_log(
        &self,
        block: &BaseBlock,
        user_tx_index: usize,
        emitter: Address,
        expected: LogData,
    ) {
        assert!(
            self.log_emitted(block, user_tx_index, emitter, &expected),
            "transaction {user_tx_index} must emit the expected event from {emitter}; \
             expected={expected:?}, logs={:?}",
            self.user_tx_receipt(block, user_tx_index).logs()
        );
    }

    /// Asserts that a user transaction emitted a B-20 `Transfer` event.
    #[track_caller]
    pub(crate) fn assert_transfer_log(
        &self,
        block: &BaseBlock,
        user_tx_index: usize,
        token: Address,
        from: Address,
        to: Address,
        amount: u64,
    ) {
        let expected = IB20::Transfer { from, to, amount: U256::from(amount) }.encode_log_data();
        self.assert_log(block, user_tx_index, token, expected);
    }

    /// Asserts that a user transaction emitted a B-20 `Approval` event.
    #[track_caller]
    pub(crate) fn assert_approval_log(
        &self,
        block: &BaseBlock,
        user_tx_index: usize,
        token: Address,
        owner: Address,
        spender: Address,
        amount: u64,
    ) {
        let expected =
            IB20::Approval { owner, spender, amount: U256::from(amount) }.encode_log_data();
        self.assert_log(block, user_tx_index, token, expected);
    }

    /// Batches every recorded L2 block, derives each one, and asserts the final safe head.
    pub(crate) async fn derive(mut self) {
        let batcher = Batcher::new(
            ActionL2Source::new(),
            &self.harness.rollup_config,
            self.batcher_cfg.clone(),
        );
        self.node.initialize().await;

        let expected_safe_head = self.blocks.len() as u64;
        for (index, block) in self.blocks.into_iter().enumerate() {
            batcher.push_block(block);
            batcher.advance(&mut self.harness.l1).await;
            self.chain.push(self.harness.l1.tip().clone());
            let derived = self.node.run_until_idle().await;
            assert_eq!(derived, 1, "L1 block {} should derive exactly one L2 block", index + 1);
        }

        assert_eq!(
            self.node.l2_safe_number(),
            expected_safe_head,
            "all {expected_safe_head} L2 blocks must derive through the Beryl boundary"
        );
    }

    fn staticcall_probe_init_code(target: Address) -> Bytes {
        let mut runtime = Vec::with_capacity(65);
        runtime.extend_from_slice(&hex!("3660006000376000600036600073"));
        runtime.extend_from_slice(target.as_slice());
        runtime.extend_from_slice(&hex!(
            "5afa" // staticcall(gas(), target, 0, calldatasize(), 0, 0)
            "8060005550" // store success in slot 0
            "3d80600255" // store returndatasize in slot 2
            "80600060003e" // copy returndata to memory
            "600051600155" // store first returned word in slot 1
            "600020600355" // store keccak256(returndata) in slot 3
            "00"
        ));

        let mut init_code = Vec::with_capacity(12 + runtime.len());
        init_code.extend_from_slice(&hex!("6041600c60003960416000f3"));
        init_code.extend_from_slice(&runtime);
        Bytes::from(init_code)
    }
}

/// Expected output for a staticcall probe invocation.
pub(crate) struct StaticcallCase {
    label: &'static str,
    input: Vec<u8>,
    expected_word: U256,
    expected_returndata: Vec<u8>,
}

impl StaticcallCase {
    /// Creates a staticcall case from full expected ABI returndata.
    pub(crate) fn returndata(
        label: &'static str,
        input: Vec<u8>,
        expected_returndata: Vec<u8>,
    ) -> Self {
        let mut word = [0u8; 32];
        let copied = expected_returndata.len().min(word.len());
        word[..copied].copy_from_slice(&expected_returndata[..copied]);
        Self { label, input, expected_word: U256::from_be_bytes(word), expected_returndata }
    }

    /// Creates a staticcall case for a single-word ABI value.
    pub(crate) fn word(label: &'static str, input: Vec<u8>, expected_word: U256) -> Self {
        Self::returndata(label, input, expected_word.abi_encode())
    }

    /// Creates a staticcall case for a `bytes32` ABI value.
    pub(crate) fn bytes32(label: &'static str, input: Vec<u8>, expected: B256) -> Self {
        Self::returndata(label, input, expected.abi_encode())
    }

    /// Creates a staticcall case for a dynamic string ABI value.
    pub(crate) fn string(label: &'static str, input: Vec<u8>, expected: &str) -> Self {
        Self::returndata(label, input, expected.to_string().abi_encode())
    }
}

impl Default for BerylTestEnv {
    fn default() -> Self {
        Self::new()
    }
}
