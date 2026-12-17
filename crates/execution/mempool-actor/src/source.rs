//! What the pool needs from the node it runs in: blocks by hash, and state to check at.

use std::sync::Arc;

use alloy_primitives::B256;
use base_mempool::{Block, Env};
use base_mempool_check::{Head, State, StateError};

/// A block as the pool follows it: the values it changed, the head a check reads at once it is
/// the pool's head, and the environment of the block after it.
#[derive(Debug, Clone)]
pub struct ChainBlock {
    block: Block,
    head: Head,
    env: Env,
}

impl ChainBlock {
    /// Bundles a block with its head and the environment of its child. The node computes both
    /// when it executes the block, never when the pool asks for it.
    ///
    /// # Panics
    ///
    /// If `head` is not the head of `block`, or `env` is not for the block after it.
    pub fn new(block: Block, head: Head, env: Env) -> Self {
        assert_eq!(head.id(), block.id, "the head must be the block's");
        assert_eq!(env.number, block.id.number + 1, "the environment must be the child's");
        Self { block, head, env }
    }

    /// The block's changes, as the pool applies them.
    pub const fn block(&self) -> &Block {
        &self.block
    }

    /// The head a check reads at once this block is the pool's head; its upgrade is the rules
    /// of the next block.
    pub const fn head(&self) -> &Head {
        &self.head
    }

    /// The environment of the block after it.
    pub const fn env(&self) -> &Env {
        &self.env
    }

    /// Its hash.
    pub const fn hash(&self) -> B256 {
        self.block.id.hash
    }
}

/// The chain the pool follows, as the node exposes it. reth implements it over its in-memory
/// chain and state providers; a node without reth implements it over its own.
///
/// The pool actor calls [`Self::head`] and [`Self::block`] on its own thread, so neither may
/// wait on I/O: a block the node no longer holds in memory is `None`, and the pool resyncs.
/// Check workers call [`Self::state`] on their threads.
///
/// The node may ask for a build on a block it no longer holds in memory: reth starts a payload
/// job on any canonical ancestor a forkchoice update names. That build gets no pool
/// transactions. The node serves state at every block it holds, so a failed read is a node
/// fault: the pool logs it and refuses the transactions whose check needed it.
pub trait ChainSource: Send + Sync + 'static {
    /// The hash of the canonical head.
    fn head(&self) -> B256;

    /// The block with hash `hash`, if the node holds it in memory. The node stores a block
    /// before it notifies it or builds on it. A head [`Self::head`] returned may be gone once a
    /// reorg replaced it: the pool waits for the change that replaced it.
    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>>;

    /// The state at the block with hash `hash`.
    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError>;
}
