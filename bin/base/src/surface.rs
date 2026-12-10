//! Curated flag surface for the `base` node commands.

use std::{ffi::OsString, iter::Peekable};

use clap::{
    Arg, ArgAction, ArgMatches, Command, builder::Resettable, error::ErrorKind, parser::ValueSource,
};

use crate::config::ChainArg;

/// Base-owned visibility, naming, and rejection rules layered over the derived `base` CLI.
///
/// `base rpc`, `base mempool`, `base sequencer`, `base follow`, `base execution`, and
/// `base consensus` flatten the execution, consensus, and builder argument sets. Only the curated
/// and advanced flags below are supported: `-h`/`--help` lists the curated ones, `--help-all` adds
/// the advanced ones, and every other flag is hidden and rejected at startup, whether it comes
/// from the command line or its environment variable.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CliSurface;

impl CliSurface {
    /// Node subcommands that take `--chain` and accept the renamed flags.
    pub(crate) const NODE_COMMANDS: [&str; 8] =
        ["rpc", "mempool", "sequencer", "follow", "bootnode", "dev", "execution", "consensus"];

    /// Integrated node subcommands whose consensus layer calls the embedded execution node's
    /// Engine API in memory.
    pub(crate) const INTEGRATED_COMMANDS: [&str; 4] = ["rpc", "mempool", "sequencer", "follow"];

    /// Node subcommands that accept only curated and advanced flags.
    pub(crate) const CURATED_COMMANDS: [&str; 6] =
        ["rpc", "mempool", "sequencer", "follow", "execution", "consensus"];

    /// Node subcommands that embed an execution node and take [`Self::EXECUTION_RENAMES`].
    /// `base consensus` uses `--port` for its RPC port and `base bootnode` has its own `--nat`.
    pub(crate) const EXECUTION_COMMANDS: [&str; 6] =
        ["rpc", "mempool", "sequencer", "follow", "dev", "execution"];

    /// Subcommands that serve Prometheus metrics through `MetricsConfig`'s standalone collector
    /// loop and therefore support `--metrics.interval`.
    pub(crate) const STANDALONE_METRICS_COMMANDS: [&str; 3] = ["consensus", "bootnode", "batcher"];

    /// Flag prefixes moved into a layer or feature namespace; the rest of the name is unchanged.
    /// The first matching prefix wins.
    pub(crate) const PREFIX_RENAMES: &[(&str, &str)] = &[
        ("p2p.sequencer.", "sequencer."),
        ("p2p.signer.", "sequencer.signer."),
        ("p2p.", "consensus.p2p."),
        ("conductor.", "sequencer.conductor."),
        ("http.", "execution.rpc.http."),
        ("ws.", "execution.rpc.ws."),
        ("discovery.", "execution.p2p.discovery."),
        ("rollup.txpool-", "txpool."),
        ("rollup.mempool-", "txpool."),
        ("rollup.validity-", "txpool.validity-"),
        ("validity-", "validity."),
        ("tx-forwarding-", "tx-forwarding."),
        ("rpc.", "execution.rpc."),
    ];

    /// Flags renamed to Base conventions on every node command. Renamed flags keep their old
    /// spelling as a hidden alias.
    pub(crate) const RENAMES: &[(&str, &str)] = &[
        ("l1-eth-rpc", "l1.rpc"),
        ("l1-beacon", "l1.beacon"),
        ("l1-trust-rpc", "l1.trust-rpc"),
        ("l1-slot-duration-override", "l1.slot-duration-override"),
        ("l1-config-file", "l1.config-file"),
        ("l2-config-file", "l2.config-file"),
        ("l2-trust-rpc", "l2.trust-rpc"),
        ("l2-engine-rpc", "l2.engine.rpc"),
        ("l2-engine-jwt-secret", "l2.engine.jwt-secret"),
        ("l2-engine-jwt-encoded", "l2.engine.jwt-encoded"),
        ("l2-engine-timeout", "l2.engine.timeout"),
        ("source-l2-rpc", "follow.source-rpc"),
        ("l2-rpc-url", "follow.local-rpc"),
        ("execution-chain", "execution.chain"),
        ("min-suggested-priority-fee", "execution.rpc.min-suggested-priority-fee"),
        ("rollup.sequencer", "execution.rpc.sequencer"),
        ("rollup.sequencer-headers", "execution.rpc.sequencer-headers"),
        ("enable-tx-forwarding", "tx-forwarding.enabled"),
        ("builder-rpc-urls", "tx-forwarding.builder-urls"),
        ("rollup.payer-enabled", "payer.enabled"),
        ("rollup.payer", "payer.url"),
        ("enable-metering", "metering.enabled"),
        ("enable-shadow-indexer", "shadow-indexer.enabled"),
        ("enable-transaction-event-journal", "transaction-event-journal.enabled"),
        ("transaction-event-journal-path", "transaction-event-journal.path"),
        ("builder.enable-resource-metering", "builder.resource-metering.enabled"),
        ("rpc.execution-forwarding-endpoint", "consensus.rpc.execution-forwarding-endpoint"),
        ("rpc.disabled", "consensus.rpc.disabled"),
        ("rpc.no-restart", "consensus.rpc.no-restart"),
        ("rpc.addr", "consensus.rpc.addr"),
        ("rpc.port", "consensus.rpc.port"),
        ("rpc.enable-admin", "consensus.rpc.enable-admin"),
        ("rpc.admin-state", "consensus.rpc.admin-state"),
        ("rpc.ws-enabled", "consensus.rpc.ws-enabled"),
        ("rpc.dev-enabled", "consensus.rpc.dev-enabled"),
        ("rpc.timeout", "consensus.rpc.timeout"),
        ("rpc.max-concurrent", "consensus.rpc.max-concurrent"),
    ];

    /// Execution-layer flags renamed only on [`Self::EXECUTION_COMMANDS`].
    pub(crate) const EXECUTION_RENAMES: &[(&str, &str)] = &[
        ("http", "execution.rpc.http"),
        ("ws", "execution.rpc.ws"),
        ("ipcpath", "execution.rpc.ipc.path"),
        ("port", "execution.p2p.port"),
        ("addr", "execution.p2p.addr"),
        ("nat", "execution.p2p.nat"),
        ("bootnodes", "execution.p2p.bootnodes"),
        ("trusted-peers", "execution.p2p.trusted-peers"),
        ("max-peers", "execution.p2p.max-peers"),
        ("p2p-secret-key", "execution.p2p.secret-key"),
        ("p2p-secret-key-hex", "execution.p2p.secret-key-hex"),
        ("disable-discovery", "execution.p2p.disable-discovery"),
        ("rollup.discovery.v4", "execution.p2p.discovery.v4"),
    ];

    /// Flags renamed only on `base consensus`, where `--port` is the consensus RPC port rather
    /// than execution P2P.
    pub(crate) const CONSENSUS_RENAMES: &[(&str, &str)] = &[("port", "consensus.rpc.port")];

    /// Root logging and tracing flags renamed to dotted namespaces.
    pub(crate) const ROOT_RENAMES: &[(&str, &str)] = &[
        ("logs-otlp", "logs.otlp"),
        ("logs-otlp.filter", "logs.otlp.filter"),
        ("tracing-otlp", "tracing.otlp"),
        ("tracing-otlp-protocol", "tracing.otlp.protocol"),
        ("tracing-otlp.filter", "tracing.otlp.filter"),
        ("tracing-otlp.service-name", "tracing.otlp.service-name"),
        ("tracing-otlp.sample-ratio", "tracing.otlp.sample-ratio"),
    ];

    /// Flags that cannot apply when consensus calls the embedded execution node's Engine API in
    /// memory: the auth port and address are overwritten, no socket or JWT is used between the
    /// two layers, and disabling the auth server would remove the in-memory auth module.
    ///
    /// These are rejected like any other unsupported flag, with an Engine API specific reason.
    pub(crate) const UNSUPPORTED: &[&str] = &[
        "authrpc.addr",
        "authrpc.port",
        "authrpc.jwtsecret",
        "auth-ipc",
        "disable-auth-server",
        "l2.engine.jwt-secret",
        "l2.engine.jwt-encoded",
        "l2.engine.timeout",
    ];

    /// Help heading for flags listed in the default top section.
    pub(crate) const DEFAULT_HEADING: &str = "Options";

    /// Curated help headings, in the order `-h` prints them.
    pub(crate) const HEADINGS: &[&str] = &[
        Self::DEFAULT_HEADING,
        "Storage",
        "Execution RPC",
        "Consensus RPC",
        "Engine API",
        "Execution P2P",
        "Consensus P2P",
        "Follow",
        "Proofs",
        "Sequencer",
        "Transaction forwarding",
    ];

    /// Curated flags shared by every curated node command, with their help heading.
    pub(crate) const NODE_FLAGS: &[(&str, &str)] = &[("chain", Self::DEFAULT_HEADING)];

    /// Curated execution flags shared by `base rpc`, `base mempool`, `base sequencer`,
    /// `base follow`, and `base execution`.
    pub(crate) const EXECUTION_FLAGS: &[(&str, &str)] = &[
        ("datadir", "Storage"),
        ("full", "Storage"),
        ("execution.rpc.http", "Execution RPC"),
        ("execution.rpc.http.addr", "Execution RPC"),
        ("execution.rpc.http.port", "Execution RPC"),
        ("execution.rpc.http.api", "Execution RPC"),
        ("execution.rpc.http.corsdomain", "Execution RPC"),
        ("execution.rpc.ws", "Execution RPC"),
        ("execution.rpc.ws.addr", "Execution RPC"),
        ("execution.rpc.ws.port", "Execution RPC"),
        ("execution.rpc.ws.api", "Execution RPC"),
        ("execution.rpc.ws.origins", "Execution RPC"),
        ("execution.p2p.addr", "Execution P2P"),
        ("execution.p2p.port", "Execution P2P"),
        ("execution.p2p.discovery.port", "Execution P2P"),
        ("execution.p2p.nat", "Execution P2P"),
        ("execution.p2p.bootnodes", "Execution P2P"),
        ("execution.p2p.trusted-peers", "Execution P2P"),
        ("execution.p2p.max-peers", "Execution P2P"),
        ("execution.p2p.secret-key", "Execution P2P"),
    ];

