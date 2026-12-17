#!/usr/bin/env python3
"""Write the EIP-2718 bytes of every user transaction in a run of Base blocks, one hex line each.

    etc/scripts/local/capture-raw-txs.py --blocks 4 \
        --out crates/execution/tx-forwarding/testdata/mainnet_txs.hex

Deposit transactions are skipped: they come from L1 and never travel the mempool path. The RPC
must serve eth_getRawTransactionByBlockNumberAndIndex, which mainnet.base.org rejects.
"""

import argparse
import json
import urllib.request

DEPOSIT_PREFIX = "0x7e"


def call(rpc, requests):
    body = json.dumps(requests).encode()
    request = urllib.request.Request(
        rpc, body, {"content-type": "application/json", "user-agent": "capture-raw-txs"}
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        replies = json.load(response)
    replies = replies if isinstance(replies, list) else [replies]
    replies.sort(key=lambda reply: reply["id"])
    for reply in replies:
        if "error" in reply:
            raise SystemExit(f"rpc error: {reply['error']}")
    return [reply["result"] for reply in replies]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--rpc", default="https://base-rpc.publicnode.com")
    parser.add_argument("--blocks", type=int, default=4, help="consecutive blocks to capture")
    parser.add_argument("--end", type=int, help="last block (default: latest - 10)")
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    end = args.end
    if end is None:
        end = int(call(args.rpc, [{"jsonrpc": "2.0", "id": 0, "method": "eth_blockNumber"}])[0], 16) - 10
    raws = []
    for number in range(end - args.blocks + 1, end + 1):
        block = hex(number)
        count_request = {
            "jsonrpc": "2.0",
            "id": 0,
            "method": "eth_getBlockTransactionCountByNumber",
            "params": [block],
        }
        count = int(call(args.rpc, [count_request])[0], 16)
        for start in range(0, count, 100):
            requests = [
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "eth_getRawTransactionByBlockNumberAndIndex",
                    "params": [block, hex(index)],
                }
                for index in range(start, min(start + 100, count))
            ]
            raws += [raw for raw in call(args.rpc, requests) if not raw.startswith(DEPOSIT_PREFIX)]
    with open(args.out, "w") as out:
        out.write(f"# Base mainnet blocks {end - args.blocks + 1}..={end}, user transactions\n")
        for raw in raws:
            out.write(raw[2:] + "\n")
    print(f"wrote {len(raws)} transactions from blocks {end - args.blocks + 1}..={end} to {args.out}")


if __name__ == "__main__":
    main()
