#![doc = include_str!("../README.md")]

mod store;
pub use store::{BlockDiff, History, Keys, PROOFS_BLOCK_CACHE, ProofsStore, Window, row_block, row_key, total_order};

mod proof;
pub use proof::{HistoricalState, PROOF_THREADS, Row};
