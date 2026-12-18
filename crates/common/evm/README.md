# `base-common-evm`

Compatibility re-export crate for [`base-common-evm2`](../evm2/README.md), Base's EVM2-based
execution engine.

All types, precompile providers, transaction handlers, and block execution hooks are re-exported
directly from `base-common-evm2`. New code should depend on `base-common-evm2` directly.
