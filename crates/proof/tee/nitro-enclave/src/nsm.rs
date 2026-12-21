//! NSM (Nitro Secure Module) session management and random number generation.

#[cfg(target_os = "linux")]
use aws_nitro_enclaves_nsm_api::api::{Request, Response};
#[cfg(target_os = "linux")]
use aws_nitro_enclaves_nsm_api::driver::{nsm_exit, nsm_init, nsm_process_request};
#[cfg(any(target_os = "linux", test))]
use k256::elliptic_curve::zeroize::Zeroize;
use tracing::debug;

use crate::error::{NsmError, Result};

// ---------------------------------------------------------------------------
// NsmSession
// ---------------------------------------------------------------------------

/// A session with the Nitro Secure Module.
///
/// On Linux, this wraps an NSM file descriptor.
/// On other platforms, this is a stub that always fails.
#[derive(Debug)]
pub struct NsmSession {
    #[cfg(target_os = "linux")]
    fd: i32,
    #[cfg(not(target_os = "linux"))]
    _private: (),
}

impl NsmSession {
    /// Attempt to open an NSM session.
    ///
    /// Returns `Ok(Some(session))` if NSM is available.
    /// Returns `Ok(None)` if NSM is unavailable (non-Linux or device not present).
    #[cfg(target_os = "linux")]
    pub fn open() -> Result<Option<Self>> {
        let fd = nsm_init();
        if fd < 0 {
            debug!("failed to open Nitro Secure Module session");
            Ok(None)
        } else {
            Ok(Some(Self { fd }))
        }
    }

    /// Attempt to open an NSM session.
    ///
    /// On non-Linux platforms, always returns `None` (local mode).
    #[cfg(not(target_os = "linux"))]
    pub fn open() -> Result<Option<Self>> {
        debug!("NSM not available on this platform");
        Ok(None)
    }

    /// Describe PCR0 (the enclave image measurement).
    ///
    /// Returns the PCR0 value as a byte vector.
    #[cfg(target_os = "linux")]
    pub fn describe_pcr0(&self) -> Result<Vec<u8>> {
        let request = Request::DescribePCR { index: 0 };
        let response = nsm_process_request(self.fd, request);

        match response {
            Response::DescribePCR { lock: _, data } => {
                if data.is_empty() {
                    Err(NsmError::NoPcrData.into())
                } else {
                    Ok(data)
                }
            }
            Response::Error(err) => Err(NsmError::DescribePcr(format!("{err:?}")).into()),
            _ => Err(NsmError::DescribePcr("unexpected response".to_string()).into()),
        }
    }

    /// Describe PCR0 - stub for non-Linux platforms.
    #[cfg(not(target_os = "linux"))]
    pub fn describe_pcr0(&self) -> Result<Vec<u8>> {
        Err(NsmError::DescribePcr("NSM not available".to_string()).into())
    }

    /// Get an attestation document with the given public key.
    ///
    /// The public key is included in the attestation document.
    /// Optional `user_data` and `nonce` bind the attestation to a specific request.
    #[cfg(target_os = "linux")]
    pub fn get_attestation(
        &self,
        public_key: Vec<u8>,
        user_data: Option<Vec<u8>>,
        nonce: Option<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let request = Request::Attestation {
            user_data: user_data.map(Into::into),
            nonce: nonce.map(Into::into),
            public_key: Some(public_key.into()),
        };
        let response = nsm_process_request(self.fd, request);

        match response {
            Response::Attestation { document } => Ok(document),
            Response::Error(err) => Err(NsmError::Attestation(format!("{err:?}")).into()),
            _ => Err(NsmError::NoAttestation.into()),
        }
    }

    /// Get attestation - stub for non-Linux platforms.
    #[cfg(not(target_os = "linux"))]
    pub fn get_attestation(
        &self,
        _public_key: Vec<u8>,
        _user_data: Option<Vec<u8>>,
        _nonce: Option<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        Err(NsmError::Attestation("NSM not available".to_string()).into())
    }

