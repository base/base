use std::{io, time::Duration};

use futures::StreamExt;
use interprocess::local_socket::{GenericFilePath, tokio::prelude::*};
use jsonrpsee::{
    async_client::{Client, ClientBuilder},
    core::client::{ReceivedMessage, TransportReceiverT, TransportSenderT},
};
use reth_ipc::stream_codec::StreamCodec;
use tokio::io::AsyncWriteExt;
use tokio_util::codec::FramedRead;

/// JSON-RPC client transport for a local execution node's IPC endpoint.
#[derive(Debug)]
pub struct IpcClient;

impl IpcClient {
    /// Connects to a filesystem socket and starts the JSON-RPC client.
    pub async fn connect(path: &str) -> io::Result<Client> {
        let socket = LocalSocketStream::connect(path.to_fs_name::<GenericFilePath>()?).await?;
        let (read, write) = tokio::io::split(socket);
        let receiver = IpcReceiver(FramedRead::new(read, StreamCodec::stream_incoming()));
        Ok(ClientBuilder::default()
            .request_timeout(Duration::from_secs(60))
            .build_with_tokio(IpcSender(write), receiver))
    }
}

/// Writes complete JSON-RPC messages to the IPC socket.
#[derive(Debug)]
pub struct IpcSender(tokio::io::WriteHalf<LocalSocketStream>);

impl TransportSenderT for IpcSender {
    type Error = io::Error;

    async fn send(&mut self, msg: String) -> io::Result<()> {
        self.0.write_all(msg.as_bytes()).await
    }
}

/// Reassembles JSON-RPC responses using Reth's streaming IPC codec.
#[derive(Debug)]
pub struct IpcReceiver(FramedRead<tokio::io::ReadHalf<LocalSocketStream>, StreamCodec>);

impl TransportReceiverT for IpcReceiver {
    type Error = io::Error;

    async fn receive(&mut self) -> io::Result<ReceivedMessage> {
        let message = self.0.next().await.ok_or(io::ErrorKind::UnexpectedEof)??;
        Ok(ReceivedMessage::Text(message))
    }
}
