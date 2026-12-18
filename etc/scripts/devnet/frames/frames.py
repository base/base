"""Offline Hegota devnet-0 hash vectors and opt-in local HA frame checks."""

import argparse
import http.client
import json
import random
import subprocess
import time
from pathlib import Path

CHAIN = 84538453
RPC_PORT = 7545
SENDER = '0x9965507d1a55bcc2695c58ba16fb37d819b0a4dc'
RECIPIENT = '0x976ea74026e726554db657fa54763abd0c3a0aa9'
ANVIL = ['--mnemonic', 'test ' * 11 + 'junk', '--mnemonic-index', '5']
VERIFIER = '0x' + '81a1'.zfill(40)
VERIFY, SEND, PROOF = 1, 2, 3
APPROVE_BOTH, ATOMIC = 3, 4


def cast(*args):
    return subprocess.check_output(['cast', *args], text=True, timeout=10).strip()


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def quantity(n):
    return '0x' + n.to_bytes((n.bit_length() + 7) // 8, 'big').hex()


def encode(fields):
    return '0x06' + cast('to-rlp', json.dumps(fields))[2:]


def digest(data):
    return cast('keccak', data)


def signing_preimage(tx):
    frames = []
    for frame in tx[4]:
        if frame[0] == quantity(PROOF):
            data = frame[-1]
            claim, proof = data[:130], data[130:]
            frame = [*frame[:-1], [claim, quantity(len(proof) // 2)]]
        frames.append(frame)
    return encode([*tx[:4], frames, *tx[5:]])


def hashes(tx):
    sig = digest(signing_preimage(tx))
    proofs = [digest('0x' + f[-1][130:]) for f in tx[4] if f[0] == quantity(PROOF)]
    witness = digest('0x' + ''.join(h[2:] for h in proofs))
    return {
        'sigHash': sig,
        'proofDigests': proofs,
        'witnessHash': witness,
        'txHash': digest(encode([sig, witness])),
    }


def check_vectors():
    path = Path(__file__).resolve().parents[4] / 'crates/common/consensus/tests/fixtures/eip8141.json'
    for vector in json.loads(path.read_text()):
        raw = vector['rawTransaction']
        tx = json.loads(cast('from-rlp', '0x' + raw[4:]))
        require(encode(tx) == raw, vector['name'])
        for key, value in hashes(tx).items():
            require(value == vector[key], (vector['name'], key, value))
        print('PASS', vector['name'])


def signed(nonce, payloads, case):
    claim = '0x' + SENDER[2:].zfill(64) + '00' * 32
    # Claim = padded sender || zero message (sign the signature hash).
    proof = [
        quantity(PROOF), '0x', VERIFIER, [quantity(3100), '0x'], '0x', claim + '00' * 65
    ]
    verify = [
        quantity(VERIFY), quantity(APPROVE_BOTH), '0x', [quantity(10000), '0x'], '0x', '0x'
    ]
    frames = [proof, verify]
    for i, payload in enumerate(payloads):
        flags = ATOMIC if i + 1 < len(payloads) else 0
        frames.append([
            quantity(SEND), quantity(flags), RECIPIENT,
            [quantity(30000), '0x'], '0x', '0x' + payload.hex(),
        ])
    keys = [quantity(1)] if case == 'reserved-key' else []
    if case == 'reserved-flag':
        frames[-1][1] = quantity(8)
    if case == 'unterminated-batch':
        frames[-1][1] = quantity(ATOMIC)
    fees = [quantity(20_000_000_000 * 1_000_000), quantity(2_000_000_000)]
    tx = [quantity(CHAIN), keys, quantity(nonce), SENDER, frames, fees, []]
    message = digest(signing_preimage(tx))
    sig = cast('wallet', 'sign', '--no-hash', *ANVIL, message)
    cast('wallet', 'verify', '--no-hash', '--address', SENDER, message, sig)
    parity = int(sig[-2:], 16) - 27
    require(len(sig) == 132 and parity in (0, 1), 'expected cast r || s || v')
    if case == 'bad-proof':
        parity ^= 1
    proof[-1] = claim + f'{parity:02x}' + sig[2:-2]
    return tx


def rpc(method, *params, reject=False, port=None):
    body = json.dumps(dict(jsonrpc='2.0', id=1, method=method, params=params))
    conn = http.client.HTTPConnection('127.0.0.1', RPC_PORT if port is None else port, timeout=5)
    try:
        conn.request('POST', '/', body, {'Content-Type': 'application/json'})
        response = conn.getresponse()
        require(response.status == 200, response.status)
        reply = json.load(response)
    finally:
        conn.close()
    require(reply['id'] == 1 and reply['jsonrpc'] == '2.0', reply)
    if reject:
        error = reply.get('error', {})
        require(error.get('code') in (-32000, -32003, -32602), reply)
        require('result' not in reply and error.get('message'), reply)
        return error
    require('error' not in reply, reply)
    return reply['result']


def submit(raw, expected, nonce, sender=SENDER):
    # A head change between simulation and reservation requires fresh validation.
    # Never retry an ambiguous transport failure or a different pool rejection.
    for attempt in range(3):
        try:
            return rpc('eth_sendRawTransaction', raw)
        except ValueError as exc:
            reply = exc.args[0]
            if not isinstance(reply, dict) or reply.get('error') != {
                'code': -32000, 'message': 'EIP-8141 public mempool policy: stale head'
            } or attempt == 2:
                raise
            time.sleep(0.05)
            require(rpc('eth_getTransactionByHash', expected) is None, expected)
            require(int(rpc('eth_getTransactionCount', sender, 'pending'), 16) == nonce, nonce)
            print('retry stale head', expected, flush=True)


def inclusion(tx_hash, count, sender=SENDER, safe_port=None):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        receipt = rpc('eth_getTransactionReceipt', tx_hash)
        if receipt is not None:
            break
        time.sleep(1)
    else:
        raise TimeoutError(tx_hash)
    require(receipt['transactionHash'] == tx_hash and receipt['type'] == '0x6', receipt)
    require(receipt['from'].lower() == sender and receipt['payer'].lower() == sender, receipt)
    statuses = [f['status'] for f in receipt['frameReceipts']]
    require(statuses == ['0x1'] * count and receipt['status'] == '0x1', receipt)
    number = receipt['blockNumber']
    block = rpc('eth_getBlockByNumber', number, False)
    require(block['hash'] == receipt['blockHash'] and block['number'] == number, receipt)
    require(block['transactions'][int(receipt['transactionIndex'], 16)] == tx_hash, receipt)
    tx = rpc('eth_getTransactionByHash', tx_hash)
    require(tx['type'] == '0x6' and tx['from'].lower() == sender, tx)
    require(tx['hash'] == tx_hash and tx['blockHash'] == block['hash'], tx)
    require(len(tx['frames']) == count and tx['transactionIndex'] == receipt['transactionIndex'], tx)
    print('included', tx_hash, number, block['hash'], statuses, flush=True)

    if safe_port is not None:
        require(safe_port != RPC_PORT, 'expected a separate validator RPC')
        require(rpc('eth_chainId', port=safe_port) == hex(CHAIN), 'wrong validator chain')
        # The HA validator waits 15 L1 slots (180s) in addition to batch publication.
        deadline = time.monotonic() + 360
        while True:
            safe = rpc('eth_getBlockByNumber', 'safe', False, port=safe_port)
            if safe and int(safe['number'], 16) >= int(number, 16):
                break
            require(time.monotonic() < deadline, ('safe head timeout', number, safe and safe['number']))
            time.sleep(1)
        derived = rpc('eth_getBlockByNumber', number, False, port=safe_port)
        require(derived['hash'] == block['hash'], (derived['hash'], block['hash']))
        require(derived['transactions'][int(receipt['transactionIndex'], 16)] == tx_hash, tx_hash)
        print('validator safe', safe['number'], 'includes', tx_hash, 'at', number, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--send', action='store_true', help='submit to 127.0.0.1:7545')
    parser.add_argument('--safe-port', type=int, help='wait for inclusion on this validator RPC')
    parser.add_argument('--fuzz', type=int, default=0, help='extra atomic batches')
    parser.add_argument('--seed', type=int, default=8141)
    parser.add_argument('--activation-block', type=int, help='also check rejection before this Zenith block')
    args = parser.parse_args()
    require(args.fuzz >= 0, 'negative fuzz count')
    require(args.safe_port is None or args.send, '--safe-port requires --send')
    check_vectors()
    require(cast('wallet', 'address', *ANVIL).lower() == SENDER, 'unexpected Anvil address')
    nonce = 0
    if args.send:
        require(rpc('eth_chainId') == hex(CHAIN), 'not Base devnet')
        nonce = int(rpc('eth_getTransactionCount', SENDER, 'pending'), 16)
    if args.activation_block is not None:
        require(args.send, '--activation-block requires --send')
        first = signed(nonce, [b''], 'valid')
        require(int(rpc('eth_blockNumber'), 16) < args.activation_block, 'Zenith already active')
        error = rpc('eth_sendRawTransaction', encode(first), reject=True)
        print('pre-Zenith rejection', hashes(first)['txHash'], error, flush=True)
        require('type' in error['message'].lower() or 'fork' in error['message'].lower(), error)
        deadline = time.monotonic() + 180
        while int(rpc('eth_blockNumber'), 16) < args.activation_block + 2:
            require(time.monotonic() < deadline, 'Zenith activation timeout')
            time.sleep(1)
    rng = random.Random(args.seed)
    negatives = ['reserved-key', 'reserved-flag', 'unterminated-batch', 'bad-proof']
    for i in range(args.fuzz + 2):
        if i == 0:
            payloads = [b'']
        elif i == 1:
            payloads = [b''] * 3
        else:
            payloads = [
                rng.randbytes(rng.choice([1, 55, 56, 255, 256, rng.randrange(512)]))
                for _ in range(rng.randint(2, 5))
            ]
        cases = negatives if i == 0 else [rng.choice(negatives)]
        for case in [*cases, 'valid']:
            tx = first if args.activation_block is not None and i == 0 and case == 'valid' else signed(nonce, payloads, case)
            raw = encode(tx)
            expected = hashes(tx)['txHash']
            print(i, case, nonce, expected, flush=True)
            if not args.send:
                continue
            if case != 'valid':
                print('rejected', rpc('eth_sendRawTransaction', raw, reject=True))
            else:
                actual = submit(raw, expected, nonce)
                require(actual == expected, (actual, expected))
                inclusion(actual, len(tx[4]), safe_port=args.safe_port)
        nonce += 1


if __name__ == '__main__':
    main()
