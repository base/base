"""Prove two PQ frames in one block and check safe replay on an L1-only validator."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time

import frames
import sphincs
from frames import require, rpc


def check_isolation():
    el = int(rpc('net_peerCount', port=8545), 16)
    cl = rpc('opp2p_peerStats', port=8549)['connected']
    print('validator L2 peers', el, cl, flush=True)
    require(el == cl == 0, 'use the pq-l1-only Compose overlay')


def snapshot(port, number, hashes):
    block = rpc('eth_getBlockByNumber', number, False, port=port)
    result = {k: block[k] for k in ('hash', 'number', 'stateRoot', 'transactionsRoot',
                                    'receiptsRoot', 'gasUsed', 'blobGasUsed', 'transactions')}
    result['receipts'] = [rpc('eth_getTransactionReceipt', h, port=port) for h in hashes]
    result['raw'] = [rpc('eth_getRawTransactionByHash', h, port=port) for h in hashes]
    return result


def replay(expected):
    check_isolation()
    number = expected['number']
    deadline = time.monotonic() + 180
    while rpc('optimism_syncStatus', port=8549)['safe_l2']['number'] < int(number, 16):
        require(time.monotonic() < deadline, 'safe replay timed out')
        time.sleep(1)
    hashes = [r['transactionHash'] for r in expected['receipts']]
    actual = snapshot(8545, number, hashes)
    for key, value in expected.items():
        require(actual[key] == value, f'replay mismatch: {key}')
    check_isolation()
    print('safe replay matched', int(number, 16), actual['hash'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--save', type=Path, help='save sequencer snapshot for offline comparison')
    mode.add_argument('--replay', type=Path, help='compare a fresh validator without the sequencer')
    parser.add_argument('--backfill', action='store_true', help='after safe replay, test optional local admin import')
    parser.add_argument('--mixed', action='store_true', help='also sign the second transaction with ECDSA and a second PQ key')
    args = parser.parse_args()
    if args.replay:
        return replay(json.loads(args.replay.read_text()))
    require(int(rpc('eth_chainId'), 16) == frames.CHAIN, 'expected local Base devnet')
    check_isolation()
    runtime = sphincs.account_code(frames.digest('0x' + sphincs.signer('owner')[0]))
    pending = []
    bundles = {}
    for i in range(2):
        second = 'other' if args.mixed and i == 1 else None
        if second:
            runtime = sphincs.account_code(frames.digest('0x' + sphincs.signer('owner')[0]),
                                           frames.digest('0x' + sphincs.signer(second)[0]))
        sender = sphincs.deploy(runtime)
        nonce = int(rpc('eth_getTransactionCount', sender, 'pending'), 16)
        tx, transport = sphincs.signed(sender, nonce, 'owner', second)
        expected = frames.hashes(tx)['txHash']
        start = 14 if second else 10
        size = (36 + sphincs.SIGNATURE_BYTES) * 2
        end = start + size * (2 if second else 1)
        bundles[expected] = '0x' + transport[start:end]
        pos = end - size + 72
        corrupt = transport[:pos] + f'{int(transport[pos:pos+2], 16) ^ 1:02x}' + transport[pos+2:]
        invalids = [frames.encode(tx), corrupt]
        if second:
            invalids.extend([transport[:start] + transport[start+size:end] + transport[start:start+size] + transport[end:],
                             '0x50515331' + transport[start:start+size] + transport[end:]])
        for invalid in invalids:
            error = rpc('eth_sendRawTransaction', invalid, reject=True)
            require('message' in error and rpc('eth_getTransactionByHash', expected) is None, error)
        pending.append((transport, expected, nonce, sender))

    # Pre-sign both independent accounts and submit immediately after a head change.
    head = rpc('eth_blockNumber')
    deadline = time.monotonic() + 15
    while rpc('eth_blockNumber') == head:
        require(time.monotonic() < deadline, 'sequencer stalled')
        time.sleep(0.02)
    for raw, expected, nonce, sender in pending:
        require(frames.submit(raw, expected, nonce, sender) == expected, expected)
    for raw, tx_hash, _, sender in pending:
        mixed = raw.startswith('0x50515332')
        frames.inclusion(tx_hash, 5 if mixed else 3, sender, safe_port=8545)
        canonical = '0x' + raw[(14 if mixed else 10) + len(bundles[tx_hash]) - 2:]
        for port in [7545, 8545]:
            require(rpc('eth_getRawTransactionByHash', tx_hash, port=port) == canonical,
                    ('noncanonical transaction', tx_hash, port))
    check_isolation()
    receipts = [rpc('eth_getTransactionReceipt', tx_hash, port=8545) for _, tx_hash, _, _ in pending]
    require(all(r and r['status'] == '0x1' for r in receipts), 'validator execution failed')
    require(receipts[0]['blockHash'] == receipts[1]['blockHash'], 'frames landed in separate blocks')
    block = rpc('eth_getBlockByHash', receipts[0]['blockHash'], False, port=8545)
    # The sequencer serves detached records by exact block hash. A peerless
    # validator must reproduce the block without possessing those records.
    method = 'eth_getPqSidecarsByBlockHash'
    ordered = [[h, bundles[h]] for h in block['transactions'] if h in bundles]
    require(rpc(method, block['hash']) == ordered, 'sequencer sidecar mismatch')
    require(rpc(method, block['hash'], port=8545) is None, 'unexpected L1-only sidecars')
    require(rpc(method, '0x' + 'ff' * 32) is None, 'unknown block returned sidecars')
    if os.getenv('PQ_PEER_PORT'):
        peer = int(os.environ['PQ_PEER_PORT'])
        require(rpc(method, block['hash'], port=peer) == ordered, 'gossip sidecar mismatch')
        print('peer sidecars matched', peer, block['hash'])
    print('sequencer sidecars matched; absent on isolated validator', block['hash'])
    timestamp = int(block['timestamp'], 16)
    for service, event in [(os.getenv('BATCHER_CONTAINER', 'base-batcher'), 'encoded'),
                           (os.getenv('VALIDATOR_CONTAINER', 'base-client'), 'verified')]:
        logs = subprocess.check_output(['docker', 'logs', service], stderr=subprocess.STDOUT, text=True)
        logs = re.sub(r'\x1b\[[0-9;]*m', '', logs)
        matches = [line for line in logs.splitlines() if event + ' leanVM aggregate' in line
                   and f'count={3 if args.mixed else 2} ' in line and f'timestamp={timestamp}' in line]
        require(matches, f'no expected aggregate at {timestamp} on {service}')
        print(service, matches[-1], flush=True)
    if args.save:
        original = snapshot(7545, block['number'], [item[1] for item in pending])
        args.save.write_text(json.dumps(original))
        replay(original)
    if args.backfill:
        before = snapshot(8545, block['number'], list(bundles))
        bad = [item.copy() for item in ordered]
        bad[-1][1] = bad[-1][1][:-2] + f'{int(bad[-1][1][-2:], 16) ^ 1:02x}'
        for records in (bad, ordered[::-1], ordered[:-1]):
            require(not rpc('admin_importPqSidecars', block['hash'], records, port=8545), 'invalid sidecars accepted')
            require(rpc(method, block['hash'], port=8545) is None, 'partial import')
        require(rpc('admin_importPqSidecars', block['hash'], ordered, port=8545), 'import rejected')
        require(rpc(method, block['hash'], port=8545) == ordered, 'import mismatch')
        require(before == snapshot(8545, block['number'], list(bundles)), 'backfill changed block')
        print('optional backfill matched; block unchanged')


if __name__ == '__main__':
    main()