    /// Fill `dest` with hardware random bytes from the NSM device.
    ///
    /// Fails closed if NSM returns an error or an empty buffer, zeroizing `dest` on failure.
    #[cfg(target_os = "linux")]
    pub fn fill_random(&self, dest: &mut [u8]) -> Result<()> {
        Self::fill_random_from(dest, || Self::request_random_chunk(self.fd))
    }

    /// Fill `dest` with random bytes - stub for non-Linux platforms.
    #[cfg(not(target_os = "linux"))]
    pub fn fill_random(&self, _dest: &mut [u8]) -> Result<()> {
        Err(NsmError::Random("NSM not available".to_string()).into())
    }

    /// Get `count` hardware random bytes from the NSM device.
    pub fn get_random(&self, count: usize) -> Result<Vec<u8>> {
        let mut result = vec![0u8; count];
        self.fill_random(&mut result)?;
        Ok(result)
    }

    #[cfg(target_os = "linux")]
    fn request_random_chunk(fd: i32) -> Result<Vec<u8>> {
        match nsm_process_request(fd, Request::GetRandom) {
            Response::GetRandom { random } => Ok(random),
            Response::Error(err) => Err(NsmError::Random(format!("{err:?}")).into()),
            _ => Err(NsmError::Random("unexpected response".to_string()).into()),
        }
    }

    /// Fill `dest` from an NSM entropy source, failing closed on errors or empty chunks and
    /// zeroizing transient chunks and partial fills on error.
    #[cfg(any(target_os = "linux", test))]
    fn fill_random_from(
        dest: &mut [u8],
        mut next_chunk: impl FnMut() -> Result<Vec<u8>>,
    ) -> Result<()> {
        let mut filled = 0;
        while filled < dest.len() {
            let mut random = match next_chunk() {
                Ok(chunk) if !chunk.is_empty() => chunk,
                Ok(_) => {
                    dest.zeroize();
                    return Err(
                        NsmError::Random("NSM returned empty random buffer".to_string()).into()
                    );
                }
                Err(err) => {
                    dest.zeroize();
                    return Err(err);
                }
            };
            let remaining = dest.len() - filled;
            let to_copy = remaining.min(random.len());
            dest[filled..filled + to_copy].copy_from_slice(&random[..to_copy]);
            random.zeroize();
            filled += to_copy;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drop for NsmSession {
    fn drop(&mut self) {
        nsm_exit(self.fd);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::NitroError;

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn test_open_session_on_non_linux() {
        let session = NsmSession::open().unwrap();
        assert!(session.is_none());
    }

    #[test]
    fn fill_random_from_succeeds_across_multiple_chunks() {
        let mut chunks = vec![vec![1u8, 2, 3], vec![4, 5, 6, 7]].into_iter();
        let mut dest = [0u8; 5];
        NsmSession::fill_random_from(&mut dest, || Ok(chunks.next().unwrap())).unwrap();
        assert_eq!(dest, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn fill_random_from_fails_closed_on_empty_chunk() {
        let mut dest = [0u8; 32];
        let err = NsmSession::fill_random_from(&mut dest, || Ok(Vec::new())).unwrap_err();
        assert!(matches!(err, NitroError::Nsm(NsmError::Random(_))));
    }

    #[test]
    fn fill_random_from_fails_closed_on_error() {
        let mut dest = [0u8; 32];
        let err = NsmSession::fill_random_from(&mut dest, || {
            Err(NsmError::Random("device failure".into()).into())
        })
        .unwrap_err();
        assert!(matches!(err, NitroError::Nsm(NsmError::Random(_))));
    }

    #[test]
    fn fill_random_from_zeroizes_partial_fill_on_failure() {
        let mut iter = vec![Ok(vec![0xAA; 16]), Ok(Vec::new())].into_iter();
        let mut dest = [0u8; 32];
        let err = NsmSession::fill_random_from(&mut dest, || iter.next().unwrap()).unwrap_err();
        assert!(matches!(err, NitroError::Nsm(NsmError::Random(_))));
        assert_eq!(dest, [0u8; 32]);
    }
}
