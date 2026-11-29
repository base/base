# Compares debug_executionWitness of two nodes (tiger and base-reth) block by block, and locates
# every node only one of them has in the parent block's tries: which trie (the account trie, or
# the storage trie of an account), its nibble path, its kind, and its parent's kind.
#
#   python3 witness-diff.py <tiger-rpc> <reth-rpc> <block> [<block> ...]
#
# Needs the `rlp` and `eth_utils` (or `pycryptodome`) packages. Prints one line per differing node
# and a summary; exits 1 when any state set differs.
import json, sys, urllib.request

import rlp

try:
    from eth_utils import keccak
except ImportError:
    from Crypto.Hash import keccak as _k

    def keccak(data):
        return _k.new(digest_bits=256, data=data).digest()


def rpc(url, method, params):
    body = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}).encode()
    request = urllib.request.Request(url, body, {'content-type': 'application/json'})
    answer = json.loads(urllib.request.urlopen(request, timeout=300).read())
    if 'error' in answer:
        raise RuntimeError(f'{url} {method}: {answer["error"]}')
    return answer['result']


def nibbles(data):
    return data.hex()


def hex_prefix(path):
    """(nibbles, is_leaf) of a hex-prefix encoded path."""
    n = nibbles(path)
    flag = int(n[0], 16)
    return (n[2:] if flag % 2 == 0 else n[1:]), flag >= 2


def kind(node):
    if not isinstance(node, list):
        return 'empty'
    if len(node) == 17:
        return 'branch(' + ''.join(f'{i:x}' for i, c in enumerate(node[:16]) if c) + ')'
    return ('leaf' if hex_prefix(node[0])[1] else 'extension') + ' ' + hex_prefix(node[0])[0][:16]


def walk(pool, child, trie, prefix, where, parent):
    """Records every node reachable from `child` (a hash, or an embedded node) in `where`."""
    if isinstance(child, list):  # embedded node (under 32 bytes): a witness may list it on its own
        node = child
        where.setdefault(keccak(rlp.encode(child)), (trie, prefix, parent))
    else:
        if len(child) != 32 or child not in pool:
            return
        where[child] = (trie, prefix, parent)
        node = rlp.decode(pool[child])
    if not isinstance(node, list):
        return
    if len(node) == 17:
        for i, c in enumerate(node[:16]):
            if c:
                walk(pool, c, trie, prefix + f'{i:x}', where, kind(node))
    elif len(node) == 2:
        rest, leaf = hex_prefix(node[0])
        if not leaf:
            walk(pool, node[1], trie, prefix + rest, where, kind(node))
        elif trie == 'account':
            account = rlp.decode(node[1])
            walk(pool, account[2], prefix + rest, '', where, 'account leaf')


def slot_ops(url, block):
    """{hashed address: {hashed slot: [operations]}} from `url`'s prestate traces of `block`: the
    first read with its value (default mode), then each transaction's write (diffMode). A slot a
    transaction writes and restores shows as a read only."""
    config = {'tracer': 'prestateTracer', 'tracerConfig': {'disableCode': True}}
    reads = rpc(url, 'debug_traceBlockByNumber', [hex(block), config])
    config['tracerConfig']['diffMode'] = True
    diffs = rpc(url, 'debug_traceBlockByNumber', [hex(block), config])
    ops = {}

    def entry(address, slot):
        account = ops.setdefault(keccak(bytes.fromhex(address[2:])).hex(), {})
        return account, keccak(bytes.fromhex(slot[2:])).hex()

    short = lambda value: hex(int(value, 16)) if value not in (None, 'absent') else 'absent'
    for tx, trace in enumerate(reads):
        for address, account in trace['result'].items():
            for slot, value in account.get('storage', {}).items():
                ops_of, key = entry(address, slot)
                if key not in ops_of:
                    ops_of[key] = [f'read {short(value)} (tx {tx})']
    for tx, trace in enumerate(diffs):
        pre, post = trace['result']['pre'], trace['result']['post']
        for address in set(pre) | set(post):
            slots = set(pre.get(address, {}).get('storage', {})) | set(post.get(address, {}).get('storage', {}))
            for slot in slots:
                before = pre.get(address, {}).get('storage', {}).get(slot, 'absent')
                after = post.get(address, {}).get('storage', {}).get(slot, 'absent')
                ops_of, key = entry(address, slot)
                ops_of.setdefault(key, []).append(f'tx {tx}: {short(before)} -> {short(after)}')
    return ops


def diff(tiger, reth, block):
    a = rpc(tiger, 'debug_executionWitness', [hex(block)])
    b = rpc(reth, 'debug_executionWitness', [hex(block)])
    root = bytes.fromhex(rpc(reth, 'eth_getBlockByNumber', [hex(block - 1), False])['stateRoot'][2:])
    ours = {bytes.fromhex(n[2:]) for n in a['state']}
    theirs = {bytes.fromhex(n[2:]) for n in b['state']}
    pool = {keccak(n): n for n in ours | theirs}
    where = {}
    walk(pool, root, 'account', '', where, None)
    addresses = {keccak(bytes.fromhex(k[2:])).hex(): k for k in a['keys'] + b['keys'] if len(k) == 42}
    lines = []
    ops = None
    for side, nodes in (('reth-only', theirs - ours), ('tiger-only', ours - theirs)):
        for n in sorted(nodes):
            owner, path, parent = where.get(keccak(n), ('unreached', '?', None))
            trie = owner
            if owner not in ('account', 'unreached'):
                trie = 'storage of ' + addresses.get(owner, '0x' + owner[:16] + '…(hashed)')
            lines.append(f'{block} {side:10} {len(n):4}B {kind(rlp.decode(n)):28} in {trie} at {path!r}'
                         f' (depth {len(path)}) under {parent} rlp 0x{n.hex()}')
            if owner not in ('account', 'unreached'):
                ops = ops if ops is not None else slot_ops(reth, block)
                # The slots under the nearest ancestor that has any: a node beside the touched
                # path (a collapse sibling) has them one or more levels up.
                near, prefix = {}, path
                while not near and prefix and len(path) - len(prefix) < 4:
                    prefix = prefix[:-1]
                    near = {k: v for k, v in ops.get(owner, {}).items() if k.startswith(prefix)}
                for key, op in sorted(near.items()):
                    lines.append(f'{block}     slot hashed {key[:16]}… (under {prefix!r}) ' + '; '.join(op))
                if not near:
                    lines.append(f'{block}     no slot of this account within 4 levels above {path!r}')
    for field in ('codes', 'keys', 'headers'):
        if set(a[field]) != set(b[field]):
            lines.append(f'{block} {field} differ as sets')
    return lines


def main():
    tiger, reth, blocks = sys.argv[1], sys.argv[2], [int(x, 0) for x in sys.argv[3:]]
    differing = 0
    for block in blocks:
        try:
            lines = diff(tiger, reth, block)
        except Exception as error:  # one block's RPC failure should not end the sweep
            print(f'{block} error {error}')
            continue
        differing += bool(lines)
        for line in lines:
            print(line)
    print(f'{len(blocks)} blocks, {differing} with differing witnesses')
    sys.exit(1 if differing else 0)


if __name__ == '__main__':
    main()
