# `base-mempool-rpc`

The replica RPC of the Base mempool and the types on its wire: how the transaction ingress and
the other mempool replicas (sequencers and shadow builders) reach a replica's mempool, and the validity
predicates (state conditions a transaction waits on) with the sender signature that authorizes
them. It does not depend on reth, so the ingress can use it without a node.

## Replica wire format

`ReplicaTx` is the payload of the replica's insert endpoint, which takes the
transactions the ingress sends: the sender the ingress recovered, the EIP-2718 bytes, and the
validity predicates with their signature (`TransactionValidity`), flattened into the same JSON
object. Without predicates it encodes as `{"sender", "raw"}` alone.
`SendRawTransactionValidityOptions` is the user-facing form of the predicates, the second
parameter of `base_sendRawTransactionValidity`, shared by every server of that method.

## The new mempool on the replica RPC

`ReplicaApiImpl::new` takes the new mempool (`base-mempool-actor`) in its mode. The RPC holds
each transaction's predicates to `with_max_validity_predicates` and to its signature rollout
policy (`with_validity_signature_mode`), then hands it to the mempool with the predicates and
signature it carries (`Validity::from(&TransactionValidity)`).

`base_insertValidatedTransactionsV2(txs, gap)` answers only in `On`, with an `InsertResponse`:
`leader`, whether this replica's sequencer leads as the leadership probe last read it
(`with_leader`), and one `WireVerdict` per transaction, `{"status": "held"}`, or `notNow` or
`final` with its `reason`. What the RPC's own checks refuse is `final`. The call returns once
the mempool answered every transaction, so its caller's requests in flight are the
back-pressure. An empty batch answers only `leader`. In `Off` it answers `-32002`. A batch of
more than `MAX_BATCH_TXS` (1,024) transactions, the most the ingress sends, is refused with
`-32602` before any check.
`gap: true` says the caller lost transactions for this replica
since its last delivered batch; the replica then asks for a reload of the other replicas' pools
(`Mempool::ask_reload`).

`base_mempoolPage(after)` serves a starting replica a page of a reloaded mempool: the
transactions whose hash is above `after`, by hash, until their JSON reaches
`MAX_MESSAGE_BYTES`, and `next`, where the next page starts. Off or not reloaded yet, it answers
`-32002`, so a starting replica never reloads another starting one. It hands out the whole pool:
this API must only be reachable by the other replicas and the ingress.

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
transactions have no chain-bound domain and cannot sign predicates. A holder can still strip
the whole sidecar and submit the transaction without it.

`txpool.validity_signature.rejected{site,reason}` records bounded rejection reasons
at `ingress` and `builder`; the builder counts its predicate-count refusals in
`txpool.builder_rpc.txs_rejected{reason="too_many_predicates"}`.
`txpool.validity_signature.accepted{site,signature}` separates signed and unsigned
sidecars to help operators assess migration readiness. RPC signature errors carry
the same stable rejection reason in their `data` field.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
