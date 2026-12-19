//! Signer reconciliation and unavailable-instance grace across discovery cycles.

use std::collections::{HashMap, HashSet};

use alloy_primitives::Address;
use tracing::warn;

use crate::{InstanceObservation, ProverInstance, RegisterableSigner, RegistrarMetrics};

/// Built only by [`SignerReconciler::step`] when no instance is unresolved, from the caller's
/// observations and pending tasks.
///
/// ```compile_fail,E0451
/// use base_proof_tee_registrar::ProtectedSigners;
/// use std::collections::HashSet;
/// let protected = ProtectedSigners { signers: HashSet::new() };
/// ```
#[derive(Debug)]
pub struct ProtectedSigners {
    signers: HashSet<Address>,
}

impl ProtectedSigners {
    /// Whether a signer must be retained by orphan cleanup.
    pub fn contains(&self, signer: &Address) -> bool {
        self.signers.contains(signer)
    }
}

/// Per-cycle signer decisions consumed by registration and orphan cleanup.
#[derive(Debug, Default)]
pub struct SignerReconciliation {
    /// Signers whose pending registration tasks to cancel, each listed once.
    pub cancel: Vec<Address>,
    /// Registerable signers to spawn registration tasks for, one per signer.
    pub spawn: Vec<RegisterableSigner>,
    /// Protected signers, available only when no instance is unresolved.
    pub orphan_cleanup: Option<ProtectedSigners>,
}

/// Owns the unavailable-instance grace cache across completed discovery cycles.
#[derive(Debug)]
pub struct SignerReconciler {
    last_known_active: HashMap<String, CachedInstance>,
    unhealthy_instance_ids_with_grace: HashSet<String>,
    instance_cache_ttl_cycles: u32,
}

/// Cached signers and elapsed grace cycles for an instance.
#[derive(Debug)]
pub struct CachedInstance {
    signers: Vec<Address>,
    ttl_cycles: u32,
}

impl SignerReconciler {
    /// Creates a reconciler with the configured grace period in cycles.
    pub fn new(instance_cache_ttl_cycles: u32) -> Self {
        Self {
            last_known_active: HashMap::new(),
            unhealthy_instance_ids_with_grace: HashSet::new(),
            instance_cache_ttl_cycles,
        }
    }

