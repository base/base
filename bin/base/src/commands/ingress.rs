//! The stateless ingress command: it takes user transactions and sends them to every builder.

use std::net::SocketAddr;

use base_builder_cli::TransactionEventsArgs;
use base_builder_core::ValiditySignatureMode;
use base_cli_utils::RuntimeManager;
use base_mempool_ingress::{Ingress, IngressConfig, Limits};
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventProducer, TransactionEventWriterConfig,
};
use clap::Args;
use tracing::info;
use url::Url;

use crate::config::ResolvedChainConfig;

/// Arguments for `base ingress`.
#[derive(Args, Clone, Debug)]
pub(crate) struct IngressCommand {
    /// Address the JSON-RPC server listens on.
    #[arg(long = "ingress.listen", env = "BASE_INGRESS_LISTEN", default_value = "0.0.0.0:8545")]
    pub(crate) listen: SocketAddr,

    /// Builder RPC URLs of the sequencers: the copies that may lead.
    #[arg(
        long = "ingress.sequencers",
        env = "BASE_INGRESS_SEQUENCERS",
        value_delimiter = ',',
        required = true
    )]
    pub(crate) sequencers: Vec<Url>,

    /// Builder RPC URLs of the copies that only follow, such as shadow builders.
    #[arg(long = "ingress.observers", env = "BASE_INGRESS_OBSERVERS", value_delimiter = ',')]
    pub(crate) observers: Vec<Url>,

    /// How the signature over validity predicates is checked. The builders trust what the
    /// ingress sends, so this must never be weaker than their own mode.
    #[arg(
        long = "validity-signature-mode",
        env = "BASE_INGRESS_VALIDITY_SIGNATURE_MODE",
        default_value_t = ValiditySignatureMode::VerifyIfPresent
    )]
    pub(crate) validity_signature_mode: ValiditySignatureMode,

    /// Transaction event journal: the ingress journals what it receives whatever the
    /// sequencer's leadership.
    #[command(flatten)]
    pub(crate) transaction_events: TransactionEventsArgs,
}

impl IngressCommand {
    /// Runs the ingress until SIGINT or SIGTERM, then stops it and drains what it holds.
    pub(crate) fn run(self, resolved_chain: ResolvedChainConfig) -> eyre::Result<()> {
        GlobalTransactionEventWriter::init(self.transaction_events.enabled.then(|| {
            TransactionEventWriterConfig {
                producer: TransactionEventProducer::BaseIngress,
                ..self.transaction_events.writer_config()
            }
        }))?;
        let config = IngressConfig {
            chain_id: resolved_chain.l2_chain_id,
            listen: self.listen,
            sequencers: self.sequencers,
            observers: self.observers,
            signature_mode: self.validity_signature_mode.into(),
            limits: Limits::DEFAULT,
        };
        RuntimeManager::new().run_until_shutdown(|shutdown| async move {
            let ingress = Ingress::start(config).await?;
            info!(listen = %ingress.local_addr(), "ingress started");
            shutdown.cancelled().await;
            ingress.stop().await;
            info!("ingress stopped");
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{cli::BaseCli, commands::BaseCommand};

    #[test]
    fn parses_ingress_command() {
        let cli = BaseCli::parse_from([
            "base",
            "ingress",
            "--ingress.sequencers",
            "http://seq-0:8545,http://seq-1:8545",
        ]);

        let BaseCommand::Ingress(ingress) = cli.command else {
            panic!("expected ingress command");
        };
        assert_eq!(ingress.listen, "0.0.0.0:8545".parse::<SocketAddr>().unwrap());
        assert_eq!(ingress.sequencers.len(), 2);
        assert!(ingress.observers.is_empty());
        assert_eq!(ingress.validity_signature_mode, ValiditySignatureMode::VerifyIfPresent);
        assert!(!ingress.transaction_events.enabled);
    }

    #[test]
    fn requires_sequencers() {
        assert!(BaseCli::try_parse_from(["base", "ingress"]).is_err());
    }

    #[test]
    fn takes_no_leadership_flag() {
        let cli = BaseCli::try_parse_from([
            "base",
            "ingress",
            "--ingress.sequencers",
            "http://seq-0:8545",
            "--builder.consensus-url",
            "http://consensus:7545",
        ]);
        assert!(cli.is_err(), "the ingress journals whatever the leadership");
    }
}
