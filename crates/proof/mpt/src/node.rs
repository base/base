//! This module contains the [`TrieNode`] type, which represents a node within a standard Merkle
//! Patricia Trie.

use alloc::{boxed::Box, string::ToString, vec, vec::Vec};
use core::mem;

use alloy_primitives::{B256, Bytes, keccak256};
use alloy_rlp::{Buf, Decodable, EMPTY_STRING_CODE, Encodable, Header, length_of_length};
use alloy_trie::{EMPTY_ROOT_HASH, Nibbles};

use crate::{
    TrieNodeError, TrieProvider,
    errors::TrieNodeResult,
    util::{rlp_list_element_length, unpack_path_to_nibbles},
};

/// The length of the branch list when RLP encoded
const BRANCH_LIST_LENGTH: usize = 17;

/// The length of a leaf or extension node's RLP encoded list
const LEAF_OR_EXTENSION_LIST_LENGTH: usize = 2;

/// The number of nibbles traversed in a branch node.
const BRANCH_NODE_NIBBLES: usize = 1;

/// Prefix for even-nibbled extension node paths.
const PREFIX_EXTENSION_EVEN: u8 = 0;

/// Prefix for odd-nibbled extension node paths.
const PREFIX_EXTENSION_ODD: u8 = 1;

/// Prefix for even-nibbled leaf node paths.
const PREFIX_LEAF_EVEN: u8 = 2;

/// Prefix for odd-nibbled leaf node paths.
const PREFIX_LEAF_ODD: u8 = 3;

/// Nibble bit width.
const NIBBLE_WIDTH: usize = 4;

/// How a read through a [`TrieNode`] treats the blinded nodes on its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// Keep each opened node next to its commitment, so sealing an unmodified subtree reuses the
    /// commitment. Used by [`TrieNode::open`].
    RetainCommitments,
    /// Replace each blinded node with its decoded node, dropping the commitment. Used by
    /// [`TrieNode::open_unsealed`].
    DropCommitments,
}

/// A [`TrieNode`] is a node within a standard Ethereum Merkle Patricia Trie. In this
/// implementation, keys are expected to be fixed-size nibble sequences, and values are arbitrary
/// byte sequences.
///
/// The [`TrieNode`] has several variants:
/// - [`TrieNode::Empty`] represents an empty node.
/// - [`TrieNode::Blinded`] represents a node that has been blinded by a commitment. Once opened, it
///   also holds the decoded node, so an unmodified subtree keeps its known commitment.
/// - [`TrieNode::Leaf`] represents a 2-item node with the encoding `rlp([encoded_path, value])`.
/// - [`TrieNode::Extension`] represents a 2-item pointer node with the encoding `rlp([encoded_path,
///   key])`.
/// - [`TrieNode::Branch`] represents a node that refers to up to 16 child nodes with the encoding
///   `rlp([ v0, ..., v15, value ])`.
///
/// In the Ethereum Merkle Patricia Trie, nodes longer than an encoded 32 byte string (33 total
/// bytes) are blinded with [keccak256] hashes. When a node is "opened", the [`TrieNode`] decoded
/// from the preimage of the hash is kept alongside the hash. Reads leave the hash in place, so
/// sealing an unmodified subtree reuses it instead of re-encoding and re-hashing the subtree. The
/// first insert or delete that reaches an opened node replaces it with its decoded node, which
/// drops the hash of every node on the modified path.
///
/// The [`alloy_rlp::Encodable`] and [`alloy_rlp::Decodable`] traits are implemented for
/// [`TrieNode`], allowing for RLP encoding and decoding of the types for storage and retrieval. The
/// implementation of these traits will implicitly blind nodes that are longer than 32 bytes in
/// length when encoding. When decoding, the implementation will leave blinded nodes in place.
///
/// ## SAFETY
/// As this implementation only supports uniform key sizes, the [`TrieNode`] data structure will
/// fail to behave correctly if confronted with keys of varying lengths. Namely, this is because it
/// does not support the `value` field in branch nodes, just like the Ethereum Merkle Patricia Trie.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TrieNode {
    /// An empty [`TrieNode`] is represented as an [`EMPTY_STRING_CODE`] (0x80).
    Empty,
    /// A blinded node is a node that has been blinded by a [keccak256] commitment.
    Blinded(BlindedNode),
    /// A leaf node is a 2-item node with the encoding `rlp([encoded_path, value])`
    Leaf {
        /// The key of the leaf node
        prefix: Nibbles,
        /// The value of the leaf node
        value: Bytes,
    },
    /// An extension node is a 2-item pointer node with the encoding `rlp([encoded_path, key])`
    Extension {
        /// The path prefix of the extension
        prefix: Nibbles,
        /// The pointer to the child node
        node: Box<Self>,
    },
    /// A branch node refers to up to 16 child nodes with the encoding
    /// `rlp([ v0, ..., v15, value ])`
    Branch {
        /// The 16 child nodes and value of the branch.
        stack: Vec<Self>,
    },
}

/// The payload of a [`TrieNode::Blinded`] node: a [keccak256] commitment and, once opened, the
/// node decoded from the commitment's preimage.
///
/// The fields are private on purpose. Only the trie's own open path sets the opened node, from
/// the commitment's preimage, and [`TrieNode::insert`] and [`TrieNode::delete`] replace the
/// blinded node with it before modifying it. A caller that could set or mutate the opened node
/// would make [`TrieNode::blind`] return a commitment to a different node, so callers get
/// read-only accessors instead.
///
/// The opened node is a cache that is not part of the serialized form, so a deserialized node is
/// unopened. The serialized form is the commitment only.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BlindedNode {
    /// The commitment that blinds the node.
    commitment: B256,
    /// The node decoded from the commitment's preimage, once opened.
    #[cfg_attr(feature = "serde", serde(skip))]
    opened: Option<Box<TrieNode>>,
}

impl BlindedNode {
    /// Creates an unopened blinded node with the given commitment.
    pub const fn new(commitment: B256) -> Self {
        Self { commitment, opened: None }
    }

    /// Returns the commitment that blinds the node.
    pub const fn commitment(&self) -> B256 {
        self.commitment
    }

    /// Returns the node decoded from the commitment's preimage, if it has been opened.
    pub fn opened(&self) -> Option<&TrieNode> {
        self.opened.as_deref()
    }
}

impl TrieNode {
    /// Creates a new [`TrieNode::Blinded`] node.
    ///
    /// ## Takes
    /// - `commitment` - The commitment that blinds the node
    ///
    /// ## Returns
    /// - `Self` - The new blinded [`TrieNode`].
    pub const fn new_blinded(commitment: B256) -> Self {
        Self::Blinded(BlindedNode::new(commitment))
    }

    /// Blinds the [`TrieNode`].. Alternatively, if the [`TrieNode`] is a [`TrieNode::Blinded`] node
    /// already, its commitment is returned directly.
    pub fn blind(&self) -> B256 {
        match self {
            Self::Blinded(blinded) => blinded.commitment,
            Self::Empty => EMPTY_ROOT_HASH,
            _ => {
                let mut rlp_buf = Vec::with_capacity(self.length());
                self.encode(&mut rlp_buf);
                keccak256(rlp_buf)
            }
        }
    }

