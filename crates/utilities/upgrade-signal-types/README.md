# `base-upgrade-signal-types`

Lightweight wire and status types shared between L1 upgrade signal producers (`base-upgrade-signal`)
and RPC clients (`basectl`, consensus RPC traits).

Keeping these serde types separate from `base-upgrade-signal` lets clients consume
`base_upgradeReadiness` and `admin_refreshUpgradeSignal` responses without pulling in the L1
contract reader (`alloy-provider`, `alloy-sol-types`, `reqwest`, `base-common-genesis`).
