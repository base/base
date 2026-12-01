//! [Header] assembly logic for the [`StatelessL2Builder`].

use alloc::vec::Vec;

use alloy_consensus::{EMPTY_OMMER_ROOT_HASH, Header, Sealed};
use alloy_eips::{Encodable2718, eip7685::EMPTY_REQUESTS_HASH};
use alloy_evm::{EvmFactory, block::BlockExecutionResult};
use alloy_primitives::{B256, Sealable, U256, logs_bloom};
use alloy_trie::EMPTY_ROOT_HASH;
use base_common_consensus::{BaseReceiptEnvelope, Predeploys};
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_proof_mpt::{TrieHinter, ordered_trie_with_encoder};
use base_protocol::OutputRoot;
use revm::{context::BlockEnv, database::BundleState};

use super::StatelessL2Builder;
use crate::{
    ExecutorError, ExecutorResult, TrieDBError, TrieDBProvider,
    util::{encode_holocene_eip_1559_params, encode_jovian_eip_1559_params},
};

impl<P, H, Evm> StatelessL2Builder<'_, P, H, Evm>
where
    P: TrieDBProvider,
    H: TrieHinter,
    Evm: EvmFactory,
{
    /// Seals the block executed from the given [`BasePayloadAttributes`] and [`BlockEnv`], returning
    /// the computed [Header].
    pub(crate) fn seal_block(
        &mut self,
        attrs: &BasePayloadAttributes,
        parent_hash: B256,
        block_env: &BlockEnv,
        ex_result: &BlockExecutionResult<BaseReceiptEnvelope>,
        bundle: BundleState,
    ) -> ExecutorResult<Sealed<Header>> {
        let timestamp = block_env.timestamp.saturating_to::<u64>();

        // Compute the roots for the block header.
        let state_root = self.trie_db.state_root(&bundle)?;
        let transactions_root = ordered_trie_with_encoder(
            // SAFETY: The Base protocol will never generate a payload attributes with an empty
            // transactions field. Panicking here is the desired behavior, as it indicates a severe
            // protocol violation.
            attrs.transactions.as_ref().expect("Transactions must be non-empty"),
            |tx, buf| buf.put_slice(tx.as_ref()),
        )
        .root();
        let receipts_root = compute_receipts_root(&ex_result.receipts, self.config, timestamp);
        let withdrawals_root =
            if self.config.is_feature_active_cascading(BaseFeature::L2ToL1MessageRoot, timestamp) {
                Some(self.message_passer_account(block_env.number.saturating_to::<u64>())?)
            } else if self.config.is_feature_active_cascading(BaseFeature::Withdrawals, timestamp) {
                Some(EMPTY_ROOT_HASH)
            } else {
                None
            };

        // Compute the logs bloom from the receipts generated during block execution.
        let logs_bloom = logs_bloom(ex_result.receipts.iter().flat_map(|r| r.logs()));

        // Compute Cancun fields, if active.
        let (blob_gas_used, excess_blob_gas) =
            if self.config.is_feature_active_cascading(BaseFeature::DaFootprint, timestamp) {
                (Some(ex_result.blob_gas_used), Some(0))
            } else if self.config.is_feature_active_cascading(BaseFeature::BlobHeader, timestamp) {
                (Some(0), Some(0))
            } else {
                Default::default()
            };

        // At holocene activation, the base fee parameters from the payload are placed
        // into the Header's `extra_data` field.
        //
        // If the payload's `eip_1559_params` are equal to `0`, then the header's `extraData`
        // field is set to the encoded canyon base fee parameters.
        let encoded_base_fee_params = match self.config {
            config if config.is_feature_active_cascading(BaseFeature::MinBaseFee, timestamp) => {
                let extra_data = encode_jovian_eip_1559_params(self.config, attrs)?;
                Ok(extra_data)
            }
            config
                if config.is_feature_active_cascading(
                    BaseFeature::DynamicBaseFeeParameters,
                    timestamp,
                ) =>
            {
                encode_holocene_eip_1559_params(self.config, attrs)
            }
            _ => Ok(Default::default()),
        }?;

        // The requests hash on Base, if Isthmus is active, is always the empty SHA256 hash.
        let requests_hash = self
            .config
            .is_feature_active_cascading(BaseFeature::EmptyRequestsHash, timestamp)
            .then_some(EMPTY_REQUESTS_HASH);

        // Construct the new header.
        let header = Header {
            parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: attrs.payload_attributes.suggested_fee_recipient,
            state_root,
            transactions_root,
            receipts_root,
            withdrawals_root,
            requests_hash,
            logs_bloom,
            difficulty: U256::ZERO,
            number: block_env.number.saturating_to::<u64>(),
            gas_limit: attrs.gas_limit.ok_or(ExecutorError::MissingGasLimit)?,
            gas_used: ex_result.gas_used,
            timestamp,
            mix_hash: attrs.payload_attributes.prev_randao,
            nonce: Default::default(),
            base_fee_per_gas: Some(block_env.basefee),
            blob_gas_used,
            excess_blob_gas: excess_blob_gas.and_then(|x| x.try_into().ok()),
            parent_beacon_block_root: attrs.payload_attributes.parent_beacon_block_root,
            extra_data: encoded_base_fee_params,
            block_access_list_hash: None,
            slot_number: None,
        }
        .seal_slow();

        Ok(header)
    }

    /// Computes the current output root of the latest executed block, based on the parent header
    /// and the underlying state trie.
    ///
    /// **CONSTRUCTION:**
    /// ```text
    /// output_root = keccak256(version_byte .. payload)
    /// payload = state_root .. withdrawal_storage_root .. latest_block_hash
    /// ```
    pub fn compute_output_root(&mut self) -> ExecutorResult<B256> {
        let parent_number = self.trie_db.parent_block_header().number;

        info!(
            target: "block_builder",
            parent_state_root = ?self.trie_db.parent_block_header().state_root,
            parent_block_number = parent_number,
            "Computing output root",
        );

        let storage_root = self.message_passer_account(parent_number)?;
        let parent_header = self.trie_db.parent_block_header();

        // Construct the raw output and hash it.
        let output_root_hash =
            OutputRoot::from_parts(parent_header.state_root, storage_root, parent_header.seal())
                .hash();

        info!(
            target: "block_builder",
            parent_block_number = parent_number,
            output_root = ?output_root_hash,
            "Computed output root",
        );

        // Hash the output and return
        Ok(output_root_hash)
    }

    /// Fetches the L2 to L1 message passer account from the cache or underlying trie.
    ///
    /// Both callers read after the block's state root is sealed, so the trie read does not retain
    /// commitments. The proof executor builds a new [`StatelessL2Builder`] for each block, so the
    /// trie is not sealed again. A caller that builds another block with the same builder still
    /// gets the right state root, but rehashes the nodes on this path.
    fn message_passer_account(&mut self, block_number: u64) -> Result<B256, TrieDBError> {
        match self.trie_db.storage_roots().get(&Predeploys::L2_TO_L1_MESSAGE_PASSER) {
            Some(storage_root) => Ok(storage_root.blind()),
            None => Ok(self
                .trie_db
                .get_trie_account_unsealed(&Predeploys::L2_TO_L1_MESSAGE_PASSER, block_number)?
                .ok_or(TrieDBError::MissingAccountInfo)?
                .storage_root),
        }
    }
}

