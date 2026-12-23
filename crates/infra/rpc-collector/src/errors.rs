use std::{error::Error, fmt};

/// Displays an error and its causes on one line. A cause that the message before it already repeats
/// is left out, which many RPC errors do.
#[derive(Debug, Clone, Copy)]
pub struct ErrorChain<'a>(pub &'a (dyn Error + 'static));

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut message = self.0.to_string();
        f.write_str(&message)?;
        let mut source = self.0.source();
        while let Some(cause) = source {
            let cause_message = cause.to_string();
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
    use alloy_transport::{RpcError, TransportError, TransportErrorKind};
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
