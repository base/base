#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod config;
pub use config::{
    OsakaTarget, PrecompileTarget, PredicateAddressConfig, PredicateSlotConfig,
    PredicateValueConfig, RealTokenAcquisitionConfig, RealTokenPairTokenConfig,
    RealTokenSetupConfig, ReverseAmounts, TestConfig, TxTypeConfig, ValidityConfig,
    ValidityPredicateConfig, ValiditySigningMode, WeightedTxType, WorkloadConfig,
};

mod executor;
pub use executor::{
    LoadTestCleanupSummary, LoadTestDisplayConfig, LoadTestExecutor, LoadTestRunHooks,
    LoadTestRunOptions, LoadTestRunOutput, LoadTestSetupAmounts, SignalHandlerGuard,
};

mod utils;
pub use utils::{BaselineError, Result};

mod rpc;
pub use rpc::{
    BaseFeeExt, BatchRpcClient, BatchSendError, BatchSendResult, JSON_RPC_METHOD_NOT_FOUND,
    MAX_BATCH_RPC_SIZE, QueryProvider, RPC_TIMEOUT, ReplyStr, RpcProviders, RpcResultExt,
    SubmitErrorReply, SubmitItem, SubmitParams, SubmitReply, SubmitRequest, TxpoolAdminClient,
    ValiditySidecar, WalletProvider, create_wallet_provider,
};

mod metrics;
pub use metrics::{
    BlockLoadMetrics, BlockRange, CohortMetrics, ConfigSummary, GasMetrics, LatencyMetrics,
    MetricsAggregator, MetricsCollector, MetricsSummary, PacingCycleObservation, PacingCycleSource,
    PacingMetrics, ReceiptCoverage, RollingWindow, SubmissionStats, SubmitCohortLabel,
    ThroughputMetrics, ThroughputPercentiles, ThroughputSample, TransactionMetrics,
};

mod workload;
pub use workload::{
    AaBundlePayload, AccountPool, AerodromeClPayload, B20TransferPayload, CalldataPayload,
    ChainPrepContext, ChainPrepOutputs, DEFAULT_REVERT_ARB_GAS_LIMIT, DOUBLE_COUNTER_GAS_LIMIT,
    DoubleCounterPayload, EIP8430_TRANSFER_GAS_LIMIT, Eip8430TransferPayload, Erc20Payload,
    FundedAccount, KeyStream, LiquidityOps, OsakaPayload, Payload, PrecompileLooper,
    PrecompilePayload, REVERT_ARB_SELECTOR, RealTokenAcquisition, RealTokenPairTokenSetup,
    RealTokenRecoverySummary, RealTokenSetup, RevertArbPayload, SeededRng, SenderPosition,
    StoragePayload, TokenMoveContext, TokenMovePayload, TransferPayload, USDC, UniswapPositions,
    UniswapV3Hop, UniswapV3LiquidityPayload, UniswapV3Payload, WorkloadGenerator, X402Context,
    X402Payload, encode_erc20_approve, recover_real_tokens,
};

mod runner;
pub use runner::{
    BatchTxError, BlockClock, BlockMatch, BlockNumberBound, BlockObservation, BlockPulse,
    BlockReceipt, BlockWatcher, CanonicalBlock, CanonicalHeadWatcher, DEFAULT_MAX_GAS_PRICE,
    DEFAULT_MAX_IN_FLIGHT_PER_SENDER, DisplaySnapshot, ExpiredPending,
    FUNDING_MAX_FEE_BASE_FEE_MULTIPLIER, Fees, GasEstimate, GasPricer, InjectLimit, InjectPlan,
    LoadConfig, LoadRunner, LoadTestDisplay, LoadTestStage, MAX_FEE_BASE_FEE_MULTIPLIER,
    MAX_SENDER_WORKER_COUNT, MIN_PRIORITY_FEE, Measurement, MeasurementWindow,
    MempoolDepthController, OpenRefill, PENDING_CONFIRMATION_TIMEOUT, PendingState,
    PipelineStartConfig, PredicateAddress, PredicateValue, PreparedTransaction, PresignBuffer,
    ProgressReport, REPORT_INTERVAL, RefillLedger, RefillTrigger, RefillWait, ResultsTracker,
    RunCoordinator, RunEvent, SENDER_WORKERS_PER_RPC, SUBMIT_BATCH_QUEUE_BUFFER,
    SUBMIT_MAX_ATTEMPTS, SenderContext, SentTransaction, SignedBatch, SignedTransaction,
    SlotTemplate, StuckSenderSummary, SubmissionPipeline, SubmitCohort, TxConfig, TxOutcome,
    TxResult, TxType, ValidityPredicateTemplate, ValidityRouter,
};
