# `validity-bench`

Command-line entry point for the end-to-end validity transaction pool benchmark. It parses the
benchmark, builder, transaction pool, and engine flags, and runs
[`base-validity-bench`](../../crates/builder/validity-bench/README.md), which documents what is
measured, every flag, and the output format.

```sh
just validity-bench --validity-txs 100000 --builds 200
```
