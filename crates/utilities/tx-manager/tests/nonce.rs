//! Integration tests for [`NonceManager`] with an Anvil backend.

use std::time::Duration;

use alloy_network::EthereumWallet;
use alloy_node_bindings::Anvil;
use alloy_primitives::{Address, U256};
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use alloy_rpc_types_eth::TransactionRequest;
use alloy_signer_local::PrivateKeySigner;
use base_tx_manager::{NonceLease, NonceManager, TxManagerError};
use rayon::prelude::*;

/// Helper: spawns an Anvil instance and returns a [`NonceManager`] wired to
/// the first default account.
fn setup() -> (NonceManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
    let anvil = Anvil::new().spawn();
    let url = anvil.endpoint_url();
    let provider = RootProvider::new_http(url);
    let address = anvil.addresses()[0];
    let manager = NonceManager::new(provider, address, Duration::from_secs(10));
    (manager, anvil)
}

#[tokio::test]
async fn first_call_fetches_nonce_from_provider() {
    let (manager, _anvil) = setup();

    let guard = manager.next_nonce().await.expect("should fetch nonce");
    // Fresh Anvil account has zero transactions.
    assert_eq!(guard.nonce(), 0);
}

#[tokio::test]
async fn subsequent_calls_increment_locally() {
    let (manager, _anvil) = setup();

    let g0 = manager.next_nonce().await.expect("first nonce");
    assert_eq!(g0.nonce(), 0);
    g0.commit();

    let g1 = manager.next_nonce().await.expect("second nonce");
    assert_eq!(g1.nonce(), 1);
    g1.commit();

    let g2 = manager.next_nonce().await.expect("third nonce");
    assert_eq!(g2.nonce(), 2);
}

#[tokio::test]
async fn rollback_restores_nonce() {
    let (manager, _anvil) = setup();

    // Lease nonces 0 and 1, commit them to advance the cache.
    let g0 = manager.next_nonce().await.unwrap();
    assert_eq!(g0.nonce(), 0);
    g0.commit();

    let g1 = manager.next_nonce().await.unwrap();
    assert_eq!(g1.nonce(), 1);
    g1.commit();

    // Lease nonce 2, then drop it without committing.
    let g2 = manager.next_nonce().await.unwrap();
    assert_eq!(g2.nonce(), 2);
    drop(g2);

    // Next call should reuse nonce 2.
    let g2_again = manager.next_nonce().await.unwrap();
    assert_eq!(g2_again.nonce(), 2);
}

#[tokio::test]
async fn reset_forces_fresh_chain_fetch() {
    let (manager, _anvil) = setup();

    // Advance the local cache to nonce 2.
    let g0 = manager.next_nonce().await.unwrap();
    g0.commit();
    let g1 = manager.next_nonce().await.unwrap();
    g1.commit();

    // Reset clears the cache.
    manager.reset();

    // Next call fetches from chain — still 0 since no tx was sent.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_get_unique_sequential_nonces() {
    let (manager, _anvil) = setup();

    let mut handles = Vec::new();
    for _ in 0..10 {
        let mgr = manager.clone();
        handles.push(tokio::spawn(async move {
            let guard = mgr.next_nonce().await.unwrap();
            guard.commit()
        }));
    }

    let mut nonces = Vec::new();
    for h in handles {
        nonces.push(h.await.unwrap());
    }

    nonces.sort();
    let expected: Vec<u64> = (0..10).collect();
    assert_eq!(nonces, expected, "all nonces should be unique and sequential");
}

#[tokio::test]
async fn provider_failure_returns_rpc_error() {
    // Point the provider at a non-listening port so the RPC call fails.
    let url = "http://127.0.0.1:1".parse().expect("valid url");
    let provider = RootProvider::new_http(url);
    let address = Address::ZERO;
    let manager = NonceManager::new(provider, address, Duration::from_secs(10));

    let err = manager.next_nonce().await.expect_err("should fail on unreachable provider");
    assert!(matches!(err, TxManagerError::Rpc(_)), "expected TxManagerError::Rpc, got {err:?}");
}

