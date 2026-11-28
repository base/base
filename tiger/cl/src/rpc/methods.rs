//! The methods base-consensus's RPC actor registers, answered as it answers them
//! (crates/consensus/rpc, crates/consensus/service/src/actors/rpc): `healthz`, the `optimism_*`
//! rollup methods, the `opp2p_*` methods, and with `--rpc.enable-admin` the `admin_*` methods
//! of a validator (no sequencer).
//!
//! Param decoding follows jsonrpsee's generated code: named params (an object) decode into a
//! struct whose fields carry the Rust argument name, with snake and camel case aliases;
//! positional params decode one at a time. Methods without params ignore them.

use std::{
    net::IpAddr,
    sync::{Arc, Mutex, Weak, mpsc::Sender},
};

use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::B256;
use base_common_consensus::Predeploys;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_protocol::{L2BlockInfo, OutputRoot, SyncStatus};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{
    forward::Forwarder,
    jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND, Params, RpcError, Service},
    opp2p,
    p2p::{IpNetParam, Multiaddr, PeerId},
};
use crate::{Engine, Gossip, Heads, SafeDb, l2};

/// The JSON-RPC server error code base-consensus answers safe head lookups it cannot serve with.
const SAFE_HEAD_UNAVAILABLE: i32 = -32000;
/// base-consensus's admin error for sequencer methods on a node without a sequencer.
const SEQUENCER_UNAVAILABLE: i32 = -32001;
/// base-consensus's admin error when no upgrade signal is configured.
const UPGRADE_SIGNAL_UNAVAILABLE: i32 = -32004;

/// The `healthz` result.
#[derive(Debug, Serialize)]
struct Healthz {
    version: &'static str,
}

/// The `optimism_outputAtBlock` result (base-consensus's `OutputResponse`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutputResponse {
    version: B256,
    output_root: B256,
    block_ref: L2BlockInfo,
    withdrawal_storage_root: B256,
    state_root: B256,
    sync_status: SyncStatus,
}

/// The `optimism_safeHeadAtL1Block` result (base-consensus's `SafeHeadResponse`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SafeHeadResponse {
    l1_block: BlockNumHash,
    safe_head: BlockNumHash,
}

/// What the methods read: the CL's state, shared with the driver.
pub(super) struct Methods {
    /// The rollup config, as `optimism_rollupConfig` reports it.
    pub(super) rollup: Arc<RollupConfig>,
    /// The in-process EL.
    pub(super) engine: Arc<dyn Engine>,
    /// The heads the driver publishes.
    pub(super) heads: Arc<Mutex<Heads>>,
    /// The safe-head database, `None` when disabled.
    pub(super) safedb: Option<Arc<Mutex<SafeDb>>>,
    /// Whether the `admin_*` methods are served (`--rpc.enable-admin`).
    pub(super) admin: bool,
    /// Where `admin_postUnsafePayload` sends payloads; `None` fails it as base-consensus fails it
    /// once its network actor is gone.
    pub(super) unsafe_payloads: Option<Sender<Box<BaseExecutionPayloadEnvelope>>>,
    /// The execution client methods this server does not serve are forwarded to.
    pub(super) forward: Option<Forwarder>,
    /// The gossip transports, read by the `opp2p_*` methods; `None` or a gossip without libp2p
    /// answers as base-consensus with only tp2p running. Weak, so connection threads that outlive
    /// [`super::RpcHandle::stop`] do not keep [`crate::Cl::shutdown`] from shutting gossip down.
    pub(super) gossip: Option<Weak<Gossip>>,
}

impl std::fmt::Debug for Methods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let libp2p = self.gossip.as_ref().and_then(Weak::upgrade).is_some_and(|gossip| gossip.libp2p.is_some());
        f.debug_struct("Methods").field("admin", &self.admin).field("libp2p", &libp2p).finish_non_exhaustive()
    }
}

/// Decodes one param named `name` (positional or named), as jsonrpsee's generated code does.
pub(super) fn one<'a, T: Deserialize<'a>>(params: Params<'a>, name: &'static str) -> Result<T, RpcError> {
    if !params.is_object() {
        return params.sequence().next();
    }
    // jsonrpsee's `ParamsObject`: one field named `name`, aliased to its snake and camel case.
    match name {
        "block_number" => params.parse::<BlockNumberParams<T>>().map(|p| p.block_number),
        "connected" => params.parse::<ConnectedParams<T>>().map(|p| p.connected),
        "peer" => params.parse::<PeerParams<T>>().map(|p| p.peer),
        "ip" => params.parse::<IpParams<T>>().map(|p| p.ip),
        "subnet" => params.parse::<SubnetParams<T>>().map(|p| p.subnet),
        "payload" => params.parse::<PayloadParams<T>>().map(|p| p.payload),
        "unsafe_head" => params.parse::<UnsafeHeadParams<T>>().map(|p| p.unsafe_head),
        "mode" => params.parse::<ModeParams<T>>().map(|p| p.mode),
        _ => unreachable!("param {name} has no named form"),
    }
}

