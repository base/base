//! Versioned business logic for the `PolicyRegistry` precompile.
//!
//! [`PolicyRegistryLogic`] (in [`interface`](self)) is the append-only business-logic
//! interface each version implements; [`PolicyRegistryV1`] is the first frozen
//! implementation (activated at Beryl), [`PolicyRegistryV2`] the second (activated at
//! Cobalt), and [`PolicyRegistryV3`] the third (activated at Denim). Logic methods take a
//! [`crate::PolicyAccounting`] storage port directly — there is no separate runtime wrapper.

mod interface;
pub use interface::PolicyRegistryLogic;

#[cfg(test)]
mod test_helpers;

mod v1;
pub use v1::PolicyRegistryV1;

mod v2;
pub use v2::PolicyRegistryV2;

mod v3;
pub use v3::PolicyRegistryV3;
