# Validity transaction pool at a million transactions

This guide explains how the validity transaction pool (the store for transactions carrying
validity predicates, `base_sendRawTransactionValidity`) holds a million resident transactions
while every payload the builder produces is ready to gossip within the 150 ms seal offset of a
200 ms slot. It covers what each build costs, which pool structures keep that cost independent
of the pool's size, what happens when large parts of the pool change state at once, and how to
reproduce the measurements with `validity-bench`.

## What a build pays for

A build walks candidates in priority order, evaluates each validity transaction's predicates on
the block's state, and executes what holds. The pool holds far more transactions than a block
fits, and most of them fail their predicates most of the time. Before this work a build took a
snapshot of every ready lane (`O(ready)`), evaluated predicates of transactions it could have
known were failing, and re-did that work every block, so the cost grew with the pool: in a
benchmark holding a million resident, a typical build took about 510 ms.

The pool now keeps four pieces of state across builds so a build pays only for what changed
since the last one and for the transactions it considers:

| State | Keeps | Updated by | A build reads |
|---|---|---|---|
| Dormancy index (`Dormancy`, `ParkedPredicateIndex`) | transactions whose predicate fails on the tip, by the location and comparison that blocks them | seals, canonical advances (`DormancyAdvance`), commits | nothing for dormant transactions; wakes by the locations its commits write |
| Classification (`Classification`, `ValidityClassification`) | ready roots known to hold on the tip, by the locations and comparisons they read | classifier thread, tip moves | one atomic per candidate |
| Ready index (`ReadyIndex`) | ready runs in priority order, by tier, gas bucket and fee cap band | inserts, removals, base fee changes | a persistent snapshot (O(1)) walked lazily |
| Pending wakes and ordered offer (`WokenOffer`) | dormant transactions a tip move may have satisfied | seals, advances, the classifier | an offer ordered off the build's path, plus wakes since |

## Dormancy follows the canonical chain

A transaction whose predicate fails on the tip is dormant: it is filed under the predicate that
failed, and builds do not see it. The tip moves with each sealed block and with each canonical
segment the node imports (`DormancyAdvance` carries the old and new value of every written
account and slot). A move wakes exactly the dormant transactions whose blocking comparison the
written values can flip, found from per-location threshold, equality and inequality indexes;
the rest still fail on the new tip because nothing they read changed. Earlier, any build on a
parent other than the last sealed block, any reorg and any abandoned build discarded the index
and made every transaction ready again.

Seals apply on their own thread after the payload is ready, so they are off the gossip path.

## Classification off the build path

A classifier thread evaluates newly ready roots on the tip in parallel and marks each eligible
or dormant. A build takes an eligible root without evaluating its predicates; it evaluates only
roots that are unclassified, or whose eligibility its own commits may have changed. Tip moves
demote only the eligible roots a write can actually fail, using the same comparison indexes as
dormancy (a transfer to an account demotes the roots checking its balance only if the new
balance fails their bound). Demotion clears the root's marker at once and the classifier
settles the rest in bounded batches.

A classification that should have been cleared would include a transaction whose predicates fail,
so the builder evaluates one in every 64 eligible roots it takes anyway (`ClassificationSampler`).
`validity_classification_checks_total{result}` counts the outcomes. Any `failed` is a wrong
classification: it is logged as an error with the failing predicate, and that transaction is left
out of the block.

All of a build's validity work shares one 10 ms clock (`ValidityClock`, from the builder's
`predicate_eval_hard_cutoff`): pulling validity transactions from the pool, evaluating and
parking them, moving woken ones into the build, and waking dormant ones, with the wakes at build
start charged at most half of it. Taking a classified root skips its evaluation but not its
pull. Once the clock is spent the build offers no more validity transactions, classified ones
included, and the merge stops pulling the validity store, so what is left costs nothing.

## A persistent ready index

Ready runs live in persistent ordered maps (`imbl::OrdMap`) whose snapshot a build clones in
O(1) and walks lazily, merging map heads by priority upper bounds. Priorities depend on the base
fee, so a run is placed by the pool's base fee in an uncapped tier keyed by its bid or a capped
tier keyed by its fee cap (which orders `max_fee - base_fee`). The walk yields exactly the order
a full snapshot sorted by priority would; a differential test checks this over random pools,
base fee moves, gas limits and classification changes.

