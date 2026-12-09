#![doc = include_str!("../README.md")]

mod state;
pub use state::{State, StateError};

mod head;
pub use head::{Head, HeadError, StateDatabase};

mod validity;
pub use validity::{
    Predicate, Validity, ValidityAuthorization, ValidityError, ValidityPredicate,
    ValiditySignatureMode,
};

mod config;
pub use config::CheckConfig;

mod tx;
pub use tx::{PooledTx, Submission};

mod error;
pub use error::{CheckError, Invalid, Retryable};

mod reader;
pub use reader::Reader;

mod check;
pub use check::{Check, Reduced, Shaped};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
