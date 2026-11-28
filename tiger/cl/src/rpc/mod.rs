//! The CL's node RPC server: base-consensus's methods (`optimism_*`, `opp2p_*`, `admin_*`,
//! `healthz`) with jsonrpsee's envelopes and HTTP answers, on std threads, and `tiger cl dump`.

use std::{
    io,
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    thread,
};

use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;

use crate::{Engine, FileFaults, Gossip, Heads, SafeDb};

mod args;
pub use args::RpcArgs;

mod forward;
mod http;
mod jsonrpc;
mod methods;
mod opp2p;
mod p2p;

/// A running RPC server.
#[derive(Debug)]
pub struct RpcHandle {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    acceptor: Option<thread::JoinHandle<()>>,
}

impl RpcHandle {
    /// The address the server listens on.
    pub const fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Stops accepting connections. Open connections finish their current request.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the acceptor so it sees the flag.
        let _ = TcpStream::connect(self.address);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

/// Starts the RPC server on `--rpc.addr`:`--rpc.port` (port 0 picks a free one).
///
/// `unsafe_payloads` receives what `admin_postUnsafePayload` posts; base-consensus inserts such a
/// payload without gossip validation, dropping it only when its `BaseTime` schedule is invalid.
pub fn serve(
    args: &RpcArgs,
    rollup: Arc<RollupConfig>,
    engine: Arc<dyn Engine>,
    heads: Arc<Mutex<Heads>>,
    safedb: Option<Arc<Mutex<SafeDb>>>,
    unsafe_payloads: Option<Sender<Box<BaseExecutionPayloadEnvelope>>>,
    gossip: Option<Arc<Gossip>>,
) -> io::Result<RpcHandle> {
    let forward = match &args.execution_forwarding_endpoint {
        Some(url) => Some(forward::Forwarder::new(url, args.timeout).map_err(io::Error::other)?),
        None => None,
    };
    let methods = methods::Methods {
        rollup,
        engine,
        heads,
        safedb,
        admin: args.enable_admin,
        unsafe_payloads,
        forward,
        gossip: gossip.as_ref().map(Arc::downgrade),
    };
    let listener = TcpListener::bind((args.addr, args.port))?;
    let address = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let limits = http::Limits { max_connections: args.max_concurrent, timeout: args.timeout };
    let acceptor = http::spawn_acceptor(listener, Arc::new(methods), limits, Arc::clone(&stop))?;
    Ok(RpcHandle { address, stop, acceptor: Some(acceptor) })
}

/// `tiger cl dump --datadir D [--safedb.path P]`: the CL's on-disk state as JSON, in the schema
/// the CL differential fuzzer compares with base-consensus's: the safe-head entries in L1 order,
/// then the checkpoints (tiger keeps none, so both are null), then free-form metadata. The
/// safe-head DB defaults to `<datadir>/cl/safedb` and is read from a copy, since opening it
/// repairs a torn tail in place.
pub fn dump(args: &[String]) -> Result<String, String> {
    let mut datadir = None;
    let mut safedb_path = None;
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| rest.next().cloned()).ok_or_else(|| format!("{name}: missing value"));
        match name {
            "--datadir" => datadir = Some(PathBuf::from(value()?)),
            "--safedb.path" => safedb_path = Some(PathBuf::from(value()?)),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    let datadir = datadir.ok_or("--datadir is required")?;
    let path = safedb_path.unwrap_or_else(|| datadir.join("cl").join("safedb"));
    let mut safedb = Vec::new();
    if path.exists() {
        let copy_dir = std::env::temp_dir().join(format!("tiger-cl-dump-{}", std::process::id()));
        std::fs::create_dir_all(&copy_dir).map_err(|error| error.to_string())?;
        let copy = copy_dir.join("safedb");
        let opened = std::fs::copy(&path, &copy)
            .map_err(|error| format!("copying {}: {error}", path.display()))
            .and_then(|_| SafeDb::open(&copy, FileFaults::NONE).map_err(|error| error.to_string()));
        let _ = std::fs::remove_dir_all(&copy_dir);
        for (l1_number, entry) in opened?.entries() {
            safedb.push(format!(
                r#"{{"l1Number":{l1_number},"l1Hash":"{}","l2Number":{},"l2Hash":"{}"}}"#,
                entry.l1_hash, entry.l2_number, entry.l2_hash
            ));
        }
    }
    Ok(format!(r#"{{"safedb":[{}],"checkpoints":{{"safe":null,"finalized":null}},"meta":{{}}}}"#, safedb.join(",")))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener},
    };

    use alloy_eips::BlockNumHash;
    use alloy_primitives::{B256, b256};
    use base_common_genesis::ChainGenesis;
    use base_protocol::{BlockInfo, L2BlockInfo};
    use serde_json::{Value, json};

    use super::*;
    use crate::EngineError;

    /// Base mainnet's genesis and block 1, as base-reth serves them.
    const BLOCKS: &str = include_str!("testdata/base-mainnet-blocks-0-1.json");

    /// Serves the two blocks by number or tag (`latest` is block 1) and an `eth_getProof` whose
    /// storage hash is `0xabc000` plus the block number.
    struct FakeEl;

    impl Engine for FakeEl {
        fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError> {
            let blocks: Value = serde_json::from_str(BLOCKS).unwrap();
            let number = match params.as_array().unwrap().iter().rev().find(|p| p.is_string()).unwrap().as_str().unwrap() {
                "latest" | "0x1" => "1",
                "earliest" | "0x0" => "0",
                _ => return Ok(Value::Null),
            };
            match method {
                "eth_getBlockByNumber" => Ok(blocks[number].clone()),
                "eth_getProof" => Ok(json!({ "storageHash": format!("{:#066x}", 0xabc000 + number.parse::<u64>().unwrap()) })),
                _ => Err(EngineError { code: -32601, message: "Method not found".into() }),
            }
        }
    }

    fn mainnet_genesis() -> RollupConfig {
        RollupConfig {
            genesis: ChainGenesis {
                l1: BlockNumHash {
                    number: 17_481_768,
                    hash: b256!("5c13d307623a926cd31415036c8b7fa14572f9dac64528e857a470511fc30771"),
                },
                l2: BlockNumHash {
                    number: 0,
                    hash: b256!("f712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd"),
                },
                l2_time: 1_686_789_347,
                system_config: None,
            },
            ..Default::default()
        }
    }

    fn block(number: u64) -> BlockInfo {
        BlockInfo { number, hash: B256::with_last_byte(number as u8), ..Default::default() }
    }

    fn start(rollup: RollupConfig, args: RpcArgs, safedb: Option<Arc<Mutex<SafeDb>>>) -> RpcHandle {
        let mut heads = Heads {
            l1_head: Some(block(9)),
            l1_safe: Some(block(8)),
            l1_finalized: Some(block(7)),
            derivation_origin: Some(block(6)),
            ..Default::default()
        };
        heads.sync.unsafe_head = L2BlockInfo { block_info: block(5), ..Default::default() };
        heads.sync.local_safe_head = L2BlockInfo { block_info: block(4), ..Default::default() };
        heads.sync.safe_head = L2BlockInfo { block_info: block(3), ..Default::default() };
        let args = RpcArgs { addr: Ipv4Addr::LOCALHOST.into(), port: 0, ..args };
        serve(&args, Arc::new(rollup), Arc::new(FakeEl), Arc::new(Mutex::new(heads)), safedb, None, None).unwrap()
    }

    /// Sends raw HTTP and returns the status and body of the response.
    fn send(server: &RpcHandle, request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(server.local_addr()).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), body.to_owned())
    }

