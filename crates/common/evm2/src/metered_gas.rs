//! Synchronous builder telemetry, recorded before gas-limit billing.

#[cfg(feature = "std")]
std::thread_local! {
    /// Per-thread slot holding the most recently executed transaction's metered
    /// gas, awaiting consumption by the caller of `Evm::transact`.
    static METERED_GAS: core::cell::Cell<Option<MeteredGas>> = const { core::cell::Cell::new(None) };
}

/// The gas a transaction metered, as opposed to the gas it was billed and
/// reports under gas-limit billing. The module docs describe the handoff
/// contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeteredGas {
    /// The gas the transaction would be charged, and its receipt would report,
    /// without gas-limit billing: gas spent less the EIP-3529-capped refund,
    /// raised to the EIP-7623 floor. Equal to the billed gas before the feature activates.
    pub gas_used: u64,
}

impl MeteredGas {
    /// The metered gas of a transaction.
    pub const fn new(gas_used: u64) -> Self {
        Self { gas_used }
    }

    /// Clears any value left in the slot, called at the start of every
    /// transaction so a value leaked by an earlier one (e.g. a panic caught
    /// between a prior [`Self::set`] and its [`Self::take`]) can never be
    /// misattributed to the current transaction. No-op in `no_std` builds.
    #[cfg(feature = "std")]
    pub fn clear() {
        METERED_GAS.with(|cell| cell.set(None));
    }

    /// Clears any value left in the slot, called at the start of every
    /// transaction so a value leaked by an earlier one (e.g. a panic caught
    /// between a prior [`Self::set`] and its [`Self::take`]) can never be
    /// misattributed to the current transaction. No-op in `no_std` builds.
    #[cfg(not(feature = "std"))]
    pub const fn clear() {}

    /// Records the metered gas of the transaction being executed on this thread,
    /// to be consumed by the next [`Self::take`] once `transact` returns. No-op
    /// in `no_std` builds, which have no builder to read it.
    pub fn set(self) {
        #[cfg(feature = "std")]
        METERED_GAS.with(|cell| cell.set(Some(self)));
        #[cfg(not(feature = "std"))]
        let _ = self;
    }

    /// Takes (and clears) the metered gas recorded by the most recent
    /// [`Self::set`] on this thread, or `None` when the transaction executed
    /// since the last [`Self::clear`] never reached settlement. Returns `None` in
    /// `no_std` builds.
    #[cfg(feature = "std")]
    pub fn take() -> Option<Self> {
        METERED_GAS.with(|cell| cell.take())
    }

    /// Takes (and clears) the metered gas recorded by the most recent
    /// [`Self::set`] on this thread, or `None` when the transaction executed
    /// since the last [`Self::clear`] never reached settlement. Returns `None` in
    /// `no_std` builds.
    #[cfg(not(feature = "std"))]
    pub const fn take() -> Option<Self> {
        None
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn take_consumes_the_published_value_once() {
        MeteredGas::clear();
        assert_eq!(MeteredGas::take(), None);

        MeteredGas::new(21_000).set();
        assert_eq!(MeteredGas::take(), Some(MeteredGas::new(21_000)));
        assert_eq!(MeteredGas::take(), None, "a value is read by exactly one caller");
    }

    #[test]
    fn clear_discards_a_value_left_by_an_earlier_transaction() {
        MeteredGas::new(42).set();
        MeteredGas::clear();
        assert_eq!(MeteredGas::take(), None);
    }

    #[test]
    fn later_set_replaces_an_unread_value() {
        MeteredGas::new(1).set();
        MeteredGas::new(2).set();
        assert_eq!(MeteredGas::take(), Some(MeteredGas::new(2)));
    }
}
