"""Submit a leanSPHINCS-authenticated account transaction on a local Zenith devnet."""

import argparse
import subprocess
import time
from pathlib import Path

import frames
from frames import CHAIN, cast, digest, encode, hashes, quantity, require, rpc, signing_preimage

SIGNER = Path(__file__).resolve().parents[4] / 'target/debug/examples/lean_sphincs_frame'
VERIFIER = '81a3'
SIGNATURE_BYTES = 5646


def signer(key, *args):
    return subprocess.check_output([SIGNER, key, *args], text=True, timeout=60).splitlines()


def account_code(owner, second=None):
    # TXPARAM(8) = signing hash. HASCLAIM(verifier, keccak(pk), signing hash).
    check = '6008b07f' + owner[2:] + '61' + VERIFIER + 'b4'
    if second:
        # Require both PQ claims and the inline ECDSA claim (AND, not a threshold).
        check += '6008b07f' + frames.SENDER[2:].zfill(64) + '61' + frames.VERIFIER[-4:] + 'b416'
        check += '6008b07f' + second[2:] + '61' + VERIFIER + 'b416'
    # Jump over PUSH0 PUSH0 REVERT only on a matching claim. APPROVE both scopes.
    approve_pc = len(check) // 2 + 6
    return check + f'60{approve_pc:02x}575f5ffd5b60035f5faa'


def deploy(runtime):
    size = len(runtime) // 2
    # Copy the runtime after this ten-byte constructor and return it.
    init = f'0x60{size:02x}600a5f3960{size:02x}5ff3' + runtime
    nonce = rpc('eth_getTransactionCount', frames.SENDER, 'pending')
    raw = cast('mktx', '--chain-id', str(CHAIN), *frames.ANVIL, '--value', '1ether',
               '--nonce', str(int(nonce, 16)), '--gas-limit', '500000', '--gas-price', '20gwei',
               '--priority-gas-price', '2gwei', '--create', init)
    deploy_hash = rpc('eth_sendRawTransaction', raw)
    require(deploy_hash == digest(raw), deploy_hash)
    print('deploying', deploy_hash, flush=True)
    deadline = time.monotonic() + 60
    while (receipt := rpc('eth_getTransactionReceipt', deploy_hash)) is None:
        require(time.monotonic() < deadline, ('deployment timeout', deploy_hash))
        time.sleep(0.5)
    require(receipt['status'] == '0x1', receipt)
    print('deployment', receipt['transactionHash'], receipt['contractAddress'], flush=True)
    return receipt['contractAddress'].lower()


def signed(sender, nonce, key, second=None):
    pk, = signer(key)
    claim = digest('0x' + pk) + '00' * 32
    proof = [quantity(frames.PROOF), '0x', '0x' + VERIFIER.zfill(40),
             [quantity(22200), '0x'], '0x', claim]
    verify = [quantity(frames.VERIFY), quantity(frames.APPROVE_BOTH), '0x',
              [quantity(10000), '0x'], '0x', '0x']
    send = [quantity(frames.SEND), '0x', frames.RECIPIENT, [quantity(30000), '0x'], '0x', '0x']
    fees = [quantity(20_000_000_000 * 1_000_000), quantity(2_000_000_000)]
    tx = [quantity(CHAIN), [], quantity(nonce), sender, [proof, verify, send], fees, []]
    if second:
        pk2, = signer(second)
        claim2 = digest('0x' + pk2) + '00' * 32
        secp = '0x' + frames.SENDER[2:].zfill(64) + '00' * 32
        inline = [quantity(frames.PROOF), '0x', frames.VERIFIER,
                  [quantity(3100), '0x'], '0x', secp + '00' * 65]
        tx[4][1:1] = [inline, [*proof[:-1], claim2]]
    message = digest(signing_preimage(tx))
    actual, signature = signer(key, message)
    require(actual == pk and len(signature) == SIGNATURE_BYTES * 2, 'unexpected signer output')
    if second:
        actual2, signature2 = signer(second, message)
        require(actual2 == pk2 and len(signature2) == SIGNATURE_BYTES * 2, 'unexpected second key')
        sig = cast('wallet', 'sign', '--no-hash', *frames.ANVIL, message)
        parity = int(sig[-2:], 16) - 27
        require(parity in (0, 1), 'unexpected recovery ID')
        inline[-1] = secp + f'{parity:02x}' + sig[2:-2]
        return tx, '0x505153320002' + pk + signature + pk2 + signature2 + encode(tx)[2:]
    # PQS1 is a devnet transport envelope, never a canonical transaction.
    return tx, '0x50515331' + pk + signature + encode(tx)[2:]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--port', type=int, default=7545)
    parser.add_argument('--safe-port', type=int, help='wait for inclusion on this validator RPC')
    parser.add_argument('--account', help='reuse a previously deployed test account')
    args = parser.parse_args()
    frames.RPC_PORT = args.port
    require(int(rpc('eth_chainId'), 16) == CHAIN, 'expected local Base devnet')
    runtime = account_code(digest('0x' + signer('owner')[0]))
    sender = args.account.lower() if args.account else deploy(runtime)
    require(rpc('eth_getCode', sender, 'latest') == '0x' + runtime, 'wrong account code')
    nonce = int(rpc('eth_getTransactionCount', sender, 'pending'), 16)
    tx, raw = signed(sender, nonce, 'owner')
    expected = hashes(tx)['txHash']
    _, other = signed(sender, nonce, 'other')
    corrupt = raw[:82] + f'{int(raw[82:84], 16) ^ 1:02x}' + raw[84:]
    for case, invalid in [('missing witness', encode(tx)), ('corrupt signature', corrupt),
                          ('wrong key', other)]:
        error = rpc('eth_sendRawTransaction', invalid, reject=True)
        require('message' in error, error)
        print('rejected', case, error, flush=True)
        require(int(rpc('eth_getTransactionCount', sender, 'pending'), 16) == nonce, case)
    print('submitting', expected, flush=True)
    actual = frames.submit(raw, expected, nonce, sender)
    require(actual == expected, actual)
    frames.inclusion(actual, 3, sender, args.safe_port)


if __name__ == '__main__':
    main()