#[tokio::test]
async fn rpc_timeout_returns_rpc_error() {
    // Start a TCP listener that accepts connections but never responds,
    // simulating a hung RPC endpoint.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        // Accept one connection and hold it open indefinitely.
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });

    let url = format!("http://{addr}").parse().expect("valid url");
    let provider = RootProvider::new_http(url);
    let address = Address::ZERO;
    let manager = NonceManager::new(provider, address, Duration::from_millis(1));

    let err = manager.next_nonce().await.expect_err("should time out");
    match &err {
        TxManagerError::Rpc(msg) => {
            assert!(msg.contains("timed out"), "expected 'timed out' in message, got: {msg}",);
        }
        other => panic!("expected TxManagerError::Rpc, got {other:?}"),
    }
}

#[tokio::test]
async fn drop_without_commit_returns_nonce() {
    let (manager, _anvil) = setup();

    // Lease nonce 0 and drop without committing — lease must roll back so
    // cancelled futures never leave a nonce gap.
    let g0 = manager.next_nonce().await.unwrap();
    assert_eq!(g0.nonce(), 0);
    drop(g0);

    let g0_again = manager.next_nonce().await.unwrap();
    assert_eq!(g0_again.nonce(), 0);
    g0_again.commit();

    let g1 = manager.next_nonce().await.unwrap();
    assert_eq!(g1.nonce(), 1);
}

#[tokio::test]
async fn reset_then_rollback_interaction() {
    let (manager, _anvil) = setup();

    // Advance to nonce 2.
    let g0 = manager.next_nonce().await.unwrap();
    g0.commit();
    let g1 = manager.next_nonce().await.unwrap();
    g1.commit();

    // Reset forces a fresh fetch from chain (returns 0 since no txs sent).
    manager.reset();
    let g_fresh = manager.next_nonce().await.unwrap();
    assert_eq!(g_fresh.nonce(), 0);

    // Roll back the freshly-fetched nonce — next call should reuse 0.
    drop(g_fresh);
    let g_reused = manager.next_nonce().await.unwrap();
    assert_eq!(g_reused.nonce(), 0);
    g_reused.commit();

    // After consuming the reused nonce, the next one should be 1.
    let g_next = manager.next_nonce().await.unwrap();
    assert_eq!(g_next.nonce(), 1);
}

#[test]
fn nonce_lease_is_send() {
    // `NonceLease` must be `Send` so it can be moved into a `tokio::spawn`
    // task after nonce reservation in `send_async()`.
    /// Asserts that `T` implements [`Send`].
    fn assert_send<T: Send>() {}
    assert_send::<NonceLease>();
}

