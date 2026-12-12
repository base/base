import Mempool

-- check.sh fails unless each line names only Lean's standard axioms.
#print axioms Mempool.lane_order
#print axioms Mempool.ready_prefix
#print axioms Mempool.run_inv
#print axioms Mempool.admit_evicts_lower
#print axioms Mempool.admit_refusal_unchanged
#print axioms Mempool.pool_full_minTip
#print axioms Mempool.run_seq
#print axioms Mempool.admit_promise
#print axioms Mempool.admit_liveness
#print axioms Mempool.conditions_iff_eval
#print axioms Mempool.expired_final
#print axioms Mempool.no_equal_on_monotone
#print axioms Mempool.ready_jointly_funded
#print axioms Mempool.ready_first
#print axioms Mempool.ready_succ
#print axioms Mempool.woken_after_prefix
#print axioms Mempool.run_fresh
#print axioms Mempool.evict_closed
#print axioms Mempool.gapped_never_starves
#print axioms Mempool.apply_conservation
#print axioms Mempool.wake_complete
#print axioms Mempool.sync_conservation
#print axioms Mempool.view_wake_consistency
#print axioms Mempool.readyList_sorted
#print axioms Mempool.ring_bounded
#print axioms Mempool.report_stale_noop
#print axioms Mempool.rechecked_stale_preserves_inflight