Each tier is split by gas bucket, so a walk drops buckets the block can no longer fit. The uncapped
tier is also split by fee cap band: a run the base fee prices out stays where it is, and a walk
leaves out bands, and heads, below its base fee. A base fee that swings across a fee cap many
runs share therefore moves none of them.

## Mass state changes

The workloads that break a naive design are the ones where a single write changes the state of
hundreds of thousands of transactions:

- **A gate opens** (one transaction makes most of the pool eligible). The commit that writes the
  gate wakes the waiting transactions inside the build; they are keyed in parallel and offered
  through heaps that order only their best entries (`TopHeap`), since a block fits a few
  thousand. The rest stay pending for later builds. After the seal, the classifier orders the
  pending list at the next block's base fee, which the builder computes from the sealed block
  as pool maintenance will, so the next build takes an ordered offer instead of ordering a
  million roots itself; roots that stopped being pending are left out as the build reaches
  them.
- **A gate closes** (most of the pool fails again). Only the eligible roots that read the gate are
  demoted, in parallel; builds evaluate demoted roots within the validity clock and park the
  ones that fail, and the classifier re-classifies the rest in the background.
- **The base fee swings across a shared fee cap.** Priced-out runs stay in place (see above), and
  eviction candidates are re-ranked only before an eviction, so changes that cancel out cost
  nothing.
- **Turnover.** Holding a million under the 60 s ingress window replaces tens of thousands of
  transactions a second. Expiry removes them 1024 per hold of the store's lock, a seal makes a
  close build's parks dormant in chunks while keeping the index from the next build, and an
  ordered offer's roots are checked against the pool 64 at a time, so no build waits long on a
  writer.

## Measured performance

Every run below uses the real node (`base-node-runner` with the native payload service, MDBX,
the production pool, builder, EVM and state root) driven by `validity-bench` at the 200 ms
cadence, on one Apple M5 Pro (18 cores, 48 GiB). "Gossip-ready" is the time from the
forkchoice update that starts a build to the moment `getPayload` returns it; the target is under
150 ms for every payload and under 120 ms at the 99th percentile. Validity transactions are
real signed EIP-1559 transfers with real predicates, admitted through the same checks as
`base_sendRawTransactionValidity`.

These are benchmarks of a pool filled to a million, not production measurements: no production
pool has held that many.

### Before and after

The same mixed workload (8 predicates, 10% eligible, two bursts, churn, 500 ordinary transactions
a second) at a million resident, two runs of 200 builds each, alternating between the base commit
and this change with `main` merged:

| Build | p50 ms | p99 ms | max ms | Misses |
|---|---|---|---|---|
| base | 510 | 1496 | 1761 | 400 of 400 |
| this change | 13 | 40 | 41 | 0 of 400 |

### Current revision

Seven scenarios of the matrix below at 300 builds each, with `main`'s validity clock merged and
classification sampling on. The sampled checks found no wrong classification in 19 284.

| Scenario | Misses | Skipped slots | p50 ms | p99 ms | max ms | Checks held | Checks failed |
|---|---|---|---|---|---|---|---|
| B-p1 | 0 | 0 | 29.8 | 77.1 | 91.7 | 2,968 | 0 |
| D-burst100 | 0 | 0 | 29.0 | 76.6 | 115.7 | 2,632 | 0 |
| F-dep-balance | 0 | 0 | 10.0 | 64.2 | 65.8 | 2,775 | 0 |
| G-mixed | 0 | 0 | 17.2 | 63.7 | 64.8 | 2,982 | 0 |
| H-flap | 0 | 0 | 16.1 | 82.3 | 91.4 | 2,000 | 0 |
| H-hot | 0 | 0 | 1.3 | 45.5 | 47.5 | 2,967 | 0 |
| J-combined | 0 | 0 | 16.3 | 61.0 | 63.0 | 2,960 | 0 |

The full matrix, long runs, pool sizes and ordinary-transaction comparison below predate that
merge and have not been repeated since.

