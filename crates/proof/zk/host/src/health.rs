//! Local readiness state for ZK host `/healthz` and `/readyz` HTTP probes.
//!
//! Readiness tracks only local worker lifecycle state (backends initialized, discovery loop
//! active, and not shutting down). It is intentionally decoupled from live L1, L2, and SP1
//! Cluster RPC health so transient upstream blips never trigger pod restarts mid-proof.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Shared local readiness flag backing the ZK host `/readyz` probe.
///
/// Starts in the not-ready (`false`) state until backends are initialized and the discovery loop
/// enters steady state, then flips back to `false` as soon as shutdown is requested.
#[derive(Clone, Debug)]
pub struct ZkHostReadiness {
    ready: Arc<AtomicBool>,
}

impl Default for ZkHostReadiness {
    fn default() -> Self {
        Self::new()
    }
}

impl ZkHostReadiness {
    /// Creates a new readiness flag initialized to `false` (starting).
    pub fn new() -> Self {
        Self { ready: Arc::new(AtomicBool::new(false)) }
    }

    /// Returns `true` when the worker is ready to serve traffic / claim jobs.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Marks the worker ready (`/readyz` returns `200 OK`).
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Marks the worker not ready (`/readyz` returns `503 Service Unavailable`).
    pub fn mark_not_ready(&self) {
        self.ready.store(false, Ordering::Release);
    }

    /// Returns the underlying atomic flag for `base_health::BoundHealthServer::serve`.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ready)
    }

    /// Returns an RAII guard that marks the worker not ready when dropped.
    pub fn not_ready_guard(&self) -> ZkHostReadinessGuard {
        ZkHostReadinessGuard { readiness: self.clone() }
    }
}

/// Drop guard that ensures readiness is cleared on shutdown, early return, or panic.
#[derive(Debug)]
pub struct ZkHostReadinessGuard {
    readiness: ZkHostReadiness,
}

impl Drop for ZkHostReadinessGuard {
    fn drop(&mut self) {
        self.readiness.mark_not_ready();
    }
}

#[cfg(test)]
mod tests {
    use base_health::HealthServer;
    use tokio_util::sync::CancellationToken;

    use super::ZkHostReadiness;

    #[tokio::test]
    async fn healthz_and_readyz_reflect_local_state_transitions() {
        let readiness = ZkHostReadiness::new();
        let server = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = server.local_addr();
        let cancel = CancellationToken::new();
        let handle = tokio::spawn(server.serve(readiness.flag(), cancel.clone()));

        // Starting: liveness is 200, readiness is 503.
        let healthz = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        assert_eq!(healthz.status(), 200);
        let readyz = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(readyz.status(), 503);

        // Ready: both liveness and readiness return 200.
        readiness.mark_ready();
        assert!(readiness.is_ready());
        let healthz = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        assert_eq!(healthz.status(), 200);
        let readyz = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(readyz.status(), 200);

        // Shutting down: liveness stays 200 while readiness drops to 503.
        readiness.mark_not_ready();
        assert!(!readiness.is_ready());
        let healthz = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        assert_eq!(healthz.status(), 200);
        let readyz = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(readyz.status(), 503);

        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[test]
    fn guard_clears_readiness_on_drop() {
        let readiness = ZkHostReadiness::new();
        {
            let _guard = readiness.not_ready_guard();
            readiness.mark_ready();
            assert!(readiness.is_ready());
        }
        assert!(!readiness.is_ready());
    }
}
