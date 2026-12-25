//! Loads and formats Base receipt RPC response.

use std::fmt::Debug;

use alloy_consensus::{BlockHeader, Receipt, ReceiptWithBloom, TxReceipt};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::Address;
use alloy_rpc_types_eth::{Log, TransactionReceipt};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BaseReceipt, BaseTransaction};
use base_common_flz::tx_estimated_size_fjord as estimate_tx_compressed_size;
use base_common_l1_fees::L1FeeParams;
use base_common_rpc_types::{
    BaseLogResponse, BaseTransactionReceipt, L1BlockInfo, TransactionReceiptFields,
};
use base_execution_evm::RethL1BlockInfo;
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_node_api::{BlockBody, NodePrimitives};
use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeaderFor};
use reth_rpc_eth_api::{
    RpcConvert,
    helpers::LoadReceipt,
    transaction::{ConvertReceiptInput, ReceiptConverter},
};
use reth_rpc_eth_types::{EthApiError, receipt::build_receipt};
use reth_storage_api::BlockReader;

use super::BaseTimeCache;
use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

impl<N, Rpc> LoadReceipt for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
}

/// Converter for Base receipts.
#[derive(Debug, Clone)]
pub struct BaseReceiptConverter<Provider> {
    provider: Provider,
    base_time: BaseTimeCache,
}

impl<Provider> BaseReceiptConverter<Provider> {
    /// Creates a new [`BaseReceiptConverter`].
    pub const fn new(provider: Provider, base_time: BaseTimeCache) -> Self {
        Self { provider, base_time }
    }
}

impl<Provider, N> ReceiptConverter<N> for BaseReceiptConverter<Provider>
where
    N: NodePrimitives<SignedTx: BaseTransaction, Receipt = BaseReceipt>,
    Provider: BlockReader<Block = N::Block, Transaction = N::SignedTx>
        + ChainSpecProvider<ChainSpec: Upgrades>
        + Debug
        + 'static,
{
    type RpcReceipt = BaseTransactionReceipt;
    type RpcLog = BaseLogResponse;
    type Error = BaseEthApiError;

    fn convert_log(
        &self,
        log: Log,
        _receipt: &N::Receipt,
        header: &SealedHeaderFor<N>,
    ) -> Result<Self::RpcLog, Self::Error> {
        let block_timestamp_ms = self.base_time.get::<N::SignedTx, _>(
            &self.provider,
            header.hash(),
            header.number(),
            header.timestamp(),
        )?;

        Ok(BaseLogResponse { inner: log, block_timestamp_ms })
    }

    fn convert_receipts(
        &self,
        inputs: Vec<ConvertReceiptInput<'_, N>>,
    ) -> Result<Vec<Self::RpcReceipt>, Self::Error> {
        let Some(block_hash) = inputs.first().map(|r| r.meta.block_hash) else {
            return Ok(Vec::new());
        };

        // Look the block up by the hash the receipt metadata was read from, not by number: a
        // reorg between the metadata read and this lookup would otherwise pair the receipt with
        // another block's L1 fee context. A reorged-out block yields `HeaderNotFound`.
        let block = self
            .provider
            .block_by_hash(block_hash)?
            .ok_or(EthApiError::HeaderNotFound(block_hash.into()))?;

        self.convert_receipts_with_sealed_block(
            inputs,
            &SealedBlock::new_unchecked(block, block_hash),
        )
    }

    fn convert_receipts_with_block(
        &self,
        inputs: Vec<ConvertReceiptInput<'_, N>>,
        block: &RecoveredBlock<N::Block>,
    ) -> Result<Vec<Self::RpcReceipt>, Self::Error> {
        self.convert_receipts_with_sealed_block(inputs, block.sealed_block())
    }
}

impl<Provider> BaseReceiptConverter<Provider> {
    fn convert_receipts_with_sealed_block<N>(
        &self,
        inputs: Vec<ConvertReceiptInput<'_, N>>,
        block: &SealedBlock<N::Block>,
    ) -> Result<Vec<BaseTransactionReceipt>, BaseEthApiError>
    where
        Provider: BlockReader<Block = N::Block> + ChainSpecProvider,
        Provider::ChainSpec: Upgrades + EthChainSpec,
        N: NodePrimitives<SignedTx: BaseTransaction, Receipt = BaseReceipt>,
    {
        let block_timestamp_ms = self.base_time.insert_from_transactions(
            block.hash(),
            block.header().number(),
            block.header().timestamp(),
            block.body().transactions(),
        );
        let mut l1_block_info = match base_execution_evm::extract_l1_info(block.body()) {
            Ok(l1_block_info) => l1_block_info,
            Err(err) => {
                let genesis_number =
                    self.provider.chain_spec().genesis().number.unwrap_or_default();
                // If it is the genesis block (i.e. block number is 0), there is no L1 info, so
                // we return an empty l1_block_info.
                if block.header().number() == genesis_number {
                    return Ok(vec![]);
                }
                return Err(err.into());
            }
        };

        let mut receipts = Vec::with_capacity(inputs.len());

        for input in inputs {
            let mut receipt =
                BaseReceiptBuilder::new(&self.provider.chain_spec(), input, &mut l1_block_info)?
                    .build();
            for log in &mut receipt.inner.inner.receipt.as_receipt_mut().logs {
                log.block_timestamp_ms = block_timestamp_ms;
            }
            receipts.push(receipt);
        }

        Ok(receipts)
    }
}

