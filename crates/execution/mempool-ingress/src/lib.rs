#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod config;
pub use config::{IngressConfig, Limits};

mod ingress;
pub use ingress::{Ingress, IngressHandle};

mod submit;
pub use submit::{FEE_CAP, Method, Refusal};

mod copy;
pub use copy::{Copy, CopyTask, Item};

mod reads;
pub use reads::{FORWARDED_READS, MAX_READS, RawParams, SYNC_REFUSAL};

mod server;
pub use server::{
    ENVELOPE_BYTES, MAX_CONNECTIONS, MAX_PREDICATE_JSON_BYTES, MAX_REQUEST_BYTES, Server,
};

mod events;
pub use events::IngressEvents;

mod metrics;
pub use metrics::IngressMetrics;
