#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]

use std::ffi::OsString;

#[cfg(target_os = "linux")]
use base_proof_tee_nitro_enclave::{Frame, NitroEnclave};

/// Environment variable to override the RAM-derived maximum frame size in bytes.
const MAX_FRAME_BYTES_ENV: &str = "BASE_ENCLAVE_MAX_FRAME_BYTES";

/// Resolve the maximum frame size from CLI args, environment variable, or RAM-derived default.
fn resolve_max_frame_bytes(
    args: impl IntoIterator<Item = OsString>,
    env_val: Option<&str>,
    default_bytes: usize,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut cli_override: Option<String> = None;
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let arg_str = arg.to_str().ok_or_else(|| "invalid UTF-8 in CLI argument".to_string())?;
        if let Some(val) = arg_str.strip_prefix("--max-frame-bytes=") {
            cli_override = Some(val.to_string());
        } else if arg_str == "--max-frame-bytes" {
            let val =
                iter.next().ok_or_else(|| "--max-frame-bytes requires a value".to_string())?;
            let val_str = val
                .to_str()
                .ok_or_else(|| "invalid UTF-8 in --max-frame-bytes value".to_string())?;
            cli_override = Some(val_str.to_string());
        } else {
            return Err(format!("unknown argument: {arg_str}"));
        }
    }

    let raw = match cli_override.as_deref().or(env_val) {
        Some(v) => v,
        None => return Ok(default_bytes),
    };

    let bytes =
        raw.parse::<usize>().map_err(|e| format!("invalid max frame bytes '{raw}': {e}"))?;
    if bytes == 0 || bytes > max_bytes {
        return Err(format!("max frame bytes must be in 1..={max_bytes} (got {bytes})"));
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> eyre::Result<()> {
    let env_val = std::env::var(MAX_FRAME_BYTES_ENV).ok();
    let max_frame_bytes = resolve_max_frame_bytes(
        std::env::args_os(),
        env_val.as_deref(),
        Frame::default_max_frame_bytes(),
        Frame::MAX_MAX_FRAME_BYTES,
    )
    .map_err(eyre::Report::msg)?;
    NitroEnclave::with_max_frame_bytes(max_frame_bytes)?.run().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    let _ = (
        MAX_FRAME_BYTES_ENV,
        resolve_max_frame_bytes as fn(Vec<OsString>, Option<&str>, usize, usize) -> _,
    );
    panic!("base-prover-nitro-enclave only supports Linux (AWS Nitro Enclaves)");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn resolves_default_env_and_cli_precedence() {
        const DEFAULT: usize = 256 * 1024 * 1024;
        const MAX: usize = 8 * 1024 * 1024 * 1024;

        assert_eq!(
            resolve_max_frame_bytes(os_args(&["bin"]), None, DEFAULT, MAX).unwrap(),
            DEFAULT
        );
        assert_eq!(
            resolve_max_frame_bytes(os_args(&["bin"]), Some("1048576"), DEFAULT, MAX).unwrap(),
            1_048_576
        );
        assert_eq!(
            resolve_max_frame_bytes(
                os_args(&["bin", "--max-frame-bytes", "2097152"]),
                Some("1048576"),
                DEFAULT,
                MAX,
            )
            .unwrap(),
            2_097_152
        );
        assert_eq!(
            resolve_max_frame_bytes(
                os_args(&["bin", "--max-frame-bytes=4194304"]),
                None,
                DEFAULT,
                MAX,
            )
            .unwrap(),
            4_194_304
        );
    }

    #[test]
    fn rejects_invalid_or_out_of_range_max_frame_bytes() {
        const DEFAULT: usize = 256 * 1024 * 1024;
        const MAX: usize = 8 * 1024 * 1024 * 1024;

        assert!(resolve_max_frame_bytes(os_args(&["bin"]), Some("0"), DEFAULT, MAX).is_err());
        assert!(
            resolve_max_frame_bytes(os_args(&["bin"]), Some(&(MAX + 1).to_string()), DEFAULT, MAX,)
                .is_err()
        );
        assert!(
            resolve_max_frame_bytes(os_args(&["bin", "--max-frame-bytes"]), None, DEFAULT, MAX)
                .is_err()
        );
        assert!(
            resolve_max_frame_bytes(os_args(&["bin", "--unknown"]), None, DEFAULT, MAX).is_err()
        );
    }
}
