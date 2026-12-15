//! Signer CLI Flags for consensus clients.
//!
//! This module defines argument types for configuring block signing,
//! supporting both local private keys and remote signers.

use std::{path::PathBuf, str::FromStr};

use alloy_primitives::{Address, B256};
use alloy_signer::{Signer, k256::ecdsa};
use alloy_signer_local::PrivateKeySigner;
use base_consensus_sources::{BlockSigner, ClientCert, RemoteSigner};
use clap::Parser;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use url::Url;

/// Signer CLI Flags
#[derive(Debug, Clone, Parser, Default, PartialEq, Eq)]
pub struct SignerArgs {
    /// An optional flag to specify a local private key for the sequencer to sign unsafe blocks.
    #[arg(
        long = "p2p.sequencer.key",
        env = "BASE_NODE_P2P_SEQUENCER_KEY",
        conflicts_with = "endpoint"
    )]
    pub sequencer_key: Option<B256>,
    /// Path to an existing file containing the hex-encoded sequencer private key.
    /// This is mutually exclusive with `p2p.sequencer.key`.
    #[arg(
        long = "p2p.sequencer.key.path",
        env = "BASE_NODE_P2P_SEQUENCER_KEY_PATH",
        conflicts_with = "sequencer_key"
    )]
    pub sequencer_key_path: Option<PathBuf>,
    /// The URL of the remote signer endpoint. If not provided, remote signer will be disabled.
    /// This is mutually exclusive with `p2p.sequencer.key`.
    /// This is required if any of the other signer flags are provided.
    #[arg(
        long = "p2p.signer.endpoint",
        env = "BASE_NODE_P2P_SIGNER_ENDPOINT",
        requires = "address"
    )]
    pub endpoint: Option<Url>,
    /// The address to sign transactions for. Required if `signer.endpoint` is provided.
    #[arg(
        long = "p2p.signer.address",
        env = "BASE_NODE_P2P_SIGNER_ADDRESS",
        requires = "endpoint"
    )]
    pub address: Option<Address>,
    /// Headers to pass to the remote signer. Format `key=value`. Value can contain any character
    /// allowed in a HTTP header. When using env vars, split with commas. When using flags one
    /// key value pair per flag.
    #[arg(long = "p2p.signer.header", env = "BASE_NODE_P2P_SIGNER_HEADER", requires = "endpoint")]
    pub header: Vec<String>,
    /// An optional path to CA certificates to be used for the remote signer.
    #[arg(long = "p2p.signer.tls.ca", env = "BASE_NODE_P2P_SIGNER_TLS_CA", requires = "endpoint")]
    pub ca_cert: Option<PathBuf>,
    /// An optional path to the client certificate for the remote signer. If specified,
    /// `signer.tls.key` must also be specified.
    #[arg(
        long = "p2p.signer.tls.cert",
        env = "BASE_NODE_P2P_SIGNER_TLS_CERT",
        requires = "key",
        requires = "endpoint"
    )]
    pub cert: Option<PathBuf>,
    /// An optional path to the client key for the remote signer. If specified,
    /// `signer.tls.cert` must also be specified.
    #[arg(
        long = "p2p.signer.tls.key",
        env = "BASE_NODE_P2P_SIGNER_TLS_KEY",
        requires = "cert",
        requires = "endpoint"
    )]
    pub key: Option<PathBuf>,
}