/// Divisor converting the pre-Ecotone L1 fee scalar from its 6-decimal fixed-point encoding.
const L1_FEE_SCALAR_DIVISOR: f64 = 1_000_000.0;

/// Fixed-point scale of the Fjord `FastLZ` transaction size estimate.
const FJORD_TX_SIZE_SCALE: u64 = 1_000_000;

/// L1 fee and data gas fields for a transaction receipt.
#[derive(Debug, Clone)]
pub struct ReceiptFieldsBuilder {
    /// Block timestamp.
    pub block_timestamp: u64,
    /// The L1 fee for transaction.
    pub l1_fee: Option<u128>,
    /// L1 gas used by transaction.
    pub l1_data_gas: Option<u128>,
    /// L1 fee scalar.
    pub l1_fee_scalar: Option<f64>,
    /* ---------------------------------------- Bedrock ---------------------------------------- */
    /// The base fee of the L1 origin block.
    pub l1_base_fee: Option<u128>,
    /* ---------------------------------------- Ecotone ---------------------------------------- */
    /// The current L1 fee scalar.
    pub l1_base_fee_scalar: Option<u128>,
    /// The current L1 blob base fee.
    pub l1_blob_base_fee: Option<u128>,
    /// The current L1 blob base fee scalar.
    pub l1_blob_base_fee_scalar: Option<u128>,
    /* ---------------------------------------- Isthmus ---------------------------------------- */
    /// The current operator fee scalar.
    pub operator_fee_scalar: Option<u128>,
    /// The current operator fee constant.
    pub operator_fee_constant: Option<u128>,
    /* ---------------------------------------- Jovian ----------------------------------------- */
    /// The current DA footprint gas scalar.
    pub da_footprint_gas_scalar: Option<u16>,
}

impl ReceiptFieldsBuilder {
    /// Returns a new builder.
    pub const fn new(block_timestamp: u64) -> Self {
        Self {
            block_timestamp,
            l1_fee: None,
            l1_data_gas: None,
            l1_fee_scalar: None,
            l1_base_fee: None,
            l1_base_fee_scalar: None,
            l1_blob_base_fee: None,
            l1_blob_base_fee_scalar: None,
            operator_fee_scalar: None,
            operator_fee_constant: None,
            da_footprint_gas_scalar: None,
        }
    }

    /// Applies the block's [`L1FeeParams`].
    pub fn l1_block_info<T: Encodable2718 + BaseTransaction>(
        mut self,
        chain_spec: &impl Upgrades,
        tx: &T,
        l1_block_info: &mut L1FeeParams,
    ) -> Result<Self, BaseEthApiError> {
        let raw_tx = tx.encoded_2718();
        let timestamp = self.block_timestamp;

        self.l1_fee = Some(
            l1_block_info
                .l1_tx_data_fee(chain_spec, timestamp, &raw_tx, tx.is_deposit())
                .map_err(|_| BaseEthApiError::L1BlockFeeError)?
                .saturating_to(),
        );

        // Deposit transactions are never posted to L1, so they consume no L1 data gas.
        self.l1_data_gas = if tx.is_deposit() {
            Some(0)
        } else {
            Some(
                l1_block_info
                    .l1_data_gas(chain_spec, timestamp, &raw_tx)
                    .map_err(|_| BaseEthApiError::L1BlockGasError)?
                    .saturating_add(l1_block_info.l1_fee_overhead.unwrap_or_default())
                    .saturating_to(),
            )
        };

        // Before Ecotone the deposit carries the Bedrock fee scalar, which receipts report as
        // `l1FeeScalar`; `l1BaseFeeScalar` is an Ecotone field and stays unset before it.
        let blob_aware_fees =
            chain_spec.is_feature_active_at_timestamp(BaseFeature::BlobAwareL1Fees, timestamp);

        self.l1_fee_scalar = (!blob_aware_fees)
            .then_some(f64::from(l1_block_info.l1_base_fee_scalar) / L1_FEE_SCALAR_DIVISOR);

        self.l1_base_fee = Some(l1_block_info.l1_base_fee.saturating_to());
        self.l1_base_fee_scalar =
            blob_aware_fees.then_some(l1_block_info.l1_base_fee_scalar.saturating_to());
        self.l1_blob_base_fee = l1_block_info.l1_blob_base_fee.map(|fee| fee.saturating_to());
        self.l1_blob_base_fee_scalar =
            l1_block_info.l1_blob_base_fee_scalar.map(|scalar| scalar.saturating_to());

        // If the operator fee params are both set to 0, we don't add them to the receipt.
        let operator_fee_scalar_has_non_zero_value: bool =
            l1_block_info.operator_fee_scalar.is_some_and(|scalar| !scalar.is_zero());

        let operator_fee_constant_has_non_zero_value =
            l1_block_info.operator_fee_constant.is_some_and(|constant| !constant.is_zero());

        if operator_fee_scalar_has_non_zero_value || operator_fee_constant_has_non_zero_value {
            self.operator_fee_scalar =
                l1_block_info.operator_fee_scalar.map(|scalar| scalar.saturating_to());
            self.operator_fee_constant =
                l1_block_info.operator_fee_constant.map(|constant| constant.saturating_to());
        }

        self.da_footprint_gas_scalar =
            l1_block_info.da_footprint_gas_scalar.map(|scalar| scalar.saturating_to());

        Ok(self)
    }

