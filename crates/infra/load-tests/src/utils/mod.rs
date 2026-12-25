//! Utility types, error handling, and tracing setup.

mod errors;
pub use errors::{BaselineError, Result};

mod progress;
pub use progress::SetupProgress;
