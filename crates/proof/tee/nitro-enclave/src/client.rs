//! Host side of the Enclave link.

use std::{future::Future, sync::Arc, time::Duration};

use alloy_primitives::Address;
use alloy_signer::utils::public_key_to_address;
use base_proof_preimage::PreimageKey;
use base_proof_primitives::ProofResult;
use k256::ecdsa::VerifyingKey;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, duplex, split},
    time::timeout,
};
#[cfg(target_os = "linux")]
use tokio_vsock::{VsockAddr, VsockStream};
use tracing::{info, warn};

use crate::{
    EnclaveFailure, EnclaveHandler, EnclaveRequest, EnclaveResponse, EnclaveStats, Frame, Server,
    TransportError,
};

/// Errors returned by [`EnclaveClient`].
#[derive(Debug, Error)]
pub enum EnclaveLinkError {
    /// Opening the vsock connection timed out.
    #[error("connect timed out")]
    ConnectTimeout,
    /// Opening the vsock connection failed.
    #[error("connect failed: {0}")]
    ConnectFailed(std::io::Error),
    /// The enclave did not answer within the operation's deadline.
    #[error("{operation} timed out")]
    Timeout {
        /// The operation that timed out.
        operation: &'static str,
    },
    /// Writing the request or reading the response frame failed.
    #[error("frame error: {0}")]
    Frame(#[from] TransportError),
    /// The enclave answered with a response for a different operation.
    #[error("unexpected response for {expected}")]
    UnexpectedResponse {
        /// The operation that was sent.
        expected: &'static str,
    },
    /// The enclave returned a malformed signer public key.
    #[error("invalid signer public key: expected 65-byte uncompressed SEC1 key")]
    InvalidSignerKey,
    /// The enclave refused or failed the request.
    #[error("enclave rejected request: {0}")]
    Enclave(#[from] EnclaveFailure),
}

/// Pre-encoded [`EnclaveRequest::Prove`] frame payload.
///
/// Encodes the witness preimages once so multi-enclave fallback can retry another enclave without
/// rebuilding the witness or holding both the raw `Vec<(PreimageKey, Vec<u8>)>` and serialized
/// bytes in memory during upload.
#[derive(Debug)]
pub struct EncodedProveRequest {
    payload: Vec<u8>,
    preimage_count: usize,
    total_value_bytes: usize,
}

impl EncodedProveRequest {
    /// Validate and bincode-encode `preimages` into a reusable prove frame payload.
    pub fn encode(preimages: Vec<(PreimageKey, Vec<u8>)>) -> Result<Self, EnclaveLinkError> {
        let preimage_count = preimages.len();
        let total_value_bytes = preimages.iter().map(|(_, value)| value.len()).sum();
        let request = EnclaveRequest::Prove(preimages);
        request.validate()?;
        let payload = Frame::encode(&request)?;
        Ok(Self { payload, preimage_count, total_value_bytes })
    }

    /// Returns the number of preimages encoded in this request.
    #[must_use]
    pub const fn preimage_count(&self) -> usize {
        self.preimage_count
    }

    /// Returns the sum of preimage value byte lengths before frame encoding.
    #[must_use]
    pub const fn total_value_bytes(&self) -> usize {
        self.total_value_bytes
    }

    /// Returns the bincode-encoded frame payload length in bytes.
    #[must_use]
    pub const fn encoded_bytes(&self) -> usize {
        self.payload.len()
    }
}

/// Controls whether [`EnclaveClient::prove_encoded`] retains the encoded payload for fallback on
/// [`EnclaveFailure::Busy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadRetention {
    /// Drop the encoded payload as soon as writing finishes or fails, before waiting for the
    /// response. Use on single-enclave hosts or the final fallback attempt.
    DropAfterWrite,
    /// Retain the encoded payload for fallback on mid-upload rejections, `BrokenPipe` rejection
    /// recovery, and post-write rejections when the payload is at most
    /// [`EnclaveClient::RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES`]. Larger payloads are dropped once
    /// upload finishes so multi-GiB witnesses are not held across proving.
    RetainForFallback,
}

/// Outcome of [`EnclaveClient::prove_encoded`] and [`EnclaveClient::exchange_prove_encoded`].
#[derive(Debug)]
pub enum ProveEncodedOutcome {
    /// The enclave produced a proof.
    Proved(Box<ProofResult>),
    /// The enclave rejected the request as [`EnclaveFailure::Busy`]. Carries the encoded request
    /// back when it was retained for fallback under [`PayloadRetention::RetainForFallback`].
    Busy(Option<EncodedProveRequest>),
}

/// Where an [`EnclaveClient`] reaches its enclave.
#[derive(Debug, Clone)]
pub enum EnclaveConnector {
    /// A Nitro Enclave reached over vsock.
    #[cfg(target_os = "linux")]
    Vsock {
        /// Enclave context id.
        cid: u32,
        /// Enclave vsock port.
        port: u32,
    },
    /// An enclave [`Server`] in this process, reached over an in-memory stream.
    InProcess(Arc<Server>),
}

/// Client for one enclave over the Enclave link.
///
/// Every request opens a fresh connection, so in-process mode exercises the same
/// framing, checks, and error mapping as vsock.
#[derive(Debug, Clone)]
pub struct EnclaveClient {
    connector: EnclaveConnector,
}

impl EnclaveClient {
    /// Deadline for opening a vsock connection.
    pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

