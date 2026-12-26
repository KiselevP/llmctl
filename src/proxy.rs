use crate::config::{
    ctx_to_tokens, normalize_ctx, normalize_optional_choice, sync_pi_models_json, Config, KvMode,
    VALID_EFFORTS, VALID_TOOL_PROFILES,
};
use crate::engine::{DaemonCore, StatusSnapshot};
use crate::telemetry;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::StreamExt;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};

#[derive(RustEmbed)]
#[folder = "web/"]
struct WebAssets;

pub fn build_router(core: Arc<DaemonCore>) -> Router {
    Router::new()
        .route("/admin", get(serve_index))
        .route("/admin/", get(serve_index))
        .route("/admin/assets/{*path}", get(serve_asset))
        .route("/admin/api/status", get(api_status))
        .route("/admin/api/events", get(api_events))
        .route("/admin/api/logs", get(api_logs))
        .route("/admin/api/models", get(api_models))
        .route("/admin/api/models/pull", post(api_models_pull))
        .route("/admin/api/models/cancel", post(api_models_cancel))
        .route("/admin/api/engine/start", post(api_engine_start))
        .route("/admin/api/engine/stop", post(api_engine_stop))
        .route("/admin/api/engine/restart", post(api_engine_restart))
        .route("/admin/api/engine/switch", post(api_engine_switch))
        .route("/admin/api/config", post(api_update_config))
        .route("/admin/api/cache/clear", post(api_clear_cache))
        .route("/admin/api/quit", post(api_quit))
        .route("/v1/{*path}", any(proxy_v1))
        .with_state(core)
}

async fn serve_index() -> Response {
    match WebAssets::get("index.html") {
        Some(content) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            content.data.into_owned(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "dashboard asset missing").into_response(),
    }
}

async fn serve_asset(AxumPath(path): AxumPath<String>) -> Response {
    match WebAssets::get(&path) {
        Some(content) => {
            let mime = mime_guess::from_path(&path).first_or_octet_stream();
            (
                [(header::CONTENT_TYPE, mime.as_ref().to_string())],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => (StatusCode::NOT_FOUND, "asset not found").into_response(),
    }
}

async fn api_status(State(core): State<Arc<DaemonCore>>) -> Json<StatusSnapshot> {
    Json(core.snapshot().await)
}

async fn api_events(
    State(core): State<Arc<DaemonCore>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let initial = core.snapshot().await;
    let rx = core.status_tx.subscribe();
    let initial_stream = futures_util::stream::once(async move {
        let data = serde_json::to_string(&initial).unwrap_or_else(|_| "{}".to_string());
        Ok(Event::default().data(data))
    });
    let live_stream = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(snap) => {
                let data = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
                Some(Ok(Event::default().data(data)))
            }
            Err(_) => None,
        }
    });
    Sse::new(initial_stream.chain(live_stream)).keep_alive(KeepAlive::default())
}

async fn api_logs(
    State(core): State<Arc<DaemonCore>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let buffered = core.buffered_logs().await;
    let rx = core.log_tx.subscribe();
    let initial_stream = futures_util::stream::iter(
        buffered
            .into_iter()
            .map(|line| Ok::<Event, Infallible>(Event::default().data(line))),
    );
    let live_stream = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(line) => Some(Ok(Event::default().data(line))),
            Err(_) => None,
        }
    });
    Sse::new(initial_stream.chain(live_stream)).keep_alive(KeepAlive::default())
}

async fn api_models(
    State(core): State<Arc<DaemonCore>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let refresh = query
        .get("refresh")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if refresh {
        match core.refresh_catalog().await {
            Ok(cat) => return (StatusCode::OK, Json(cat)).into_response(),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": e.to_string() })),
                )
                    .into_response()
            }
        }
    }
    let cat = core.catalog.read().await.clone();
    (StatusCode::OK, Json(cat)).into_response()
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    model: String,
    #[serde(default, rename = "async")]
    run_async: bool,
}

async fn api_models_pull(
    State(core): State<Arc<DaemonCore>>,
    Json(req): Json<PullRequest>,
) -> Response {
    if req.run_async {
        let model = req.model.clone();
        let core_bg = Arc::clone(&core);
        tokio::spawn(async move {
            let _ = core_bg.pull_model(model).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "accepted": true, "model": req.model })),
        )
            .into_response();
    }

    match core.pull_model(req.model.clone()).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "model": req.model })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_models_cancel(State(core): State<Arc<DaemonCore>>) -> Json<Value> {
    let cancelled = core.cancel_download().await;
    Json(json!({ "ok": true, "cancelled": cancelled }))
}

#[derive(Debug, Default, Deserialize)]
struct StartRequest {
    model: Option<String>,
    ctx: Option<String>,
    kv_mode: Option<KvMode>,
    effort: Option<String>,
    #[serde(default = "default_true")]
    auto_pull: bool,
}

fn default_true() -> bool {
    true
}

