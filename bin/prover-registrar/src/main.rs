#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use clap::Parser as _;
use tracing::warn;

mod cli;

#[tokio::main]
async fn main() {
    let _ = base_cli_utils::DefaultTraceValues::default()
        .with_service_name("base-proof-tee-registrar")
        .try_init();
    let result: eyre::Result<()> = async {
        let cli = cli::Cli::parse();
        let traces = cli.traces.clone();
        let deprecated_crl_verifier = cli.crl_nitro_verifier_address;
        let config = cli.config()?;
        config.log_config.init_with_trace_args(&traces, &[])?;
        if let Some(address) = deprecated_crl_verifier {
            warn!(
                address = %address,
                crl_checks_enabled = config.crl_checks_enabled,
                "--crl-nitro-verifier-address / BASE_REGISTRAR_CRL_NITRO_VERIFIER_ADDRESS is \
                 deprecated and ignored; CRL checks are controlled by --crl-checks-enabled"
            );
        }
        config.run().await?;
        Ok(())
    }
    .await;

    if let Err(err) = result {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}
