#![doc = include_str!("../README.md")]

mod l1;
pub use l1::{
    L1Block, L1BlockData, L1View, ReadSwitch, SECONDS_PER_SLOT, blob_bytes, encode_tx, parse_hash,
    parse_quantity,
};

mod el;
pub use el::{ElEvent, L2Block, MockEl};

mod server;
pub use server::{ACTIVITY_PATH, Activity, RpcError, RpcHandler, Server};

mod scenario;
pub use scenario::{KnownL2Block, Scenario, Step};

mod generator;
pub use generator::{Generator, Profile};

mod runner;
pub use runner::{
    AdapterProcess, AdapterSpec, CASE_DEADLINE, CASE_DEADLINE_ERROR, Divergence, OpRecord,
    PreparedCase, compare, flatten, run_case,
};

mod mainnet;
pub use mainnet::{MAINNET_BEACON_GENESIS, MainnetFetcher};