    /// Deadline for a signer key or attestation response. Proving has no response
    /// deadline; callers bound it through cancellation.
    pub const SIGNER_TIMEOUT: Duration = Duration::from_secs(10);

    /// Deadline for an enclave stats response.
    pub const STATS_TIMEOUT: Duration = Duration::from_secs(5);

    /// Maximum encoded prove payload retained after a completed frame write under
    /// [`PayloadRetention::RetainForFallback`].
    ///
    /// Sized above typical kernel vsock buffers so medium payloads whose write completes before
    /// `Busy` arrives can still fall back, while multi-GiB witnesses are freed immediately after
    /// upload finishes.
    pub const RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES: usize = 32 * 1024 * 1024;

    /// In-memory stream buffer; larger than one throttled frame write.
    const IN_PROCESS_BUFFER_BYTES: usize = 64 * 1024;

    /// Deadline for reading a typed rejection frame after a write fails with an I/O error.
    const REJECTION_READ_TIMEOUT: Duration = Duration::from_secs(1);

    /// Create a client for a Nitro Enclave at the given vsock endpoint.
    #[cfg(target_os = "linux")]
    pub const fn vsock(cid: u32, port: u32) -> Self {
        Self { connector: EnclaveConnector::Vsock { cid, port } }
    }

    /// Create a client for an enclave server running in this process.
    pub const fn in_process(server: Arc<Server>) -> Self {
        Self { connector: EnclaveConnector::InProcess(server) }
    }

    /// Returns the configured vsock CID, or `None` for an in-process enclave.
    #[must_use]
    pub const fn vsock_cid(&self) -> Option<u32> {
        match &self.connector {
            #[cfg(target_os = "linux")]
            EnclaveConnector::Vsock { cid, .. } => Some(*cid),
            EnclaveConnector::InProcess(_) => None,
        }
    }

    /// Send witness preimages to the enclave and return the signed proof.
    ///
    /// Dropping the future stops the in-process handler at its next await point.
    pub async fn prove(
        &self,
        preimages: Vec<(PreimageKey, Vec<u8>)>,
    ) -> Result<ProofResult, EnclaveLinkError> {
        let encoded = EncodedProveRequest::encode(preimages)?;
        match self.prove_encoded(encoded, PayloadRetention::DropAfterWrite).await? {
            ProveEncodedOutcome::Proved(result) => Ok(*result),
            ProveEncodedOutcome::Busy(_) => Err(EnclaveLinkError::Enclave(EnclaveFailure::Busy)),
        }
    }

    /// Send a pre-encoded prove request to the enclave, returning [`ProveEncodedOutcome::Busy`] on
    /// [`EnclaveFailure::Busy`] with the payload preserved according to `retention`.
    ///
    /// Dropping the future stops the in-process handler at its next await point.
    pub async fn prove_encoded(
        &self,
        request: EncodedProveRequest,
        retention: PayloadRetention,
    ) -> Result<ProveEncodedOutcome, EnclaveLinkError> {
        let (cid, port) = match &self.connector {
            #[cfg(target_os = "linux")]
            EnclaveConnector::Vsock { cid, port } => (Some(*cid), Some(*port)),
            EnclaveConnector::InProcess(_) => (None::<u32>, None::<u32>),
        };
        info!(
            preimage_count = request.preimage_count(),
            cid,
            port,
            in_process = matches!(self.connector, EnclaveConnector::InProcess(_)),
            total_value_bytes = request.total_value_bytes(),
            encoded_bytes = request.encoded_bytes(),
            "sending prove request to enclave"
        );
        match &self.connector {
            #[cfg(target_os = "linux")]
            EnclaveConnector::Vsock { cid, port } => {
                let stream = Self::connect_vsock(*cid, *port).await?;
                Self::exchange_prove_encoded(stream, request, retention).await
            }
            EnclaveConnector::InProcess(server) => {
                Self::run_in_process(server, |stream| {
                    Self::exchange_prove_encoded(stream, request, retention)
                })
                .await
            }
        }
    }

    /// Return the 65-byte uncompressed ECDSA public key of the enclave signer.
    pub async fn signer_public_key(&self) -> Result<Vec<u8>, EnclaveLinkError> {
        match self.call(EnclaveRequest::SignerPublicKey, Some(Self::SIGNER_TIMEOUT)).await? {
            EnclaveResponse::SignerPublicKey(key) if key.len() == 65 && key[0] == 0x04 => Ok(key),
            EnclaveResponse::SignerPublicKey(_) => Err(EnclaveLinkError::InvalidSignerKey),
            _ => Err(EnclaveLinkError::UnexpectedResponse { expected: "signer_public_key" }),
        }
    }

