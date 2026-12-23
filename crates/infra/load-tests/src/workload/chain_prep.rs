//! Chain preparation context and shared helpers for payload `prepare` / `teardown`.

use std::{
    fmt::Debug,
    future::Future,
    time::{Duration, Instant},
};

use alloy_network::{EthereumWallet, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, U256, address};
use alloy_provider::Provider;
use alloy_rpc_types::{TransactionReceipt, TransactionRequest};
use alloy_sol_types::{SolCall, sol};
use indicatif::{ProgressBar, ProgressStyle};
use tracing::{trace, warn};
use url::Url;

use crate::{
    BaselineError, Result,
    rpc::{BaseFeeExt, QueryProvider, RpcResultExt, WalletProvider, create_wallet_provider},
    workload::AccountPool,
};

/// Concurrent RPC requests during chain-prep operations (matches funding concurrency).
pub(crate) const PREP_CONCURRENCY: usize = 32;

/// Multiplier applied to base fee when deriving prep/submission max fees.
const PREP_MAX_FEE_BASE_FEE_MULTIPLIER: u128 = 4;

/// How long [`ChainPrepContext::await_settled`] polls before giving up.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Delay before each [`ChainPrepContext::await_settled`] polling pass.
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Nick's deterministic-deployment proxy, deployed at the same address on every
/// EVM chain.
///
/// <https://github.com/Arachnid/deterministic-deployment-proxy>
const CREATE2_FACTORY: Address = address!("0x4e59b44847b379578588920cA78FbF26c0B4956C");

/// Real-token setup executed before measured swap workloads.
#[derive(Debug, Clone)]
pub struct RealTokenSetup {
    /// Whether chain ID 8453 is allowed for this setup.
    pub allow_chain_id_8453: bool,
    /// WETH contract address.
    pub weth: Address,
    /// Target WETH balance to leave each sender with after setup.
    pub weth_amount_per_sender: U256,
    /// Non-WETH token setup for bidirectional swap parity.
    pub pair_token: RealTokenPairTokenSetup,
    /// Allowance amount to approve for each measured router.
    pub approval_amount: U256,
}

/// Summary of real-token balances recovered before native ETH drain.
#[derive(Debug, Clone, Default)]
pub struct RealTokenRecoverySummary {
    /// Pair-token raw units swapped back into WETH.
    pub pair_token_swapped: U256,
    /// WETH unwrapped back into native ETH.
    pub weth_unwrapped: U256,
}

/// Non-WETH side of the real-token pair.
#[derive(Debug, Clone)]
pub struct RealTokenPairTokenSetup {
    /// Pair token contract address.
    pub token: Address,
    /// Target pair-token balance per sender.
    pub amount_per_sender: U256,
    /// How to acquire pair-token balances during setup.
    pub acquisition: RealTokenAcquisition,
}

/// Explicit setup route for acquiring the pair token.
#[derive(Debug, Clone)]
pub enum RealTokenAcquisition {
    /// Uniswap V3 `exactInputSingle` route.
    UniswapV3ExactInput {
        /// Router contract address.
        router: Address,
        /// Fee tier.
        fee: u32,
        /// WETH input amount per sender.
        amount_in: U256,
        /// Minimum pair-token output amount.
        min_amount_out: U256,
    },
    /// Aerodrome Slipstream `exactInputSingle` route.
    AerodromeClExactInput {
        /// Router contract address.
        router: Address,
        /// Tick spacing.
        tick_spacing: i32,
        /// WETH input amount per sender.
        amount_in: U256,
        /// Minimum pair-token output amount.
        min_amount_out: U256,
    },
}

impl RealTokenAcquisition {
    /// Returns the router used by this setup route.
    pub const fn router(&self) -> Address {
        match self {
            Self::UniswapV3ExactInput { router, .. }
            | Self::AerodromeClExactInput { router, .. } => *router,
        }
    }

    /// Returns the input amount consumed by this setup route.
    pub const fn amount_in(&self) -> U256 {
        match self {
            Self::UniswapV3ExactInput { amount_in, .. }
            | Self::AerodromeClExactInput { amount_in, .. } => *amount_in,
        }
    }