    /// Curated Engine API server flags only on `base execution`.
    pub(crate) const EXECUTION_ENGINE_FLAGS: &[(&str, &str)] = &[
        ("authrpc.addr", "Engine API"),
        ("authrpc.port", "Engine API"),
        ("authrpc.jwtsecret", "Engine API"),
    ];

    /// Curated consensus flags shared by `base rpc`, `base mempool`, `base sequencer`,
    /// `base follow`, and `base consensus`.
    pub(crate) const CONSENSUS_FLAGS: &[(&str, &str)] = &[
        ("l1.rpc", Self::DEFAULT_HEADING),
        ("l1.beacon", Self::DEFAULT_HEADING),
        ("consensus.rpc.addr", "Consensus RPC"),
        ("consensus.rpc.port", "Consensus RPC"),
        ("consensus.rpc.enable-admin", "Consensus RPC"),
    ];

    /// Curated consensus P2P flags shared by `base rpc`, `base mempool`, `base sequencer`, and
    /// `base consensus`.
    pub(crate) const CONSENSUS_P2P_FLAGS: &[(&str, &str)] = &[
        ("consensus.p2p.listen.ip", "Consensus P2P"),
        ("consensus.p2p.listen.tcp", "Consensus P2P"),
        ("consensus.p2p.listen.udp", "Consensus P2P"),
        ("consensus.p2p.advertise.ip", "Consensus P2P"),
        ("consensus.p2p.bootnodes", "Consensus P2P"),
        ("consensus.p2p.trusted-peers", "Consensus P2P"),
        ("consensus.p2p.priv.path", "Consensus P2P"),
        ("consensus.p2p.peers.hi", "Consensus P2P"),
    ];

    /// Curated flags only on `base consensus`.
    pub(crate) const CONSENSUS_ONLY_FLAGS: &[(&str, &str)] = &[
        ("mode", Self::DEFAULT_HEADING),
        ("l2.engine.rpc", "Engine API"),
        ("l2.engine.jwt-secret", "Engine API"),
    ];

    /// Curated flags only on `base follow`.
    pub(crate) const FOLLOW_FLAGS: &[(&str, &str)] = &[
        ("follow.source-rpc", "Follow"),
        ("follow.local-rpc", "Follow"),
        ("follow.proofs", "Follow"),
        ("follow.proofs.max-blocks-ahead", "Follow"),
    ];

    /// Curated proofs-history flags shared by `base follow` and `base execution`.
    pub(crate) const PROOFS_FLAGS: &[(&str, &str)] = &[
        ("proofs-history", "Proofs"),
        ("proofs-history.storage-path", "Proofs"),
        ("proofs-history.db", "Proofs"),
        ("proofs-history.window", "Proofs"),
    ];

    /// Curated sequencer flags shared by `base sequencer` and `base consensus`.
    pub(crate) const SEQUENCER_FLAGS: &[(&str, &str)] = &[
        ("sequencer.stopped", "Sequencer"),
        ("sequencer.recover", "Sequencer"),
        ("sequencer.key.path", "Sequencer"),
        ("sequencer.signer.endpoint", "Sequencer"),
        ("sequencer.signer.address", "Sequencer"),
        ("sequencer.conductor.rpc", "Sequencer"),
    ];

    /// Curated flags only on `base mempool`.
    pub(crate) const MEMPOOL_FLAGS: &[(&str, &str)] =
        &[("tx-forwarding.builder-urls", "Transaction forwarding")];

    /// Advanced execution flags shared by `base rpc`, `base mempool`, `base sequencer`,
    /// `base follow`, and `base execution`.
    /// `metrics` (`--metrics <IP:PORT>`) stays accepted and hidden as a legacy fallback so
    /// existing configs keep parsing while operators standardize on `--metrics.enabled` /
    /// `--metrics.addr` / `--metrics.port`.
    pub(crate) const EXECUTION_ADVANCED_FLAGS: &[&str] = &[
        "execution.chain",
        "metrics",
        "execution.rpc.gascap",
        "execution.rpc.txfeecap",
        "execution.rpc.eth-proof-window",
        "execution.rpc.ipc.path",
        "execution.p2p.secret-key-hex",
        "execution.p2p.disable-discovery",
        "execution.p2p.discovery.v4",
        "upgrade-signal.contract",
        "upgrade-signal.mode",
        "upgrade-signal.l1-block-tag",
        "upgrade-signal.l1-rpc",
        "payload.resource-metering-schedule",
        "validity.signature-mode",
        "shadow-indexer.enabled",
        "shadow-indexer.db-host",
        "shadow-indexer.db-port",
        "shadow-indexer.db-name",
        "shadow-indexer.db-user",
        "shadow-indexer.db-password",
        "shadow-indexer.max-connections",
        "shadow-indexer.connection-timeout",
        "shadow-indexer.retention",
        "shadow-indexer.retention-interval",
    ];

    /// Advanced Engine API server flags only on `base execution`.
    pub(crate) const EXECUTION_ENGINE_ADVANCED_FLAGS: &[&str] =
        &["authrpc.jwtsecret-hex", "auth-ipc", "auth-ipc.path", "disable-auth-server"];

    /// Advanced consensus flags shared by `base rpc`, `base mempool`, `base sequencer`,
    /// `base follow`, and `base consensus`.
    pub(crate) const CONSENSUS_ADVANCED_FLAGS: &[&str] = &[
        "l1.trust-rpc",
        "l1.config-file",
        "l2.config-file",
        "l1.slot-duration-override",
        "l1.verifier-confs",
        "l1.dangerously-override-da-batch-inbox",
        "l1.dangerously-override-da-batcher-sender",
        "consensus.rpc.execution-forwarding-endpoint",
    ];

    /// Advanced flags shared by `base rpc`, `base mempool`, `base sequencer`, and
    /// `base consensus`.
    pub(crate) const CONSENSUS_NODE_ADVANCED_FLAGS: &[&str] = &[
        "consensus.p2p.bootnodes-file",
        "consensus.p2p.scoring",
        "consensus.p2p.priv.raw",
        "consensus.p2p.advertise.tcp",
        "consensus.p2p.advertise.udp",
        "checkpoint.path",
        "safedb.path",
    ];

    /// Advanced flags only on `base consensus`.
    pub(crate) const CONSENSUS_ONLY_ADVANCED_FLAGS: &[&str] = &[
        "l2.engine.jwt-encoded",
        "l2.engine.timeout",
        "l2.trust-rpc",
        "upgrade-signal.contract",
        "upgrade-signal.mode",
        "upgrade-signal.l1-block-tag",
    ];

    /// Advanced flags supported only on `base follow`.
    pub(crate) const FOLLOW_ADVANCED_FLAGS: &[&str] = &["follow.insert-delay-ms"];

    /// Every proofs-history flag configures the Proofs `ExEx`, so `base follow` and
    /// `base execution` support the whole namespace rather than a list that drifts as storage
    /// tuning flags change.
    pub(crate) const PROOFS_ADVANCED_PREFIX: &str = "proofs-history.";

    /// Transaction pool and validity pool limits, supported on `base mempool` and `base sequencer`.
    /// A query node forwards each transaction before keeping a local copy, so the limits never
    /// change what `base rpc` sends upstream.
    pub(crate) const POOL_FLAGS: &[&str] = &[
        "txpool.nolocals",
        "txpool.max-account-slots",
        "txpool.max-batch-size",
        "txpool.pending-max-count",
        "txpool.pending-max-size",
        "txpool.basefee-max-count",
        "txpool.basefee-max-size",
        "txpool.queued-max-count",
        "txpool.queued-max-size",
        "txpool.ordering",
        "txpool.max-inflight-delegated-slots",
        "txpool.payer-limit",
        "txpool.allowlisted-payers",
        "txpool.allowlisted-payer-limit",
        "txpool.validity-pool-max-count",
        "txpool.validity-pool-max-size",
        "txpool.validity-pool-max-account-slots",
    ];

    /// Advanced flags supported on `base rpc` and `base mempool`.
    pub(crate) const RPC_ADVANCED_FLAGS: &[&str] = &[
        "execution.rpc.forwarding-endpoint",
        "execution.rpc.min-suggested-priority-fee",
        "payer.enabled",
        "payer.url",
        "metering.enabled",
        "metering.metered-opcodes",
        "validity.max-predicates",
        "validity.max-expiry-secs",
        "transaction-event-journal.enabled",
        "transaction-event-journal.path",
    ];

    /// Advanced flags supported only on `base mempool`, which always forwards its pool to builders.
    /// `tx-forwarding.enabled` stays accepted, and hidden, so existing configs keep parsing.
    pub(crate) const MEMPOOL_ADVANCED_FLAGS: &[&str] = &[
        "tx-forwarding.enabled",
        "tx-forwarding.resend-after-ms",
        "tx-forwarding.batch-size",
        "tx-forwarding.max-rps",
        "tx-forwarding.fifo-percent",
        "tx-forwarding.queue-capacity",
        "tx-forwarding.batched-insert",
    ];

    /// Advanced sequencer consensus flags shared by `base sequencer` and `base consensus`.
    pub(crate) const SEQUENCER_CONSENSUS_ADVANCED_FLAGS: &[&str] = &[
        "sequencer.key",
        "sequencer.signer.header",
        "sequencer.signer.tls.ca",
        "sequencer.signer.tls.cert",
        "sequencer.signer.tls.key",
        "sequencer.conductor.rpc.timeout",
        "sequencer.conductor.binary-commit",
        "sequencer.l1-confs",
        "sequencer.l1-rpc-timeout-ms",
        "sequencer.isolated",
        "sequencer.shadow-blocks-per-cycle",
        "sequencer.shadow-funding-address",
        "sequencer.shadow-funding-amount-eth",
    ];

