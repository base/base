//! HTTP servers on 127.0.0.1 that put the case's L1 (JSON-RPC and beacon API) and the mock L2
//! execution layer in front of a consensus client.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{RawQuery, State},
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot};

use crate::{L1View, MockEl};

/// A JSON-RPC error.
#[derive(Clone, Debug)]
pub struct RpcError {
    /// Error code.
    pub code: i64,
    /// Message.
    pub message: String,
}

impl RpcError {
    /// Invalid params.
    pub fn invalid(what: &str) -> Self {
        Self { code: -32602, message: format!("invalid {what}") }
    }

    /// Unknown method.
    pub fn method_not_found(method: &str) -> Self {
        Self { code: -32601, message: format!("method {method} not found") }
    }
}

/// Something that answers JSON-RPC calls.
pub trait RpcHandler: Send + Sync + 'static {
    /// Answers one call.
    fn call(&self, method: &str, params: &Value) -> Result<Value, RpcError>;
    /// Answers a GET (the beacon API); `None` when the server has no GET routes.
    fn get(&self, _path: &str, _query: Option<&str>) -> Option<(u16, Value)> {
        None
    }
    /// The hold of a branch switch the last call fired, if any (see `ReadSwitch`).
    fn take_pending_switch(&self) -> Option<std::time::Duration> {
        None
    }
    /// Applies the switch whose hold `take_pending_switch` returned.
    fn apply_switch(&self) {}
}

impl RpcHandler for RwLock<L1View> {
    fn call(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        self.write().expect("l1 lock").serve(method, params)
    }

    fn get(&self, path: &str, query: Option<&str>) -> Option<(u16, Value)> {
        Some(self.write().expect("l1 lock").serve_beacon(path, query))
    }

    fn take_pending_switch(&self) -> Option<std::time::Duration> {
        self.write().expect("l1 lock").take_pending_switch()
    }

    fn apply_switch(&self) {
        self.write().expect("l1 lock").apply_switch();
    }
}

impl RpcHandler for Mutex<MockEl> {
    fn call(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        self.lock().expect("el lock").handle(method, params)
    }
}

fn answer(handler: &dyn RpcHandler, activity: &Activity, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
    activity.count(method);
    let params = request.get("params").cloned().unwrap_or(Value::Array(vec![]));
    match handler.call(method, &params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}})
        }
    }
}

/// Requests a case's servers have started and finished. An adapter polls it at
/// [`ACTIVITY_PATH`] to tell whether its CL still talks to L1 or the EL.
#[derive(Debug, Default)]
pub struct Activity {
    started: AtomicU64,
    finished: AtomicU64,
    methods: Mutex<BTreeMap<String, u64>>,
}

impl Activity {
    /// Requests by JSON-RPC method (or `GET` and the beacon path's first segments) since the
    /// last call.
    pub fn take_methods(&self) -> BTreeMap<String, u64> {
        std::mem::take(&mut *self.methods.lock().expect("methods lock"))
    }

    fn count(&self, method: &str) {
        *self.methods.lock().expect("methods lock").entry(method.to_string()).or_default() += 1;
    }
}

/// Path every server answers with `{"started": n, "finished": m}` for its case's [`Activity`].
pub const ACTIVITY_PATH: &str = "/__activity";

/// Counts one request from start to finish.
struct InFlight(Arc<Activity>);

impl InFlight {
    fn new(activity: &Arc<Activity>) -> Self {
        activity.started.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(activity))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.finished.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct AppState {
    handler: Arc<dyn RpcHandler>,
    activity: Arc<Activity>,
}

async fn activity_counts(State(state): State<AppState>) -> Response {
    Json(json!({
        "started": state.activity.started.load(Ordering::SeqCst),
        "finished": state.activity.finished.load(Ordering::SeqCst),
    }))
    .into_response()
}

async fn rpc(State(state): State<AppState>, body: Bytes) -> Response {
    let _in_flight = InFlight::new(&state.activity);
    let handler = state.handler;
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return Json(json!({"jsonrpc": "2.0", "id": null,
            "error": {"code": -32700, "message": "parse error"}}))
        .into_response();
    };
    let response = match &request {
        Value::Array(calls) => {
            Value::Array(calls.iter().map(|c| answer(&*handler, &state.activity, c)).collect())
        }
        call => answer(&*handler, &state.activity, call),
    };
    // The read that fired a held switch answers only after the hold, then the branch switches.
    if let Some(hold) = handler.take_pending_switch() {
        tokio::time::sleep(hold).await;
        handler.apply_switch();
    }
    Json(response).into_response()
}

async fn rest(State(state): State<AppState>, uri: Uri, RawQuery(query): RawQuery) -> Response {
    let _in_flight = InFlight::new(&state.activity);
    let route: Vec<&str> = uri.path().split('/').filter(|s| !s.is_empty()).take(3).collect();
    state.activity.count(&format!("GET /{}", route.join("/")));
    match state.handler.get(uri.path(), query.as_deref()) {
        Some((status, body)) => {
            (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), Json(body)).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A running server; dropping it shuts the server down.
#[derive(Debug)]
pub struct Server {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    _shutdown: oneshot::Sender<()>,
}

impl Server {
    /// Serves `handler` on a free localhost port, counting its requests in `activity`.
    pub async fn spawn(
        handler: Arc<dyn RpcHandler>,
        activity: Arc<Activity>,
    ) -> eyre::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let app = Router::new()
            .route("/", post(rpc))
            .route(ACTIVITY_PATH, get(activity_counts))
            .fallback(get(rest).post(rpc))
            .with_state(AppState { handler, activity });
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        Ok(Self { url, _shutdown: tx })
    }
}