    /// Return the Ethereum address of the enclave signer.
    pub async fn signer_address(&self) -> Result<Address, EnclaveLinkError> {
        let key = self.signer_public_key().await?;
        let key =
            VerifyingKey::from_sec1_bytes(&key).map_err(|_| EnclaveLinkError::InvalidSignerKey)?;
        Ok(public_key_to_address(&key))
    }

    /// Return the raw Nitro attestation document (`COSE_Sign1` bytes) for the enclave signer.
    pub async fn signer_attestation(
        &self,
        user_data: Option<Vec<u8>>,
        nonce: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, EnclaveLinkError> {
        let request = EnclaveRequest::SignerAttestation { user_data, nonce };
        match self.call(request, Some(Self::SIGNER_TIMEOUT)).await? {
            EnclaveResponse::SignerAttestation(doc) => Ok(doc),
            _ => Err(EnclaveLinkError::UnexpectedResponse { expected: "signer_attestation" }),
        }
    }

    /// Return enclave memory usage and prove-job counters.
    pub async fn stats(&self) -> Result<EnclaveStats, EnclaveLinkError> {
        match self.call(EnclaveRequest::Stats, Some(Self::STATS_TIMEOUT)).await? {
            EnclaveResponse::Stats(stats) => Ok(stats),
            _ => Err(EnclaveLinkError::UnexpectedResponse { expected: "stats" }),
        }
    }

    /// Sends one request over `stream` and returns the enclave's answer.
    ///
    /// Rejects requests that break enclave limits before sending, polls response reads
    /// concurrently with request writes so early enclave rejections cancel large uploads, and maps
    /// both typed and legacy untyped enclave failures to [`EnclaveLinkError::Enclave`]. Drops the
    /// request after writing, before waiting for the response.
    pub async fn exchange(
        stream: impl AsyncRead + AsyncWrite + Unpin,
        request: EnclaveRequest,
        response_timeout: Option<Duration>,
    ) -> Result<EnclaveResponse, EnclaveLinkError> {
        request.validate()?;
        let operation = request.operation();
        let is_prove = matches!(request, EnclaveRequest::Prove(_));
        let payload = Frame::encode(&request)?;
        drop(request);
        let (response, _) =
            Self::exchange_raw(stream, payload, operation, response_timeout, None).await?;
        Self::decode_response(response, is_prove)
    }

    /// Sends one pre-encoded prove request over `stream`, returning [`ProveEncodedOutcome::Busy`]
    /// on [`EnclaveFailure::Busy`] with the payload retained according to `retention`.
    pub async fn exchange_prove_encoded(
        stream: impl AsyncRead + AsyncWrite + Unpin,
        request: EncodedProveRequest,
        retention: PayloadRetention,
    ) -> Result<ProveEncodedOutcome, EnclaveLinkError> {
        let EncodedProveRequest { payload, preimage_count, total_value_bytes } = request;
        let retain_after_write_max_bytes = match retention {
            PayloadRetention::DropAfterWrite => None,
            PayloadRetention::RetainForFallback => Some(Self::RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES),
        };
        let (response, retained_payload) =
            Self::exchange_raw(stream, payload, "prove", None, retain_after_write_max_bytes)
                .await?;
        match response {
            EnclaveResponse::Prove(result) => Ok(ProveEncodedOutcome::Proved(result)),
            EnclaveResponse::Failure(EnclaveFailure::Busy) => {
                let retained = retained_payload.map(|payload| EncodedProveRequest {
                    payload,
                    preimage_count,
                    total_value_bytes,
                });
                Ok(ProveEncodedOutcome::Busy(retained))
            }
            other => {
                Self::decode_response(other, true)?;
                Err(EnclaveLinkError::UnexpectedResponse { expected: "prove" })
            }
        }
    }

    async fn exchange_raw<P: AsRef<[u8]>>(
        stream: impl AsyncRead + AsyncWrite + Unpin,
        payload: P,
        operation: &'static str,
        response_timeout: Option<Duration>,
        retain_after_write_max_bytes: Option<usize>,
    ) -> Result<(EnclaveResponse, Option<P>), EnclaveLinkError> {
        let (mut reader, mut writer) = split(stream);
        let read_fut = Frame::read::<EnclaveResponse>(&mut reader);
        tokio::pin!(read_fut);

        let early_response = {
            let write_fut = Frame::write_encoded(&mut writer, payload.as_ref());
            tokio::pin!(write_fut);
            tokio::select! {
                biased;
                read_result = &mut read_fut => Ok(Some(read_result)),
                write_result = &mut write_fut => match write_result {
                    Ok(()) => Ok(None),
                    Err(write_err @ TransportError::Io(_)) => Err(write_err),
                    Err(write_err) => Ok(Some(Err(write_err))),
                },
            }
        };

        match early_response {
            Ok(Some(result)) => {
                let retained_payload = retain_after_write_max_bytes.is_some().then_some(payload);
                Ok((result?, retained_payload))
            }
            Err(write_err) => {
                let retained_payload = retain_after_write_max_bytes.is_some().then_some(payload);
                let limit = response_timeout
                    .map_or(Self::REJECTION_READ_TIMEOUT, |d| d.min(Self::REJECTION_READ_TIMEOUT));
                match timeout(limit, &mut read_fut).await {
                    Ok(Ok(
                        response @ (EnclaveResponse::Failure(_) | EnclaveResponse::Error(_)),
                    )) => Ok((response, retained_payload)),
                    Ok(Err(codec_err @ TransportError::Codec(_))) => Err(codec_err.into()),
                    _ => Err(write_err.into()),
                }
            }
            Ok(None) => {
                let retained_payload = match retain_after_write_max_bytes {
                    Some(cap) if payload.as_ref().len() <= cap => Some(payload),
                    _ => {
                        drop(payload);
                        None
                    }
                };
                let response = match response_timeout {
                    Some(limit) => timeout(limit, read_fut)
                        .await
                        .map_err(|_| EnclaveLinkError::Timeout { operation })??,
                    None => read_fut.await?,
                };
                Ok((response, retained_payload))
            }
        }
    }

    fn decode_response(
        response: EnclaveResponse,
        is_prove: bool,
    ) -> Result<EnclaveResponse, EnclaveLinkError> {
        match response {
            EnclaveResponse::Failure(failure) => Err(failure.into()),
            EnclaveResponse::Error(message) => Err(if is_prove {
                EnclaveFailure::Proof(message)
            } else {
                EnclaveFailure::Attestation(message)
            }
            .into()),
            response => Ok(response),
        }
    }

    #[cfg(target_os = "linux")]
    async fn connect_vsock(cid: u32, port: u32) -> Result<VsockStream, EnclaveLinkError> {
        timeout(Self::CONNECT_TIMEOUT, VsockStream::connect(VsockAddr::new(cid, port)))
            .await
            .map_err(|_| EnclaveLinkError::ConnectTimeout)?
            .map_err(EnclaveLinkError::ConnectFailed)
    }

    async fn run_in_process<T, Fut>(
        server: &Arc<Server>,
        exchange: impl FnOnce(DuplexStream) -> Fut,
    ) -> Result<T, EnclaveLinkError>
    where
        Fut: Future<Output = Result<T, EnclaveLinkError>>,
    {
        let (stream, enclave_end) = duplex(Self::IN_PROCESS_BUFFER_BYTES);
        let handler = EnclaveHandler::new(Arc::clone(server));
        let exchange = exchange(stream);
        tokio::pin!(exchange);
        tokio::select! {
            result = &mut exchange => result,
            result = handler.serve(enclave_end) => {
                if let Err(error) = result {
                    warn!(error = %error, "in-process enclave connection failed");
                }
                exchange.await
            }
        }
    }

    async fn call(
        &self,
        request: EnclaveRequest,
        response_timeout: Option<Duration>,
    ) -> Result<EnclaveResponse, EnclaveLinkError> {
        request.validate()?;
        match &self.connector {
            #[cfg(target_os = "linux")]
            EnclaveConnector::Vsock { cid, port } => {
                let stream = Self::connect_vsock(*cid, *port).await?;
                Self::exchange(stream, request, response_timeout).await
            }
            EnclaveConnector::InProcess(server) => {
                Self::run_in_process(server, |stream| {
                    Self::exchange(stream, request, response_timeout)
                })
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, poll_fn},
        io::{self, Write},
        pin::Pin,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll},
    };

    use base_proof_preimage::PreimageKeyType;
    use tokio::{
        io::{AsyncReadExt, ReadBuf, duplex},
        net::{TcpListener, TcpStream},
        time::Instant,
    };

    use super::*;

    #[derive(Debug, Clone)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn prove_log_identifies_enclave() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(Arc::clone(&output));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        #[cfg(target_os = "linux")]
        let client = EnclaveClient::vsock(16, 9000);
        #[cfg(not(target_os = "linux"))]
        let client = client();

        tracing::subscriber::with_default(subscriber, || {
            let mut prove = Box::pin(client.prove(Vec::new()));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            let _ = prove.as_mut().poll(&mut context);
        });

        let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let log =
            log.lines().find(|line| line.contains("sending prove request to enclave")).unwrap();
        #[cfg(target_os = "linux")]
        {
            assert!(log.contains("cid=16"), "{log}");
            assert!(log.contains("port=9000"), "{log}");
        }
        #[cfg(not(target_os = "linux"))]
        assert!(log.contains("in_process=true"), "{log}");
        assert!(log.contains("preimage_count=0"), "{log}");
        assert!(log.contains("total_value_bytes=0"), "{log}");
    }