    /// Builds the [`TransactionReceiptFields`] object.
    pub const fn build(self) -> TransactionReceiptFields {
        let Self {
            block_timestamp: _,
            l1_fee,
            l1_data_gas: l1_gas_used,
            l1_fee_scalar,
            l1_base_fee: l1_gas_price,
            l1_base_fee_scalar,
            l1_blob_base_fee,
            l1_blob_base_fee_scalar,
            operator_fee_scalar,
            operator_fee_constant,
            da_footprint_gas_scalar,
        } = self;

        TransactionReceiptFields {
            l1_block_info: L1BlockInfo {
                l1_gas_price,
                l1_gas_used,
                l1_fee,
                l1_fee_scalar,
                l1_base_fee_scalar,
                l1_blob_base_fee,
                l1_blob_base_fee_scalar,
                operator_fee_scalar,
                operator_fee_constant,
                da_footprint_gas_scalar,
            },
            deposit_nonce: None,
            deposit_receipt_version: None,
        }
    }
}

/// Builds an [`BaseTransactionReceipt`].
#[derive(Debug)]
pub struct BaseReceiptBuilder {
    /// Core receipt with all fields from an L1 receipt and used as the basis for the Base receipt.
    pub core_receipt: TransactionReceipt<ReceiptWithBloom<BaseReceipt<BaseLogResponse>>>,
    /// Additional Base receipt fields.
    pub receipt_fields: TransactionReceiptFields,
    /// Base transaction gas payer (sender for self-pay, specified payer for sponsored). `None` for
    /// non-Base transactions.
    pub payer: Option<Address>,
    /// Base transaction per-phase execution statuses. `None` for non-Base transactions;
    /// `Some` (possibly empty) for Base transactions.
    pub phase_statuses: Option<Vec<u8>>,
    /// Base transaction opaque transaction metadata. `None` for non-Base transactions.
    pub metadata: Option<alloy_primitives::Bytes>,
}

