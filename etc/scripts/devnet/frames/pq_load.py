"""Pace pre-signed compact PQ transactions and check L1-only safe replay on the local devnet."""

import argparse
import concurrent.futures
import json
import math
import time
from pathlib import Path

import frames
import sphincs
from aggregate import check_isolation
from frames import require, rpc


def prepare(pool, senders, count):
    nonces = [int(rpc('eth_getTransactionCount', addr, 'pending'), 16) for addr in senders]

    def sign(i):
        offset, index = divmod(i, len(senders))
        return sphincs.signed(senders[index], nonces[index] + offset, 'owner')[1]

    return list(pool.map(sign, range(count)))


def heads(start):
    unsafe = int(rpc('eth_blockNumber'), 16)
    safe = rpc('optimism_syncStatus', port=8549)['safe_l2']['number']
    print(json.dumps(dict(elapsed=round(time.monotonic() - start, 2), unsafe=unsafe,
                          safe=safe, lag=unsafe - safe)), flush=True)
    return safe


def run(pool, rate, duration, raws, drain):
    require(len(raws) == rate * duration and all(r.startswith('0x50515331') for r in raws),
            'expected one PQS1 envelope per request')
    check_isolation()
    print('starting', rate, 'TPS', flush=True)
    heads(time.monotonic())
    start = time.monotonic()

    def send(raw):
        sent = time.monotonic()
        # As in frames.submit, only a definite pre-admission stale-head rejection is retryable.
        for attempt in range(3):
            try:
                tx_hash = rpc('eth_sendRawTransaction', raw)
                return tx_hash, sent - start, time.monotonic() - sent, attempt
            except ValueError as exc:
                reply = exc.args[0]
                if attempt == 2 or not isinstance(reply, dict) or reply.get('error') != {
                    'code': -32000, 'message': 'EIP-8141 public mempool policy: stale head'
                }:
                    raise
                time.sleep(0.05)

    tasks = []
    for i, raw in enumerate(raws):
        time.sleep(max(0, start + i / rate - time.monotonic()))
        tasks.append(pool.submit(send, raw))
        if i and i % (10 * rate) == 0:
            pool.submit(heads, start)
    results = [task.result() for task in tasks]
    hashes = [r[0] for r in results]
    require(len(set(hashes)) == len(raws), 'duplicate transaction')
    require(max(r[1] for r in results) <= duration + 0.5, 'generator missed target rate')
    heads(start)
    time.sleep(2)
    receipts = list(pool.map(lambda h: rpc('eth_getTransactionReceipt', h), hashes))
    require(all(r and r['status'] == '0x1' for r in receipts),
            ('missing/reverted', sum(not r or r['status'] != '0x1' for r in receipts)))
    heights = [int(r['blockNumber'], 16) for r in receipts]
    first, last = min(heights), max(heights)
    print(json.dumps(dict(sequenced=len(hashes), first=first, last=last, blocks=len(set(heights)),
                          first_tx=hashes[0], last_tx=hashes[-1], stale_retries=sum(r[3] for r in results),
                          p95_rpc_ms=round(sorted(r[2] for r in results)[math.ceil(.95 * len(results)) - 1] * 1000, 2))), flush=True)
    deadline = start + duration + drain
    while True:
        safe = heads(start)
        remaining = deadline - time.monotonic()
        require(remaining >= 0, ('safe timeout', sum(h > safe for h in heights), 'transactions outstanding'))
        if safe >= last:
            break
        time.sleep(min(5, remaining / 2) if remaining > 0.1 else remaining)
    elapsed = time.monotonic() - start
    replayed = pool.map(lambda h: rpc('eth_getTransactionReceipt', h, port=8545), hashes)
    for expected, actual in zip(receipts, replayed, strict=True):
        require(expected == actual, ('safe receipt mismatch', expected['transactionHash']))
    check_isolation()
    print(json.dumps(dict(tps=rate, verified=len(hashes), drain_seconds=round(elapsed - duration, 2))), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rates', type=int, nargs='*', default=[10, 20, 40])
    parser.add_argument('--duration', type=int, default=60)
    parser.add_argument('--drain', type=int, default=120)
    parser.add_argument('--prepared', type=Path, help='directory of pre-signed <rate>.raw files, one PQS1 envelope per line')
    args = parser.parse_args()
    require(min(*args.rates, args.duration, args.drain) > 0, 'expected positive rates and durations')
    require(int(rpc('eth_chainId'), 16) == frames.CHAIN, 'expected local Base devnet')
    check_isolation()
    if not args.prepared:
        sphincs.SIGNER = sphincs.SIGNER.parents[2] / 'release/examples/lean_sphincs_frame'
        runtime = sphincs.account_code(frames.digest('0x' + sphincs.signer('owner')[0]))
        senders = [sphincs.deploy(runtime) for _ in range(12)]
    with concurrent.futures.ThreadPoolExecutor(12) as pool:
        for rate in args.rates:
            raws = ((args.prepared / f'{rate}.raw').read_text().splitlines() if args.prepared
                    else prepare(pool, senders, args.duration * rate))
            run(pool, rate, args.duration, raws, args.drain)


if __name__ == '__main__':
    main()