macro_rules! params_object {
    ($name:ident, $field:ident, $snake:literal, $camel:literal) => {
        #[derive(Deserialize)]
        struct $name<G0> {
            #[serde(alias = $snake, alias = $camel)]
            #[serde(rename = $snake)]
            $field: G0,
        }
    };
}

params_object!(BlockNumberParams, block_number, "block_number", "blockNumber");
params_object!(ConnectedParams, connected, "connected", "connected");
params_object!(PeerParams, peer, "peer", "peer");
params_object!(IpParams, ip, "ip", "ip");
params_object!(SubnetParams, subnet, "subnet", "subnet");
params_object!(PayloadParams, payload, "payload", "payload");
params_object!(UnsafeHeadParams, unsafe_head, "unsafe_head", "unsafeHead");
params_object!(ModeParams, mode, "mode", "mode");

pub(super) fn to_json<T: Serialize>(value: &T) -> Result<String, RpcError> {
    serde_json::to_string(value).map_err(|_| RpcError::code(INTERNAL_ERROR))
}

impl Service for Methods {
    fn call(&self, method: &str, params: Params<'_>) -> Result<String, RpcError> {
        match self.serve(method, params) {
            Some(result) => result,
            None => match &self.forward {
                Some(forward) => forward.call(method, params.0),
                None => Err(RpcError::code(METHOD_NOT_FOUND)),
            },
        }
    }
}

impl Methods {
    /// Answers `method`, or `None` when this server does not register it.
    fn serve(&self, method: &str, params: Params<'_>) -> Option<Result<String, RpcError>> {
        if method.starts_with("opp2p_") {
            let gossip = self.gossip.as_ref().and_then(Weak::upgrade);
            if let Some(libp2p) = gossip.as_ref().and_then(|gossip| gossip.libp2p.as_ref()) {
                return opp2p::serve(libp2p, method, params);
            }
        }
        let internal = || Err(RpcError::code(INTERNAL_ERROR));
        Some(match method {
            "healthz" => to_json(&Healthz { version: env!("CARGO_PKG_VERSION") }),
            "optimism_version" => to_json(&env!("CARGO_PKG_VERSION")),
            "optimism_rollupConfig" => to_json(&*self.rollup),
            "optimism_syncStatus" => to_json(&self.sync_status(&self.heads())),
            "optimism_outputAtBlock" => {
                one::<BlockNumberOrTag>(params, "block_number").and_then(|block| self.output_at_block(block))
            }
            "optimism_safeHeadAtL1Block" => {
                one::<BlockNumberOrTag>(params, "block_number").and_then(|block| self.safe_head_at_l1_block(block))
            }

            // Without libp2p, the p2p methods as base-consensus answers them over tp2p, whose network actor
            // drops p2p RPC requests: a query fails when its reply channel closes, a command
            // that needs no reply succeeds.
            "opp2p_self" | "opp2p_peerCount" | "opp2p_peerStats" | "opp2p_discoveryTable"
            | "opp2p_listBlockedPeers" | "opp2p_listBlockedAddrs" | "opp2p_listBlockedSubnets" => internal(),
            "opp2p_peers" => one::<bool>(params, "connected").and_then(|_| internal()),
            "opp2p_blockPeer" | "opp2p_unblockPeer" | "opp2p_protectPeer" | "opp2p_unprotectPeer" => {
                one::<String>(params, "peer").and_then(|peer| match PeerId::parse(&peer) {
                    Some(_) => Ok("null".into()),
                    None => Err(RpcError::code(INVALID_PARAMS)),
                })
            }
            "opp2p_blockAddr" | "opp2p_unblockAddr" => one::<IpAddr>(params, "ip").map(|_| "null".into()),
            "opp2p_blockSubnet" | "opp2p_unblockSubnet" => {
                one::<IpNetParam>(params, "subnet").map(|_| "null".into())
            }
            "opp2p_connectPeer" => one::<String>(params, "peer").and_then(|peer| match Multiaddr::parse(&peer) {
                None => Err(RpcError::new(INVALID_PARAMS, "Invalid multiaddr")),
                Some(address) if address.peer_id.is_none() => {
                    Err(RpcError::new(INVALID_PARAMS, "Impossible to extract peer ID from multiaddr"))
                }
                // The connect request is sent; the connected-peers query that follows fails.
                Some(_) => internal(),
            }),
            "opp2p_disconnectPeer" => one::<String>(params, "peer").and_then(|peer| match PeerId::parse(&peer) {
                Some(_) => internal(),
                None => Err(RpcError::code(INVALID_PARAMS)),
            }),

            _ if self.admin => return self.serve_admin(method, params),
            _ => return None,
        })
    }

