#!/bin/bash
# Node launcher for base-tiger-chaos: launch.sh <name> <datadir>. genesis.json, jwt.hex and
# launch.env (PORT_OFFSET, TIGER_BIN, BASE_NODE_BIN, TIGER_EXTRA, BASE_EXTRA) are in the datadir's parent.
#   tiger    tiger on <datadir>; BASE_DIFF_FAULT becomes TIGER_FAULT.
#   base     base-reth on <datadir> (recording), ports 18545/18551 + PORT_OFFSET.
#   handoff  base-reth on a copy of tiger's datadir, ports 19545/19551 + PORT_OFFSET.
#   tigercl  tiger --cl on <datadir> following a live devnet (CL_ARGS in launch.env).
#   oracle   base-reth on a copy of the recording's final datadir (a stateless tiger's upstream),
#            ports 20545/20551 + PORT_OFFSET. BASE_DIFF_STATELESS="<url> <block>" makes tiger stateless.
set -e
name=$1; dir=$2; root=$(dirname "$dir")
[ -f "$root/launch.env" ] && . "$root/launch.env"
O=${PORT_OFFSET:-200}
G=$root/genesis.json; J=$root/jwt.hex
base() {
  [ -d "$dir/db" ] || "$BASE_NODE_BIN" init --chain "$G" --datadir "$dir" >/dev/null 2>&1
  exec "$BASE_NODE_BIN" node --chain "$G" --datadir "$dir" --http --http.addr 127.0.0.1 --http.port $(($1+O)) \
    --http.api eth,net,web3,debug --authrpc.addr 127.0.0.1 --authrpc.port $(($2+O)) --authrpc.jwtsecret "$J" \
    --rpc.eth-proof-window 100000 --disable-discovery --port $(($3+O)) --ipcdisable ${BASE_EXTRA:-}
}
case $name in
  base) base 18545 18551 30313 ;;
  handoff) base 19545 19551 30333 ;;
  oracle) base 20545 20551 30343 ;;
  tiger)
    if [ -n "${BASE_DIFF_FAULT:-}" ]; then export TIGER_FAULT=$BASE_DIFF_FAULT; echo "launch: TIGER_FAULT=$TIGER_FAULT" >&2; fi
    # TIGER_PRELOAD (e.g. slowpwrite.so) is preloaded into tiger only.
    if [ -n "${TIGER_PRELOAD:-}" ]; then export LD_PRELOAD=$TIGER_PRELOAD; fi
    S=""; if [ -n "${BASE_DIFF_STATELESS:-}" ]; then set -- $BASE_DIFF_STATELESS; S="--stateless.upstream $1 --stateless.start $2"; fi
    exec "$TIGER_BIN" node --chain "$G" --datadir "$dir" --http --http.addr 127.0.0.1 --http.port $((28545+O)) \
      --http.api eth,net,web3,debug --authrpc.addr 127.0.0.1 --authrpc.port $((28551+O)) --authrpc.jwtsecret "$J" \
      --rpc.eth-proof-window 100000 --disable-discovery --port $((30323+O)) $S ${TIGER_EXTRA:-} ;;
  tigercl)
    # tiger with its embedded CL on a live devnet: CL_ARGS (launch.env) carries the chain, ports,
    # devnet configs, L1 endpoints and peers; the safe-head database lives in the datadir.
    if [ -n "${BASE_DIFF_FAULT:-}" ]; then export TIGER_FAULT=$BASE_DIFF_FAULT; echo "launch: TIGER_FAULT=$TIGER_FAULT" >&2; fi
    # stateless.env (written by cl-chaos --stateless-upstream) makes it stateless: CL_STATELESS.
    # SAFEDB_PATH (launch.env) moves the safe-head database, e.g. onto its own tmpfs.
    [ -f "$root/stateless.env" ] && . "$root/stateless.env"
    exec "$TIGER_BIN" node --datadir "$dir" --safedb.path "${SAFEDB_PATH:-$dir/cl/safedb}" $CL_ARGS ${CL_STATELESS:-} ;;
  *) echo "unknown node $name" >&2; exit 1 ;;
esac