#[tokio::test(flavor = "multi_thread")]
async fn rayon_parallel_nonce_acquisition_produces_unique_nonces() {
    let (manager, _anvil) = setup();
    let handle = tokio::runtime::Handle::current();

    let nonces: Vec<u64> = (0..100)
        .into_par_iter()
        .map(|_| {
            let mgr = manager.clone();
            handle.block_on(async move {
                let guard = mgr.next_nonce().await.unwrap();
                guard.commit()
            })
        })
        .collect();

    let mut sorted = nonces;
    sorted.sort();
    let expected: Vec<u64> = (0..100).collect();
    assert_eq!(sorted, expected, "all nonces must be unique and contiguous");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_next_nonce_uniqueness_across_resets() {
    let (manager, _anvil) = setup();

    // Run several rounds of concurrent next_nonce() calls separated by
    // resets. Within each round all assigned nonces must be unique —
    // concurrent callers must never receive the same slot.
    for round in 0u32..5 {
        let batch_size = 20usize;
        let mut handles = Vec::with_capacity(batch_size);
        for _ in 0..batch_size {
            let mgr = manager.clone();
            handles.push(tokio::spawn(async move {
                let guard = mgr.next_nonce().await.unwrap();
                guard.commit()
            }));
        }

        let mut nonces = Vec::with_capacity(batch_size);
        for h in handles {
            nonces.push(h.await.unwrap());
        }

        // Each round re-fetches from chain (0 — no txs sent) so the
        // sorted nonces must form the contiguous range 0..batch_size.
        nonces.sort();
        let expected: Vec<u64> = (0..batch_size as u64).collect();
        assert_eq!(nonces, expected, "round {round}: nonces should be contiguous 0..{batch_size}");

        // Reset clears the cache, forcing a fresh chain fetch next round.
        manager.reset();
    }
}

#[tokio::test]
async fn reserve_nonce_consumes_and_increments() {
    let (manager, _anvil) = setup();

    // reserve_nonce returns sequential values starting from 0.
    let n0 = manager.reserve_nonce().await.expect("first reserve");
    assert_eq!(n0.commit(), 0);

    let n1 = manager.reserve_nonce().await.expect("second reserve");
    assert_eq!(n1.commit(), 1);

    let n2 = manager.reserve_nonce().await.expect("third reserve");
    assert_eq!(n2.commit(), 2);

    // The lock is released immediately — next_nonce can acquire it
    // without blocking and picks up from where reserve_nonce left off.
    let guard = manager.next_nonce().await.expect("next_nonce after reserves");
    assert_eq!(guard.nonce(), 3);
}

// ── high-water mark tests ─────────────────────────────────────────

#[tokio::test]
async fn consume_reserved_sets_high_water_mark() {
    let (manager, _anvil) = setup();

    // Reserve nonce 0 — sets high-water mark to 1.
    let n = manager.reserve_nonce().await.expect("should reserve nonce 0");
    assert_eq!(n.commit(), 0);

    // Reset clears the cache; chain returns 0 since no tx was sent.
    // But the high-water mark ensures we skip past nonce 0.
    manager.reset();
    let guard = manager.next_nonce().await.expect("should get nonce after reset");
    assert_eq!(guard.nonce(), 1, "high-water mark should prevent reuse of reserved nonce 0");
}

#[tokio::test]
async fn high_water_mark_tracks_highest_reservation() {
    let (manager, _anvil) = setup();

    // Reserve nonces 0, 1, 2 — high-water mark advances to 3.
    for expected in 0..3u64 {
        let n = manager.reserve_nonce().await.expect("should reserve nonce");
        assert_eq!(n.commit(), expected);
    }

    // Reset and verify next nonce skips past all reserved nonces.
    manager.reset();
    let guard = manager.next_nonce().await.expect("should get nonce after reset");
    assert_eq!(guard.nonce(), 3, "next nonce after reset should skip past all reserved nonces");
}

#[tokio::test]
async fn high_water_mark_no_op_when_cache_ahead() {
    let (manager, _anvil) = setup();

    // Reserve nonce 0 — high-water mark is 1.
    let n = manager.reserve_nonce().await.expect("should reserve nonce 0");
    assert_eq!(n.commit(), 0);

    // Advance the cache past the high-water mark via next_nonce.
    let g1 = manager.next_nonce().await.expect("nonce 1");
    assert_eq!(g1.nonce(), 1);
    g1.commit();
    let g2 = manager.next_nonce().await.expect("nonce 2");
    assert_eq!(g2.nonce(), 2);
    g2.commit();

    // Cache is at 3, high-water mark is 1. Next nonce should be 3 (no interference).
    let g3 = manager.next_nonce().await.expect("nonce 3");
    assert_eq!(g3.nonce(), 3, "high-water mark should not interfere when cache is ahead");
}

#[tokio::test]
async fn reserve_nonce_protects_against_reset_collision() {
    let (manager, _anvil) = setup();

    // Reserve nonces 0 and 1 (simulating two concurrent send_async calls).
    let n0 = manager.reserve_nonce().await.expect("should reserve nonce 0");
    let n1 = manager.reserve_nonce().await.expect("should reserve nonce 1");
    assert_eq!(n0.nonce(), 0);
    assert_eq!(n1.nonce(), 1);

    // Simulate a concurrent send() failure triggering reset().
    manager.reset();

    // After reset, chain returns 0. But high-water mark (2) ensures
    // next_nonce() returns >= 2, avoiding collision with reserved 0 and 1.
    let guard = manager.next_nonce().await.expect("should get nonce after reset");
    assert_eq!(
        guard.nonce(),
        2,
        "nonce after reset must be exactly 2 to avoid collision with reserved nonces 0 and 1",
    );
    n0.commit();
    n1.commit();
}

// ── returned nonce (gap recovery) tests ───────────────────────────

#[tokio::test]
async fn return_reserved_nonce_enables_reuse() {
    let (manager, _anvil) = setup();

    // Reserve nonces 0, 1, 2.
    let n0 = manager.reserve_nonce().await.unwrap();
    let n1 = manager.reserve_nonce().await.unwrap();
    let n2 = manager.reserve_nonce().await.unwrap();
    assert_eq!((n0.nonce(), n1.nonce(), n2.nonce()), (0, 1, 2));

    // Simulate failure of task with nonce 1.
    drop(n1);

    // next_nonce should reissue 1 before allocating 3.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 1, "returned nonce should be reissued");
    guard.commit();

    // After reissue, next nonce should be 3 (fresh).
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 3, "next nonce should be fresh after returned nonce consumed");
    n0.commit();
    n2.commit();
}

