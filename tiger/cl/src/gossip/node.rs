use std::{
    io::{self, Write},
    sync::mpsc,
    thread,
};

use alloy_primitives::{Address, hex};
use base_common_genesis::RollupConfig;
use serde_json::json;

use crate::{Gossip, GossipArgs, Tp2pPeer};

/// A gossip-only consensus node for live fuzzing (`tiger cl-gossip`): joins libp2p, tp2p or both
/// (`--p2p.tp2p off|both|only`), validates and bridges unsafe block gossip as the full CL does,
/// and prints one JSON line per validated message on stdout:
/// `{"transport","from","verdict","reason","msg_id","tp2p_id","block_hash","relayed","delivered"}`.
///
/// Flags: `--chain <rollup.json>`, `--p2p.unsafe.block.signer <address>` (also
/// `--p2p.unsafe.signer`), and the gossip flags of [`GossipArgs`]. The node's addresses go to
/// stderr.
#[derive(Debug)]
pub struct GossipNode;

impl GossipNode {
    /// Reports buffered between the hub and stdout.
    pub const REPORT_BUFFER: usize = 4096;

    /// Runs until stdout closes or the transports stop.
    pub fn run(args: impl IntoIterator<Item = String>) -> Result<(), String> {
        let mut args = args.into_iter();
        let mut gossip_args = GossipArgs::default();
        let mut chain = None;
        let mut signer = None;
        while let Some(flag) = args.next() {
            if gossip_args.parse_flag(&flag, &mut args)? {
                continue;
            }
            let (name, inline) = match flag.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (flag.clone(), None),
            };
            let mut value =
                || inline.clone().or_else(|| args.next()).ok_or_else(|| format!("{name}: missing value"));
            match name.as_str() {
                "--chain" => chain = Some(value()?),
                "--p2p.unsafe.block.signer" | "--p2p.unsafe.signer" => {
                    signer = Some(value()?.parse::<Address>().map_err(|e| format!("{name}: {e}"))?);
                }
                _ => return Err(format!("unknown flag {name}")),
            }
        }
        let chain = chain.ok_or("--chain <rollup.json> is required")?;
        let rollup: RollupConfig = serde_json::from_slice(
            &std::fs::read(&chain).map_err(|e| format!("--chain {chain}: {e}"))?,
        )
        .map_err(|e| format!("--chain {chain}: {e}"))?;
        let signer = signer.ok_or("--p2p.unsafe.block.signer is required")?;
        let (tp2p, libp2p) = gossip_args.configs(&rollup)?;
        let tp2p_secret = tp2p.as_ref().map(|config| config.secret);

        let (reports, report_rx) = mpsc::sync_channel(Self::REPORT_BUFFER);
        let (mut gossip, payloads) =
            Gossip::launch(&rollup, signer, tp2p, libp2p, Some(reports)).map_err(|e| e.to_string())?;
        if let (Some(handle), Some(secret)) = (&gossip.tp2p, tp2p_secret) {
            let peer = Tp2pPeer {
                key: secp256k1::PublicKey::from_secret_key_global(&secret),
                addr: handle.local_addr().ok_or("tp2p has no listen address")?,
            };
            eprintln!("cl-gossip: tp2p {peer}");
        }
        // Nothing imports the payloads; draining keeps `delivered` meaningful.
        thread::Builder::new()
            .name("cl-gossip-payloads".into())
            .spawn(move || while payloads.recv().is_ok() {})
            .map_err(|e| e.to_string())?;

        let mut stdout = io::stdout().lock();
        for report in report_rx {
            let line = json!({
                "transport": report.transport.as_str(),
                "from": report.from,
                "verdict": report.verdict.as_str(),
                "reason": report.reason,
                "msg_id": hex::encode(report.msg_id),
                "tp2p_id": report.tp2p_id.map(hex::encode),
                "block_hash": report.block_hash,
                "relayed": report.relayed,
                "delivered": report.delivered,
            });
            if writeln!(stdout, "{line}").and_then(|()| stdout.flush()).is_err() {
                break;
            }
        }
        gossip.shutdown();
        Ok(())
    }
}
