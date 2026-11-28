//! Request generator: every method a consensus node serves, with valid, edge and malformed
//! parameters, plus raw transport cases (malformed JSON-RPC envelopes, batches, HTTP methods,
//! paths, headers and bodies).

use rand::{Rng, RngCore, rngs::StdRng, seq::IndexedRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::RawRequest;

/// How the harness compares the answers to a case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Class {
    /// Answers must be identical; a couple of retries absorb restarts.
    Static,
    /// Answers depend on the chain heads; identical once the nodes agree on the heads, so the
    /// case is retried for a while before it counts as a divergence.
    Live,
    /// Answers depend on node identity or peers (`opp2p_self`, peer lists); only their
    /// structure (keys and value types) is compared.
    Shape,
    /// Changes node state (block lists, recover mode); sent once to every node and compared
    /// exactly, never retried or minimized.
    Mutating,
}

/// The kind of one positional parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Param {
    /// An L2 `BlockNumberOrTag`.
    L2Block,
    /// An L1 `BlockNumberOrTag`.
    L1Block,
    /// A boolean.
    Bool,
    /// A libp2p peer id string.
    PeerId,
    /// An IP address.
    Ip,
    /// An IP subnet.
    Subnet,
    /// A multiaddr to dial.
    Multiaddr,
    /// A 32-byte hash.
    Hash,
    /// An execution payload envelope.
    Payload,
    /// An optional version string.
    OptString,
}

/// One method a consensus node serves.
#[derive(Debug, Clone, Copy)]
pub struct Method {
    /// JSON-RPC method name.
    pub name: &'static str,
    /// Positional parameters.
    pub params: &'static [Param],
    /// How answers are compared.
    pub class: Class,
    /// Relative frequency.
    pub weight: u32,
}