Holding a million resident under the 60 s ingress window means replacing tens of thousands of
transactions a second, so the long runs give each transaction a deadline 30 to 60 s out and
top the pool back up to a million from senders whose transaction expired or was included
(`--churn-topup-recycle`). The pool's occupancy is read before every build.

### Stress matrix at 1M, 1000 builds each

| Scenario | Workload | Misses | Skipped slots | p50 ms | p99 ms | max ms | Min occupancy |
|---|---|---|---|---|---|---|---|
| A-rest | resting pool, 8 predicates, nothing eligible | 0 | 0 | 4.2 | 8.6 | 11.7 | 981,166 |
| B-p1 | 1 predicate (deadline only), every transaction eligible | 0 | 0 | 29.5 | 82.2 | 94.7 | 858,477 |
| B-p4 | 4 predicates, 1% eligible, 5% open at block 100 | 0 | 0 | 0.9 | 46.8 | 50.3 | 980,036 |
| B-p8 | 8 predicates, same classes | 0 | 0 | 0.9 | 49.1 | 59.5 | 980,036 |
| B-p16 | 16 predicates, same classes | 0 | 0 | 0.9 | 48.7 | 53.1 | 978,708 |
| C-shared16 | 16 predicates on 16 shared locations, 10% gate | 0 | 0 | 0.7 | 35.2 | 36.3 | 979,084 |
| C-diverse16 | 16 predicates on each transaction's own locations | 0 | 0 | 0.7 | 32.3 | 36.1 | 979,084 |
| D-burst-small | bursts of 0.01% to 10% opening for two blocks | 0 | 0 | 4.1 | 14.9 | 89.8 | 980,277 |
| D-burst50 | 50% of the pool eligible from block 100 to 300 | 0 | 0 | 24.0 | 64.7 | 94.6 | 838,295 |
| D-burst100 | 100% of the pool eligible from block 100 to 300 | 0 | 0 | 31.8 | 80.6 | 144.4 | 629,476 |
| E-churn | 200 inserts, 200 fee bumps, 100 removals a slot | 0 | 0 | 3.2 | 48.9 | 54.3 | 991,079 |
| F-dep-balance | balance gates, opened inside the block that wakes them | 0 | 0 | 9.2 | 54.7 | 67.8 | 962,678 |
| G-mixed | 1-16 predicates, 2000 ordinary tx/s, bursts, churn | 0 | 0 | 13.3 | 50.8 | 80.6 | 991,254 |
| H-flap | twenty 5% classes, each open for five blocks in turn | 0 | 0 | 2.8 | 75.3 | 92.5 | 908,136 |
| H-hot | 16 predicates all on one location per kind | 0 | 0 | 0.9 | 47.5 | 49.7 | 980,139 |
| J-combined | mixed predicates, 50% and 20% bursts, churn, 2000 tx/s | 0 | 0 | 13.9 | 55.1 | 62.0 | 974,179 |

No scenario missed the deadline or skipped a slot. A-rest, B-p8, B-p16, D-burst50, D-burst100
and H-flap were measured on the last revision before the merge; the other scenarios on the one
before that, which differs only in how many entries one check of an ordered offer pops. The closest build to
the deadline is D-burst100's 144 ms, in the block where the whole pool becomes eligible.

Minimum occupancy dips below a million where every block is full of validity transactions
(B-p1, the bursts): the benchmark then has to admit inclusions plus expiries, about 30k
transactions a second, which is more than its top-up path sustains while builds run. Those runs
therefore do not hold a million resident throughout: D-burst100 falls to about 630k and B-p1 to
about 860k at their lowest, and the other scenarios stay above 900k.

### Long runs at 1M

| Run | Builds | Misses | Skipped slots | p50 ms | p99 ms | max ms | Min occupancy | Peak RSS |
|---|---|---|---|---|---|---|---|---|
| Mixed traffic, 10 000 builds | 10 000 | 0 | 0 | 10.7 | 49.3 | 69.8 | 967,254 | 10.9 GiB |
| Stability, 60 minutes | 18 001 | 0 | 0 | 13.1 | 50.8 | 98.0 | 891,314 | 18.8 GiB |

They mix 1 to 16 predicates, 2000
ordinary transactions a second, churn, and bursts of up to
30% of the pool opening and closing, with the turnover above. Over the hour, each sixth of the
run has a p99 between 43 and 58 ms and a resident set between 15.2 and 15.7 GiB.