impl BaseReceiptBuilder {
    /// Returns a new builder.
    pub fn new<N>(
        chain_spec: &impl Upgrades,
        input: ConvertReceiptInput<'_, N>,
        l1_block_info: &mut L1FeeParams,
    ) -> Result<Self, BaseEthApiError>
    where
        N: NodePrimitives<SignedTx: BaseTransaction, Receipt = BaseReceipt>,
    {
        let timestamp = input.meta.timestamp;
        let tx_signed = *input.tx.inner();

        // Base transaction RPC-only fields, derived before `input` is consumed below. The payer is
        // the sender for self-pay, the named payer for sponsored transactions, or the
        // recovered signer in open payer mode; the per-phase statuses are expanded at RPC from
        // the receipt's committed phase count.
        // Recovery of an included open-payer transaction succeeds, since
        // inclusion required it. If it somehow does not, omit the payer rather
        // than report an address that did not pay.
        let payer = tx_signed.as_base_tx().and_then(|signed| {
            signed
                .resolved_payer(input.tx.signer())
                .inspect_err(|error| {
                    tracing::error!(
                        error = %error,
                        "open payer recovery failed while building a Base transaction receipt; omitting the payer"
                    );
                })
                .ok()
        });
        // Omit empty metadata rather than serializing it as `"0x"`. Empty
        // `phase_statuses` is still serialized as `[]` on Base transaction receipts;
        // only metadata is skipped when empty.
        let metadata = tx_signed
            .as_base_tx()
            .map(|signed| signed.tx().metadata.clone())
            .filter(|metadata| !metadata.is_empty());
        // `Some` (possibly empty) marks a Base transaction receipt so an empty-`calls`
        // transaction still surfaces `"phaseStatuses": []`; `None` omits the field
        // entirely for non-Base receipts.
        // A stored count that violates the receipt invariant is rejected rather than served.
        let phase_statuses = match (&input.receipt, tx_signed.as_base_tx()) {
            (BaseReceipt::Base(receipt), Some(signed)) => {
                Some(receipt.phase_statuses(signed.tx().calls.len())?)
            }
            _ => None,
        };

        let mut core_receipt = build_receipt(input, None, |receipt, next_log_index, meta| {
            let map_logs = move |receipt: alloy_consensus::Receipt| {
                let Receipt { status, cumulative_gas_used, logs } = receipt;
                let logs = Log::collect_for_receipt(next_log_index, meta, logs)
                    .into_iter()
                    .map(BaseLogResponse::from)
                    .collect();
                Receipt { status, cumulative_gas_used, logs }
            };
            let mapped_receipt: BaseReceipt<BaseLogResponse> = match receipt {
                BaseReceipt::Legacy(receipt) => BaseReceipt::Legacy(map_logs(receipt)),
                BaseReceipt::Eip2930(receipt) => BaseReceipt::Eip2930(map_logs(receipt)),
                BaseReceipt::Eip1559(receipt) => BaseReceipt::Eip1559(map_logs(receipt)),
                BaseReceipt::Eip7702(receipt) => BaseReceipt::Eip7702(map_logs(receipt)),
                BaseReceipt::Deposit(receipt) => BaseReceipt::Deposit(receipt.map_inner(map_logs)),
                BaseReceipt::Base(receipt) => BaseReceipt::Base(receipt.map_inner(map_logs)),
            };
            mapped_receipt.into_with_bloom()
        });
        // A Base transaction has no single recipient; its calls are in
        // `calls`. Report `to: null`, not the zero address its `kind` carries.
        if tx_signed.as_base_tx().is_some() {
            core_receipt.to = None;
        }
        // `build_receipt` derives a creation address from `tx.nonce()`, which is always zero
        // for a deposit. A creating deposit deploys at the sender's nonce before execution,
        // which the receipt stores as its deposit nonce from Regolith on.
        // Spec: `https://specs.optimism.io/protocol/deposits.html#deposit-receipt`
        if core_receipt.contract_address.is_some()
            && let BaseReceipt::Deposit(receipt) = &core_receipt.inner.receipt
            && let Some(deposit_nonce) = receipt.deposit_nonce
        {
            core_receipt.contract_address = Some(core_receipt.from.create(deposit_nonce));
        }

        // In jovian, we're using the blob gas used field to store the current da
        // footprint's value.
        // We're computing the jovian blob gas used before building the receipt since the inputs get
        // consumed by the `build_receipt` function.
        chain_spec.is_feature_active_at_timestamp(BaseFeature::DaFootprint, timestamp).then(|| {
            // Estimate the size of the transaction in bytes and multiply by the DA
            // footprint gas scalar.
            // Jovian specs: `https://github.com/ethereum-optimism/specs/blob/main/specs/protocol/jovian/exec-engine.md#da-footprint-block-limit`
            let da_size = estimate_tx_compressed_size(tx_signed.encoded_2718().as_slice())
                .saturating_div(FJORD_TX_SIZE_SCALE)
                .saturating_mul(
                    l1_block_info.da_footprint_gas_scalar.unwrap_or_default().saturating_to(),
                );

            core_receipt.blob_gas_used = Some(da_size);
        });

        let receipt_fields = ReceiptFieldsBuilder::new(timestamp)
            .l1_block_info(chain_spec, tx_signed, l1_block_info)?
            .build();

        Ok(Self { core_receipt, receipt_fields, payer, phase_statuses, metadata })
    }

    /// Builds [`BaseTransactionReceipt`] by combining core L1 receipt fields and additional Base
    /// receipt fields.
    pub fn build(self) -> BaseTransactionReceipt {
        BaseTransactionReceipt {
            inner: self.core_receipt,
            l1_block_info: self.receipt_fields.l1_block_info,
            payer: self.payer,
            phase_statuses: self.phase_statuses,
            metadata: self.metadata,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{
        Block, BlockBody, Eip658Value, Header, Sealed, TxEip7702, transaction::TransactionMeta,
    };
    use alloy_eips::eip2718::Decodable2718;
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, hex};
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BasePrimitives, BaseTransactionSigned, BaseTxEnvelope, BaseTypedTransaction, Call,
        DepositReceipt, TxBase, TxBaseCommittedPhasesError, TxBaseReceipt, TxBaseSigned, TxDeposit,
    };
    use base_execution_chainspec::BaseChainSpec;
    use reth_primitives_traits::Recovered;
    use reth_provider::test_utils::MockEthProvider;

    use super::*;

    const DA_FOOTPRINT_GAS_SCALAR: u16 = 100;

    /// Legacy compatibility fixture transaction at index 0 in block 124665056.
    ///
    /// <https://optimistic.etherscan.io/tx/0x312e290cf36df704a2217b015d6455396830b0ce678b860ebfcc30f41403d7b1>
    const TX_SET_L1_BLOCK_OP_MAINNET_BLOCK_124665056: [u8; 251] = hex!(
        "7ef8f8a0683079df94aa5b9cf86687d739a60a9b4f0835e520ec4d664e2e415dca17a6df94deaddeaddeaddeaddeaddeaddeaddeaddead00019442000000000000000000000000000000000000158080830f424080b8a4440a5e200000146b000f79c500000000000000040000000066d052e700000000013ad8a3000000000000000000000000000000000000000000000000000000003ef1278700000000000000000000000000000000000000000000000000000000000000012fdf87b89884a61e74b322bbcf60386f543bfae7827725efaaf0ab1de2294a590000000000000000000000006887246668a3b87f54deb3b94ba47a6f63f32985"
    );