/// Every method base-consensus registers (`crates/consensus/rpc/src/jsonrpsee.rs`, merged in
/// `crates/consensus/service/src/actors/rpc/actor.rs`), plus the subscription names, which
/// are not callable over HTTP.
pub const METHODS: &[Method] = &[
    Method {
        name: "optimism_outputAtBlock",
        params: &[Param::L2Block],
        class: Class::Live,
        weight: 30,
    },
    Method {
        name: "optimism_safeHeadAtL1Block",
        params: &[Param::L1Block],
        class: Class::Live,
        weight: 30,
    },
    Method { name: "optimism_syncStatus", params: &[], class: Class::Live, weight: 10 },
    Method { name: "optimism_rollupConfig", params: &[], class: Class::Static, weight: 4 },
    Method { name: "optimism_version", params: &[], class: Class::Static, weight: 3 },
    Method { name: "healthz", params: &[], class: Class::Static, weight: 3 },
    Method {
        name: "base_upgradeReadiness",
        params: &[Param::OptString],
        class: Class::Live,
        weight: 4,
    },
    Method { name: "opp2p_self", params: &[], class: Class::Shape, weight: 3 },
    Method { name: "opp2p_peerCount", params: &[], class: Class::Shape, weight: 3 },
    Method { name: "opp2p_peers", params: &[Param::Bool], class: Class::Shape, weight: 3 },
    Method { name: "opp2p_peerStats", params: &[], class: Class::Shape, weight: 3 },
    Method { name: "opp2p_discoveryTable", params: &[], class: Class::Shape, weight: 3 },
    Method { name: "opp2p_blockPeer", params: &[Param::PeerId], class: Class::Mutating, weight: 3 },
    Method {
        name: "opp2p_unblockPeer",
        params: &[Param::PeerId],
        class: Class::Mutating,
        weight: 3,
    },
    Method { name: "opp2p_listBlockedPeers", params: &[], class: Class::Static, weight: 3 },
    Method { name: "opp2p_blockAddr", params: &[Param::Ip], class: Class::Mutating, weight: 3 },
    Method { name: "opp2p_unblockAddr", params: &[Param::Ip], class: Class::Mutating, weight: 3 },
    Method { name: "opp2p_listBlockedAddrs", params: &[], class: Class::Static, weight: 3 },
    Method {
        name: "opp2p_blockSubnet",
        params: &[Param::Subnet],
        class: Class::Mutating,
        weight: 3,
    },
    Method {
        name: "opp2p_unblockSubnet",
        params: &[Param::Subnet],
        class: Class::Mutating,
        weight: 3,
    },
    Method { name: "opp2p_listBlockedSubnets", params: &[], class: Class::Static, weight: 3 },
    Method {
        name: "opp2p_protectPeer",
        params: &[Param::PeerId],
        class: Class::Mutating,
        weight: 2,
    },
    Method {
        name: "opp2p_unprotectPeer",
        params: &[Param::PeerId],
        class: Class::Mutating,
        weight: 2,
    },
    Method {
        name: "opp2p_connectPeer",
        params: &[Param::Multiaddr],
        class: Class::Mutating,
        weight: 2,
    },
    Method {
        name: "opp2p_disconnectPeer",
        params: &[Param::PeerId],
        class: Class::Mutating,
        weight: 2,
    },
    Method {
        name: "admin_postUnsafePayload",
        params: &[Param::Payload],
        class: Class::Mutating,
        weight: 4,
    },
    Method {
        name: "admin_clearPendingP2pConnections",
        params: &[],
        // The count of pending connections cleared depends on the node's peers.
        class: Class::Shape,
        weight: 1,
    },
    Method { name: "admin_sequencerActive", params: &[], class: Class::Static, weight: 2 },
    Method {
        name: "admin_startSequencer",
        params: &[Param::Hash],
        class: Class::Mutating,
        weight: 2,
    },
    Method { name: "admin_stopSequencer", params: &[], class: Class::Mutating, weight: 2 },
    Method { name: "admin_conductorEnabled", params: &[], class: Class::Static, weight: 2 },
    Method { name: "admin_recoverMode", params: &[], class: Class::Static, weight: 2 },
    Method {
        name: "admin_setRecoverMode",
        params: &[Param::Bool],
        class: Class::Mutating,
        weight: 1,
    },
    Method { name: "admin_overrideLeader", params: &[], class: Class::Mutating, weight: 1 },
    Method { name: "admin_refreshUpgradeSignal", params: &[], class: Class::Mutating, weight: 1 },
    Method { name: "dev_taskQueueLength", params: &[], class: Class::Shape, weight: 1 },
    Method { name: "ws_subscribe_unsafe_head", params: &[], class: Class::Static, weight: 1 },
    Method { name: "ws_subscribe_safe_head", params: &[], class: Class::Static, weight: 1 },
    Method { name: "ws_subscribe_finalized_head", params: &[], class: Class::Static, weight: 1 },
    Method {
        name: "dev_subscribe_engine_queue_size",
        params: &[],
        class: Class::Static,
        weight: 1,
    },
];

/// `admin_resetDerivationPipeline` resets derivation on every node; the campaign sends it on
/// its own schedule, not from the random mix.
pub const RESET_DERIVATION: &str = "admin_resetDerivationPipeline";

/// Chain heights the generator aims parameters at, read from the reference node.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Heights {
    /// L2 unsafe head number.
    pub unsafe_l2: u64,
    /// L2 safe head number.
    pub safe_l2: u64,
    /// L2 finalized head number.
    pub finalized_l2: u64,
    /// L1 head number.
    pub head_l1: u64,
    /// L1 block derivation has reached.
    pub current_l1: u64,
    /// L1 finalized number.
    pub finalized_l1: u64,
    /// L1 block of the rollup genesis.
    pub genesis_l1: u64,
}

/// One request and how to compare its answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Case {
    /// Short description used to group findings, such as `optimism_outputAtBlock/hex-number`.
    pub label: String,
    /// Method name, or `transport` for raw cases.
    pub method: String,
    /// Comparison class.
    pub class: Class,
    /// The exact request.
    pub req: RawRequest,
}

/// Produces cases from a seeded RNG.
#[derive(Debug)]
pub struct Generator {
    /// Random source.
    pub rng: StdRng,
    /// Current heights.
    pub heights: Heights,
    /// A recent execution payload envelope built from the reference's execution node, used as a
    /// base for `admin_postUnsafePayload`.
    pub recent_payload: Option<Value>,
    /// Peer ids the generator may never block (the nodes' real peers).
    pub protected_peers: Vec<String>,
    /// Includes `admin_postUnsafePayload` payloads with undecodable transactions.
    pub undecodable_tx_payloads: bool,
}

const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

