//! Public test keys for the local EIP-8141 leanSPHINCS account demo. Never fund on public chains.

use std::{env, error::Error};

use alloy_primitives::{B256, hex};
use lean_sphincs::{MESSAGE_LEN, SECRET_KEY_LEN, key_gen, sign, verify};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let seed = match args.next().as_deref() {
        Some("owner") => [11; SECRET_KEY_LEN],
        Some("other") => [12; SECRET_KEY_LEN],
        _ => return Err("expected owner or other".into()),
    };
    let pk = key_gen(&seed);
    println!("{}", hex::encode(pk.to_bytes()));
    if let Some(hash) = args.next() {
        let mut message = [0; MESSAGE_LEN];
        message[..32].copy_from_slice(hash.parse::<B256>()?.as_slice());
        let signature = sign(&seed, &message);
        assert!(verify(&pk, &message, &signature));
        println!("{}", hex::encode(signature.to_bytes()));
    }
    Ok(())
}