    /// Returns the minimum output amount expected by this setup route.
    pub const fn min_amount_out(&self) -> U256 {
        match self {
            Self::UniswapV3ExactInput { min_amount_out, .. }
            | Self::AerodromeClExactInput { min_amount_out, .. } => *min_amount_out,
        }
    }
}

/// Mutable outputs produced by payload chain preparation.
#[derive(Debug, Clone, Default)]
pub struct ChainPrepOutputs {
    /// Per-run salt for deriving each sender's own B-20 token.
    pub b20_run_salt: Option<alloy_primitives::B256>,
    /// Whether real-token balances were prepared (at most once per run).
    pub real_tokens_prepared: bool,
}

/// Context passed to [`crate::workload::Payload::prepare`] / `teardown`.
///
/// Holds RPC/account handles and prep inputs without any load-pacing knowledge.
#[derive(Debug)]
pub struct ChainPrepContext<'a> {
    /// Query provider for `eth_call` / balance checks.
    pub client: &'a QueryProvider,
    /// Funded sender accounts used for prep transactions.
    pub accounts: &'a AccountPool,
    /// Chain ID for prep transactions.
    pub chain_id: u64,
    /// Cap on max fee per gas.
    pub max_gas_price: u128,
    /// Primary RPC used to submit prep transactions.
    pub primary_submission_rpc: Url,
    /// Concurrent prep RPC operations.
    pub concurrency: usize,
    /// B-20 mint amount per sender (when B-20 prep runs).
    pub b20_mint: U256,
    /// Optional real-token setup for swap payloads.
    pub real_token_setup: Option<&'a RealTokenSetup>,
    /// Measured-swap router addresses (for approvals).
    pub swap_routers: Vec<Address>,
    /// Outputs written by prepare hooks.
    pub outputs: ChainPrepOutputs,
}

impl ChainPrepContext<'_> {
    /// Creates a progress bar for prep phases.
    pub fn progress_bar(&self, total: u64, prefix: &str) -> ProgressBar {
        Self::new_progress_bar(total, prefix)
    }

    /// Creates a standalone setup progress bar, for prep and funding phases that run without a
    /// live display.
    pub(crate) fn new_progress_bar(total: u64, prefix: &str) -> ProgressBar {
        let pb = ProgressBar::new(total);
        pb.set_style(
            ProgressStyle::with_template("{prefix} [{bar:40.cyan/blue}] {pos}/{len} ({eta})")
                .expect("valid template")
                .progress_chars("█▓░"),
        );
        pb.set_prefix(prefix.to_string());
        pb
    }

    /// Polls `pending` until `is_settled` holds for every item, for up to 60 seconds.
    ///
    /// Each pass sleeps 500ms, then checks the remaining items in order, removing settled ones
    /// and advancing `pb` for each. `is_settled` logs its own successes and check failures.
    /// Items still pending at the timeout stay in `pending`, and the error reads
    /// `"{count} {unsettled} within timeout; sample: [..]"`. Returns the number settled.
    pub(crate) async fn await_settled<T, F, Fut>(
        pending: &mut Vec<T>,
        pb: &ProgressBar,
        unsettled: &str,
        is_settled: F,
    ) -> Result<usize>
    where
        T: Copy + Debug,
        F: FnMut(T) -> Fut,
        Fut: Future<Output = bool>,
    {
        poll_settled(pending, pb, unsettled, SETTLE_TIMEOUT, SETTLE_POLL_INTERVAL, is_settled).await
    }
}

