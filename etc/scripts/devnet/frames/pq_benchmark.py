#!/usr/bin/env python3
"""Zero-retry PQ admission + L1-only safe replay + L1 DA benchmark harness."""
import argparse
import concurrent.futures
import json
import math
import re
import time
import urllib.request
from collections import Counter
from pathlib import Path

import frames
import sphincs
from aggregate import check_isolation
from frames import CHAIN, cast, digest, require, rpc

sphincs.SIGNER = sphincs.SIGNER.parents[2] / 'release/examples/lean_sphincs_frame'
BATCHER_ADDR = '0x976ea74026e726554db657fa54763abd0c3a0aa9'


def rpc_raw(port, method, *params):
    req = urllib.request.Request(
        f'http://127.0.0.1:{port}/',
        data=json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': list(params)}).encode(),
        headers={'Content-Type': 'application/json'},
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read())


def deploy_accounts(count, out_path):
    pk, = sphincs.signer('owner')
    base_code = sphincs.account_code(digest('0x' + pk))
    nonce0 = int(rpc('eth_getTransactionCount', frames.SENDER, 'pending'), 16)
    print(f'Deploying {count} unique PQ accounts starting at deployer nonce {nonce0}...', flush=True)

    def make_deploy(i):
        runtime = base_code + f'{0x31000000 + i:08x}'
        size = len(runtime) // 2
        init = f'0x60{size:02x}600a5f3960{size:02x}5ff3' + runtime
        raw = cast('mktx', '--chain-id', str(CHAIN), *frames.ANVIL, '--value', '0.5ether',
                   '--nonce', str(nonce0 + i), '--gas-limit', '500000', '--gas-price', '20gwei',
                   '--priority-gas-price', '2gwei', '--create', init)
        return raw

    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        raws = list(pool.map(make_deploy, range(count)))

    hashes = []
    # Submit in chunks of 10 so each 6M gas block fits cleanly.
    for start in range(0, count, 10):
        chunk = raws[start:start + 10]
        for raw in chunk:
            hashes.append(rpc('eth_sendRawTransaction', raw))
        # Wait for last tx in chunk to land
        deadline = time.monotonic() + 30
        while rpc('eth_getTransactionReceipt', hashes[-1]) is None:
            require(time.monotonic() < deadline, ('deploy timeout', start))
            time.sleep(0.2)

    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        receipts = list(pool.map(lambda h: rpc('eth_getTransactionReceipt', h), hashes))
    addrs = []
    for r in receipts:
        require(r and r['status'] == '0x1', r)
        addrs.append(r['contractAddress'].lower())
    out_path.write_text(json.dumps(addrs))
    print(f'Deployed {len(addrs)} unique PQ accounts -> {out_path}', flush=True)
    return addrs


def count_l1_blobs(start_l1, end_l1):
    txs = 0
    blobs = 0
    max_blobs_block = 0
    per_block = []
    for n in range(start_l1 + 1, end_l1 + 1):
        blk = rpc('eth_getBlockByNumber', hex(n), True, port=4545)
        if not blk:
            continue
        b_cnt = 0
        for tx in blk['transactions']:
            if tx['from'].lower() == BATCHER_ADDR:
                txs += 1
                nb = len(tx.get('blobVersionedHashes') or [])
                blobs += nb
                b_cnt += nb
        if b_cnt:
            per_block.append((n, b_cnt))
            if b_cnt > max_blobs_block:
                max_blobs_block = b_cnt
    return dict(
        l1_blocks=end_l1 - start_l1,
        l1_blocks_with_blobs=len(per_block),
        l1_txs=txs,
        l1_blobs=blobs,
        max_blobs_per_l1_block=max_blobs_block,
        l1_blob_raw_bytes=blobs * 131072,
        l1_blob_usable_bytes=blobs * 130044,
        per_block=per_block,
    )


