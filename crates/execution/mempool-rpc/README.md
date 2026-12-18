# `base-mempool-rpc`

The replica RPC of the Base mempool and the types on its wire: how the transaction ingress and
other replicas reach a replica's mempool. A validity transaction carries predicates and an
optional signature over them. The ingress can use this crate without a reth node.

## Replica wire format

`ReplicaTx` is the payload of the replica's insert endpoint, which takes the
transactions the ingress sends: the sender the ingress recovered, the EIP-2718 bytes, and the
predicates with their optional signature (`TransactionValidity`), flattened into the same JSON
object. Without predicates it encodes as `{"sender", "raw"}` alone.
`ValidityPredicate` is the RPC representation of a `SubmittedPredicate`.
`SendRawTransactionValidityOptions` is the user-facing form of the predicates, the second
parameter of `base_sendRawTransactionValidity`, shared by every server of that method.

## The new mempool on the replica RPC

`ReplicaApiImpl::new` takes the new mempool (`base-mempool-actor`) in its mode. The RPC holds
each transaction's predicates to `with_max_validity_predicates` and to its signature rollout
policy (`with_validity_signature_mode`), then hands it to the mempool with the predicates and
signature it carries (`Validity::from(&TransactionValidity)`).

`base_insertValidatedTransactionsV2(txs, gap)` answers only in `On`. Every replica processes the
whole batch, then reads the leadership probe (`with_leader`) once to choose its `InsertResponse`:

- `{"leader":[{"status":"held"}]}`: one `WireVerdict` per transaction, in order. A verdict is
  `held`, `refused` when the RPC, the check or the pool refused it, or `failed` when the mempool
  took no decision. The latter two carry `error`, the `SubmitError` the sender is to see (code,
  message, data), built once from the typed cause and passed on by the ingress as is.
- `{"follower":1}`: the number processed, including refusals and failures. A non-leading replica records the
  same metrics and events but builds no wire verdicts.

An empty batch probes leadership: `{"leader":[]}` or `{"follower":0}`. The call waits for all
answers, so the caller's requests in flight provide back-pressure. In `Off` it answers `-32002`.
A batch larger than `MAX_BATCH_TXS` (1,024 transactions, the most the ingress sends) is refused
with `-32602` before any check.
`gap: true` says the caller lost transactions for this replica
since its last delivered batch; the replica then asks for a reload of the other replicas' pools
(`Mempool::ask_reload`).

`base_mempoolPage(after)` serves a starting replica a page of a reloaded mempool: the
transactions whose hash is above `after`, by hash, until their JSON reaches
`MAX_MESSAGE_BYTES`, and `next`, where the next page starts. Off or not reloaded yet, it answers
`-32002`, so a starting replica never reloads another starting one. It hands out the whole pool:
this API must only be reachable by the other replicas and the ingress.

## Errors a sender sees

`SubmitError` is the one conversion from why a transaction was not held to its JSON-RPC error,
for the replica and the ingress alike. The code follows the Ethereum JSON-RPC API as reth answers
the same rule (`-32602` invalid params, `-32000` invalid input, `-32003` rejected, `-32002` no
decision known), the message is the refusal's, in the words wallets match where there is one
(`nonce too low`, `insufficient funds for gas * price + value`, `intrinsic gas too low`,
`replacement transaction underpriced`, `transaction underpriced`, `txpool is full`), and `data` is
a `RefusalData`: a camelCase `reason` with the values that decided it, quantities in hex, and the
position of a predicate as `index`. A refused predicate signature keeps the mempool-off answer:
its message, and its label string as `data`. An answer with no decision carries
`{"status": "unknown", "reason"}`.

## Signed validity predicates

The transaction signature does not cover its predicates: anyone holding the raw transaction
could add one that delays inclusion until a front-run lands. The sender signs them separately
(`validity_signature`), and `--validity-signature-mode off|verify-if-present|required` sets
what a node accepts. The ingress verifies a supplied signature; builders trust the ingress and
check only that a signature is present when the mode requires one, so
`base_insertValidatedTransactionsV2` must be reachable only by the ingress. Predicates are
protected only once every ingress and builder runs `required`: until then an intermediary can
strip a signature and send other, unsigned predicates.

### Wallet signing contract

Sign the EIP-712 digest returned by `ValidityAuthorization::signing_hash` using
`eth_signTypedData_v4` (not `personal_sign`). Submit the signature as
`validity_signature` alongside `validity` in the RPC options or replica payload.
It uses Alloy's signature JSON object (`r`, `s`, and `yParity` hex quantities).
The domain is `{ name: "Base Transaction Validity", version: "1", chainId }`;
`chainId` is the transaction's chain ID. There is no verifying contract.

```text
ValidityPredicate(uint8 kind,uint8 operator,address account,uint256 slot,uint256 mask,uint256 value)
ValidityAuthorization(bytes32 transactionHash,ValidityPredicate[] validity)
```

`transactionHash` hashes the complete signed EIP-2718 transaction envelope.
`kind` is balance = 0, storage = 1, block number = 2, flashblock index = 3, nonce = 4.
Flashblock-index predicates still decode but are rejected at ingress: Base no longer
builds flashblocks.
`operator` is `<` = 0, `<=` = 1, `=` = 2, `!=` = 3, `>` = 4, `>=` = 5.
Balance and nonce predicates use `account`; storage uses `account`, `slot`, and `mask`.
Nonce predicates read the account nonce, not the value of a Base transaction nonce channel.
Unused fields are zero; omitted storage masks become `U256::MAX`.
`ValidityPredicateKind` and `ValidityOperator` define these explicit wire IDs.
All fields participate in each predicate's EIP-712 struct hash. Sort the typed
predicates by their struct hashes in ascending byte order before signing.
Retain duplicates. Conjunction permutations produce the same digest; adding,
removing, or changing a predicate changes it. Evaluation uses its independent
cheap-first ordering and does not affect the signing contract.

Only sender-address secp256k1 authorization is supported; deposits and unprotected legacy
transactions have no chain-bound domain and cannot sign predicates. A holder can still submit
the signed transaction without its predicates.

`txpool.validity_signature.rejected{site,reason}` records bounded rejection reasons
at `ingress` and `builder`; the builder counts its predicate-count refusals in
`txpool.builder_rpc.txs_rejected{reason="too_many_predicates"}`.
`txpool.validity_signature.accepted{site,signature}` separates signed and unsigned
predicate sets. RPC signature errors carry
the same stable rejection reason in their `data` field.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