/// Computes the receipts root from the given set of receipts.
pub fn compute_receipts_root(
    receipts: &[BaseReceiptEnvelope],
    config: &RollupConfig,
    timestamp: u64,
) -> B256 {
    // There is a minor bug in op-geth and op-erigon where in the Regolith upgrade,
    // the receipt root calculation does not include the deposit nonce in the
    // receipt encoding. In the Regolith upgrade, we must strip the deposit nonce
    // from the receipt encoding to match the receipt root calculation.
    if config.is_feature_active_cascading(BaseFeature::DepositNonce, timestamp)
        && !config.is_feature_active_cascading(BaseFeature::DepositReceiptVersion, timestamp)
    {
        let receipts = receipts
            .iter()
            .cloned()
            .map(|receipt| match receipt {
                BaseReceiptEnvelope::Deposit(mut deposit_receipt) => {
                    deposit_receipt.receipt.deposit_nonce = None;
                    BaseReceiptEnvelope::Deposit(deposit_receipt)
                }
                _ => receipt,
            })
            .collect::<Vec<_>>();

        ordered_trie_with_encoder(receipts.as_ref(), |receipt, mut buf| {
            receipt.encode_2718(&mut buf)
        })
        .root()
    } else {
        ordered_trie_with_encoder(receipts, |receipt, mut buf| receipt.encode_2718(&mut buf)).root()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{
        collections::BTreeMap,
        string::{String, ToString},
    };

    use alloy_primitives::{Address, Bytes, keccak256};
    use alloy_rlp::{Decodable, Encodable};
    use alloy_trie::{HashBuilder, KECCAK_EMPTY, Nibbles, TrieAccount, proof::ProofRetainer};
    use base_common_evm::BaseEvmFactory;
    use base_proof_mpt::{NoopTrieHinter, TrieNode, TrieProvider};

    use super::*;

    /// Serves trie nodes stored under, and referring to each other by, opaque labels instead of
    /// their hashes. Sealing returns a label only for a node whose known commitment is reused;
    /// re-deriving a commitment from a node's encoding yields a value that is not a label.
    /// Hand-rolled because it must decode nodes from a preimage map built at runtime, which
    /// `mockall` expectations cannot express concisely.
    #[derive(Debug, Clone, Default)]
    struct LabelledPreimageProvider {
        preimages: BTreeMap<B256, Bytes>,
    }

    impl LabelledPreimageProvider {
        /// Maps a commitment to an opaque label that is not the hash of any node encoding.
        fn label(commitment: B256) -> B256 {
            keccak256([commitment.as_slice(), b"label"].concat())
        }

        fn relabel(node: TrieNode) -> TrieNode {
            match node {
                TrieNode::Blinded(blinded) => {
                    TrieNode::new_blinded(Self::label(blinded.commitment()))
                }
                TrieNode::Extension { prefix, node } => {
                    TrieNode::Extension { prefix, node: Box::new(Self::relabel(*node)) }
                }
                TrieNode::Branch { stack } => {
                    TrieNode::Branch { stack: stack.into_iter().map(Self::relabel).collect() }
                }
                other => other,
            }
        }

        /// Stores every node of the trie holding `leaves` under its label and returns the label
        /// of the trie's root.
        fn add_trie(&mut self, leaves: &BTreeMap<B256, Vec<u8>>) -> B256 {
            let targets = leaves.keys().map(Nibbles::unpack).collect();
            let mut hb = HashBuilder::default().with_proof_retainer(ProofRetainer::new(targets));
            for (key, value) in leaves {
                hb.add_leaf(Nibbles::unpack(key), value);
            }
            let root = hb.root();
            for rlp in hb.take_proof_nodes().into_inner().into_values() {
                let node = Self::relabel(TrieNode::decode(&mut rlp.as_ref()).unwrap());
                let mut buf = Vec::new();
                node.encode(&mut buf);
                self.preimages.insert(Self::label(keccak256(&rlp)), buf.into());
            }
            Self::label(root)
        }
    }

    impl TrieProvider for LabelledPreimageProvider {
        type Error = String;

        fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
            let preimage =
                self.preimages.get(&key).ok_or_else(|| "missing preimage".to_string())?;
            TrieNode::decode(&mut preimage.as_ref()).map_err(|e| e.to_string())
        }
    }

    impl TrieDBProvider for LabelledPreimageProvider {
        fn bytecode_by_hash(&self, _code_hash: B256) -> Result<Bytes, String> {
            Ok(Bytes::default())
        }

        fn header_by_hash(&self, _hash: B256) -> Result<Header, String> {
            Ok(Header::default())
        }
    }

    // Computing the output root after the block's state root is sealed reads the message passer
    // account from a path no execution read opened. The read must not keep the commitments of the
    // nodes it opens: a later seal rehashes them instead of reusing their labels.
    #[test]
    fn test_compute_output_root_reads_message_passer_without_retaining_commitments() {
        let message_passer_storage_root = B256::repeat_byte(0x42);
        let account = |storage_root| TrieAccount {
            nonce: 1,
            balance: U256::from(1),
            storage_root,
            code_hash: KECCAK_EMPTY,
        };
        let mut leaves = (1..=40u8)
            .map(|i| {
                let address = Address::repeat_byte(i);
                (keccak256(address), alloy_rlp::encode(account(EMPTY_ROOT_HASH)))
            })
            .collect::<BTreeMap<_, _>>();
        leaves.insert(
            keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER),
            alloy_rlp::encode(account(message_passer_storage_root)),
        );
        let mut provider = LabelledPreimageProvider::default();
        let parent_root = provider.add_trie(&leaves);
        let parent =
            Header { number: 10, state_root: parent_root, ..Default::default() }.seal_slow();

        let config = RollupConfig::default();
        let mut builder = StatelessL2Builder::new(
            &config,
            BaseEvmFactory::default(),
            provider.clone(),
            NoopTrieHinter,
            parent.clone(),
        );
        assert_eq!(builder.trie_db.state_root(&BundleState::default()).unwrap(), parent_root);

        assert_eq!(
            builder.compute_output_root().unwrap(),
            OutputRoot::from_parts(parent_root, message_passer_storage_root, parent.seal()).hash()
        );

        // The same read through a trie that keeps no commitments on its path.
        let mut unsealed = TrieNode::new_blinded(parent_root);
        unsealed
            .open_unsealed(
                &Nibbles::unpack(keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER)),
                &provider,
            )
            .unwrap()
            .unwrap();
        let rehashed_root = unsealed.blind();
        assert_ne!(rehashed_root, parent_root);
        assert_eq!(builder.trie_db.state_root(&BundleState::default()).unwrap(), rehashed_root);
    }
}
