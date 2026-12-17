//! Testing utilities for `base-proof-mpt`

use alloc::{collections::BTreeMap, vec::Vec};

use alloy_consensus::{ReceiptEnvelope, TxEnvelope};
use alloy_primitives::{B256, Bytes, keccak256};
use alloy_provider::{Provider, ProviderBuilder, network::eip2718::Encodable2718};
use alloy_rlp::Decodable;
use alloy_rpc_types::{BlockId, BlockNumberOrTag, BlockTransactions};
use reqwest::Url;

use crate::{TrieNode, TrieProvider, ordered_trie_with_encoder};

const RPC_URL: &str = "https://docs-demo.quiknode.pro/";

#[derive(thiserror::Error, Debug, Eq, PartialEq)]
#[error("TestTrieProviderError: {0}")]
pub(crate) struct TestTrieProviderError(&'static str);

/// Grabs a live merkleized receipts list within a block header.
pub(crate) async fn get_live_derivable_receipts_list()
-> Result<(B256, BTreeMap<B256, Bytes>, Vec<ReceiptEnvelope>), TestTrieProviderError> {
    // Initialize the provider.
    let provider =
        ProviderBuilder::new().connect_http(Url::parse(RPC_URL).expect("invalid rpc url"));

    let block = provider
        .get_block_by_number(BlockNumberOrTag::Finalized)
        .full()
        .await
        .map_err(|_| TestTrieProviderError("Missing block"))?
        .ok_or(TestTrieProviderError("Missing block"))?;
    let receipts = provider
        .get_block_receipts(BlockId::Hash(block.header.hash.into()))
        .await
        .map_err(|_| TestTrieProviderError("Missing receipts"))?
        .ok_or(TestTrieProviderError("Missing receipts"))?;

    let consensus_receipts =
        receipts.into_iter().map(|r| r.inner.into_primitives_receipt()).collect::<Vec<_>>();

    // Compute the derivable list
    let mut list =
        ordered_trie_with_encoder(consensus_receipts.as_ref(), |rlp: &ReceiptEnvelope, buf| {
            rlp.encode_2718(buf)
        });
    let root = list.root();

    // Sanity check receipts root is correct
    assert_eq!(block.header.receipts_root, root);

    // Construct the mapping of hashed intermediates -> raw intermediates
    let preimages = list.take_proof_nodes().into_inner().into_iter().fold(
        BTreeMap::default(),
        |mut acc, (_, value)| {
            acc.insert(keccak256(value.as_ref()), value);
            acc
        },
    );

    Ok((root, preimages, consensus_receipts))
}

/// Grabs a live merkleized transactions list within a block header.
pub(crate) async fn get_live_derivable_transactions_list()
-> Result<(B256, BTreeMap<B256, Bytes>, Vec<TxEnvelope>), TestTrieProviderError> {
    // Initialize the provider.
    let provider =
        ProviderBuilder::new().connect_http(Url::parse(RPC_URL).expect("invalid rpc url"));

    let block = provider
        .get_block_by_number(BlockNumberOrTag::Finalized)
        .full()
        .await
        .map_err(|_| TestTrieProviderError("Missing block"))?
        .ok_or(TestTrieProviderError("Missing block"))?;

    let BlockTransactions::Full(txs) = block.transactions else {
        return Err(TestTrieProviderError("Did not fetch full block"));
    };
    let consensus_txs = txs.into_iter().map(TxEnvelope::from).collect::<Vec<_>>();

    // Compute the derivable list
    let mut list = ordered_trie_with_encoder(consensus_txs.as_ref(), |rlp: &TxEnvelope, buf| {
        rlp.encode_2718(buf)
    });
    let root = list.root();

    // Sanity check transaction root is correct
    assert_eq!(block.header.transactions_root, root);

    // Construct the mapping of hashed intermediates -> raw intermediates
    let preimages = list.take_proof_nodes().into_inner().into_iter().fold(
        BTreeMap::default(),
        |mut acc, (_, value)| {
            acc.insert(keccak256(value.as_ref()), value);
            acc
        },
    );

    Ok((root, preimages, consensus_txs))
}

/// A mock [`TrieProvider`] for testing that serves in-memory preimages.
pub(crate) struct TrieNodeProvider {
    preimages: BTreeMap<B256, Bytes>,
}

impl TrieNodeProvider {
    pub(crate) const fn new(preimages: BTreeMap<B256, Bytes>) -> Self {
        Self { preimages }
    }
}

impl TrieProvider for TrieNodeProvider {
    type Error = TestTrieProviderError;

    fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, TestTrieProviderError> {
        TrieNode::decode(
            &mut self
                .preimages
                .get(&key)
                .cloned()
                .ok_or(TestTrieProviderError("key not found in trie"))?
                .as_ref(),
        )
        .map_err(|_| TestTrieProviderError("failed to decode trie node"))
    }
}
