//! Runtime-backed timeout helpers.

use std::{fmt, future::IntoFuture, time::Duration};

use futures::future::{Either, select};

use crate::Clock;

/// Error returned when a [`RuntimeTimeout::run`] deadline elapses before the future completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("timeout elapsed")
    }
}

impl std::error::Error for Elapsed {}

/// Runs futures against timeout deadlines supplied by a [`Clock`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeTimeout;

impl RuntimeTimeout {
    /// Runs `future` until completion or until `duration` elapses on `runtime`.
    pub async fn run<R, F>(runtime: &R, duration: Duration, future: F) -> Result<F::Output, Elapsed>
    where
        R: Clock,
        F: IntoFuture,
        F::IntoFuture: Send,
    {
        match select(Box::pin(future.into_future()), runtime.sleep(duration)).await {
            Either::Left((output, _)) => Ok(output),
            Either::Right(((), _)) => Err(Elapsed),
        }
    }
}