impl Generator {
    /// Picks the next case: 85% method calls, 15% raw transport cases.
    pub fn next_case(&mut self) -> Case {
        if self.rng.random_ratio(15, 100) { self.transport_case() } else { self.method_case() }
    }

    /// A call to a weighted-random method with valid or malformed parameters.
    pub fn method_case(&mut self) -> Case {
        let total: u32 = METHODS.iter().map(|m| m.weight).sum();
        let mut pick = self.rng.random_range(0..total);
        let method = *METHODS
            .iter()
            .find(|m| {
                if pick < m.weight {
                    true
                } else {
                    pick -= m.weight;
                    false
                }
            })
            .expect("weights cover the range");
        self.call_case(method)
    }

    /// A call to `method`.
    pub fn call_case(&mut self, method: Method) -> Case {
        let mut labels = Vec::new();
        let mut params: Vec<Value> = method
            .params
            .iter()
            .map(|p| {
                let (v, l) = self.param(*p);
                labels.push(l);
                v
            })
            .collect();
        // Optional trailing parameters may be left out.
        if method.params.last() == Some(&Param::OptString) && self.rng.random_bool(0.3) {
            params.pop();
            labels.pop();
            labels.push("omitted".into());
        }
        let mut params = Value::Array(params);
        let mut shape = "array";
        match self.rng.random_range(0..100) {
            0..=4 => {
                params = json!([]);
                shape = "no-args";
            }
            5..=8 => {
                params.as_array_mut().expect("array").push(self.junk());
                shape = "extra-arg";
            }
            9..=10 => {
                params.as_array_mut().expect("array").push(Value::Null);
                shape = "extra-null";
            }
            11..=12 => {
                params = Value::Null;
                shape = "params-null";
            }
            13..=14 => {
                params = params
                    .as_array()
                    .and_then(|a| a.first().cloned())
                    .unwrap_or_else(|| json!("x"));
                shape = "params-scalar";
            }
            15..=16 => {
                let a = params.as_array().cloned().unwrap_or_default();
                params = Value::Object(
                    a.into_iter().enumerate().map(|(i, v)| (format!("p{i}"), v)).collect(),
                );
                shape = "params-object";
            }
            17 => {
                shape = "params-missing";
            }
            _ => {}
        }
        let mut body = json!({"jsonrpc": "2.0", "id": self.id(), "method": method.name});
        if shape != "params-missing" {
            body["params"] = params;
        }
        let label = format!("{}/{shape}/{}", method.name, labels.join(","));
        Case {
            label,
            method: method.name.into(),
            class: method.class,
            req: RawRequest::json_post(body.to_string()),
        }
    }

    fn id(&mut self) -> Value {
        match self.rng.random_range(0..20) {
            0 => json!("abc"),
            1 => json!(0),
            2 => json!(u64::MAX),
            3 => json!(-7),
            _ => json!(self.rng.random_range(1..1000)),
        }
    }

    fn quantity(&mut self, n: u64) -> (Value, &'static str) {
        match self.rng.random_range(0..20) {
            0 => (json!(n), "json-int"),
            1 => (json!(format!("0x{n:X}")), "hex-upper"),
            2 => (json!(format!("0x0{n:x}")), "hex-leading-zero"),
            3 => (json!(format!("0X{n:x}")), "hex-0X"),
            4 => (json!(n.to_string()), "decimal-string"),
            5 => (json!(format!("{n:x}")), "hex-no-prefix"),
            _ => (json!(format!("0x{n:x}")), "hex"),
        }
    }