    /// Advanced flags supported only on `base sequencer`, besides every
    /// [`Self::SEQUENCER_ADVANCED_PREFIX`] flag.
    pub(crate) const SEQUENCER_ADVANCED_FLAGS: &[&str] =
        &["execution.rpc.sequencer", "execution.rpc.sequencer-headers", "txpool.validity-dormancy"];

    /// Every builder flag bounds or records block production, so `base sequencer` supports the
    /// whole namespace rather than a list that drifts as builder flags change.
    pub(crate) const SEQUENCER_ADVANCED_PREFIX: &str = "builder.";

    /// Help text replacing upstream text that is ambiguous in a combined node or leaks rustdoc.
    pub(crate) const HELP: &[(&str, &str)] = &[
        ("datadir", "Directory for all node data"),
        ("full", "Run a pruned full node instead of an archive node"),
        ("execution.p2p.port", "Execution P2P (devp2p) TCP listen port"),
        ("execution.p2p.addr", "Execution P2P listen address"),
        ("execution.p2p.discovery.port", "Execution P2P discovery (discv4) UDP port"),
        ("execution.p2p.secret-key", "File holding the execution P2P secret key"),
        ("consensus.rpc.addr", "Consensus RPC (`optimism_*`, `admin_*`) listen address"),
        ("consensus.rpc.port", "Consensus RPC (`optimism_*`, `admin_*`) listen port"),
        ("consensus.rpc.enable-admin", "Enable the consensus `admin_*` RPC namespace"),
        (
            "consensus.p2p.advertise.ip",
            "IP address or DNS hostname advertised to consensus peers. Defaults to \
             `--consensus.p2p.listen.ip`",
        ),
        (
            "sequencer.key.path",
            "File holding the sequencer private key. Conflicts with `--sequencer.key`",
        ),
        (
            "sequencer.signer.endpoint",
            "Remote signer URL. Conflicts with `--sequencer.key` and is required by the other \
             `--sequencer.signer.*` flags",
        ),
        (
            "sequencer.signer.address",
            "Address the remote signer signs for. Requires `--sequencer.signer.endpoint`",
        ),
    ];

    /// Value names that [`Self::value_name`] cannot derive from the flag name.
    pub(crate) const VALUE_NAMES: &[(&str, &str)] = &[
        ("execution.p2p.secret-key", "FILE"),
        ("authrpc.jwtsecret", "FILE"),
        ("l2.engine.jwt-secret", "FILE"),
        ("consensus.p2p.bootnodes", "ENRS"),
        ("consensus.p2p.peers.hi", "COUNT"),
        ("follow.proofs.max-blocks-ahead", "COUNT"),
        ("proofs-history.storage-path", "DIR"),
        ("proofs-history.window", "BLOCKS"),
    ];

