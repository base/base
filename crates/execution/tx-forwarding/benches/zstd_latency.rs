//! Latency that zstd request compression adds to the two transaction-forwarding hops, measured
//! on real Base mainnet transactions.
//!
//! - `proxyd`: proxyd relaying one `eth_sendRawTransaction` request to a mempool node.
//! - `forward xN`: a mempool node's forwarder sending one `base_insertValidatedTransactions`
//!   request carrying N transactions to a sequencer. The body is the production wire form,
//!   `ValidatedTransaction<TransactionValidity>`, built from the same transactions.
//!
//! Every request body is compressed and decompressed on its own, as an HTTP compression layer does.
//! Each operation is timed with a new zstd context (`new`, what a layer that builds an encoder and
//! decoder per request pays) and with one reused across requests (`reuse`, what the forwarder's
//! compression layer does). Context setup dominates small bodies. `added` is compression plus
//! decompression for one request: the time zstd puts on the request's path. `wire` is the time the
//! smaller body saves at the link rate, and `net` is the reused-context `added` p50 minus it;
//! negative means compression makes the hop faster. A second table gives reused-context throughput,
//! for sizing CPU against a stream's rate.
//!
//! Configure with environment variables:
//!
//! - `ZSTD_BENCH_TXS`: a file of hex EIP-2718 transactions, one per line (`#` lines skipped), such
//!   as one written by `etc/scripts/local/capture-raw-txs.py`. Defaults to
//!   `testdata/mainnet_txs.hex`, 24 consecutive Base mainnet blocks.
//! - `ZSTD_BENCH_LINK_GBPS`: link rate one request sees, in Gbit/s (default 5).
//!
//! ```sh
//! cargo bench -p base-tx-forwarding --bench zstd_latency
//! ```

use std::{
    env, fs,
    hint::black_box,
    time::{Duration, Instant},
};

use alloy_consensus::transaction::SignerRecoverable;
use alloy_eips::Decodable2718;
use alloy_primitives::{Bytes, hex};
use base_common_consensus::BaseTransactionSigned;
use base_execution_txpool::{TransactionValidity, ValidatedTransaction};

const DEFAULT_TXS: &str = include_str!("../testdata/mainnet_txs.hex");

/// Levels to compare: zstd's fastest positive level and its default.
const LEVELS: [i32; 2] = [1, 3];

/// Transactions per forwarded request, from an isolated send to the default batch limit.
const BATCH_SIZES: [usize; 4] = [1, 10, 50, 100];

/// Most requests sampled per batch size.
const MAX_REQUESTS: usize = 128;

/// Timed passes over every request, after one untimed warm-up pass.
const ROUNDS: usize = 50;

/// One kind of request body.
struct Workload {
    label: String,
    /// Forwarder batch size, `None` for the proxyd hop.
    batch: Option<usize>,
    bodies: Vec<Vec<u8>>,
}

/// Per-request timings for one workload at one level.
struct Sample {
    raw: usize,
    compressed: usize,
    compress_fresh: Vec<Duration>,
    compress_reused: Vec<Duration>,
    decompress_fresh: Vec<Duration>,
    decompress_reused: Vec<Duration>,
}

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    env::var(name).ok().map_or(default, |value| {
        value.parse().unwrap_or_else(|_| panic!("{name} must be a number, got {value:?}"))
    })
}

fn request(id: usize, method: &str, params: &str) -> Vec<u8> {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#).into_bytes()
}

fn workloads(raws: &[Bytes]) -> Vec<Workload> {
    let transactions: Vec<ValidatedTransaction<TransactionValidity>> = raws
        .iter()
        .map(|raw| {
            let tx = BaseTransactionSigned::decode_2718(&mut raw.as_ref()).expect("valid fixture");
            ValidatedTransaction {
                sender: tx.recover_signer().expect("recoverable signer"),
                raw: raw.clone(),
                metering: None,
                extensions: TransactionValidity::default(),
            }
        })
        .collect();

    let proxyd = raws
        .iter()
        .enumerate()
        .map(|(id, raw)| {
            let params = serde_json::to_string(&(raw,)).expect("serializable");
            request(id, "eth_sendRawTransaction", &params)
        })
        .collect();
    let mut workloads = vec![Workload { label: "proxyd".into(), batch: None, bodies: proxyd }];

    for size in BATCH_SIZES.into_iter().filter(|size| *size <= transactions.len()) {
        let step = ((transactions.len() - size) / MAX_REQUESTS).max(1);
        let bodies = (0..=transactions.len() - size)
            .step_by(step)
            .take(MAX_REQUESTS)
            .map(|start| {
                let params = serde_json::to_string(&(&transactions[start..start + size],))
                    .expect("serializable");
                request(start, "base_insertValidatedTransactions", &params)
            })
            .collect();
        workloads.push(Workload { label: format!("forward x{size}"), batch: Some(size), bodies });
    }
    workloads
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = black_box(f());
    (out, start.elapsed())
}

