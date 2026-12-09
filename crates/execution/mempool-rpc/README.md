# `base-mempool-rpc`

The builder RPC of the Base mempool and the types on its wire: how the transaction ingress and
the other mempool copies (sequencers and observers) reach a copy's mempool, and the validity
predicates (state conditions a transaction waits on) with the sender signature that authorizes
them. It does not depend on reth, so the ingress can use it without a node.

## Builder wire format

`ValidatedTransaction` is the payload of the builder's insert endpoint, which takes the
transactions the ingress sends: the sender the ingress recovered, the EIP-2718 bytes, and the
validity predicates with their signature (`TransactionValidity`), flattened into the same JSON
object. Without predicates it encodes as `{"sender", "raw"}` alone.
`SendRawTransactionValidityOptions` is the user-facing form of the predicates, the second
parameter of `base_sendRawTransactionValidity`, shared by every server of that method.

## The new mempool on the builder RPC

`BuilderApiImpl::new` takes the new mempool (`base-mempool-actor`) in its mode. The RPC holds
each transaction's predicates to `with_max_validity_predicates` and to its signature rollout
policy (`with_validity_signature_mode`), then hands it to the mempool with the predicates and
signature it carries (`Validity::from(&TransactionValidity)`).

`base_insertValidatedTransactionsV2(txs, gap)` answers only in `On`, with an `InsertResponse`:
`leader`, whether this copy's sequencer leads as the leadership probe last read it
(`with_leader`), and one `WireVerdict` per transaction, `{"status": "held"}`, or `notNow` or
`final` with its `reason`. What the RPC's own checks refuse is `final`. It waits for room in
the mempool's checks instead of answering busy, so its caller's requests in flight are the
back-pressure. An empty batch answers only `leader`. In `Off` it answers `-32002`.
`gap: true` says the caller lost transactions for this copy
since its last delivered batch; the copy then asks for a reload of its peers' pools
(`Mempool::ask_reload`), and so it does when it answers a transaction `notNow` for a reason of
its own (busy, a failed state read, a head that kept moving), which no caller resends to a copy
that does not lead.

`base_mempoolSnapshot(after, limit)` serves a page of the mempool, in `On`, once
it is loaded (`Mempool::is_loaded`), to a starting copy that loads it: the transactions of the
senders above `after`, by sender, each sender's in admission order, as
`ValidatedTransaction` (`TransactionValidity::from(&Validity)` is the inverse of
`Validity::from(&TransactionValidity)`), whole senders until at least `limit` transactions (at most
`MAX_SNAPSHOT_PAGE`) or `MAX_SNAPSHOT_PAGE_BYTES` of encodings (far below the cap reth
puts on a response), and `next`, where the next page starts. Off or not loaded yet, it answers
`-32002`, so a starting copy never loads another starting one, itself included. It hands out
the whole pool: this API must only be reachable by the other copies and the ingress.

## Signed validity predicates

`TransactionValidity` carries off-chain predicates separately from the signed Ethereum
transaction. The transaction signature alone does **not** authorize those predicates.
Anyone holding the raw transaction can otherwise add a state predicate that delays
inclusion until their front-run has changed a pool's reserves. This can aid a sandwich
within the user's on-chain slippage limit; it does not change their signed calldata.

Use the shared `--validity-signature-mode off|verify-if-present|required` option
on the ingress and builders. It defaults to `off` (the ingress: `verify-if-present`): unsigned and signed
predicates are accepted without signature verification. Supplied signatures, even invalid
ones, are passed on to the builders; malformed wire encodings and invalid predicate
parameters are still rejected. On builders the mode covers both
`base_sendRawTransactionValidity` and `base_insertValidatedTransactionsV2`.

In `off` mode, nodes accept signed clients during rollout, but do not authenticate them.
Deploy `verify-if-present` to **every** ingress and builder so raw ingress verifies supplied signatures
while continuing to accept unsigned predicates. Migrate wallets and load clients to
signing, observe signed/unsigned admission counters, then switch the fleet to `required`.
At raw ingress, `required` rejects any non-empty predicate batch without valid sender
authorization. Builder insertion checks signature presence only and trusts the ingress
to have verified it. Plain transactions need no extra signature.
Query nodes proxy sidecars unchanged and leave policy to the upstream sequencer.

**Off and optional verification modes are compatibility stages, not sandwich protection.**
As long as unsigned predicates are accepted, an intermediary can remove a
signature and submit different unsigned predicates. Do not claim protection
until **every ingress** and each builder's raw ingress runs `required`,
each builder's insert policy requires signatures, and `base_insertValidatedTransactionsV2`
is reachable only by the ingress. A `required` builder alone is not protection:
an `off` ingress can pass through a dummy signature and modified predicates, which
the builder's presence-only check will accept. Mixed-mode deployments are rollout
stages, not an authorization guarantee.

### Wallet signing contract

Sign the EIP-712 digest returned by `ValidityAuthorization::signing_hash` using
`eth_signTypedData_v4` (not `personal_sign`). Submit the signature as
`validity_signature` alongside `validity` in the RPC options or builder payload.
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
Nonce predicates read the account's protocol nonce, not a Base transaction channel nonce.
Unused fields are zero; omitted storage masks become `U256::MAX`.
`ValidityPredicateKind` and `ValidityOperator` define these explicit wire IDs.
All fields participate in each predicate's EIP-712 struct hash. Sort the typed
predicates by their struct hashes in ascending byte order before signing;
`ValidityAuthorization::canonical_predicates` builds this wallet-facing array.
Retain duplicates. Conjunction permutations produce the same digest; adding,
removing, or changing a predicate changes it. Evaluation uses its independent
cheap-first ordering and does not affect the signing contract.

Raw ingress reuses the recovered envelope sender to verify sidecar signatures
and rejects high-s signatures. Only sender-address secp256k1
authorization is supported; contract wallets without that key cannot use
signed sidecars. Deposits and unprotected legacy transactions
have no chain-bound signing domain and cannot authorize signed predicates.
Shadow-only predicate injection is incompatible with signature enforcement.
Predicates remain builder-side metadata, not on-chain consensus rules: a holder
can still strip the entire sidecar and submit the underlying plain transaction.
This feature prevents unauthorized predicate attachment, not all sandwich attacks.

`ValidityAuthorization::validate_recovered` takes the transaction recovered at raw ingress
(`Recovered<T>`), including at the builder's own `base_sendRawTransactionValidity` endpoint,
so the sender, chain ID and hash it checks come from one transaction.
`base_insertValidatedTransactionsV2` trusts the ingress to verify signatures
and only checks the local mode against signature presence. It does not recover either
the envelope sender or the sidecar signer again; restrict this endpoint to the ingress.
The old pool's `BasePooledTransaction::with_validity` attaches the sidecar without signature verification;
raw ingress calls `validate_recovered` before attachment.

`txpool.validity_signature.rejected{site,reason}` records bounded rejection reasons
at `ingress` and `builder`, independently of the builder's predicate-count refusals.
`txpool.validity_signature.accepted{site,signature}` separates signed and unsigned
sidecars to help operators assess migration readiness. RPC signature errors carry
the same stable rejection reason in their `data` field.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