#[tokio::test]
async fn returned_nonces_survive_reset() {
    let (manager, _anvil) = setup();

    let n = manager.reserve_nonce().await.unwrap();
    assert_eq!(n.nonce(), 0);

    // Return it then reset — returned nonce must persist.
    drop(n);
    manager.reset();

    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 0, "returned nonce should survive reset");
}

#[tokio::test]
async fn returned_nonce_equal_to_refetched_chain_nonce_is_issued_once() {
    let (manager, _anvil) = setup();

    // Two sends lease 0 and 1. The first fails before publishing, so dropping its
    // lease returns 0 to the reuse pool; the second then fails too.
    let n0 = manager.next_nonce().await.unwrap();
    let n1 = manager.next_nonce().await.unwrap();
    assert_eq!((n0.nonce(), n1.nonce()), (0, 1));
    drop(n0);
    drop(n1);

    // A later send resets the cache.
    manager.reset();

    // The chain still reports 0, so 0 is issued once, then 1.
    let lease = manager.next_nonce().await.unwrap();
    assert_eq!(lease.nonce(), 0);
    lease.commit();
    let lease = manager.next_nonce().await.unwrap();
    assert_eq!(lease.nonce(), 1, "nonce 0 must not be issued twice");
}

#[tokio::test]
async fn rollback_recycled_nonce_re_inserts() {
    let (manager, _anvil) = setup();

    // Reserve 0 and 1, return 0.
    let n0 = manager.reserve_nonce().await.unwrap();
    let n1 = manager.reserve_nonce().await.unwrap();
    drop(n0);

    // Get recycled nonce 0.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 0);

    // Drop it — should re-insert into returned_nonces.
    drop(guard);

    // Next nonce should be 0 again.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 0, "dropped recycled nonce should be reissued");
    n1.commit();
}