async fn api_engine_start(
    State(core): State<Arc<DaemonCore>>,
    body: Option<Json<StartRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    match core
        .start_model(req.model, req.ctx, req.kv_mode, req.effort, req.auto_pull)
        .await
    {
        Ok((model, port)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "model": model, "port": port })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_engine_stop(State(core): State<Arc<DaemonCore>>) -> Json<Value> {
    core.stop_engine().await;
    Json(json!({ "ok": true }))
}

async fn api_engine_restart(State(core): State<Arc<DaemonCore>>) -> Response {
    match core.restart_engine().await {
        Ok((model, port)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "model": model, "port": port })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SwitchRequest {
    model: String,
    #[serde(default = "default_true")]
    auto_pull: bool,
}

async fn api_engine_switch(
    State(core): State<Arc<DaemonCore>>,
    Json(req): Json<SwitchRequest>,
) -> Response {
    match core.switch_model(req.model, req.auto_pull).await {
        Ok((model, port)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "model": model, "port": port })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ConfigPatch {
    default_model: Option<String>,
    ctx: Option<String>,
    kv_mode: Option<KvMode>,
    effort: Option<String>,
    tool_profile: Option<String>,
    idle_timeout_mins: Option<u64>,
    ram_guard_min_free_pct: Option<u32>,
}

async fn api_update_config(
    State(core): State<Arc<DaemonCore>>,
    Json(patch): Json<ConfigPatch>,
) -> Response {
    let updated = {
        let mut cfg = core.config.write().await;
        if let Some(m) = patch.default_model {
            if m.trim().is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "default_model cannot be empty" })),
                )
                    .into_response();
            }
            cfg.default_model = core.catalog.read().await.canonical_alias(&m);
        }
        if let Some(ctx) = patch.ctx {
            match normalize_ctx(&ctx) {
                Ok(norm) => cfg.ctx = norm,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "ok": false, "error": e.to_string() })),
                    )
                        .into_response()
                }
            }
        }
        if let Some(kv) = patch.kv_mode {
            cfg.kv_mode = kv;
        }
        if let Some(eff) = patch.effort {
            match normalize_optional_choice(Some(eff), VALID_EFFORTS, "effort") {
                Ok(norm) => cfg.effort = norm,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "ok": false, "error": e.to_string() })),
                    )
                        .into_response()
                }
            }
        }
        if let Some(tp) = patch.tool_profile {
            match normalize_optional_choice(Some(tp), VALID_TOOL_PROFILES, "tool_profile") {
                Ok(norm) => cfg.tool_profile = norm,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "ok": false, "error": e.to_string() })),
                    )
                        .into_response()
                }
            }
        }
        if let Some(mins) = patch.idle_timeout_mins {
            cfg.idle_timeout_mins = mins;
        }
        if let Some(pct) = patch.ram_guard_min_free_pct {
            cfg.ram_guard_min_free_pct = pct;
        }
        if let Err(e) = cfg.save() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
        cfg.clone()
    };

    let mut pi_synced = false;
    if let Ok(tokens) = ctx_to_tokens(&updated.ctx) {
        if let Ok(pi_path) = Config::pi_models_path() {
            if let Ok(changed) = sync_pi_models_json(&pi_path, tokens, updated.proxy_port) {
                pi_synced = changed;
            }
        }
    }

    core.broadcast_status().await;
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "config": updated, "pi_synced": pi_synced })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct ClearCacheRequest {
    target: String,
}

async fn api_clear_cache(
    State(core): State<Arc<DaemonCore>>,
    Json(req): Json<ClearCacheRequest>,
) -> Response {
    let target = req.target;
    let res = tokio::task::spawn_blocking(move || telemetry::clear_disk_cache(&target)).await;
    match res {
        Ok(Ok(freed_bytes)) => {
            core.refresh_disk_cache().await;
            core.broadcast_status().await;
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "freed_bytes": freed_bytes })),
            )
                .into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_quit(State(core): State<Arc<DaemonCore>>) -> Json<Value> {
    core.log_daemon("Quit requested via API");
    let core_clone = Arc::clone(&core);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        core_clone.cancel_download().await;
        core_clone.stop_engine().await;
        core_clone.request_tray_quit().await;
    });
    Json(json!({ "ok": true }))
}

struct ActiveRequestGuard {
    core: Arc<DaemonCore>,
    started: Instant,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        let core = Arc::clone(&self.core);
        let dur = self.started.elapsed().as_secs_f64();
        tokio::spawn(async move {
            core.metrics.write().await.record_request_end(dur);
            core.touch_activity().await;
        });
    }
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

pub(crate) fn sse_line_has_token(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return false;
    };
    let payload = payload.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(payload) else {
        return false;
    };
    let Some(choice) = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return false;
    };
    if let Some(delta) = choice.get("delta") {
        for field in ["content", "reasoning_content", "reasoning"] {
            if delta
                .get(field)
                .and_then(Value::as_str)
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                return true;
            }
        }
        if delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|arr| !arr.is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    if choice
        .get("text")
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    false
}

