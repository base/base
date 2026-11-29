# JSON-RPC proxy that forwards to an upstream and logs each method name, one per line.
# With a fourth argument, a reference RPC (base-reth), it also sends every request there and
# appends each response that differs to <log>.diff as one JSON line {method, params, upstream,
# reference}. Witness lists compare as sets (their order is not part of the API).
import http.server, json, sys, urllib.request
listen, upstream, log = int(sys.argv[1]), sys.argv[2], sys.argv[3]
reference = sys.argv[4] if len(sys.argv) > 4 else None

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
            with open(log, 'a') as f:
                for r in reqs: f.write(r.get('method', '?') + '\n')
        except Exception: pass
        resp = post(upstream, body)
        self.send_response(200); self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(resp))); self.end_headers(); self.wfile.write(resp)
        if reference and reqs:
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
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(('127.0.0.1', listen), H).serve_forever()
