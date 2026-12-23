# `base-rpc-collector-bin`

Binary for `rpc-collector`, a monitoring service that polls L1 and L2 RPC endpoints and reports
chain and node metrics to Datadog. All logic lives in the
[`base-rpc-collector`](../../crates/infra/rpc-collector/README.md) library.

Run `rpc-collector --help` for the options. Logs are JSON at the `info` level; set `LOG_LEVEL=debug`
(or `CSF_LOG_LEVEL=debug`) to add the collector's own debug messages.
