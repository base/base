#!/usr/bin/env python3
"""Compares tiger's proofs history with base-reth's on the same chain.

Sends the same `eth_getProof` and `debug_executionWitness` requests to a tiger node and a base-reth
node, both with `--proofs-history`, at blocks spread over the window both hold, and reports every
difference and each node's latency. Accounts and slots come from tiger's `prestateTracer` of each
sampled block, so the reference node only answers the compared requests, one at a time.

`eth_getProof` results must be byte-identical. Witness node lists follow base-reth's HashMap
order, so `state`, `codes` and `keys` compare as sets and `headers` as lists.

usage: compare.py --tiger URL --reth URL [--blocks 200] [--witnesses 40] [--pause 0.05]
"""

import argparse, json, random, statistics, sys, time, urllib.request


def call(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(url, body, {"Content-Type": "application/json"})
    started = time.monotonic()
    with urllib.request.urlopen(request, timeout=300) as response:
        raw = response.read()
    elapsed = time.monotonic() - started
    reply = json.loads(raw)
    # The result (or error) as the server serialized it, for a byte comparison.
    key = "result" if "result" in reply else "error"
    return json.dumps(reply[key], separators=(",", ":")), reply.get(key), elapsed


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tiger", required=True)
    parser.add_argument("--reth", required=True)
    parser.add_argument("--blocks", type=int, default=200)
    parser.add_argument("--witnesses", type=int, default=40)
    parser.add_argument("--pause", type=float, default=0.05, help="seconds between reference calls")
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()
    random.seed(args.seed)

    windows = [call(url, "debug_proofsSyncStatus", [])[1] for url in (args.tiger, args.reth)]
    low = max(w["earliest"] for w in windows)
    high = min(w["latest"] for w in windows)
    print(f"windows tiger={windows[0]} reth={windows[1]}; comparing blocks {low}..{high}")
    blocks = sorted(random.sample(range(low + 1, high + 1), args.blocks))
    witness_blocks = set(random.sample(blocks, min(args.witnesses, len(blocks))))

    latency = {"tiger proof": [], "reth proof": [], "tiger witness": [], "reth witness": []}
    compared = {"proof": 0, "witness": 0}
    diffs = []
    for number in blocks:
        tag = hex(number)
        _, prestate, _ = call(args.tiger, "debug_traceBlockByNumber", [tag, {"tracer": "prestateTracer"}])
        touched = {}
        for tx in prestate or []:
            for address, account in (tx.get("result") or {}).items():
                touched.setdefault(address, set()).update((account.get("storage") or {}).keys())
        picks = random.sample(sorted(touched), min(6, len(touched)))
        # One absent account and one absent slot each block.
        picks.append("0x%040x" % random.getrandbits(160))
        for address in picks:
            slots = sorted(touched.get(address, ()))
            slots = random.sample(slots, min(8, len(slots))) + ["0x%064x" % random.getrandbits(256)]
            # The block itself and an older block inside the window.
            for at in (number, random.randint(low, number)):
                params = [address, slots, hex(at)]
                tiger_raw, _, tiger_time = call(args.tiger, "eth_getProof", params)
                reth_raw, _, reth_time = call(args.reth, "eth_getProof", params)
                time.sleep(args.pause)
                compared["proof"] += 1
                latency["tiger proof"].append(tiger_time)
                latency["reth proof"].append(reth_time)
                if tiger_raw != reth_raw:
                    diffs.append({"method": "eth_getProof", "params": params, "tiger": tiger_raw, "reth": reth_raw})
        if number in witness_blocks:
            _, tiger_witness, tiger_time = call(args.tiger, "debug_executionWitness", [tag])
            _, reth_witness, reth_time = call(args.reth, "debug_executionWitness", [tag])
            time.sleep(args.pause)
            compared["witness"] += 1
            latency["tiger witness"].append(tiger_time)
            latency["reth witness"].append(reth_time)
            same = isinstance(tiger_witness, dict) and isinstance(reth_witness, dict) and all(
                set(tiger_witness.get(field, [])) == set(reth_witness.get(field, []))
                for field in ("state", "codes", "keys")
            ) and tiger_witness.get("headers") == reth_witness.get("headers")
            if not same:
                diffs.append({"method": "debug_executionWitness", "params": [tag], "tiger": tiger_witness, "reth": reth_witness})
        print(f"block {number}: {compared}, {len(diffs)} differences", flush=True)

    for name, times in latency.items():
        if times:
            times.sort()
            p90 = times[int(len(times) * 0.9)]
            print(f"{name}: n={len(times)} p50={statistics.median(times) * 1e3:.1f}ms p90={p90 * 1e3:.1f}ms max={times[-1] * 1e3:.1f}ms")
    print(f"compared {compared}; {len(diffs)} differences")
    with open("proofs_compare_diffs.json", "w") as out:
        json.dump(diffs, out, indent=1)
    sys.exit(1 if diffs else 0)


if __name__ == "__main__":
    main()
