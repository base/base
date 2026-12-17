use base_common_chains::Upgrades;
use base_common_consensus::{BaseReceipt, BaseTransactionSigned};
use base_common_evm::BaseEvmFactory;
use base_common_evm2::{BaseBlockExecutionCtx, BaseEvmTypes};
use evm2::{Evm, ExecutionConfig, evm::DynDatabase};
use reth_evm::BlockExecutorFactory;

use crate::{BaseBlockExecutor, BaseEvmEnv, BaseReceiptBuilder};

/// Constructs Base executors and their fork-specific EVMs.
#[derive(Debug, Clone)]
pub struct BaseBlockExecutorFactory<R, Spec, F = BaseEvmFactory> {
    receipt_builder: R,
    spec: Spec,
    evm_factory: F,
}
impl<R, Spec, F> BaseBlockExecutorFactory<R, Spec, F> {
    /// Creates a factory using the configured chain and receipt builder.
    pub const fn new(receipt_builder: R, spec: Spec, evm_factory: F) -> Self {
        Self { receipt_builder, spec, evm_factory }
    }
    /// Returns the configured chain spec.
    pub const fn spec(&self) -> &Spec {
        &self.spec
    }
    /// Returns the configured receipt builder.
    pub const fn receipt_builder(&self) -> &R {
        &self.receipt_builder
    }
    /// Returns the EVM factory.
    pub const fn evm_factory(&self) -> &F {
        &self.evm_factory
    }
}
impl<R: BaseReceiptBuilder, Spec: Upgrades> BlockExecutorFactory
    for BaseBlockExecutorFactory<R, Spec>
{
    type EvmFactory = BaseEvmFactory;
    type EvmTypes = BaseEvmTypes;
    type Transaction = BaseTransactionSigned;
    type Receipt = BaseReceipt;
    type Evm<'a> = Evm<'a, BaseEvmTypes>;
    type EvmEnv = BaseEvmEnv;
    type ExecutionCtx<'a>
        = BaseBlockExecutionCtx
    where
        Self: 'a;
    type Executor<'a>
        = BaseBlockExecutor<'a, R, Spec>
    where
        Self: 'a;
    fn create_executor<'a>(
        &'a self,
        evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        BaseBlockExecutor::new(evm, ctx, &self.receipt_builder, &self.spec)
    }
    fn evm_factory(&self) -> &Self::EvmFactory {
        &self.evm_factory
    }
    fn evm_with_env<'a, DB: DynDatabase + 'a>(&self, db: DB, env: BaseEvmEnv) -> Self::Evm<'a> {
        Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(env.spec, env.version),
            env.spec,
            env.block,
            BaseEvmTypes::tx_registry(env.spec),
            db,
            BaseEvmTypes::precompiles_with_admin(
                env.spec,
                self.evm_factory.activation_admin_address(),
            ),
        )
    }
}