    /// Returns the command-specific curated flags for a node command.
    pub(crate) fn command_flags(name: &str) -> &'static [&'static [(&'static str, &'static str)]] {
        match name {
            "rpc" => &[Self::CONSENSUS_FLAGS, Self::EXECUTION_FLAGS, Self::CONSENSUS_P2P_FLAGS],
            "mempool" => &[
                Self::CONSENSUS_FLAGS,
                Self::EXECUTION_FLAGS,
                Self::CONSENSUS_P2P_FLAGS,
                Self::MEMPOOL_FLAGS,
            ],
            "sequencer" => &[
                Self::CONSENSUS_FLAGS,
                Self::EXECUTION_FLAGS,
                Self::CONSENSUS_P2P_FLAGS,
                Self::SEQUENCER_FLAGS,
            ],
            "follow" => &[
                Self::CONSENSUS_FLAGS,
                Self::EXECUTION_FLAGS,
                Self::FOLLOW_FLAGS,
                Self::PROOFS_FLAGS,
            ],
            "execution" => {
                &[Self::EXECUTION_FLAGS, Self::EXECUTION_ENGINE_FLAGS, Self::PROOFS_FLAGS]
            }
            "consensus" => &[
                Self::CONSENSUS_FLAGS,
                Self::CONSENSUS_ONLY_FLAGS,
                Self::CONSENSUS_P2P_FLAGS,
                Self::SEQUENCER_FLAGS,
            ],
            _ => &[],
        }
    }

    /// Returns the command-specific advanced flags for a node command.
    pub(crate) fn command_advanced_flags(name: &str) -> &'static [&'static [&'static str]] {
        match name {
            "rpc" => &[
                Self::EXECUTION_ADVANCED_FLAGS,
                Self::CONSENSUS_ADVANCED_FLAGS,
                Self::CONSENSUS_NODE_ADVANCED_FLAGS,
                Self::RPC_ADVANCED_FLAGS,
            ],
            "mempool" => &[
                Self::EXECUTION_ADVANCED_FLAGS,
                Self::CONSENSUS_ADVANCED_FLAGS,
                Self::CONSENSUS_NODE_ADVANCED_FLAGS,
                Self::RPC_ADVANCED_FLAGS,
                Self::POOL_FLAGS,
                Self::MEMPOOL_ADVANCED_FLAGS,
            ],
            "sequencer" => &[
                Self::EXECUTION_ADVANCED_FLAGS,
                Self::CONSENSUS_ADVANCED_FLAGS,
                Self::CONSENSUS_NODE_ADVANCED_FLAGS,
                Self::POOL_FLAGS,
                Self::SEQUENCER_CONSENSUS_ADVANCED_FLAGS,
                Self::SEQUENCER_ADVANCED_FLAGS,
            ],
            "follow" => &[
                Self::EXECUTION_ADVANCED_FLAGS,
                Self::CONSENSUS_ADVANCED_FLAGS,
                Self::FOLLOW_ADVANCED_FLAGS,
            ],
            "execution" => &[
                Self::EXECUTION_ADVANCED_FLAGS,
                Self::EXECUTION_ENGINE_ADVANCED_FLAGS,
                Self::RPC_ADVANCED_FLAGS,
            ],
            "consensus" => &[
                Self::CONSENSUS_ADVANCED_FLAGS,
                Self::CONSENSUS_NODE_ADVANCED_FLAGS,
                Self::CONSENSUS_ONLY_ADVANCED_FLAGS,
                Self::SEQUENCER_CONSENSUS_ADVANCED_FLAGS,
            ],
            _ => &[],
        }
    }

    /// Returns the position of a curated flag in its command's curated list.
    pub(crate) fn curated_index(name: &str, long: &str) -> Option<usize> {
        Self::NODE_FLAGS
            .iter()
            .chain(Self::command_flags(name).iter().copied().flatten())
            .position(|(flag, _)| *flag == long)
    }

    /// Returns whether a curated node command supports a flag, by its long name.
    pub(crate) fn supports(name: &str, long: &str) -> bool {
        Self::curated_index(name, long).is_some()
            || Self::command_advanced_flags(name)
                .iter()
                .copied()
                .flatten()
                .any(|flag| *flag == long)
            || (name == "sequencer" && long.starts_with(Self::SEQUENCER_ADVANCED_PREFIX))
            || (matches!(name, "follow" | "execution")
                && long.starts_with(Self::PROOFS_ADVANCED_PREFIX))
    }

    /// Returns the Base name for a flag of node command `name`, or `None` if it keeps its name.
    pub(crate) fn renamed(name: &str, long: &str) -> Option<String> {
        let extra: &[(&str, &str)] = if Self::EXECUTION_COMMANDS.contains(&name) {
            Self::EXECUTION_RENAMES
        } else if name == "consensus" {
            Self::CONSENSUS_RENAMES
        } else {
            &[]
        };
        Self::RENAMES
            .iter()
            .chain(extra)
            .find(|(old, _)| *old == long)
            .map(|(_, new)| (*new).to_owned())
            .or_else(|| {
                Self::PREFIX_RENAMES
                    .iter()
                    .find_map(|(old, new)| Some(format!("{new}{}", long.strip_prefix(old)?)))
            })
    }

    /// Returns the environment variable derived for a supported flag that has none upstream.
    pub(crate) fn derived_env(long: &str) -> String {
        let env = format!("BASE_{}", long.to_uppercase().replace(['.', '-'], "_"));
        // Kubernetes injects `<SERVICE>_PORT` and `<SERVICE>_SERVICE_PORT` for every Service, so
        // a variable ending in `_PORT` can be set to `tcp://<ip>:<port>` without the operator.
        if env.ends_with("_PORT") { env + "_NUMBER" } else { env }
    }

    /// Sets a value-taking flag's placeholder from its kind of value, such as `<PORT>` or `<URL>`.
    /// Otherwise a one-word upstream placeholder such as `<COUNT>` stays, and a field-derived one
    /// such as `<MEMPOOL_SENDER_LIMIT>` becomes the last segment of the flag name.
    pub(crate) fn tidy_value_name(arg: Arg) -> Arg {
        let Some(long) = arg.get_long().filter(|_| arg.get_action().takes_values()) else {
            return arg;
        };
        let kind = Self::VALUE_NAMES.iter().find(|(flag, _)| *flag == long).map(|(_, name)| *name);
        let kind = kind.or_else(|| match long.rsplit(['.', '-']).next() {
            Some("port" | "tcp" | "udp") => Some("PORT"),
            Some("addr" | "ip") => Some("IP"),
            Some("rpc" | "beacon" | "url" | "urls" | "endpoint") => Some("URL"),
            Some("path" | "file") => Some("FILE"),
            Some("datadir") => Some("DIR"),
            Some("secs") => Some("SECONDS"),
            Some("ms") => Some("MILLISECONDS"),
            _ => None,
        });
        let one_word = |name: &str| name.chars().all(|c| c.is_ascii_uppercase());
        let name = match (kind, arg.get_value_names()) {
            (Some(kind), _) => kind.to_owned(),
            (None, Some([name])) if !one_word(name) => {
                long.rsplit('.').next().unwrap_or(long).to_uppercase().replace('-', "_")
            }
            (None, _) => return arg,
        };
        arg.value_name(name)
    }

    /// Applies the curated surface to the derived `base` command.
    pub(crate) fn apply(command: Command) -> Command {
        let command = command.mut_arg("base_chain", |arg| arg.hide(true));
        let metrics_interval = command
            .get_arguments()
            .find(|arg| arg.get_id() == "metrics_interval")
            .cloned()
            .map(|arg| Self::tidy_value_name(arg).global(false));
        let command = command.mut_arg("metrics_interval", |arg| arg.global(false).hide(true));
        let command = Self::map_args(command, |arg| {
            let renamed = arg
                .get_long()
                .and_then(|long| Self::ROOT_RENAMES.iter().find(|(old, _)| *old == long));
            Self::tidy_value_name(match renamed {
                Some((old, new)) => Self::rename(arg, old, new),
                None => arg,
            })
        });
        let command = Self::NODE_COMMANDS.into_iter().fold(command, |command, name| {
            command.mut_subcommand(name, |sub| {
                Self::map_args(sub.arg(Self::chain_arg()), |arg| {
                    let renamed = arg.get_long().and_then(|long| Self::renamed(name, long));
                    match renamed {
                        Some(new) => {
                            let old = arg.get_long().unwrap_or_default().to_owned();
                            Self::rename(arg, &old, &new)
                        }
                        None => arg,
                    }
                })
            })
        });
        let command = Self::CURATED_COMMANDS.into_iter().fold(command, |command, name| {
            command.mut_subcommand(name, |sub| Self::curate(sub, name))
        });
        let Some(metrics_interval) = metrics_interval else {
            return command;
        };
        let command =
            Self::STANDALONE_METRICS_COMMANDS.into_iter().fold(command, |command, name| {
                if command.find_subcommand(name).is_none() {
                    return command;
                }
                command.mut_subcommand(name, |sub| {
                    sub.arg(metrics_interval.clone().display_order(1000))
                })
            });
        Self::EXECUTION_COMMANDS.into_iter().fold(command, |command, name| {
            command.mut_subcommand(name, |sub| {
                sub.arg(metrics_interval.clone().hide(true).env(None::<&str>))
            })
        })
    }

    /// Builds the `--chain` argument attached to each node subcommand.
    pub(crate) fn chain_arg() -> Arg {
        Arg::new("chain")
            .long("chain")
            .short('c')
            .value_name("CHAIN")
            .env("BASE_CHAIN")
            .value_parser(clap::value_parser!(ChainArg))
            .display_order(0)
            .help(
                "Chain to run: `mainnet`, `sepolia`, `zeronet`, `dev`, a canonical name such as \
                 `base-sepolia`, an L2 chain ID, or a chain TOML file",
            )
    }

    /// Returns the subcommand `--chain` when it was supplied on the command line.
    pub(crate) fn subcommand_cli_chain(matches: &ArgMatches) -> Option<ChainArg> {
        let (name, sub_matches) = matches.subcommand()?;
        (Self::NODE_COMMANDS.contains(&name)
            && sub_matches.value_source("chain") == Some(ValueSource::CommandLine))
        .then(|| sub_matches.get_one::<ChainArg>("chain").cloned())
        .flatten()
    }

    /// Returns the subcommand `--metrics.interval` when it was supplied on the command line.
    pub(crate) fn subcommand_cli_metrics_interval(matches: &ArgMatches) -> Option<u64> {
        let (name, sub_matches) = matches.subcommand()?;
        (Self::STANDALONE_METRICS_COMMANDS.contains(&name)
            && sub_matches.value_source("metrics_interval") == Some(ValueSource::CommandLine))
        .then(|| sub_matches.get_one::<u64>("metrics_interval").copied())
        .flatten()
    }

    /// Applies `f` to every argument of a command.
    pub(crate) fn map_args(command: Command, f: impl Fn(Arg) -> Arg) -> Command {
        let ids: Vec<_> = command.get_arguments().map(|arg| arg.get_id().clone()).collect();
        ids.into_iter().fold(command, |command, id| command.mut_arg(id, &f))
    }

    /// Hides, annotates, and adds `--help-all` to one curated node command.
    ///
    /// clap orders help headings by the first argument carrying each heading and cannot reorder
    /// arguments in place, so the command is rebuilt with curated flags first, in
    /// [`Self::HEADINGS`] and table order.
    pub(crate) fn curate(command: Command, name: &'static str) -> Command {
        let command = Self::map_args(command, |arg| Self::curate_arg(arg, name));
        let mut args: Vec<Arg> = command.get_arguments().cloned().collect();
        args.sort_by_key(|arg| {
            let heading = arg.get_help_heading().unwrap_or(Self::DEFAULT_HEADING);
            arg.get_long()
                .and_then(|long| Self::curated_index(name, long))
                .and_then(|index| Some((Self::HEADINGS.iter().position(|h| *h == heading)?, index)))
                .unwrap_or((Self::HEADINGS.len(), 0))
        });
        let mut rebuilt = Command::new(command.get_name().to_owned());
        if let Some(about) = command.get_about() {
            rebuilt = rebuilt.about(about.clone());
        }
        if let Some(long_about) = command.get_long_about() {
            rebuilt = rebuilt.long_about(long_about.clone());
        }
        rebuilt
            .groups(command.get_groups().cloned())
            .args(args.into_iter().enumerate().map(|(order, arg)| arg.display_order(order)))
            .disable_help_flag(true)
            .arg(
                Arg::new("help")
                    .short('h')
                    .long("help")
                    .action(ArgAction::HelpShort)
                    .help("Print help")
                    .help_heading(None),
            )
            .arg(
                Arg::new("help_all")
                    .long("help-all")
                    .action(ArgAction::HelpLong)
                    .help("Print help, including advanced flags")
                    .help_heading(None),
            )
    }

    /// Applies visibility, heading, help, value name, and environment rules to one argument.
    pub(crate) fn curate_arg(arg: Arg, name: &str) -> Arg {
        let Some(long) = arg.get_long().map(str::to_owned) else {
            return arg.hide_short_help(true);
        };
        if !Self::supports(name, &long) {
            return arg.hide(true).env(None::<&str>);
        }
        if name == "mempool" && long == "tx-forwarding.enabled" {
            return arg.hide(true).env(None::<&str>).default_value("true");
        }
        if long == "metrics" {
            return arg.hide(true).env(None::<&str>);
        }
        let mut arg = Self::tidy_value_name(arg);
        if name == "mempool" && long.starts_with("tx-forwarding.") {
            // clap's `requires` ignores default values, so the always-on forwarding switch
            // cannot satisfy it.
            arg = arg.requires(Resettable::Reset);
        }
        if name == "mempool" && long == "tx-forwarding.builder-urls" {
            arg = arg.required(true);
        }
        if arg.get_env().is_none() {
            arg = arg.env(Self::derived_env(&long));
        }
        let curated = Self::NODE_FLAGS
            .iter()
            .chain(Self::command_flags(name).iter().copied().flatten())
            .find(|(flag, _)| *flag == long);
        let Some((_, heading)) = curated else {
            return arg.hide_short_help(true);
        };
        arg = arg.help_heading((*heading != Self::DEFAULT_HEADING).then_some(*heading));
        if let Some((_, help)) = Self::HELP.iter().find(|(flag, _)| *flag == long) {
            arg = arg.help(*help).long_help(None);
        }
        arg
    }

    /// Renames a flag, demoting the old spelling and any upstream aliases to hidden aliases and
    /// pointing examples in its help text at the new spelling.
    pub(crate) fn rename(arg: Arg, old: &str, new: &str) -> Arg {
        let aliases: Vec<String> = arg
            .get_all_aliases()
            .unwrap_or_default()
            .into_iter()
            .filter(|alias| *alias != new)
            .map(str::to_owned)
            .collect();
        let (old_flag, new_flag) = (format!("--{old}"), format!("--{new}"));
        let rewrite = |help: Option<&clap::builder::StyledStr>| {
            help.map(ToString::to_string)
                .filter(|help| help.contains(&old_flag))
                .map(|help| help.replace(&old_flag, &new_flag))
        };
        let (help, long_help) = (rewrite(arg.get_help()), rewrite(arg.get_long_help()));
        let mut arg = aliases
            .into_iter()
            .fold(arg.alias(None).long(new.to_owned()).alias(old.to_owned()), |arg, alias| {
                arg.alias(alias)
            });
        if let Some(help) = help {
            arg = arg.help(help);
        }
        if let Some(long_help) = long_help {
            arg = arg.long_help(long_help);
        }
        arg
    }

    /// Returns the long name a flag of a curated command is known by after renaming.
    pub(crate) fn canonical_long(name: &str, arg: &Arg) -> Option<String> {
        let long = arg.get_long()?;
        Some(Self::renamed(name, long).unwrap_or_else(|| long.to_owned()))
    }

    /// Returns whether a command-line token such as `--flag` or `-f` names `arg` of command `name`.
    pub(crate) fn names(name: &str, arg: &Arg, flag: &str) -> bool {
        let is_long = |long: &str| flag.strip_prefix("--") == Some(long);
        let mut short = flag.chars();
        arg.get_long().is_some_and(is_long)
            || Self::canonical_long(name, arg).is_some_and(|long| is_long(&long))
            || arg.get_all_aliases().unwrap_or_default().into_iter().any(is_long)
            || arg.get_short().is_some_and(|s| {
                short.next() == Some('-') && short.next() == Some(s) && short.next().is_none()
            })
    }

    /// Returns the name of the curated node command in `args` and every unsupported flag it
    /// passes, including unsupported flags whose environment variable is set, or `None` when
    /// there are none. `command` is the derived command before [`Self::apply`].
    pub(crate) fn unsupported_flags(
        command: &Command,
        args: &[OsString],
    ) -> Option<(&'static str, Vec<UnsupportedFlag>)> {
        let find_root_arg = |flag: &str| {
            command.get_arguments().find(|arg| {
                Self::names("base", arg, flag)
                    || Self::ROOT_RENAMES.iter().any(|(old, new)| {
                        arg.get_long() == Some(old) && flag.strip_prefix("--") == Some(new)
                    })
            })
        };
        // ponytail: clustered or attached short flags (`-ab`, `-a1`) reach clap unchanged, so a
        // root flag spelled that way could hide the subcommand. Pre-parse with clap if it matters.
        let mut position = None;
        let mut index = 1;
        let mut tokens = args.get(1..)?.iter().peekable();
        while let Some(token) = tokens.next() {
            let text = token.to_string_lossy();
            if text == "--" {
                break;
            }
            if !text.starts_with('-') {
                position = Some(index);
                break;
            }
            index += 1;
            let (flag, inline_value) =
                text.split_once('=').map_or((&*text, false), |(f, _)| (f, true));
            if let Some(arg) = find_root_arg(flag).filter(|_| !inline_value) {
                index += Self::skip_values(arg, &mut tokens);
            }
        }
        let position = position?;
        let token = args.get(position)?.to_str()?;
        let name = Self::CURATED_COMMANDS.into_iter().find(|name| *name == token)?;
        let sub_args: Vec<(&Arg, String, bool)> = command
            .find_subcommand(name)?
            .get_arguments()
            .filter_map(|arg| {
                let long = Self::canonical_long(name, arg)?;
                let supported = Self::supports(name, &long);
                Some((arg, long, supported))
            })
            .collect();

        let mut found: Vec<UnsupportedFlag> = sub_args
            .iter()
            .filter(|(_, _, supported)| !*supported)
            .filter_map(|(arg, long, _)| {
                let env = arg.get_env()?;
                std::env::var_os(env)?;
                Some(UnsupportedFlag {
                    long: long.clone(),
                    source: UnsupportedSource::Env(env.to_string_lossy().into_owned()),
                })
            })
            .collect();
        let mut rest = args[position + 1..].iter().peekable();
        while let Some(token) = rest.next() {
            if token == "--" {
                break;
            }
            let text = token.to_string_lossy();
            let (flag, inline_value) =
                text.split_once('=').map_or((&*text, false), |(f, _)| (f, true));
            if let Some((arg, long, supported)) =
                sub_args.iter().find(|(arg, _, _)| Self::names(name, arg, flag))
            {
                if !*supported {
                    let entry = UnsupportedFlag {
                        long: long.clone(),
                        source: UnsupportedSource::Cli(flag.to_owned()),
                    };
                    if !found.contains(&entry) {
                        found.push(entry);
                    }
                }
                if !inline_value {
                    Self::skip_values(arg, &mut rest);
                }
            } else if let Some(arg) =
                find_root_arg(flag).filter(|arg| arg.is_global_set() && !inline_value)
            {
                Self::skip_values(arg, &mut rest);
            }
        }
        (!found.is_empty()).then_some((name, found))
    }

    /// Builds the error that lists every unsupported flag passed to `base <name>`.
    pub(crate) fn unsupported_error(
        command: &mut Command,
        name: &str,
        flags: &[UnsupportedFlag],
    ) -> clap::Error {
        let lines: String =
            flags.iter().map(|flag| format!("\n  {}", flag.describe(name))).collect();
        let message = format!(
            "`base {name}` does not support these flags; remove them:{lines}\n\nRun `base {name} \
             --help-all` to list supported flags."
        );
        command.build();
        let Some(sub) = command.find_subcommand_mut(name) else {
            return command.error(ErrorKind::UnknownArgument, message);
        };
        sub.error(ErrorKind::UnknownArgument, message)
    }

    /// Advances `rest` past the values that `arg` takes after its flag token, and returns how
    /// many tokens it skipped.
    pub(crate) fn skip_values<'a>(
        arg: &Arg,
        rest: &mut Peekable<impl Iterator<Item = &'a OsString>>,
    ) -> usize {
        if !arg.get_action().takes_values() || arg.is_require_equals_set() {
            return 0;
        }
        let range = arg.get_num_args().unwrap_or_else(|| 1.into());
        let mut taken = 0;
        while taken < range.max_values()
            && rest.peek().is_some_and(|next| {
                arg.is_allow_hyphen_values_set() || !next.to_string_lossy().starts_with('-')
            })
        {
            rest.next();
            taken += 1;
        }
        taken
    }

    /// Rejects conflicting node arguments and removed environment variables such as
    /// `BASE_NODE_NETWORK`.
    pub(crate) fn validate(command: &mut Command, matches: &ArgMatches) -> Result<(), clap::Error> {
        let Some((name, sub_matches)) = matches.subcommand() else {
            return Ok(());
        };
        let Some(sub) = command.find_subcommand_mut(name) else {
            return Ok(());
        };
        let from_cli = |matches: &ArgMatches, id: &str| {
            matches.value_source(id) == Some(ValueSource::CommandLine)
        };
        if Self::STANDALONE_METRICS_COMMANDS.contains(&name)
            && from_cli(matches, "metrics_interval")
            && from_cli(sub_matches, "metrics_interval")
        {
            return Err(sub.error(
                ErrorKind::ArgumentConflict,
                format!(
                    "`--metrics.interval` was given both before and after `{name}`; pass it once"
                ),
            ));
        }
        if !Self::NODE_COMMANDS.contains(&name) {
            return Ok(());
        }
        if std::env::var_os("BASE_NODE_NETWORK").is_some_and(|value| !value.is_empty()) {
            return Err(sub.error(
                ErrorKind::UnknownArgument,
                "`BASE_NODE_NETWORK` is not supported by `base`; use `--chain` or `BASE_CHAIN`",
            ));
        }
        if from_cli(matches, "base_chain") && from_cli(sub_matches, "chain") {
            return Err(sub.error(
                ErrorKind::ArgumentConflict,
                format!("`--chain` was given both before and after `{name}`; pass it once"),
            ));
        }
        if Self::EXECUTION_COMMANDS.contains(&name) {
            let interval_from_cli =
                from_cli(matches, "metrics_interval") || from_cli(sub_matches, "metrics_interval");
            let interval_from_env =
                matches.value_source("metrics_interval") == Some(ValueSource::EnvVariable);
            if interval_from_cli || interval_from_env {
                let flag = if interval_from_cli {
                    "`--metrics.interval`"
                } else {
                    "`--metrics.interval` (from env `BASE_NODE_METRICS_INTERVAL`)"
                };
                return Err(sub.error(
                    ErrorKind::UnknownArgument,
                    format!(
                        "{flag} is not supported on `base {name}`; embedded execution nodes \
                         collect metrics on scrape"
                    ),
                ));
            }
        }
        if Self::EXECUTION_COMMANDS.contains(&name)
            && matches.get_flag("metrics_enabled")
            && sub_matches.contains_id("prometheus")
            && sub_matches.value_source("prometheus").is_some()
        {
            return Err(sub.error(
                ErrorKind::ArgumentConflict,
                "cannot combine `--metrics.enabled` with `--metrics`; use `--metrics.enabled` \
                 with `--metrics.addr` and `--metrics.port`",
            ));
        }
        Ok(())
    }
}

