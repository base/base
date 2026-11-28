"""Storage-heavy transaction load for the LOAD=1 devnet, to fill blocks and grow witnesses.

Usage: spam.py RPC_URL KEYS_FILE [SECONDS]

Each transaction calls the genesis contract at 0x5ba0...01 with (seed, n): it reads and
increments the n storage slots keccak(seed, n), keccak(seed, n - 1), ..., keccak(seed, 1). A
fifth of the transactions use a new seed (n new slots), the rest a random earlier seed, so the
contract's storage grows and every block reads and rewrites many existing slots spread over a
large trie, which is what makes witnesses large. Each of the 16 accounts keeps at most
IN_FLIGHT transactions pending, so the sequencer's pool always holds more than a block's worth.
Needs eth_account (for example in a uv venv).
"""

import json
import random
import sys
import time
import urllib.request

from eth_account import Account
from eth_utils import to_checksum_address

CONTRACT = to_checksum_address("0x5ba0000000000000000000000000000000000001")
CHAIN_ID = 84539
SLOTS_PER_TX = 100
IN_FLIGHT = 6
NEW_SEED_PERCENT = 20
# Gas limits from the contract's cost per slot: a new slot is a cold SLOAD and a zero-to-nonzero
# SSTORE (about 22.2k), an existing one a cold SLOAD and a nonzero rewrite (about 5.1k), plus the
# loop and the 21k intrinsic cost, with headroom.
GAS_NEW_SEED = 21_000 + SLOTS_PER_TX * 23_000 + 10_000
GAS_OLD_SEED = 21_000 + SLOTS_PER_TX * 5_600 + 10_000


def rpc(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(url, body, {"content-type": "application/json"})
    reply = json.loads(urllib.request.urlopen(request, timeout=10).read())
    if "error" in reply:
        raise RuntimeError(f"{method}: {reply['error']}")
    return reply["result"]


def main():
    url, keys_file = sys.argv[1], sys.argv[2]
    seconds = float(sys.argv[3]) if len(sys.argv) > 3 else float("inf")
    accounts = [Account.from_key(line.strip()) for line in open(keys_file) if line.strip()]
    nonces = {a.address: int(rpc(url, "eth_getTransactionCount", [a.address, "pending"]), 16) for a in accounts}
    seeds = 0
    sent = failed = 0
    started = last_report = time.time()
    rng = random.Random(1)
    while time.time() - started < seconds:
        base_fee = int(rpc(url, "eth_getBlockByNumber", ["latest", False])["baseFeePerGas"], 16)
        for account in accounts:
            included = int(rpc(url, "eth_getTransactionCount", [account.address, "latest"]), 16)
            while nonces[account.address] - included < IN_FLIGHT:
                if seeds == 0 or rng.randrange(100) < NEW_SEED_PERCENT:
                    seed, seeds, gas = seeds, seeds + 1, GAS_NEW_SEED
                else:
                    seed, gas = rng.randrange(seeds), GAS_OLD_SEED
                data = "0x" + seed.to_bytes(32, "big").hex() + SLOTS_PER_TX.to_bytes(32, "big").hex()
                try:
                    tx = {
                        "chainId": CHAIN_ID,
                        "nonce": nonces[account.address],
                        "to": CONTRACT,
                        "data": data,
                        "gas": gas,
                        "maxFeePerGas": base_fee * 3 + 10**9,
                        "maxPriorityFeePerGas": 10**9,
                        "value": 0,
                        "type": 2,
                    }
                    raw = account.sign_transaction(tx).raw_transaction
                    rpc(url, "eth_sendRawTransaction", ["0x" + raw.hex()])
                    nonces[account.address] += 1
                    sent += 1
                except Exception as error:  # noqa: BLE001 - keep the load running, count the failure
                    failed += 1
                    if failed % 50 == 1:
                        print(f"spam: send failed: {error}", flush=True)
                    nonces[account.address] = int(rpc(url, "eth_getTransactionCount", [account.address, "pending"]), 16)
                    break
        if time.time() - last_report >= 30:
            last_report = time.time()
            block = rpc(url, "eth_getBlockByNumber", ["latest", False])
            print(
                f"spam: t={time.time() - started:.0f}s sent {sent} failed {failed} seeds {seeds} "
                f"block {int(block['number'], 16)} gas {int(block['gasUsed'], 16)}/{int(block['gasLimit'], 16)} "
                f"txs {len(block['transactions'])}",
                flush=True,
            )
        time.sleep(0.1)


if __name__ == "__main__":
    main()
