use core::fmt;

use crate::{CryptoError, KzgProver, KzgVerifier, SchemeId, Verifier};

/// Chain context used to resolve active cryptographic policies across network upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ForkScope {
    /// Target chain identifier (`8453` for Base Mainnet, `84532` for Base Sepolia).
    pub chain_id: u64,
    /// L2 block height at which the cryptographic policy is evaluated.
    pub block_number: u64,
    /// L2 block timestamp in seconds since the Unix epoch.
    pub timestamp: u64,
}

impl ForkScope {
    /// Constructs a fork scope from chain identifier, block number, and timestamp.
    pub const fn new(chain_id: u64, block_number: u64, timestamp: u64) -> Self {
        Self { chain_id, block_number, timestamp }
    }
}

/// Three-phase zero-downtime rollout state machine for any swappable cryptographic scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RolloutMode {
    /// Only the legacy scheme is accepted and produced (safe software deployment phase).
    LegacyOnly,
    /// Both legacy and target schemes are accepted; `sign_with_target` toggles producer cutover.
    DualVerify {
        /// When `true`, local signers produce target-scheme artifacts while still accepting legacy.
        sign_with_target: bool,
    },
    /// Only the target scheme is accepted and produced; the retired legacy scheme is rejected.
    TargetRequired,
}

impl RolloutMode {
    /// Returns `true` when artifacts signed under the legacy scheme are accepted.
    pub const fn accepts_legacy(self) -> bool {
        matches!(self, Self::LegacyOnly | Self::DualVerify { .. })
    }

    /// Returns `true` when artifacts signed under the target scheme are accepted.
    pub const fn accepts_target(self) -> bool {
        matches!(self, Self::DualVerify { .. } | Self::TargetRequired)
    }

    /// Returns `true` when local signers should produce target-scheme artifacts.
    pub const fn signs_with_target(self) -> bool {
        matches!(self, Self::DualVerify { sign_with_target: true } | Self::TargetRequired)
    }

    /// Returns `true` when transitioning from `self` to `next` preserves zero-downtime safety.
    ///
    /// Prevents jumping directly between [`Self::LegacyOnly`] and [`Self::TargetRequired`] without
    /// passing through [`Self::DualVerify`].
    pub const fn can_transition_to(self, next: Self) -> bool {
        (self.phase() - next.phase()).abs() <= 1
    }

    const fn phase(self) -> i8 {
        match self {
            Self::LegacyOnly => 0,
            Self::DualVerify { sign_with_target: false } => 1,
            Self::DualVerify { sign_with_target: true } => 2,
            Self::TargetRequired => 3,
        }
    }
}

/// Active rollout policy pairing legacy and target schemes with a [`RolloutMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SchemeRolloutPolicy {
    /// Previously deployed scheme being maintained or retired.
    pub legacy: SchemeId,
    /// Target scheme being introduced.
    pub target: SchemeId,
    /// Current rollout phase governing acceptance and signing.
    pub mode: RolloutMode,
    /// Whether proofs/signatures under this policy support individual fault attribution.
    pub attributable: bool,
}

impl SchemeRolloutPolicy {
    /// Creates a steady-state policy using a single scheme with no active migration.
    pub const fn single(scheme: SchemeId, attributable: bool) -> Self {
        Self { legacy: scheme, target: scheme, mode: RolloutMode::TargetRequired, attributable }
    }

    /// Returns `true` when migrating between two distinct schemes in [`RolloutMode::DualVerify`].
    pub const fn is_transitioning(&self) -> bool {
        self.legacy.as_u8() != self.target.as_u8()
            && matches!(self.mode, RolloutMode::DualVerify { .. })
    }

    /// Returns `true` if `scheme` is permitted for verification under the current rollout phase.
    pub const fn accepts_scheme(&self, scheme: SchemeId) -> bool {
        (self.mode.accepts_legacy() && scheme.as_u8() == self.legacy.as_u8())
            || (self.mode.accepts_target() && scheme.as_u8() == self.target.as_u8())
    }