/// How an unsupported flag was supplied to a curated node command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnsupportedSource {
    /// Passed on the command line under this flag spelling (for example `--rpc.jwtsecret`).
    Cli(String),
    /// Set through this environment variable.
    Env(String),
}

/// A flag a curated node command rejects because it is outside the supported surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnsupportedFlag {
    /// Canonical long name of the flag after Base renames.
    pub(crate) long: String,
    /// Where the flag was supplied.
    pub(crate) source: UnsupportedSource,
}

impl UnsupportedFlag {
    /// Describes the flag for `base <command>`, including where it was set and why it is
    /// unsupported or which other curated commands support it.
    pub(crate) fn describe(&self, command: &str) -> String {
        let canonical = format!("--{}", self.long);
        let others: Vec<String> = CliSurface::CURATED_COMMANDS
            .into_iter()
            .filter(|name| *name != command && CliSurface::supports(name, &self.long))
            .map(|name| format!("`base {name}`"))
            .collect();
        let shown = match &self.source {
            UnsupportedSource::Env(env) => format!("{canonical} (from env {env})"),
            UnsupportedSource::Cli(passed)
                if passed != &canonical && (!passed.starts_with("--") || !others.is_empty()) =>
            {
                format!("{passed} ({canonical})")
            }
            UnsupportedSource::Cli(passed) => passed.clone(),
        };
        let reason = if CliSurface::INTEGRATED_COMMANDS.contains(&command)
            && CliSurface::UNSUPPORTED.contains(&self.long.as_str())
        {
            ": consensus calls the embedded execution node's Engine API in memory".to_owned()
        } else {
            match others.as_slice() {
                [] => String::new(),
                [only] => format!(": supported on {only}"),
                [first, second] => format!(": supported on {first} and {second}"),
                [init @ .., last] => format!(": supported on {}, and {last}", init.join(", ")),
            }
        };
        format!("{shown}{reason}")
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::PathBuf, process::Command as Process};

    use base_execution_chainspec::BaseChainSpec;
    use clap::CommandFactory;

    use super::*;
    use crate::{cli::BaseCli, commands::BaseCommand};

    const L1_ARGS: [&str; 4] =
        ["--l1.rpc", "http://localhost:8545", "--l1.beacon", "http://localhost:5052"];
    const ENV_CHILD_TEST: &str = "surface::tests::env_values_set_defaults_but_not_cli_child";
    const UNSUPPORTED_ENV_CHILD_TEST: &str =
        "surface::tests::rejects_unsupported_flags_set_through_env_child";
    const NETWORK_ENV_CHILD_TEST: &str = "surface::tests::rejects_base_node_network_env_child";
    const METRICS_INTERVAL_ENV_CHILD_TEST: &str =
        "surface::tests::rejects_metrics_interval_env_on_execution_commands_child";

