#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]

mod config;
pub use config::{DEFAULT_CACHE_SIZE, RpcClientConfig, RpcClientKind};

mod cache;
pub use cache::MeteredCache;

mod error;
pub use error::{RpcError, RpcResult};

mod transport;
pub use transport::{RedactedHttpResponse, RedactingTransport};

mod retry;
pub use retry::{RetryMetrics, RetryReason, RetryingTransport};

mod traits;
pub use traits::{L1Provider, L2Provider, RollupProvider};

mod l1_client;
pub use l1_client::L1Client;

mod l2_client;
pub use l2_client::{L2Client, ProofCacheKey};

mod rollup_client;
pub use rollup_client::RollupClient;

mod types;
pub use types::{BaseHeader, HttpProvider, L2HttpProvider};

#[cfg(test)]
pub mod test_utils;