    /// Returns the scheme that local signers should emit under the current rollout phase.
    pub const fn active_signing_scheme(&self) -> SchemeId {
        if self.mode.signs_with_target() { self.target } else { self.legacy }
    }

    /// Resolves a verifier for `scheme` via `lookup`, rejecting inactive or unregistered schemes.
    pub fn resolve_verifier<'a>(
        &self,
        scheme: SchemeId,
        lookup: impl FnOnce(SchemeId) -> Option<&'a dyn Verifier>,
    ) -> Result<&'a dyn Verifier, CryptoError> {
        if !self.accepts_scheme(scheme) {
            return Err(CryptoError::SchemeNotActive(scheme.as_u8()));
        }
        lookup(scheme).ok_or(CryptoError::UnsupportedScheme(scheme.as_u8()))
    }
}

/// Scope-indexed cryptographic scheme provider (mirrors `commonware::certificate::Provider`).
pub trait SchemeProvider: Send + Sync {
    /// Indexing scope determining which cryptographic policy is active (such as [`ForkScope`]).
    type Scope: Copy + Eq + fmt::Debug + Send + Sync + 'static;

    /// Resolves the active rollout policy for `scope`, failing with [`CryptoError::UnknownScope`]
    /// when `scope` is unrecognized.
    fn scheme_policy(&self, scope: Self::Scope) -> Result<SchemeRolloutPolicy, CryptoError>;

    /// Returns the raw dynamic verifier registered for `scheme`, ignoring rollout gating.
    fn verifier(&self, scheme: SchemeId) -> Option<&dyn Verifier>;

    /// Resolves a verifier for `scheme` only when the active policy for `scope` permits it.
    fn verifier_for(
        &self,
        scope: Self::Scope,
        scheme: SchemeId,
    ) -> Result<&dyn Verifier, CryptoError> {
        self.scheme_policy(scope)?.resolve_verifier(scheme, |s| self.verifier(s))
    }
}

/// Composite cryptographic provider injected into consensus, execution, builder, and proof actors.
pub trait CryptoProvider: Send + Sync {
    /// Returns the active `EIP-4844` `KZG` verifier.
    fn kzg_verifier(&self) -> &dyn KzgVerifier;

    /// Returns the active `EIP-4844` `KZG` prover when proving is enabled on this node.
    fn kzg_prover(&self) -> Option<&dyn KzgProver>;

    /// Resolves the `P2P` unsafe payload envelope signing and verification policy for `scope`.
    fn p2p_envelope_policy(&self, scope: ForkScope) -> Result<SchemeRolloutPolicy, CryptoError>;

    /// Resolves the txpool validity sidecar signature rollout policy for `scope`.
    fn validity_policy(&self, scope: ForkScope) -> Result<SchemeRolloutPolicy, CryptoError>;

    /// Returns the raw dynamic verifier registered for `scheme`, ignoring rollout gating.
    fn verifier(&self, scheme: SchemeId) -> Option<&dyn Verifier>;

    /// Resolves a `P2P` envelope verifier gated by [`Self::p2p_envelope_policy`].
    fn p2p_envelope_verifier(
        &self,
        scope: ForkScope,
        scheme: SchemeId,
    ) -> Result<&dyn Verifier, CryptoError> {
        self.p2p_envelope_policy(scope)?.resolve_verifier(scheme, |s| self.verifier(s))
    }

    /// Resolves a txpool validity verifier gated by [`Self::validity_policy`].
    fn validity_verifier(
        &self,
        scope: ForkScope,
        scheme: SchemeId,
    ) -> Result<&dyn Verifier, CryptoError> {
        self.validity_policy(scope)?.resolve_verifier(scheme, |s| self.verifier(s))
    }
}

#[cfg(test)]
mod tests {
    use RolloutMode::{DualVerify, LegacyOnly, TargetRequired};

    use super::*;

