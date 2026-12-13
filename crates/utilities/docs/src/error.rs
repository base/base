//! Errors returned by `base docs`.

use thiserror::Error;

/// Errors from fetching, parsing, or printing documentation.
#[derive(Debug, Error)]
pub enum DocsError {
    /// The docs site could not be reached or the request timed out.
    #[error("could not reach {url}")]
    Request {
        /// The requested URL.
        url: String,
        /// The underlying HTTP client error.
        #[source]
        source: reqwest::Error,
    },
    /// The requested page does not exist.
    #[error("no docs page at {path}; try `base docs search <query>`")]
    NotFound {
        /// The normalized page path.
        path: String,
    },
    /// The docs site answered with an unexpected HTTP status.
    #[error("{url} returned HTTP {status}")]
    Status {
        /// The requested URL.
        url: String,
        /// The response status.
        status: reqwest::StatusCode,
    },
    /// The docs site answered with a body that could not be understood.
    #[error("unexpected response from {url}: {reason}")]
    Protocol {
        /// The requested URL.
        url: String,
        /// What was wrong with the response.
        reason: String,
    },
    /// The page path or URL given on the command line is not a docs page.
    #[error("invalid docs path {input:?}: {reason}")]
    InvalidPath {
        /// The path as given.
        input: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// Writing output or starting the runtime failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Encoding JSON output failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