    fn block(&mut self, anchors: &[u64]) -> (Value, String) {
        match self.rng.random_range(0..100) {
            0..=59 => {
                let a = *anchors.choose(&mut self.rng).expect("anchors");
                let delta: i64 = match self.rng.random_range(0..10) {
                    0..=5 => 0,
                    6..=7 => self.rng.random_range(-3..=3),
                    8 => self.rng.random_range(1..=3),
                    _ => -(self.rng.random_range(0..=a.min(1000)) as i64),
                };
                let n = a.saturating_add_signed(delta);
                let (v, l) = self.quantity(n);
                (v, format!("number-{l}"))
            }
            60..=74 => {
                let t = ["latest", "safe", "finalized", "pending", "earliest"]
                    .choose(&mut self.rng)
                    .expect("tags");
                (json!(t), format!("tag-{t}"))
            }
            75..=79 => {
                let n = [u64::MAX, u64::MAX - 1, 1 << 63, 1 << 32, 0, 1]
                    .choose(&mut self.rng)
                    .copied()
                    .expect("edges");
                let (v, l) = self.quantity(n);
                (v, format!("edge-{l}"))
            }
            _ => {
                let opts: [(Value, &str); 22] = [
                    (json!("0x"), "0x"),
                    (json!("0x10000000000000000"), "overflow"),
                    (json!("Latest"), "tag-case"),
                    (json!("LATEST"), "tag-upper"),
                    (json!(""), "empty"),
                    (json!(-1), "negative"),
                    (json!(1.5), "float"),
                    (json!(1e3), "exponent"),
                    (Value::Null, "null"),
                    (json!(true), "bool"),
                    (json!({}), "object"),
                    (json!([]), "array"),
                    (json!({"blockNumber": "0x1"}), "eip1898-number"),
                    (json!({"blockHash": format!("0x{}", "ab".repeat(32))}), "eip1898-hash"),
                    (json!("0xg1"), "bad-hex"),
                    (json!(" 0x1"), "space"),
                    (json!("-0x1"), "neg-hex"),
                    (json!("0x-1"), "hex-neg"),
                    (json!("safe "), "tag-space"),
                    (json!("x".repeat(5000)), "long"),
                    (json!("é"), "unicode"),
                    (json!(18446744073709551616.0_f64), "u64-overflow-int"),
                ];
                let (v, l) = opts.choose(&mut self.rng).cloned().expect("opts");
                (v, format!("bad-{l}"))
            }
        }
    }

    fn peer_id(&mut self) -> String {
        // Identity multihash of a secp256k1 protobuf public key: 0x00 0x25 0x08 0x02 0x12 0x21
        // then a 33-byte compressed key, base58btc encoded ("16Uiu2...").
        let mut bytes = vec![0x00, 0x25, 0x08, 0x02, 0x12, 0x21, 0x02];
        let mut key = [0u8; 32];
        self.rng.fill_bytes(&mut key);
        bytes.extend_from_slice(&key);
        Self::base58(&bytes)
    }

    fn base58(bytes: &[u8]) -> String {
        let mut digits: Vec<u8> = vec![0];
        for &b in bytes {
            let mut carry = b as u32;
            for d in &mut digits {
                carry += (*d as u32) << 8;
                *d = (carry % 58) as u8;
                carry /= 58;
            }
            while carry > 0 {
                digits.push((carry % 58) as u8);
                carry /= 58;
            }
        }
        let zeros = bytes.iter().take_while(|b| **b == 0).count();
        let mut s: String = std::iter::repeat_n('1', zeros).collect();
        s.extend(digits.iter().rev().skip_while(|d| **d == 0).map(|d| BASE58[*d as usize] as char));
        s
    }

    fn test_ip(&mut self) -> String {
        match self.rng.random_range(0..4) {
            0 => format!("192.0.2.{}", self.rng.random_range(0..=255)),
            1 => format!("198.51.100.{}", self.rng.random_range(0..=255)),
            2 => format!("203.0.113.{}", self.rng.random_range(0..=255)),
            _ => format!("2001:db8::{:x}", self.rng.random_range(0..=0xffff)),
        }
    }