    /// Replaces the [`TrieNode`] with its decoded node if it is a [`TrieNode::Blinded`] node,
    /// dropping the commitment. The node is fetched unless it has already been opened.
    pub fn unblind<F: TrieProvider>(&mut self, fetcher: &F) -> TrieNodeResult<()> {
        if let Self::Blinded(blinded) = self {
            *self = match blinded.opened.take() {
                Some(node) => *node,
                None => Self::fetch_blinded(blinded.commitment, fetcher)?,
            };
        }
        Ok(())
    }

    /// Opens the [`TrieNode`] if it is a [`TrieNode::Blinded`] node that has not been opened yet,
    /// keeping its commitment.
    ///
    /// See [`TrieNode::with_commitment`] for which fetched nodes keep their commitment.
    fn open_blinded<F: TrieProvider>(&mut self, fetcher: &F) -> TrieNodeResult<()> {
        if let Self::Blinded(BlindedNode { commitment, opened: None }) = self {
            let commitment = *commitment;
            let node = Self::fetch_blinded(commitment, fetcher)?;
            *self = Self::with_commitment(commitment, node, |node| {
                matches!(node, Self::Leaf { .. } | Self::Extension { .. } | Self::Branch { .. })
            });
        }
        Ok(())
    }

    /// Returns `node`, fetched for `commitment`, as a [`TrieNode::Blinded`] node that keeps the
    /// commitment next to it in `opened`, if `keep` accepts the node and it is encoded in at least
    /// 32 bytes. Any other node is returned as is, as its parent would not refer to it by hash.
    ///
    /// `keep` is checked first, so a node that does not need its commitment is neither encoded
    /// for its length nor boxed.
    fn with_commitment(commitment: B256, node: Self, keep: impl FnOnce(&Self) -> bool) -> Self {
        if keep(&node) && node.length() >= B256::ZERO.len() {
            Self::Blinded(BlindedNode { commitment, opened: Some(Box::new(node)) })
        } else {
            node
        }
    }

    /// Fetches the node that `commitment` commits to. The empty root hash commits to an empty
    /// node, which is not fetched.
    fn fetch_blinded<F: TrieProvider>(commitment: B256, fetcher: &F) -> TrieNodeResult<Self> {
        if commitment == EMPTY_ROOT_HASH {
            return Ok(Self::Empty);
        }
        fetcher.trie_node_by_hash(commitment).map_err(|e| TrieNodeError::Provider(e.to_string()))
    }

