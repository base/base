#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]

mod config;
pub use config::DEFAULT_CACHE_SIZE;

mod cache;
pub use cache::MeteredCache;

mod error;
pub use error::{RpcError, RpcResult};

mod traits;
pub use traits::{L1Provider, L2Provider, RollupProvider};

mod http_provider;
pub use http_provider::HttpProviderBuilder;

mod l1_client;
pub use l1_client::{L1Client, L1ClientConfig};

mod l2_client;
pub use l2_client::{L2Client, L2ClientConfig, ProofCacheKey};

mod rollup_client;
pub use rollup_client::{RollupClient, RollupClientConfig};

mod types;
pub use types::{BaseBlock, BaseHeader, HttpProvider, L2HttpProvider};