    /// Returns a parameter value of kind `p` and a label for it.
    pub fn param(&mut self, p: Param) -> (Value, String) {
        let bad = self.rng.random_ratio(1, 5);
        match p {
            Param::L2Block => {
                let h = self.heights;
                self.block(&[h.unsafe_l2, h.safe_l2, h.finalized_l2, 0, 1, h.unsafe_l2 + 1])
            }
            Param::L1Block => {
                let h = self.heights;
                self.block(&[
                    h.head_l1,
                    h.current_l1,
                    h.finalized_l1,
                    h.genesis_l1,
                    0,
                    h.head_l1 + 1,
                ])
            }
            Param::Bool => {
                let opts = [json!(true), json!(false), json!("true"), json!(1), Value::Null];
                let i = if bad {
                    self.rng.random_range(2..opts.len())
                } else {
                    self.rng.random_range(0..2)
                };
                (opts[i].clone(), format!("bool-{i}"))
            }
            Param::PeerId => {
                if !bad {
                    return (json!(self.peer_id()), "peer".into());
                }
                let opts = [
                    json!(""),
                    json!("not-a-peer"),
                    json!(format!("{}x", self.peer_id())),
                    json!(&self.peer_id()[..20]),
                    json!("12D3KooWD3eckifWpRn9wQpMG9R9hX3sD158z7EqHWmweQAJU5SA"),
                    json!("QmYyQSo1c1Ym7orWxLYvCrM2EmxFTANf8wXmmE7DWjhx5N"),
                    json!(42),
                    Value::Null,
                ];
                let i = self.rng.random_range(0..opts.len());
                (opts[i].clone(), format!("bad-peer-{i}"))
            }
            Param::Ip => {
                if !bad {
                    return (json!(self.test_ip()), "ip".into());
                }
                let opts = [
                    "256.1.1.1",
                    "1.2.3",
                    "::ffff:192.0.2.1",
                    " 192.0.2.1",
                    "192.0.2.1:80",
                    "0.0.0.0",
                    "::",
                    "2001:db8::1%eth0",
                    "",
                    "192.0.2.01",
                ];
                let i = self.rng.random_range(0..opts.len());
                (json!(opts[i]), format!("bad-ip-{i}"))
            }
            Param::Subnet => {
                if !bad {
                    let ip = self.test_ip();
                    let len = if ip.contains(':') {
                        self.rng.random_range(32..=128)
                    } else {
                        self.rng.random_range(24..=32)
                    };
                    return (json!(format!("{ip}/{len}")), "subnet".into());
                }
                let opts = [
                    "192.0.2.0/33",
                    "2001:db8::/129",
                    "192.0.2.1",
                    "192.0.2.0/",
                    "/24",
                    "192.0.2.0/-1",
                    "192.0.2.0/024",
                    "abc",
                    "192.0.2.255/24",
                    "",
                ];
                let i = self.rng.random_range(0..opts.len());
                (json!(opts[i]), format!("bad-subnet-{i}"))
            }
            Param::Multiaddr => {
                let peer = self.peer_id();
                let opts = [
                    format!("/ip4/192.0.2.1/tcp/9222/p2p/{peer}"),
                    "/ip4/192.0.2.1/tcp/9222".to_string(),
                    format!("/ip6/2001:db8::1/tcp/9222/p2p/{peer}"),
                    format!("/dns4/example.invalid/tcp/9222/p2p/{peer}"),
                    "not-a-multiaddr".into(),
                    format!("/ip4/192.0.2.1/udp/9222/quic/p2p/{peer}"),
                    peer,
                    String::new(),
                ];
                let i = if bad { self.rng.random_range(1..opts.len()) } else { 0 };
                (json!(opts[i]), format!("maddr-{i}"))
            }
            Param::Hash => {
                let mut h = [0u8; 32];
                self.rng.fill_bytes(&mut h);
                let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
                if !bad {
                    return (json!(format!("0x{hex}")), "hash".into());
                }
                let opts = [
                    json!(hex.clone()),
                    json!(format!("0x{}", &hex[..62])),
                    json!(format!("0x{hex}00")),
                    json!(format!("0x{}", hex.to_uppercase())),
                    json!("0x"),
                    json!(1),
                ];
                let i = self.rng.random_range(0..opts.len());
                (opts[i].clone(), format!("bad-hash-{i}"))
            }
            Param::Payload => self.payload(),
            Param::OptString => {
                let opts = [
                    json!("v1.0.0"),
                    json!("v99.0.0"),
                    json!("0.0.1"),
                    json!(""),
                    json!("garbage"),
                    json!(1),
                    Value::Null,
                ];
                let i = self.rng.random_range(0..opts.len());
                (opts[i].clone(), format!("ver-{i}"))
            }
        }
    }

