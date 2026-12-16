#!/usr/bin/env bash
# Runs the curated deterministic iai-callgrind benchmark subset, printing raw
# instruction counts to stdout for iai_compare.py to diff base against head.
#
# bench-iai.yml hoists the head commit's copy of this script and runs it against
# both the base and head trees, so an identical bench list runs on each side. A
# bench that does not exist on the base commit — e.g. the PR that first introduces
# it — simply produces no output for that side and is reported as "new" rather
# than failing the run. `set -e` is deliberately omitted so one missing or broken
# bench never suppresses the others; the advisory benches' failures are ignored.
#
# The gated bench (see bench-iai.yml --gate) is different: its cargo status is
# this script's exit status, and a commit without it prints iai_compare.py's
# GATED_ABSENT line, so the gate can tell "not on this commit" from "failed".
# RUN_GATE=false (set by bench-iai.yml when no relevant path changed) runs it as
# an advisory bench instead.
set -uo pipefail

run() {
  echo "::group::$*"
  "$@"
  local status=$?
  echo "::endgroup::"
  return "$status"
}

run cargo bench -p base-common-flz --bench flz_iai
run cargo bench -p base-protocol --bench frame_parse_iai
run cargo bench -p base-protocol --bench batch_transaction_iai
run cargo bench -p base-consensus-derive --bench batch_queue_iai --features test-utils
run cargo bench -p base-execution-payload-builder --bench native_candidate_scan_iai
run cargo bench -p base-execution-payload-builder --bench validity_conditions_iai
run cargo bench -p base-execution-evm --bench block_execution_iai
run cargo bench -p base-execution-evm --bench block_assembly_iai
run cargo bench -p base-execution-txpool --bench builder_insert_iai
run cargo bench -p base-execution-txpool --bench pool_validation_iai

gated_status=0
native_bench=crates/execution/payload/benches/native_build_loop_iai.rs
if [ "${RUN_GATE:-true}" != true ]; then
  echo "iai-subset: gate off (RUN_GATE=$RUN_GATE); gated bench runs as advisory"
  run cargo bench -p base-execution-payload-builder --bench native_build_loop_iai
elif [ ! -f "$native_bench" ] || grep -q '^fn resting_predicates(' "$native_bench"; then
  # The former builder-side hold workload is not a baseline for pool dormancy.
  echo "iai-subset: gated bench absent on this commit"
else
  run cargo bench -p base-execution-payload-builder --bench native_build_loop_iai || gated_status=$?
fi
exit "$gated_status"