/// Errors that can occur when parsing the signer arguments.
#[derive(Debug, thiserror::Error)]
pub enum SignerArgsParseError {
    /// The local sequencer key and remote signer cannot be specified at the same time.
    #[error("local sequencer key and remote signer cannot be specified at the same time")]
    LocalAndRemoteSigner,
    /// Both sequencer key and sequencer key path cannot be specified at the same time.
    #[error(
        "sequencer key and sequencer key path cannot both be specified, use either --p2p.sequencer.key or --p2p.sequencer.key.path"
    )]
    ConflictingSequencerKeyInputs,
    /// The sequencer key is invalid.
    #[error("sequencer key is invalid")]
    SequencerKeyInvalid(#[from] ecdsa::Error),
    /// The configured sequencer key file could not be read.
    #[error("failed to read sequencer key file {}: {source}", path.display())]
    SequencerKeyFileRead {
        /// Configured key path.
        path: PathBuf,
        /// Underlying filesystem error.
        source: std::io::Error,
    },
    /// The file does not contain a hex-encoded 32-byte key.
    #[error("expected a hex-encoded 32-byte sequencer key in {}", path.display())]
    SequencerKeyFileDecode {
        /// Configured key path.
        path: PathBuf,
        /// Hex decoding error.
        source: alloy_primitives::hex::FromHexError,
    },
    /// The address is required if `signer.endpoint` is provided.
    #[error("address is required when `signer.endpoint` is provided")]
    AddressRequired,
    /// The header is invalid.
    #[error("header is invalid")]
    InvalidHeader,
    /// The private key field is required if `signer.tls.cert` is provided.
    #[error("private key field is required when `signer.tls.cert` is provided")]
    KeyRequired,
    /// The header name is invalid.
    #[error("header name is invalid")]
    InvalidHeaderName(#[from] reqwest::header::InvalidHeaderName),
    /// The header value is invalid.
    #[error("header value is invalid")]
    InvalidHeaderValue(#[from] reqwest::header::InvalidHeaderValue),
}

impl SignerArgs {
    /// Creates a [`BlockSigner`] from the [`SignerArgs`].
    ///
    /// The `l2_chain_id` is used to set the chain ID on the signer.
    pub fn config(self, l2_chain_id: u64) -> Result<Option<BlockSigner>, SignerArgsParseError> {
        // First, resolve the sequencer key from either raw input or file
        let sequencer_key = self.resolve_sequencer_key()?;

        // The sequencer signer obtained from the CLI arguments.
        match (sequencer_key, self.config_remote()?) {
            (Some(_), Some(_)) => Err(SignerArgsParseError::LocalAndRemoteSigner),
            (Some(key), None) => Ok(Some(
                PrivateKeySigner::from_bytes(&key)?.with_chain_id(Some(l2_chain_id)).into(),
            )),
            (None, Some(signer)) => Ok(Some(signer.into())),
            (None, None) => Ok(None),
        }
    }

    /// Resolves the sequencer key from either the raw key or the key file.
    fn resolve_sequencer_key(&self) -> Result<Option<B256>, SignerArgsParseError> {
        match (self.sequencer_key, &self.sequencer_key_path) {
            (Some(key), None) => Ok(Some(key)),
            (None, Some(path)) => {
                // Unlike a P2P identity, a replacement signing key would be rejected by peers.
                let contents = std::fs::read_to_string(path).map_err(|source| {
                    SignerArgsParseError::SequencerKeyFileRead { path: path.clone(), source }
                })?;
                let key = B256::from_str(contents.trim()).map_err(|source| {
                    SignerArgsParseError::SequencerKeyFileDecode { path: path.clone(), source }
                })?;
                Ok(Some(key))
            }
            (Some(_), Some(_)) => Err(SignerArgsParseError::ConflictingSequencerKeyInputs),
            (None, None) => Ok(None),
        }
    }

    /// Creates a [`RemoteSigner`] from the [`SignerArgs`].
    fn config_remote(self) -> Result<Option<RemoteSigner>, SignerArgsParseError> {
        let Some(endpoint) = self.endpoint else {
            return Ok(None);
        };

        let Some(address) = self.address else {
            return Err(SignerArgsParseError::AddressRequired);
        };

        let headers = self
            .header
            .iter()
            .map(|h| {
                let (key, value) = h.split_once('=').ok_or(SignerArgsParseError::InvalidHeader)?;
                Ok((HeaderName::from_str(key)?, HeaderValue::from_str(value)?))
            })
            .collect::<Result<HeaderMap, SignerArgsParseError>>()?;

        let client_cert = self
            .cert
            .clone()
            .map(|cert| {
                Ok::<_, SignerArgsParseError>(ClientCert {
                    cert,
                    key: self.key.clone().ok_or(SignerArgsParseError::KeyRequired)?,
                })
            })
            .transpose()?;

        Ok(Some(RemoteSigner {
            address,
            endpoint,
            ca_cert: self.ca_cert.clone(),
            client_cert,
            headers,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_sequencer_key_fails_without_creating_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sequencer.key");
        let args = SignerArgs { sequencer_key_path: Some(path.clone()), ..Default::default() };

        let err = args.config(1).unwrap_err();
        assert!(err.to_string().contains(&path.display().to_string()));
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    fn unreadable_sequencer_key_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let args = SignerArgs { sequencer_key_path: Some(path.clone()), ..Default::default() };

        let err = args.config(1).unwrap_err();
        assert!(err.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn sequencer_key_file_accepts_hex_with_prefix_and_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sequencer.key");
        let key = B256::repeat_byte(1);
        std::fs::write(&path, format!("  {key:#x}\r\n")).unwrap();
        let args = SignerArgs { sequencer_key_path: Some(path), ..Default::default() };

        let Some(BlockSigner::Local(signer)) = args.config(1).unwrap() else {
            panic!("expected local sequencer signer");
        };
        assert_eq!(signer.to_bytes(), key);
    }
}