    fn payload(&mut self) -> (Value, String) {
        let Some(base) = self.recent_payload.clone() else {
            return (json!({}), "payload-empty".into());
        };
        match self.rng.random_range(0..10) {
            0..=2 => (base, "payload-recent".into()),
            3 => {
                let mut p = base;
                p["executionPayload"]["blockHash"] = json!(format!("0x{}", "11".repeat(32)));
                (p, "payload-bad-hash".into())
            }
            4 => {
                let mut p = base;
                if let Some(o) = p["executionPayload"].as_object_mut() {
                    o.remove("withdrawals");
                }
                (p, "payload-no-withdrawals".into())
            }
            5 => {
                let mut p = base;
                if let Some(o) = p.as_object_mut() {
                    o.remove("parentBeaconBlockRoot");
                }
                (p, "payload-no-beacon-root".into())
            }
            6 => (base["executionPayload"].clone(), "payload-bare".into()),
            7 if self.undecodable_tx_payloads => {
                let mut p = base;
                p["executionPayload"]["transactions"] = json!(["0x00", "0x7e"]);
                (p, "payload-bad-txs".into())
            }
            7 => {
                let mut p = base;
                p["executionPayload"]["unknownField"] = json!("0x01");
                (p, "payload-extra-field".into())
            }
            8 => {
                let mut p = base;
                p["executionPayload"]["timestamp"] = json!("0xffffffffffffffff");
                (p, "payload-future".into())
            }
            _ => (json!({"executionPayload": null}), "payload-null".into()),
        }
    }

    fn junk(&mut self) -> Value {
        [json!(1), json!("x"), json!({}), json!([]), json!(true)]
            .choose(&mut self.rng)
            .cloned()
            .expect("junk")
    }