    /// Walks down the trie to a leaf value with the given key, if it exists. Preimages for blinded
    /// nodes along the path are fetched using the `fetcher` function, and persisted in the inner
    /// [`TrieNode`] elements.
    ///
    /// ## Takes
    /// - `self` - The root trie node
    /// - `path` - The nibbles representation of the path to the leaf node
    /// - `fetcher` - The preimage fetcher for intermediate blinded nodes
    ///
    /// ## Returns
    /// - `Err(_)` - Could not retrieve the node with the given key from the trie.
    /// - `Ok(None)` - The node with the given key does not exist in the trie.
    /// - `Ok(Some(_))` - The value of the node
    pub fn open<'a, F: TrieProvider>(
        &'a mut self,
        path: &Nibbles,
        fetcher: &F,
    ) -> TrieNodeResult<Option<&'a Bytes>> {
        self.open_with_mode(path, fetcher, OpenMode::RetainCommitments)
    }

    /// Walks down the trie to a leaf value with the given key, like [`TrieNode::open`], without
    /// retaining the commitments of the blinded nodes it opens.
    ///
    /// Each blinded node along the path is replaced by its decoded node, so the read skips the
    /// cost of keeping commitments. Use it only for tries that are dropped after the read: sealing
    /// the trie afterwards, with [`TrieNode::blind`], rehashes every node this read opened.
    ///
    /// ## Returns
    /// - `Err(_)` - Could not retrieve the node with the given key from the trie.
    /// - `Ok(None)` - The node with the given key does not exist in the trie.
    /// - `Ok(Some(_))` - The value of the node
    pub fn open_unsealed<'a, F: TrieProvider>(
        &'a mut self,
        path: &Nibbles,
        fetcher: &F,
    ) -> TrieNodeResult<Option<&'a Bytes>> {
        self.open_with_mode(path, fetcher, OpenMode::DropCommitments)
    }

    /// Walks down the trie to a leaf value with the given key, handling each blinded node on the
    /// path as `mode` says. [`TrieNode::open`] and [`TrieNode::open_unsealed`] are the shorthands
    /// for [`OpenMode::RetainCommitments`] and [`OpenMode::DropCommitments`]. Call this when the
    /// mode is only known at runtime.
    ///
    /// ## Returns
    /// - `Err(_)` - Could not retrieve the node with the given key from the trie.
    /// - `Ok(None)` - The node with the given key does not exist in the trie.
    /// - `Ok(Some(_))` - The value of the node
    pub fn open_with_mode<'a, F: TrieProvider>(
        &'a mut self,
        path: &Nibbles,
        fetcher: &F,
        mode: OpenMode,
    ) -> TrieNodeResult<Option<&'a Bytes>> {
        // Only the handling of a blinded node differs between the modes. Retaining an opened
        // node leaves `self` blinded with the node in `opened`, which the match below follows.
        if let Self::Blinded(BlindedNode { opened, .. }) = self {
            match mode {
                OpenMode::RetainCommitments if opened.is_none() => self.open_blinded(fetcher)?,
                OpenMode::RetainCommitments => {}
                OpenMode::DropCommitments => self.unblind(fetcher)?,
            }
        }
        match self {
            Self::Branch { stack } => {
                let branch_nibble = path.get(0).ok_or(TrieNodeError::PathTooShort)? as usize;
                stack
                    .get_mut(branch_nibble)
                    .map(|node| {
                        node.open_with_mode(&path.slice(BRANCH_NODE_NIBBLES..), fetcher, mode)
                    })
                    .unwrap_or(Ok(None))
            }
            Self::Leaf { prefix, value } => Ok((path == prefix).then_some(&*value)),
            Self::Extension { prefix, node } => {
                if path.slice(..prefix.len()) == *prefix {
                    // Follow extension branch
                    node.open_with_mode(&path.slice(prefix.len()..), fetcher, mode)
                } else {
                    Ok(None)
                }
            }
            Self::Blinded(BlindedNode { opened: Some(node), .. }) => {
                node.open_with_mode(path, fetcher, mode)
            }
            Self::Blinded(BlindedNode { opened: None, .. }) => {
                self.open_with_mode(path, fetcher, mode)
            }
            Self::Empty => Ok(None),
        }
    }

    /// Inserts a [`TrieNode`] at the given path into the trie rooted at Self.
    ///
    /// ## Takes
    /// - `self` - The root trie node
    /// - `path` - The nibbles representation of the path to the leaf node
    /// - `node` - The node to insert at the given path
    /// - `fetcher` - The preimage fetcher for intermediate blinded nodes
    ///
    /// ## Returns
    /// - `Err(_)` - Could not insert the node at the given path in the trie.
    /// - `Ok(())` - The node was successfully inserted at the given path.
    pub fn insert<F: TrieProvider>(
        &mut self,
        path: &Nibbles,
        value: Bytes,
        fetcher: &F,
    ) -> TrieNodeResult<()> {
        match self {
            Self::Empty => {
                // If the trie node is null, insert the leaf node at the current path.
                *self = Self::Leaf { prefix: *path, value };
                Ok(())
            }
            Self::Leaf { prefix, value: leaf_value } => {
                let shared_extension_nibbles = path.common_prefix_length(prefix);

                // If all nibbles are shared, update the leaf node with the new value.
                if path == prefix {
                    *self = Self::Leaf { prefix: *prefix, value };
                    return Ok(());
                }

                // Create a branch node stack containing the leaf node and the new value.
                let mut stack = vec![Self::Empty; BRANCH_LIST_LENGTH];

                // Insert the shortened extension into the branch stack.
                let extension_nibble =
                    prefix.get(shared_extension_nibbles).ok_or(TrieNodeError::PathTooShort)?
                        as usize;
                stack[extension_nibble] = Self::Leaf {
                    prefix: prefix.slice(shared_extension_nibbles + BRANCH_NODE_NIBBLES..),
                    value: leaf_value.clone(),
                };

                // Insert the new value into the branch stack.
                let branch_nibble_new =
                    path.get(shared_extension_nibbles).ok_or(TrieNodeError::PathTooShort)? as usize;
                stack[branch_nibble_new] = Self::Leaf {
                    prefix: path.slice(shared_extension_nibbles + BRANCH_NODE_NIBBLES..),
                    value,
                };

                // Replace the leaf node with the branch if no nibbles are shared, else create an
                // extension.
                if shared_extension_nibbles == 0 {
                    *self = Self::Branch { stack };
                } else {
                    let raw_ext_nibbles = path.slice(..shared_extension_nibbles);
                    *self = Self::Extension {
                        prefix: raw_ext_nibbles,
                        node: Box::new(Self::Branch { stack }),
                    };
                }
                Ok(())
            }
            Self::Extension { prefix, node } => {
                let shared_extension_nibbles = path.common_prefix_length(prefix);
                if shared_extension_nibbles == prefix.len() {
                    node.insert(&path.slice(shared_extension_nibbles..), value, fetcher)?;
                    return Ok(());
                }

                // Create a branch node stack containing the leaf node and the new value.
                let mut stack = vec![Self::Empty; BRANCH_LIST_LENGTH];

                // Insert the shortened extension into the branch stack.
                let extension_nibble =
                    prefix.get(shared_extension_nibbles).ok_or(TrieNodeError::PathTooShort)?
                        as usize;
                let new_prefix = prefix.slice(shared_extension_nibbles + BRANCH_NODE_NIBBLES..);
                stack[extension_nibble] = if new_prefix.is_empty() {
                    // In the case that the extension node no longer has a prefix, insert the node
                    // verbatim into the branch.
                    mem::replace(node.as_mut(), Self::Empty)
                } else {
                    Self::Extension {
                        prefix: new_prefix,
                        node: mem::replace(node, Box::new(Self::Empty)),
                    }
                };

                // Insert the new value into the branch stack.
                let branch_nibble_new =
                    path.get(shared_extension_nibbles).ok_or(TrieNodeError::PathTooShort)? as usize;
                stack[branch_nibble_new] = Self::Leaf {
                    prefix: path.slice(shared_extension_nibbles + BRANCH_NODE_NIBBLES..),
                    value,
                };

                // Replace the extension node with the branch if no nibbles are shared, else create
                // an extension.
                if shared_extension_nibbles == 0 {
                    *self = Self::Branch { stack };
                } else {
                    let extension = path.slice(..shared_extension_nibbles);
                    *self = Self::Extension {
                        prefix: extension,
                        node: Box::new(Self::Branch { stack }),
                    };
                }
                Ok(())
            }
            Self::Branch { stack } => {
                // Follow the branch node to the next node in the path.
                let branch_nibble = path.get(0).ok_or(TrieNodeError::PathTooShort)? as usize;
                stack[branch_nibble].insert(&path.slice(BRANCH_NODE_NIBBLES..), value, fetcher)
            }
            Self::Blinded(_) => {
                // If a blinded node is approached, reveal the node and continue the insertion
                // recursion.
                self.unblind(fetcher)?;
                self.insert(path, value, fetcher)
            }
        }
    }

    /// Deletes a node in the trie at the given path.
    ///
    /// ## Takes
    /// - `self` - The root trie node
    /// - `path` - The nibbles representation of the path to the leaf node
    ///
    /// ## Returns
    /// - `Err(_)` - Could not delete the node at the given path in the trie.
    /// - `Ok(())` - The node was successfully deleted at the given path.
    pub fn delete<F: TrieProvider>(&mut self, path: &Nibbles, fetcher: &F) -> TrieNodeResult<()> {
        match self {
            Self::Empty => Err(TrieNodeError::KeyNotFound),
            Self::Leaf { prefix, .. } => {
                if path == prefix {
                    *self = Self::Empty;
                    Ok(())
                } else {
                    Err(TrieNodeError::KeyNotFound)
                }
            }
            Self::Extension { prefix, node } => {
                let shared_nibbles = path.common_prefix_length(prefix);
                if shared_nibbles < prefix.len() {
                    return Err(TrieNodeError::KeyNotFound);
                } else if shared_nibbles == path.len() {
                    *self = Self::Empty;
                    return Ok(());
                }

                node.delete(&path.slice(prefix.len()..), fetcher)?;

                // Simplify extension if possible after the deletion
                self.collapse_if_possible(fetcher)
            }
            Self::Branch { stack } => {
                let branch_nibble = path.get(0).ok_or(TrieNodeError::PathTooShort)? as usize;
                stack[branch_nibble].delete(&path.slice(BRANCH_NODE_NIBBLES..), fetcher)?;

                // Simplify the branch if possible after the deletion
                self.collapse_if_possible(fetcher)
            }
            Self::Blinded(_) => {
                self.unblind(fetcher)?;
                self.delete(path, fetcher)
            }
        }
    }

    /// If applicable, collapses `self` into a more compact form.
    ///
    /// ## Takes
    /// - `self` - The root trie node
    ///
    /// ## Returns
    /// - `Ok(())` - The node was successfully collapsed
    /// - `Err(_)` - Could not collapse the node
    fn collapse_if_possible<F: TrieProvider>(&mut self, fetcher: &F) -> TrieNodeResult<()> {
        match self {
            Self::Extension { prefix, node } => match node.as_mut() {
                Self::Extension { prefix: child_prefix, node: child_node } => {
                    // Double extensions are collapsed into a single extension.
                    let new_prefix = Nibbles::from_nibbles_unchecked(
                        [prefix.to_vec(), child_prefix.to_vec()].concat(),
                    );
                    *self = Self::Extension {
                        prefix: new_prefix,
                        node: mem::replace(child_node, Box::new(Self::Empty)),
                    };
                }
                Self::Leaf { prefix: child_prefix, value: child_value } => {
                    // If the child node is a leaf, convert the extension into a leaf with the full
                    // path.
                    let new_prefix = Nibbles::from_nibbles_unchecked(
                        [prefix.to_vec(), child_prefix.to_vec()].concat(),
                    );
                    *self = Self::Leaf { prefix: new_prefix, value: child_value.clone() };
                }
                Self::Empty => {
                    // If the child node is empty, convert the extension into an empty node.
                    *self = Self::Empty;
                }
                _ => {
                    // If the child is a (blinded?) branch then no need for collapse
                    // because deletion did not collapse the (blinded?) branch
                }
            },
            Self::Branch { stack } => {
                // Count non-empty children
                let mut non_empty_children = stack
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, node)| !matches!(node, Self::Empty))
                    .collect::<Vec<_>>();

                if non_empty_children.len() == 1 {
                    let (index, non_empty_node) = &mut non_empty_children[0];

                    // If only one non-empty child and no value, convert to extension or leaf
                    match non_empty_node {
                        Self::Leaf { prefix, value } => {
                            let new_prefix = Nibbles::from_nibbles_unchecked(
                                [&[*index as u8], prefix.to_vec().as_slice()].concat(),
                            );
                            *self = Self::Leaf { prefix: new_prefix, value: value.clone() };
                        }
                        Self::Extension { prefix, node } => {
                            let new_prefix = Nibbles::from_nibbles_unchecked(
                                [&[*index as u8], prefix.to_vec().as_slice()].concat(),
                            );
                            *self = Self::Extension {
                                prefix: new_prefix,
                                node: mem::replace(node, Box::new(Self::Empty)),
                            };
                        }
                        Self::Branch { .. } => {
                            *self = Self::Extension {
                                prefix: Nibbles::from_nibbles_unchecked([*index as u8]),
                                node: Box::new(mem::replace(non_empty_node, Self::Empty)),
                            };
                        }
                        Self::Blinded(BlindedNode { opened: Some(node), .. })
                            if matches!(node.as_ref(), Self::Branch { .. }) =>
                        {
                            // The branch is unchanged, so it moves under the new extension with
                            // its commitment.
                            *self = Self::Extension {
                                prefix: Nibbles::from_nibbles_unchecked([*index as u8]),
                                node: Box::new(mem::replace(non_empty_node, Self::Empty)),
                            };
                        }
                        Self::Blinded(BlindedNode { opened: Some(_), .. }) => {
                            non_empty_node.unblind(fetcher)?;
                            self.collapse_if_possible(fetcher)?;
                        }
                        Self::Blinded(BlindedNode { commitment, opened: None }) => {
                            // Only a branch keeps its commitment: it is unchanged, so it moves
                            // under the new extension below. A leaf or extension merges into the
                            // new node, so its commitment is not needed.
                            let commitment = *commitment;
                            let node = Self::fetch_blinded(commitment, fetcher)?;
                            **non_empty_node = Self::with_commitment(commitment, node, |node| {
                                matches!(node, Self::Branch { .. })
                            });
                            self.collapse_if_possible(fetcher)?;
                        }
                        _ => {}
                    };
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Attempts to convert a `path` and `value` into a [`TrieNode`], if they correspond to a
    /// [`TrieNode::Leaf`] or [`TrieNode::Extension`].
    ///
    /// **Note:** This function assumes that the passed reader has already consumed the RLP header
    /// of the [`TrieNode::Leaf`] or [`TrieNode::Extension`] node.
    fn try_decode_leaf_or_extension_payload(buf: &mut &[u8]) -> TrieNodeResult<Self> {
        // Decode the path and value of the leaf or extension node.
        let path = Bytes::decode(buf).map_err(TrieNodeError::RLPError)?;
        let Some(first_byte) = path.first() else {
            return Err(TrieNodeError::InvalidNodeType);
        };
        let first_nibble = first_byte >> NIBBLE_WIDTH;
        let first = match first_nibble {
            PREFIX_EXTENSION_ODD | PREFIX_LEAF_ODD => Some(first_byte & 0x0F),
            PREFIX_EXTENSION_EVEN | PREFIX_LEAF_EVEN => None,
            _ => return Err(TrieNodeError::InvalidNodeType),
        };

        // Check the high-order nibble of the path to determine the type of node.
        match first_nibble {
            PREFIX_EXTENSION_EVEN | PREFIX_EXTENSION_ODD => {
                // Extension node
                let extension_node_value = Self::decode(buf).map_err(TrieNodeError::RLPError)?;
                Ok(Self::Extension {
                    prefix: unpack_path_to_nibbles(first, path[1..].as_ref()),
                    node: Box::new(extension_node_value),
                })
            }
            PREFIX_LEAF_EVEN | PREFIX_LEAF_ODD => {
                // Leaf node
                let value = Bytes::decode(buf).map_err(TrieNodeError::RLPError)?;
                Ok(Self::Leaf { prefix: unpack_path_to_nibbles(first, path[1..].as_ref()), value })
            }
            _ => Err(TrieNodeError::InvalidNodeType),
        }
    }

    /// Returns the RLP payload length of the [`TrieNode`].
    pub(crate) fn payload_length(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Blinded(blinded) => blinded.commitment.len(),
            Self::Leaf { prefix, value } => {
                let mut encoded_key_len = prefix.len() / 2 + 1;
                if encoded_key_len != 1 {
                    encoded_key_len += length_of_length(encoded_key_len);
                }
                encoded_key_len + value.length()
            }
            Self::Extension { prefix, node } => {
                let mut encoded_key_len = prefix.len() / 2 + 1;
                if encoded_key_len != 1 {
                    encoded_key_len += length_of_length(encoded_key_len);
                }
                encoded_key_len + node.blinded_length()
            }
            Self::Branch { stack } => {
                // In branch nodes, if an element is longer than an encoded 32 byte string, it is
                // blinded. Assuming we have an open trie node, we must re-hash the
                // elements that are longer than an encoded 32 byte string
                // in length.
                stack.iter().fold(0, |mut acc, node| {
                    acc += node.blinded_length();
                    acc
                })
            }
        }
    }

    /// Returns the encoded length of the trie node, blinding it if it is longer than an encoded
    /// [B256] string in length.
    ///
    /// ## Returns
    /// - `usize` - The encoded length of the value, blinded if the raw encoded length is longer
    ///   than a [B256].
    fn blinded_length(&self) -> usize {
        let encoded_len = self.length();
        if encoded_len >= B256::ZERO.len() { B256::ZERO.length() } else { encoded_len }
    }
}