    /// Legacy compatibility fixture transaction at index 1 in block 124665056.
    ///
    /// <https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a>
    const TX_1_OP_MAINNET_BLOCK_124665056: [u8; 1176] = hex!(
        "02f904940a8303fba78401d6d2798401db2b6d830493e0943e6f4f7866654c18f536170780344aa8772950b680b904246a761202000000000000000000000000087000a300de7200382b55d40045000000e5d60e0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000014000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003a0000000000000000000000000000000000000000000000000000000000000022482ad56cb0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000000000000000000000120000000000000000000000000dc6ff44d5d932cbd77b52e5612ba0529dc6226f1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000044095ea7b300000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c0000000000000000000000000000000000000000000000049b9ca9a6943400000000000000000000000000000000000000000000000000000000000000000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000024b6b55f250000000000000000000000000000000000000000000000049b9ca9a694340000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000415ec214a3950bea839a7e6fbb0ba1540ac2076acd50820e2d5ef83d0902cdffb24a47aff7de5190290769c4f0a9c6fabf63012986a0d590b1b571547a8c7050ea1b00000000000000000000000000000000000000000000000000000000000000c080a06db770e6e25a617fe9652f0958bd9bd6e49281a53036906386ed39ec48eadf63a07f47cf51a4a40b4494cf26efc686709a9b03939e20ee27e59682f5faa536667e"
    );

    /// Base mainnet L1 info deposit transaction.
    ///
    /// <https://basescan.org/tx/0x510fd4c47d78ba9f97c91b0f2ace954d5384c169c9545a77a373cf3ef8254e6e>
    const TX_SET_L1_BLOCK_BASE_MAINNET: [u8; 251] = hex!(
        "7ef8f8a0389e292420bcbf9330741f72074e39562a09ff5a00fd22e4e9eee7e34b81bca494deaddeaddeaddeaddeaddeaddeaddeaddead00019442000000000000000000000000000000000000158080830f424080b8a4440a5e20000008dd00101c120000000000000004000000006721035b00000000014189960000000000000000000000000000000000000000000000000000000349b4dcdc000000000000000000000000000000000000000000000000000000004ef9325cc5991ce750960f636ca2ffbb6e209bb3ba91412f21dd78c14ff154d1930f1f9a0000000000000000000000005050f69a9786f081509234f1a7f4684b5e5b76c9"
    );

    /// Timestamp of Base mainnet block 124665056.
    ///
    /// <https://optimistic.etherscan.io/block/124665056>
    const BLOCK_124665056_TIMESTAMP: u64 = 1724928889;

    /// L1 block info for transaction at index 1 in block 124665056.
    ///
    /// <https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a>
    const TX_META_TX_1_OP_MAINNET_BLOCK_124665056: TransactionReceiptFields =
        TransactionReceiptFields {
            l1_block_info: L1BlockInfo {
                l1_gas_price: Some(1055991687), // since bedrock l1 base fee
                l1_gas_used: Some(4471),
                l1_fee: Some(24681034813),
                l1_fee_scalar: None,
                l1_base_fee_scalar: Some(5227),
                l1_blob_base_fee: Some(1),
                l1_blob_base_fee_scalar: Some(1014213),
                operator_fee_scalar: None,
                operator_fee_constant: None,
                da_footprint_gas_scalar: None,
            },
            deposit_nonce: None,
            deposit_receipt_version: None,
        };

    #[test]
    fn base_receipt_fields_from_block_and_tx() {
        // rig
        let tx_0 = BaseTransactionSigned::decode_2718(
            &mut TX_SET_L1_BLOCK_OP_MAINNET_BLOCK_124665056.as_slice(),
        )
        .unwrap();

        let tx_1 =
            BaseTransactionSigned::decode_2718(&mut TX_1_OP_MAINNET_BLOCK_124665056.as_slice())
                .unwrap();

        let block: Block<BaseTransactionSigned> = Block {
            body: BlockBody { transactions: [tx_0, tx_1.clone()].to_vec(), ..Default::default() },
            ..Default::default()
        };

        let mut l1_block_info =
            base_execution_evm::extract_l1_info(&block.body).expect("should extract l1 info");

        // test
        let base_mainnet = BaseChainSpec::mainnet();
        assert!(Upgrades::is_fjord_active_at_timestamp(&base_mainnet, BLOCK_124665056_TIMESTAMP));

        let receipt_meta = ReceiptFieldsBuilder::new(BLOCK_124665056_TIMESTAMP)
            .l1_block_info(&base_mainnet, &tx_1, &mut l1_block_info)
            .expect("should parse l1 info")
            .build();

        assert_eq!(
            receipt_meta.l1_block_info,
            TX_META_TX_1_OP_MAINNET_BLOCK_124665056.l1_block_info
        );
    }