    /// A raw transport case.
    pub fn transport_case(&mut self) -> Case {
        let ok =
            json!({"jsonrpc": "2.0", "id": 1, "method": "optimism_rollupConfig", "params": []})
                .to_string();
        let sync = r#"{"jsonrpc":"2.0","id":2,"method":"optimism_version","params":[]}"#;
        let post = |body: String| RawRequest::json_post(body);
        let with_headers =
            |method: &str, path: &str, headers: &[(&str, &str)], body: &str| RawRequest {
                method: method.into(),
                path: path.into(),
                headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                body: body.into(),
                omit_length: false,
            };
        let big_batch: Vec<Value> = (0..self.rng.random_range(10..120))
            .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "optimism_version", "params": []}))
            .collect();
        let cases: Vec<(&str, RawRequest)> = vec![
            ("parse-error-truncated", post("{\"jsonrpc\":\"2.0\",".into())),
            ("parse-error-garbage", post("hello".into())),
            ("empty-body", post(String::new())),
            ("empty-object", post("{}".into())),
            ("empty-batch", post("[]".into())),
            ("batch-of-number", post("[1]".into())),
            ("batch-mixed", post(format!("[{ok},5,{sync}]"))),
            ("batch-with-notification", post(format!(
                "[{sync},{{\"jsonrpc\":\"2.0\",\"method\":\"optimism_version\",\"params\":[]}}]"
            ))),
            ("batch-only-notifications", post("[{\"jsonrpc\":\"2.0\",\"method\":\"optimism_version\"}]".into())),
            ("batch-dup-ids", post(format!("[{sync},{sync}]"))),
            ("batch-large", post(Value::Array(big_batch).to_string())),
            ("batch-nested", post(format!("[[{sync}]]"))),
            ("notification", post("{\"jsonrpc\":\"2.0\",\"method\":\"optimism_version\",\"params\":[]}".into())),
            ("jsonrpc-1.0", post("{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"optimism_version\",\"params\":[]}".into())),
            ("jsonrpc-missing", post("{\"id\":1,\"method\":\"optimism_version\",\"params\":[]}".into())),
            ("jsonrpc-number", post("{\"jsonrpc\":2.0,\"id\":1,\"method\":\"optimism_version\"}".into())),
            ("id-null", post("{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"optimism_version\"}".into())),
            ("id-float", post("{\"jsonrpc\":\"2.0\",\"id\":1.5,\"method\":\"optimism_version\"}".into())),
            ("id-object", post("{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"optimism_version\"}".into())),
            ("id-array", post("{\"jsonrpc\":\"2.0\",\"id\":[1],\"method\":\"optimism_version\"}".into())),
            ("id-bool", post("{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"optimism_version\"}".into())),
            ("id-big", post("{\"jsonrpc\":\"2.0\",\"id\":123456789012345678901234567890,\"method\":\"optimism_version\"}".into())),
            ("id-neg-zero", post("{\"jsonrpc\":\"2.0\",\"id\":-0,\"method\":\"optimism_version\"}".into())),
            ("method-number", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":5}".into())),
            ("method-missing", post("{\"jsonrpc\":\"2.0\",\"id\":1}".into())),
            ("method-empty", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"\"}".into())),
            ("method-unknown", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"optimism_nope\",\"params\":[]}".into())),
            ("method-case", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"OPTIMISM_SYNCSTATUS\",\"params\":[]}".into())),
            ("method-eth", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_chainId\",\"params\":[]}".into())),
            ("method-rpc-modules", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"rpc_modules\",\"params\":[]}".into())),
            ("method-conductor", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"conductor_leader\",\"params\":[]}".into())),
            ("method-reset-no-admin-params", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"admin_resetDerivationPipeline\",\"params\":[1]}".into())),
            ("unsubscribe-http", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ws_unsubscribe_unsafe_head\",\"params\":[\"0x1\"]}".into())),
            ("params-string", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"optimism_version\",\"params\":\"x\"}".into())),
            ("extra-member", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"optimism_version\",\"params\":[],\"foo\":1}".into())),
            ("dup-member", post("{\"jsonrpc\":\"2.0\",\"id\":1,\"id\":2,\"method\":\"optimism_version\"}".into())),
            ("trailing-garbage", post(format!("{sync}xyz"))),
            ("two-objects", post(format!("{sync}{sync}"))),
            ("whitespace", post(format!("\n\t {sync} \n"))),
            ("bom", post(format!("\u{feff}{sync}"))),
            ("deep-nesting", post(format!("{}{}", "[".repeat(200), "]".repeat(200)))),
            ("big-body", post(format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"optimism_version\",\"params\":[\"{}\"]}}",
                "a".repeat(11 * 1024 * 1024)
            ))),
            ("get-root", with_headers("GET", "/", &[], "")),
            ("get-root-query", with_headers("GET", "/?a=1", &[], "")),
            ("get-root-bare-query", with_headers("GET", "/?", &[], "")),
            ("get-root-content-length-0", with_headers("GET", "/", &[("Content-Length", "0")], "")),
            ("get-root-content-length-bad", with_headers("GET", "/", &[("Content-Length", "abc")], "")),
            ("get-root-body", with_headers("GET", "/", &[], sync)),
            ("get-healthz", with_headers("GET", "/healthz", &[], "")),
            ("get-healthz-query", with_headers("GET", "/healthz?x=1", &[], "")),
            ("get-healthz-slash", with_headers("GET", "/healthz/", &[], "")),
            ("post-healthz", with_headers("POST", "/healthz", &[("Content-Type", "application/json")], sync)),
            ("get-other-path", with_headers("GET", "/foo", &[], "")),
            ("post-other-path", with_headers("POST", "/foo", &[("Content-Type", "application/json")], sync)),
            ("put", with_headers("PUT", "/", &[("Content-Type", "application/json")], sync)),
            ("delete", with_headers("DELETE", "/", &[], "")),
            ("head", with_headers("HEAD", "/", &[], "")),
            ("options", with_headers("OPTIONS", "/", &[("Origin", "http://x"), ("Access-Control-Request-Method", "POST")], "")),
            ("no-content-type", with_headers("POST", "/", &[], sync)),
            ("text-plain", with_headers("POST", "/", &[("Content-Type", "text/plain")], sync)),
            ("json-charset", with_headers("POST", "/", &[("Content-Type", "application/json; charset=utf-8")], sync)),
            ("json-upper", with_headers("POST", "/", &[("Content-Type", "APPLICATION/JSON")], sync)),
            ("jsonrequest", with_headers("POST", "/", &[("Content-Type", "application/json-rpc")], sync)),
            ("gzip-claimed", with_headers("POST", "/", &[("Content-Type", "application/json"), ("Content-Encoding", "gzip")], sync)),
            ("expect-continue", with_headers("POST", "/", &[("Content-Type", "application/json"), ("Expect", "100-continue")], sync)),
            ("ws-upgrade", with_headers("GET", "/", &[("Upgrade", "websocket"), ("Connection", "Upgrade"), ("Sec-WebSocket-Version", "13"), ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")], "")),
        ];
        let (label, req) = cases.choose(&mut self.rng).cloned().expect("cases");
        Case {
            label: format!("transport/{label}"),
            method: "transport".into(),
            class: Class::Static,
            req,
        }
    }
}
