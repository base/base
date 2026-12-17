//! The stateless ingress command: it takes user transactions and sends them to every builder.

use std::net::SocketAddr;

use base_builder_cli::TransactionEventsArgs;
use base_cli_utils::RuntimeManager;
use base_mempool_check::ValiditySignatureMode;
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

    /// Replica RPC URLs of the sequencers: the replicas that may lead.
    #[arg(
        long = "ingress.sequencers",
        env = "BASE_INGRESS_SEQUENCERS",
        value_delimiter = ',',
        required = true
    )]
    pub(crate) sequencers: Vec<Url>,

    /// Replica RPC URLs of the shadow builders: replicas that build but never lead.
    #[arg(
        long = "ingress.shadow-builders",
        env = "BASE_INGRESS_SHADOW_BUILDERS",
        value_delimiter = ','
    )]
    pub(crate) shadow_builders: Vec<Url>,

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
            shadow_builders: self.shadow_builders,
            signature_mode: self.validity_signature_mode,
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
