use std::{error::Error, fmt};

use alloy_transport::{RpcError, TransportError};

/// Displays an error and its causes on one line. A cause that the message before it already repeats
/// is left out, which many RPC errors do. So is the response that RPC decode errors carry in full.
#[derive(Debug, Clone, Copy)]
pub struct ErrorChain<'a>(pub &'a (dyn Error + 'static));

impl ErrorChain<'_> {
    /// The message of one error in the chain, without the response text of an RPC decode error.
    pub fn message(error: &(dyn Error + 'static)) -> String {
        // The contract error forwards `source` to the RPC error, which the chain therefore skips.
        let rpc_error = match error.downcast_ref() {
            Some(alloy_contract::Error::TransportError(error)) => Some(error),
            _ => error.downcast_ref::<TransportError>(),
        };
        match rpc_error {
            Some(RpcError::DeserError { err, .. }) => format!("deserialization error: {err}"),
            _ => error.to_string(),
        }
    }
}

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut message = Self::message(self.0);
        f.write_str(&message)?;
        let mut source = self.0.source();
        while let Some(cause) = source {
            let cause_message = Self::message(cause);
            if !message.contains(&cause_message) {
                write!(f, ": {cause_message}")?;
                message = cause_message;
            }
            source = cause.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_transport::TransportErrorKind;
    use anyhow::Context;

    use super::*;

    #[test]
    fn prints_every_cause_once() {
        let error = Err::<(), _>(TransportErrorKind::http_error(503, "[omitted]".to_string()))
            .context("failed to fetch receipts")
            .context("failed to record metrics")
            .unwrap_err();
        assert_eq!(
            ErrorChain(error.as_ref()).to_string(),
            "failed to record metrics: failed to fetch receipts: \
             HTTP error 503 with body: [omitted]"
        );
    }

    #[test]
    fn omits_causes_embedded_in_a_longer_message() {
        let err = serde_json::from_str::<u64>("x").unwrap_err();
        let cause = err.to_string();
        let error: TransportError = RpcError::DeserError { err, text: "[omitted]".to_string() };
        assert_eq!(ErrorChain(&error).to_string().matches(&cause).count(), 1);
    }
}
