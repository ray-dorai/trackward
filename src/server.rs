//! HTTP recorder. The API is the subset of the old ledger that the
//! capture layers actually use, so the Claude Code hooks and the model
//! proxy work with at most a one-line change:
//!
//!   GET  /health                   — open
//!   POST /runs                     — mint a run id, record `run_started`
//!   POST /runs/{id}/events         — record `{kind, body}`
//!   POST /tool-invocations         — record `{run_id, tool, input, output, status}`
//!   POST /artifacts?run_id&label   — raw body → content-addressed blob,
//!                                    sha256 pinned into the chain
//!
//! When `TRACKWARD_AUTH_TOKEN` is set, everything but `/health` requires
//! `Authorization: Bearer <token>`. The `x-trackward-actor` header stamps
//! each record's `actor` field.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::recorder::Recorder;

const MAX_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub recorder: Arc<Recorder>,
    pub auth_token: Option<String>,
}

pub fn build_router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/runs", post(create_run))
        .route("/runs/{id}/events", post(append_event))
        .route("/tool-invocations", post(tool_invocation))
        .route(
            "/artifacts",
            post(upload_artifact).layer(DefaultBodyLimit::max(MAX_ARTIFACT_BYTES)),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ));

    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
        .with_state(state)
}

async fn require_bearer(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Some(expected) = &state.auth_token {
        let presented = request
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        // Constant-time compare: a timing oracle on the token would be a
        // sad way for an audit trail to leak its own write credential.
        let ok = presented.is_some_and(|p| {
            p.len() == expected.len()
                && p.bytes()
                    .zip(expected.bytes())
                    .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                    == 0
        });
        if !ok {
            return (StatusCode::UNAUTHORIZED, "missing or bad bearer token").into_response();
        }
    }
    next.run(request).await
}

fn actor(headers: &HeaderMap) -> String {
    headers
        .get("x-trackward-actor")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string()
}

fn internal(e: std::io::Error) -> Response {
    tracing::error!(error = %e, "append failed");
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

async fn create_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    let id = Uuid::now_v7().to_string();
    let body = json!({
        "agent": input.get("agent").cloned().unwrap_or(Value::Null),
        "metadata": input.get("metadata").cloned().unwrap_or(Value::Null),
    });
    match state
        .recorder
        .append(Some(&id), &actor(&headers), "run_started", body)
        .await
    {
        Ok(record) => Json(json!({ "id": id, "record": record })).into_response(),
        Err(e) => internal(e),
    }
}

async fn append_event(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    let kind = input
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("event")
        .to_string();
    let body = input.get("body").cloned().unwrap_or(Value::Null);
    match state
        .recorder
        .append(Some(&run_id), &actor(&headers), &kind, body)
        .await
    {
        Ok(record) => Json(record).into_response(),
        Err(e) => internal(e),
    }
}

async fn tool_invocation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    let run_id = input
        .get("run_id")
        .and_then(Value::as_str)
        .map(String::from);
    let body = json!({
        "tool": input.get("tool").cloned().unwrap_or(Value::Null),
        "input": input.get("input").cloned().unwrap_or(Value::Null),
        "output": input.get("output").cloned().unwrap_or(Value::Null),
        "status": input.get("status").cloned().unwrap_or(Value::Null),
    });
    match state
        .recorder
        .append(run_id.as_deref(), &actor(&headers), "tool_invocation", body)
        .await
    {
        Ok(record) => Json(record).into_response(),
        Err(e) => internal(e),
    }
}

async fn upload_artifact(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let run_id = params.get("run_id").cloned();
    let label = params.get("label").cloned().unwrap_or_default();
    let media_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    match state
        .recorder
        .store_artifact(
            run_id.as_deref(),
            &actor(&headers),
            &label,
            &media_type,
            &body,
        )
        .await
    {
        Ok(record) => {
            let sha = record
                .get("body")
                .and_then(|b| b.get("sha256"))
                .cloned()
                .unwrap_or(Value::Null);
            Json(json!({ "id": sha, "record": record })).into_response()
        }
        Err(e) => internal(e),
    }
}
