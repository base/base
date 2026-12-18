//! Capture a range witness from the local L1 and a peerless devnet validator.

use std::{env, fs, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use base_proof_zk_utils::witness::{
    DefaultWitnessData, WitnessData, WitnessExecutor, executor::get_inputs_for_pipeline,
};
use base_proof_zk_witness::{
    fetcher::{OPSuccinctDataFetcher, RPCConfig},
    host::SuccinctHost,
};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let mut args = env::args().skip(1);
    let root = PathBuf::from(args.next().context("expected devnet root")?);
    let end: u64 = args.next().context("expected L2 block number")?.parse()?;
    let dir = root.join("range");
    let path = dir.join(format!("{end}.rkyv"));
    let Some(head) = args.next() else {
        // Use only the archived preimages and blobs, in a fresh process without the ingress cache.
        let bytes = fs::read(path)?;
        let witness = rkyv::from_bytes::<DefaultWitnessData, rkyv::rancor::Error>(&bytes)?;
        let (oracle, beacon) = witness.get_oracle_and_blob_provider().await?;
        let (boot, (cursor, l1, l2), start) = get_inputs_for_pipeline(Arc::clone(&oracle)).await?;
        anyhow::ensure!(
            start.checked_add(1) == Some(end) && boot.claimed_l2_block_number == end,
            "unexpected witness interval"
        );
        let executor = WitnessExecutor::new();
        let pipeline = executor
            .create_pipeline(
                Arc::new(boot.rollup_config.clone()),
                Arc::new(boot.l1_config.clone()),
                Arc::clone(&cursor),
                oracle,
                beacon,
                l1,
                l2.clone(),
            )
            .await?;
        let (validated, number, _) = executor.run(boot, pipeline, cursor, l2).await?;
        println!("Validated block {number}: {}", validated.claimed_l2_output_root);
        return Ok(());
    };
    let head = head.parse()?;
    fs::create_dir_all(&dir)?;
    fs::copy(root.join("l1/configs/el/chain-config.json"), dir.join("1337.json"))?;
    let rpc = RPCConfig {
        l1_rpc: "http://127.0.0.1:4545".parse()?,
        l1_beacon_rpc: Some("http://127.0.0.1:4052".parse()?),
        l2_rpc: "http://127.0.0.1:8545".parse()?,
        l2_node_rpc: "http://127.0.0.1:8549".parse()?,
        l1_config_dir: Some(dir.clone()),
        l2_config_dir: Some(dir.clone()),
    };
    let fetcher = Arc::new(OPSuccinctDataFetcher::from_rpc_config_with_rollup_config(rpc).await?);
    let config = fetcher
        .get_host_args(end.checked_sub(1).context("genesis")?, end, head, None, 1.try_into()?)
        .await?;
    let witness =
        tokio::time::timeout(Duration::from_secs(180), SuccinctHost::new(fetcher).run(&config))
            .await??;
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&witness)?;
    fs::write(path, bytes)?;
    Ok(())
}