/// [`ChainPrepContext::await_settled`] with an explicit timeout and poll interval.
async fn poll_settled<T, F, Fut>(
    pending: &mut Vec<T>,
    pb: &ProgressBar,
    unsettled: &str,
    timeout: Duration,
    poll_interval: Duration,
    mut is_settled: F,
) -> Result<usize>
where
    T: Copy + Debug,
    F: FnMut(T) -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    let mut settled = 0usize;

    while !pending.is_empty() && start.elapsed() < timeout {
        tokio::time::sleep(poll_interval).await;

        let mut still_pending = Vec::new();
        for item in pending.drain(..) {
            if is_settled(item).await {
                settled += 1;
                pb.inc(1);
            } else {
                still_pending.push(item);
            }
        }
        *pending = still_pending;
    }

    if !pending.is_empty() {
        let sample: Vec<_> = pending.iter().take(3).copied().collect();
        return Err(BaselineError::Transaction(format!(
            "{} {unsettled} within timeout; sample: {sample:?}",
            pending.len(),
        )));
    }

    Ok(settled)
}

/// Derives a prep/submission max fee from base fee, tip, and cap.
pub(crate) fn prep_submission_max_fee(
    base_fee: u128,
    priority_fee: u128,
    max_gas_price: u128,
) -> u128 {
    let target = base_fee
        .saturating_mul(PREP_MAX_FEE_BASE_FEE_MULTIPLIER)
        .max(base_fee.saturating_add(priority_fee));
    target.min(max_gas_price).max(priority_fee)
}

/// Address [`deploy_create2`] deploys `init_code` to.
pub(crate) fn create2_address(init_code: &[u8]) -> Address {
    CREATE2_FACTORY.create2_from_code(B256::ZERO, init_code)
}

/// Deploys `init_code` through the CREATE2 deployment proxy unless its address already has code.
pub(crate) async fn deploy_create2(ctx: &ChainPrepContext<'_>, init_code: &[u8]) -> Result<()> {
    let account = &ctx.accounts.accounts()[0];
    // The query node may lag the submission node, which confirms the deployment.
    let provider = create_wallet_provider(
        ctx.primary_submission_rpc.clone(),
        EthereumWallet::from(account.signer.clone()),
    );
    let contract = create2_address(init_code);
    if !provider.get_code_at(contract).await.rpc("get contract code")?.is_empty() {
        return Ok(());
    }
    let nonce = provider
        .get_transaction_count(account.address)
        .pending()
        .await
        .rpc("get deployer nonce")?;
    let base_fee = ctx.client.get_base_fee().await?;
    let priority_fee = (base_fee / 10).max(1);
    let max_fee = prep_submission_max_fee(base_fee, priority_fee, ctx.max_gas_price);
    let tx = TransactionRequest::default()
        .with_to(CREATE2_FACTORY)
        .with_input([B256::ZERO.as_slice(), init_code].concat())
        .with_nonce(nonce)
        .with_gas_limit(500_000)
        .with_max_fee_per_gas(max_fee)
        .with_max_priority_fee_per_gas(priority_fee);
    provider
        .send_transaction(tx)
        .await
        .rpc("send contract deployment")?
        .with_timeout(Some(Duration::from_secs(120)))
        .get_receipt()
        .await
        .rpc("contract deployment receipt")?;
    // A concurrent run may have deployed it first, reverting this deployment.
    if provider.get_code_at(contract).await.rpc("get contract code")?.is_empty() {
        return Err(BaselineError::Transaction(format!(
            "contract missing at {contract} after deployment"
        )));
    }
    Ok(())
}

/// Sends a prep transaction from `sender` and waits for a successful receipt.
///
/// RPC failures read `"send {action}: .."` or `"confirm {action}: .."`; a reverted receipt fails
/// with `"{reverted} reverted for sender {sender}"`.
pub(crate) async fn send_and_confirm(
    provider: &WalletProvider,
    tx: TransactionRequest,
    sender: Address,
    action: &str,
    reverted: &str,
) -> Result<TransactionReceipt> {
    let pending = provider
        .send_transaction(tx)
        .await
        .map_err(|e| BaselineError::Rpc(format!("send {action}: {e}")))?;
    trace!(sender = %sender, tx_hash = %pending.tx_hash(), action, "prep transaction sent");
    let receipt = pending
        .get_receipt()
        .await
        .map_err(|e| BaselineError::Rpc(format!("confirm {action}: {e}")))?;
    if !receipt.status() {
        return Err(BaselineError::Transaction(format!("{reverted} reverted for sender {sender}")));
    }
    Ok(receipt)
}

