#![doc = include_str!("../README.md")]

mod state;
pub use state::{State, StateError};

mod head;
pub use head::{Head, HeadError};

mod validity;
pub use validity::{
    SubmittedPredicate, Validity, ValidityAuthorization, ValidityError, ValidityPredicate,
    ValiditySignatureMode,
};

mod config;
pub use config::CheckConfig;

mod tx;
pub use tx::{PooledTx, Submission};

mod error;
pub use error::{CheckError, CheckFinal, CheckNotNow};

mod reader;
pub use reader::Reader;

mod check;
pub use check::{Check, Reduced, Shaped};

#[cfg(feature = "test-utils")]
pub mod test_utils;
