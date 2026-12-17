//! EIP-8141 transaction fixtures from ethereum/execution-specs, Hegota devnet v0.1.0.

use std::{env, fs, path::PathBuf};

use alloy_eips::{Encodable2718, eip8141::constants::FRAME_TX_DATA_TOKEN_STANDARD_COST};
use alloy_primitives::{Address, B256, hex};
use base_common_consensus::{BaseTxEnvelope, decode_2718_canonical};
use serde_json::Value;

#[test]
#[ignore = "run etc/scripts/devnet/frames/acceptance.sh to supply the pinned fixtures"]
fn bogota_frame_transactions() {
    let root = PathBuf::from(env::var_os("EEST_FRAMES").expect("missing fixture directory"));
    let mut accepted = 0;
    let mut rejected = 0;
    let mut blobs = 0;
    for group in ["proof_frames", "static_validity", "transaction_hash"] {
        for file in fs::read_dir(root.join(group)).unwrap() {
            let cases: Value =
                serde_json::from_reader(fs::File::open(file.unwrap().path()).unwrap()).unwrap();
            for (name, case) in cases.as_object().unwrap() {
                let expected = &case["result"]["Bogota"];
                let raw = hex::decode(case["txbytes"].as_str().unwrap()).unwrap();
                assert_eq!(raw.first(), Some(&alloy_eips::eip2718::EIP8141_TX_TYPE_ID), "{name}");
                let decoded = decode_2718_canonical::<BaseTxEnvelope>(&raw);
                if let Some(error) = expected["exception"].as_str() {
                    let valid = decoded.is_ok_and(|tx| tx.as_eip8141().unwrap().validate().is_ok());
                    assert!(!valid, "{name}: expected {error}");
                    rejected += 1;
                } else {
                    let tx = decoded.unwrap_or_else(|err| panic!("{name}: {err:?}"));
                    let frame = tx.as_eip8141().unwrap();
                    frame.validate().unwrap_or_else(|err| panic!("{name}: {err}"));
                    assert_eq!(
                        frame.sender,
                        expected["sender"].as_str().unwrap().parse::<Address>().unwrap(),
                        "{name}"
                    );
                    assert_eq!(
                        tx.tx_hash(),
                        expected["hash"].as_str().unwrap().parse::<B256>().unwrap(),
                        "{name}"
                    );
                    assert_eq!(tx.encoded_2718(), raw, "{name}");
                    let intrinsic = frame.calculate_execution_gas_limit_with_token_cost(
                        FRAME_TX_DATA_TOKEN_STANDARD_COST,
                    ) - frame.total_frame_execution_gas_limit();
                    let expected_gas =
                        expected["intrinsicGas"].as_str().unwrap().trim_start_matches("0x");
                    assert_eq!(intrinsic, u64::from_str_radix(expected_gas, 16).unwrap(), "{name}");
                    // Ethereum permits blobs in three hash fixtures; Base never pools them.
                    let has_blobs = !frame.blob_versioned_hashes.is_empty();
                    assert_eq!(tx.try_into_pooled().is_ok(), !has_blobs, "{name}");
                    blobs += usize::from(has_blobs);
                    accepted += 1;
                }
            }
        }
    }
    assert_eq!((accepted, rejected, blobs), (23, 56, 3), "incomplete Hegota fixture set");
    println!(
        "EIP-8141: {accepted} valid ({blobs} blob cases excluded from Base pooling), {rejected} invalid"
    );
}