/// Encodes an ERC-20 `balanceOf(address)` call.
pub(crate) fn encode_erc20_balance_of(account: Address) -> Bytes {
    sol! {
        function balanceOf(address account) external view returns (uint256);
    }
    Bytes::from(balanceOfCall { account }.abi_encode())
}

/// Waits for token balances to reach a target after mint/distribution transactions.
pub(crate) async fn await_token_balances(
    client: &QueryProvider,
    pending_accounts: &mut Vec<(Address, Address)>,
    target_balance: U256,
    pb: &ProgressBar,
) -> Result<usize> {
    ChainPrepContext::await_settled(
        pending_accounts,
        pb,
        "token balances did not reach target",
        |(token, sender)| async move {
            let call_data = encode_erc20_balance_of(sender);
            match client
                .call(TransactionRequest::default().with_to(token).with_input(call_data).into())
                .await
                .rpc("eth_call")
            {
                Ok(bytes) if U256::from_be_slice(bytes.as_ref()) >= target_balance => {
                    trace!(token = %token, sender = %sender, "token balance settled");
                    true
                }
                Ok(_) => false,
                Err(e) => {
                    warn!(
                        token = %token,
                        sender = %sender,
                        error = %e,
                        "failed to check token balance"
                    );
                    false
                }
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prep_submission_max_fee_covers_base_fee_plus_tip() {
        let base_fee = 1_000_000u128;
        let priority_fee = 100u128;
        let cap = 10_000_000_000u128;
        let max_fee = prep_submission_max_fee(base_fee, priority_fee, cap);
        assert!(max_fee >= base_fee + priority_fee);
        assert_eq!(max_fee, base_fee * PREP_MAX_FEE_BASE_FEE_MULTIPLIER);
    }

    #[test]
    fn default_prepare_outputs_are_empty() {
        let outputs = ChainPrepOutputs::default();
        assert!(outputs.b20_run_salt.is_none());
        assert!(!outputs.real_tokens_prepared);
    }

    const TEST_TIMEOUT: Duration = Duration::from_millis(200);
    const TEST_POLL_INTERVAL: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn poll_settled_returns_after_first_pass_when_all_settle() {
        let pb = ProgressBar::hidden();
        let mut pending = vec![1u32, 2, 3];
        let mut checks = 0;
        let settled =
            poll_settled(&mut pending, &pb, "items", TEST_TIMEOUT, TEST_POLL_INTERVAL, |_| {
                checks += 1;
                async { true }
            })
            .await
            .unwrap();
        assert_eq!(settled, 3);
        assert_eq!(checks, 3);
        assert!(pending.is_empty());
        assert_eq!(pb.position(), 3);
    }

    #[tokio::test]
    async fn poll_settled_rechecks_only_unsettled_items() {
        let pb = ProgressBar::hidden();
        let mut pending = vec![1u32, 2, 3];
        let mut checked = Vec::new();
        let settled =
            poll_settled(&mut pending, &pb, "items", TEST_TIMEOUT, TEST_POLL_INTERVAL, |item| {
                // Item 2 settles on its second check; the others settle on their first.
                let settled = item != 2 || checked.contains(&2);
                checked.push(item);
                async move { settled }
            })
            .await
            .unwrap();
        assert_eq!(settled, 3);
        assert_eq!(checked, vec![1, 2, 3, 2]);
        assert!(pending.is_empty());
        assert_eq!(pb.position(), 3);
    }

    #[tokio::test]
    async fn poll_settled_times_out_with_count_and_sample() {
        let pb = ProgressBar::hidden();
        let mut pending = vec![1u32, 2, 3, 4, 5];
        let err = poll_settled(
            &mut pending,
            &pb,
            "accounts did not drain",
            TEST_TIMEOUT,
            TEST_POLL_INTERVAL,
            |item| async move { item == 1 },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            BaselineError::Transaction(
                "4 accounts did not drain within timeout; sample: [2, 3, 4]".into()
            )
            .to_string()
        );
        assert_eq!(pending, vec![2, 3, 4, 5]);
        assert_eq!(pb.position(), 1);
    }
}