    /// Applies observations and pending registrations without endpoint I/O.
    ///
    /// Equivalent to calling [`Self::step_with_unresolved`] with no unresolved discovery targets.
    pub fn step<'a>(
        &mut self,
        observations: Vec<(ProverInstance, InstanceObservation)>,
        pending: impl Iterator<Item = (&'a Address, &'a str)>,
    ) -> SignerReconciliation {
        self.step_with_unresolved(observations, &[], pending)
    }

    /// Applies observations, unresolved discovery target IDs, and pending registrations without
    /// endpoint I/O.
    ///
    /// Each step ages missing and unreachable entries once; discovery errors and cancellation skip it.
    /// Unresolved discovery IDs neither refresh nor age cached signers and block orphan cleanup until
    /// resolved or removed from discovery, while healthy resolved instances still register.
    /// Pending signers remain protected until reaped, including cancelled tasks, and block a
    /// respawn of their signer. A cancelled, unreaped task may be listed in `cancel` again.
    pub fn step_with_unresolved<'a>(
        &mut self,
        observations: Vec<(ProverInstance, InstanceObservation)>,
        unresolved_discovery_ids: &[String],
        pending: impl Iterator<Item = (&'a Address, &'a str)>,
    ) -> SignerReconciliation {
        let mut resolution = SignerReconciliation::default();
        let mut registerable_signers = Vec::new();
        let mut unresolved_instance_ids: HashSet<String> =
            unresolved_discovery_ids.iter().cloned().collect();
        let mut active_signers = HashSet::new();
        let mut discovered_instance_ids = observations
            .iter()
            .map(|(instance, _)| instance.instance_id.clone())
            .collect::<HashSet<_>>();
        discovered_instance_ids.extend(unresolved_discovery_ids.iter().cloned());
        let mut unhealthy_instance_ids = HashSet::new();
        for (instance, observation) in observations {
            let (signers, registerable) = match observation {
                InstanceObservation::Unreachable => {
                    unhealthy_instance_ids.insert(instance.instance_id);
                    continue;
                }
                InstanceObservation::Failed => {
                    // Failed key resolution neither refreshes nor ages cached signers.
                    unresolved_instance_ids.insert(instance.instance_id);
                    continue;
                }
                InstanceObservation::AttestationsUnavailable { signers } => {
                    unresolved_instance_ids.insert(instance.instance_id.clone());
                    (signers, Vec::new())
                }
                InstanceObservation::Resolved { signers, registerable } => (signers, registerable),
            };
            let signers = signers.into_iter().collect::<HashSet<_>>();
            active_signers.extend(signers.iter().copied());
            if signers.is_empty() {
                self.last_known_active.remove(&instance.instance_id);
            } else {
                self.last_known_active.insert(
                    instance.instance_id,
                    CachedInstance { signers: signers.into_iter().collect(), ttl_cycles: 0 },
                );
            }
            registerable_signers.extend(registerable);
        }

        self.unhealthy_instance_ids_with_grace
            .retain(|instance_id| unhealthy_instance_ids.contains(instance_id));
        for instance_id in &unhealthy_instance_ids {
            // A process restart has no signer addresses to cache. Keep an
            // empty cache entry for one unhealthy period so the global orphan
            // cleanup pass is deferred by the configured grace TTL.
            if self.unhealthy_instance_ids_with_grace.insert(instance_id.clone())
                && !self.last_known_active.contains_key(instance_id)
            {
                self.last_known_active.insert(
                    instance_id.clone(),
                    CachedInstance { signers: Vec::new(), ttl_cycles: 0 },
                );
            }
        }
        RegistrarMetrics::discovered_instances_count().set(discovered_instance_ids.len() as f64);

        self.last_known_active.retain(|instance_id, entry| {
            if discovered_instance_ids.contains(instance_id)
                && !unhealthy_instance_ids.contains(instance_id)
            {
                return true;
            }

            entry.ttl_cycles = entry.ttl_cycles.saturating_add(1);
            if entry.ttl_cycles <= self.instance_cache_ttl_cycles {
                warn!(
                    instance = %instance_id,
                    cached_signers = entry.signers.len(),
                    ttl_cycles = entry.ttl_cycles,
                    max_ttl_cycles = self.instance_cache_ttl_cycles,
                    "instance unavailable, preserving last-known active signers"
                );
                active_signers.extend(entry.signers.iter().copied());
                // An empty cache cannot name the signers of an unhealthy instance first
                // observed after a restart, and a missing instance could have changed
                // signers since its cached addresses were last refreshed.
                if entry.signers.is_empty() || !unhealthy_instance_ids.contains(instance_id) {
                    unresolved_instance_ids.insert(instance_id.clone());
                }
                true
            } else {
                warn!(
                    instance = %instance_id,
                    ttl_cycles = entry.ttl_cycles,
                    max_ttl_cycles = self.instance_cache_ttl_cycles,
                    "last-known active signer cache expired for unavailable instance"
                );
                false
            }
        });

        RegistrarMetrics::active_signers_count().set(active_signers.len() as f64);
        RegistrarMetrics::registerable_signers_count().set(registerable_signers.len() as f64);
        RegistrarMetrics::unresolved_instances_count().set(unresolved_instance_ids.len() as f64);

        let pending = pending.collect::<Vec<_>>();
        resolution.cancel = pending
            .iter()
            .filter(|(signer, instance_id)| {
                !registerable_signers.iter().any(|entry| entry.signer == **signer)
                    && !unresolved_instance_ids.contains(*instance_id)
            })
            .map(|(signer, _)| **signer)
            .collect();
        let mut spawned_signers = HashSet::new();
        for entry in registerable_signers {
            let is_pending = pending.iter().any(|(signer, _)| **signer == entry.signer);
            if !is_pending && spawned_signers.insert(entry.signer) {
                resolution.spawn.push(entry);
            }
        }

        if unresolved_instance_ids.is_empty() {
            active_signers.extend(pending.iter().map(|(signer, _)| **signer));
            active_signers.extend(spawned_signers);
            resolution.orphan_cleanup = Some(ProtectedSigners { signers: active_signers });
        }
        resolution
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fmt::Debug,
        sync::{Arc, Mutex},
    };

    use tracing::{
        Event, Level, Subscriber,
        field::{Field, Visit},
    };
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    use super::*;
    use crate::{
        RegistrationTaskSet,
        test_utils::{EP1, EP2, EP3, healthy_prover_instance},
    };

    const SIGNER: Address = Address::repeat_byte(1);
    const OTHER_SIGNER: Address = Address::repeat_byte(2);
    const ABSENT_SIGNER: Address = Address::repeat_byte(3);

    fn registerable(endpoint: &str, signers: &[Address]) -> (ProverInstance, InstanceObservation) {
        let instance = healthy_prover_instance(endpoint);
        let registerable = signers
            .iter()
            .map(|signer| RegisterableSigner {
                instance: instance.clone(),
                signer: *signer,
                attestation: vec![1],
            })
            .collect();
        (instance, InstanceObservation::Resolved { signers: signers.to_vec(), registerable })
    }

    fn spawned(result: &SignerReconciliation) -> Vec<(Address, &str)> {
        result
            .spawn
            .iter()
            .map(|entry| (entry.signer, entry.instance.instance_id.as_str()))
            .collect()
    }

    fn spawn_pending(tasks: &mut RegistrationTaskSet, signer: Address, instance_id: String) {
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        tasks.spawn(signer, instance_id, cancel, async move {
            task_cancel.cancelled().await;
            Ok(())
        });
    }

    #[test]
    fn spawns_once_per_distinct_signer_from_its_first_instance() {
        let result = SignerReconciler::new(2).step(
            vec![registerable(EP1, &[SIGNER]), registerable(EP2, &[SIGNER, OTHER_SIGNER])],
            std::iter::empty(),
        );
        assert_eq!(
            spawned(&result),
            vec![
                (SIGNER, healthy_prover_instance(EP1).instance_id.as_str()),
                (OTHER_SIGNER, healthy_prover_instance(EP2).instance_id.as_str()),
            ]
        );
    }

    #[tokio::test]
    async fn keeps_registerable_and_unresolved_pending_tasks_and_cancels_the_rest() {
        let mut tasks = RegistrationTaskSet::default();
        let unresolved = healthy_prover_instance(EP2);
        spawn_pending(&mut tasks, SIGNER, healthy_prover_instance(EP1).instance_id);
        spawn_pending(&mut tasks, OTHER_SIGNER, unresolved.instance_id.clone());
        spawn_pending(&mut tasks, ABSENT_SIGNER, healthy_prover_instance(EP3).instance_id);

        let result = SignerReconciler::new(2).step(
            vec![registerable(EP1, &[SIGNER]), (unresolved, InstanceObservation::Failed)],
            tasks.pending(),
        );

        assert_eq!(result.cancel, vec![ABSENT_SIGNER]);
        assert!(result.spawn.is_empty());
        tasks.drain().await;
    }

    #[tokio::test]
    async fn cancelled_unreaped_task_blocks_respawn_and_stays_protected() {
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, SIGNER, healthy_prover_instance(EP1).instance_id);
        tasks.cancel(&SIGNER);
        let (instance, InstanceObservation::Resolved { registerable, .. }) =
            registerable(EP1, &[SIGNER])
        else {
            unreachable!()
        };

        let result = SignerReconciler::new(2).step(
            vec![(instance, InstanceObservation::Resolved { signers: vec![], registerable })],
            tasks.pending(),
        );

        assert!(result.spawn.is_empty());
        assert!(result.orphan_cleanup.unwrap().contains(&SIGNER));
        tasks.drain().await;
    }

    #[test]
    fn protects_signers_spawned_this_cycle() {
        let (instance, InstanceObservation::Resolved { registerable, .. }) =
            registerable(EP1, &[SIGNER])
        else {
            unreachable!()
        };
        let result = SignerReconciler::new(2).step(
            vec![(instance, InstanceObservation::Resolved { signers: vec![], registerable })],
            std::iter::empty(),
        );
        assert_eq!(spawned(&result).len(), 1);
        assert!(result.orphan_cleanup.unwrap().contains(&SIGNER));
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn repeated_cancel_decisions_count_one_cancellation() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let mut tasks = RegistrationTaskSet::default();
        let mut reconciler = SignerReconciler::new(2);
        metrics::with_local_recorder(&recorder, || {
            spawn_pending(&mut tasks, SIGNER, healthy_prover_instance(EP1).instance_id);
            for _ in 0..2 {
                for signer in reconciler.step(vec![], tasks.pending()).cancel {
                    tasks.cancel(&signer);
                }
            }
        });
        let snapshot = snapshotter.snapshot().into_vec();
        let cancelled = snapshot
            .iter()
            .find(|(key, _, _, _)| key.key().name() == "base_registrar.proof_tasks_cancelled")
            .map(|(_, _, _, value)| value);
        assert_eq!(cancelled, Some(&metrics_util::debugging::DebugValue::Counter(1)));
        tasks.drain().await;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CapturedEvent {
        level: Level,
        fields: HashMap<String, String>,
    }

    impl Visit for CapturedEvent {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            self.fields.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    struct EventCapture(Arc<Mutex<Vec<CapturedEvent>>>);

    impl<S: Subscriber> Layer<S> for EventCapture {
        fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
            let mut captured =
                CapturedEvent { level: *event.metadata().level(), fields: HashMap::new() };
            event.record(&mut captured);
            self.0.lock().unwrap().push(captured);
        }
    }

    #[test]
    fn missing_instance_warnings_report_grace_and_expiration() {
        let events = Arc::new(Mutex::new(Vec::new()));
        // Two dispatchers prevent parallel tests from caching this callsite as disabled.
        let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing_subscriber::registry().with(EventCapture(Arc::clone(&events)));
        let instance = healthy_prover_instance(EP1);
        let mut reconciler = SignerReconciler::new(2);

        tracing::subscriber::with_default(subscriber, || {
            reconciler.step(
                vec![(
                    instance.clone(),
                    InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
                )],
                std::iter::empty(),
            );
            for _ in 0..3 {
                reconciler.step(vec![], std::iter::empty());
            }
        });

        let events = events.lock().unwrap();
        assert_eq!(
            events.len(),
            3,
            "expected two preservation warnings and one expiration warning"
        );
        for (event, ttl_cycles) in events.iter().zip([1, 2, 3]) {
            let mut expected_fields = HashMap::from([
                ("instance".into(), instance.instance_id.clone()),
                ("ttl_cycles".into(), ttl_cycles.to_string()),
                ("max_ttl_cycles".into(), "2".into()),
            ]);
            let message = if ttl_cycles <= 2 {
                expected_fields.insert("cached_signers".into(), "1".into());
                "instance unavailable, preserving last-known active signers"
            } else {
                "last-known active signer cache expired for unavailable instance"
            };
            expected_fields.insert("message".into(), message.into());
            assert_eq!(
                event,
                &CapturedEvent { level: Level::WARN, fields: expected_fields },
                "unexpected warning at grace cycle {ttl_cycles}"
            );
        }
    }

    #[tokio::test]
    async fn protects_active_and_cancelled_pending_signers() {
        let mut tasks = RegistrationTaskSet::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        let pending_signer = Address::repeat_byte(2);
        tasks.spawn(pending_signer, "absent".into(), cancel, async move {
            task_cancel.cancelled().await;
            Ok(())
        });
        tasks.cancel(&pending_signer);
        let result = SignerReconciler::new(2).step(
            vec![(
                healthy_prover_instance(EP1),
                InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
            )],
            tasks.pending(),
        );
        let protected = result.orphan_cleanup.unwrap();
        assert!(protected.contains(&SIGNER));
        assert!(protected.contains(&pending_signer));
        assert!(!protected.contains(&Address::ZERO));
        tasks.drain().await;
    }

    #[tokio::test]
    async fn unavailable_attestations_block_cleanup() {
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, healthy_prover_instance(EP1).instance_id);
        let mut reconciler = SignerReconciler::new(2);
        let result = reconciler.step(
            vec![(
                healthy_prover_instance(EP1),
                InstanceObservation::AttestationsUnavailable { signers: vec![SIGNER] },
            )],
            tasks.pending(),
        );
        assert!(result.cancel.is_empty());
        assert!(result.orphan_cleanup.is_none());
        assert!(result.spawn.is_empty());
        tasks.drain().await;
    }

    #[tokio::test]
    async fn empty_discovery_allows_cleanup() {
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, healthy_prover_instance(EP1).instance_id);
        let result = SignerReconciler::new(2).step(vec![], tasks.pending());
        assert_eq!(result.cancel, vec![OTHER_SIGNER]);
        let protected = result.orphan_cleanup.unwrap();
        assert!(!protected.contains(&SIGNER));
        assert!(result.spawn.is_empty());
        tasks.drain().await;
    }

    #[tokio::test]
    async fn missing_signers_block_cleanup_until_grace_expires() {
        let mut reconciler = SignerReconciler::new(2);
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, healthy_prover_instance(EP1).instance_id);
        reconciler.step(
            vec![(
                healthy_prover_instance(EP1),
                InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
            )],
            std::iter::empty(),
        );
        for _ in 0..2 {
            let result = reconciler.step(vec![], tasks.pending());
            assert!(result.cancel.is_empty());
            assert!(result.orphan_cleanup.is_none());
            assert!(result.spawn.is_empty());
        }
        let expired = reconciler.step(vec![], tasks.pending());
        assert_eq!(expired.cancel, vec![OTHER_SIGNER]);
        assert!(!expired.orphan_cleanup.unwrap().contains(&SIGNER));
        tasks.drain().await;
    }

    #[tokio::test]
    async fn initially_unreachable_defers_exactly_one_grace_period() {
        let mut reconciler = SignerReconciler::new(2);
        let instance = healthy_prover_instance(EP1);
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, instance.instance_id.clone());
        for cycle in 1..=5 {
            let result = reconciler
                .step(vec![(instance.clone(), InstanceObservation::Unreachable)], tasks.pending());
            assert!(result.spawn.is_empty());
            if cycle <= 2 {
                assert!(result.cancel.is_empty());
                assert!(result.orphan_cleanup.is_none());
            } else {
                assert_eq!(result.cancel, vec![OTHER_SIGNER]);
                assert!(!result.orphan_cleanup.unwrap().contains(&SIGNER));
            }
        }
        tasks.drain().await;
    }

    #[tokio::test]
    async fn discovered_failure_blocks_cleanup_without_aging_cache() {
        let mut reconciler = SignerReconciler::new(2);
        let instance = healthy_prover_instance(EP1);
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, SIGNER, instance.instance_id.clone());
        spawn_pending(&mut tasks, ABSENT_SIGNER, healthy_prover_instance(EP2).instance_id);
        reconciler.step(
            vec![(
                instance.clone(),
                InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
            )],
            std::iter::empty(),
        );
        reconciler.step(vec![], std::iter::empty());
        for _ in 0..3 {
            let healthy = healthy_prover_instance(crate::test_utils::EP2);
            let result = reconciler.step(
                vec![
                    (instance.clone(), InstanceObservation::Failed),
                    (
                        healthy.clone(),
                        InstanceObservation::Resolved {
                            signers: vec![Address::repeat_byte(2)],
                            registerable: vec![RegisterableSigner {
                                instance: healthy,
                                signer: Address::repeat_byte(2),
                                attestation: vec![1],
                            }],
                        },
                    ),
                ],
                tasks.pending(),
            );
            assert_eq!(result.cancel, vec![ABSENT_SIGNER]);
            assert!(result.orphan_cleanup.is_none());
            assert_eq!(result.spawn.len(), 1);
        }
        tasks.drain().await;
        let result = reconciler.step(
            vec![
                (instance.clone(), InstanceObservation::Unreachable),
                (
                    healthy_prover_instance(crate::test_utils::EP2),
                    InstanceObservation::Resolved { signers: vec![], registerable: vec![] },
                ),
            ],
            std::iter::empty(),
        );
        assert!(result.orphan_cleanup.unwrap().contains(&SIGNER));
        let expired =
            reconciler.step(vec![(instance, InstanceObservation::Unreachable)], std::iter::empty());
        assert!(!expired.orphan_cleanup.unwrap().contains(&SIGNER));
    }

    #[tokio::test]
    async fn cached_unreachable_signers_remain_protected_without_blocking_cleanup() {
        let mut reconciler = SignerReconciler::new(2);
        let instance = healthy_prover_instance(EP1);
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, instance.instance_id.clone());
        reconciler.step(
            vec![(
                instance.clone(),
                InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
            )],
            std::iter::empty(),
        );
        for _ in 0..2 {
            let result = reconciler
                .step(vec![(instance.clone(), InstanceObservation::Unreachable)], tasks.pending());
            assert_eq!(result.cancel, vec![OTHER_SIGNER]);
            assert!(result.spawn.is_empty());
            assert!(result.orphan_cleanup.unwrap().contains(&SIGNER));
        }
        for _ in 0..2 {
            let expired = reconciler
                .step(vec![(instance.clone(), InstanceObservation::Unreachable)], tasks.pending());
            assert_eq!(expired.cancel, vec![OTHER_SIGNER]);
            assert!(!expired.orphan_cleanup.unwrap().contains(&SIGNER));
        }
        tasks.drain().await;
    }

    #[test]
    fn refresh_resets_missing_grace_period() {
        let mut reconciler = SignerReconciler::new(2);
        let instance = healthy_prover_instance(EP1);
        for _ in 0..2 {
            let result = reconciler.step(
                vec![(
                    instance.clone(),
                    InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
                )],
                std::iter::empty(),
            );
            assert!(result.orphan_cleanup.unwrap().contains(&SIGNER));
            assert!(reconciler.step(vec![], std::iter::empty()).orphan_cleanup.is_none());
        }
        assert!(reconciler.step(vec![], std::iter::empty()).orphan_cleanup.is_none());
        assert!(
            !reconciler.step(vec![], std::iter::empty()).orphan_cleanup.unwrap().contains(&SIGNER)
        );
    }

    #[tokio::test]
    async fn draining_instances_protect_all_signers_without_registration() {
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, ABSENT_SIGNER, healthy_prover_instance(EP1).instance_id);
        let signers = vec![SIGNER, Address::repeat_byte(2)];
        let result = SignerReconciler::new(2).step(
            vec![(
                crate::test_utils::prover_instance(EP1, crate::InstanceHealthStatus::Draining),
                InstanceObservation::Resolved { signers: signers.clone(), registerable: vec![] },
            )],
            tasks.pending(),
        );
        assert_eq!(result.cancel, vec![ABSENT_SIGNER]);
        assert!(result.spawn.is_empty());
        let protected = result.orphan_cleanup.unwrap();
        for signer in signers {
            assert!(protected.contains(&signer));
        }
        tasks.drain().await;
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn failed_discovered_instances_do_not_contribute_cached_active_signers() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let mut reconciler = SignerReconciler::new(2);
            let instance = healthy_prover_instance(EP1);
            reconciler.step(
                vec![(
                    instance.clone(),
                    InstanceObservation::Resolved { signers: vec![SIGNER], registerable: vec![] },
                )],
                std::iter::empty(),
            );
            reconciler.step(vec![(instance, InstanceObservation::Failed)], std::iter::empty());
        });
        let snapshot = snapshotter.snapshot().into_vec();
        for (name, expected) in [
            ("base_registrar.active_signers_count", 0.0),
            ("base_registrar.registerable_signers_count", 0.0),
            ("base_registrar.unresolved_instances_count", 1.0),
            ("base_registrar.discovered_instances_count", 1.0),
        ] {
            let value = &snapshot.iter().find(|(key, _, _, _)| key.key().name() == name).unwrap().3;
            assert_eq!(value, &metrics_util::debugging::DebugValue::Gauge(expected.into()));
        }
    }

    #[test]
    fn attestation_failures_refresh_and_protect_resolved_signers() {
        let mut reconciler = SignerReconciler::new(2);
        let instance = healthy_prover_instance(EP1);
        reconciler.step(
            vec![(
                instance.clone(),
                InstanceObservation::Resolved {
                    signers: vec![Address::repeat_byte(2)],
                    registerable: vec![],
                },
            )],
            std::iter::empty(),
        );
        reconciler.step(vec![], std::iter::empty());
        let result = reconciler.step(
            vec![(
                instance.clone(),
                InstanceObservation::AttestationsUnavailable { signers: vec![SIGNER, SIGNER] },
            )],
            std::iter::empty(),
        );
        assert!(result.orphan_cleanup.is_none());
        assert!(result.spawn.is_empty());
        for _ in 0..2 {
            let result = reconciler.step(
                vec![(instance.clone(), InstanceObservation::Unreachable)],
                std::iter::empty(),
            );
            let protected = result.orphan_cleanup.unwrap();
            assert!(protected.contains(&SIGNER));
            assert!(!protected.contains(&Address::repeat_byte(2)));
        }
        let result =
            reconciler.step(vec![(instance, InstanceObservation::Unreachable)], std::iter::empty());
        assert!(!result.orphan_cleanup.unwrap().contains(&SIGNER));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn unresolved_cycles_count_cached_and_attested_active_signers() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let instance = healthy_prover_instance(EP1);
        let mut reconciler = SignerReconciler::new(2);
        for (observations, expected) in [
            (
                vec![(
                    instance.clone(),
                    InstanceObservation::Resolved {
                        signers: vec![SIGNER, SIGNER],
                        registerable: vec![RegisterableSigner {
                            instance: instance.clone(),
                            signer: SIGNER,
                            attestation: vec![1],
                        }],
                    },
                )],
                [1.0, 1.0, 0.0, 1.0],
            ),
            (vec![], [1.0, 0.0, 1.0, 0.0]),
            (
                vec![(
                    instance.clone(),
                    InstanceObservation::AttestationsUnavailable { signers: vec![SIGNER, SIGNER] },
                )],
                [1.0, 0.0, 1.0, 1.0],
            ),
            (vec![(instance, InstanceObservation::Unreachable)], [1.0, 0.0, 0.0, 1.0]),
            (vec![], [1.0, 0.0, 1.0, 0.0]),
            (vec![], [0.0, 0.0, 0.0, 0.0]),
        ] {
            metrics::with_local_recorder(&recorder, || {
                reconciler.step(observations, std::iter::empty());
            });
            let snapshot = snapshotter.snapshot().into_vec();
            for (name, expected) in [
                "base_registrar.active_signers_count",
                "base_registrar.registerable_signers_count",
                "base_registrar.unresolved_instances_count",
                "base_registrar.discovered_instances_count",
            ]
            .into_iter()
            .zip(expected)
            {
                let value =
                    &snapshot.iter().find(|(key, _, _, _)| key.key().name() == name).unwrap().3;
                assert_eq!(
                    value,
                    &metrics_util::debugging::DebugValue::Gauge(expected.into()),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn partial_discovery_blocks_cleanup_and_preserves_cache_while_registering_healthy() {
        let mut reconciler = SignerReconciler::new(2);
        let ep1 = healthy_prover_instance(EP1);
        let ep2 = healthy_prover_instance(EP2);
        let mut tasks = RegistrationTaskSet::default();
        spawn_pending(&mut tasks, OTHER_SIGNER, ep2.instance_id.clone());
        spawn_pending(&mut tasks, ABSENT_SIGNER, healthy_prover_instance(EP3).instance_id);

        reconciler.step(
            vec![(
                ep2.clone(),
                InstanceObservation::Resolved { signers: vec![OTHER_SIGNER], registerable: vec![] },
            )],
            std::iter::empty(),
        );
        // Age ep2 once while absent so one cycle of grace remains.
        reconciler.step(vec![], std::iter::empty());

        for _ in 0..3 {
            let result = reconciler.step_with_unresolved(
                vec![registerable(EP1, &[SIGNER])],
                std::slice::from_ref(&ep2.instance_id),
                tasks.pending(),
            );
            assert_eq!(result.cancel, vec![ABSENT_SIGNER]);
            assert!(result.orphan_cleanup.is_none());
            assert_eq!(spawned(&result), vec![(SIGNER, ep1.instance_id.as_str())]);
        }
        tasks.drain().await;

        // ep2's cached entry did not age while unresolved in discovery; one grace cycle remains.
        let still_protected = reconciler.step(
            vec![
                (ep1, InstanceObservation::Resolved { signers: vec![], registerable: vec![] }),
                (ep2.clone(), InstanceObservation::Unreachable),
            ],
            std::iter::empty(),
        );
        assert!(still_protected.orphan_cleanup.unwrap().contains(&OTHER_SIGNER));
        let expired =
            reconciler.step(vec![(ep2, InstanceObservation::Unreachable)], std::iter::empty());
        assert!(!expired.orphan_cleanup.unwrap().contains(&OTHER_SIGNER));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn unresolved_discovery_counts_toward_discovered_and_unresolved_metrics() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let unresolved_id = "i-missing".to_string();
        let result = metrics::with_local_recorder(&recorder, || {
            SignerReconciler::new(2).step_with_unresolved(
                vec![],
                std::slice::from_ref(&unresolved_id),
                std::iter::empty(),
            )
        });
        assert!(result.orphan_cleanup.is_none());
        let snapshot = snapshotter.snapshot().into_vec();
        for (name, expected) in [
            ("base_registrar.active_signers_count", 0.0),
            ("base_registrar.registerable_signers_count", 0.0),
            ("base_registrar.unresolved_instances_count", 1.0),
            ("base_registrar.discovered_instances_count", 1.0),
        ] {
            let value = &snapshot.iter().find(|(key, _, _, _)| key.key().name() == name).unwrap().3;
            assert_eq!(value, &metrics_util::debugging::DebugValue::Gauge(expected.into()));
        }
    }
}
