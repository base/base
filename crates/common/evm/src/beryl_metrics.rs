//! Metrics observer for Beryl-native precompile calls.

#[cfg(feature = "metrics")]
use alloc::borrow::Cow;
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "metrics")]
use std::{cell::RefCell, collections::HashMap};

#[cfg(feature = "metrics")]
use base_common_precompiles::PrecompileCallStatus;
use base_common_precompiles::{
    PrecompileCallMetric, PrecompileCallObserver, PrecompileCallOutcome,
};
#[cfg(feature = "metrics")]
use metrics::SharedString;

#[cfg(feature = "metrics")]
base_metrics::define_metrics! {
    base.beryl.precompile,
    struct = BerylPrecompileMetrics,
    #[describe("Total Beryl native precompile calls")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    #[label(status)]
    calls_total: counter,
    #[describe("Beryl native precompile errors by bounded class")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    #[label(error)]
    errors_total: counter,
    #[describe("Successful Beryl native precompile calls that reported zero gas used")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    zero_gas_success_total: counter,
    #[describe("B-20 tokens created by variant")]
    #[label(name = "variant", default = ["asset", "stablecoin"])]
    b20_created_total: counter,
    #[describe("Beryl native precompile batch item counts")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    batch_items: histogram,
    #[describe("Beryl native precompile internal call counts")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    internal_calls: histogram,
    #[describe("Beryl native precompile internal call byte totals")]
    #[label(precompile)]
    #[label(method)]
    #[label(variant)]
    internal_call_bytes: histogram,
}

#[cfg(feature = "metrics")]
#[inline]
fn record_cached_call_counter(
    recorder_id: usize,
    precompile: &'static str,
    method: &'static str,
    variant: &'static str,
    status: &'static str,
) {
    type Key = (usize, &'static str, &'static str, &'static str, &'static str);
    thread_local! {
        static CACHE: RefCell<HashMap<Key, metrics::Counter>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        let key = (recorder_id, precompile, method, variant, status);
        let mut map = cache.borrow_mut();
        if let Some(counter) = map.get(&key) {
            counter.increment(1);
            return;
        }
        let counter = BerylPrecompileMetrics::calls_total(
            precompile,
            SharedString::const_str(method),
            variant,
            status,
        );
        counter.increment(1);
        map.insert(key, counter);
    });
}

#[cfg(test)]
static RECORDED_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Concrete observer that emits Beryl precompile metrics through the node metrics recorder.
#[derive(Debug, Default, Clone, Copy)]
pub struct BerylPrecompileMetricsObserver;

impl BerylPrecompileMetricsObserver {
    /// Resets the test-only call counter.
    #[cfg(test)]
    pub fn reset_recorded_calls_for_test() {
        RECORDED_CALLS.store(0, Ordering::SeqCst);
    }

    /// Returns the test-only call counter.
    #[cfg(test)]
    pub fn recorded_calls_for_test() -> usize {
        RECORDED_CALLS.load(Ordering::SeqCst)
    }
}

impl PrecompileCallObserver for BerylPrecompileMetricsObserver {
    fn record_call(&self, call: &PrecompileCallMetric, outcome: &PrecompileCallOutcome) {
        #[cfg(test)]
        RECORDED_CALLS.fetch_add(1, Ordering::SeqCst);

        #[cfg(feature = "metrics")]
        {
            let mut recorder_id = 0usize;
            metrics::with_recorder(|recorder| {
                recorder_id = core::ptr::from_ref(recorder).cast::<()>() as usize;
            });
            if recorder_id == 0 {
                return;
            }
            let variant = call.variant_label();
            let status = outcome.status.as_label();
            if let Cow::Borrowed(method_str) = &call.method {
                record_cached_call_counter(
                    recorder_id,
                    call.precompile,
                    method_str,
                    variant,
                    status,
                );
                if let Some(error) = outcome.error {
                    BerylPrecompileMetrics::errors_total(
                        call.precompile,
                        SharedString::const_str(method_str),
                        variant,
                        error.as_label(),
                    )
                    .increment(1);
                }
                if outcome.status == PrecompileCallStatus::Success && outcome.gas_used == 0 {
                    BerylPrecompileMetrics::zero_gas_success_total(
                        call.precompile,
                        SharedString::const_str(method_str),
                        variant,
                    )
                    .increment(1);
                }
            } else {
                let method: SharedString = SharedString::from(call.method.clone().into_owned());
                BerylPrecompileMetrics::calls_total(
                    call.precompile,
                    method.clone(),
                    variant,
                    status,
                )
                .increment(1);
                if let Some(error) = outcome.error {
                    BerylPrecompileMetrics::errors_total(
                        call.precompile,
                        method.clone(),
                        variant,
                        error.as_label(),
                    )
                    .increment(1);
                }
                if outcome.status == PrecompileCallStatus::Success && outcome.gas_used == 0 {
                    BerylPrecompileMetrics::zero_gas_success_total(
                        call.precompile,
                        method,
                        variant,
                    )
                    .increment(1);
                }
            }
        }
        #[cfg(not(feature = "metrics"))]
        let _ = (call, outcome);
    }

    fn record_b20_created(&self, variant: &'static str) {
        #[cfg(feature = "metrics")]
        BerylPrecompileMetrics::b20_created_total(variant).increment(1);
        #[cfg(not(feature = "metrics"))]
        let _ = variant;
    }

    fn record_batch_items(&self, call: &PrecompileCallMetric, count: usize) {
        #[cfg(feature = "metrics")]
        BerylPrecompileMetrics::batch_items(
            call.precompile,
            match &call.method {
                Cow::Borrowed(s) => SharedString::const_str(s),
                Cow::Owned(s) => SharedString::from(s.clone()),
            },
            call.variant_label(),
        )
        .record(count as f64);
        #[cfg(not(feature = "metrics"))]
        let _ = (call, count);
    }

    fn record_internal_calls(&self, call: &PrecompileCallMetric, calls: usize, bytes: usize) {
        #[cfg(feature = "metrics")]
        {
            let method: SharedString = match &call.method {
                Cow::Borrowed(s) => SharedString::const_str(s),
                Cow::Owned(s) => SharedString::from(s.clone()),
            };
            let variant = call.variant_label();
            BerylPrecompileMetrics::internal_calls(call.precompile, method.clone(), variant)
                .record(calls as f64);
            BerylPrecompileMetrics::internal_call_bytes(call.precompile, method, variant)
                .record(bytes as f64);
        }
        #[cfg(not(feature = "metrics"))]
        let _ = (call, calls, bytes);
    }
}
