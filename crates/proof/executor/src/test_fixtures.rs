//! In-memory trie preimage fixtures shared by this crate's tests.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};

use alloy_consensus::Header;
use alloy_primitives::{B256, Bytes, keccak256};
use alloy_rlp::{Decodable, Encodable};
use alloy_trie::{HashBuilder, Nibbles, proof::ProofRetainer};
use base_proof_mpt::{TrieNode, TrieProvider};

use crate::TrieDBProvider;

/// Serves trie node preimages from memory. Hand-rolled because it must decode nodes from a
/// preimage map built at runtime, which `mockall` expectations cannot express concisely.
///
/// With [`PreimageProvider::labelled`], nodes are stored under, and refer to each other by, opaque
/// labels instead of their hashes. Sealing then returns a label only for a node whose known
/// commitment is reused; re-deriving a commitment from a node's encoding yields a value that is
/// not a label.
#[derive(Debug, Clone, Default)]
pub struct PreimageProvider {
    preimages: BTreeMap<B256, Bytes>,
    labelled: bool,
}

impl PreimageProvider {
    /// A provider that stores nodes under opaque labels instead of their hashes.
    pub fn labelled() -> Self {
        Self { preimages: BTreeMap::new(), labelled: true }
    }

    /// Maps a commitment to an opaque label that is not the hash of any node encoding.
    pub fn label(commitment: B256) -> B256 {
        keccak256([commitment.as_slice(), b"label"].concat())
    }

    /// Replaces every blinded child commitment in `node` with its label.
    pub fn relabel(node: TrieNode) -> TrieNode {
        match node {
            TrieNode::Blinded(blinded) => TrieNode::new_blinded(Self::label(blinded.commitment())),
            TrieNode::Extension { prefix, node } => {
                TrieNode::Extension { prefix, node: alloc::boxed::Box::new(Self::relabel(*node)) }
            }
            TrieNode::Branch { stack } => {
                TrieNode::Branch { stack: stack.into_iter().map(Self::relabel).collect() }
            }
            other => other,
        }
    }

    /// Adds every node of the trie holding `leaves` and returns the trie's root, or its label for
    /// a labelled provider.
    pub fn add_trie(&mut self, leaves: &BTreeMap<B256, Vec<u8>>) -> B256 {
        let targets = leaves.keys().map(Nibbles::unpack).collect();
        let mut hb = HashBuilder::default().with_proof_retainer(ProofRetainer::new(targets));
        for (key, value) in leaves {
            hb.add_leaf(Nibbles::unpack(key), value);
        }
        let root = hb.root();
        for rlp in hb.take_proof_nodes().into_inner().into_values() {
            if self.labelled {
                let node = Self::relabel(TrieNode::decode(&mut rlp.as_ref()).unwrap());
                let mut buf = Vec::new();
                node.encode(&mut buf);
                self.preimages.insert(Self::label(keccak256(&rlp)), buf.into());
            } else {
                self.preimages.insert(keccak256(&rlp), rlp);
            }
        }
        if self.labelled { Self::label(root) } else { root }
    }
}

impl TrieProvider for PreimageProvider {
    type Error = String;

    fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
        let preimage = self.preimages.get(&key).ok_or_else(|| "missing preimage".to_string())?;
        TrieNode::decode(&mut preimage.as_ref()).map_err(|e| e.to_string())
    }
}

impl TrieDBProvider for PreimageProvider {
    fn bytecode_by_hash(&self, _code_hash: B256) -> Result<Bytes, String> {
        Ok(Bytes::default())
    }

    fn header_by_hash(&self, _hash: B256) -> Result<Header, String> {
        Ok(Header::default())
    }
}
