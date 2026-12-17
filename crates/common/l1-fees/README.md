# base-common-l1-fees

Engine-neutral OP-stack L1 fee schedule.

Holds the L1 fee parameters ([`L1FeeParams`]) and the pure L1 data-cost and
operator-fee math (Bedrock / Ecotone / Fjord, plus the Isthmus operator fee),
parameterized by [`base_common_genesis::BaseUpgrade`]. It has no execution-engine
dependency. `base-common-evm2` adapts it with engine-specific state loading and caching.

Behavior gates use the shared `BaseFeature` registry through
`BaseUpgrade::is_feature_enabled`, preserving execution-spec ordering.
Calldata compression estimation is delegated to `base-common-flz`.