    /// The `admin_*` methods of a validator: no sequencer, network access enabled, no upgrade
    /// signal.
    fn serve_admin(&self, method: &str, params: Params<'_>) -> Option<Result<String, RpcError>> {
        let no_sequencer = || Err(RpcError::new(SEQUENCER_UNAVAILABLE, "sequencer not available on this node"));
        Some(match method {
            "admin_postUnsafePayload" => one::<BaseExecutionPayloadEnvelope>(params, "payload").and_then(|payload| {
                let sent = self.unsafe_payloads.as_ref().is_some_and(|sender| sender.send(Box::new(payload)).is_ok());
                if sent { Ok("null".into()) } else { Err(RpcError::code(INTERNAL_ERROR)) }
            }),
            // tp2p has no pending dials to clear.
            "admin_clearPendingP2pConnections" => Ok("0".into()),
            "admin_sequencerActive" | "admin_stopSequencer" | "admin_conductorEnabled" | "admin_recoverMode"
            | "admin_overrideLeader" | "admin_resetDerivationPipeline" => no_sequencer(),
            "admin_startSequencer" => one::<B256>(params, "unsafe_head").and_then(|_| no_sequencer()),
            "admin_setRecoverMode" => one::<bool>(params, "mode").and_then(|_| no_sequencer()),
            "admin_refreshUpgradeSignal" => {
                Err(RpcError::new(UPGRADE_SIGNAL_UNAVAILABLE, "upgrade signal not configured on this node"))
            }
            _ => return None,
        })
    }

    fn heads(&self) -> Heads {
        *self.heads.lock().expect("heads lock")
    }

    /// The sync status from the L1 watcher's view and the engine's forkchoice, unknown blocks
    /// zeroed.
    fn sync_status(&self, heads: &Heads) -> SyncStatus {
        SyncStatus {
            current_l1: heads.derivation_origin.unwrap_or_default(),
            current_l1_finalized: heads.l1_finalized.unwrap_or_default(),
            head_l1: heads.l1_head.unwrap_or_default(),
            safe_l1: heads.l1_safe.unwrap_or_default(),
            finalized_l1: heads.l1_finalized.unwrap_or_default(),
            unsafe_l2: heads.sync.unsafe_head,
            local_safe_l2: heads.sync.local_safe_head,
            safe_l2: heads.sync.safe_head,
            finalized_l2: heads.sync.finalized_head,
        }
    }

    /// base-consensus's `EngineQueries::OutputAtBlock`. Every failure, including an unknown
    /// block, is an internal error: the engine drops the reply.
    fn output_at_block(&self, block: BlockNumberOrTag) -> Result<String, RpcError> {
        let heads = self.heads();
        let internal = |_| RpcError::code(INTERNAL_ERROR);
        let rpc_block: l2::RpcBlock = self.read("eth_getBlockByNumber", json!([block, true]))?;
        let block_ref = l2::block_info(&self.rollup, &rpc_block).map_err(internal)?;
        let header = &rpc_block.header;
        let storage_root = if self.rollup.is_feature_active_cascading(BaseFeature::L2ToL1MessageRoot, header.timestamp) {
            header.withdrawals_root.ok_or(RpcError::code(INTERNAL_ERROR))?
        } else {
            let proof: Value =
                self.read("eth_getProof", json!([Predeploys::L2_TO_L1_MESSAGE_PASSER, [], block]))?;
            serde_json::from_value(proof["storageHash"].clone()).map_err(|_| RpcError::code(INTERNAL_ERROR))?
        };
        let output = OutputRoot::from_parts(header.state_root, storage_root, header.hash);
        to_json(&OutputResponse {
            version: output.version(),
            output_root: output.hash(),
            block_ref,
            withdrawal_storage_root: output.bridge_storage_root,
            state_root: output.state_root,
            sync_status: self.sync_status(&heads),
        })
    }

    /// An EL read whose failure, or a `null` answer, is an internal error.
    fn read<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, RpcError> {
        let value = self.engine.call(method, &params).map_err(|_| RpcError::code(INTERNAL_ERROR))?;
        serde_json::from_value(value).map_err(|_| RpcError::code(INTERNAL_ERROR))
    }

    fn safe_head_at_l1_block(&self, block: BlockNumberOrTag) -> Result<String, RpcError> {
        let BlockNumberOrTag::Number(number) = block else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "optimism_safeHeadAtL1Block requires an explicit block number, not latest/earliest/pending",
            ));
        };
        let Some(safedb) = &self.safedb else {
            return Err(RpcError::new(SAFE_HEAD_UNAVAILABLE, "safe head tracking is disabled on this node"));
        };
        let Some((l1_number, entry)) = safedb.lock().expect("safedb lock").safe_head_at(number) else {
            return Err(RpcError::new(SAFE_HEAD_UNAVAILABLE, "safe head not found"));
        };
        to_json(&SafeHeadResponse {
            l1_block: BlockNumHash { number: l1_number, hash: entry.l1_hash },
            safe_head: BlockNumHash { number: entry.l2_number, hash: entry.l2_hash },
        })
    }
}