    #[test]
    fn base_non_zero_operator_fee_params_included_in_receipt() {
        let tx_1 =
            BaseTransactionSigned::decode_2718(&mut TX_1_OP_MAINNET_BLOCK_124665056.as_slice())
                .unwrap();

        let mut l1_block_info = L1FeeParams {
            operator_fee_scalar: Some(U256::ZERO),
            operator_fee_constant: Some(U256::from(2)),
            ..Default::default()
        };

        let receipt_meta = ReceiptFieldsBuilder::new(BLOCK_124665056_TIMESTAMP)
            .l1_block_info(&BaseChainSpec::mainnet(), &tx_1, &mut l1_block_info)
            .expect("should parse l1 info")
            .build();

        let L1BlockInfo { operator_fee_scalar, operator_fee_constant, .. } =
            receipt_meta.l1_block_info;

        assert_eq!(operator_fee_scalar, Some(0), "incorrect operator fee scalar");
        assert_eq!(operator_fee_constant, Some(2), "incorrect operator fee constant");
    }

    #[test]
    fn base_zero_operator_fee_params_not_included_in_receipt() {
        let tx_1 =
            BaseTransactionSigned::decode_2718(&mut TX_1_OP_MAINNET_BLOCK_124665056.as_slice())
                .unwrap();

        let mut l1_block_info = L1FeeParams {
            operator_fee_scalar: Some(U256::ZERO),
            operator_fee_constant: Some(U256::ZERO),
            ..Default::default()
        };

        let receipt_meta = ReceiptFieldsBuilder::new(BLOCK_124665056_TIMESTAMP)
            .l1_block_info(&BaseChainSpec::mainnet(), &tx_1, &mut l1_block_info)
            .expect("should parse l1 info")
            .build();

        let L1BlockInfo { operator_fee_scalar, operator_fee_constant, .. } =
            receipt_meta.l1_block_info;

        assert_eq!(operator_fee_scalar, None, "incorrect operator fee scalar");
        assert_eq!(operator_fee_constant, None, "incorrect operator fee constant");
    }

    #[test]
    fn pre_ecotone_receipt_reports_only_bedrock_fee_scalar() {
        let tx_1 =
            BaseTransactionSigned::decode_2718(&mut TX_1_OP_MAINNET_BLOCK_124665056.as_slice())
                .unwrap();

        // Bedrock-era L1 info: the scalar field holds the Bedrock fee scalar (0.684 scaled by 1e6).
        let mut l1_block_info = L1FeeParams {
            l1_base_fee: U256::from(1_000_000_000u64),
            l1_base_fee_scalar: U256::from(684_000u64),
            l1_fee_overhead: Some(U256::from(188u64)),
            ..Default::default()
        };

        let pre_ecotone_timestamp = ChainConfig::mainnet().ecotone_timestamp - 1;
        let receipt_meta = ReceiptFieldsBuilder::new(pre_ecotone_timestamp)
            .l1_block_info(&BaseChainSpec::mainnet(), &tx_1, &mut l1_block_info)
            .expect("should compute pre-Ecotone l1 fee fields")
            .build();

        let info = receipt_meta.l1_block_info;
        assert_eq!(info.l1_fee_scalar, Some(0.684));
        assert_eq!(info.l1_gas_price, Some(1_000_000_000));
        assert_eq!(info.l1_base_fee_scalar, None, "Ecotone field must be absent before Ecotone");
        assert_eq!(info.l1_blob_base_fee, None);
        assert_eq!(info.l1_blob_base_fee_scalar, None);
    }

    // <https://github.com/paradigmxyz/reth/issues/12177>
    #[test]
    fn base_receipt_gas_fields() {
        let tx_0 = BaseTransactionSigned::decode_2718(&mut TX_SET_L1_BLOCK_BASE_MAINNET.as_slice())
            .unwrap();

        let block: alloy_consensus::Block<BaseTransactionSigned> = Block {
            body: BlockBody { transactions: vec![tx_0], ..Default::default() },
            ..Default::default()
        };
        let mut l1_block_info =
            base_execution_evm::extract_l1_info(&block.body).expect("should extract l1 info");

        // https://basescan.org/tx/0xf9420cbaf66a2dda75a015488d37262cbfd4abd0aad7bb2be8a63e14b1fa7a94
        let tx = hex!(
            "02f86c8221058034839a4ae283021528942f16386bb37709016023232523ff6d9daf444be380841249c58bc080a001b927eda2af9b00b52a57be0885e0303c39dd2831732e14051c2336470fd468a0681bf120baf562915841a48601c2b54a6742511e535cf8f71c95115af7ff63bd"
        );
        let tx_1 = BaseTransactionSigned::decode_2718(&mut &tx[..]).unwrap();

        let receipt_meta = ReceiptFieldsBuilder::new(1730216981)
            .l1_block_info(&BaseChainSpec::mainnet(), &tx_1, &mut l1_block_info)
            .expect("should parse l1 info")
            .build();

        assert_eq!(
            receipt_meta.l1_block_info,
            L1BlockInfo {
                l1_gas_price: Some(14121491676),
                l1_gas_used: Some(1600),
                l1_fee: Some(191150293412),
                l1_base_fee_scalar: Some(2269),
                l1_blob_base_fee: Some(1324954204),
                l1_blob_base_fee_scalar: Some(1055762),
                ..Default::default()
            }
        );
    }

