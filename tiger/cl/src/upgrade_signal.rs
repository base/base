//! The L1 upgrade signal's startup read (`--upgrade-signal.mode startup-apply`): the
//! `ProtocolVersions` contract's activation schedule, read once before the CL and EL start and
//! applied to their fork times. The read, validation, fail-closed and retry rules are those of
//! base/base `crates/utilities/upgrade-signal` for a startup-apply node; live re-application
//! (`runtime-admin`) is not implemented.

use std::{
    cmp::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use base_common_genesis::{BaseUpgrade, RollupConfig, UpgradeActivation, UpgradeActivationSink};
use serde_json::json;

use crate::{BlockTag, L1Client};

/// The most schedule entries accepted from the contract.
pub const MAX_SCHEDULE_LENGTH: usize = 256;

/// The pause between startup reads while the contract is unreachable or empty.
pub const STARTUP_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// How many L1 read intervals before an unsupportable upgrade's activation startup refuses.
pub const HALT_LEAD_POLL_INTERVALS: u64 = 2;

/// `--upgrade-signal.mode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpgradeSignalMode {
    /// Observe only; the built-in schedule stays in force.
    #[default]
    MetricsOnly,
    /// Apply the L1 schedule once before startup.
    StartupApply,
}

/// `--upgrade-signal.l1-block-tag`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpgradeSignalTag {
    /// The finalized L1 block.
    #[default]
    Finalized,
    /// The safe L1 block.
    Safe,
    /// The latest L1 block.
    Latest,
}

impl UpgradeSignalTag {
    /// The live read interval at this tag, which sets the fail-closed lead time.
    pub const fn poll_interval(self) -> Duration {
        match self {
            Self::Finalized => Duration::from_secs(15 * 60),
            Self::Safe => Duration::from_secs(32 * 12),
            Self::Latest => Duration::from_secs(12),
        }
    }

    const fn block_tag(self) -> BlockTag {
        match self {
            Self::Finalized => BlockTag::Finalized,
            Self::Safe => BlockTag::Safe,
            Self::Latest => BlockTag::Latest,
        }
    }
}

/// The `--upgrade-signal.*` flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeSignalArgs {
    /// `--upgrade-signal.contract`, defaulted per chain.
    pub contract: Option<Address>,
    /// `--upgrade-signal.mode`.
    pub mode: UpgradeSignalMode,
    /// `--upgrade-signal.l1-block-tag`.
    pub tag: UpgradeSignalTag,
    /// `--upgrade-signal.l1-rpc`: the L1 RPC for schedule reads, `--l1-eth-rpc` when unset.
    pub l1_rpc: Option<String>,
}

impl UpgradeSignalArgs {
    /// The chain's contract when none is given (Base mainnet, Sepolia and zeronet).
    pub fn apply_chain_default(&mut self, l2_chain_id: u64) {
        let contract = match l2_chain_id {
            8453 => address!("7480Afc8D99a5c645c247dB5A1e4a4f440e6e095"),
            84532 => address!("15B721B12CF3b0C4400c8a2935A0Ae391c2eF65b"),
            763360 => address!("30e172aaC675c9fe5A64792F92C9fD4d3E7cA9Da"),
            _ => return,
        };
        self.contract.get_or_insert(contract);
    }
}

/// One upgrade's L1 signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpgradeSignal {
    /// The upgrade.
    pub upgrade: BaseUpgrade,
    /// Its activation timestamp; 0 means not scheduled.
    pub activation_timestamp: u64,
    /// The contract's minimum protocol version.
    pub protocol_version: U256,
}

impl UpgradeSignal {
    /// The activation the signal sets.
    pub const fn activation(&self) -> UpgradeActivation {
        match self.activation_timestamp {
            0 => UpgradeActivation::Never,
            timestamp => UpgradeActivation::Timestamp(timestamp),
        }
    }
}

/// The contract's schedule at one L1 block, in contract id order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeSchedule {
    /// The L1 block the schedule was read at.
    pub l1_block_number: u64,
    /// One signal per contract-backed upgrade the contract lists.
    pub signals: Vec<UpgradeSignal>,
}

/// Why a schedule read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// L1 could not be read; retried.
    Provider(String),
    /// The contract lists no upgrades; retried.
    Empty,
    /// The contract returned malformed data; startup stops.
    Decode(String),
}

