//! Drives a real challenger binary against a throwaway fork of the target L1.

use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroU64,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use alloy_consensus::Transaction as _;
use alloy_node_bindings::{Anvil, AnvilInstance};
use alloy_primitives::{Address, B256, Bytes, U256, hex};
use alloy_provider::{Provider, RootProvider, network::TransactionResponse as _};
use alloy_rpc_types_eth::BlockNumberOrTag;
use alloy_signer_local::PrivateKeySigner;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, DelayedWETHClient, DelayedWETHContractClient,
    DisputeGameFactoryClient, DisputeGameFactoryContractClient, GameStatus,
    decode_dispute_calldata, describe_revert, encode_nullify_calldata,
};
use base_proof_rpc::L2HttpProvider;
use base_proof_submission::{AggregateProofSubmitter, ProofSubmissionError};
use base_prover_service_protocol::{SnarkPlonkProofRequest, ZkBackend, ZkProofRequest, ZkVm};
use base_tx_manager::{
    NoopTxMetrics, SignerConfig, SimpleTxManager, TxCandidate, TxManager, TxManagerConfig,
    TxManagerError,
};
use base_zk_fork_dispute::{Checkpoint, Config as ForkConfig};
use clap::Parser;
use eyre::{Context, Result, bail, ensure, eyre};
use tracing::{debug, info, warn};
use url::Url;

use crate::{
    BondStorage, Unavailable,
    config::{Config, MockFault, ProverMode, Scenario},
    metrics::Scrape,
    mock_prover::MockProver,
    mock_verifier,
    progress::{self, Progress},
};

/// Wei granted to each throwaway account on the fork. Orders of magnitude more
/// than a dispute costs, and worthless outside the pod.
const FUNDING_WEI: u128 = 100_000_000_000_000_000_000;

/// The root Path 3 staging "proves" to drop the TEE proof of a still-valid
/// game. Anything other than the stored root passes `_checkIntermediateRoot`,
/// and the verifier is mocked for that one call.
const PATH3_STAGING_ROOT: B256 = B256::repeat_byte(0xde);

/// How often a wait or an observation window logs that it is still going.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// How often the challenger scans for bonds to claim during a run. Production
/// uses the 300s default; the bonds phase would wait that long per step.
const BOND_DISCOVERY_INTERVAL: &str = "5s";

/// Added to the age of the oldest game under test to size the challenger's
/// bond scan.
///
/// The scan's cutoff is the challenger's wall clock minus the lookback, so it
/// moves forward as the run goes on. The margin keeps the oldest game inside
/// the scan for the whole run, which with the default budgets lasts hours, not
/// a day. The harness never warps fork time (see [`BondStorage`]), so nothing
/// else moves the cutoff.
const BOND_LOOKBACK_MARGIN: Duration = Duration::from_secs(24 * 60 * 60);

/// Counters that must stay at zero for as long as every game on the fork is
/// valid. Checked absolutely at the baseline and as a delta over the window.
const DISPUTE_COUNTERS: [&str; 3] = [
    "base_challenger_games_invalid_total",
    "base_challenger_nullify_tx_submitted_total",
    "base_challenger_challenge_tx_submitted_total",
];

/// Count series of the challenger's validation-latency histogram.
///
/// Recorded once per call to the validator's `validate_output_roots`, which is
/// reached once per candidate game.
const VALIDATIONS: &str = "base_challenger_validation_latency_seconds_count";

/// Failed validations, one per failed [`VALIDATIONS`] call.
///
/// `validate_output_roots` records its latency from a drop guard, so the
/// histogram counts attempts rather than successes. It increments this counter
/// exactly once on the way out of a failure — the `?` returns on the first
/// error it observes — so the difference of the two is the number of games the
/// challenger actually validated.
const VALIDATION_ERRORS: &str = "base_challenger_validation_errors_total";

/// Structural validation errors emitted when a game fails parameter or root-claim checks.
const STRUCTURAL_VALIDATION_ERRORS: &str = "base_challenger_structural_validation_errors_total";

/// A game the challenger has been observed to accept, plus its root count.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    address: Address,
    /// Factory index; the bond scan's lookback is sized to reach its creation
    /// time.
    index: u64,
    root_count: u64,
    game_type: u32,
}

/// How Path 1 landed. Decides which property the settle window below proves.
#[derive(Debug, Clone, Copy)]
enum Path1Outcome {
    TeeNullify,
    ZkChallenge,
}

/// The challenger's classification counters Path 3 is judged on, read from
/// one scrape. Both are cumulative over the run, so they are only ever
/// compared with an earlier reading.
#[derive(Debug, Clone, Copy)]
struct Classifications {
    /// `invalid_dual_proposal_detected_total`. Path 3 staging exposes that
    /// shape for one Anvil write plus one transaction, and this is what makes
    /// the window observable.
    dual: f64,
    /// `invalid_zk_proposal_detected_total`: the path Path 3 must take.
    zk_only: f64,
}

impl Classifications {
    async fn fetch(config: &Config) -> Result<Self> {
        let scrape = Scrape::fetch(&config.challenger_metrics_url).await?;
        Ok(Self {
            dual: scrape.sum("base_challenger_invalid_dual_proposal_detected_total"),
            zk_only: scrape.sum("base_challenger_invalid_zk_proposal_detected_total"),
        })
    }
}

/// Which of a dual-proof game's two proofs the challenger dropped first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path4Branch {
    /// TEE first; the remaining ZK-only game was then cleared as Path 3.
    TeeFirst,
    /// ZK first, after the TEE request or submission failed. The TEE proof
    /// remains, over a wrong root.
    ZkFallback,
    /// Both proofs were gone by the first observation.
    BothCleared,
}

/// Everything the challenger can change about a game.
///
/// The challenger only ever nullifies or challenges, and both show up here, so
/// an unchanged triple means the challenger did not act on the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GameState {
    tee_prover: Address,
    zk_prover: Address,
    countered_index: u64,
}

/// Stage of the run, emitted as the `phase` field on every outcome log.
///
/// Datadog sees each log line in isolation, so a run is only as readable as its
/// fields: `@data.message.fields.phase:path3` finds every Path 3 outcome across
/// every run, and `@data.message.fields.verdict:fail` finds the failures without
/// grepping message strings. The names are stable API — dashboards and monitors
/// filter on them, so renaming one breaks whatever watches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Fork spawned, games selected, bystanders snapshotted.
    Setup,
    /// The positive case: every game on the fork is valid and must stay so.
    QuietWindow,
    /// Path 1, an invalid TEE-only proposal.
    Path1,
    /// Path 2's first half: a legitimate challenge must be left standing.
    Path2Skip,
    /// Path 2's second half: a fraudulent challenge must be nullified.
    Path2Dispute,
    /// Path 3, an invalid ZK-only proposal.
    Path3,
    /// Path 4, an invalid dual-proof proposal.
    Path4,
    /// The collateral-damage check over games never under test.
    Bystanders,
    /// The challenger resolves the game it won and claims the bond.
    Bonds,
}