    #[test]
    fn deposit_receipt_reports_zero_l1_gas_used() {
        let deposit_tx =
            BaseTransactionSigned::decode_2718(&mut TX_SET_L1_BLOCK_BASE_MAINNET.as_slice())
                .unwrap();

        let block: alloy_consensus::Block<BaseTransactionSigned> = Block {
            body: BlockBody { transactions: vec![deposit_tx.clone()], ..Default::default() },
            ..Default::default()
        };
        let mut l1_block_info =
            base_execution_evm::extract_l1_info(&block.body).expect("should extract l1 info");

        let receipt_meta = ReceiptFieldsBuilder::new(1730216981)
            .l1_block_info(&BaseChainSpec::mainnet(), &deposit_tx, &mut l1_block_info)
            .expect("should parse l1 block info")
            .build();

        assert_eq!(receipt_meta.l1_block_info.l1_gas_used, Some(0));
        assert_eq!(receipt_meta.l1_block_info.l1_fee, Some(0));
    }

    #[test]
    fn da_footprint_gas_scalar_included_in_receipt_post_jovian() {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 10;

        let tx = TxEip7702 {
            chain_id: 1u64,
            nonce: 0,
            max_fee_per_gas: 0x28f000fff,
            max_priority_fee_per_gas: 0x28f000fff,
            gas_limit: 10,
            to: Address::default(),
            value: U256::from(3_u64),
            input: Bytes::from(vec![1, 2]),
            access_list: Default::default(),
            authorization_list: Default::default(),
        };

        let signature = Signature::new(U256::default(), U256::default(), true);

        let tx = BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Eip7702(tx), signature);

        let mut l1_block_info = L1FeeParams {
            da_footprint_gas_scalar: Some(U256::from(DA_FOOTPRINT_GAS_SCALAR)),
            ..Default::default()
        };

        let upgrades = BaseChainSpec::mainnet();

        let receipt = ReceiptFieldsBuilder::new(ChainConfig::mainnet().jovian_timestamp)
            .l1_block_info(&upgrades, &tx, &mut l1_block_info)
            .expect("should parse l1 info")
            .build();

