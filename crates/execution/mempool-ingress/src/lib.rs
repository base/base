#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod config;
pub use config::{IngressConfig, Limits};

mod ingress;
pub use ingress::{Ingress, IngressHandle};

mod submit;
pub use submit::{Method, Verdict};

mod replica;
pub use replica::{Item, Replica, ReplicaTask};

mod reads;
pub use reads::{FORWARDED_READS, MAX_READS, RawParams, SYNC_REFUSAL};

mod server;
pub use server::{
    ENVELOPE_BYTES, MAX_CONNECTIONS, MAX_PREDICATE_JSON_BYTES, MAX_REQUEST_BYTES, Server,
};

mod journal;
pub use journal::IngressJournal;

mod metrics;
pub use metrics::IngressMetrics;
