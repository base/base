#![doc = include_str!("../README.md")]

mod client;
pub use client::{BaseEngineApiClient, BaseEthConfigApiClient, MinerApiExtClient};

mod ipc;
pub use ipc::{IpcClient, IpcReceiver, IpcSender};