#[tokio::test]
async fn multiple_returned_nonces_reissued_in_order() {
    let (manager, _anvil) = setup();

    // Reserve 0, 1, 2, 3.
    let n0 = manager.reserve_nonce().await.unwrap();
    let n1 = manager.reserve_nonce().await.unwrap();
    let n2 = manager.reserve_nonce().await.unwrap();
    let n3 = manager.reserve_nonce().await.unwrap();

    // Return 3 and 1 (out of order).
    drop(n3);
    drop(n1);

    // Should reissue smallest first: 1, then 3.
    let g1 = manager.next_nonce().await.unwrap();
    assert_eq!(g1.nonce(), 1);
    g1.commit();

    let g3 = manager.next_nonce().await.unwrap();
    assert_eq!(g3.nonce(), 3);
    g3.commit();

    // Next fresh nonce should be 4.
    let g4 = manager.next_nonce().await.unwrap();
    assert_eq!(g4.nonce(), 4, "next fresh nonce after returned nonces should be 4");
    n0.commit();
    n2.commit();
}

#[tokio::test]
async fn reserve_nonce_reuses_returned_nonce() {
    let (manager, _anvil) = setup();

    // Reserve 0 and 1.
    let n0 = manager.reserve_nonce().await.unwrap();
    let n1 = manager.reserve_nonce().await.unwrap();

    // Return 0.
    drop(n0);

    // reserve_nonce should reissue 0.
    let n = manager.reserve_nonce().await.unwrap();
    assert_eq!(n.commit(), 0, "reserve_nonce should reuse returned nonce");

    // Next fresh should be 2.
    let n = manager.reserve_nonce().await.unwrap();
    assert_eq!(n.commit(), 2, "next reserve after reuse should be fresh nonce 2");
    n1.commit();
}

// ── returned nonce chain-advance tests ────────────────────────────

#[tokio::test]
async fn returned_nonces_below_chain_count_are_skipped_after_reset() {
    let anvil = Anvil::new().spawn();
    let url = anvil.endpoint_url();
    let address = anvil.addresses()[0];

    // Create a wallet-backed provider to send real transactions.
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let wallet = EthereumWallet::from(signer);
    let sender = ProviderBuilder::new().wallet(wallet).connect_http(url.clone());

    // Create a NonceManager before the chain advances and reserve nonces 0 and 1.
    let root = RootProvider::new_http(url);
    let manager = NonceManager::new(root.clone(), address, Duration::from_secs(10));
    let r0 = manager.reserve_nonce().await.unwrap();
    let r1 = manager.reserve_nonce().await.unwrap();
    assert_eq!((r0.nonce(), r1.nonce()), (0, 1));

    // Send two real transactions externally to advance the chain nonce to 2.
    for _ in 0..2 {
        let tx = TransactionRequest::default().to(address).value(U256::from(1));
        let _ = sender.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    }

    // Verify chain nonce is now 2.
    let chain_nonce = root.get_transaction_count(address).await.unwrap();
    assert_eq!(chain_nonce, 2);

    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 2);
    guard.commit();

    // Reserve nonces 3, 4 and return them (simulating failed send_async).
    let r3 = manager.reserve_nonce().await.unwrap();
    let r4 = manager.reserve_nonce().await.unwrap();
    drop(r3);
    drop(r4);

    // Also return nonces 0 and 1 — these are below the chain nonce and
    // must not be reissued after a reset + re-fetch.
    drop(r0);
    drop(r1);

    // Reset forces a chain fetch; allocation skips 0 and 1 (which are < chain_nonce 2)
    // and reissues 3 and 4 (which are >= 2).
    manager.reset();

    // The next nonce should be a returned nonce >= chain_nonce.
    // Among returned nonces >= chain_nonce ({3, 4}), the smallest (3)
    // should be reissued first.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 3, "confirmed nonces 0 and 1 must be skipped");
    guard.commit();

    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 4, "returned nonce 4 should still be available");
    guard.commit();

    // After both returned nonces are consumed, next should be fresh (5).
    // high-water mark from reserve_nonce(4) is 5, chain nonce is 2 → effective is 5.
    let guard = manager.next_nonce().await.unwrap();
    assert_eq!(guard.nonce(), 5, "next fresh nonce should be 5");
}