    fn curated() -> Command {
        let mut command = CliSurface::apply(BaseCli::command());
        command.build();
        command
    }

    fn longs(command: &Command, name: &str) -> HashSet<String> {
        command
            .find_subcommand(name)
            .unwrap()
            .get_arguments()
            .filter_map(Arg::get_long)
            .map(str::to_owned)
            .collect()
    }

    fn parse(args: &[&str]) -> Result<BaseCli, clap::Error> {
        BaseCli::try_parse_curated(args.iter().copied().chain(L1_ARGS))
    }

    fn rejection(args: &[&str]) -> String {
        let error = parse(args).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument, "{error}");
        error.to_string()
    }

    fn run_child(test: &str, env: &[(&str, &str)]) {
        let output = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored"])
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child env test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn surface_tables_name_existing_flags() {
        let command = curated();
        for name in CliSurface::CURATED_COMMANDS {
            let flags = longs(&command, name);
            let curated = CliSurface::NODE_FLAGS
                .iter()
                .chain(CliSurface::command_flags(name).iter().copied().flatten());
            let unsupported: &[&str] = if CliSurface::INTEGRATED_COMMANDS.contains(&name) {
                CliSurface::UNSUPPORTED
            } else {
                &[]
            };
            let advanced = unsupported
                .iter()
                .chain(CliSurface::command_advanced_flags(name).iter().copied().flatten());
            for flag in curated.map(|(flag, _)| flag).chain(advanced) {
                assert!(flags.contains(*flag), "missing `base {name}` --{flag}");
            }
        }
        let all_node_longs: Vec<HashSet<String>> =
            CliSurface::NODE_COMMANDS.into_iter().map(|name| longs(&command, name)).collect();
        let consensus = longs(&command, "consensus");
        for (_, new) in CliSurface::RENAMES.iter().chain(CliSurface::EXECUTION_RENAMES) {
            assert!(all_node_longs.iter().any(|flags| flags.contains(*new)), "missing --{new}");
        }
        for (_, new) in CliSurface::CONSENSUS_RENAMES {
            assert!(consensus.contains(*new), "missing `base consensus` --{new}");
        }
        for (_, new) in CliSurface::ROOT_RENAMES {
            assert!(command.get_arguments().any(|arg| arg.get_long() == Some(new)), "--{new}");
        }

        let curated: HashSet<_> = CliSurface::NODE_FLAGS
            .iter()
            .chain(CliSurface::EXECUTION_FLAGS)
            .chain(CliSurface::EXECUTION_ENGINE_FLAGS)
            .chain(CliSurface::CONSENSUS_FLAGS)
            .chain(CliSurface::CONSENSUS_P2P_FLAGS)
            .chain(CliSurface::CONSENSUS_ONLY_FLAGS)
            .chain(CliSurface::FOLLOW_FLAGS)
            .chain(CliSurface::PROOFS_FLAGS)
            .chain(CliSurface::SEQUENCER_FLAGS)
            .chain(CliSurface::MEMPOOL_FLAGS)
            .map(|(flag, _)| *flag)
            .collect();
        for (flag, _) in CliSurface::HELP.iter().chain(CliSurface::VALUE_NAMES) {
            assert!(curated.contains(flag), "override for uncurated --{flag}");
        }
    }

    #[test]
    fn env_vars_are_unique_per_command() {
        let command = curated();
        for name in CliSurface::NODE_COMMANDS {
            let mut seen = HashSet::new();
            for arg in command.find_subcommand(name).unwrap().get_arguments() {
                if let Some(env) = arg.get_env() {
                    assert!(seen.insert(env.to_owned()), "duplicate env {env:?} on `base {name}`");
                }
            }
        }
    }

    #[test]
    fn short_help_lists_only_curated_flags() {
        let mut command = curated();
        let rpc = command.find_subcommand_mut("rpc").unwrap();

        let help = rpc.render_help().to_string();
        assert!(help.contains("--l1.rpc"));
        assert!(help.contains("--consensus.rpc.port"));
        assert!(help.contains("--metrics.enabled"));
        assert!(help.contains("--metrics.addr"));
        assert!(!help.contains("--metrics <"));
        assert!(!help.contains("--metrics.interval"));
        assert!(!help.contains("--execution.metrics"));
        assert!(!help.contains("--engine.persistence-threshold"));
        assert!(!help.contains("--shadow-indexer.db-password"));
        assert!(!help.contains("--authrpc.port"));

        let help_all = rpc.render_long_help().to_string();
        assert!(help_all.contains("--execution.rpc.gascap"));
        assert!(!help_all.contains("--metrics <"));
        assert!(!help_all.contains("--metrics.interval"));
        assert!(!help_all.contains("--execution.metrics"));
        assert!(!help_all.contains("--txpool.max-account-slots"));
        assert!(!help_all.contains("--engine.persistence-threshold"));
        assert!(!help_all.contains("--authrpc.port"));

        let mempool = command.find_subcommand_mut("mempool").unwrap();
        assert!(mempool.render_help().to_string().contains("--tx-forwarding.builder-urls <URL>"));
        let help_all = mempool.render_long_help().to_string();
        assert!(help_all.contains("--txpool.max-account-slots"));
        assert!(!help_all.contains("--tx-forwarding.enabled"));

        let follow = command.find_subcommand_mut("follow").unwrap();
        let help = follow.render_help().to_string();
        assert!(help.contains("--follow.source-rpc <URL>"));
        assert!(help.contains("--follow.local-rpc <URL>"));
        assert!(help.contains("--proofs-history.storage-path <DIR>"));
        assert!(!help.contains("--follow.insert-delay-ms"));
        assert!(!help.contains("--engine.persistence-threshold"));
        let help_all = follow.render_long_help().to_string();
        assert!(help_all.contains("--follow.insert-delay-ms"));
        assert!(help_all.contains("--proofs-history.prune-interval"));
        assert!(!help_all.contains("--authrpc.port"));

        let execution = command.find_subcommand_mut("execution").unwrap();
        let help = execution.render_help().to_string();
        assert!(help.contains("--authrpc.port <PORT>"));
        assert!(help.contains("--authrpc.jwtsecret <FILE>"));
        assert!(help.contains("--proofs-history.storage-path <DIR>"));
        assert!(!help.contains("--engine.persistence-threshold"));
        let help_all = execution.render_long_help().to_string();
        assert!(help_all.contains("--auth-ipc.path"));
        assert!(!help_all.contains("--engine.persistence-threshold"));

        let consensus = command.find_subcommand_mut("consensus").unwrap();
        let help = consensus.render_help().to_string();
        assert!(help.contains("--l2.engine.rpc <URL>"));
        assert!(help.contains("--l2.engine.jwt-secret <FILE>"));
        assert!(help.contains("--consensus.rpc.port <PORT>"));
        assert!(help.contains("--metrics.interval"));
        assert!(!help.contains("no-bootstore"));
        let help_all = consensus.render_long_help().to_string();
        assert!(help_all.contains("--l2.engine.timeout"));
        assert!(help_all.contains("--l2.trust-rpc"));
        assert!(!help_all.contains("no-bootstore"));
    }

    #[test]
    fn accepts_advanced_flags() {
        assert!(parse(&["base", "sequencer", "--txpool.max-account-slots", "32"]).is_ok());
        assert!(parse(&["base", "rpc", "--enable-metering"]).is_ok());
        let journal = [
            "base",
            "rpc",
            "--transaction-event-journal.enabled",
            "--transaction-event-journal.path",
            "/data/events.jsonl",
        ];
        assert!(parse(&journal).is_ok());
        assert!(parse(&["base", "sequencer", "--sequencer.l1-confs", "4"]).is_ok());
    }

    #[test]
    fn rejects_every_flag_outside_the_supported_surface() {
        let error = rejection(&[
            "base",
            "rpc",
            "--engine.persistence-threshold",
            "4",
            "--auth-ipc.path=/data/engine.ipc",
            "--disable-dns-discovery",
            "--disable-dns-discovery",
            "--rpc.jwtsecret",
            "/data/jwt.hex",
            "--consensus.rpc.port",
            "9546",
        ]);
        for flag in [
            "--engine.persistence-threshold",
            "--auth-ipc.path",
            "--disable-dns-discovery",
            "--rpc.jwtsecret",
        ] {
            assert!(error.contains(flag), "{error}");
        }
        assert_eq!(error.matches("--disable-dns-discovery").count(), 1, "{error}");
        assert!(!error.contains("execution.rpc.jwtsecret"), "{error}");
        assert!(!error.contains("consensus.rpc.port"), "{error}");
        assert!(error.contains("base rpc --help-all"), "{error}");
    }

    #[test]
    fn curates_only_the_parsed_subcommand() {
        let bootnode: Vec<OsString> =
            ["base", "bootnode", "--p2p.no-bootstore", "--l2.config-file", "/rollup.json"]
                .map(OsString::from)
                .into();
        assert!(CliSurface::unsupported_flags(&BaseCli::command(), &bootnode).is_none());

        let consensus: Vec<OsString> = [
            "base",
            "consensus",
            "--mode",
            "sequencer",
            "--l2-engine-jwt-secret",
            "/jwt.hex",
            "--checkpoint.path",
            "/data/checkpoint",
        ]
        .map(OsString::from)
        .into();
        assert!(CliSurface::unsupported_flags(&BaseCli::command(), &consensus).is_none());

        let rpc: Vec<OsString> =
            ["base", "--logs.file.directory", "rpc", "rpc", "--engine.persistence-threshold", "4"]
                .map(OsString::from)
                .into();
        let unsupported = CliSurface::unsupported_flags(&BaseCli::command(), &rpc);
        let flag = UnsupportedFlag {
            long: "engine.persistence-threshold".to_owned(),
            source: UnsupportedSource::Cli("--engine.persistence-threshold".to_owned()),
        };
        assert_eq!(unsupported, Some(("rpc", vec![flag])));

        assert!(parse(&["base", "--logs.file.directory=rpc", "rpc"]).is_ok());
        let error = rejection(&["base", "rpc", "--datadir", "--authrpc.port", "8551"]);
        assert!(error.contains("--authrpc.port"), "{error}");
    }

    #[test]
    fn accepts_flags_operators_set_through_env() {
        parse(&["base", "rpc", "--l1.trust-rpc"]).unwrap();
        parse(&[
            "base",
            "sequencer",
            "--p2p.signer.endpoint",
            "http://signer:8080",
            "--p2p.signer.address",
            "0x4242424242424242424242424242424242424242",
            "--p2p.signer.tls.ca",
            "/tls/ca.pem",
            "--conductor.rpc.timeout",
            "5",
            "--sequencer.l1-rpc-timeout-ms",
            "500",
        ])
        .unwrap();
    }

    #[test]
    fn builder_and_txpool_safety_flags_reach_the_config() {
        let cli = parse(&[
            "base",
            "sequencer",
            "--builder.max-uncompressed-block-size",
            "1000",
            "--builder.predicate-eval-hard-cutoff-ms",
            "25",
            "--txpool.max-inflight-delegated-slots",
            "7",
            "--rollup.mempool-payer-limit",
            "8",
            "--rollup.validity-dormancy",
            "pool",
            "--sequencer.isolated",
            "--checkpoint.path",
            "/data/checkpoint",
        ])
        .unwrap();
        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };
        assert!(sequencer.consensus.sequencer_flags.isolated);
        assert_eq!(sequencer.consensus.checkpoint_path, Some(PathBuf::from("/data/checkpoint")));
        assert_eq!(sequencer.builder.max_uncompressed_block_size, Some(1000));
        assert_eq!(sequencer.builder.predicate_eval_hard_cutoff_ms, 25);
        assert_eq!(sequencer.builder.rollup_args.max_inflight_delegated_slots, 7);
        assert_eq!(sequencer.builder.rollup_args.mempool_payer_limit, 8);
        assert_eq!(sequencer.builder.rollup_args.validity_dormancy.to_string(), "pool");

        let cli = parse(&[
            "base",
            "mempool",
            "--txpool.payer-limit",
            "7",
            "--tx-forwarding.builder-urls",
            "http://builder:8545",
            "--tx-forwarding.batch-size",
            "10",
        ])
        .unwrap();
        let BaseCommand::Mempool(mempool) = cli.command else {
            panic!("expected mempool command");
        };
        assert_eq!(mempool.execution.standard.rollup_args.mempool_payer_limit, 7);
        let rpc = mempool.execution.into_launch_config(BaseChainSpec::devnet().into()).standard.rpc;
        assert!(rpc.enable_tx_forwarding);
        assert_eq!(rpc.builder_rpc_urls.len(), 1);
        assert_eq!(rpc.tx_forwarding_batch_size, 10);
    }

    #[test]
    fn follow_supports_proofs_history_and_rejects_unsupported_flags() {
        let cli = parse(&[
            "base",
            "follow",
            "--follow.source-rpc",
            "http://source-l2:8545",
            "--follow.local-rpc",
            "http://localhost:8546",
            "--follow.proofs",
            "--follow.insert-delay-ms",
            "50",
            "--proofs-history",
            "--proofs-history.storage-path",
            "/data/proofs",
            "--proofs-history.rocksdb.block-cache-size-mib",
            "256",
        ])
        .unwrap();
        let BaseCommand::Follow(follow) = cli.command else {
            panic!("expected follow command");
        };
        assert_eq!(follow.follow.source_l2_rpc.as_str(), "http://source-l2:8545/");
        assert_eq!(follow.follow.l2_rpc_url.as_str(), "http://localhost:8546/");
        assert!(follow.follow.proofs);
        assert!(follow.execution.standard.rollup_args.proofs_history);
        assert_eq!(
            follow.execution.standard.rollup_args.proofs_history_storage_path,
            Some(PathBuf::from("/data/proofs"))
        );

        let error = rejection(&[
            "base",
            "follow",
            "--follow.source-rpc",
            "http://source-l2:8545",
            "--authrpc.port",
            "8551",
            "--engine.persistence-threshold",
            "4",
        ]);
        assert!(error.contains("--authrpc.port: consensus calls"), "{error}");
        assert!(error.contains("--engine.persistence-threshold"), "{error}");

        let rpc_error = rejection(&["base", "rpc", "--proofs-history"]);
        assert!(
            rpc_error.contains("--proofs-history: supported on `base follow` and `base execution`"),
            "{rpc_error}"
        );
    }

    #[test]
    fn execution_and_consensus_support_engine_api_and_reject_unsupported_flags() {
        let cli = BaseCli::try_parse_curated([
            "base",
            "execution",
            "--authrpc.port",
            "8552",
            "--authrpc.jwtsecret",
            "/tmp/jwt.hex",
            "--proofs-history",
            "--proofs-history.storage-path",
            "/data/proofs",
        ])
        .unwrap();
        let BaseCommand::Execution(execution) = cli.command else {
            panic!("expected execution command");
        };
        assert_eq!(execution.execution.node.rpc.auth_port, 8552);
        assert!(execution.execution.standard.rollup_args.proofs_history);

        let error = BaseCli::try_parse_curated([
            "base",
            "execution",
            "--engine.persistence-threshold",
            "4",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument, "{error}");
        assert!(error.to_string().contains("--engine.persistence-threshold"), "{error}");

        let cli = parse(&[
            "base",
            "consensus",
            "--mode",
            "sequencer",
            "--l2.engine.rpc",
            "http://127.0.0.1:8551",
            "--l2.engine.jwt-secret",
            "/tmp/jwt.hex",
            "--l2.trust-rpc",
            "--consensus.rpc.port",
            "9546",
        ])
        .unwrap();
        let BaseCommand::Consensus(consensus) = cli.command else {
            panic!("expected consensus command");
        };
        assert_eq!(consensus.consensus.rpc_flags.listen_port, 9546);
        assert!(consensus.consensus.l2_client_args.l2_trust_rpc);

        let error = rejection(&[
            "base",
            "consensus",
            "--l2.engine.rpc",
            "http://127.0.0.1:8551",
            "--p2p.no-bootstore",
        ]);
        assert!(error.contains("--p2p.no-bootstore"), "{error}");
    }

    #[test]
    fn rpc_rejects_pool_and_forwarding_flags() {
        let error = rejection(&[
            "base",
            "rpc",
            "--txpool.payer-limit",
            "7",
            "--rollup.validity-pool-max-count",
            "5",
            "--enable-tx-forwarding",
            "--builder-rpc-urls",
            "http://builder:8545",
        ]);
        for line in [
            "--txpool.payer-limit: supported on `base mempool` and `base sequencer`",
            "--rollup.validity-pool-max-count (--txpool.validity-pool-max-count): supported on `base mempool` and `base sequencer`",
            "--enable-tx-forwarding (--tx-forwarding.enabled): supported on `base mempool`",
            "--builder-rpc-urls (--tx-forwarding.builder-urls): supported on `base mempool`",
        ] {
            assert!(error.contains(line), "{error}");
        }
    }

    #[test]
    fn mempool_requires_builder_urls() {
        let error = parse(&["base", "mempool"]).unwrap_err().to_string();
        assert!(error.contains("--tx-forwarding.builder-urls"), "{error}");
        assert!(
            parse(&[
                "base",
                "mempool",
                "--enable-tx-forwarding",
                "--builder-rpc-urls",
                "http://builder:8545"
            ])
            .is_ok()
        );
    }

    #[test]
    fn short_help_lists_headings_in_curated_order() {
        let mut command = curated();
        for name in CliSurface::CURATED_COMMANDS {
            let help = command.find_subcommand_mut(name).unwrap().render_help().to_string();
            let curated: Vec<_> = CliSurface::NODE_FLAGS
                .iter()
                .chain(CliSurface::command_flags(name).iter().copied().flatten())
                .map(|(_, heading)| *heading)
                .collect();
            let positions: Vec<usize> = CliSurface::HEADINGS[1..]
                .iter()
                .filter(|heading| curated.contains(heading))
                .map(|heading| help.find(&format!("{heading}:")).expect(heading))
                .collect();
            assert!(positions.is_sorted(), "{help}");
            if CliSurface::EXECUTION_COMMANDS.contains(&name) {
                assert!(help.contains("--execution.rpc.http.port <PORT>"), "{help}");
            } else {
                assert!(help.contains("--consensus.rpc.port <PORT>"), "{help}");
            }
        }
    }

    #[test]
    fn global_flags_stay_supported() {
        assert!(parse(&["base", "rpc", "-vvv", "--logs.stdout.format", "json"]).is_ok());
    }

    #[test]
    fn renamed_flags_accept_new_and_old_spellings() {
        for args in
            [["base", "rpc", "--consensus.rpc.port", "9546"], ["base", "rpc", "--rpc.port", "9546"]]
        {
            let BaseCommand::Rpc(rpc) = parse(&args).unwrap().command else {
                panic!("expected rpc command");
            };
            assert_eq!(rpc.consensus.rpc_flags.listen_port, 9546);
        }
        for flag in ["--execution.rpc.http.port", "--http.port"] {
            let BaseCommand::Rpc(rpc) = parse(&["base", "rpc", flag, "8600"]).unwrap().command
            else {
                panic!("expected rpc command");
            };
            assert_eq!(rpc.execution.node.rpc.http_port, 8600);
        }

        let cli = BaseCli::try_parse_curated([
            "base",
            "rpc",
            "--l1-eth-rpc",
            "http://old:8545",
            "--l1-beacon",
            "http://old:5052",
            "--execution.rpc.min-suggested-priority-fee",
            "2000000",
        ])
        .unwrap();
        let BaseCommand::Rpc(rpc) = cli.command else {
            panic!("expected rpc command");
        };
        assert_eq!(rpc.consensus.l1_rpc_args.l1_eth_rpc.as_str(), "http://old:8545/");
        assert_eq!(rpc.execution.standard.rollup_args.min_suggested_priority_fee, 2_000_000);

        for (source_flag, local_flag) in
            [("--follow.source-rpc", "--follow.local-rpc"), ("--source-l2-rpc", "--l2-rpc-url")]
        {
            let BaseCommand::Follow(follow) = parse(&[
                "base",
                "follow",
                source_flag,
                "http://source:8545",
                local_flag,
                "http://local:8545",
            ])
            .unwrap()
            .command
            else {
                panic!("expected follow command");
            };
            assert_eq!(follow.follow.source_l2_rpc.as_str(), "http://source:8545/");
            assert_eq!(follow.follow.l2_rpc_url.as_str(), "http://local:8545/");
        }

        for (seq_flag, header_flag) in [
            ("--execution.rpc.sequencer", "--execution.rpc.sequencer-headers"),
            ("--rollup.sequencer", "--rollup.sequencer-headers"),
        ] {
            let BaseCommand::Sequencer(seq) =
                parse(&["base", "sequencer", seq_flag, "http://seq:8545", header_flag, "x-test=1"])
                    .unwrap()
                    .command
            else {
                panic!("expected sequencer command");
            };
            assert_eq!(seq.builder.rollup_args.sequencer.as_deref(), Some("http://seq:8545"));
            assert_eq!(seq.builder.rollup_args.sequencer_headers, vec!["x-test=1"]);
        }
    }

    #[test]
    fn rejects_flags_that_do_not_apply_in_process() {
        for (args, expected) in [
            (&["base", "rpc", "--authrpc.port", "8551"][..], "--authrpc.port: consensus calls"),
            (
                &["base", "rpc", "--l2.engine.jwt-secret", "/jwt.hex"],
                "--l2.engine.jwt-secret: consensus calls",
            ),
            (
                &["base", "rpc", "--l2-engine-jwt-secret", "/jwt.hex"],
                "--l2-engine-jwt-secret (--l2.engine.jwt-secret): consensus calls",
            ),
            (
                &["base", "sequencer", "--disable-auth-server"],
                "--disable-auth-server: consensus calls",
            ),
        ] {
            let error = rejection(args);
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn bootnode_accepts_renamed_flags() {
        let cli =
            BaseCli::try_parse_curated(["base", "bootnode", "--l2.config-file", "/rollup.json"])
                .unwrap();

        let BaseCommand::Bootnode(bootnode) = cli.command else {
            panic!("expected bootnode command");
        };
        assert_eq!(bootnode.l2_config.l2_config_file, Some(PathBuf::from("/rollup.json")));
    }

    #[test]
    fn rejects_chain_before_and_after_node_command() {
        let err =
            BaseCli::try_parse_curated(["base", "-c", "mainnet", "bootnode", "-c", "sepolia"])
                .unwrap_err();

        assert!(err.to_string().contains("pass it once"), "{err}");
    }

    #[test]
    fn env_values_set_defaults_but_not_cli() {
        run_child(
            ENV_CHILD_TEST,
            &[
                ("BASE_CHAIN", "mainnet"),
                ("BASE_NODE_PORT", "tcp://10.0.0.1:30303"),
                ("BASE_EXECUTION_RPC_HTTP_PORT_NUMBER", "8600"),
                ("BASE_EXECUTION_RPC_HTTP_PORT", "tcp://10.0.0.1:8545"),
            ],
        );
    }

    #[test]
    #[ignore = "spawned by env_values_set_defaults_but_not_cli with isolated process env"]
    fn env_values_set_defaults_but_not_cli_child() {
        let cli = parse(&["base", "--chain", "sepolia", "rpc"]).unwrap();
        assert_eq!(cli.chain, Some(ChainArg::BuiltIn("sepolia".to_owned())));

        let cli = parse(&["base", "rpc", "--chain", "sepolia"]).unwrap();
        assert_eq!(cli.chain, Some(ChainArg::BuiltIn("sepolia".to_owned())));

        let cli = parse(&["base", "rpc"]).unwrap();
        assert_eq!(cli.chain, Some(ChainArg::BuiltIn("mainnet".to_owned())));
        let BaseCommand::Rpc(rpc) = cli.command else {
            panic!("expected rpc command");
        };
        assert_eq!(rpc.execution.node.rpc.http_port, 8600);
    }

    #[test]
    fn rejects_unsupported_flags_set_through_env() {
        run_child(
            UNSUPPORTED_ENV_CHILD_TEST,
            &[
                ("BASE_NODE_L2_ENGINE_AUTH", "/tmp/jwt.hex"),
                ("BASE_NODE_L1_RPC_TIMEOUT_MS", "not-a-number"),
            ],
        );
    }

    #[test]
    #[ignore = "spawned by rejects_unsupported_flags_set_through_env with isolated process env"]
    fn rejects_unsupported_flags_set_through_env_child() {
        for help in ["-h", "--help", "--help-all"] {
            let error = BaseCli::try_parse_curated(["base", "rpc", help]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::DisplayHelp, "{error}");
        }
        let error = rejection(&["base", "rpc"]);
        for text in [
            "--l1.rpc-timeout-ms (from env BASE_NODE_L1_RPC_TIMEOUT_MS)",
            "BASE_NODE_L2_ENGINE_AUTH",
        ] {
            assert!(error.contains(text), "{error}");
        }
    }

    #[test]
    fn rejects_base_node_network_env() {
        run_child(NETWORK_ENV_CHILD_TEST, &[("BASE_NODE_NETWORK", "84532")]);
    }

    #[test]
    #[ignore = "spawned by rejects_base_node_network_env with isolated process env"]
    fn rejects_base_node_network_env_child() {
        let help = BaseCli::try_parse_curated(["base", "rpc", "-h"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp, "{help}");

        let error = parse(&["base", "rpc"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument, "{error}");
        assert!(error.to_string().contains("BASE_NODE_NETWORK"), "{error}");
        assert!(error.to_string().contains("BASE_CHAIN"), "{error}");
    }

    #[test]
    fn unified_metrics_flags_configure_execution_prometheus_and_reject_conflicts() {
        let cli = parse(&[
            "base",
            "rpc",
            "--metrics.enabled",
            "--metrics.addr",
            "127.0.0.1",
            "--metrics.port",
            "9091",
            "--execution.p2p.addr",
            "0.0.0.0",
        ])
        .unwrap();
        let BaseCommand::Rpc(rpc) = cli.command else {
            panic!("expected rpc command");
        };
        assert_eq!(rpc.execution.node.metrics.prometheus, Some("127.0.0.1:9091".parse().unwrap()));
        assert_eq!(rpc.execution.node.network.addr, std::net::IpAddr::from([0, 0, 0, 0]));

        let legacy = parse(&["base", "rpc", "--metrics", "127.0.0.1:8090"]).unwrap();
        let BaseCommand::Rpc(rpc) = legacy.command else {
            panic!("expected rpc command");
        };
        assert_eq!(rpc.execution.node.metrics.prometheus, Some("127.0.0.1:8090".parse().unwrap()));

        let removed = parse(&["base", "rpc", "--execution.metrics", "127.0.0.1:8090"]).unwrap_err();
        assert_eq!(removed.kind(), ErrorKind::UnknownArgument, "{removed}");

        let conflict = parse(&["base", "rpc", "--metrics.enabled", "--metrics", "127.0.0.1:8090"])
            .unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::ArgumentConflict, "{conflict}");
        assert!(conflict.to_string().contains("--metrics.enabled"), "{conflict}");

        for args in [
            ["base", "rpc", "--metrics.interval", "15"],
            ["base", "--metrics.interval", "15", "rpc"],
        ] {
            let err = parse(&args).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::UnknownArgument, "{err}");
            assert!(err.to_string().contains("--metrics.interval"), "{err}");
            assert!(err.to_string().contains("collect metrics on scrape"), "{err}");
        }

        for args in [
            [
                "base",
                "consensus",
                "--l2.engine.rpc",
                "http://localhost:8551",
                "--metrics.interval",
                "15",
            ],
            [
                "base",
                "--metrics.interval",
                "15",
                "consensus",
                "--l2.engine.rpc",
                "http://localhost:8551",
            ],
        ] {
            let cli = parse(&args).unwrap();
            assert_eq!(cli.metrics.interval, 15);
        }

        let dup_interval = parse(&[
            "base",
            "--metrics.interval",
            "10",
            "consensus",
            "--l2.engine.rpc",
            "http://localhost:8551",
            "--metrics.interval",
            "20",
        ])
        .unwrap_err();
        assert_eq!(dup_interval.kind(), ErrorKind::ArgumentConflict, "{dup_interval}");
        assert!(dup_interval.to_string().contains("--metrics.interval"), "{dup_interval}");
    }

    #[test]
    fn rejects_metrics_interval_env_on_execution_commands() {
        run_child(METRICS_INTERVAL_ENV_CHILD_TEST, &[("BASE_NODE_METRICS_INTERVAL", "15")]);
    }

    #[test]
    #[ignore = "spawned by rejects_metrics_interval_env_on_execution_commands with isolated process env"]
    fn rejects_metrics_interval_env_on_execution_commands_child() {
        let help = BaseCli::try_parse_curated(["base", "rpc", "-h"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp, "{help}");

        let error = parse(&["base", "rpc"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument, "{error}");
        assert!(error.to_string().contains("BASE_NODE_METRICS_INTERVAL"), "{error}");

        let consensus =
            parse(&["base", "consensus", "--l2.engine.rpc", "http://localhost:8551"]).unwrap();
        assert_eq!(consensus.metrics.interval, 15);

        let override_cli = parse(&[
            "base",
            "consensus",
            "--l2.engine.rpc",
            "http://localhost:8551",
            "--metrics.interval",
            "5",
        ])
        .unwrap();
        assert_eq!(override_cli.metrics.interval, 5);
    }
}
