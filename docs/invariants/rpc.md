# RPC Invariants

These rules govern what Base's execution and consensus JSON-RPC interfaces may authorize, report, and consume.

## Access control and forwarding

1. **Authenticated engine control**: Only an authorized consensus driver may use the Engine API to update forkchoice, import payloads, or start and retrieve block builds. Network access requires authentication. Every interface must apply the same protocol validation.
2. **Operator authority follows node role and mode**: Only trusted operators may change node policy or control sequencing, peering, the transaction pool, or block building. Even an operator cannot enable sequencing on a validator or inject an external payload into an isolated sequencer. Where injection is allowed, the payload still requires protocol validation and injection alone establishes neither safety nor finality.
3. **Upgrade-schedule RPCs preserve protocol authority**: An upgrade-readiness query must not change protocol activation rules. An authorized operator may trigger a refresh of the dynamic upgrade schedule from the configured authority, but no caller may supply the schedule to apply.
4. **Forwarding preserves caller authority**: A forwarding or fallback path must not shadow a locally served method or bypass its checks. Each forwarded call, including each entry in a batch, must stay within the authority granted to the caller on that listener.
5. **Trusted transaction ingress**: Only trusted internal callers may reach a path that accepts sender identity, resource measurements, or condition authorization on their word for admission or block building. Public callers must not have access to that path.
6. **Destination-scoped credentials**: Send an upstream credential only to destinations authorized to receive it.
7. **Meaningful public errors**: Preserve the meaning and safe data of application failures. Distinguish an authoritative rejection from an unavailable upstream without exposing credentials, private endpoints, raw transport responses, or internal diagnostics.

## State commitments and execution evidence

8. **Single-block output roots**: The block reference, block hash, state root, and withdrawal storage root in an output-root response must describe the same resolved L2 block, even across a reorg. The reported root must equal the protocol commitment to those fields under that block's rules.
9. **Honest sync status**: Report only the head confirmations and sync progress the node can establish. Do not substitute a less-confirmed head for an unknown one or report sync readiness from liveness alone. When reporting a derivation cursor, the reported safe L2 head must cover the L2 blocks derived from L1 blocks before that cursor.
10. **L1-indexed safety history**: A historical safety lookup must return the latest safe-head mapping established at or before the requested L1 height on the applicable branch, together with the L1 block that established it. If that history cannot be established, report it unavailable rather than substituting the live head or a record invalidated by a reset.
11. **Branch-bound proofs and witnesses**: Account and storage proofs must verify against the resolved block's state root and honor any requested canonicality. An execution witness must support replay of the requested block or payload from its exact parent state. If valid evidence for that branch cannot be supplied, fail rather than substitute another branch.
12. **Faithful block attribution**: Transactions, receipts, logs, and timestamps attributed to a block must reflect that block and its execution rules. Do not present pending or simulated data as committed, mix data across blocks, or invent missing execution metadata.

## Simulation and estimation

13. **Faithful execution semantics**: Reads, simulations, and admission checks must use the fork rules and protocol time of their target context. Honor the simulation mode and its supported overrides. If a request selects Base-specific transaction semantics, honor them or reject the request rather than silently treating it as an ordinary transaction. A revert or halt under the requested semantics is not a successful gas estimate.
14. **Request-scoped execution**: Calls, estimates, metering, and witness replay must use a coherent starting state and respect applicable gas ceilings. Execution effects may carry forward within the request but must not change canonical state, the transaction pool, forkchoice, or live builds. Successful simulation does not confer admission or inclusion.

## Transaction submission

15. **Signed transaction identity**: Public raw submission may admit only canonically encoded, user-submittable transactions with the required authorization. A relay must forward the signed bytes unchanged. Any transaction hash reported for that submission must be the hash of those bytes.
16. **Authoritative submission status**: Report acceptance only when the admitting node accepts that transaction. A relay's local pool cannot override that decision in either direction. Report inclusion only on canonical evidence, and do not treat a confirmation timeout as proof of rejection or cancellation.
17. **Independent payer authorization**: A public sponsorship relay may forward an unsigned quote request for this chain. To request sponsorship, it must forward the sender-authorized transaction for this chain unchanged and without prior payer authorization. Only the payer may approve it. The relay must not grant callers standalone signing privileges or access to private sponsorship accounts.
18. **Private conditional submission**: Keep the signed transaction, its conditions, and any supplied condition authorization together on the private submission path. Reject unsupported conditions and enforce the applicable authorization policy. Do not gossip the transaction publicly or include it through that path unless its conditions hold. These conditions do not determine consensus validity.

## Resource isolation

19. **Bounded request amplification**: Bound input size and decoding memory. Reject excessive counts or predictable expansion before doing the work they drive. Bound output as it is produced, including the combined size of batch results.
20. **Aggregate execution limits**: Opening more connections or switching transports must not bypass the node's aggregate limits on expensive RPC work. Work that continues after a caller disconnects must count against those limits until it stops.
21. **Capacity for chain progress**: Bound the resources public RPC work can take from block production and derivation. Local handlers must not monopolize shared execution capacity, and waits and retries on external reads or forwarded calls must be bounded so a stalled dependency cannot starve the chain.