impl Phase {
    /// Returns the stable field value for this phase.
    ///
    /// Kebab-case and lowercase so a Datadog facet needs no normalisation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::QuietWindow => "quiet-window",
            Self::Path1 => "path1",
            Self::Path2Skip => "path2-skip",
            Self::Path2Dispute => "path2-dispute",
            Self::Path3 => "path3",
            Self::Path4 => "path4",
            Self::Bystanders => "bystanders",
            Self::Bonds => "bonds",
        }
    }

    /// Human-readable name for log messages, e.g. `Path 2 skip`.
    ///
    /// Messages only; filter on the `phase` field, which is [`Self::as_str`].
    pub const fn label(self) -> &'static str {
        match self {
            Self::Setup => "Setup",
            Self::QuietWindow => "Quiet window",
            Self::Path1 => "Path 1",
            Self::Path2Skip => "Path 2 skip",
            Self::Path2Dispute => "Path 2 dispute",
            Self::Path3 => "Path 3",
            Self::Path4 => "Path 4",
            Self::Bystanders => "Bystanders",
            Self::Bonds => "Bonds",
        }
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of a phase, emitted as the `verdict` field alongside `phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The phase asserted its claim and the claim held.
    Pass,
    /// The phase could not assert its claim, for a reason that is not the
    /// challenger's fault. Coverage was lost, not violated.
    Skip,
    /// The phase's claim did not hold, or the phase could not complete.
    Fail,
}

impl Verdict {
    /// Returns the stable field value for this verdict.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Skip => "skip",
            Self::Fail => "fail",
        }
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Behavioural end-to-end test of the challenger.
///
/// See the crate README for the full argument; the short version is that the
/// fork is built from a real chain and the games under test were created and
/// verified on that chain. In the default `mock` prover mode the proofs and
/// the verifiers that check them are stubbed, and the driver asserts instead
/// what the verifier would have checked: that every dispute proved the
/// canonical root at the corrupted index. In `real` mode nothing is stubbed.
#[derive(Debug)]
pub struct ChallengerE2e;

impl ChallengerE2e {
    /// Runs the test to completion. An `Ok` return means the challenger passed.
    pub async fn run() -> Result<()> {
        let config = Config::parse();
        let mut progress = Progress::new(config.scenario);
        let mut challenger_released = false;
        let result = Self::run_scenario(config, &mut progress, &mut challenger_released)
            .await
            .map_err(|error| Self::classify_failure(error, progress.phase(), challenger_released));
        if let Err(error) = &result {
            progress.fail(error);
        }
        progress.summary();
        result
    }

    /// Marks a transient RPC failure as [`Unavailable`] if it happened during
    /// Setup and before the challenger was released.
    ///
    /// Until then the run has only read the chain into a fork of its own, and a
    /// retried pod starts over on a fresh fork, so such a failure (most often
    /// Anvil's upstream L1 RPC resetting a connection) cannot be the
    /// challenger's. From the release on it can: a challenger that crashes on
    /// start fails `await_first_scan` with `connection refused` from its own
    /// metrics endpoint. Later phases are not excused either, since a dispute
    /// timeout can carry a transport error from a dead fork.
    fn classify_failure(
        error: eyre::Report,
        phase: Option<Phase>,
        challenger_released: bool,
    ) -> eyre::Report {
        if phase == Some(Phase::Setup) && !challenger_released {
            Unavailable::classify(error, "an RPC during setup")
        } else {
            error
        }
    }

    async fn run_scenario(
        mut config: Config,
        progress: &mut Progress,
        challenger_released: &mut bool,
    ) -> Result<()> {
        // Two distinct accounts: A (driver) signs setup only, B is the
        // challenger. Both are generated per run and never leave the pod.
        let driver = PrivateKeySigner::random();
        let challenger = PrivateKeySigner::random();

        // Emitted before anything can fail, so even a run that dies in setup
        // says which scenario it was and which key to attribute disputes to.
        // Datadog shows each line alone; without this, the scenario has to be
        // inferred from which later messages happen to appear.
        info!(
            phase = %Phase::Setup,
            scenario = ?config.scenario,
            prover = ?config.prover,
            challenger_address = %challenger.address(),
            driver_address = %driver.address(),
            quiet_window = ?config.quiet_window,
            dispute_timeout = ?config.dispute_timeout,
            game_types = ?config.game_types,
            target_game_type = ?config.target_game_type,
            driver_commit = config.driver_commit.as_deref().unwrap_or("unknown"),
            "starting scenario"
        );
        progress.start(Phase::Setup);
        let stages_dual_proof = matches!(config.scenario, Scenario::All | Scenario::Path3);
        let setup_steps = if stages_dual_proof { 6 } else { 5 };

        // Held until the end of run(); the fork dies with this binding.
        progress::step(Phase::Setup, 1, setup_steps, "forking L1 and funding both keys");
        let anvil = Self::spawn_fork(&config)?;
        let fork_url = anvil.endpoint_url();
        let provider: RootProvider = RootProvider::new_http(fork_url.clone());
        config.fork_block = provider.get_block_number().await?;
        // Every later read of L1 state is as of this block, so it is what a
        // rerun against the same chain state needs.
        info!(phase = %Phase::Setup, fork_block = config.fork_block, "forked L1");
        Self::fund(&provider, &[driver.address(), challenger.address()]).await?;

        // Up before anything asks for a proof: the dual-proof staging below
        // does, and so does the challenger once released. Held until the end of
        // run(), like the fork. Every later use of `zk_rpc_url` — the driver's
        // staging and the challenger's env file — now points at the mock.
        let _mock_prover = match config.prover {
            ProverMode::Mock => {
                let mock = MockProver::start(
                    config.mock_proving_time,
                    config.mock_fault,
                    challenger.address(),
                )
                .await?;
                config.zk_rpc_url = mock.url().clone();
                config.mock_requests = Some(mock.requests());
                Some(mock)
            }
            ProverMode::Real => None,
        };

        let factory = DisputeGameFactoryContractClient::new(
            config.dispute_game_factory_addr,
            provider.clone(),
        );
        let verifier = AggregateVerifierContractClient::new(provider.clone());
        let anchor_registry = AnchorStateRegistryContractClient::new(
            config.anchor_state_registry_addr,
            provider.clone(),
        );

        // Chosen before the challenger boots so the positive case below is
        // measured against a fork that already contains the target games.
        //
        // `all` takes a third game: B is spent by Path 4, so Path 3 is staged on
        // its own dual-proof game C.
        progress::step(Phase::Setup, 2, setup_steps, "selecting the games under test");
        let wanted = if config.scenario == Scenario::All { 3 } else { 2 };
        let games =
            Self::select_games(&config, &factory, &verifier, &anchor_registry, wanted).await?;
        let under_test: Vec<Address> = games.iter().map(|game| game.address).collect();
        let (game_a, game_b) = (games[0], games[1]);

        // Every path corrupts a root by computing the canonical one from the
        // L2 RPC first. Checked here, before the challenger exists, so a node
        // that has no state to serve fails the run as an infrastructure failure
        // instead of surfacing mid-path as a failure of the challenger.
        progress::step(Phase::Setup, 3, setup_steps, "checking the L2 RPC serves the games");
        for game in &games {
            let fork_config = Self::fork_config(&config, &fork_url, &driver, *game);
            Self::await_l2_state(&config, &verifier, &fork_config, *game).await?;
        }

        if config.prover == ProverMode::Mock {
            Self::install_mock_verifiers(&config, &provider, &verifier, &under_test).await?;
        }

        // Taken before the challenger boots. Every dispute assertion below is
        // scoped to the games under test, so without this a challenger that also
        // disputes games it was never given would pass the run.
        progress::step(Phase::Setup, 4, setup_steps, "snapshotting bystander games");
        let bystanders =
            Self::snapshot_bystanders(&config, &factory, &verifier, &under_test).await?;

        // B carries Path 4 in `all` and Path 3 in `path3`; C carries Path 3 in
        // `all`. Every game after A starts as a valid dual-proof game.
        if stages_dual_proof {
            progress::step(Phase::Setup, 5, setup_steps, "staging the dual-proof games");
            for game in &games[1..] {
                Self::stage_dual_proof(&config, &fork_url, &verifier, &provider, &driver, *game)
                    .await?;
            }
        }

        progress::step(
            Phase::Setup,
            setup_steps,
            setup_steps,
            "releasing the challenger and waiting for its first scan",
        );
        // The bond scan covers every game created since the oldest one under
        // test, so the bonds phase finds the game the challenger won. The
        // challenger's cutoff follows its system clock, not fork time.
        let oldest = games.iter().map(|game| game.index).min().unwrap_or_default();
        let oldest_created_at = factory.game_at_index(oldest).await?.timestamp;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
        let bond_lookback =
            Duration::from_secs(now.saturating_sub(oldest_created_at)) + BOND_LOOKBACK_MARGIN;
        // Set first: a failure from here on can be the challenger's.
        *challenger_released = true;
        Self::release_challenger(
            &config.env_file,
            &fork_url,
            &config.zk_rpc_url,
            &challenger,
            bond_lookback,
        )?;
        Self::await_first_scan(&config).await?;
        Self::log_challenger_build(&config).await;
        progress.pass();

        progress.start(Phase::QuietWindow);
        Self::assert_quiet_on_valid_games(&config).await?;
        progress.pass();

        // After the quiet window, not before it. B is a valid dual-proof game
        // until `stage_path3` patches it, so this scenario gets the same
        // positive case as every other one: a challenger that disputes valid
        // games fails above rather than reaching Path 3 at all.
        if config.scenario == Scenario::Path3 {
            // Game A is never corrupted in this scenario, so it is a valid game
            // the challenger must leave alone — but `snapshot_bystanders`
            // excludes both games under test. Watching it here is what makes
            // the collateral-damage check cover it.
            progress.start(Phase::Path3);
            let mut untouched = bystanders;
            untouched
                .push((game_a.address, Self::read_game_state(&verifier, game_a.address).await?));

            Self::run_path3_staged(
                &config,
                &fork_url,
                &verifier,
                &provider,
                &driver,
                &challenger,
                game_b,
            )
            .await?;
            progress.pass();

            progress.start(Phase::Bystanders);
            Self::assert_bystanders_untouched(&verifier, &untouched).await?;
            progress.pass();

            Self::log_scenario_complete(
                &config,
                &[Phase::QuietWindow, Phase::Path3, Phase::Bystanders],
            );
            return Ok(());
        }

        progress.start(Phase::Path1);
        let (path1, checkpoint) =
            Self::run_path1(&config, &fork_url, &verifier, &provider, &driver, &challenger, game_a)
                .await?;
        // The settle window belongs to whichever claim Path 1 left to check:
        // Path 2 skip after a ZK challenge, Path 1's own idempotence after a
        // TEE nullify.
        match path1 {
            Path1Outcome::ZkChallenge => {
                progress.pass();
                progress.start(Phase::Path2Skip);
            }
            Path1Outcome::TeeNullify => {
                progress::step(Phase::Path1, 3, 3, "checking the nullified game is left alone");
            }
        }
        Self::assert_game_a_settled(&config, &verifier, &provider, &challenger, game_a, path1)
            .await?;
        progress.pass();
        if matches!(path1, Path1Outcome::TeeNullify) {
            progress.skip(
                Phase::Path2Skip,
                "Path 1 landed as a TEE nullify, so there is no challenge to leave standing",
            );
        }
        // `path1-path2` exists to cover Path 2 dispute, so a Path 1 that leaves
        // no challenge to dispute fails the run, charged to that phase.
        if config.scenario == Scenario::Path1Path2 && matches!(path1, Path1Outcome::TeeNullify) {
            progress.start(Phase::Path2Dispute);
            bail!("Path 2 dispute requires Path 1 to land as a ZK challenge");
        }
        match path1 {
            Path1Outcome::ZkChallenge => {
                progress.start(Phase::Path2Dispute);
                Self::run_path2(
                    &config,
                    Self::fork_config(&config, &fork_url, &driver, game_a),
                    &verifier,
                    &provider,
                    &challenger,
                    game_a,
                    checkpoint,
                )
                .await?;
                progress.pass();
            }
            Path1Outcome::TeeNullify => progress.skip(
                Phase::Path2Dispute,
                "Path 1 landed as a TEE nullify, so there is no challenge to make fraudulent",
            ),
        }
        if config.scenario == Scenario::Path1Path2 {
            progress.start(Phase::Bystanders);
            Self::assert_bystanders_untouched(&verifier, &bystanders).await?;
            progress.pass();
            Self::log_scenario_complete(
                &config,
                &[
                    Phase::QuietWindow,
                    Phase::Path1,
                    Phase::Path2Skip,
                    Phase::Path2Dispute,
                    Phase::Bystanders,
                ],
            );
            return Ok(());
        }
        progress.start(Phase::Path4);
        // Whatever Paths 1 and 2 nullified disabled a shared verifier; revive it
        // so the rest of `all` runs on the same fork.
        Self::revive_verifiers(&provider, &verifier, game_a.address).await?;
        let (branch, b_checkpoint) =
            Self::run_path4(&config, &fork_url, &verifier, &provider, &driver, &challenger, game_b)
                .await?;
        // Sampled before the revive: the follow-up dispute below cannot land
        // while the ZK verifier is still nullified, so any later bump is it.
        let follow_up_nonce = provider.get_transaction_count(challenger.address()).await?;
        Self::revive_verifiers(&provider, &verifier, game_b.address).await?;
        if branch == Path4Branch::ZkFallback {
            progress::step(
                Phase::Path4,
                3,
                3,
                "waiting for the challenger to dispute B's remaining TEE proof",
            );
            Self::await_dispute(
                &config,
                &verifier,
                &provider,
                game_b.address,
                &challenger,
                follow_up_nonce,
                b_checkpoint.index + 1,
                Phase::Path4,
            )
            .await?;
            Self::assert_disputes_prove_canonical(
                &config,
                &provider,
                &challenger,
                game_b.address,
                &b_checkpoint,
                Phase::Path4,
            )
            .await?;
            Self::revive_verifiers(&provider, &verifier, game_b.address).await?;
        }
        progress.pass();

        // A and B are settled from here on: A is a valid TEE-only game again
        // (or fully nullified), B is either fully nullified or carries a
        // legitimate challenge. Path 3 must leave both alone.
        progress.start(Phase::Path3);
        let mut untouched = bystanders;
        for game in [game_a, game_b] {
            untouched.push((game.address, Self::read_game_state(&verifier, game.address).await?));
        }

        Self::run_path3_staged(
            &config,
            &fork_url,
            &verifier,
            &provider,
            &driver,
            &challenger,
            games[2],
        )
        .await?;
        progress.pass();

        progress.start(Phase::Bystanders);
        Self::assert_bystanders_untouched(&verifier, &untouched).await?;
        progress.pass();

        // Built from what ran: Path 2 skip and Path 2 dispute only when Path 1
        // landed as a ZK challenge.
        let mut asserted = vec![Phase::QuietWindow, Phase::Path1];
        if matches!(path1, Path1Outcome::ZkChallenge) {
            asserted.extend([Phase::Path2Skip, Phase::Path2Dispute]);
        }
        asserted.extend([Phase::Path4, Phase::Path3, Phase::Bystanders]);

        // Last: it patches the won game's parent, which can be a bystander.
        progress.start(Phase::Bonds);
        match Self::won_game(&verifier, challenger.address(), &games).await? {
            Some(game) => {
                Self::run_bonds(&config, &provider, &verifier, &challenger, game).await?;
                progress.pass();
                asserted.push(Phase::Bonds);
            }
            None => progress.skip(
                Phase::Bonds,
                "the challenger won no game under test, so there is no bond to claim",
            ),
        }
        Self::log_scenario_complete(&config, &asserted);
        Ok(())
    }

    /// The first game under test the challenger won: still in progress,
    /// challenged, with the challenger as its ZK prover. `resolve` pays such a
    /// game's bond to its ZK prover.
    async fn won_game(
        verifier: &AggregateVerifierContractClient,
        challenger: Address,
        games: &[Candidate],
    ) -> Result<Option<Address>> {
        for game in games {
            if verifier.status(game.address).await? == GameStatus::InProgress
                && verifier.countered_index(game.address).await? > 0
                && verifier.zk_prover(game.address).await? == challenger
            {
                return Ok(Some(game.address));
            }
        }
        Ok(None)
    }

    /// Bonds: the challenger must resolve the game it won, unlock the bond,
    /// and withdraw it once the `DelayedWETH` delay has passed — the two
    /// `claimCredit` calls production relies on to recover what it staked.
    ///
    /// The deadlines are moved to now instead of waited out (see
    /// [`BondStorage`] for why time is not warped). Every patch is read back
    /// through the contract before the run relies on it. The parent is set
    /// to `DEFENDER_WINS` because `resolve` requires a resolved parent: the
    /// fixture supplies one so the bond scenario doesn't depend on whether
    /// or when the parent becomes resolvable.
    async fn run_bonds(
        config: &Config,
        provider: &RootProvider,
        verifier: &AggregateVerifierContractClient,
        challenger: &PrivateKeySigner,
        game: Address,
    ) -> Result<()> {
        progress::step(Phase::Bonds, 1, 4, "making the won game due for resolution");
        // Path 3's nullify left the shared ZK verifier nullified. `resolve`
        // checks both verifiers first and refutes the proof of a nullified one,
        // which here is the challenger's own winning challenge, so the game
        // would fall back to in progress with nothing to claim.
        Self::revive_verifiers(provider, verifier, game).await?;
        let due = Self::fork_time(provider).await?.saturating_sub(1);
        let word =
            BondStorage::storage(provider, game, BondStorage::EXPECTED_RESOLUTION_SLOT).await?;
        mock_verifier::set_storage(
            provider,
            game,
            BondStorage::EXPECTED_RESOLUTION_SLOT,
            BondStorage::with_expected_resolution(word, due),
        )
        .await?;
        ensure!(
            verifier.expected_resolution(game).await? == due && verifier.game_over(game).await?,
            "patched expectedResolution of game {game} to {due}, but the game does not read as \
             over; the AggregateVerifier storage layout has drifted from the bonds module"
        );
        let parent = verifier.game_info(game).await?.parent_address;
        if parent != config.anchor_state_registry_addr
            && verifier.status(parent).await? == GameStatus::InProgress
        {
            let word = BondStorage::storage(provider, parent, BondStorage::STATUS_SLOT).await?;
            mock_verifier::set_storage(
                provider,
                parent,
                BondStorage::STATUS_SLOT,
                BondStorage::with_resolved_at(
                    BondStorage::with_status(word, GameStatus::DefenderWins),
                    due,
                ),
            )
            .await?;
            ensure!(
                verifier.status(parent).await? == GameStatus::DefenderWins
                    && verifier.resolved_at(parent).await? == due,
                "patched the status and resolvedAt of game {game}'s parent {parent}, but it does \
                 not read as DEFENDER_WINS resolved at {due}; the AggregateVerifier storage layout \
                 has drifted from the bonds module"
            );
        }
        info!(phase = %Phase::Bonds, game = %game, parent = %parent, "the won game is due");
        let balance_before = provider.get_balance(challenger.address()).await?;

        progress::step(Phase::Bonds, 2, 4, "waiting for the challenger to resolve and unlock");
        // A game resolved any other way is never unlocked, because the challenger
        // claims only bonds paid to it, so it ends the wait at once rather than
        // running out the dispute timeout and blaming the challenger.
        Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to resolve the game it won and unlock the bond",
            || async {
                let status = verifier.status(game).await?;
                if status != GameStatus::InProgress {
                    let recipient = verifier.bond_recipient(game).await?;
                    if status != GameStatus::ChallengerWins || recipient != challenger.address() {
                        return Ok(Some(Err(eyre!(
                            "game {game} resolved as {status:?} with bond recipient {recipient}, \
                             but the challenger {} won it",
                            challenger.address()
                        ))));
                    }
                }
                Ok(verifier.bond_unlocked(game).await?.then_some(Ok(())))
            },
        )
        .await??;
        let (status, recipient) =
            tokio::try_join!(verifier.status(game), verifier.bond_recipient(game))?;
        ensure!(
            status == GameStatus::ChallengerWins && recipient == challenger.address(),
            "game {game} resolved as {status:?} with bond recipient {recipient}, but the \
             challenger {} won it",
            challenger.address()
        );
        info!(
            phase = %Phase::Bonds,
            game = %game,
            status = ?status,
            "the challenger resolved the game it won and unlocked the bond"
        );

        progress::step(Phase::Bonds, 3, 4, "ending the DelayedWETH delay early");
        let weth_address = verifier.delayed_weth(game).await?;
        let weth = DelayedWETHContractClient::new(provider.clone());
        let delay = weth.delay(weth_address).await?;
        let unlocked_at =
            weth.withdrawal_timestamp(weth_address, game, challenger.address()).await?;
        let slot = BondStorage::find_withdrawal_slot(
            provider,
            weth_address,
            game,
            challenger.address(),
            unlocked_at,
        )
        .await?;
        let started = Self::fork_time(provider).await?.saturating_sub(delay.as_secs() + 1);
        mock_verifier::set_storage(
            provider,
            weth_address,
            slot + U256::from(1),
            U256::from(started).into(),
        )
        .await?;
        ensure!(
            weth.withdrawal_timestamp(weth_address, game, challenger.address()).await? == started,
            "patched the DelayedWETH withdrawal of game {game} to start at {started}, but it does \
             not read back"
        );
        info!(
            phase = %Phase::Bonds,
            game = %game,
            delayed_weth = %weth_address,
            delay_s = delay.as_secs(),
            unlocked_at,
            "the DelayedWETH delay is over"
        );

        progress::step(Phase::Bonds, 4, 4, "waiting for the challenger to withdraw the bond");
        Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to withdraw the bond it won",
            || async { Ok(verifier.bond_claimed(game).await?.then_some(())) },
        )
        .await?;
        // Net of the gas for `resolve` and both `claimCredit` calls, which is
        // far below any bond.
        let balance_after = provider.get_balance(challenger.address()).await?;
        ensure!(
            balance_after > balance_before,
            "game {game}'s bond reads as claimed, but the challenger's balance went from \
             {balance_before} to {balance_after}"
        );
        info!(
            phase = %Phase::Bonds,
            game = %game,
            net_gain_wei = %(balance_after - balance_before),
            "the challenger withdrew the bond it won"
        );
        Ok(())
    }

    /// Timestamp of the fork's latest block.
    async fn fork_time(provider: &RootProvider) -> Result<u64> {
        let block = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .ok_or_else(|| eyre!("the fork has no latest block"))?;
        Ok(block.header.timestamp)
    }

    /// Path 3 on a dual-proof `game`: stage it as an invalid ZK-only proposal,
    /// require the challenger to nullify it with exactly one dispute, then
    /// require nothing more is disputed for a further quiet window.
    async fn run_path3_staged(
        config: &Config,
        fork_url: &Url,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        driver: &PrivateKeySigner,
        challenger: &PrivateKeySigner,
        game: Candidate,
    ) -> Result<()> {
        // Sampled before staging; every earlier phase has finished by now.
        let submitted = Self::disputes_submitted(config).await?;

        let (nonce, classified_before, checkpoint) =
            Self::stage_path3(config, fork_url, verifier, provider, driver, challenger, game)
                .await?;

        progress::step(Phase::Path3, 4, 5, "waiting for the challenger to nullify the ZK proof");
        // The ZK proof must go, whichever route cleared it. A timeout here
        // fails the run: the game is still invalid, and an E2E that reports
        // success over an undisputed invalid game is worse than no E2E.
        Self::await_path3(
            config,
            verifier,
            provider,
            challenger,
            game,
            nonce,
            submitted,
            classified_before,
        )
        .await?;
        Self::assert_disputes_prove_canonical(
            config,
            provider,
            challenger,
            game.address,
            &checkpoint,
            Phase::Path3,
        )
        .await?;

        progress::step(Phase::Path3, 5, 5, "checking nothing else is disputed afterwards");
        Self::observe(config.quiet_window, "the fork after Path 3").await;

        let after = Self::disputes_submitted(config).await?;
        ensure!(
            after <= submitted + 1.0,
            "the challenger submitted {} dispute(s) in the {:?} after Path 3 completed; nothing \
             on the fork was disputable, and a dispute that reverts leaves every game state \
             untouched",
            after - submitted - 1.0,
            config.quiet_window
        );
        Ok(())
    }

    /// Clears the global `nullified` flag a dispute set on `game`'s verifiers.
    ///
    /// A successful `nullify` also nullifies the shared verifier of that proof
    /// type (`AggregateVerifier.nullify` → `Verifier.nullify()`), which on a
    /// real chain stops that proof type for every game until the verifier is
    /// redeployed. On the fork it ended the run after the first nullify, which
    /// is why the scenarios used to be split across pods. Clearing the flag
    /// stands in for the redeploy. It runs only after the phase that set it
    /// has been asserted, and only the flag is touched: the games keep exactly
    /// the state the nullify left.
    async fn revive_verifiers(
        provider: &RootProvider,
        verifier: &AggregateVerifierContractClient,
        game: Address,
    ) -> Result<()> {
        let verifiers = [
            ("tee", verifier.tee_verifier_address(game).await?),
            ("zk", verifier.zk_verifier_address(game).await?),
        ];
        for (kind, address) in verifiers {
            if !verifier.verifier_nullified(address).await? {
                continue;
            }
            mock_verifier::revive(provider, address).await?;
            ensure!(
                !verifier.verifier_nullified(address).await?,
                "the {kind} verifier at {address} still reads nullified after reviving it"
            );
            info!(
                verifier = %address,
                kind,
                "revived the verifier a dispute nullified, so the run continues on this fork"
            );
        }
        Ok(())
    }

    /// Records which phases a scenario asserted, as one line.
    ///
    /// The per-phase logs say what happened; this says what the run *claimed to
    /// cover*, which is the question a dashboard asks. Without it, absence of a
    /// Path 3 log is ambiguous between "not part of this scenario" and "skipped".
    fn log_scenario_complete(config: &Config, asserted: &[Phase]) {
        let asserted: Vec<&str> = asserted.iter().map(|phase| phase.as_str()).collect();
        info!(
            scenario = ?config.scenario,
            phases_asserted = ?asserted,
            "scenario complete"
        );
    }

    fn spawn_fork(config: &Config) -> Result<AnvilInstance> {
        // Host only. Provider URLs routinely carry the API key in the path or
        // the query string, and this log ships to a shared aggregator.
        info!(
            fork_source = config.l1_eth_rpc.host_str().unwrap_or("<no host>"),
            port = config.anvil_port,
            "spawning L1 fork"
        );
        Anvil::new()
            .fork(config.l1_eth_rpc.as_str())
            .port(config.anvil_port)
            .timeout(u64::try_from(config.startup_timeout.as_millis()).unwrap_or(u64::MAX))
            // A cold fork issues a burst of archive reads; the default client-side
            // throttle turns that into a startup timeout.
            .arg("--no-rate-limit")
            .try_spawn()
            .context("failed to spawn anvil; the binary must be on PATH")
    }

    async fn fund(provider: &RootProvider, addresses: &[Address]) -> Result<()> {
        for address in addresses {
            provider
                .client()
                .request::<_, ()>("anvil_setBalance", (address, U256::from(FUNDING_WEI)))
                .await
                .with_context(|| format!("anvil_setBalance failed for {address}"))?;
        }
        Ok(())
    }

    /// Picks the two newest in-progress TEE-only games the challenger will
    /// classify as disputable once their roots stop matching L2.
    ///
    /// Game A is Path 1 (and Path 2 skip if that lands as a ZK challenge).
    /// Game B is Path 4→3. Scanning newest-first also keeps the corrupted
    /// range recent, which matters because the L2 RPC is a live node and may
    /// have pruned the state behind an older game.
    async fn select_games(
        config: &Config,
        factory: &DisputeGameFactoryContractClient,
        verifier: &AggregateVerifierContractClient,
        anchor_registry: &AnchorStateRegistryContractClient,
        wanted: usize,
    ) -> Result<Vec<Candidate>> {
        let game_count = factory.game_count().await?;
        if game_count == 0 {
            bail!("factory {} has no games on the fork", config.dispute_game_factory_addr);
        }
        let floor = game_count.saturating_sub(config.game_lookback);

        // The challenger scans from one past the anchor game's factory index,
        // so anything at or before it is invisible to the challenger no matter
        // what state it is in. Walking newest-first means stopping at the
        // anchor is the whole lower bound.
        let anchor_game = anchor_registry.anchor_snapshot().await?.anchor_game;

        // The aggregation program the implementation the factory currently points
        // at verifies against. Every hash on an `AggregateVerifier` is
        // `immutable`, so a verification-key rotation deploys a new implementation
        // and leaves existing clones pinned to the old one. Proving against such a
        // clone spends a full SNARK and then reverts `InvalidProof()` at
        // submission. This only keeps selection consistent with the factory: it
        // says nothing about whether the prover-service builds the same program,
        // which is a separate failure with the same symptom.
        let selection_types =
            Self::resolve_selection_game_types(&config.game_types, config.target_game_type)?;
        let mut expected_hashes = HashMap::new();
        for &game_type in &selection_types {
            let implementation = factory.game_impls(game_type).await?;
            if implementation == Address::ZERO {
                if config.target_game_type.is_some() {
                    return Err(eyre!(
                        "no AggregateVerifier implementation registered for target game type \
                         {game_type}"
                    ));
                }
                warn!(
                    phase = %Phase::Setup,
                    game_type,
                    "no AggregateVerifier implementation registered for configured game type; \
                     skipping during E2E selection"
                );
                continue;
            }
            let expected_hash =
                verifier.zk_aggregate_hash(implementation).await.with_context(|| {
                    format!("failed to read ZK_AGGREGATE_HASH from implementation {implementation}")
                })?;
            info!(
                phase = %Phase::Setup,
                game_type,
                implementation = %implementation,
                zk_aggregate_hash = %expected_hash,
                "read the aggregation program the prover must match"
            );
            expected_hashes.insert(game_type, expected_hash);
        }
        if expected_hashes.is_empty() {
            return Err(eyre!(
                "no AggregateVerifier implementation registered for configured game types \
                 {selection_types:?}"
            ));
        }
        Self::validate_real_mode_hashes(
            config.prover,
            &selection_types,
            config.target_game_type,
            &expected_hashes,
        )?;

        let mut stale = 0usize;
        let mut selected = Vec::with_capacity(wanted);
        for index in (floor..game_count).rev() {
            let game = factory.game_at_index(index).await?;
            // ZERO is the starting anchor, where the challenger scans from 0.
            if anchor_game != Address::ZERO && game.proxy == anchor_game {
                info!(anchor_game = %anchor_game, factory_index = index, "reached the anchor");
                break;
            }
            let Some(&expected_hash) = expected_hashes.get(&game.game_type) else {
                continue;
            };
            if verifier.status(game.proxy).await? != GameStatus::InProgress {
                continue;
            }
            // A TEE-only, uncountered game is the challenger's Path 1. Games
            // that already carry a ZK proof or a counter are mid-dispute and
            // would confuse the assertions below.
            if verifier.tee_prover(game.proxy).await? == Address::ZERO {
                continue;
            }
            if verifier.zk_prover(game.proxy).await? != Address::ZERO {
                continue;
            }
            if verifier.countered_index(game.proxy).await? != 0 {
                continue;
            }
            // A clone from before a verification-key rotation cannot verify a
            // proof the current prover produces, so proving against it would
            // burn a SNARK and revert at submission.
            let game_hash = verifier.zk_aggregate_hash(game.proxy).await?;
            if game_hash != expected_hash {
                stale += 1;
                debug!(
                    game = %game.proxy,
                    factory_index = index,
                    game_hash = %game_hash,
                    expected_hash = %expected_hash,
                    "skipping game pinned to a superseded aggregation program"
                );
                continue;
            }
            let root_count = verifier.intermediate_output_roots(game.proxy).await?.len();
            let Ok(root_count @ 1..) = u64::try_from(root_count) else {
                continue;
            };

            info!(
                phase = %Phase::Setup,
                game = %game.proxy,
                game_type = game.game_type,
                factory_index = index,
                root_count,
                // A, B or C, so a log line says which game it is talking about
                // without cross-referencing the address.
                slot = ["a", "b", "c"].get(selected.len()).copied().unwrap_or("extra"),
                "selected game"
            );
            selected.push(Candidate {
                address: game.proxy,
                index,
                root_count,
                game_type: game.game_type,
            });
            if selected.len() == wanted {
                break;
            }
        }

        if selected.len() == wanted {
            return Ok(selected);
        }
        // Neither is the challenger's doing: the chain has too few games the
        // run can use, so both are infrastructure failures.
        let error = if stale == 0 {
            eyre!(
                "need {wanted} in-progress, uncountered games of types {:?} above the anchor in \
                 the newest {} factory indices, found {}; the fork source may be behind, the \
                 proposer may be stalled, or the anchor may have advanced past them",
                selection_types,
                game_count - floor,
                selected.len()
            )
        } else {
            eyre!(
                "found {} candidate game(s) pinned to a superseded aggregation program (expected \
                 hashes {:?}), and only {} usable; the factory's implementation has changed and \
                 the proposer has not yet created enough games against it. Proving against the \
                 older clones would spend a SNARK and then revert InvalidProof(), so this run stops \
                 here instead",
                stale,
                expected_hashes,
                selected.len()
            )
        };
        Err(Unavailable::mark(error, "too few eligible games on the chain"))
    }

    /// Attaches a real SNARK of B's canonical roots via `verifyProposalProof`.
    ///
    /// Signed by A. `zkProver` is set and `counteredIndex` stays 0, which is
    /// Path 4's dual-proof shape — not a challenge.
    async fn stage_dual_proof(
        config: &Config,
        fork_url: &Url,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        driver: &PrivateKeySigner,
        game: Candidate,
    ) -> Result<()> {
        let fork_config = Self::fork_config(config, fork_url, driver, game);
        let checkpoint = Checkpoint::proposal(&fork_config, verifier)
            .await
            .context("failed to build a canonical-range checkpoint for the dual-proof game")?;
        let l1_head = verifier.l1_head(game.address).await?;
        let game_l2_block_number = verifier.game_info(game.address).await?.l2_block_number;

        info!(
            game = %game.address,
            start_block = checkpoint.start_block,
            target_block = checkpoint.target_block(),
            interval = checkpoint.interval,
            "requesting SNARK of canonical roots to stage a dual-proof game"
        );
        let proof_bytes = checkpoint
            .request_proof(&fork_config, driver.address(), l1_head, game_l2_block_number)
            .await
            .context("failed to request a SNARK of the dual-proof game's canonical roots")?;

        let tx_manager = Self::driver_tx_manager(provider, driver)
            .await
            .context("failed to build a tx manager for verifyProposalProof")?;
        let receipt = AggregateProofSubmitter::new(&tx_manager)
            .verify_proposal_proof(game.address, proof_bytes)
            .await
            .map_err(Self::name_revert)
            .context(
                "failed to submit verifyProposalProof; the prover-service produced a proof this \
                 game's ZK verifier rejected",
            )?;

        let zk_prover = verifier.zk_prover(game.address).await?;
        let countered_index = verifier.countered_index(game.address).await?;
        ensure!(
            zk_prover != Address::ZERO,
            "verifyProposalProof confirmed ({}) but zkProver is still zero",
            receipt.transaction_hash
        );
        ensure!(
            countered_index == 0,
            "verifyProposalProof set counteredIndex to {countered_index}; expected 0 \
             (a challenge, not a dual-proof proposal)"
        );

        info!(
            phase = %Phase::Setup,
            game = %game.address,
            tx_hash = %receipt.transaction_hash,
            zk_prover = %zk_prover,
            "staged dual-proof game; counteredIndex is 0"
        );
        Ok(())
    }

    /// A TEE-typed dispute proof in the 66-byte `proofType(0) + signature(65)`
    /// shape the game slices before handing the signature to its TEE verifier.
    ///
    /// The signature is nonsense; the verifier is mocked out for the one call
    /// that consumes it, so only the length has to be right.
    fn dummy_tee_proof() -> Bytes {
        let mut proof = vec![0xab; 66];
        proof[0] = 0; // ProofType.TEE
        proof[65] = 27; // ECDSA v
        Bytes::from(proof)
    }

    /// Builds a tx manager for the driver key's setup transactions.
    async fn driver_tx_manager(
        provider: &RootProvider,
        driver: &PrivateKeySigner,
    ) -> Result<SimpleTxManager<RootProvider>> {
        let chain_id = provider.get_chain_id().await?;
        SimpleTxManager::new(
            provider.clone(),
            SignerConfig::local(driver.clone()),
            // Anvil mines on send: the default 10 confirmations never arrive
            // and the default 12s receipt poll is 12s of nothing. Send has no
            // default timeout at all, and these calls are not inside a
            // `poll_until`. Every other default is unreachable here.
            TxManagerConfig {
                num_confirmations: 1,
                receipt_query_interval: Duration::from_secs(1),
                tx_send_timeout: Duration::from_secs(180),
                ..Default::default()
            },
            chain_id,
            Arc::new(NoopTxMetrics),
        )
        .await
        .map_err(Into::into)
    }

    /// Stages Path 3: an invalid, ZK-only proposal.
    ///
    /// The game already carries a real SNARK of its canonical roots from
    /// [`Self::stage_dual_proof`]. Dropping its TEE proof and then corrupting a
    /// root leaves the `(teeProver == 0, zkProver != 0, counteredIndex == 0)`
    /// shape, with a ZK proposal that is now wrong, which the challenger
    /// classifies as `InvalidZkProposal`.
    ///
    /// The TEE proof is dropped through the game's own `nullify`, not by
    /// writing storage, so the game reaches the exact state a real TEE
    /// nullification produces — `proofCount` and `expectedResolution` included,
    /// and the TEE verifier's global `nullified` flag, which the mock sets
    /// through the same call a real one would. Only the signature check is
    /// mocked, for that one transaction: the driver key has no enclave to sign
    /// with. In `real` prover mode everything the challenger then does runs
    /// against the real, restored verifier.
    ///
    /// The challenger classifies every game from its proofs at the start of a
    /// scan, but reads its roots only when it reaches the game, a minute or more
    /// later on a busy factory. A scan that classified the game while it still
    /// had both proofs and reads its roots after the patch disputes it as
    /// `InvalidDualProposal` — Path 4 — and clears the ZK proof without Path 3
    /// ever being reached. No ordering of two writes closes that on its own, so
    /// the TEE proof goes first, while every root is still canonical, and the
    /// root is patched only once every scan that could have seen both proofs
    /// has finished ([`Self::await_scans_after`]). Until then the game is a
    /// valid ZK-only proposal, which the challenger leaves alone.
    ///
    /// `nullify` only requires the proven root to differ from the stored one
    /// (`_checkIntermediateRoot`), and the verifier is mocked for that call, so
    /// it proves [`PATH3_STAGING_ROOT`] at index 0 of the still-valid game.
    ///
    /// Returns the challenger's nonce, sampled before the fork is touched, the
    /// classification counters from before staging began, which
    /// [`Self::await_path3`] judges against, and the checkpoint that was
    /// corrupted.
    async fn stage_path3(
        config: &Config,
        fork_url: &Url,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        driver: &PrivateKeySigner,
        challenger: &PrivateKeySigner,
        game: Candidate,
    ) -> Result<(u64, Classifications, Checkpoint)> {
        let fork_config = Self::fork_config(config, fork_url, driver, game);
        // Sampled before anything is staged, for the reason given in `run_path1`.
        let nonce = provider.get_transaction_count(challenger.address()).await?;
        // Baselines, not absolutes: in `all`, Path 4 has already moved both
        // counters on another game before this one is staged.
        let classified = Classifications::fetch(config).await?;

        let tee_verifier = verifier
            .tee_verifier_address(game.address)
            .await
            .context("failed to read the game's TEE verifier")?;
        let calldata = encode_nullify_calldata(Self::dummy_tee_proof(), 0, PATH3_STAGING_ROOT);
        let tx_manager = Self::driver_tx_manager(provider, driver)
            .await
            .context("failed to build a tx manager for the Path 3 TEE nullify")?;

        progress::step(
            Phase::Path3,
            1,
            5,
            "dropping the dual-proof game's TEE proof while its roots are valid",
        );
        info!(
            game = %game.address,
            tee_verifier = %tee_verifier,
            "dropping the valid dual-proof game's TEE proof to stage Path 3"
        );
        let receipt = Self::with_mock_verifier(
            provider,
            tee_verifier,
            config.anchor_state_registry_addr,
            async {
                tx_manager
                    .send(TxCandidate {
                        tx_data: calldata,
                        to: Some(game.address),
                        ..Default::default()
                    })
                    .await
                    .map_err(Self::name_revert)
                    .context("failed to submit the Path 3 TEE nullify")
            },
        )
        .await?;
        ensure!(
            receipt.inner.status(),
            "the Path 3 TEE nullify reverted ({}); the game may check the TEE proof itself \
             rather than delegating to TEE_VERIFIER",
            receipt.transaction_hash
        );

        let state = Self::read_game_state(verifier, game.address).await?;
        ensure!(
            state.tee_prover == Address::ZERO,
            "the Path 3 TEE nullify confirmed ({}) but teeProver is still {}",
            receipt.transaction_hash,
            state.tee_prover
        );
        ensure!(
            state.zk_prover != Address::ZERO,
            "the Path 3 TEE nullify cleared the ZK proposal as well; there is nothing left to \
             dispute"
        );
        ensure!(
            state.countered_index == 0,
            "the Path 3 TEE nullify set counteredIndex to {}; expected 0 (an invalid ZK \
             proposal, not a challenge)",
            state.countered_index
        );

        // A real TEE nullification also nullifies the TEE verifier globally. The
        // mock reached that through the game's own `nullify` call and its real
        // registry guard, and the flag is storage, so it survives the restore.
        // Checked rather than assumed: a live TEE verifier would let other games
        // on the fork go on verifying TEE proofs, the one way this staged state
        // would differ from a genuine TEE-first Path 4.
        ensure!(
            verifier
                .verifier_nullified(tee_verifier)
                .await
                .context("failed to read the TEE verifier's nullified flag")?,
            "the TEE verifier at {tee_verifier} is still live after the Path 3 TEE nullify; the \
             fork would let other games verify TEE proofs that a real TEE-first Path 4 would have \
             blocked"
        );

        progress::step(Phase::Path3, 2, 5, "waiting for two challenger scans");
        Self::await_scans_after(config, "the TEE proof was dropped").await?;

        // Only now does the game become invalid, and every scan from here on
        // classifies it from its ZK-only shape.
        progress::step(Phase::Path3, 3, 5, "corrupting a root of the ZK-only game");
        Self::await_l2_state(config, verifier, &fork_config, game).await?;
        let checkpoint = match Checkpoint::patch(&fork_config, verifier).await {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                return Err(Self::blame_l2_if_down(error, config, "the L2 RPC")
                    .await
                    .wrap_err("failed to corrupt the ZK-only game on the fork"));
            }
        };

        info!(
            phase = %Phase::Path3,
            game = %game.address,
            tx_hash = %receipt.transaction_hash,
            zk_prover = %state.zk_prover,
            invalid_index = checkpoint.index,
            "staged Path 3: an invalid ZK-only proposal"
        );
        Ok((nonce, classified, checkpoint))
    }

    /// Runs `operation` with `verifier`'s code replaced by the mock verifier,
    /// restoring it either way.
    ///
    /// The restore is asserted, not assumed: leaving a permissive verifier on
    /// the fork in `real` mode would let every later assertion pass against a
    /// contract that verifies nothing. In `mock` mode the code restored is the
    /// mock itself, which is installed for the whole run.
    async fn with_mock_verifier<T>(
        provider: &RootProvider,
        verifier: Address,
        registry: Address,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let original = mock_verifier::install(provider, verifier, registry)
            .await
            .with_context(|| format!("failed to mock the verifier at {verifier}"))?;

        let outcome = operation.await;

        let restored = mock_verifier::restore(provider, &original).await.with_context(|| {
            format!("failed to restore the verifier at {verifier}; the fork is now unsound")
        });

        match (outcome, restored) {
            (Ok(value), Ok(())) => Ok(value),
            (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
            (Err(error), Err(restore_error)) => Err(error.wrap_err(format!("{restore_error:#}"))),
        }
    }

    /// Replaces both verifiers of every game under test with the mock, for the
    /// rest of the run.
    ///
    /// Games of one implementation share their verifiers, so this is normally
    /// two addresses; collecting them per game keeps it correct if the games come
    /// from different implementations. Bystanders on the same verifiers see the
    /// mock too, which is harmless: nothing on the fork submits proofs for them.
    async fn install_mock_verifiers(
        config: &Config,
        provider: &RootProvider,
        verifier: &AggregateVerifierContractClient,
        games: &[Address],
    ) -> Result<()> {
        let mut verifiers = BTreeSet::new();
        for &game in games {
            verifiers.insert(verifier.tee_verifier_address(game).await?);
            verifiers.insert(verifier.zk_verifier_address(game).await?);
        }
        for address in &verifiers {
            mock_verifier::install(provider, *address, config.anchor_state_registry_addr)
                .await
                .with_context(|| format!("failed to install the mock verifier at {address}"))?;
        }
        info!(
            phase = %Phase::Setup,
            verifiers = ?verifiers,
            "installed mock verifiers; proofs are no longer checked on this fork"
        );
        Ok(())
    }

    /// What the verifier used to check, checked here instead.
    ///
    /// A dispute carries the root its proof claims is correct at an index. The
    /// game only checks that root against its *own* stored one (it must differ,
    /// or for a challenged index match); that it is the *canonical* root was
    /// the proof's job. Under the mock verifier nothing checks it, so a
    /// challenger that proved the wrong root, or the wrong checkpoint, would
    /// still land its dispute. Every successful dispute the challenger sent to
    /// `game` must name the corrupted index and its canonical root.
    ///
    /// Read from the challenger's mined transactions, so it holds in `real`
    /// mode too, where it costs nothing and confirms what the proof proved.
    ///
    /// In `mock` mode the request behind the proof is checked as well. A real
    /// proof commits to the range, L1 head, interval, schedule and prover it
    /// was requested for, and the verifier rejects one whose journal does not
    /// match the game. The mock checks none of that, so a challenger asking
    /// for the wrong range would still land a dispute with the right index
    /// and root. It must have requested exactly what this checkpoint needs.
    async fn assert_disputes_prove_canonical(
        config: &Config,
        provider: &RootProvider,
        challenger: &PrivateKeySigner,
        game: Address,
        checkpoint: &Checkpoint,
        phase: Phase,
    ) -> Result<()> {
        let latest = provider.get_block_number().await?;
        let mut disputes = 0usize;
        for number in config.fork_block + 1..=latest {
            let Some(block) =
                provider.get_block_by_number(BlockNumberOrTag::Number(number)).full().await?
            else {
                continue;
            };
            for tx in block.transactions.into_transactions() {
                if tx.from() != challenger.address() || tx.to() != Some(game) {
                    continue;
                }
                let Some(call) = decode_dispute_calldata(tx.input()) else {
                    continue;
                };
                let receipt = provider
                    .get_transaction_receipt(tx.tx_hash())
                    .await?
                    .ok_or_else(|| eyre!("no receipt for mined transaction {}", tx.tx_hash()))?;
                // A reverted dispute changed nothing, so it proved nothing either.
                if !receipt.status() {
                    continue;
                }
                ensure!(
                    call.intermediate_root_index == U256::from(checkpoint.index)
                        && call.intermediate_root_to_prove == checkpoint.expected_root,
                    "the challenger's {:?} {} on game {game} proved root {} at index {}, but the \
                     corrupted checkpoint is index {} with canonical root {}",
                    call.kind,
                    tx.tx_hash(),
                    call.intermediate_root_to_prove,
                    call.intermediate_root_index,
                    checkpoint.index,
                    checkpoint.expected_root
                );
                disputes += 1;
            }
        }
        ensure!(
            disputes > 0,
            "game {game} was disputed, but no successful nullify or challenge from the challenger \
             to it was found after fork block {}",
            config.fork_block
        );
        info!(
            phase = %phase,
            game = %game,
            disputes,
            index = checkpoint.index,
            root = %checkpoint.expected_root,
            "every dispute proved the canonical root at the corrupted index"
        );

        if let Some(requests) = &config.mock_requests {
            let verifier = AggregateVerifierContractClient::new(provider.clone());
            let l1_head = verifier.l1_head(game).await?;
            let schedule = verifier.game_info(game).await?.l2_block_number;
            let expected = Self::expected_dispute_request(
                checkpoint,
                l1_head,
                schedule,
                challenger.address(),
            )?;
            let requested: Vec<_> = requests
                .snark_requests()
                .into_iter()
                .filter(|request| request.prover_address == challenger.address())
                .collect();
            ensure!(
                requested.contains(&expected),
                "the challenger disputed game {game}, but never requested the proof that \
                 dispute needs: expected {expected:?}, the challenger requested {requested:?}"
            );
            info!(
                phase = %phase,
                game = %game,
                start_block = checkpoint.start_block,
                block_count = checkpoint.block_count,
                l1_head = %l1_head,
                schedule_l2_block_number = schedule,
                "the challenger requested the proof a real dispute would need"
            );

            // The dispute landed, so the proof it carried came from a session
            // the mock served. Under `fail-first` that session's first attempt
            // failed, and only a re-request could have produced the proof.
            if config.mock_fault == MockFault::FailFirst {
                let (failures, requeues) = requests.faults_of(&expected).unwrap_or_default();
                ensure!(
                    failures >= 1 && requeues >= 1,
                    "the mock prover was set to fail the challenger's first attempt at the proof \
                     for game {game}, but its session shows {failures} injected failure(s) and \
                     {requeues} requeue(s); the dispute cannot have come from a recovered session"
                );
                info!(
                    phase = %phase,
                    game = %game,
                    injected_failures = failures,
                    requeues,
                    "the challenger recovered from a failed proof session"
                );
            }
        }
        Ok(())
    }

    /// The SNARK request a real proof of `checkpoint` on this game must come
    /// from: one checkpoint's range, the game's L1 head, its interval, a
    /// schedule pinned to the game's final L2 block, and the disputer as
    /// prover. Mirrors what the challenger builds (`build_zk_request`) and
    /// what the contract reconstructs into the journal.
    fn expected_dispute_request(
        checkpoint: &Checkpoint,
        l1_head: B256,
        schedule_l2_block_number: u64,
        prover_address: Address,
    ) -> Result<SnarkPlonkProofRequest> {
        let intermediate_block_interval = NonZeroU64::new(checkpoint.interval)
            .ok_or_else(|| eyre!("checkpoint interval must be nonzero"))?;
        Ok(SnarkPlonkProofRequest {
            proof: ZkProofRequest {
                start_block_number: checkpoint.start_block,
                number_of_blocks_to_prove: checkpoint.block_count,
                sequence_window: None,
                l1_head: Some(l1_head),
                schedule_l2_block_number: Some(schedule_l2_block_number),
                intermediate_block_interval,
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            },
            prover_address,
        })
    }

    /// Path 3: the challenger must clear the invalid ZK-only proposal.
    ///
    /// Waiting for the ZK proof to go is unconditional — the game is invalid,
    /// and an E2E that returns `Ok` over an undisputed invalid game is worse
    /// than none. A timeout here fails the run.
    ///
    /// The route is then asserted, not inferred from the end state.
    /// [`Self::stage_path3`] never lets a scan see an invalid game with both
    /// proofs, so any `InvalidDualProposal` classification since `before`
    /// fails the run, and at least one new `InvalidZkProposal` classification
    /// is required.
    /// The counter is judged here rather than at staging time because the
    /// driver increments it only after awaiting `validate_game`, so by the end
    /// of the dispute cycle any scan of the game has long since counted.
    ///
    /// `submitted_before` is the dispute-submission count from before the game
    /// was patched. Exactly one dispute clears Path 3, so anything above that
    /// went somewhere this scenario never corrupted — and a dispute that
    /// reverts moves no game state, so the per-game assertions cannot see it.
    #[expect(clippy::too_many_arguments, reason = "assertion inputs, all distinct")]
    async fn await_path3(
        config: &Config,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        challenger: &PrivateKeySigner,
        game: Candidate,
        nonce: u64,
        submitted_before: f64,
        before: Classifications,
    ) -> Result<()> {
        let state = Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to nullify the invalid ZK-only proposal",
            || async {
                let state = Self::read_game_state(verifier, game.address).await?;
                Ok((state.zk_prover == Address::ZERO).then_some(state))
            },
        )
        .await?;

        let after = Classifications::fetch(config).await?;
        ensure!(
            after.dual <= before.dual,
            "the challenger classified {} game(s) as InvalidDualProposal during Path 3, but \
             staging waits out every scan that saw both proofs before it patches the root; game \
             {} may have been cleared as Path 4 rather than as an invalid ZK proposal",
            after.dual - before.dual,
            game.address
        );

        ensure!(
            state.tee_prover == Address::ZERO,
            "game {} grew a TEE proof during Path 3; only the challenger was acting on the fork",
            game.address
        );
        ensure!(
            state.countered_index == 0,
            "the challenger challenged game {} at index {} instead of nullifying its invalid ZK \
             proposal",
            game.address,
            state.countered_index.saturating_sub(1)
        );
        Self::assert_challenger_acted(
            provider,
            challenger,
            nonce,
            "Path 3 invalid ZK proposal nullified",
        )
        .await?;

        // Positive confirmation of the path, not just of the end state. Every
        // assertion above is satisfied by *any* route to a cleared ZK proof; this
        // is the one that says the challenger got there through
        // `InvalidZkProposal`.
        ensure!(
            after.zk_only >= before.zk_only + 1.0,
            "game {} was nullified but the challenger classified no new InvalidZkProposal \
             (counter {} before staging, {} after); Path 3 was cleared through some other path",
            game.address,
            before.zk_only,
            after.zk_only
        );

        let submitted = Self::disputes_submitted(config).await? - submitted_before;
        ensure!(
            submitted <= 1.0,
            "the challenger submitted {submitted} disputes to clear Path 3, which takes one; the \
             extra ones went to a game this scenario never corrupted, and a dispute that reverts \
             leaves its game state untouched"
        );

        info!(
            phase = %Phase::Path3,
            verdict = %Verdict::Pass,
            game = %game.address,
            disputes = submitted,
            "Path 3: invalid ZK proposal nullified"
        );
        Ok(())
    }

    /// Names the Solidity error behind a reverted dispute-game transaction.
    ///
    /// The tx manager reports a revert as a bare selector, which is unreadable
    /// in a log without the ABI to hand: a zeronet run died on `0x09bde339`
    /// and naming it `InvalidProof()` took a manual keccak sweep over the
    /// contract's 41 error signatures. Errors carrying no revert data pass
    /// through unchanged.
    fn name_revert<E>(error: E) -> eyre::Report
    where
        E: RevertData + std::error::Error + Send + Sync + 'static,
    {
        error.revert_data().map_or_else(
            || eyre!("{error}"),
            |data| eyre!("{error}").wrap_err(format!("reverted with {}", describe_revert(&data))),
        )
    }

    /// Waits until no scan that began before now can still act on the fork.
    ///
    /// A challenger step classifies every game in one pass, advances
    /// `games_scanned_total` once when that pass ends, and then validates and
    /// disputes from that classification. The first advance after now may
    /// belong to a pass that read the fork before `after`. The second belongs
    /// to a pass that began only once that step had finished processing, so
    /// every later step classifies from the fork as it is now.
    async fn await_scans_after(config: &Config, after: &str) -> Result<()> {
        let mut seen = Self::games_scanned(config).await?;
        for _ in 0..2 {
            let previous = seen;
            seen = Self::poll_until(
                config,
                config.dispute_timeout,
                &format!("the challenger to finish a scan that began after {after}"),
                || async move {
                    let now = Self::games_scanned(config).await?;
                    Ok((now > previous).then_some(now))
                },
            )
            .await?;
        }
        info!(after, "every challenger scan since started after this point");
        Ok(())
    }

    async fn games_scanned(config: &Config) -> Result<f64> {
        let scrape = Scrape::fetch(&config.challenger_metrics_url).await?;
        Ok(scrape.sum("base_challenger_games_scanned_total"))
    }

    /// Total dispute transactions the challenger has submitted, reverted or not.
    ///
    /// Counted at submission rather than from game state: a dispute that
    /// reverts moves nothing on-chain, so it is invisible to every other
    /// assertion in this test.
    async fn disputes_submitted(config: &Config) -> Result<f64> {
        let scrape = Scrape::fetch(&config.challenger_metrics_url).await?;
        Ok(scrape.sum("base_challenger_nullify_tx_submitted_total")
            + scrape.sum("base_challenger_challenge_tx_submitted_total"))
    }

    /// Hands the fork and a funded key to the challenger sidecar, which is
    /// blocked on this file appearing.
    ///
    /// Written via a rename so the sidecar can never source a partial file.
    ///
    /// The challenger claims bonds for its own key only, as production claims
    /// for its own. Bond discovery runs every `BOND_DISCOVERY_INTERVAL` so the
    /// bonds phase takes seconds, and covers games created within
    /// `bond_lookback`.
    fn release_challenger(
        path: &Path,
        fork_url: &Url,
        zk_rpc_url: &Url,
        signer: &PrivateKeySigner,
        bond_lookback: Duration,
    ) -> Result<()> {
        // Sourced after /envmapper/mapping.env, so these override the
        // config-service values for the run.
        //
        // The unsets are load-bearing. `--private-key` and `--signer-endpoint`
        // are `conflicts_with` in the shared signer CLI, and clap counts an
        // env-sourced value as present, so a mapping that carries the
        // production sidecar variables makes the challenger refuse to start.
        let contents = format!(
            "unset BASE_CHALLENGER_SIGNER_ENDPOINT\n\
             unset BASE_CHALLENGER_SIGNER_ADDRESS\n\
             export BASE_CHALLENGER_L1_ETH_RPC={}\n\
             export BASE_CHALLENGER_ZK_RPC_URL={}\n\
             export BASE_CHALLENGER_PRIVATE_KEY={}\n\
             export BASE_CHALLENGER_BOND_CLAIM_ADDRESSES={}\n\
             export BASE_CHALLENGER_BOND_DISCOVERY_INTERVAL={}\n\
             export BASE_CHALLENGER_BOND_DISCOVERY_LOOKBACK_DURATION={}s\n",
            shell_quote(fork_url.as_str()),
            shell_quote(zk_rpc_url.as_str()),
            shell_quote(&hex::encode_prefixed(signer.to_bytes())),
            signer.address(),
            BOND_DISCOVERY_INTERVAL,
            bond_lookback.as_secs(),
        );

        let staging = path.with_extension("tmp");
        std::fs::write(&staging, contents)
            .with_context(|| format!("failed to write {}", staging.display()))?;
        std::fs::rename(&staging, path)
            .with_context(|| format!("failed to publish {}", path.display()))?;

        info!(
            challenger_address = %signer.address(),
            env_file = %path.display(),
            "released the challenger onto the fork"
        );
        Ok(())
    }

    /// Waits until the challenger is up and has completed a scan.
    async fn await_first_scan(config: &Config) -> Result<()> {
        Self::poll_until(
            config,
            config.startup_timeout,
            "the challenger to complete a scan",
            || async {
                let scrape = Scrape::fetch(&config.challenger_metrics_url).await?;
                Ok((scrape.sum("base_challenger_up") >= 1.0
                    && scrape.sum("base_challenger_games_scanned_total") > 0.0)
                    .then_some(()))
            },
        )
        .await
    }

    /// Logs the version the challenger under test reports in `base_info`.
    ///
    /// The challenger is a separate image, pinned separately, so this is the
    /// driver's only view of what it is testing. Best effort: a failed scrape or
    /// a missing series is logged as unknown rather than failing the run, and a
    /// failed scrape logs its error first so the two can be told apart.
    async fn log_challenger_build(config: &Config) {
        let scrape = match Scrape::fetch(&config.challenger_metrics_url).await {
            Ok(scrape) => scrape,
            Err(error) => {
                warn!(phase = %Phase::Setup, error = %error, "failed to read the challenger's base_info");
                Scrape::default()
            }
        };
        info!(
            phase = %Phase::Setup,
            challenger_version = scrape.label_value("base_info", "version").unwrap_or("unknown"),
            challenger_binary = scrape.label_value("base_info", "binary").unwrap_or("unknown"),
            "challenger under test"
        );
    }

    /// Positive case: a challenger that disputes valid games fails here.
    ///
    /// The dual-proof game is still valid at this point (canonical roots,
    /// `counteredIndex == 0`) and must be left alone.
    async fn assert_quiet_on_valid_games(config: &Config) -> Result<()> {
        let before = Scrape::fetch(&config.challenger_metrics_url).await?;

        // Cumulative, not a delta. `games_scanned_total` is incremented for the
        // whole scanned range before any candidate is validated, so a scan that
        // has already completed can have disputed something before this
        // baseline was taken; a delta comparison would absorb it into `before`
        // and pass.
        for metric in DISPUTE_COUNTERS {
            let total = before.sum(metric);
            ensure!(
                total == 0.0,
                "{metric} is already {total} on the first completed scan; the challenger \
                 disputed something before the observation window opened, or the fork source \
                 carries a genuinely invalid game"
            );
        }
        let structural_before = before.sum(STRUCTURAL_VALIDATION_ERRORS);
        ensure!(
            structural_before == 0.0,
            "{STRUCTURAL_VALIDATION_ERRORS} is already {structural_before} on the first completed \
             scan; the challenger rejected a valid game as structurally malformed"
        );

        Self::observe(config.quiet_window, "the challenger against an unmodified fork").await;
        let after = Scrape::fetch(&config.challenger_metrics_url).await?;

        // `games_scanned_total` counts attempted factory indices and is
        // incremented even when every game query fails, so it cannot show that
        // any game was actually looked at. The validation histogram is closer
        // but still counts attempts, because its latency is recorded from a
        // drop guard that fires on the error path too. Subtracting the error
        // counter leaves the validations that actually computed a root.
        let attempted = after.sum(VALIDATIONS) - before.sum(VALIDATIONS);
        let failed = after.sum(VALIDATION_ERRORS) - before.sum(VALIDATION_ERRORS);
        let structural_errors =
            after.sum(STRUCTURAL_VALIDATION_ERRORS) - before.sum(STRUCTURAL_VALIDATION_ERRORS);
        ensure!(
            structural_errors == 0.0,
            "{STRUCTURAL_VALIDATION_ERRORS} advanced by {structural_errors} while every game on \
             the fork was valid"
        );
        let validated = attempted - failed;
        let scanned = after.sum("base_challenger_games_scanned_total")
            - before.sum("base_challenger_games_scanned_total");
        ensure!(
            validated > 0.0,
            "the challenger completed no validation in {:?} ({attempted} attempted, {failed} \
             failed, {scanned} indices scanned); a quiet window over games it never managed to \
             check proves nothing",
            config.quiet_window
        );

        for metric in DISPUTE_COUNTERS {
            let delta = after.sum(metric) - before.sum(metric);
            ensure!(
                delta == 0.0,
                "{metric} advanced by {delta} while every game on the fork was valid"
            );
        }

        // Some failures are tolerable — they are usually the L2 RPC rather than
        // the challenger — so they are reported rather than fatal. A storm that
        // swallows every game fails the assertion above instead.
        if failed > 0.0 {
            warn!(validation_errors = failed, "the challenger reported validation errors");
        }

        info!(
            phase = %Phase::QuietWindow,
            verdict = %Verdict::Pass,
            games_validated = validated,
            indices_scanned = scanned,
            "the challenger left every valid game alone"
        );
        Ok(())
    }

    /// Path 1: patch game A and wait for a TEE nullify or ZK challenge.
    async fn run_path1(
        config: &Config,
        fork_url: &Url,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        driver: &PrivateKeySigner,
        challenger: &PrivateKeySigner,
        game: Candidate,
    ) -> Result<(Path1Outcome, Checkpoint)> {
        let fork_config = Self::fork_config(config, fork_url, driver, game);
        // Before the patch, not after. `Checkpoint::patch` mutates the game and
        // then reads it back several times; a challenger that scans during
        // those readbacks would have already spent the nonce this baseline is
        // meant to precede, and its correct dispute would read as nobody's.
        let nonce = provider.get_transaction_count(challenger.address()).await?;
        progress::step(Phase::Path1, 1, 3, "corrupting a root of game A");
        Self::await_l2_state(config, verifier, &fork_config, game).await?;
        let checkpoint = match Checkpoint::patch(&fork_config, verifier).await {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                return Err(Self::blame_l2_if_down(error, config, "the L2 RPC")
                    .await
                    .wrap_err("failed to corrupt an intermediate output root on the fork"));
            }
        };
        info!(
            game = %game.address,
            invalid_index = checkpoint.index,
            start_block = checkpoint.start_block,
            target_block = checkpoint.target_block(),
            "corrupted intermediate output root; waiting for the challenger to dispute"
        );
        progress::step(Phase::Path1, 2, 3, "waiting for the challenger to dispute game A");

        let outcome = Self::await_dispute(
            config,
            verifier,
            provider,
            game.address,
            challenger,
            nonce,
            checkpoint.index + 1,
            Phase::Path1,
        )
        .await?;
        Self::assert_disputes_prove_canonical(
            config,
            provider,
            challenger,
            game.address,
            &checkpoint,
            Phase::Path1,
        )
        .await?;
        Ok((outcome, checkpoint))
    }

    /// The challenger must leave game A alone once it has acted on it.
    ///
    /// After a ZK challenge this is Path 2 skip: a legitimate challenge of a
    /// wrong TEE root must stand, and a challenger that "defends" it fails
    /// here. After a TEE nullify there is no challenge to leave standing, and
    /// the same window instead proves the challenger does not re-dispute a game
    /// it has already nullified. Both branches are checked, so idempotence is
    /// covered on every run rather than only on the ZK half.
    ///
    /// The nonce is watched alongside the state because a dispute that reverts
    /// moves none of the three fields: a challenger stuck re-challenging a
    /// legitimate challenge, or re-nullifying an already-nullified game, is
    /// invisible to the state comparison alone.
    ///
    /// The `path1-path2` scenario restores the canonical root after this
    /// window, turning the recorded challenge into Path 2's fraudulent case.
    async fn assert_game_a_settled(
        config: &Config,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        challenger: &PrivateKeySigner,
        game: Candidate,
        path1: Path1Outcome,
    ) -> Result<()> {
        let claim = match path1 {
            Path1Outcome::ZkChallenge => "Path 2 skip: a legitimate ZK challenge must stand",
            Path1Outcome::TeeNullify => {
                "idempotence: an already-nullified game must not be disputed again"
            }
        };

        let before = Self::read_game_state(verifier, game.address).await?;
        // Nothing on the fork is disputable for the length of this window —
        // game B is still valid and the bystanders always were — so the
        // challenger has no reason to send anything at all. A fee-bumped
        // replacement reuses its nonce, so only a genuinely new transaction
        // moves this.
        let nonce_before = provider.get_transaction_count(challenger.address()).await?;
        info!(
            game = %game.address,
            window = ?config.quiet_window,
            state = ?before,
            claim,
            "observing the settle window"
        );
        Self::observe(config.quiet_window, "the settle window").await;

        let after = Self::read_game_state(verifier, game.address).await?;
        let nonce_after = provider.get_transaction_count(challenger.address()).await?;
        ensure!(
            after == before,
            "{claim} — game {} moved from {before:?} to {after:?}",
            game.address
        );
        ensure!(
            nonce_after == nonce_before,
            "{claim} — game {} is unchanged, but the challenger sent {} transaction(s) during the \
             settle window; a dispute that reverts leaves the game state untouched",
            game.address,
            nonce_after - nonce_before
        );

        // The settle window carries two different claims depending on how Path 1
        // landed, so the phase follows the claim rather than the call site.
        let phase = match path1 {
            Path1Outcome::ZkChallenge => Phase::Path2Skip,
            Path1Outcome::TeeNullify => Phase::Path1,
        };
        info!(
            phase = %phase,
            verdict = %Verdict::Pass,
            game = %game.address,
            claim,
            "the settle claim held"
        );
        Ok(())
    }

    /// Path 2 dispute: restore the correct TEE root underneath the recorded
    /// Path 1 challenge, then require the challenger to nullify that challenge.
    async fn run_path2(
        config: &Config,
        fork_config: ForkConfig,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        challenger: &PrivateKeySigner,
        game: Candidate,
        checkpoint: Checkpoint,
    ) -> Result<()> {
        let nonce = provider.get_transaction_count(challenger.address()).await?;
        progress::step(
            Phase::Path2Dispute,
            1,
            2,
            "restoring the canonical root under the challenge",
        );
        checkpoint
            .restore(&fork_config, verifier)
            .await
            .context("failed to restore the canonical root for Path 2")?;
        info!(
            game = %game.address,
            challenged_index = checkpoint.index,
            "restored the correct root; waiting for Path 2"
        );
        progress::step(
            Phase::Path2Dispute,
            2,
            2,
            "waiting for the challenger to nullify the challenge",
        );

        let state = Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to nullify the fraudulent ZK challenge",
            || async {
                let state = Self::read_game_state(verifier, game.address).await?;
                Ok((state.zk_prover == Address::ZERO && state.countered_index == 0)
                    .then_some(state))
            },
        )
        .await?;
        ensure!(
            state.tee_prover != Address::ZERO,
            "Path 2 cleared the TEE proof instead of the fraudulent ZK challenge"
        );
        Self::assert_challenger_acted(
            provider,
            challenger,
            nonce,
            "Path 2 fraudulent challenge nullified",
        )
        .await?;
        // Covers Path 1's challenge as well as this nullify: both name the same
        // index, and in both the canonical root is the one to prove.
        Self::assert_disputes_prove_canonical(
            config,
            provider,
            challenger,
            game.address,
            &checkpoint,
            Phase::Path2Dispute,
        )
        .await?;
        info!(
            phase = %Phase::Path2Dispute,
            verdict = %Verdict::Pass,
            game = %game.address,
            "Path 2: fraudulent ZK challenge nullified"
        );
        Ok(())
    }

    /// Reads everything the challenger is able to change about a game.
    async fn read_game_state(
        verifier: &AggregateVerifierContractClient,
        game: Address,
    ) -> Result<GameState> {
        Ok(GameState {
            tee_prover: verifier.tee_prover(game).await?,
            zk_prover: verifier.zk_prover(game).await?,
            countered_index: verifier.countered_index(game).await?,
        })
    }

    /// Records the prover state of every readable game in the lookback window
    /// apart from the two under test.
    ///
    /// Games whose prover fields do not read are skipped rather than fatal:
    /// they are a different verifier shape, so the challenger cannot move them
    /// through the fields this test watches.
    async fn snapshot_bystanders(
        config: &Config,
        factory: &DisputeGameFactoryContractClient,
        verifier: &AggregateVerifierContractClient,
        under_test: &[Address],
    ) -> Result<Vec<(Address, GameState)>> {
        let game_count = factory.game_count().await?;
        let floor = game_count.saturating_sub(config.game_lookback);

        let mut snapshot = Vec::new();
        for index in floor..game_count {
            let game = factory.game_at_index(index).await?;
            if under_test.contains(&game.proxy) {
                continue;
            }
            if let Ok(state) = Self::read_game_state(verifier, game.proxy).await {
                snapshot.push((game.proxy, state));
            }
        }

        info!(
            phase = %Phase::Setup,
            bystanders = snapshot.len(),
            lookback = game_count - floor,
            "snapshotted games the challenger must not touch"
        );
        Ok(snapshot)
    }

    /// The challenger may only have moved the games this test corrupted.
    ///
    /// Catches collateral damage the per-game assertions cannot see: a
    /// challenger misconfigured on `game_type`, one with a broken lookback, or
    /// one that starts disputing indiscriminately after its first dispute.
    ///
    /// The leniency in [`Self::snapshot_bystanders`] does not carry over here:
    /// it decides what to watch, this decides whether the run passes.
    async fn assert_bystanders_untouched(
        verifier: &AggregateVerifierContractClient,
        snapshot: &[(Address, GameState)],
    ) -> Result<()> {
        for (game, before) in snapshot {
            // Not skipped on a read failure, unlike the snapshot pass. Every
            // game in here already read cleanly once, so it is the shape this
            // check watches; a read that fails now is the RPC, and continuing
            // past it would drop a game from the only assertion that catches a
            // challenger disputing indiscriminately. Fail closed and say why.
            let after = Self::read_game_state(verifier, *game).await.with_context(|| {
                format!(
                    "failed to re-read bystander game {game}; it read cleanly when snapshotted, \
                     so the collateral-damage check could not be completed"
                )
            })?;
            ensure!(
                after == *before,
                "the challenger moved game {game}, which this test never corrupted: \
                 {before:?} -> {after:?}"
            );
        }

        info!(
            phase = %Phase::Bystanders,
            verdict = %Verdict::Pass,
            bystanders = snapshot.len(),
            "the challenger touched no game it was not given"
        );
        Ok(())
    }

    /// Path 4, plus Path 3 when the TEE proof is nullified first.
    ///
    /// A dual-proof game takes two disputes to clear, and the challenger is
    /// free to drop either proof first. If B is registered as a TEE proposer it
    /// nullifies the TEE proof, leaving a ZK-only game the next scan disputes as
    /// Path 3. B is normally a throwaway, unregistered key, so the TEE submission
    /// fails and the ZK fallback nullifies the global ZK verifier. The remaining
    /// TEE proof cannot then be challenged with another ZK proof on the same fork,
    /// so that branch ends after Path 4.
    ///
    /// Returns which proof went first and the corrupted checkpoint.
    async fn run_path4(
        config: &Config,
        fork_url: &Url,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        driver: &PrivateKeySigner,
        challenger: &PrivateKeySigner,
        game: Candidate,
    ) -> Result<(Path4Branch, Checkpoint)> {
        let fork_config = Self::fork_config(config, fork_url, driver, game);
        // Sampled before the patch for the reason given in `run_path1`.
        let nonce = provider.get_transaction_count(challenger.address()).await?;
        progress::step(Phase::Path4, 1, 3, "corrupting a root of dual-proof game B");
        Self::await_l2_state(config, verifier, &fork_config, game).await?;
        let checkpoint = match Checkpoint::patch(&fork_config, verifier).await {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                return Err(Self::blame_l2_if_down(error, config, "the L2 RPC")
                    .await
                    .wrap_err("failed to corrupt the dual-proof game on the fork"));
            }
        };
        info!(
            game = %game.address,
            invalid_index = checkpoint.index,
            start_block = checkpoint.start_block,
            target_block = checkpoint.target_block(),
            "corrupted dual-proof game; waiting for Path 4"
        );
        progress::step(Phase::Path4, 2, 3, "waiting for the challenger to drop one of B's proofs");

        // Path 4 is done when either proof is gone; which one tells us what the
        // game has become, and so which path must clear the remainder. Both
        // fields are read in the same observation because the challenger can
        // outrun `poll_interval` and clear both before the first look — reading
        // only `teeProver` there would call that "TEE first" and then wait for a
        // ZK nullify that has already happened.
        let (tee_cleared, zk_cleared) = Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to nullify one of the dual-proof game's two proofs",
            || async {
                let tee = verifier.tee_prover(game.address).await? == Address::ZERO;
                let zk = verifier.zk_prover(game.address).await? == Address::ZERO;
                Ok((tee || zk).then_some((tee, zk)))
            },
        )
        .await?;

        if tee_cleared && zk_cleared {
            info!(
                phase = %Phase::Path4,
                verdict = %Verdict::Pass,
                branch = "both-cleared",
                game = %game.address,
                "Path 4 and its follow-up both landed inside one poll"
            );
        } else if tee_cleared {
            info!(
                phase = %Phase::Path4,
                branch = "tee-first",
                game = %game.address,
                "Path 4: TEE proof nullified, ZK proof remains"
            );
            progress::step(
                Phase::Path4,
                3,
                3,
                "waiting for the challenger to ZK-nullify the remaining proof (Path 3 in situ)",
            );
            Self::poll_until(
                config,
                config.dispute_timeout,
                "the challenger to ZK-nullify the remaining proof",
                || async {
                    Ok((verifier.zk_prover(game.address).await? == Address::ZERO).then_some(()))
                },
            )
            .await?;
            info!(
                phase = %Phase::Path3,
                verdict = %Verdict::Pass,
                reached = "in-situ",
                game = %game.address,
                "Path 3: ZK proof nullified"
            );
        } else {
            info!(
                phase = %Phase::Path4,
                verdict = %Verdict::Pass,
                branch = "zk-fallback",
                game = %game.address,
                "Path 4: ZK fallback nullified, TEE proof remains"
            );
        }

        let expected_transactions = if tee_cleared { 2 } else { 1 };
        let nonce_after = provider.get_transaction_count(challenger.address()).await?;
        ensure!(
            nonce_after >= nonce + expected_transactions,
            "game {} changed but the challenger sent {} transaction(s), fewer than the expected \
             {expected_transactions}; something other than the challenger disputed it",
            game.address,
            nonce_after - nonce
        );
        Self::assert_disputes_prove_canonical(
            config,
            provider,
            challenger,
            game.address,
            &checkpoint,
            Phase::Path4,
        )
        .await?;
        info!(
            phase = %Phase::Path4,
            verdict = %Verdict::Pass,
            game = %game.address,
            transactions = nonce_after - nonce,
            "the challenger completed Path 4"
        );
        let branch = match (tee_cleared, zk_cleared) {
            (true, true) => Path4Branch::BothCleared,
            (true, false) => Path4Branch::TeeFirst,
            _ => Path4Branch::ZkFallback,
        };
        Ok((branch, checkpoint))
    }

    /// Negative case: the challenger must dispute the corrupted game, and it
    /// must be the challenger that does it.
    ///
    /// Both dispute paths count. A corrupted TEE-only game is Path 1, which
    /// tries a TEE proof first and falls back to a ZK challenge; insisting on
    /// `nullify` would fail the run whenever the TEE prover is briefly down.
    #[expect(clippy::too_many_arguments, reason = "assertion inputs, all distinct")]
    async fn await_dispute(
        config: &Config,
        verifier: &AggregateVerifierContractClient,
        provider: &RootProvider,
        game: Address,
        challenger: &PrivateKeySigner,
        nonce_before: u64,
        expected_countered: u64,
        phase: Phase,
    ) -> Result<Path1Outcome> {
        let outcome = Self::poll_until(
            config,
            config.dispute_timeout,
            "the challenger to dispute the corrupted game",
            || async {
                if verifier.tee_prover(game).await? == Address::ZERO {
                    return Ok(Some(Path1Outcome::TeeNullify));
                }
                let countered = verifier.countered_index(game).await? != 0;
                if countered && verifier.zk_prover(game).await? != Address::ZERO {
                    return Ok(Some(Path1Outcome::ZkChallenge));
                }
                Ok(None)
            },
        )
        .await?;

        // Outside the poll on purpose. `poll_until` swallows a predicate error
        // and retries, so an `ensure!` in there would surface as a timeout
        // rather than as the mismatch it is.
        if matches!(outcome, Path1Outcome::ZkChallenge) {
            let countered = verifier.countered_index(game).await?;
            let zk_prover = verifier.zk_prover(game).await?;
            ensure!(
                countered == expected_countered,
                "the challenger countered intermediate root {} of game {game}, but the root this \
                 run corrupted is {}; an accepted proof against a different checkpoint is not a \
                 dispute of the corruption",
                countered.saturating_sub(1),
                expected_countered.saturating_sub(1)
            );
            ensure!(
                zk_prover == challenger.address(),
                "game {game} was challenged by {zk_prover}, not by the challenger {}",
                challenger.address()
            );
        }

        let label = match outcome {
            Path1Outcome::TeeNullify => "nullified via TEE proof",
            Path1Outcome::ZkChallenge => "challenged via ZK proof",
        };
        // ponytail: a nonce bump plus the state change is enough to attribute
        // the dispute — A only signs setup, so a bump on B is still the
        // challenger. Walk the mined blocks for the calling address if this
        // ever needs to name the exact transaction.
        let nonce_after =
            Self::assert_challenger_acted(provider, challenger, nonce_before, label).await?;

        info!(
            phase = %phase,
            verdict = %Verdict::Pass,
            game = %game,
            outcome = label,
            transactions = nonce_after - nonce_before,
            "the challenger disputed the corrupted game"
        );
        Ok(outcome)
    }

    async fn assert_challenger_acted(
        provider: &RootProvider,
        challenger: &PrivateKeySigner,
        nonce_before: u64,
        outcome: &str,
    ) -> Result<u64> {
        let nonce_after = provider.get_transaction_count(challenger.address()).await?;
        ensure!(
            nonce_after > nonce_before,
            "the game was {outcome} but the challenger's nonce is unchanged at {nonce_before}; \
             something other than the challenger disputed it"
        );
        Ok(nonce_after)
    }

    /// Appends the challenger's failure counters to a dispute timeout, which is
    /// otherwise indistinguishable from "nothing happened".
    ///
    /// Also reads L2 state once. The challenger validates every root against
    /// the same L2 RPC, so a timeout while that node serves no state is the
    /// node's failure, and is marked as one.
    async fn annotate_timeout(error: eyre::Report, config: &Config) -> eyre::Report {
        let error = Self::blame_l2_if_down(error, config, "the L2 RPC at timeout").await;
        let Ok(scrape) = Scrape::fetch(&config.challenger_metrics_url).await else {
            return error;
        };
        error.wrap_err(format!(
            "challenger counters at timeout: invalid={} validation_errors={} \
             structural_validation_errors={} nullify_submitted={} nullify_reverted={} \
             challenge_submitted={} challenge_reverted={} pending_proofs={}",
            scrape.sum("base_challenger_games_invalid_total"),
            scrape.sum("base_challenger_validation_errors_total"),
            scrape.sum(STRUCTURAL_VALIDATION_ERRORS),
            scrape.sum("base_challenger_nullify_tx_submitted_total"),
            scrape.label_sum("base_challenger_nullify_tx_outcome_total", "reverted"),
            scrape.sum("base_challenger_challenge_tx_submitted_total"),
            scrape.label_sum("base_challenger_challenge_tx_outcome_total", "reverted"),
            scrape.sum("base_challenger_pending_proofs"),
        ))
    }

    /// [`Unavailable::blame_l2`] with a fresh probe of `config`'s L2 RPC.
    ///
    /// `Checkpoint::patch` reads the fork, then the L2 RPC, then writes the
    /// fork, so its failure is the node's only if the node is down now. A fork
    /// that died after the challenger was released stays a plain failure.
    async fn blame_l2_if_down(error: eyre::Report, config: &Config, what: &str) -> eyre::Report {
        let l2 = L2HttpProvider::new_http(config.l2_eth_rpc.clone());
        Unavailable::blame_l2(error, Unavailable::l2_state_unavailable(&l2).await, what)
    }

    /// Waits, for up to `l2_retry_budget`, until the L2 RPC serves the state
    /// behind `game`'s final root, the one every path corrupts.
    ///
    /// The same read `Checkpoint::patch` makes before it touches the fork, so
    /// a patch that follows this rarely meets a node that cannot answer.
    async fn await_l2_state(
        config: &Config,
        verifier: &AggregateVerifierContractClient,
        fork_config: &ForkConfig,
        game: Candidate,
    ) -> Result<()> {
        let block = verifier.game_info(game.address).await?.l2_block_number;
        Unavailable::retry(config.l2_retry_budget, config.poll_interval, "the L2 RPC", || {
            fork_config.output_root_at_block(block)
        })
        .await
        .with_context(|| {
            format!("the L2 RPC serves no state for game {} at block {block}", game.address)
        })?;
        Ok(())
    }

    fn fork_config(
        config: &Config,
        fork_url: &Url,
        driver: &PrivateKeySigner,
        candidate: Candidate,
    ) -> ForkConfig {
        ForkConfig {
            l1_rpc_url: fork_url.clone(),
            l2_provider: L2HttpProvider::new_http(config.l2_eth_rpc.clone()),
            prover_service_url: config.zk_rpc_url.clone(),
            dispute_game_factory: config.dispute_game_factory_addr,
            game_address: candidate.address,
            game_type: candidate.game_type,
            private_key: driver.clone(),
            intent: None,
            zk_backend: ZkBackend::default(),
            // The last checkpoint covers the most recent L2 blocks, which are
            // the ones the L2 RPC is most likely to still serve.
            invalid_index: Some(candidate.root_count - 1),
            patch_invalid_game: true,
            poll_interval: config.poll_interval,
            poll_timeout: config.dispute_timeout,
        }
    }

    /// Sleeps through an observation window, logging every [`HEARTBEAT`] so a
    /// quiet window is distinguishable from a hung driver.
    async fn observe(window: Duration, what: &str) {
        info!(observing = what, window_s = window.as_secs(), "observing {what}");
        let started = Instant::now();
        loop {
            let elapsed = started.elapsed();
            if elapsed >= window {
                return;
            }
            tokio::time::sleep(HEARTBEAT.min(window - elapsed)).await;
            let elapsed = started.elapsed();
            if elapsed < window {
                info!(
                    observing = what,
                    elapsed_s = elapsed.as_secs(),
                    window_s = window.as_secs(),
                    "still observing {what}"
                );
            }
        }
    }

    /// Polls `check` every `poll_interval` until it yields a value or `budget`
    /// elapses, logging every [`HEARTBEAT`] while it waits.
    async fn poll_until<T, F, Fut>(
        config: &Config,
        budget: Duration,
        waiting_for: &str,
        mut check: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Option<T>>>,
    {
        let mut last_error = None;
        let started = Instant::now();
        let mut next_heartbeat = HEARTBEAT;
        match tokio::time::timeout(budget, async {
            loop {
                let elapsed = started.elapsed();
                if elapsed >= next_heartbeat {
                    info!(
                        waiting_for,
                        elapsed_s = elapsed.as_secs(),
                        budget_s = budget.as_secs(),
                        "still waiting for {waiting_for}"
                    );
                    next_heartbeat += HEARTBEAT;
                }
                match check().await {
                    Ok(Some(value)) => return Ok(value),
                    Ok(None) => {}
                    // The fork and the challenger are both starting up; a read
                    // that fails now routinely succeeds on the next tick.
                    Err(error) => {
                        warn!(error = %error, "poll failed; retrying");
                        last_error = Some(error);
                    }
                }
                tokio::time::sleep(config.poll_interval).await;
            }
        })
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let msg = format!("timed out after {budget:?} waiting for {waiting_for}");
                let error = match last_error {
                    Some(error) => error.wrap_err(msg),
                    None => eyre!("{msg}"),
                };
                Err(Self::annotate_timeout(error, config).await)
            }
        }
    }

    fn resolve_selection_game_types(configured: &[u32], target: Option<u32>) -> Result<Vec<u32>> {
        let mut seen = BTreeSet::new();
        let deduped: Vec<u32> = configured.iter().copied().filter(|gt| seen.insert(*gt)).collect();
        ensure!(!deduped.is_empty(), "game-type must contain at least one game type");
        if let Some(target) = target {
            ensure!(
                deduped.contains(&target),
                "CHALLENGER_E2E_GAME_TYPE ({target}) must be listed in BASE_CHALLENGER_GAME_TYPE \
                 ({deduped:?})"
            );
            return Ok(vec![target]);
        }
        Ok(deduped)
    }

    fn validate_real_mode_hashes(
        prover: ProverMode,
        selection_types: &[u32],
        target: Option<u32>,
        expected_hashes: &HashMap<u32, B256>,
    ) -> Result<()> {
        if prover != ProverMode::Real || target.is_some() {
            return Ok(());
        }
        let unique_hashes: BTreeSet<B256> = expected_hashes.values().copied().collect();
        if unique_hashes.len() > 1 {
            return Err(eyre!(
                "multiple registered game types ({selection_types:?}) resolve to different \
                 ZK_AGGREGATE_HASH values ({expected_hashes:?}) in real prover mode; set \
                 CHALLENGER_E2E_GAME_TYPE to select the game type matching the live prover-service"
            ));
        }
        Ok(())
    }
}

/// Exposes the raw revert bytes an error carries, if any.
///
///
/// Two unrelated error types reach the same logging path, and only the bytes
/// matter to [`ChallengerE2e::name_revert`].
pub trait RevertData {
    /// Returns the EVM revert data, or `None` if this error is not a revert.
    fn revert_data(&self) -> Option<Bytes>;
}

impl RevertData for TxManagerError {
    fn revert_data(&self) -> Option<Bytes> {
        match self {
            Self::ExecutionReverted { data, .. } => data.clone(),
            _ => None,
        }
    }
}

impl RevertData for ProofSubmissionError {
    fn revert_data(&self) -> Option<Bytes> {
        match self {
            Self::TxManager(error) => error.revert_data(),
            _ => None,
        }
    }
}

/// Quotes `value` for a POSIX shell, so sourcing the env file assigns it
/// verbatim. A URL is free to carry `&`, `;` or `#`, which unquoted would end
/// or comment out the assignment and leave the sidecar with a truncated or
/// stale endpoint.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sourced by `/bin/sh` exactly as the sidecar does, so the assertion is on
    /// what the shell assigns rather than on the quoting itself.
    #[test]
    fn env_file_values_survive_sourcing_verbatim() {
        for value in [
            "http://127.0.0.1:41234/",
            "https://prover.example/rpc?a=1&b=2;c#frag",
            "it's $HOME `id` \\ \"quoted\"",
        ] {
            let script = format!("V={}; printf %s \"$V\"", shell_quote(value));
            let output =
                std::process::Command::new("/bin/sh").arg("-c").arg(&script).output().unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap(), value, "{script}");
        }
    }

    /// The point of the helper: a zeronet run failed on a bare `0x09bde339`,
    /// which cost a manual keccak sweep to identify.
    #[test]
    fn name_revert_names_the_error_instead_of_printing_a_selector() {
        let reverted = TxManagerError::ExecutionReverted {
            reason: None,
            data: Some(Bytes::from_static(&[0x09, 0xbd, 0xe3, 0x39])),
        };
        let report = format!("{:#}", ChallengerE2e::name_revert(reverted));
        assert!(report.contains("InvalidProof"), "{report}");

        // Through the submission wrapper too, which is the path that actually
        // failed on zeronet.
        let wrapped = ProofSubmissionError::TxManager(TxManagerError::ExecutionReverted {
            reason: None,
            data: Some(Bytes::from_static(&[0x09, 0xbd, 0xe3, 0x39])),
        });
        let report = format!("{:#}", ChallengerE2e::name_revert(wrapped));
        assert!(report.contains("InvalidProof"), "{report}");
    }

    #[test]
    fn name_revert_passes_through_errors_that_are_not_reverts() {
        let report = format!("{:#}", ChallengerE2e::name_revert(TxManagerError::NonceTooLow));
        assert!(report.contains("nonce too low"), "{report}");
        assert!(!report.contains("reverted with"), "{report}");
    }

    #[test]
    fn resolve_selection_game_types_deduplicates_and_enforces_target_membership() {
        assert_eq!(
            ChallengerE2e::resolve_selection_game_types(&[621, 622, 621], None).unwrap(),
            vec![621, 622]
        );
        assert_eq!(
            ChallengerE2e::resolve_selection_game_types(&[621, 622], Some(622)).unwrap(),
            vec![622]
        );
        assert!(ChallengerE2e::resolve_selection_game_types(&[621, 622], Some(999)).is_err());
        assert!(ChallengerE2e::resolve_selection_game_types(&[], None).is_err());
    }

    #[test]
    fn real_mode_allows_multiple_game_types_sharing_one_aggregation_hash() {
        let hash = B256::repeat_byte(0xAA);
        let expected = HashMap::from([(621, hash), (622, hash)]);
        ChallengerE2e::validate_real_mode_hashes(ProverMode::Real, &[621, 622], None, &expected)
            .unwrap();
    }

    #[test]
    fn real_mode_rejects_ambiguous_hashes_without_target() {
        let expected =
            HashMap::from([(621, B256::repeat_byte(0xAA)), (622, B256::repeat_byte(0xBB))]);
        let err = ChallengerE2e::validate_real_mode_hashes(
            ProverMode::Real,
            &[621, 622],
            None,
            &expected,
        )
        .unwrap_err();
        assert!(
            !Unavailable::is_infra(&err),
            "config error must not be marked Unavailable: {err:#}"
        );
        assert!(err.to_string().contains("CHALLENGER_E2E_GAME_TYPE"), "{err:#}");
    }

    #[test]
    fn mock_mode_allows_different_aggregation_hashes_without_target() {
        let expected =
            HashMap::from([(621, B256::repeat_byte(0xAA)), (622, B256::repeat_byte(0xBB))]);
        ChallengerE2e::validate_real_mode_hashes(ProverMode::Mock, &[621, 622], None, &expected)
            .unwrap();
    }

    #[test]
    fn transient_failures_are_excused_only_in_setup_before_the_release() {
        let transient = || eyre::eyre!("error sending request for url (http://localhost:18545/)");
        let infra = |phase, released| {
            Unavailable::is_infra(&ChallengerE2e::classify_failure(transient(), phase, released))
        };
        assert!(infra(Some(Phase::Setup), false));
        // A challenger that never starts fails `await_first_scan` this way.
        assert!(!infra(Some(Phase::Setup), true));
        assert!(!infra(Some(Phase::Path1), true));
        assert!(!infra(None, true));
        let assertion = eyre::eyre!("selected game has no intermediate roots");
        assert!(!Unavailable::is_infra(&ChallengerE2e::classify_failure(
            assertion,
            Some(Phase::Setup),
            false
        )));
    }

    /// These strings are what Datadog facets, dashboards and monitors filter
    /// on, so a rename is a breaking change to whatever watches them.
    #[test]
    fn phase_and_verdict_field_values_are_stable() {
        assert_eq!(Phase::Setup.as_str(), "setup");
        assert_eq!(Phase::QuietWindow.as_str(), "quiet-window");
        assert_eq!(Phase::Path1.as_str(), "path1");
        assert_eq!(Phase::Path2Skip.as_str(), "path2-skip");
        assert_eq!(Phase::Path2Dispute.as_str(), "path2-dispute");
        assert_eq!(Phase::Path3.as_str(), "path3");
        assert_eq!(Phase::Path4.as_str(), "path4");
        assert_eq!(Phase::Bystanders.as_str(), "bystanders");
        assert_eq!(Phase::Bonds.as_str(), "bonds");
        assert_eq!(Verdict::Pass.as_str(), "pass");
        assert_eq!(Verdict::Skip.as_str(), "skip");
        assert_eq!(Verdict::Fail.as_str(), "fail");

        // `Display` is what the `%` sigil uses in the tracing macros, so it has
        // to agree with `as_str` or the logs and this test diverge.
        assert_eq!(Phase::Path2Dispute.to_string(), Phase::Path2Dispute.as_str());
        assert_eq!(Verdict::Skip.to_string(), Verdict::Skip.as_str());
    }

    #[test]
    fn private_key_env_is_0x_hex_and_round_trips() {
        let signer = PrivateKeySigner::random();
        let encoded = hex::encode_prefixed(signer.to_bytes());
        assert!(encoded.starts_with("0x"), "{encoded}");
        assert_eq!(encoded.len(), 66);
        assert!(encoded[2..].chars().all(|c| c.is_ascii_hexdigit()));
        let parsed: PrivateKeySigner = encoded.parse().expect("challenger clap parse");
        assert_eq!(parsed.address(), signer.address());
    }
}