impl Encodable for TrieNode {
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        let payload_length = self.payload_length();
        match self {
            Self::Empty => out.put_u8(EMPTY_STRING_CODE),
            Self::Blinded(blinded) => blinded.commitment.encode(out),
            Self::Leaf { prefix, value } => {
                // Encode the leaf node's header and key-value pair.
                Header { list: true, payload_length }.encode(out);
                alloy_trie::nodes::encode_path_leaf(prefix, true).as_slice().encode(out);
                value.encode(out);
            }
            Self::Extension { prefix, node } => {
                // Encode the extension node's header, prefix, and pointer node.
                Header { list: true, payload_length }.encode(out);
                alloy_trie::nodes::encode_path_leaf(prefix, false).as_slice().encode(out);
                if node.length() >= B256::ZERO.len() {
                    let hash = node.blind();
                    hash.encode(out);
                } else {
                    node.encode(out);
                }
            }
            Self::Branch { stack } => {
                // In branch nodes, if an element is longer than 32 bytes in length, it is blinded.
                // Assuming we have an open trie node, we must re-hash the elements
                // that are longer than 32 bytes in length.
                Header { list: true, payload_length }.encode(out);
                for node in stack {
                    if node.length() >= B256::ZERO.len() {
                        let hash = node.blind();
                        hash.encode(out);
                    } else {
                        node.encode(out);
                    }
                }
            }
        }
    }

    fn length(&self) -> usize {
        match self {
            Self::Empty => 1,
            Self::Blinded(blinded) => blinded.commitment.length(),
            Self::Leaf { .. } | Self::Extension { .. } | Self::Branch { .. } => {
                let payload_length = self.payload_length();
                Header { list: true, payload_length }.length() + payload_length
            }
        }
    }
}

impl Decodable for TrieNode {
    /// Attempts to decode the [`TrieNode`].
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        // Peek at the header to determine the type of Trie node we're currently decoding.
        let header = Header::decode(&mut (**buf).as_ref())?;