def parse_batcher_log(path, start_pos):
    if not path or not path.exists():
        return {}
    with path.open('rb') as log:
        log.seek(start_pos)
        data = log.read().decode(errors='replace')
    clean = re.sub(r'\x1b\[[0-9;]*m', '', data)
    aggs = []
    channels = []
    for line in clean.splitlines():
        if 'encoded leanVM aggregate' in line:
            m = {k: int(v) for k, v in re.findall(r'(\w+)=(\d+)', line)}
            aggs.append(m)
        elif 'closed channel' in line:
            m = {k: int(v) for k, v in re.findall(r'(\w+)=(\d+)', line)}
            rm = re.search(r'close_reason=(\S+)', line)
            if rm:
                m['close_reason'] = rm.group(1)
            channels.append(m)
    return dict(
        aggregates=len(aggs),
        total_claims=sum(a.get('count', 0) for a in aggs),
        total_proof_bytes=sum(a.get('proof_bytes', 0) for a in aggs),
        total_prove_ms=sum(a.get('prove_ms', 0) for a in aggs),
        avg_claims_per_agg=round(sum(a.get('count', 0) for a in aggs) / len(aggs), 1) if aggs else 0,
        avg_proof_bytes=round(sum(a.get('proof_bytes', 0) for a in aggs) / len(aggs), 1) if aggs else 0,
        avg_prove_ms=round(sum(a.get('prove_ms', 0) for a in aggs) / len(aggs), 1) if aggs else 0,
        rates=sorted({a.get('log_inv_rate', -1) for a in aggs}),
        channels_closed=len(channels),
        channel_input_bytes=sum(c.get('input_bytes', 0) for c in channels),
        channel_compressed_bytes=sum(c.get('compressed_bytes', 0) for c in channels),
        close_reasons={r: sum(1 for c in channels if c.get('close_reason') == r)
                       for r in sorted({c.get('close_reason', '?') for c in channels})},
    )