    #[test]
    fn rollout_mode_and_policy_enforces_safe_transitions() {
        let (l, s) =
            (DualVerify { sign_with_target: false }, DualVerify { sign_with_target: true });
        for (a, b, ok) in [
            (LegacyOnly, l, true),
            (l, s, true),
            (s, TargetRequired, true),
            (l, LegacyOnly, true),
            (s, l, true),
            (LegacyOnly, TargetRequired, false),
            (LegacyOnly, s, false),
            (TargetRequired, LegacyOnly, false),
        ] {
            assert_eq!(a.can_transition_to(b), ok);
        }
        let (k1, ed) = (SchemeId::Secp256k1, SchemeId::Ed25519);
        let mk = |mode| SchemeRolloutPolicy { legacy: k1, target: ed, mode, attributable: true };
        let (leg, dual, tgt) = (mk(LegacyOnly), mk(s), mk(TargetRequired));
        assert!(
            leg.accepts_scheme(k1)
                && !leg.accepts_scheme(ed)
                && leg.active_signing_scheme() == k1
                && leg.attributable
                && !leg.is_transitioning()
        );
        assert!(
            dual.accepts_scheme(k1)
                && dual.accepts_scheme(ed)
                && dual.active_signing_scheme() == ed
                && dual.is_transitioning()
        );
        assert!(
            !tgt.accepts_scheme(k1)
                && tgt.accepts_scheme(ed)
                && !SchemeRolloutPolicy::single(ed, true).is_transitioning()
        );
    }

    const _: fn(&dyn CryptoProvider) = |_| {};

    struct StubVerifier(SchemeId);
    impl Verifier for StubVerifier {
        fn scheme_id(&self) -> SchemeId {
            self.0
        }
        fn verify_domain(
            &self,
            _: &[u8],
            _: crate::DomainTag,
            _: &[u8],
            _: &[u8],
        ) -> Result<(), CryptoError> {
            Ok(())
        }
    }

    struct TestProvider(StubVerifier, StubVerifier);
    impl SchemeProvider for TestProvider {
        type Scope = ForkScope;
        fn scheme_policy(&self, scope: ForkScope) -> Result<SchemeRolloutPolicy, CryptoError> {
            let mode = match (scope.chain_id, scope.block_number) {
                (8453, 0..=9) => RolloutMode::LegacyOnly,
                (8453, 10..=19) => RolloutMode::DualVerify { sign_with_target: true },
                (8453, _) => RolloutMode::TargetRequired,
                _ => return Err(CryptoError::UnknownScope),
            };
            Ok(SchemeRolloutPolicy {
                legacy: SchemeId::Secp256k1,
                target: SchemeId::Ed25519,
                mode,
                attributable: true,
            })
        }
        fn verifier(&self, scheme: SchemeId) -> Option<&dyn Verifier> {
            match scheme {
                SchemeId::Secp256k1 => Some(&self.0),
                SchemeId::Ed25519 => Some(&self.1),
                _ => None,
            }
        }
    }

    #[test]
    fn verifier_for_enforces_rollout_gating_and_unknown_scope() {
        let (k1, ed, bls) = (SchemeId::Secp256k1, SchemeId::Ed25519, SchemeId::Bls12381);
        let p: &dyn SchemeProvider<Scope = ForkScope> =
            &TestProvider(StubVerifier(k1), StubVerifier(ed));
        for (b, s, err) in [
            (5, k1, None),
            (5, ed, Some(CryptoError::SchemeNotActive(ed.as_u8()))),
            (15, k1, None),
            (15, ed, None),
            (25, k1, Some(CryptoError::SchemeNotActive(k1.as_u8()))),
            (25, ed, None),
        ] {
            assert_eq!(p.verifier_for(ForkScope::new(8453, b, 0), s).err(), err);
        }
        assert_eq!(
            p.verifier_for(ForkScope::new(999, 25, 0), ed).err(),
            Some(CryptoError::UnknownScope)
        );
        let missing = SchemeRolloutPolicy::single(bls, false).resolve_verifier(bls, |_| None);
        assert_eq!(missing.err(), Some(CryptoError::UnsupportedScheme(bls.as_u8())));
    }
}
