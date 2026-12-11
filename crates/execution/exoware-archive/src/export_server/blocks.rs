//! Single-buffer `/v1/export/blocks` range assembly and bounded chunked streaming.
//!
//! Enforces T10 memory and fairness bounds:
//! - Reserving from the global `in_flight_bytes` semaphore is bounded by 90% of `request_timeout`;
//!   capacity contention returns retryable `503 WireError::Store` rather than `400 LimitExceeded`
//!   so saturated servers do not trigger client bisection.
//! - Multi-block assembly encodes directly into one wire buffer capped at `max_response_bytes`,
//!   shrunk to fit before releasing surplus byte permits (`payload.capacity().max(payload.len())`).
//! - Streaming copies detached 64 `KiB` chunks under per-chunk (`request_timeout`) and whole-stream
//!   (`2 * max(idle_timeout, request_timeout)`) deadlines so a stalled reader frees the payload
//!   allocation and byte permit promptly.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_eips::BlockNumHash;
use axum::{
    Extension,
    body::{Body, Bytes},
    extract::State,
    http::{
        HeaderValue, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::Response,
};
use base_archive::{ArchiveError, BlockSource, SegmentLoader};
use tokio::sync::OwnedSemaphorePermit;

use super::{
    ConnectionActivity, ExportCancelGuard, ExportRequestStart, ExportServer, ExportServerConfig,
    ExportServerState,
};
use crate::{
    BlockRangeRequest, CONTENT_TYPE_BINARY, ExportBlocksResponse, MAX_EXPORT_BLOCKS_PER_REQUEST,
    RawExportBlock, WireError,
};

/// Chunk size used when streaming encoded `/v1/export/blocks` responses so slow readers keep
/// their byte-budget permit held until the payload drains.
const EXPORT_STREAM_CHUNK_BYTES: usize = 64 * 1024;

impl<B: BlockSource> ExportServer<B> {
    /// Handles `POST /v1/export/blocks`: validates bounds, reserves global in-flight response
    /// bytes, encodes finalized blocks into one wire buffer, and streams detached 64 `KiB` chunks.
    pub(super) async fn blocks_handler(
        State(state): State<Arc<ExportServerState<B>>>,
        started: Option<Extension<ExportRequestStart>>,
        activity: Option<Extension<Arc<ConnectionActivity>>>,
        body: Bytes,
    ) -> Response {
        let request_start = started.map_or_else(Instant::now, |Extension(s)| s.0);
        let req = match Self::validate_block_range(&state.config, &body) {
            Ok(req) => req,
            Err(err) => return ExportServerConfig::error_response(err),
        };
        let max_response_bytes = state.config.max_response_bytes;
        let reserve_kib =
            u32::try_from(max_response_bytes.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
        let (bytes_permit, budget_deadline, remaining, capacity_contended) =
            match Self::acquire_bytes_permit(&state, request_start, reserve_kib).await {
                Ok(acquired) => acquired,
                Err(err) => return ExportServerConfig::error_response(err),
            };

        let source = Arc::clone(&state.source);
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_guard = ExportCancelGuard { cancelled: Arc::clone(&cancelled) };
        let range_deadline = (req.from < req.to && !capacity_contended).then_some(budget_deadline);
        let load_task = tokio::task::spawn_blocking(move || {
            // Hold `bytes_permit` inside the blocking task so that if the handler times out or
            // disconnects while a slow block read is still allocating or holding its encode
            // buffer, global in-flight response byte capacity stays reserved until the buffer is
            // actually dropped (T5/T10).
            let result = Self::load_finalized_range(
                source.as_ref(),
                req.from,
                req.to,
                max_response_bytes,
                range_deadline,
                &cancelled,
            );
            (result, bytes_permit)
        });
        let joined = if req.from < req.to {
            match tokio::time::timeout(remaining, load_task).await {
                Ok(joined) => joined,
                Err(_) if capacity_contended => {
                    return ExportServerConfig::error_response(WireError::Store {
                        reason:
                            "export server busy: capacity wait left insufficient assembly budget"
                                .to_string(),
                    });
                }
                Err(_) => {
                    return ExportServerConfig::error_response(WireError::LimitExceeded {
                        reason: format!(
                            "export range {}..={} exceeded assembly budget",
                            req.from, req.to
                        ),
                    });
                }
            }
        } else {
            load_task.await
        };
        let (payload, bytes_permit) = match joined {
            Ok((Ok(payload), permit)) => (payload, permit),
            Ok((Err(err), _permit)) => {
                return ExportServerConfig::error_response(
                    ExportServerState::<B>::map_source_error(err),
                );
            }
            Err(err) => {
                return ExportServerConfig::error_response(WireError::Store {
                    reason: format!("export blocks task failed: {err}"),
                });
            }
        };
        if payload.len() > max_response_bytes {
            return ExportServerConfig::error_response(WireError::LimitExceeded {
                reason: format!(
                    "export response size {} exceeds {max_response_bytes}-byte limit",
                    payload.len()
                ),
            });
        }
        Self::stream_blocks_response(&state.config, payload, bytes_permit, reserve_kib, activity)
    }

    /// Decodes a [`BlockRangeRequest`] and validates `from <= to` and `max_blocks_per_request`.
    fn validate_block_range(
        config: &ExportServerConfig,
        body: &[u8],
    ) -> Result<BlockRangeRequest, WireError> {
        let req = BlockRangeRequest::decode(body)
            .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
        if req.from > req.to {
            return Err(WireError::LimitExceeded { reason: "from is above to".to_string() });
        }
        let max_blocks = config.max_blocks_per_request.clamp(1, MAX_EXPORT_BLOCKS_PER_REQUEST);
        let span = req.to.saturating_sub(req.from).saturating_add(1);
        if span > max_blocks {
            return Err(WireError::LimitExceeded {
                reason: format!("{span} blocks requested, limit {max_blocks}"),
            });
        }
        Ok(req)
    }

    /// Reserves `reserve_kib` permits from `in_flight_bytes` within 90% of `request_timeout`,
    /// returning `(permit, budget_deadline, remaining, capacity_contended)`.
    async fn acquire_bytes_permit(
        state: &Arc<ExportServerState<B>>,
        request_start: Instant,
        reserve_kib: u32,
    ) -> Result<(OwnedSemaphorePermit, Instant, Duration, bool), WireError> {
        let total_budget = state
            .config
            .request_timeout
            .saturating_mul(9)
            .checked_div(10)
            .unwrap_or(Duration::ZERO)
            .max(Duration::from_millis(1));
        let budget_deadline = request_start + total_budget;
        let permit_wait_remaining = budget_deadline.saturating_duration_since(Instant::now());
        if permit_wait_remaining.is_zero() {
            return Err(WireError::Store {
                reason: "export server busy: request budget exhausted while waiting for capacity"
                    .to_string(),
            });
        }
        let bytes_permit = match tokio::time::timeout(
            permit_wait_remaining,
            Arc::clone(&state.in_flight_bytes).acquire_many_owned(reserve_kib),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(WireError::Store { reason: "export server shutting down".to_string() });
            }
            Err(_) => {
                return Err(WireError::Store {
                    reason: "export server busy: in-flight response byte budget exhausted"
                        .to_string(),
                });
            }
        };
        let assembly_start = Instant::now();
        let wait_elapsed = assembly_start.saturating_duration_since(request_start);
        let remaining = budget_deadline.saturating_duration_since(assembly_start);
        if remaining.is_zero() {
            return Err(WireError::Store {
                reason: "export server busy: request budget exhausted while waiting for capacity"
                    .to_string(),
            });
        }
        // Only classify a multi-block assembly timeout as `LimitExceeded` (which triggers writer
        // bisection) when the request spent the majority of its budget assembling blocks rather
        // than waiting for concurrency or byte-budget permits; otherwise return a retryable 503
        // busy error so the writer fails over without multiplying load on a saturated server.
        let capacity_contended = wait_elapsed >= remaining;
        Ok((bytes_permit, budget_deadline, remaining, capacity_contended))
    }

    /// Releases surplus byte-budget permits above `payload`'s shrunk capacity and streams detached
    /// 64 `KiB` chunks under per-chunk and whole-stream stall deadlines while holding an in-flight
    /// connection guard.
    fn stream_blocks_response(
        config: &ExportServerConfig,
        payload: Vec<u8>,
        mut bytes_permit: OwnedSemaphorePermit,
        reserve_kib: u32,
        activity: Option<Extension<Arc<ConnectionActivity>>>,
    ) -> Response {
        let held_bytes = payload.capacity().max(payload.len());
        let used_kib = held_bytes.div_ceil(1024).max(1).min(reserve_kib as usize);
        let stream_permit = if let Some(held) = bytes_permit.split(used_kib) {
            drop(bytes_permit);
            held
        } else {
            bytes_permit
        };
        let payload_len = payload.len();
        let stream_in_flight = activity.map(|Extension(act)| act.start_request(false));
        let chunk_timeout = config.request_timeout.max(Duration::from_millis(1));
        let stream_timeout = config
            .idle_timeout
            .saturating_mul(2)
            .max(config.request_timeout.saturating_mul(2))
            .max(Duration::from_millis(1));
        let timed_out = Arc::new(AtomicBool::new(false));
        let feeder_timed_out = Arc::clone(&timed_out);
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        tokio::spawn(async move {
            let _permit = stream_permit;
            let _in_flight = stream_in_flight;
            let total_deadline = tokio::time::Instant::now() + stream_timeout;
            let mut offset = 0usize;
            while offset < payload.len() {
                let end = offset.saturating_add(EXPORT_STREAM_CHUNK_BYTES).min(payload.len());
                // Copy into a detached chunk so dropping `payload` on timeout frees the full
                // backing allocation rather than keeping it pinned by a slice in h2's send queue.
                let chunk = Bytes::copy_from_slice(&payload[offset..end]);
                offset = end;
                let step_deadline =
                    (tokio::time::Instant::now() + chunk_timeout).min(total_deadline);
                match tokio::time::timeout_at(step_deadline, tx.send(chunk)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    Err(_) => {
                        feeder_timed_out.store(true, Ordering::Release);
                        return;
                    }
                }
            }
            drop(payload);
            // Wait for the transport to pull the final buffered chunk before releasing the
            // byte-budget permit and in-flight guard.
            let final_deadline = (tokio::time::Instant::now() + chunk_timeout).min(total_deadline);
            if tokio::time::timeout_at(final_deadline, tx.reserve()).await.is_err() {
                feeder_timed_out.store(true, Ordering::Release);
            }
        });
        let body = Body::from_stream(futures::stream::unfold(
            (rx, timed_out, false),
            |(mut rx, timed_out, done)| async move {
                if done {
                    return None;
                }
                if timed_out.load(Ordering::Acquire) {
                    return Some((
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "export response stream timed out waiting for client",
                        )),
                        (rx, timed_out, true),
                    ));
                }
                match rx.recv().await {
                    Some(_) | None if timed_out.load(Ordering::Acquire) => Some((
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "export response stream timed out waiting for client",
                        )),
                        (rx, timed_out, true),
                    )),
                    Some(chunk) => Some((Ok(chunk), (rx, timed_out, false))),
                    None => None,
                }
            },
        ));
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_BINARY));
        response.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(payload_len));
        response
    }

    /// Reads and encodes finalized blocks `from..=to` directly into a single wire buffer,
    /// enforcing finality, before/after availability checks, sender signature recovery fallback,
    /// cancellation, optional multi-block assembly deadline, and incremental response byte bounds
    /// without double-buffering. Caps buffer growth at `max_response_bytes` and shrinks the
    /// returned buffer to fit so resident capacity matches the held in-flight byte permit.
    pub fn load_finalized_range(
        source: &B,
        from: u64,
        to: u64,
        max_response_bytes: usize,
        deadline: Option<Instant>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, ArchiveError> {
        let finalized_opt = source.finalized_block_number()?;
        let Some(finalized_num) = finalized_opt.filter(|&f| f >= to) else {
            return Err(ArchiveError::NotArchived { block: to, highest: finalized_opt });
        };
        let finalized_header = source.header(finalized_num)?.ok_or_else(|| {
            ArchiveError::Local { reason: format!("finalized header {finalized_num} is missing") }
        })?;
        let finalized = BlockNumHash::new(finalized_num, finalized_header.hash_slow());

        let span = to.saturating_sub(from).saturating_add(1) as usize;
        if ExportBlocksResponse::HEADER_OVERHEAD > max_response_bytes {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "export range {from}..={to} exceeds {max_response_bytes}-byte limit"
                ),
            });
        }
        let mut writer = ExportBlocksResponse::begin_writer(
            finalized,
            span,
            ExportBlocksResponse::HEADER_OVERHEAD,
        );
        let mut total_bytes = ExportBlocksResponse::HEADER_OVERHEAD;
        SegmentLoader::for_each_block(source, from, to, |block| {
            if cancelled.load(Ordering::Relaxed) {
                return Err(ArchiveError::store("export", "request cancelled"));
            }
            let number = block.number();
            if from < to && deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!(
                        "export range {from}..={to} exceeded assembly budget at block {number}"
                    ),
                });
            }
            let raw = RawExportBlock::encode_block(&block)?;
            total_bytes = total_bytes.saturating_add(raw.encoded_len());
            if total_bytes > max_response_bytes {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!(
                        "export range {from}..={to} exceeds {max_response_bytes}-byte limit at block {number}"
                    ),
                });
            }
            if writer.buf.capacity() < total_bytes
                && writer.buf.capacity().saturating_mul(2) > max_response_bytes
            {
                writer.buf.reserve_exact(max_response_bytes.saturating_sub(writer.buf.len()));
            }
            raw.write(&mut writer);
            Ok(())
        })?;
        writer.buf.shrink_to_fit();
        Ok(writer.buf)
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::to_bytes, extract::Request, http::Method};
    use tower::ServiceExt;

    use super::*;
    use crate::{
        ROUTE_EXPORT_BLOCKS,
        test_utils::{ChainFixture, FixtureNode},
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn export_stream_tracks_in_flight_and_releases_permits_on_slow_reader_timeout() {
        let fixture = Arc::new(ChainFixture::standard());
        let server = ExportServer::new(
            Arc::new(FixtureNode::new(Arc::clone(&fixture))),
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                request_timeout: Duration::from_millis(120),
                idle_timeout: Duration::from_millis(200),
                max_response_bytes: 64 * 1024,
                max_in_flight_response_bytes: 64 * 1024,
                ..ExportServerConfig::default()
            },
        );
        let in_flight_bytes = Arc::clone(&server.state.in_flight_bytes);
        let full_permits = in_flight_bytes.available_permits();
        let router = server.router();
        let activity = Arc::new(ConnectionActivity::default());

        // 1. A stalled client that never polls the streamed response holds both the byte permit
        //    and connection in-flight guard immediately, then automatically releases both once the
        //    per-chunk stall timeout expires, and any late read fails with an error.
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(ROUTE_EXPORT_BLOCKS)
            .body(Body::from(BlockRangeRequest { from: 0, to: 4 }.encode()))
            .expect("build request");
        req.extensions_mut().insert(Arc::clone(&activity));
        let stalled_resp = router.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(stalled_resp.status(), StatusCode::OK);
        assert!(
            in_flight_bytes.available_permits() < full_permits,
            "active response stream must hold its in-flight byte permit"
        );
        assert_eq!(
            activity.in_flight.load(Ordering::Acquire),
            1,
            "active response stream must keep connection in_flight > 0 past handler return"
        );

        // Hold stalled_resp unpolled until the stream feeder's stall timeout fires.
        tokio::time::timeout(Duration::from_secs(2), async {
            while in_flight_bytes.available_permits() < full_permits
                || activity.in_flight.load(Ordering::Acquire) > 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stalled stream must release byte permit and in_flight guard on timeout");

        assert!(
            to_bytes(stalled_resp.into_body(), 1024 * 1024).await.is_err(),
            "reading a timed-out export stream must fail instead of returning stale bytes"
        );

        // 2. An honest reader drains the full body and releases both permit and in-flight guard.
        let mut ok_req = Request::builder()
            .method(Method::POST)
            .uri(ROUTE_EXPORT_BLOCKS)
            .body(Body::from(BlockRangeRequest { from: 0, to: 4 }.encode()))
            .expect("build request");
        ok_req.extensions_mut().insert(Arc::clone(&activity));
        let ok_resp = router.oneshot(ok_req).await.expect("oneshot");
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(activity.in_flight.load(Ordering::Acquire), 1);
        let bytes = to_bytes(ok_resp.into_body(), 1024 * 1024).await.expect("drain full body");
        let decoded = ExportBlocksResponse::decode(&bytes).expect("decode exported blocks");
        assert_eq!(decoded.blocks.len(), 5);
        tokio::time::timeout(Duration::from_secs(2), async {
            while in_flight_bytes.available_permits() < full_permits
                || activity.in_flight.load(Ordering::Acquire) > 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("completed stream must release byte permit and in_flight guard");
    }
}
