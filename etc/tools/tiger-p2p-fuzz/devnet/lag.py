"""Samples the devnet heads twice a second and reports how far the follower and the stateless
node trail the sequencer.

Usage: lag.py OUT_CSV [SECONDS]      (sample)
       lag.py OUT_CSV --report [FROM_S]  (percentiles from FROM_S seconds into the run on)
"""

import json
import sys
import time
import urllib.request

NODES = {"seq": 9545, "fol": 9645, "sl": 9745}


def head(port):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []}).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{port}", body, {"content-type": "application/json"})
    try:
        return int(json.loads(urllib.request.urlopen(request, timeout=2).read())["result"], 16)
    except Exception:  # noqa: BLE001 - a node that does not answer is recorded as -1
        return -1


def report(path, start):
    rows = [line.split(",") for line in open(path).read().split("\n")[1:] if line]
    t0 = float(rows[0][0])
    for name, column in (("fol", 2), ("sl", 3)):
        lags = sorted(int(r[1]) - int(r[column]) for r in rows if float(r[0]) - t0 >= start and int(r[column]) >= 0)
        n = len(lags)
        pick = lambda p: lags[min(n - 1, n * p // 100)]  # noqa: E731
        print(f"{name}: {n} samples, lag behind seq in blocks p50 {pick(50)} p99 {pick(99)} max {lags[-1]} "
              f"(x200 ms: p50 {pick(50) * 200} p99 {pick(99) * 200} max {lags[-1] * 200} ms)")


def main():
    path = sys.argv[1]
    if len(sys.argv) > 2 and sys.argv[2] == "--report":
        report(path, float(sys.argv[3]) if len(sys.argv) > 3 else 0)
        return
    seconds = float(sys.argv[2]) if len(sys.argv) > 2 else float("inf")
    started = time.time()
    with open(path, "w") as out:
        out.write("time,seq,fol,sl\n")
        while time.time() - started < seconds:
            heads = [head(port) for port in NODES.values()]
            out.write(f"{time.time():.2f},{heads[0]},{heads[1]},{heads[2]}\n")
            out.flush()
            time.sleep(0.5)


if __name__ == "__main__":
    main()
