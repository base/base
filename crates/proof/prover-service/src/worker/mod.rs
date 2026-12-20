//! Background workers that maintain the worker queue, retention, and queue health gauges.

mod status_poller;
pub use status_poller::{StatusPoller, WorkerQueueConfig};
