//! Benchmarks what [`DeadlineInspector`] costs the scout: no inspector, an inspector with no step
//! hooks, and the deadline inspector across clock check intervals.
//!
//! Each iteration executes one transaction. `tight_loop` is arithmetic and jumps with no state
//! access. `mixed` reads and writes storage, hashes, and makes nested calls.

#[path = "fixtures/deadline_workloads.rs"]
mod fixture;

use std::{hint::black_box, time::Duration};

use base_common_evm::BaseEvmTypes;
use base_execution_lookahead::{DeadlineInspector, LookaheadLimits, SharedDeadlineInspector};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use evm2::{Evm, Inspector, InspectorConfig};

const INTERVALS: [u32; 4] = [16, 64, 256, 1024];

/// An installed inspector that observes no instruction.
#[derive(Debug)]
pub struct NoStepsInspector;

impl Inspector<BaseEvmTypes> for NoStepsInspector {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::without_steps()
    }
}

fn deadline_inspector_benches(c: &mut Criterion) {
    let tx = fixture::tx();
    let limits = LookaheadLimits::with_deadline(Duration::from_secs(60), true);
    for (workload, code) in fixture::workloads() {
        let mut group = c.benchmark_group(format!("deadline_inspector/{workload}"));
        let mut run = |id: BenchmarkId,
                       mut evm: Evm<'static, BaseEvmTypes>,
                       shared: Option<SharedDeadlineInspector>| {
            group.bench_function(id, |b| {
                b.iter(|| {
                    if let Some(shared) = &shared {
                        shared.0.borrow_mut().arm(limits);
                    }
                    let result = evm.transact(&tx).expect("evm executes").discard();
                    assert!(result.status);
                    black_box(result)
                });
            });
        };

        run(BenchmarkId::from_parameter("no_inspector"), fixture::evm(&code), None);

        let mut no_steps = fixture::evm(&code);
        no_steps.set_inspector(NoStepsInspector);
        run(BenchmarkId::from_parameter("no_step_hooks"), no_steps, None);

        for interval in INTERVALS {
            let shared = SharedDeadlineInspector::new(DeadlineInspector::new(interval));
            let mut armed = fixture::evm(&code);
            armed.set_inspector(shared.clone());
            run(BenchmarkId::new("deadline", interval), armed, Some(shared));
        }
        group.finish();
    }
}

criterion_group!(benches, deadline_inspector_benches);
criterion_main!(benches);