def pct(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = max(0, min(len(s) - 1, math.ceil(p * len(s)) - 1))
    return round(s[idx], 2)


def run_rate(senders, rate, duration, drain, log_path, max_workers=64):
    check_isolation()
    count = rate * duration
    # Wait until safe head is caught up to within 240 blocks of unsafe before starting clean measurement
    for _ in range(90):
        u = int(rpc('eth_blockNumber'), 16)
        s = rpc('optimism_syncStatus', port=8549)['safe_l2']['number']
        if u - s <= 240:
            break
        time.sleep(1)

    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        nonces = list(pool.map(lambda a: int(rpc('eth_getTransactionCount', a, 'latest'), 16), senders))

    print(f'[{rate} TPS] Pre-signing {count} PQ transactions across {len(senders)} accounts...', flush=True)
    t_prep = time.monotonic()

    def sign_one(i):
        offset, idx = divmod(i, len(senders))
        _, raw = sphincs.signed(senders[idx], nonces[idx] + offset, 'owner')
        return idx, nonces[idx] + offset, raw

    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        prepared = list(pool.map(sign_one, range(count)))
    print(f'[{rate} TPS] Signed {count} txs in {time.monotonic() - t_prep:.1f}s. Starting ZERO-RETRY load...', flush=True)

    l1_before = int(rpc('eth_blockNumber', port=4545), 16)
    log_pos = log_path.stat().st_size if log_path and log_path.exists() else 0
    l2_before = int(rpc('eth_blockNumber'), 16)

    def send_once(item):
        idx, nonce, raw = item
        t0 = time.monotonic()
        wall0 = time.time()
        resp = rpc_raw(7545, 'eth_sendRawTransaction', raw)
        dt_ms = (time.monotonic() - t0) * 1000.0
        if 'result' in resp and resp['result']:
            return dict(ok=True, idx=idx, nonce=nonce, hash=resp['result'], ms=dt_ms, wall=wall0)
        err = resp.get('error', {})
        msg = err.get('message', str(err)) if isinstance(err, dict) else str(err)
        return dict(ok=False, idx=idx, nonce=nonce, err=msg, ms=dt_ms, wall=wall0)

    start = time.monotonic()
    tasks = []
    with concurrent.futures.ThreadPoolExecutor(max_workers) as pool:
        for i, item in enumerate(prepared):
            target = start + i / rate
            now = time.monotonic()
            if target > now:
                time.sleep(target - now)
            tasks.append(pool.submit(send_once, item))
        results = [t.result() for t in tasks]
    send_elapsed = time.monotonic() - start

    accepted = [r for r in results if r['ok']]
    rejected = [r for r in results if not r['ok']]

    # Distinguish primary rejects (first failure on an account) from cascading nonce rejects
    failed_accounts = set()
    primary_reasons = Counter()
    cascading_reasons = Counter()
    all_reasons = Counter()
    for r in results:
        if not r['ok']:
            all_reasons[r['err']] += 1
            if r['idx'] not in failed_accounts:
                primary_reasons[r['err']] += 1
                failed_accounts.add(r['idx'])
            else:
                cascading_reasons[r['err']] += 1

    all_ms = [r['ms'] for r in results]
    ok_ms = [r['ms'] for r in accepted]
    rej_ms = [r['ms'] for r in rejected]

    # Poll for accepted txs to be sequenced on L2
    hashes = [r['hash'] for r in accepted]
    receipts = []
    for _ in range(40):
        with concurrent.futures.ThreadPoolExecutor(32) as pool:
            receipts = list(pool.map(lambda h: rpc('eth_getTransactionReceipt', h), hashes))
        if all(r is not None for r in receipts):
            break
        time.sleep(0.25)

    sequenced = [r for r in receipts if r and r.get('status') == '0x1']
    reverted = [r for r in receipts if r and r.get('status') != '0x1']
    missing = sum(1 for r in receipts if r is None)
    heights = [int(r['blockNumber'], 16) for r in sequenced]
    first_blk = min(heights) if heights else l2_before
    last_blk = max(heights) if heights else l2_before

    # Wait for peerless validator safe head >= last_blk
    deadline = start + duration + drain
    timed_out = False
    while heights:
        safe = rpc('optimism_syncStatus', port=8549)['safe_l2']['number']
        if safe >= last_blk:
            break
        if time.monotonic() > deadline:
            timed_out = True
            break
        time.sleep(1.0)
    wall_s = time.monotonic() - start
    drain_s = wall_s - send_elapsed

    # Verify peerless isolated validator receipt parity for EVERY sequenced tx!
    mismatches = 0
    if sequenced and not timed_out:
        with concurrent.futures.ThreadPoolExecutor(32) as pool:
            replayed = list(pool.map(lambda h: rpc('eth_getTransactionReceipt', h, port=8545),
                                     [r['transactionHash'] for r in sequenced]))
        for exp, act in zip(sequenced, replayed):
            if exp != act:
                mismatches += 1
    check_isolation()

    l1_after = int(rpc('eth_blockNumber', port=4545), 16)
    l1_stats = count_l1_blobs(l1_before, l1_after)
    log_stats = parse_batcher_log(log_path, log_pos)

    n_seq = len(sequenced)
    res = dict(
        offered_rate=rate,
        duration_s=duration,
        accounts=len(senders),
        offered_txs=count,
        send_elapsed_s=round(send_elapsed, 2),
        offered_tps=round(count / send_elapsed, 2),
        accepted_txs=len(accepted),
        accepted_tps=round(len(accepted) / send_elapsed, 2),
        sequenced_txs=n_seq,
        reverted_txs=len(reverted),
        missing_txs=missing,
        l2_blocks=len(set(heights)),
        first_l2_block=first_blk,
        last_l2_block=last_blk,
        rejects_total=len(rejected),
        primary_rejects=dict(primary_reasons),
        cascading_rejects=dict(cascading_reasons),
        all_rejects=dict(all_reasons),
        rpc_ms=dict(p50=pct(all_ms, 0.50), p95=pct(all_ms, 0.95), p99=pct(all_ms, 0.99), max=round(max(all_ms), 2) if all_ms else 0),
        ok_rpc_ms=dict(p50=pct(ok_ms, 0.50), p95=pct(ok_ms, 0.95), p99=pct(ok_ms, 0.99)),
        rej_rpc_ms=dict(p50=pct(rej_ms, 0.50), p95=pct(rej_ms, 0.95), p99=pct(rej_ms, 0.99)),
        drain_s=round(drain_s, 2),
        wall_s=round(wall_s, 2),
        safe_tps_wall=round(n_seq / wall_s, 2) if not timed_out and not mismatches else None,
        timed_out=timed_out,
        validator_mismatches=mismatches if sequenced and not timed_out else None,
        l1=l1_stats,
        batcher=log_stats,
        compressed_bytes_per_tx=round(log_stats['channel_compressed_bytes'] / n_seq, 1) if n_seq and log_stats.get('channels_closed') else None,
        blob_usable_bytes_per_tx=round(l1_stats['l1_blob_usable_bytes'] / n_seq, 1) if n_seq else 0,
    )
    print(json.dumps(res, indent=2), flush=True)
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--deploy', type=int, default=0)
    ap.add_argument('--accounts-file', type=Path, default=Path('.devnet/pq-accounts.json'))
    ap.add_argument('--rates', type=int, nargs='*', default=[])
    ap.add_argument('--duration', type=int, default=30)
    ap.add_argument('--drain', type=int, default=180)
    ap.add_argument('--log', type=Path)
    ap.add_argument('--out', type=Path, default=Path('.devnet/pq-results.json'))
    ap.add_argument('--workers', type=int, default=64)
    args = ap.parse_args()
    require(min(args.duration, args.drain, args.workers, *args.rates) > 0, 'expected positive rates and durations')
    require(int(rpc('eth_chainId'), 16) == CHAIN, 'expected local Base devnet')
    check_isolation()

    if args.deploy > 0:
        addrs = deploy_accounts(args.deploy, args.accounts_file)
    else:
        addrs = json.loads(args.accounts_file.read_text())

    results = []
    if args.out.exists():
        results = json.loads(args.out.read_text())
    for r in args.rates:
        results.append(run_rate(addrs, r, args.duration, args.drain, args.log, args.workers))
        args.out.write_text(json.dumps(results, indent=2))


if __name__ == '__main__':
    main()