### Pool size

Each size runs 200 builds of the same mixed workload (8 predicates, 10% eligible, two bursts,
churn, 500 ordinary transactions a second).

| Resident validity transactions | p50 ms | p99 ms | max ms | Peak RSS |
|---|---|---|---|---|
| 0 | 3.4 | 4.7 | 5.4 | 0.3 GiB |
| 10 000 | 3.1 | 5.1 | 21.5 | 0.5 GiB |
| 40 000 | 4.5 | 20.0 | 25.3 | 0.8 GiB |
| 100 000 | 5.4 | 32.0 | 39.7 | 1.3 GiB |
| 250 000 | 5.8 | 35.0 | 43.3 | 2.8 GiB |
| 500 000 | 3.3 | 39.7 | 43.6 | 4.9 GiB |
| 750 000 | 21.2 | 43.1 | 44.9 | 6.7 GiB |
| 1 000 000 | 25.2 | 46.3 | 46.9 | 9.2 GiB |
| 1 250 000 | 25.9 | 47.1 | 49.2 | 11.2 GiB |
| 2 000 000 | 29.8 | 47.9 | 49.2 | 17.7 GiB |

The node takes about 9 GiB per million resident validity transactions with these workloads, so
10 million does not fit this machine and was not run.

### Cold start

Loading a million validity transactions into a freshly launched node takes about 13 s at
77 000 admissions a second, after a 2 s node launch. The first builds then classify the pool:
the warmup builds of the 1M runs stay under 35 ms.

### Ordinary transactions

Ordinary transfers at 5000 a second next to an empty, a 40 000 and a 1 000 000 transaction
validity pool, 300 builds each, on the base commit and on this change:

| Build | Validity pool | p50 ms | p99 ms | max ms | Misses | Ordinary tx per block | Admission p99 ms |
|---|---|---|---|---|---|---|---|
| base | 0 | 2.7 | 17.6 | 19.6 | 0 | 400 | 0.49 |
| this change | 0 | 2.8 | 16.9 | 19.9 | 0 | 399 | 0.45 |
| base | 40 000 | 4.5 | 20.6 | 23.1 | 0 | 390 | 0.70 |
| this change | 40 000 | 3.0 | 21.8 | 26.2 | 0 | 399 | 0.31 |
| base | 1 000 000 | 36.1 | 992.1 | 3320.7 | 16 | 182 | 45.69 |
| this change | 1 000 000 | 4.9 | 27.9 | 31.9 | 0 | 420 | 0.39 |

Ordinary transactions are unaffected next to an empty or small pool and no longer degrade next
to a large one.

## Limitations

- Results come from one machine; production hardware and network latency differ.
- An eviction from a full pool after a large net base fee move re-ranks the candidates the move
  crossed once, under the admission lock.
- A pool loaded in one burst whose deadlines all fall within 10 s expires about 25 000
  transactions a block. Builds stay under the deadline (89 ms worst at 1M), but the benchmark
  cannot refill the pool at that rate.
- The 10 ms validity clock is unchanged and bounds classified transactions too, so a block takes
  at most the validity transactions whose pulls, evaluations and wakes fit in it, and after a
  write fails hundreds of thousands of eligible transactions at once, the classifier
  re-classifies the rest over the following blocks.

## Reproducing

`validity-bench` documents every flag and output file
([`crates/builder/validity-bench`](../../crates/builder/validity-bench/README.md)). The long runs
above use:

```sh
just validity-bench --validity-txs 1000000 --builds 10000 --max-fee-per-gas 10000000000000 \
  --deadline-min-blocks 150 --deadline-blocks 300 --churn-target-occupancy 1000000 \
  --churn-max-topup-per-slot 15000 --churn-topup-recycle --predicates mixed \
  --eligible-fraction 0.02 --flip 500:1500:0.1 --flip 2000:2050:0.3 --flip 3000:never:0.05 \
  --flip 4000:4400:0.2 --flip 6000:6002:0.3 --flip 7000:9000:0.02 --ordinary-tps 2000 \
  --churn-insert-per-slot 20 --churn-replace-per-slot 20 --churn-remove-per-slot 10
```
