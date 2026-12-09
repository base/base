//! A TCP relay to a local port that a test can cut, as a network partition would. Not part of
//! `common`, which every mempool test includes, as only the multi-copy tests cut links.

use core::net::Ipv4Addr;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::watch,
};
use url::Url;

/// A TCP relay to a local port that the test can cut: while cut, it closes every connection and
/// refuses new ones, as a network partition would.
pub(crate) struct Relay {
    pub(crate) url: Url,
    pub(crate) cut: watch::Sender<bool>,
}

impl Relay {
    pub(crate) async fn start(upstream: u16) -> eyre::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port()).parse()?;
        let (cut, watch) = watch::channel(false);
        tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                if *watch.borrow() {
                    continue;
                }
                let Ok(outbound) = TcpStream::connect((Ipv4Addr::LOCALHOST, upstream)).await else {
                    continue;
                };
                let (inbound_read, inbound_write) = inbound.into_split();
                let (outbound_read, outbound_write) = outbound.into_split();
                tokio::spawn(Self::pipe(inbound_read, outbound_write, watch.clone()));
                tokio::spawn(Self::pipe(outbound_read, inbound_write, watch.clone()));
            }
        });
        Ok(Self { url, cut })
    }

    /// Returns once the relay is cut.
    async fn cut_off(cut: &mut watch::Receiver<bool>) {
        let _ = cut.wait_for(|cut| *cut).await;
    }

    /// Copies `from` to `to` until either closes or the relay is cut.
    async fn pipe(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, mut cut: watch::Receiver<bool>) {
        let mut buf = vec![0; 64 * 1024];
        loop {
            tokio::select! {
                () = Self::cut_off(&mut cut) => return,
                read = from.read(&mut buf) => match read {
                    Ok(0) | Err(_) => return,
                    Ok(len) => if to.write_all(&buf[..len]).await.is_err() {
                        return;
                    },
                },
            }
        }
    }
}