        assert_eq!(receipt.l1_block_info.da_footprint_gas_scalar, Some(DA_FOOTPRINT_GAS_SCALAR));
    }

    #[test]
    fn blob_gas_used_included_in_receipt_post_jovian() {
        let (receipt, tx) = blob_gas_receipt(ChainConfig::mainnet().jovian_timestamp);

        let expected_blob_gas_used = estimate_tx_compressed_size(tx.encoded_2718().as_slice())
            .saturating_div(1_000_000)
            .saturating_mul(DA_FOOTPRINT_GAS_SCALAR.into());

        assert_eq!(receipt.core_receipt.blob_gas_used, Some(expected_blob_gas_used));
    }

    #[test]
    fn blob_gas_used_not_included_in_receipt_post_isthmus() {
        let (receipt, _) = blob_gas_receipt(ChainConfig::mainnet().isthmus_timestamp);
        assert_eq!(receipt.core_receipt.blob_gas_used, None);
    }

    /// Builds a receipt and its transaction for fork-dependent blob gas checks.
    fn blob_gas_receipt(timestamp: u64) -> (BaseReceiptBuilder, BaseTransactionSigned) {
        let tx = TxEip7702 {
            chain_id: 1u64,
            nonce: 0,
            max_fee_per_gas: 0x28f000fff,
            max_priority_fee_per_gas: 0x28f000fff,
            gas_limit: 10,
            to: Address::default(),
            value: U256::from(3_u64),
            access_list: Default::default(),
            authorization_list: Default::default(),
            input: Bytes::from(vec![0; 1_000_000]),
        };

        let signature = Signature::new(U256::default(), U256::default(), true);

        let tx = BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Eip7702(tx), signature);

        let mut l1_block_info = L1FeeParams {
            da_footprint_gas_scalar: Some(U256::from(DA_FOOTPRINT_GAS_SCALAR)),
            ..Default::default()
        };

        let upgrades = BaseChainSpec::mainnet();

        let receipt = BaseReceiptBuilder::new(
            &upgrades,
            ConvertReceiptInput::<BasePrimitives> {
                tx: Recovered::new_unchecked(&tx, Address::default()),
                receipt: BaseReceipt::Eip7702(Receipt {
                    status: Eip658Value::Eip658(true),
                    cumulative_gas_used: 100,
                    logs: vec![],
                }),
                gas_used: 100,
                next_log_index: 0,
                meta: TransactionMeta { timestamp, ..Default::default() },
            },
            &mut l1_block_info,
        )
        .unwrap();

        (receipt, tx)
    }

    #[test]
    fn deposit_creation_receipt_uses_deposit_nonce_for_contract_address() {
        let from = Address::with_last_byte(0xde);
        let deposit_nonce = 7;
        let tx = BaseTxEnvelope::Deposit(Sealed::new(TxDeposit {
            from,
            to: TxKind::Create,
            gas_limit: 100_000,
            ..Default::default()
        }));

        let receipt = BaseReceiptBuilder::new(
            &BaseChainSpec::mainnet(),
            ConvertReceiptInput::<BasePrimitives> {
                tx: Recovered::new_unchecked(&tx, from),
                receipt: BaseReceipt::Deposit(DepositReceipt {
                    inner: Receipt {
                        status: Eip658Value::Eip658(true),
                        cumulative_gas_used: 100,
                        logs: vec![],
                    },
                    deposit_nonce: Some(deposit_nonce),
                    deposit_receipt_version: Some(1),
                }),
                gas_used: 100,
                next_log_index: 0,
                meta: TransactionMeta::default(),
            },
            &mut L1FeeParams::default(),
        )
        .unwrap()
        .build();

        assert_eq!(receipt.inner.contract_address, Some(from.create(deposit_nonce)));
    }

    /// Builds the RPC receipt for a two-phase Base transaction whose stored
    /// receipt has the given status and committed phase count.
    fn two_phase_base_tx_receipt(
        status: bool,
        committed_phases: u64,
    ) -> Result<BaseReceiptBuilder, BaseEthApiError> {
        let call =
            Call { to: Address::with_last_byte(0xc1), value: U256::ZERO, data: Bytes::new() };
        let tx = BaseTxEnvelope::Base(TxBaseSigned::new(
            TxBase { calls: vec![vec![call.clone()], vec![call]], ..Default::default() },
            Bytes::new(),
            Bytes::new(),
        ));
        BaseReceiptBuilder::new(
            &BaseChainSpec::mainnet(),
            ConvertReceiptInput::<BasePrimitives> {
                tx: Recovered::new_unchecked(&tx, Address::with_last_byte(0x22)),
                receipt: BaseReceipt::Base(TxBaseReceipt::new(
                    Receipt {
                        status: Eip658Value::Eip658(status),
                        cumulative_gas_used: 100,
                        logs: vec![],
                    },
                    committed_phases,
                )),
                gas_used: 100,
                next_log_index: 0,
                meta: TransactionMeta::default(),
            },
            &mut L1FeeParams::default(),
        )
    }

    #[test]
    fn base_tx_receipt_serves_phase_statuses_from_committed_count() {
        let receipt = two_phase_base_tx_receipt(false, 1).unwrap();
        assert_eq!(receipt.phase_statuses, Some(vec![0x01, 0x00]));
    }

    #[test]
    fn base_tx_receipt_rejects_inconsistent_committed_count() {
        let err = two_phase_base_tx_receipt(true, 1).unwrap_err();
        assert!(matches!(
            err,
            BaseEthApiError::TxBaseCommittedPhases(TxBaseCommittedPhasesError::StatusMismatch {
                status: true
            })
        ));
    }

    #[test]
    fn convert_receipts_uses_fee_context_of_receipt_block_hash() {
        const BLOCK_NUMBER: u64 = 124665056;
        let receipt_block_hash = B256::with_last_byte(0xaa);
        let reorged_block_hash = B256::with_last_byte(0xbb);

        let tx =
            BaseTransactionSigned::decode_2718(&mut TX_1_OP_MAINNET_BLOCK_124665056.as_slice())
                .unwrap();
        let block_with_l1_info = |l1_info_tx: &[u8]| Block {
            header: Header {
                number: BLOCK_NUMBER,
                timestamp: BLOCK_124665056_TIMESTAMP,
                ..Default::default()
            },
            body: BlockBody {
                transactions: vec![
                    BaseTransactionSigned::decode_2718(&mut &l1_info_tx[..]).unwrap(),
                    tx.clone(),
                ],
                ..Default::default()
            },
        };
        let input = || ConvertReceiptInput::<BasePrimitives> {
            tx: Recovered::new_unchecked(&tx, Address::default()),
            receipt: BaseReceipt::Eip1559(Receipt {
                status: Eip658Value::Eip658(true),
                cumulative_gas_used: 100,
                logs: vec![],
            }),
            gas_used: 100,
            next_log_index: 0,
            meta: TransactionMeta {
                block_hash: receipt_block_hash,
                block_number: BLOCK_NUMBER,
                timestamp: BLOCK_124665056_TIMESTAMP,
                ..Default::default()
            },
        };

        let provider =
            MockEthProvider::<BasePrimitives>::new().with_chain_spec(BaseChainSpec::mainnet());
        let converter = BaseReceiptConverter::new(provider, BaseTimeCache::default());

        // A different block now occupies the receipt's height: its fee context must not be used.
        converter
            .provider
            .add_block(reorged_block_hash, block_with_l1_info(&TX_SET_L1_BLOCK_BASE_MAINNET));
        let err = converter.convert_receipts(vec![input()]).unwrap_err();
        assert!(matches!(err, BaseEthApiError::Eth(EthApiError::HeaderNotFound(_))));

        converter.provider.add_block(
            receipt_block_hash,
            block_with_l1_info(&TX_SET_L1_BLOCK_OP_MAINNET_BLOCK_124665056),
        );
        let receipts = converter.convert_receipts(vec![input()]).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            receipts[0].l1_block_info,
            TX_META_TX_1_OP_MAINNET_BLOCK_124665056.l1_block_info
        );
    }
}