    fn post(server: &RpcHandle, body: &str) -> String {
        let request = format!(
            "POST / HTTP/1.1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let (status, body) = send(server, &request);
        assert_eq!(status, 200);
        body
    }

    fn result(server: &RpcHandle, method: &str, params: Value) -> Value {
        let body = post(server, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string());
        serde_json::from_str::<Value>(&body).unwrap()["result"].clone()
    }

    /// Expected values are base-consensus's answers for the same blocks and proof.
    #[test]
    fn output_at_block_matches_base_consensus() {
        let server = start(mainnet_genesis(), RpcArgs::default(), None);
        let mut output = result(&server, "optimism_outputAtBlock", json!(["0x1"]));
        let sync_status = output.as_object_mut().unwrap().remove("syncStatus").unwrap();
        let expected: Value = serde_json::from_str(
            r#"{"version":"0x0000000000000000000000000000000000000000000000000000000000000000","outputRoot":"0x1825a41bc56f85ad779efd39082d98a27709c63cbdbf6fa8623d6142d2c514db","blockRef":{"hash":"0x07eee59d552f482e0f350933b8e96f824aa0bfa28267de53dcb0ddbe868a4bf9","number":1,"parentHash":"0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd","timestamp":1686789349,"l1origin":{"number":17481768,"hash":"0x5c13d307623a926cd31415036c8b7fa14572f9dac64528e857a470511fc30771"},"sequenceNumber":1},"withdrawalStorageRoot":"0x0000000000000000000000000000000000000000000000000000000000abc001","stateRoot":"0xe3e10cb3963f6b88b7ba14cc76c34de65308fc0524dca48410ee53df2a43700b"}"#,
        )
        .unwrap();
        assert_eq!(output, expected);
        // The genesis block's ref comes from the rollup config.
        let genesis = result(&server, "optimism_outputAtBlock", json!({"blockNumber": "earliest"}));
        assert_eq!(genesis["outputRoot"], "0x302f21ed445dcf23f8f45027875cb8abde46a2ff69e860cbbe4740f1d134a6fc");
        // `current_l1` is the derivation origin, not the L1 head; `current_l1_finalized` repeats
        // the finalized L1 block.
        assert_eq!(sync_status, result(&server, "optimism_syncStatus", json!([])));
        let numbers: Vec<u64> = ["current_l1", "current_l1_finalized", "head_l1", "safe_l1", "finalized_l1", "unsafe_l2", "local_safe_l2", "safe_l2", "finalized_l2"]
            .iter()
            .map(|key| sync_status[key]["number"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, [6, 7, 9, 8, 7, 5, 4, 3, 0]);
        // An unknown block, and an Isthmus block without a withdrawals root, are internal errors.
        let unknown = post(&server, r#"{"jsonrpc":"2.0","id":2,"method":"optimism_outputAtBlock","params":["0x2"]}"#);
        assert_eq!(unknown, r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"Internal error"}}"#);
        server.stop();
        let mut isthmus = mainnet_genesis();
        isthmus.upgrades.isthmus_time = Some(0);
        let server = start(isthmus, RpcArgs::default(), None);
        let body = post(&server, r#"{"jsonrpc":"2.0","id":3,"method":"optimism_outputAtBlock","params":["latest"]}"#);
        assert_eq!(body, r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"Internal error"}}"#);
    }

    #[test]
    fn safe_head_lookups_and_http_answers_match_base_consensus() {
        let dir = std::env::temp_dir().join(format!("tiger-cl-rpc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = SafeDb::open(&dir.join("safedb"), FileFaults::NONE).unwrap();
        let safe = L2BlockInfo { block_info: block(40), ..Default::default() };
        db.update(safe, block(20)).unwrap();
        let server = start(mainnet_genesis(), RpcArgs::default(), Some(Arc::new(Mutex::new(db))));
        let call = |params: &str| {
            post(&server, &format!(r#"{{"jsonrpc":"2.0","id":1,"method":"optimism_safeHeadAtL1Block","params":{params}}}"#))
        };
        // The entry at or below the L1 block.
        let hash = |n: u8| B256::with_last_byte(n);
        assert_eq!(
            call(r#"["0x19"]"#),
            format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"l1Block":{{"number":20,"hash":"{}"}},"safeHead":{{"number":40,"hash":"{}"}}}}}}"#, hash(20), hash(40))
        );
        assert_eq!(call(r#"["0x13"]"#), r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"safe head not found"}}"#);
        assert_eq!(
            call(r#"["latest"]"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"optimism_safeHeadAtL1Block requires an explicit block number, not latest/earliest/pending"}}"#
        );
        // HTTP answers outside JSON-RPC.
        assert_eq!(send(&server, "GET / HTTP/1.1\r\nconnection: close\r\n\r\n"), (200, String::new()));
        assert_eq!(send(&server, "GET /healthz HTTP/1.1\r\nconnection: close\r\n\r\n"), (200, r#"{"version":"0.0.0"}"#.into()));
        let text = "POST / HTTP/1.1\r\ncontent-type: text/plain\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        assert_eq!(send(&server, text).0, 415);
        assert_eq!(send(&server, "\x16\x03\x01\x00").0, 400);
        let malformed = "POST / HTTP/1.1\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno";
        assert_eq!(send(&server, malformed), (400, r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#.into()));
        // Admin methods are not served without --rpc.enable-admin.
        let admin = post(&server, r#"{"jsonrpc":"2.0","id":1,"method":"admin_sequencerActive"}"#);
        assert_eq!(admin, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One canned HTTP answer on a free port; returns the port and the request it received.
    fn execution_client(answer: &'static str) -> (u16, thread::JoinHandle<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            while !String::from_utf8_lossy(&request).contains("}") {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
            }
            let response = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{answer}", answer.len());
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (port, handle)
    }

    #[test]
    fn unserved_methods_are_forwarded_with_params_untouched() {
        let (port, el) = execution_client(r#"{"jsonrpc":"2.0","id":0,"error":{"code":3,"message":"execution reverted","data":"0xdead"}}"#);
        let args = RpcArgs { execution_forwarding_endpoint: Some(format!("http://127.0.0.1:{port}")), ..RpcArgs::default() };
        let server = start(mainnet_genesis(), args, None);
        let body = post(&server, r#"{"jsonrpc":"2.0","id":"a","method":"eth_call","params": [ {"to":null} ,"latest"]}"#);
        assert_eq!(body, r#"{"jsonrpc":"2.0","id":"a","error":{"code":3,"message":"execution reverted","data":"0xdead"}}"#);
        let request = el.join().unwrap();
        assert!(request.ends_with(r#"{"jsonrpc":"2.0","id":0,"method":"eth_call","params":[ {"to":null} ,"latest"]}"#), "{request}");
        // Served methods are not forwarded, and a dead endpoint is an internal error.
        assert_eq!(result(&server, "optimism_version", json!([])), "0.0.0");
        let body = post(&server, r#"{"jsonrpc":"2.0","id":1,"method":"eth_chainId"}"#);
        assert_eq!(body, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"forwarding to the execution client failed"}}"#);
    }

    #[test]
    fn dump_prints_the_safe_heads_in_l1_order() {
        let dir = std::env::temp_dir().join(format!("tiger-cl-dump-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let datadir = dir.to_str().unwrap().to_owned();
        let empty = dump(&["--datadir".into(), datadir.clone()]).unwrap();
        assert_eq!(empty, r#"{"safedb":[],"checkpoints":{"safe":null,"finalized":null},"meta":{}}"#);
        let mut db = SafeDb::open(&dir.join("cl").join("safedb"), FileFaults::NONE).unwrap();
        db.update(L2BlockInfo { block_info: block(0xab), ..Default::default() }, block(3)).unwrap();
        db.update(L2BlockInfo { block_info: block(0x0c), ..Default::default() }, block(2)).unwrap();
        drop(db);
        let hash = |n: u8| B256::with_last_byte(n);
        assert_eq!(
            dump(&[format!("--datadir={datadir}")]).unwrap(),
            format!(
                r#"{{"safedb":[{{"l1Number":2,"l1Hash":"{}","l2Number":12,"l2Hash":"{}"}},{{"l1Number":3,"l1Hash":"{}","l2Number":171,"l2Hash":"{}"}}],"checkpoints":{{"safe":null,"finalized":null}},"meta":{{}}}}"#,
                hash(2),
                hash(0x0c),
                hash(3),
                hash(0xab)
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
