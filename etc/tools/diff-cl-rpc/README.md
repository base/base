# `base-diff-cl-rpc`

Differential fuzzing of a consensus node's (CL's) JSON-RPC, safe-head database and crash
recovery, with base-consensus as the reference. It is built to compare tiger's embedded consensus
layer (`tiger node --cl`) with base-consensus. Until that runs, it compares base-consensus with
itself as a self-check. The nodes follow the same live chain: the repository's docker devnet in
Everest mode, where Denim activates at block 25 and Everest at block 100.

## Commands

- `rpc --node ref=CL,EL --node other=CL,EL [--l1 ADDR] --out DIR`: the live RPC campaign. Every
  case goes to all nodes at the same moment, and each answer is compared with the first node's
  answer: HTTP status, media type and the full JSON-RPC envelope, including error codes and
  messages. Cases cover every method base-consensus registers: `optimism_*`, `base_*`,
  `opp2p_*`, `admin_*`, `dev_*`, `healthz`, and the subscription names over HTTP. Each method
  gets valid, edge and malformed parameters, plus raw transport cases (malformed envelopes,
  batches, ids, HTTP methods, paths, headers, body sizes, the `GET /` and `GET /healthz`
  health checks). Comparison classes:
  - head-dependent answers are retried for up to 10 s before they count as a divergence;
  - peer- and identity-dependent answers are compared by structure only;
  - state-changing calls (block lists, recover mode) are sent once to every node, so the nodes'
    state stays the same.

  Periodic checks:
  - `optimism_syncStatus` across the nodes: heads on the reference chain and L1 references on
    the L1 chain, with lag tracked;
  - within each node, the execution node's `safe`/`finalized` blocks against the consensus heads;
  - the whole safe-head database, read through `optimism_safeHeadAtL1Block` over the settled L1
    range;
  - scheduled `admin_resetDerivationPipeline` on every node, which exercises the safe-head
    database's reset path.

  Divergences are grouped by signature, minimized (members, parameters and batch items dropped
  while the nodes still disagree), and written to `DIR/findings/NNNN/finding.json`, with totals in
  `DIR/summary.json`.
- `chaos --reference ref=CL,EL --target t=CL,EL --launch SCRIPT --kind base|tiger --datadir D
  --offset O --out DIR [--full-disk] [--dump-cmd 'tiger cl dump']`: runs the target through
  `SCRIPT KIND D O` and applies one action per round:
  - SIGKILL;
  - SIGTERM;
  - SIGTERM, then SIGKILL up to 1.5 s later;
  - SIGKILL during reopening, up to three times;
  - a full disk, where a ballast file leaves 1 `MiB` free for 10 to 120 s, or a third of the time 5 to 15 minutes.

  Checks:
  - every safe-head entry served before a crash is in the offline database dump afterwards;
  - safe and finalized heads never go back within a process lifetime, nor across a clean stop;
  - after reopening, the heads are on the reference chain and the execution and consensus heads
    agree;
  - the target converges to the reference's heads, safe-head entries and output roots within
    the deadline.

  Regressions of the safe and finalized heads across crashes are counted as observations, to
  compare against base-consensus's own profile.

Safe-head differences fall into classes that are counted but are not findings:
- `pre-join`: keys below the later of the two nodes' join points. A node's join point is the
  lowest L1 key it ever held a real entry for, and a node has no history from before it started
  or caught up by execution-layer sync. Join points never move up, so a node that later loses
  entries is still caught.
- `reset-anchor`: the entry a reset writes at its safe head's L1 origin; `reset-gap`: the other node's entry for that same reset head, which the reset deleted and re-derivation does not write again.
- classes added by the optional command in `DIFF_CL_CLASSIFIER`. It reads
  `{"left":{"name","entries"},"right":{...},"keys":[...]}` on stdin and prints
  `{"expected":{"<class>":[keys]}}`.

- `dump-redb --safedb F [--checkpoint F]`: base-consensus's redb databases as JSON, in the
  schema shared with `tiger cl dump`:
  `{"safedb":[{"l1Number","l1Hash","l2Number","l2Hash"}...], "checkpoints":{"safe","finalized"}, "meta":{}}`.
- `dump-live --node n=CL,EL --to N`: a live node's safe-head entries over RPC.
