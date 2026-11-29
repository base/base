#![doc = include_str!("../README.md")]

mod store;
pub use store::{BlockDiff, History, Keys, ProofsStore, Window, row_block, row_key, total_order};

mod proof;
pub use proof::{HistoricalState, Row};
