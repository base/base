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


def account_code(owner):
    # TXPARAM(8) = signing hash. HASCLAIM(verifier, keccak(pk), signing hash).
    check = '6008b07f' + owner[2:] + '61' + VERIFIER + 'b4'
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


def signed(sender, nonce, key):
    pk, = signer(key)
    claim = digest('0x' + pk) + '00' * 32
    proof = [quantity(frames.PROOF), '0x', '0x' + VERIFIER.zfill(40),
             [quantity(22200), '0x'], '0x', claim + pk + '00' * SIGNATURE_BYTES]
    verify = [quantity(frames.VERIFY), quantity(frames.APPROVE_BOTH), '0x',
              [quantity(10000), '0x'], '0x', '0x']
    send = [quantity(frames.SEND), '0x', frames.RECIPIENT, [quantity(30000), '0x'], '0x', '0x']
    fees = [quantity(20_000_000_000 * 1_000_000), quantity(2_000_000_000)]
    tx = [quantity(CHAIN), [], quantity(nonce), sender, [proof, verify, send], fees, []]
    message = digest(signing_preimage(tx))
    actual, signature = signer(key, message)
    require(actual == pk and len(signature) == SIGNATURE_BYTES * 2, 'unexpected signer output')
    proof[-1] = claim + pk + signature
    require(hashes(tx)['sigHash'] == message, 'signing hash changed')
    return tx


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
    tx = signed(sender, nonce, 'owner')
    raw = encode(tx)
    expected = hashes(tx)['txHash']
    proof = tx[4][0]
    proof[-1] = proof[-1][:-2] + f'{int(proof[-1][-2:], 16) ^ 1:02x}'
    for case, invalid in [('corrupt signature', tx), ('wrong key', signed(sender, nonce, 'other'))]:
        error = rpc('eth_sendRawTransaction', encode(invalid), reject=True)
        require(error['code'] == -32000 and 'validation prefix execution failed' in error['message'], error)
        print('rejected', case, error, flush=True)
        require(int(rpc('eth_getTransactionCount', sender, 'pending'), 16) == nonce, case)
    print('submitting', expected, flush=True)
    actual = frames.submit(raw, expected, nonce, sender)
    require(actual == expected, actual)
    frames.inclusion(actual, 3, sender, args.safe_port)


if __name__ == '__main__':
    main()