impl UpgradeSchedule {
    /// Maps the contract's timestamps onto the upgrades by contract id: entry `i` is
    /// `BaseUpgrade::CONTRACT_VARIANTS[i]`. Entries for upgrades newer than this binary knows are
    /// ignored.
    pub fn from_contract(timestamps: &[u64], protocol_version: U256, l1_block_number: u64) -> Self {
        if timestamps.len() > BaseUpgrade::CONTRACT_VARIANTS.len() {
            eprintln!(
                "tiger-cl: upgrade signal: schedule lists {} upgrades, this binary knows {}; newest ignored",
                timestamps.len(),
                BaseUpgrade::CONTRACT_VARIANTS.len()
            );
        }
        let signals = BaseUpgrade::CONTRACT_VARIANTS
            .iter()
            .zip(timestamps)
            .map(|(&upgrade, &activation_timestamp)| UpgradeSignal { upgrade, activation_timestamp, protocol_version })
            .collect();
        Self { l1_block_number, signals }
    }

    /// Reads the schedule at the block `tag` names, pinning both calls to that block's hash.
    pub fn read(l1: &L1Client, contract: Address, tag: UpgradeSignalTag) -> Result<Self, ReadError> {
        let provider = |error: crate::L1Error| ReadError::Provider(format!("{error:?}"));
        let block = l1.block(tag.block_tag(), false).map_err(provider)?.ok_or_else(|| {
            ReadError::Provider("get L1 block failed: missing block for tag".into())
        })?;
        let call = |signature: &str| -> Result<Bytes, ReadError> {
            let data = Bytes::copy_from_slice(&keccak256(signature.as_bytes())[..4]);
            let value = l1
                .call("eth_call", json!([{ "to": contract, "input": data }, { "blockHash": block.hash }]))
                .map_err(provider)?;
            serde_json::from_value(value).map_err(|error| ReadError::Provider(format!("{signature}: {error}")))
        };
        let timestamps = decode_schedule(&call("getSchedule()")?)?;
        let protocol_version = decode_word(&call("minimumProtocolVersion()")?)?;
        let schedule = Self::from_contract(&timestamps, protocol_version, block.header.number);
        if schedule.signals.is_empty() {
            return Err(ReadError::Empty);
        }
        Ok(schedule)
    }

