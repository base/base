# JSON-RPC proxy that forwards to an upstream and logs each method name, one per line.
# With a fourth argument, a reference RPC (base-reth), it also sends every request there and
# appends each response that differs to <log>.diff as one JSON line {method, params, upstream,
# reference}. Witness lists compare as sets (their order is not part of the API). At most
# REFERENCE_WORKERS (4) replays run at once and REFERENCE_QUEUE (64) wait: the reference may be the
# devnet's sequencer, and replaying a stateless catch-up's witnesses unbounded overloads it. A
# comparison that finds the queue full is dropped and counted in <log>.dropped.
# FINALIZED_IS_LATEST=1 answers the `finalized` block tag with `latest`: a devnet without a batcher
# never finalizes, and a stateless tiger starts only at a block its upstream has finalized.
import http.server, json, os, queue, sys, threading, urllib.request
listen, upstream, log = int(sys.argv[1]), sys.argv[2], sys.argv[3]
reference = sys.argv[4] if len(sys.argv) > 4 else None
finalized_is_latest = os.environ.get('FINALIZED_IS_LATEST') == '1'

def post(url, body):
    return urllib.request.urlopen(urllib.request.Request(url, body, {'content-type': 'application/json'})).read()

def normalize(method, result):
    if method.startswith('debug_executionWitness') and isinstance(result, dict):
        return {k: sorted(v) if isinstance(v, list) else v for k, v in result.items()}
    return result

class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers['content-length']))
        reqs = []
        try:
            req = json.loads(body); reqs = req if isinstance(req, list) else [req]
            if finalized_is_latest:
                for r in reqs:
                    if r.get('method') == 'eth_getBlockByNumber' and r.get('params', [None])[0] == 'finalized':
                        r['params'][0] = 'latest'
                body = json.dumps(req).encode()
            with open(log, 'a') as f:
                for r in reqs: f.write(r.get('method', '?') + '\n')
        except Exception: pass
        resp = post(upstream, body)
        self.send_response(200); self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(resp))); self.end_headers(); self.wfile.write(resp)
        if reference and reqs:
            try:
                replays.put_nowait((body, reqs, resp))
            except queue.Full:
                global dropped
                with dropped_lock:
                    dropped += 1
                    with open(log + '.dropped', 'w') as f: f.write(f'{dropped}\n')
    def log_message(self, *a): pass

def compare(body, reqs, resp):
    try:
        ours = json.loads(resp); ours = ours if isinstance(ours, list) else [ours]
        theirs = json.loads(post(reference, body)); theirs = theirs if isinstance(theirs, list) else [theirs]
        by_id = {r.get('id'): r for r in theirs}
        with open(log + '.diff', 'a') as f:
            for r, o in zip(reqs, ours):
                t = by_id.get(o.get('id'), {})
                m = r.get('method', '?')
                a = normalize(m, o.get('result', o.get('error')))
                b = normalize(m, t.get('result', t.get('error')))
                if a != b:
                    f.write(json.dumps({'method': m, 'params': r.get('params'), 'upstream': o, 'reference': t}) + '\n')
    except Exception as e:
        with open(log + '.diff', 'a') as f: f.write(json.dumps({'proxy_error': str(e)}) + '\n')

def replay_worker():
    while True:
        compare(*replays.get())

replays = queue.Queue(maxsize=int(os.environ.get('REFERENCE_QUEUE', '64')))
dropped, dropped_lock = 0, threading.Lock()
for _ in range(int(os.environ.get('REFERENCE_WORKERS', '4'))):
    threading.Thread(target=replay_worker, daemon=True).start()
http.server.ThreadingHTTPServer(('127.0.0.1', listen), H).serve_forever()