    fn client() -> EnclaveClient {
        EnclaveClient::in_process(Arc::new(Server::new_local().unwrap()))
    }

    #[tokio::test]
    async fn in_process_signer_address_matches_server() {
        let server = Arc::new(Server::new_local().unwrap());
        let client = EnclaveClient::in_process(Arc::clone(&server));
        assert_eq!(client.signer_address().await.unwrap(), server.signer_address());
    }

    #[tokio::test]
    async fn in_process_stats_tracks_prove_lifecycle() {
        let server = Arc::new(Server::new_local().unwrap());
        let client = EnclaveClient::in_process(Arc::clone(&server));
        assert_eq!(client.vsock_cid(), None);

        let before = client.stats().await.unwrap();
        assert_eq!(before.active_connections, 1);
        assert_eq!(before.prove_jobs_started, 0);
        assert_eq!(before.prove_jobs_finished, 0);

        let _ = client.prove(Vec::new()).await;
        let after = client.stats().await.unwrap();
        assert_eq!(after.active_connections, 1);
        assert_eq!(after.prove_jobs_started, 1);
        assert_eq!(after.prove_jobs_finished, 1);
        assert_eq!(after.in_flight_proves(), 0);
    }

    #[tokio::test]
    async fn empty_witness_is_a_proof_rejection() {
        let err = client().prove(Vec::new()).await.unwrap_err();
        assert!(matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Proof(_))), "{err:?}");
    }

    #[tokio::test]
    async fn dropping_prove_stops_in_process_handler() {
        let server = Arc::new(Server::new_local().unwrap());
        let weak_server = Arc::downgrade(&server);
        let client = EnclaveClient::in_process(Arc::clone(&server));
        let key = PreimageKey::new([1; 32], PreimageKeyType::Local);
        drop(server);
        let mut prove = Box::pin(async move {
            client.prove(vec![(key, vec![0; 2 * EnclaveClient::IN_PROCESS_BUFFER_BYTES])]).await
        });

        let state = poll_fn(|cx| Poll::Ready(prove.as_mut().poll(cx))).await;
        assert!(state.is_pending(), "request must still be in flight");
        assert!(weak_server.upgrade().is_some(), "in-flight calls must keep the server alive");
        drop(prove);
        assert!(weak_server.upgrade().is_none(), "cancelled calls must release the server");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn invalid_attestation_is_rejected_before_connecting_to_unreachable_enclave() {
        let client = EnclaveClient::vsock(u32::MAX, u32::MAX);
        for (user_data, nonce) in [
            (Some(vec![0; EnclaveRequest::MAX_USER_DATA_BYTES + 1]), None),
            (None, Some(vec![0; EnclaveRequest::MAX_NONCE_BYTES + 1])),
        ] {
            let err = client.signer_attestation(user_data, nonce).await.unwrap_err();
            assert!(
                matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::InvalidRequest(_))),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn oversized_nonce_is_rejected_before_sending() {
        let (host, mut peer) = duplex(64 * 1024);
        let request = EnclaveRequest::SignerAttestation {
            user_data: None,
            nonce: Some(vec![0; EnclaveRequest::MAX_NONCE_BYTES + 1]),
        };
        let err = EnclaveClient::exchange(host, request, Some(Duration::from_millis(10)))
            .await
            .unwrap_err();
        assert!(
            matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::InvalidRequest(_))),
            "{err:?}"
        );
        assert_eq!(
            peer.read(&mut [0; 1]).await.unwrap(),
            0,
            "invalid requests must not write a frame"
        );
    }

    #[tokio::test]
    async fn peer_closing_mid_exchange_is_a_frame_error() {
        let (host, mut enclave) = duplex(64 * 1024);
        let peer = tokio::spawn(async move {
            let _: EnclaveRequest = Frame::read(&mut enclave).await.unwrap();
        });
        let err =
            EnclaveClient::exchange(host, EnclaveRequest::SignerPublicKey, None).await.unwrap_err();
        peer.await.unwrap();
        assert!(matches!(err, EnclaveLinkError::Frame(_)), "{err:?}");
    }

    #[tokio::test]
    async fn legacy_error_reply_is_a_proof_rejection() {
        let (host, mut enclave) = duplex(64 * 1024);
        let peer = tokio::spawn(async move {
            let _: EnclaveRequest = Frame::read(&mut enclave).await.unwrap();
            Frame::write(&mut enclave, &EnclaveResponse::Error("boom".into())).await.unwrap();
        });
        let err = EnclaveClient::exchange(host, EnclaveRequest::Prove(Vec::new()), None)
            .await
            .unwrap_err();
        peer.await.unwrap();
        assert!(
            matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Proof(ref m)) if m == "boom")
        );
    }

    struct BrokenWriteStream {
        response_bytes: Vec<u8>,
        read_offset: usize,
        write_failed: bool,
        stall_reads: bool,
    }

    impl BrokenWriteStream {
        fn with_response(response_bytes: Vec<u8>) -> Self {
            Self { response_bytes, read_offset: 0, write_failed: false, stall_reads: false }
        }

        const fn stalled_reads() -> Self {
            Self {
                response_bytes: Vec::new(),
                read_offset: 0,
                write_failed: false,
                stall_reads: true,
            }
        }
    }

    impl AsyncRead for BrokenWriteStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.write_failed || self.stall_reads {
                return Poll::Pending;
            }
            let remaining = &self.response_bytes[self.read_offset..];
            let count = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..count]);
            self.read_offset += count;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for BrokenWriteStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.write_failed = true;
            Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn early_busy_rejection_cancels_upload_mid_stream() {
        const REQUEST_BYTES: usize = 4 * 1024 * 1024;
        // Buffer is larger than one yield window (896 KiB) so the upload only pauses at
        // `Frame::write_throttled`'s periodic yield while the peer stays open and keeps draining.
        let (host, mut enclave) = duplex(2 * 1024 * 1024);
        let peer = tokio::spawn(async move {
            let mut header = [0u8; 8];
            enclave.read_exact(&mut header).await.unwrap();
            Frame::write(&mut enclave, &EnclaveResponse::Failure(EnclaveFailure::Busy))
                .await
                .unwrap();
            let mut drained = header.len();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = enclave.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                drained += n;
            }
            drained
        });
        let key = PreimageKey::new([7; 32], PreimageKeyType::Local);
        let request = EnclaveRequest::Prove(vec![(key, vec![0xAB; REQUEST_BYTES])]);
        let err = EnclaveClient::exchange(host, request, None).await.unwrap_err();
        let drained = peer.await.unwrap();
        assert!(matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Busy)), "{err:?}");
        assert!(
            drained < REQUEST_BYTES,
            "upload should cancel before sending the full frame, drained {drained} of {REQUEST_BYTES} bytes"
        );
    }

    #[tokio::test]
    async fn tcp_early_busy_rejection_cancels_upload_mid_stream() {
        const REQUEST_BYTES: usize = 4 * 1024 * 1024;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut enclave, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 8];
            enclave.read_exact(&mut header).await.unwrap();
            Frame::write(&mut enclave, &EnclaveResponse::Failure(EnclaveFailure::Busy))
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::shutdown(&mut enclave).await.unwrap();
            let mut drained = header.len();
            let mut buf = [0u8; 64 * 1024];
            loop {
                match enclave.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => drained += n,
                }
            }
            drained
        });
        let host = TcpStream::connect(addr).await.unwrap();
        let key = PreimageKey::new([7; 32], PreimageKeyType::Local);
        let request = EnclaveRequest::Prove(vec![(key, vec![0xAB; REQUEST_BYTES])]);
        let err = EnclaveClient::exchange(host, request, None).await.unwrap_err();
        let drained = peer.await.unwrap();
        assert!(matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Busy)), "{err:?}");
        assert!(
            drained < REQUEST_BYTES,
            "TCP upload should cancel before sending the full frame, drained {drained} of {REQUEST_BYTES} bytes"
        );
    }

    #[tokio::test]
    async fn broken_pipe_write_recovers_typed_busy_rejection() {
        let mut wire = Vec::new();
        Frame::write(&mut wire, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        let stream = BrokenWriteStream::with_response(wire);
        let err = EnclaveClient::exchange(stream, EnclaveRequest::Prove(Vec::new()), None)
            .await
            .unwrap_err();
        assert!(matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Busy)), "{err:?}");
    }

    #[tokio::test]
    async fn broken_pipe_write_recovers_legacy_error_rejection() {
        let mut wire = Vec::new();
        Frame::write(&mut wire, &EnclaveResponse::Error("boom".into())).await.unwrap();
        let stream = BrokenWriteStream::with_response(wire);
        let err = EnclaveClient::exchange(stream, EnclaveRequest::Prove(Vec::new()), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Proof(ref m)) if m == "boom"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn broken_pipe_write_ignores_non_rejection_response() {
        let mut wire = Vec::new();
        Frame::write(&mut wire, &EnclaveResponse::SignerPublicKey(vec![0x04; 65])).await.unwrap();
        let stream = BrokenWriteStream::with_response(wire);
        let err = EnclaveClient::exchange(stream, EnclaveRequest::SignerPublicKey, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, EnclaveLinkError::Frame(TransportError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::BrokenPipe),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn broken_pipe_write_surfaces_codec_error() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&4u64.to_be_bytes());
        wire.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        let stream = BrokenWriteStream::with_response(wire);
        let err = EnclaveClient::exchange(stream, EnclaveRequest::Prove(Vec::new()), None)
            .await
            .unwrap_err();
        assert!(matches!(err, EnclaveLinkError::Frame(TransportError::Codec(_))), "{err:?}");
    }

    #[tokio::test]
    async fn broken_pipe_without_rejection_preserves_write_error() {
        let stream = BrokenWriteStream::with_response(Vec::new());
        let err = EnclaveClient::exchange(stream, EnclaveRequest::Prove(Vec::new()), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, EnclaveLinkError::Frame(TransportError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::BrokenPipe),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn broken_pipe_rejection_read_is_bounded_by_timeout() {
        let start = Instant::now();
        let err = EnclaveClient::exchange(
            BrokenWriteStream::stalled_reads(),
            EnclaveRequest::Prove(Vec::new()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), EnclaveClient::REJECTION_READ_TIMEOUT);
        assert!(
            matches!(err, EnclaveLinkError::Frame(TransportError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::BrokenPipe),
            "{err:?}"
        );

        let short_timeout = Duration::from_millis(200);
        let start = Instant::now();
        let err = EnclaveClient::exchange(
            BrokenWriteStream::stalled_reads(),
            EnclaveRequest::SignerPublicKey,
            Some(short_timeout),
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), short_timeout);
        assert!(
            matches!(err, EnclaveLinkError::Frame(TransportError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::BrokenPipe),
            "{err:?}"
        );
    }

    struct TrackedPayload {
        bytes: Vec<u8>,
        dropped: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl AsRef<[u8]> for TrackedPayload {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for TrackedPayload {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
            self.notify.notify_one();
        }
    }

    #[tokio::test]
    async fn exchange_prove_encoded_retains_payload_on_mid_upload_and_broken_pipe_busy() {
        // Mid-upload rejection over TCP retains even a payload larger than the post-write cap.
        // The peer stops reading after the 8-byte frame length header and holds the socket open
        // until the client finishes, so the >32 MiB write cannot complete into kernel buffers and
        // must cancel mid-upload.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key = PreimageKey::new([7; 32], PreimageKeyType::Local);
        let request = EncodedProveRequest::encode(vec![(
            key,
            vec![0xAB; EnclaveClient::RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES + 1],
        )])
        .unwrap();
        let expected_bytes = request.encoded_bytes();
        assert!(expected_bytes > EnclaveClient::RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES);
        let client_done = Arc::new(tokio::sync::Notify::new());
        let client_done_peer = Arc::clone(&client_done);
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 8];
            stream.read_exact(&mut header).await.unwrap();
            Frame::write(&mut stream, &EnclaveResponse::Failure(EnclaveFailure::Busy))
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::shutdown(&mut stream).await.unwrap();
            client_done_peer.notified().await;
        });
        let host = TcpStream::connect(addr).await.unwrap();
        let outcome = EnclaveClient::exchange_prove_encoded(
            host,
            request,
            PayloadRetention::RetainForFallback,
        )
        .await
        .unwrap();
        client_done.notify_one();
        peer.await.unwrap();
        let ProveEncodedOutcome::Busy(Some(retained)) = outcome else {
            panic!("expected Busy with retained payload, got {outcome:?}");
        };
        assert_eq!(retained.encoded_bytes(), expected_bytes);
        assert_eq!(retained.preimage_count(), 1);

        // BrokenPipe write failure that recovers a Busy frame also retains an over-cap payload.
        let mut wire = Vec::new();
        Frame::write(&mut wire, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        let outcome = EnclaveClient::exchange_prove_encoded(
            BrokenWriteStream::with_response(wire),
            retained,
            PayloadRetention::RetainForFallback,
        )
        .await
        .unwrap();
        let ProveEncodedOutcome::Busy(Some(retained)) = outcome else {
            panic!("expected Busy with retained payload after BrokenPipe, got {outcome:?}");
        };
        assert_eq!(retained.encoded_bytes(), expected_bytes);
    }

    #[tokio::test]
    async fn exchange_prove_encoded_post_write_retention_respects_size_cap() {
        // Small payload completes its write and is retained for post-write Busy.
        let key = PreimageKey::new([3; 32], PreimageKeyType::Local);
        let small = EncodedProveRequest::encode(vec![(key, vec![0x11; 1024])]).unwrap();
        let small_bytes = small.encoded_bytes();
        let (host, mut peer) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _: EnclaveRequest = Frame::read(&mut peer).await.unwrap();
            Frame::write(&mut peer, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        });
        let outcome =
            EnclaveClient::exchange_prove_encoded(host, small, PayloadRetention::RetainForFallback)
                .await
                .unwrap();
        server.await.unwrap();
        let ProveEncodedOutcome::Busy(Some(retained)) = outcome else {
            panic!("expected Busy with retained small payload, got {outcome:?}");
        };
        assert_eq!(retained.encoded_bytes(), small_bytes);

        // Payload above the post-write cap is dropped once upload completes.
        let large = EncodedProveRequest::encode(vec![(
            key,
            vec![0x22; EnclaveClient::RETAIN_PAYLOAD_AFTER_WRITE_MAX_BYTES + 1],
        )])
        .unwrap();
        let (host, mut peer) = duplex(256 * 1024);
        let server = tokio::spawn(async move {
            let _: EnclaveRequest = Frame::read(&mut peer).await.unwrap();
            Frame::write(&mut peer, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        });
        let outcome =
            EnclaveClient::exchange_prove_encoded(host, large, PayloadRetention::RetainForFallback)
                .await
                .unwrap();
        server.await.unwrap();
        assert!(matches!(outcome, ProveEncodedOutcome::Busy(None)), "{outcome:?}");
    }

    #[tokio::test]
    async fn exchange_prove_encoded_drops_payload_under_drop_after_write() {
        let mut wire = Vec::new();
        Frame::write(&mut wire, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        let request = EncodedProveRequest::encode(Vec::new()).unwrap();
        let outcome = EnclaveClient::exchange_prove_encoded(
            BrokenWriteStream::with_response(wire),
            request,
            PayloadRetention::DropAfterWrite,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ProveEncodedOutcome::Busy(None)), "{outcome:?}");
    }

    #[tokio::test]
    async fn exchange_raw_drops_payload_before_waiting_for_response_when_not_retained() {
        let payload_bytes = Frame::encode(&EnclaveRequest::Prove(Vec::new())).unwrap();
        let len = payload_bytes.len();

        // Both DropAfterWrite (None) and a cap smaller than payload length must drop the buffer
        // BEFORE the enclave sends its response.
        for cap in [None, Some(len.saturating_sub(1))] {
            let dropped = Arc::new(AtomicBool::new(false));
            let dropped_notify = Arc::new(tokio::sync::Notify::new());
            let tracked = TrackedPayload {
                bytes: payload_bytes.clone(),
                dropped: Arc::clone(&dropped),
                notify: Arc::clone(&dropped_notify),
            };
            let (host, mut peer) = duplex(64 * 1024);
            let read_done = Arc::new(tokio::sync::Notify::new());
            let send_reply = Arc::new(tokio::sync::Notify::new());
            let read_done_server = Arc::clone(&read_done);
            let send_reply_server = Arc::clone(&send_reply);
            let server = tokio::spawn(async move {
                let _: EnclaveRequest = Frame::read(&mut peer).await.unwrap();
                read_done_server.notify_one();
                send_reply_server.notified().await;
                Frame::write(&mut peer, &EnclaveResponse::Failure(EnclaveFailure::Busy))
                    .await
                    .unwrap();
            });
            let client_task = tokio::spawn(async move {
                EnclaveClient::exchange_raw(host, tracked, "prove", None, cap).await
            });
            read_done.notified().await;
            timeout(Duration::from_secs(1), dropped_notify.notified())
                .await
                .expect("payload must be dropped before awaiting response");
            assert!(
                dropped.load(Ordering::SeqCst),
                "payload must be dropped before awaiting response when cap={cap:?}"
            );
            send_reply.notify_one();
            let (response, retained) = client_task.await.unwrap().unwrap();
            server.await.unwrap();
            assert!(matches!(response, EnclaveResponse::Failure(EnclaveFailure::Busy)));
            assert!(retained.is_none());
        }

        // Conversely, when payload length <= cap, it stays alive across read_fut and is returned.
        let dropped = Arc::new(AtomicBool::new(false));
        let tracked = TrackedPayload {
            bytes: payload_bytes,
            dropped: Arc::clone(&dropped),
            notify: Arc::new(tokio::sync::Notify::new()),
        };
        let (host, mut peer) = duplex(64 * 1024);
        let read_done = Arc::new(tokio::sync::Notify::new());
        let send_reply = Arc::new(tokio::sync::Notify::new());
        let read_done_server = Arc::clone(&read_done);
        let send_reply_server = Arc::clone(&send_reply);
        let server = tokio::spawn(async move {
            let _: EnclaveRequest = Frame::read(&mut peer).await.unwrap();
            read_done_server.notify_one();
            send_reply_server.notified().await;
            Frame::write(&mut peer, &EnclaveResponse::Failure(EnclaveFailure::Busy)).await.unwrap();
        });
        let client_task = tokio::spawn(async move {
            EnclaveClient::exchange_raw(host, tracked, "prove", None, Some(len)).await
        });
        read_done.notified().await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !dropped.load(Ordering::SeqCst),
            "payload within cap must remain alive while waiting for Busy response"
        );
        send_reply.notify_one();
        let (response, retained) = client_task.await.unwrap().unwrap();
        server.await.unwrap();
        assert!(matches!(response, EnclaveResponse::Failure(EnclaveFailure::Busy)));
        assert!(retained.is_some());
        drop(retained);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn prove_encoded_in_process_forwards_request_and_maps_enclave_error() {
        let client = client();
        let encoded = EncodedProveRequest::encode(Vec::new()).unwrap();
        let err =
            client.prove_encoded(encoded, PayloadRetention::RetainForFallback).await.unwrap_err();
        assert!(matches!(err, EnclaveLinkError::Enclave(EnclaveFailure::Proof(_))), "{err:?}");
    }
}