    /// The startup read of a startup-apply node: retries every [`STARTUP_RETRY_INTERVAL`] while L1
    /// is unreachable or the contract is empty, then validates the schedule against this
    /// binary's protocol version. An error stops startup.
    pub fn read_startup(l1: &L1Client, contract: Address, tag: UpgradeSignalTag) -> Result<Self, String> {
        let mut attempt = 1u64;
        let schedule = loop {
            match Self::read(l1, contract, tag) {
                Ok(schedule) => break schedule,
                Err(ReadError::Decode(error)) => return Err(format!("upgrade signal: {error}")),
                Err(error) => eprintln!(
                    "tiger-cl: upgrade signal: refusing to start without an authoritative L1 upgrade schedule; \
                     retrying: attempt={attempt} error={error:?}"
                ),
            }
            attempt += 1;
            std::thread::sleep(STARTUP_RETRY_INTERVAL);
        };
        for signal in &schedule.signals {
            eprintln!(
                "tiger-cl: upgrade signal: read upgrade={} activation_timestamp={} minimum_protocol_version={} l1_block={}",
                signal.upgrade.contract_id(),
                signal.activation_timestamp,
                signal.protocol_version,
                schedule.l1_block_number
            );
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        schedule.validate(node_protocol_version(), now, tag.poll_interval().as_secs() * HALT_LEAD_POLL_INTERVALS)?;
        Ok(schedule)
    }

    /// The startup checks: no unsupportable upgrade activating within `lead_secs` of `now`, and
    /// every positive activation carrying a protocol version `node_version` supports.
    pub fn validate(&self, node_version: U256, now: u64, lead_secs: u64) -> Result<(), String> {
        let supported = |signal: &UpgradeSignal| {
            signal.activation_timestamp == 0 || version_cmp(signal.protocol_version, node_version) != Ordering::Greater
        };
        if let Some(signal) =
            self.signals.iter().find(|s| !supported(s) && now.saturating_add(lead_secs) >= s.activation_timestamp)
        {
            return Err(format!(
                "upgrade signal: refusing to start (fail closed): upgrade {} activates at {} but this node's protocol \
                 version is below the minimum {}; upgrade this node",
                signal.upgrade.contract_id(),
                signal.activation_timestamp,
                signal.protocol_version
            ));
        }
        for signal in &self.signals {
            if signal.activation_timestamp > 0 && signal.protocol_version.is_zero() {
                return Err(format!(
                    "upgrade signal: upgrade {} is scheduled without a minimum protocol version",
                    signal.upgrade.contract_id()
                ));
            }
            if !supported(signal) {
                return Err(format!(
                    "upgrade signal: upgrade {} requires protocol version {}, above this node's",
                    signal.upgrade.contract_id(),
                    signal.protocol_version
                ));
            }
        }
        Ok(())
    }

    /// Applies the schedule to a rollup config and logs each change; returns how many upgrades
    /// were applied (scheduled), cleared and ignored.
    pub fn apply_to_rollup(&self, rollup: &mut RollupConfig) -> (usize, usize, usize) {
        let mut counts = (0, 0, 0);
        for signal in &self.signals {
            let activation = signal.activation();
            let supported = rollup.apply_activation(signal.upgrade, activation).unwrap_or_else(|never| match never {});
            let action = match (supported, activation) {
                (false, _) => {
                    counts.2 += 1;
                    "ignored"
                }
                (true, UpgradeActivation::Timestamp(_)) => {
                    counts.0 += 1;
                    "applied"
                }
                (true, UpgradeActivation::Never) => {
                    counts.1 += 1;
                    "cleared"
                }
            };
            eprintln!(
                "tiger-cl: upgrade signal: rollup config upgrade={} action={action} activation_timestamp={} l1_block={}",
                signal.upgrade.contract_id(),
                signal.activation_timestamp,
                self.l1_block_number
            );
        }
        counts
    }
}

/// This binary's protocol version: the crate's release version packed as
/// `major << 96 | minor << 64 | patch << 32`, or for a `0.0.0` development build the highest
/// version-type-0 version, which every minimum accepts.
pub fn node_protocol_version() -> U256 {
    let part = |text: &str| text.parse::<u32>().expect("numeric Cargo version");
    let (major, minor, patch) = (
        part(env!("CARGO_PKG_VERSION_MAJOR")),
        part(env!("CARGO_PKG_VERSION_MINOR")),
        part(env!("CARGO_PKG_VERSION_PATCH")),
    );
    let pack = |major: u32, minor: u32, patch: u32| {
        (U256::from(major) << 96) | (U256::from(minor) << 64) | (U256::from(patch) << 32)
    };
    if (major, minor, patch) == (0, 0, 0) { pack(u32::MAX, u32::MAX, u32::MAX) } else { pack(major, minor, patch) }
}

/// Orders packed protocol versions: version type (the top byte) first, so an unknown type ranks
/// above every type-0 version, then major, minor and patch, with a pre-release below its release.
/// The build and reserved bits are ignored.
pub fn version_cmp(a: U256, b: U256) -> Ordering {
    let key = |v: U256| {
        let limbs = v.as_limbs();
        let prerelease = limbs[0] as u32;
        (
            (limbs[3] >> 56) as u8,
            (limbs[1] >> 32) as u32,
            limbs[1] as u32,
            (limbs[0] >> 32) as u32,
            if prerelease == 0 { u64::MAX } else { u64::from(prerelease) },
        )
    };
    key(a).cmp(&key(b))
}

/// Decodes `getSchedule()`'s `uint64[]`, rejecting a non-canonical offset, more than
/// [`MAX_SCHEDULE_LENGTH`] entries, short data, and entries above `u64`.
pub fn decode_schedule(data: &[u8]) -> Result<Vec<u64>, ReadError> {
    let error = |reason: &str| ReadError::Decode(format!("getSchedule decode failed: {reason}"));
    if data.len() < 64 {
        return Err(error("return data is shorter than the schedule offset and length words"));
    }
    if U256::from_be_slice(&data[..32]) != U256::from(32) {
        return Err(error("schedule array has a non-canonical ABI offset"));
    }
    let length = U256::from_be_slice(&data[32..64]);
    if length > U256::from(MAX_SCHEDULE_LENGTH) {
        return Err(error(&format!("schedule declares {length} entries, exceeding the maximum {MAX_SCHEDULE_LENGTH}")));
    }
    let length = length.to::<usize>();
    let words = data.get(64..64 + 32 * length).ok_or_else(|| error("schedule entries are truncated"))?;
    words
        .chunks_exact(32)
        .map(|word| {
            if word[..24].iter().any(|&byte| byte != 0) {
                return Err(error("schedule entry exceeds uint64"));
            }
            Ok(u64::from_be_bytes(word[24..].try_into().expect("8 bytes")))
        })
        .collect()
}

fn decode_word(data: &[u8]) -> Result<U256, ReadError> {
    data.get(..32)
        .map(|word| U256::from_be_bytes::<32>(B256::from_slice(word).0))
        .ok_or_else(|| ReadError::Decode("minimumProtocolVersion decode failed: short return data".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abi(words: &[U256]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes::<32>()).collect()
    }

    #[test]
    fn schedule_decodes_and_maps_by_contract_id() {
        let data = abi(&[U256::from(32), U256::from(3), U256::from(10), U256::ZERO, U256::from(30)]);
        let timestamps = decode_schedule(&data).unwrap();
        assert_eq!(timestamps, vec![10, 0, 30]);
        let schedule = UpgradeSchedule::from_contract(&timestamps, U256::from(1), 7);
        let got: Vec<_> = schedule.signals.iter().map(|s| (s.upgrade, s.activation())).collect();
        assert_eq!(
            got,
            vec![
                (BaseUpgrade::Regolith, UpgradeActivation::Timestamp(10)),
                (BaseUpgrade::Canyon, UpgradeActivation::Never),
                (BaseUpgrade::Delta, UpgradeActivation::Timestamp(30)),
            ]
        );
        let too_long = abi(&[U256::from(32), U256::from(MAX_SCHEDULE_LENGTH + 1)]);
        assert!(matches!(decode_schedule(&too_long), Err(ReadError::Decode(_))));
        let bad_offset = abi(&[U256::from(64), U256::ZERO]);
        assert!(matches!(decode_schedule(&bad_offset), Err(ReadError::Decode(_))));
        let truncated = abi(&[U256::from(32), U256::from(2), U256::from(1)]);
        assert!(matches!(decode_schedule(&truncated), Err(ReadError::Decode(_))));
        let wide = abi(&[U256::from(32), U256::from(1), U256::from(u64::MAX) + U256::from(1)]);
        assert!(matches!(decode_schedule(&wide), Err(ReadError::Decode(_))));
    }

    #[test]
    fn validation_fails_closed_only_near_activation_and_on_bad_versions() {
        let v = |major: u32, prerelease: u32| (U256::from(major) << 96) | U256::from(prerelease);
        let schedule = |version: U256, at: u64| UpgradeSchedule {
            l1_block_number: 1,
            signals: vec![UpgradeSignal { upgrade: BaseUpgrade::Jovian, activation_timestamp: at, protocol_version: version }],
        };
        // A release satisfies its own release candidate, not the next major.
        assert!(schedule(v(2, 3), 100).validate(v(2, 0), 0, 10).is_ok());
        assert!(schedule(v(3, 0), 100).validate(v(2, 0), 95, 10).unwrap_err().contains("fail closed"));
        // Far off, a startup-apply node still refuses (strict): there is no live poller.
        assert!(schedule(v(3, 0), 100).validate(v(2, 0), 0, 10).unwrap_err().contains("requires"));
        // A clear needs no version; an activation without one is malformed.
        assert!(schedule(U256::ZERO, 0).validate(v(2, 0), 0, 10).is_ok());
        assert!(schedule(U256::ZERO, 100).validate(v(2, 0), 0, 10).is_err());
        // An unknown version type outranks everything; the dev-build version accepts any type-0 minimum.
        let unknown_type = U256::from(1) << 248;
        assert!(schedule(unknown_type, 100).validate(node_protocol_version(), 0, 10).is_err());
        assert!(schedule(v(u32::MAX, 0), 100).validate(node_protocol_version(), 0, 10).is_ok());
    }

    /// Reads Base mainnet's schedule (needs the network; `TIGER_L1_RPC` overrides the endpoint)
    /// and checks that applying it leaves the built-in rollup config's fork times unchanged.
    #[test]
    #[ignore]
    fn mainnet_schedule_matches_built_in_config() {
        let rpc = std::env::var("TIGER_L1_RPC").unwrap_or_else(|_| "https://ethereum-rpc.publicnode.com".into());
        let l1 = L1Client::new(&rpc, "http://127.0.0.1:1").unwrap();
        let mut args = UpgradeSignalArgs::default();
        args.apply_chain_default(8453);
        let schedule = UpgradeSchedule::read_startup(&l1, args.contract.unwrap(), UpgradeSignalTag::Finalized).unwrap();
        let built_in: RollupConfig = serde_json::from_str(crate::ROLLUP_8453).unwrap();
        let mut applied = built_in.clone();
        schedule.apply_to_rollup(&mut applied);
        assert_eq!(applied, built_in);
    }
}