async fn proxy_v1(
    State(core): State<Arc<DaemonCore>>,
    AxumPath(subpath): AxumPath<String>,
    req: Request,
) -> Response {
    let default_model = core.config.read().await.default_model.clone();
    let port = match core.active_port().await {
        Some(p) => p,
        None => {
            core.log_daemon(&format!(
                "Lazy wake-up triggered by /v1/{subpath} — starting {default_model}"
            ));
            match core.ensure_running(&default_model).await {
                Ok((_, p)) => p,
                Err(e) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({
                            "error": {
                                "message": format!("failed to wake up fermion model: {e}"),
                                "type": "server_error"
                            }
                        })),
                    )
                        .into_response();
                }
            }
        }
    };

    let track_inference = subpath.starts_with("chat/completions")
        || subpath.starts_with("completions")
        || subpath.starts_with("responses");

    let req_start = Instant::now();
    let _active_guard = if track_inference {
        core.metrics.write().await.record_request_start();
        core.touch_activity().await;
        Some(ActiveRequestGuard {
            core: Arc::clone(&core),
            started: req_start,
        })
    } else {
        core.touch_activity().await;
        None
    };

    let query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let target_url = format!("http://127.0.0.1:{port}/v1/{subpath}{query}");
    let method = req.method().clone();
    let incoming_headers = req.headers().clone();

    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": { "message": e.to_string() } })),
            )
                .into_response();
        }
    };

    let mut out_req = core.http_client.request(method, &target_url);
    for (name, value) in &incoming_headers {
        if !is_hop_by_hop(name.as_str()) {
            out_req = out_req.header(name.clone(), value.clone());
        }
    }
    if !body_bytes.is_empty() {
        out_req = out_req.body(body_bytes);
    }

    let upstream_resp = match out_req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": {
                        "message": format!("upstream request failed: {e}"),
                        "type": "upstream_error"
                    }
                })),
            )
                .into_response();
        }
    };

    let status = upstream_resp.status();
    let mut resp_headers = HeaderMap::new();
    let mut is_sse = false;
    for (name, value) in upstream_resp.headers() {
        if name == header::CONTENT_TYPE
            && value
                .to_str()
                .map(|s| s.contains("text/event-stream"))
                .unwrap_or(false)
        {
            is_sse = true;
        }
        if !is_hop_by_hop(name.as_str()) {
            resp_headers.append(name.clone(), value.clone());
        }
    }
    if is_sse {
        resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        resp_headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }

    let mut upstream_stream = upstream_resp.bytes_stream();
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let core_stream = Arc::clone(&core);

    tokio::spawn(async move {
        let _guard = _active_guard;
        let mut first_token_at: Option<Instant> = None;
        let mut sse_buf = String::new();

        while let Some(chunk_res) = upstream_stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    if !chunk.is_empty() && first_token_at.is_none() && track_inference {
                        if is_sse {
                            sse_buf.push_str(&String::from_utf8_lossy(&chunk));
                            while let Some(idx) = sse_buf.find('\n') {
                                let line = sse_buf[..idx].to_string();
                                sse_buf.drain(..=idx);
                                if sse_line_has_token(&line) {
                                    let now = Instant::now();
                                    first_token_at = Some(now);
                                    let ttft_ms =
                                        now.duration_since(req_start).as_secs_f64() * 1000.0;
                                    core_stream.metrics.write().await.record_ttft(ttft_ms);
                                    sse_buf.clear();
                                    sse_buf.shrink_to_fit();
                                    break;
                                }
                            }
                            if sse_buf.len() > 64 * 1024 {
                                sse_buf.clear();
                            }
                        } else {
                            let now = Instant::now();
                            first_token_at = Some(now);
                            let ttft_ms = now.duration_since(req_start).as_secs_f64() * 1000.0;
                            core_stream.metrics.write().await.record_ttft(ttft_ms);
                        }
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    break;
                }
            }
        }

        if first_token_at.is_none()
            && track_inference
            && is_sse
            && !sse_buf.is_empty()
            && sse_line_has_token(&sse_buf)
        {
            let ttft_ms = Instant::now().duration_since(req_start).as_secs_f64() * 1000.0;
            core_stream.metrics.write().await.record_ttft(ttft_ms);
        }
    });

    let mut response = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    *response.status_mut() = status;
    *response.headers_mut() = resp_headers;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sse_line_has_token() {
        assert!(!sse_line_has_token(": keep-alive"));
        assert!(!sse_line_has_token("data: [DONE]"));
        assert!(!sse_line_has_token(
            r#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#
        ));
        assert!(!sse_line_has_token(
            r#"data: {"choices":[{"delta":{"content":""}}]}"#
        ));
        assert!(sse_line_has_token(
            r#"data: {"choices":[{"delta":{"reasoning_content":"Let"}}]}"#
        ));
        assert!(sse_line_has_token(
            r#"data: {"choices":[{"delta":{"reasoning":"Think"}}]}"#
        ));
        assert!(sse_line_has_token(
            r#"data: {"choices":[{"delta":{"content":"OK"}}]}"#
        ));
        assert!(sse_line_has_token(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"c1"}]}}]}"#
        ));
        assert!(sse_line_has_token(
            r#"data: {"choices":[{"text":"Hello"}]}"#
        ));
    }
}
