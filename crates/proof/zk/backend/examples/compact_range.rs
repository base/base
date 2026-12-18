//! Execute a local range ELF against an archived devnet witness; optionally prove and verify.

use std::{env, fs};

use anyhow::{Context, Result, ensure};
use sp1_sdk::{
    Elf, ProvingKey, SP1Stdin,
    blocking::{LightProver, ProveRequest, Prover, ProverClient},
};

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let elf = Elf::from(fs::read(args.next().context("expected range ELF")?)?);
    let mut stdin = SP1Stdin::new();
    stdin.write_vec(fs::read(args.next().context("expected rkyv witness")?)?);
    if let Some(path) = args.next() {
        let client = ProverClient::builder().cpu().build();
        let pk = client.setup(elf)?;
        let proof = client.prove(&pk, stdin).run()?;
        client.verify(&proof, pk.verifying_key(), None)?;
        ensure!(!proof.public_values.as_slice().is_empty(), "no committed range output");
        proof.save(path)?;
    } else {
        let (output, report) = LightProver::new().execute(elf, stdin).run()?;
        ensure!(report.exit_code == 0, "guest exited with code {}", report.exit_code);
        ensure!(!output.as_slice().is_empty(), "no committed range output");
        println!("Range execution: {} cycles", report.total_instruction_count());
    }
    Ok(())
}