        if header.list {
            // Peek at the RLP stream to determine the number of elements in the list.
            let list_length = rlp_list_element_length(&mut (**buf).as_ref())?;

            match list_length {
                BRANCH_LIST_LENGTH => {
                    let list = Vec::<Self>::decode(buf)?;
                    Ok(Self::Branch { stack: list })
                }
                LEAF_OR_EXTENSION_LIST_LENGTH => {
                    // Advance the buffer to the start of the list payload.
                    buf.advance(header.length());
                    // Decode the leaf or extension node's raw payload.
                    Self::try_decode_leaf_or_extension_payload(buf)
                        .map_err(|_| alloy_rlp::Error::UnexpectedList)
                }
                _ => Err(alloy_rlp::Error::UnexpectedLength),
            }
        } else {
            match header.payload_length {
                0 => {
                    buf.advance(header.length());
                    Ok(Self::Empty)
                }
                32 => {
                    let commitment = B256::decode(buf)?;
                    Ok(Self::new_blinded(commitment))
                }
                _ => Err(alloy_rlp::Error::UnexpectedLength),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

    use alloy_primitives::{b256, bytes, hex, keccak256};
    use alloy_rlp::{Decodable, EMPTY_STRING_CODE, Encodable};
    use alloy_trie::{HashBuilder, Nibbles, proof::ProofRetainer};
    use rand::{Rng, SeedableRng, prelude::IteratorRandom, rngs::StdRng};

    use super::*;
    use crate::{
        NoopTrieProvider, TrieNode, ordered_trie_with_encoder, test_util::TrieNodeProvider,
    };

    #[test]
    fn test_empty_blinded() {
        let trie_node = TrieNode::Empty;
        assert_eq!(trie_node.blind(), EMPTY_ROOT_HASH);
    }

    #[test]
    fn test_decode_branch() {
        const BRANCH_RLP: [u8; 83] = hex!(
            "f851a0eb08a66a94882454bec899d3e82952dcc918ba4b35a09a84acd98019aef4345080808080808080a05d87a81d9bbf5aee61a6bfeab3a5643347e2c751b36789d988a5b6b163d496518080808080808080"
        );
        let expected = TrieNode::Branch {
            stack: vec![
                TrieNode::new_blinded(b256!(
                    "eb08a66a94882454bec899d3e82952dcc918ba4b35a09a84acd98019aef43450"
                )),
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::new_blinded(b256!(
                    "5d87a81d9bbf5aee61a6bfeab3a5643347e2c751b36789d988a5b6b163d49651"
                )),
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
                TrieNode::Empty,
            ],
        };

        let mut rlp_buf = Vec::with_capacity(expected.length());
        expected.encode(&mut rlp_buf);
        assert_eq!(rlp_buf.len(), BRANCH_RLP.len());
        assert_eq!(expected.length(), BRANCH_RLP.len());

        assert_eq!(expected, TrieNode::decode(&mut BRANCH_RLP.as_slice()).unwrap());
        assert_eq!(rlp_buf.as_slice(), &BRANCH_RLP[..]);
    }

    #[test]
    fn test_encode_decode_extension_open_short() {
        const EXTENSION_RLP: [u8; 19] = hex!("d28300646fcd308b8a74657374207468726565");

        let opened = TrieNode::Leaf {
            prefix: Nibbles::from_nibbles([0x00]),
            value: bytes!("8a74657374207468726565"),
        };
        let expected =
            TrieNode::Extension { prefix: Nibbles::unpack(bytes!("646f")), node: Box::new(opened) };

        let mut rlp_buf = Vec::with_capacity(expected.length());
        expected.encode(&mut rlp_buf);

        assert_eq!(expected, TrieNode::decode(&mut EXTENSION_RLP.as_slice()).unwrap());
    }

    #[test]
    fn test_encode_decode_extension_blinded_long() {
        const EXTENSION_RLP: [u8; 38] =
            hex!("e58300646fa0f3fe8b3c5b21d3e52860f1e4a5825a6100bb341069c1e88f4ebf6bd98de0c190");
        let mut rlp_buf = Vec::new();

        let opened =
            TrieNode::Leaf { prefix: Nibbles::from_nibbles([0x00]), value: [0xFF; 64].into() };
        opened.encode(&mut rlp_buf);
        let blinded = TrieNode::new_blinded(keccak256(&rlp_buf));

        rlp_buf.clear();
        let opened_extension =
            TrieNode::Extension { prefix: Nibbles::unpack(bytes!("646f")), node: Box::new(opened) };
        opened_extension.encode(&mut rlp_buf);

        let expected = TrieNode::Extension {
            prefix: Nibbles::unpack(bytes!("646f")),
            node: Box::new(blinded),
        };
        assert_eq!(expected, TrieNode::decode(&mut EXTENSION_RLP.as_slice()).unwrap());
    }

    #[test]
    fn test_decode_leaf() {
        const LEAF_RLP: [u8; 11] = hex!("ca8320646f8576657262FF");
        let expected =
            TrieNode::Leaf { prefix: Nibbles::unpack(bytes!("646f")), value: bytes!("76657262FF") };
        assert_eq!(expected, TrieNode::decode(&mut LEAF_RLP.as_slice()).unwrap());
    }

    #[test]
    fn test_decode_leaf_or_extension_empty_path_errors() {
        const EMPTY_PATH_LEAF_OR_EXTENSION_RLP: [u8; 3] = hex!("c28080");

        assert!(TrieNode::decode(&mut EMPTY_PATH_LEAF_OR_EXTENSION_RLP.as_slice()).is_err());
    }

    #[test]
    fn test_retrieve_from_trie_simple() {
        const VALUES: [&str; 5] = ["yeah", "dog", ", ", "laminar", "flow"];

        let mut trie = ordered_trie_with_encoder(&VALUES, |v, buf| {
            let mut encoded_value = Vec::with_capacity(v.length());
            v.encode(&mut encoded_value);
            TrieNode::new_blinded(keccak256(encoded_value)).encode(buf);
        });
        let root = trie.root();

        let preimages = trie.take_proof_nodes().into_inner().into_iter().fold(
            BTreeMap::default(),
            |mut acc, (_, value)| {
                acc.insert(keccak256(value.as_ref()), value);
                acc
            },
        );
        let fetcher = TrieNodeProvider::new(preimages);

        let mut root_node = fetcher.trie_node_by_hash(root).unwrap();
        for (i, value) in VALUES.iter().enumerate() {
            let path_nibbles = Nibbles::unpack([if i == 0 { EMPTY_STRING_CODE } else { i as u8 }]);
            let v = root_node.open(&path_nibbles, &fetcher).unwrap().unwrap();

            let mut encoded_value = Vec::with_capacity(value.length());
            value.encode(&mut encoded_value);
            let mut encoded_node = Vec::new();
            TrieNode::new_blinded(keccak256(&encoded_value)).encode(&mut encoded_node);

            assert_eq!(v, encoded_node.as_slice());
        }

        let commitment = root_node.blind();
        assert_eq!(commitment, root);
    }

    #[test]
    fn test_insert_static() {
        let mut node = TrieNode::Empty;
        let noop_fetcher = NoopTrieProvider;
        node.insert(&Nibbles::unpack(hex!("012345")), bytes!("01"), &noop_fetcher).unwrap();
        node.insert(&Nibbles::unpack(hex!("012346")), bytes!("02"), &noop_fetcher).unwrap();

        let expected = TrieNode::Extension {
            prefix: Nibbles::from_nibbles([0, 1, 2, 3, 4]),
            node: Box::new(TrieNode::Branch {
                stack: vec![
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Leaf { prefix: Nibbles::default(), value: bytes!("01") },
                    TrieNode::Leaf { prefix: Nibbles::default(), value: bytes!("02") },
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                    TrieNode::Empty,
                ],
            }),
        };

        assert_eq!(node, expected);
    }

    /// A trie operation applied to both the [`TrieNode`] under test and the reference key set.
    #[derive(Debug, Clone)]
    enum Op {
        Get(B256),
        Upsert(B256, Bytes),
        Delete(B256),
    }

    /// Computes the root of `entries` from scratch.
    fn reference_root(entries: &BTreeMap<B256, Bytes>) -> B256 {
        let mut hb = HashBuilder::default();
        for (key, value) in entries {
            hb.add_leaf(Nibbles::unpack(key), value);
        }
        hb.root()
    }

    /// Builds the trie for `entries`, returning its root and the preimage of every node.
    fn trie_with_preimages(entries: &BTreeMap<B256, Bytes>) -> (B256, BTreeMap<B256, Bytes>) {
        let targets = entries.keys().map(Nibbles::unpack).collect::<Vec<_>>();
        let mut hb = HashBuilder::default().with_proof_retainer(ProofRetainer::new(targets));
        for (key, value) in entries {
            hb.add_leaf(Nibbles::unpack(key), value);
        }
        let root = hb.root();
        let preimages = hb
            .take_proof_nodes()
            .into_inner()
            .into_values()
            .map(|node| (keccak256(&node), node))
            .collect();
        (root, preimages)
    }

    /// Maps a commitment to an opaque label that is not the hash of any node encoding.
    fn label(commitment: B256) -> B256 {
        keccak256([commitment.as_slice(), b"label"].concat())
    }

    fn relabel(node: TrieNode) -> TrieNode {
        match node {
            TrieNode::Blinded(blinded) => TrieNode::new_blinded(label(blinded.commitment())),
            TrieNode::Extension { prefix, node } => {
                TrieNode::Extension { prefix, node: Box::new(relabel(*node)) }
            }
            TrieNode::Branch { stack } => {
                TrieNode::Branch { stack: stack.into_iter().map(relabel).collect() }
            }
            other => other,
        }
    }

    /// Rewrites a trie so that every node is stored under, and referenced by, an opaque label
    /// instead of its hash. Sealing such a trie returns a label only for nodes whose known
    /// commitment is reused; re-deriving a node's commitment from its encoding yields a value
    /// that is not a label.
    fn labelled_preimages(preimages: &BTreeMap<B256, Bytes>) -> BTreeMap<B256, Bytes> {
        preimages
            .iter()
            .map(|(hash, rlp)| {
                let node = relabel(TrieNode::decode(&mut rlp.as_ref()).unwrap());
                let mut buf = Vec::new();
                node.encode(&mut buf);
                (label(*hash), buf.into())
            })
            .collect()
    }

    /// Applies `op` to `trie` and `model`, checking reads against the model.
    fn apply_op(
        trie: &mut TrieNode,
        model: &mut BTreeMap<B256, Bytes>,
        op: &Op,
        fetcher: &TrieNodeProvider,
    ) {
        match op {
            Op::Get(key) => {
                let value = trie.open(&Nibbles::unpack(key), fetcher).unwrap().cloned();
                assert_eq!(value.as_ref(), model.get(key), "read of {key}");
            }
            Op::Upsert(key, value) => {
                trie.insert(&Nibbles::unpack(key), value.clone(), fetcher).unwrap();
                model.insert(*key, value.clone());
            }
            Op::Delete(key) => {
                trie.delete(&Nibbles::unpack(key), fetcher).unwrap();
                model.remove(key);
            }
        }
    }

    /// Opens a trie holding `initial` from its root commitment, applies `ops`, and checks after
    /// every operation that the root equals the root of the resulting key set built from scratch.
    fn assert_ops_match_reference(initial: &BTreeMap<B256, Bytes>, ops: &[Op]) {
        let (root, preimages) = trie_with_preimages(initial);
        let fetcher = TrieNodeProvider::new(preimages);
        let mut trie = TrieNode::new_blinded(root);
        let mut model = initial.clone();
        for (i, op) in ops.iter().enumerate() {
            apply_op(&mut trie, &mut model, op, &fetcher);
            assert_eq!(trie.blind(), reference_root(&model), "root after op {i}: {op:?}");
        }
    }

    /// A 32-byte key starting with `prefix`.
    fn key(prefix: &[u8]) -> B256 {
        let mut key = B256::repeat_byte(0x5a);
        key[..prefix.len()].copy_from_slice(prefix);
        key
    }

    /// A value long enough that its leaf is referenced by hash.
    fn long_value(byte: u8) -> Bytes {
        vec![byte; 64].into()
    }

    /// Random key; clustered keys share leading nibbles, producing extension nodes.
    fn random_key(rng: &mut StdRng, clustered: bool) -> B256 {
        let mut key: [u8; 32] = rng.random();
        if clustered {
            for byte in &mut key[..3] {
                *byte = [0x00, 0x01, 0x10, 0x11][rng.random_range(0..4)];
            }
        }
        key.into()
    }

    /// Random value: account-like values are long, storage-like values are 1 to 33 bytes so
    /// that some leaves are inlined in their parent.
    fn random_value(rng: &mut StdRng, account_like: bool) -> Bytes {
        let len = if account_like { rng.random_range(70..110) } else { rng.random_range(1..=33) };
        (0..len).map(|_| rng.random::<u8>()).collect::<Vec<_>>().into()
    }

    fn random_entries(rng: &mut StdRng, count: usize, account_like: bool) -> BTreeMap<B256, Bytes> {
        (0..count)
            .map(|_| (random_key(rng, !account_like), random_value(rng, account_like)))
            .collect()
    }

    /// Random mix of reads, inserts, updates and deletes over a seeded trie.
    fn random_ops(
        rng: &mut StdRng,
        initial: &BTreeMap<B256, Bytes>,
        count: usize,
        account_like: bool,
    ) -> Vec<Op> {
        let mut keys = initial.keys().copied().collect::<Vec<_>>();
        let mut ops = Vec::with_capacity(count);
        for _ in 0..count {
            let roll = rng.random_range(0..100);
            let existing = (!keys.is_empty()).then(|| rng.random_range(0..keys.len()));
            let op = match (roll, existing) {
                (0..40, Some(i)) => Op::Get(keys[i]),
                (40..60, Some(i)) => Op::Upsert(keys[i], random_value(rng, account_like)),
                (60..80, Some(i)) => Op::Delete(keys.swap_remove(i)),
                (80..90, _) => Op::Get(random_key(rng, !account_like)),
                _ => {
                    let key = random_key(rng, !account_like);
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                    Op::Upsert(key, random_value(rng, account_like))
                }
            };
            ops.push(op);
        }
        ops
    }

    #[test]
    fn test_random_ops_root_matches_reference() {
        for seed in 0..64 {
            for (account_like, size) in [(true, 300), (false, 24), (false, 3)] {
                let mut rng = StdRng::seed_from_u64(seed);
                let initial = random_entries(&mut rng, size, account_like);
                let ops = random_ops(&mut rng, &initial, 120, account_like);
                assert_ops_match_reference(&initial, &ops);
            }
        }
    }

    #[test]
    fn test_ops_on_empty_trie_match_reference() {
        let k = key(&[0x12]);
        assert_ops_match_reference(
            &BTreeMap::new(),
            &[
                Op::Get(k),
                Op::Upsert(k, long_value(1)),
                Op::Get(k),
                Op::Delete(k),
                Op::Get(k),
                Op::Upsert(k, bytes!("01")),
            ],
        );
    }

    #[test]
    fn test_ops_on_single_leaf_match_reference() {
        let (k, other) = (key(&[0x12]), key(&[0x13]));
        for value in [long_value(1), bytes!("01")] {
            assert_ops_match_reference(
                &BTreeMap::from([(k, value)]),
                &[
                    Op::Get(k),
                    Op::Get(other),
                    Op::Upsert(k, long_value(2)),
                    Op::Get(k),
                    Op::Upsert(other, long_value(3)),
                    Op::Delete(k),
                    Op::Get(other),
                    Op::Delete(other),
                ],
            );
        }
    }

    #[test]
    fn test_read_then_update_same_leaf_matches_reference() {
        let keys = [key(&[0x11]), key(&[0x12]), key(&[0x21]), key(&[0x22, 0x33])];
        let initial = keys.iter().map(|k| (*k, long_value(k[0]))).collect();
        assert_ops_match_reference(
            &initial,
            &[Op::Get(keys[0]), Op::Upsert(keys[0], long_value(9)), Op::Get(keys[0])],
        );
    }

    #[test]
    fn test_update_sibling_of_read_path_matches_reference() {
        let keys = [key(&[0x11]), key(&[0x12]), key(&[0x21]), key(&[0x22, 0x33])];
        let initial = keys.iter().map(|k| (*k, long_value(k[0]))).collect();
        assert_ops_match_reference(
            &initial,
            &[
                Op::Get(keys[0]),
                Op::Get(keys[2]),
                Op::Upsert(keys[1], long_value(9)),
                Op::Upsert(key(&[0x13]), long_value(8)),
                Op::Get(keys[0]),
            ],
        );
    }

    #[test]
    fn test_delete_moving_read_sibling_up_matches_reference() {
        // Each case reads a subtree, then deletes its only sibling so the read subtree is merged
        // into its parent: a leaf, an extension over a branch, and a branch.
        let other = key(&[0x90]);
        let cases = [
            vec![key(&[0x11]), key(&[0x12])],
            vec![key(&[0x11, 0x11, 0x10]), key(&[0x11, 0x11, 0x20]), key(&[0x12])],
            vec![key(&[0x11, 0x10]), key(&[0x11, 0x20]), key(&[0x12])],
        ];
        for keys in cases {
            let mut initial: BTreeMap<_, _> = keys.iter().map(|k| (*k, long_value(k[1]))).collect();
            initial.insert(other, long_value(0x90));
            let deleted = *keys.last().unwrap();
            let mut ops = keys[..keys.len() - 1].iter().map(|k| Op::Get(*k)).collect::<Vec<_>>();
            ops.extend([Op::Delete(deleted), Op::Get(keys[0]), Op::Delete(other)]);
            ops.extend(keys[..keys.len() - 1].iter().map(|k| Op::Get(*k)));
            assert_ops_match_reference(&initial, &ops);
        }
    }

    #[test]
    fn test_seal_read_only_trie_reuses_opened_commitments() {
        for (account_like, size) in [(true, 256), (false, 64)] {
            let mut rng = StdRng::seed_from_u64(7);
            let entries = random_entries(&mut rng, size, account_like);
            let (root, preimages) = trie_with_preimages(&entries);
            let fetcher = TrieNodeProvider::new(labelled_preimages(&preimages));

            let mut trie = TrieNode::new_blinded(label(root));
            for (key, value) in entries.iter().step_by(2) {
                assert_eq!(
                    trie.open(&Nibbles::unpack(key), &fetcher).unwrap().cloned(),
                    Some(value.clone())
                );
            }
            trie.open(&Nibbles::unpack(random_key(&mut rng, !account_like)), &fetcher).unwrap();

            assert_eq!(trie.blind(), label(root));
        }
    }

    #[test]
    fn test_seal_after_one_update_rehashes_only_its_path() {
        for (account_like, size) in [(true, 256), (false, 64)] {
            let mut rng = StdRng::seed_from_u64(11);
            let entries = random_entries(&mut rng, size, account_like);
            let (root, preimages) = trie_with_preimages(&entries);
            let fetcher = TrieNodeProvider::new(labelled_preimages(&preimages));
            let (updated_key, _) = entries.iter().nth(size / 3).unwrap();
            let updated_path = Nibbles::unpack(updated_key);
            let new_value = random_value(&mut rng, account_like);

            // Only the updated path is opened.
            let mut update_only = TrieNode::new_blinded(label(root));
            update_only.insert(&updated_path, new_value.clone(), &fetcher).unwrap();

            // Every other leaf is read before the same update.
            let mut read_then_update = TrieNode::new_blinded(label(root));
            for key in entries.keys() {
                read_then_update.open(&Nibbles::unpack(key), &fetcher).unwrap();
            }
            read_then_update.insert(&updated_path, new_value, &fetcher).unwrap();

            assert_ne!(update_only.blind(), label(root));
            assert_eq!(read_then_update.blind(), update_only.blind());
        }
    }

    #[test]
    fn test_unblind_replaces_blinded_node_with_decoded_node() {
        let keys = [key(&[0x11]), key(&[0x12]), key(&[0x90])];
        let entries = keys.iter().map(|k| (*k, long_value(k[0]))).collect();
        let (root, preimages) = trie_with_preimages(&entries);
        let decoded_root = TrieNode::decode(&mut preimages[&root].as_ref()).unwrap();
        let fetcher = TrieNodeProvider::new(preimages);

        let mut unopened = TrieNode::new_blinded(root);
        unopened.unblind(&fetcher).unwrap();
        assert_eq!(unopened, decoded_root);

        let mut read = TrieNode::new_blinded(root);
        read.open(&Nibbles::unpack(keys[0]), &fetcher).unwrap();
        read.unblind(&fetcher).unwrap();
        assert!(matches!(read, TrieNode::Branch { .. }), "unblinded node: {read:?}");
        assert_eq!(read.blind(), root);
    }

    #[test]
    fn test_seal_after_deleting_sibling_reuses_surviving_branch_commitment() {
        // The root branch has a branch child at nibble 1 and a leaf child at nibble 9. Deleting
        // the leaf moves the unchanged branch under a new extension.
        let (survivors, deleted) = ([key(&[0x11]), key(&[0x12])], key(&[0x90]));
        let entries = survivors.iter().chain([&deleted]).map(|k| (*k, long_value(k[0]))).collect();
        let (root, preimages) = trie_with_preimages(&entries);
        let fetcher = TrieNodeProvider::new(labelled_preimages(&preimages));
        let TrieNode::Branch { stack } = fetcher.trie_node_by_hash(label(root)).unwrap() else {
            panic!("root is not a branch");
        };
        let TrieNode::Blinded(blinded) = &stack[1] else {
            panic!("nibble 1 is not blinded");
        };
        let branch_label = blinded.commitment();
        let expected = TrieNode::Extension {
            prefix: Nibbles::from_nibbles_unchecked([1]),
            node: Box::new(TrieNode::new_blinded(branch_label)),
        }
        .blind();

        for read_first in [false, true] {
            let mut trie = TrieNode::new_blinded(label(root));
            if read_first {
                trie.open(&Nibbles::unpack(survivors[0]), &fetcher).unwrap();
            }
            trie.delete(&Nibbles::unpack(deleted), &fetcher).unwrap();

            assert_eq!(trie.blind(), expected, "read first: {read_first}");
            for k in survivors {
                assert_eq!(
                    trie.open(&Nibbles::unpack(k), &fetcher).unwrap().cloned(),
                    Some(long_value(k[0]))
                );
            }
        }
    }

    #[test]
    fn test_open_unsealed_reads_match_open() {
        let mut rng = StdRng::seed_from_u64(13);
        let mut tries = vec![BTreeMap::new(), BTreeMap::from([(key(&[0x12]), bytes!("01"))])];
        for (account_like, size) in [(true, 300), (false, 24), (false, 3)] {
            tries.push(random_entries(&mut rng, size, account_like));
        }
        for entries in tries {
            let (root, preimages) = trie_with_preimages(&entries);
            let fetcher = TrieNodeProvider::new(preimages);
            let mut keys = entries.keys().copied().collect::<Vec<_>>();
            keys.extend((0..16).map(|_| random_key(&mut rng, true)));

            let mut memoized = TrieNode::new_blinded(root);
            let mut unsealed = TrieNode::new_blinded(root);
            for key in keys {
                let path = Nibbles::unpack(key);
                assert_eq!(
                    unsealed.open_unsealed(&path, &fetcher).unwrap(),
                    memoized.open(&path, &fetcher).unwrap(),
                    "read of {key}"
                );
            }
            assert_eq!(unsealed.blind(), root);
        }
    }

    #[test]
    fn test_open_unsealed_drops_commitments_on_its_path() {
        // The root branch has a branch child at nibble 1 and a leaf child at nibble 9.
        let keys = [key(&[0x11]), key(&[0x12]), key(&[0x90])];
        let entries = keys.iter().map(|k| (*k, long_value(k[0]))).collect();
        let (root, preimages) = trie_with_preimages(&entries);
        let fetcher = TrieNodeProvider::new(preimages);

        let mut trie = TrieNode::new_blinded(root);
        trie.open_unsealed(&Nibbles::unpack(keys[0]), &fetcher).unwrap();

        let TrieNode::Branch { stack } = &trie else { panic!("root is not open: {trie:?}") };
        assert!(matches!(stack[1], TrieNode::Branch { .. }), "nibble 1: {:?}", stack[1]);
        assert!(matches!(&stack[9], TrieNode::Blinded(blinded) if blinded.opened().is_none()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_blinded_node_bincode_round_trip_drops_opened_node() {
        let keys = [key(&[0x11]), key(&[0x12]), key(&[0x90])];
        let entries = keys.iter().map(|k| (*k, long_value(k[0]))).collect();
        let (root, preimages) = trie_with_preimages(&entries);
        let fetcher = TrieNodeProvider::new(preimages);
        let mut opened = TrieNode::new_blinded(root);
        opened.open(&Nibbles::unpack(keys[0]), &fetcher).unwrap();
        assert!(matches!(&opened, TrieNode::Blinded(blinded) if blinded.opened().is_some()));

        let config = bincode::config::standard();
        for node in [TrieNode::new_blinded(root), opened] {
            let encoded = bincode::serde::encode_to_vec(&node, config).unwrap();
            let (decoded, read): (TrieNode, usize) =
                bincode::serde::decode_from_slice(&encoded, config).unwrap();
            assert_eq!(read, encoded.len());
            assert_eq!(decoded, TrieNode::new_blinded(root));
        }
    }

    // The serialized form of a blinded node predates `BlindedNode`, when `TrieNode::Blinded` was a
    // struct variant holding the commitment and a skipped opened node. Bytes encoded that way must
    // still decode, and a blinded node must encode to the same bytes.
    #[cfg(feature = "serde")]
    #[test]
    fn test_blinded_node_bincode_matches_struct_variant_encoding() {
        /// The variants of `TrieNode` up to `Blinded`, in their original order and shape.
        #[derive(serde::Serialize)]
        enum StructVariantTrieNode {
            Empty,
            Blinded { commitment: B256 },
        }

        let commitment =
            b256!("0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
        let config = bincode::config::standard();
        let old_bytes =
            bincode::serde::encode_to_vec(StructVariantTrieNode::Blinded { commitment }, config)
                .unwrap();

        let (decoded, read): (TrieNode, usize) =
            bincode::serde::decode_from_slice(&old_bytes, config).unwrap();
        assert_eq!(read, old_bytes.len());
        assert_eq!(decoded, TrieNode::new_blinded(commitment));
        assert_eq!(
            bincode::serde::encode_to_vec(TrieNode::new_blinded(commitment), config).unwrap(),
            old_bytes
        );
        // The variant index of `Blinded` follows `Empty`, which also keeps its encoding.
        assert_eq!(
            bincode::serde::encode_to_vec(TrieNode::Empty, config).unwrap(),
            bincode::serde::encode_to_vec(StructVariantTrieNode::Empty, config).unwrap()
        );
    }

    proptest::proptest! {
        /// Differential test for inserting an arbitrary number of keys into an empty `TrieNode` / `HashBuilder`.
        #[test]
        fn diff_hash_builder_insert(mut keys in proptest::collection::vec(proptest::prelude::any::<[u8; 32]>(), 1..4096)) {
            // Ensure the keys are sorted; `HashBuilder` expects sorted keys.`
            keys.sort();

            let mut hb = HashBuilder::default();
            let mut node = TrieNode::Empty;

            for key in keys {
                hb.add_leaf(Nibbles::unpack(key), key.as_ref());
                node.insert(&Nibbles::unpack(key), key.into(), &NoopTrieProvider).unwrap();
            }

            assert_eq!(node.blind(), hb.root());
        }

        /// Differential test for deleting an arbitrary number of keys from a `TrieNode` / `HashBuilder`.
        #[test]
        fn diff_hash_builder_delete(mut keys in proptest::collection::vec(proptest::prelude::any::<[u8; 32]>(), 1..4096)) {
            // Ensure the keys are sorted; `HashBuilder` expects sorted keys.`
            keys.sort();

            let mut hb = HashBuilder::default();
            let mut node = TrieNode::Empty;

            let mut rng = rand::rng();
            let deleted_keys =
            keys.clone().into_iter().choose_multiple(&mut rng, 5.min(keys.len()));

            // Insert the keys into the `HashBuilder` and `TrieNode`.
            for key in keys {
                // Don't add any keys that are to be deleted from the trie node to the `HashBuilder`.
                if !deleted_keys.contains(&key) {
                    hb.add_leaf(Nibbles::unpack(key), key.as_ref());
                }
                node.insert(&Nibbles::unpack(key), key.into(), &NoopTrieProvider).unwrap();
            }

            // Delete the keys that were randomly selected from the trie node.
            for deleted_key in deleted_keys {
                node.delete(&Nibbles::unpack(deleted_key), &NoopTrieProvider)
                    .unwrap();
            }

            // Blind manually, since the single node remaining may be a leaf or empty node, and always must be blinded.
            let mut rlp_buf = Vec::with_capacity(node.length());
            node.encode(&mut rlp_buf);
            let trie_root = keccak256(rlp_buf);

            assert_eq!(trie_root, hb.root());
        }
    }
}