fn measure(bodies: &[Vec<u8>], level: i32) -> Sample {
    let mut compressor = zstd::bulk::Compressor::new(level).expect("valid level");
    let mut decompressor = zstd::bulk::Decompressor::new().expect("decompressor");
    let count = bodies.len() * ROUNDS;
    let mut sample = Sample {
        raw: bodies.iter().map(Vec::len).sum(),
        compressed: 0,
        compress_fresh: Vec::with_capacity(count),
        compress_reused: Vec::with_capacity(count),
        decompress_fresh: Vec::with_capacity(count),
        decompress_reused: Vec::with_capacity(count),
    };
    for round in 0..=ROUNDS {
        for body in bodies {
            let (compressed, fresh) =
                timed(|| zstd::bulk::compress(black_box(body), level).expect("compresses"));
            let (_, reused) = timed(|| compressor.compress(black_box(body)).expect("compresses"));
            let (decompressed, decompress_fresh) = timed(|| {
                zstd::bulk::decompress(black_box(&compressed), body.len()).expect("decompresses")
            });
            let (_, decompress_reused) = timed(|| {
                decompressor.decompress(black_box(&compressed), body.len()).expect("decompresses")
            });
            assert_eq!(&decompressed, body);
            if round == 0 {
                sample.compressed += compressed.len();
                continue;
            }
            sample.compress_fresh.push(fresh);
            sample.compress_reused.push(reused);
            sample.decompress_fresh.push(decompress_fresh);
            sample.decompress_reused.push(decompress_reused);
        }
    }
    sample
}

fn percentile(samples: &[Duration], p: f64) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort();
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// Time zstd adds to each request: its compression plus its decompression.
fn pairwise_sum(compress: &[Duration], decompress: &[Duration]) -> Vec<Duration> {
    compress.iter().zip(decompress).map(|(compress, decompress)| *compress + *decompress).collect()
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

/// Uncompressed bytes processed per second of CPU.
fn bytes_per_sec(bytes: usize, times: &[Duration]) -> f64 {
    bytes as f64 * ROUNDS as f64 / times.iter().sum::<Duration>().as_secs_f64()
}

fn main() {
    let link_gbps: f64 = env_or("ZSTD_BENCH_LINK_GBPS", 5.0);
    let fixture = env::var("ZSTD_BENCH_TXS").map_or_else(
        |_| DEFAULT_TXS.to_owned(),
        |path| fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}")),
    );
    let raws: Vec<Bytes> = fixture
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| hex::decode(line.trim()).expect("hex transaction").into())
        .collect();
    let link_bytes_per_sec = link_gbps * 1e9 / 8.0;

    println!(
        "{} transactions, {:.0} B mean; link {link_gbps} Gbit/s; times in µs per request",
        raws.len(),
        raws.iter().map(|raw| raw.len()).sum::<usize>() as f64 / raws.len() as f64,
    );
    println!(
        "\n{:<12} {:>3} {:>7} {:>7} {:>6} | {:>13} | {:>13} | {:>13} | {:>13} | {:>7} {:>7}",
        "request",
        "lvl",
        "raw B",
        "zstd B",
        "saved",
        "comp new/reuse",
        "dec new/reuse",
        "added new",
        "added reuse",
        "wire",
        "net",
    );
    println!(
        "{:<12} {:>3} {:>7} {:>7} {:>6} | {:>13} | {:>13} | {:>13} | {:>13} | {:>7} {:>7}",
        "", "", "", "", "", "p50", "p50", "p50/p99", "p50/p99", "", "p50"
    );

    let mut throughput = Vec::new();
    for workload in workloads(&raws) {
        for level in LEVELS {
            let sample = measure(&workload.bodies, level);
            let requests = workload.bodies.len();
            let raw = sample.raw as f64 / requests as f64;
            let compressed = sample.compressed as f64 / requests as f64;
            let added_fresh = pairwise_sum(&sample.compress_fresh, &sample.decompress_fresh);
            let added_reused = pairwise_sum(&sample.compress_reused, &sample.decompress_reused);
            let wire_saved =
                micros(Duration::from_secs_f64((raw - compressed) / link_bytes_per_sec));
            println!(
                "{:<12} {:>3} {:>7.0} {:>7.0} {:>5.1}% | {:>6.1}/{:<6.1} | {:>6.1}/{:<6.1} \
                 | {:>6.1}/{:<6.1} | {:>6.1}/{:<6.1} | {:>7.1} {:>7.1}",
                workload.label,
                level,
                raw,
                compressed,
                100.0 * (1.0 - compressed / raw),
                micros(percentile(&sample.compress_fresh, 0.5)),
                micros(percentile(&sample.compress_reused, 0.5)),
                micros(percentile(&sample.decompress_fresh, 0.5)),
                micros(percentile(&sample.decompress_reused, 0.5)),
                micros(percentile(&added_fresh, 0.5)),
                micros(percentile(&added_fresh, 0.99)),
                micros(percentile(&added_reused, 0.5)),
                micros(percentile(&added_reused, 0.99)),
                -wire_saved,
                micros(percentile(&added_reused, 0.5)) - wire_saved,
            );
            if let Some(batch) = workload.batch {
                throughput.push((
                    batch,
                    level,
                    bytes_per_sec(sample.raw, &sample.compress_reused),
                    bytes_per_sec(sample.raw, &sample.decompress_reused),
                ));
            }
        }
    }

    println!("\nThroughput with reused contexts, MB of uncompressed body per CPU-second");
    println!("{:<12} {:>3} {:>10} {:>10}", "request", "lvl", "compress", "decompress");
    for (batch, level, compress, decompress) in throughput {
        println!(
            "{:<12} {:>3} {:>10.0} {:>10.0}",
            format!("forward x{batch}"),
            level,
            compress / 1e6,
            decompress / 1e6,
        );
    }
}
