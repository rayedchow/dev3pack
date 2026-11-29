//! Routes: the app's product API. Same paths, methods, JSON, status codes and
//! error bodies as the old Next.js route handlers under `web/app/api` and
//! `web/app/v1`.
//!
//! - `/api/gyms...`, `/api/creators/{handle}`: the realm atlas and the Gym catalogue.
//! - `/api/models...`, `/api/runs...`, `/api/league`: models, runs and rankings.
//! - `/api/monitor...`: the run monitor (JSON, or a server-sent event stream).
//! - `/api/wallet/...`: linking a browser wallet to a trainer handle.
//! - `/v1/telemetry`, `/v1/gyms/{id}/packages`: integrations with a key.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::body::{Body as RawBody, Bytes};
use axum::extract::{Path, Query};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::atlas_registry::{
    accept_model_submission, create_atlas_gym, creator_profile, evaluate_session, find_atlas_gym, gym_activity,
    list_atlas_gyms, list_league_bots, record_session, require_atlas_gym, store_sealed_package,
};
use crate::catalog::{all_tags, category_by_id, grading_methods, gym_by_id, training_examples};
use crate::gym_attestations::gym_attestations;
use crate::http::{json_status, ApiError, ApiResult, Body};
use crate::integration_auth::{bearer, identify, require_key, Access};
use crate::js;
use crate::live_gym::with_onchain_data;
use crate::monitor::{snapshot, MonitorQuery};
use crate::reported_runs::{public_grading_volume_cents, save_report};
use crate::search::{search_gyms, SearchFilters, SearchMode};
use crate::service;
use crate::wallet_links::{create_challenge, link_wallet, linked_trainer};

pub fn router() -> Router {
    Router::new()
        .route("/api/creators/{handle}", get(creator))
        .route("/api/gyms", get(list_gyms).post(create_gym))
        .route("/api/gyms/search", get(search))
        .route("/api/gyms/{id}", get(gym))
        .route("/api/gyms/{id}/view", get(gym_view))
        .route("/api/gyms/{id}/attestations", get(attestations))
        .route("/api/gyms/{id}/evaluations", post(evaluations))
        .route("/api/gyms/{id}/examples", get(examples))
        .route("/api/gyms/{id}/submissions", post(submissions))
        .route("/api/gyms/{id}/transactions", post(transactions))
        .route("/api/league", get(league))
        .route("/api/models", get(list_models).post(create_model))
        .route("/api/models/{id}", get(get_model).patch(configure_model))
        .route("/api/models/{id}/credits", post(add_credits))
        .route("/api/monitor", get(monitor))
        .route("/api/monitor/connect", post(connect).delete(disconnect))
        .route("/api/runs", get(list_runs).post(start_run))
        .route("/api/runs/{id}", get(get_run))
        .route("/api/runs/{id}/settle", post(settle_run))
        .route("/api/runs/{id}/test", post(sealed_test))
        .route("/api/wallet/challenge", post(wallet_challenge))
        .route("/api/wallet/link", get(wallet_link).post(link))
        .route("/v1/telemetry", post(telemetry))
        .route("/v1/gyms/{id}/packages", post(packages))
}

/* ---------- Helpers ---------- */

/// `Response.json(value)` from a fallible handler; errors render as `{"error": ...}`.
fn ok<T: serde::Serialize>(value: ApiResult<T>) -> Response {
    match value {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `respond(work, 201)`.
fn created<T: serde::Serialize>(value: ApiResult<T>) -> Response {
    match value {
        Ok(v) => json_status(201, v),
        Err(e) => e.into_response(),
    }
}

/// `readJson(request)`: the body must be valid JSON.
fn read_json(body: &Bytes) -> ApiResult<Value> {
    serde_json::from_slice(body).map_err(|_| ApiError::bad_request("Invalid JSON."))
}

/// Reads at most `limit` bytes of body (`limitedBody`).
async fn limited_body(body: RawBody, limit: usize) -> ApiResult<Bytes> {
    axum::body::to_bytes(body, limit).await.map_err(|_| ApiError::new(413, "Request exceeds the size limit."))
}

/* ---------- Gyms ---------- */

async fn creator(Path(handle): Path<String>) -> Response {
    ok(creator_profile(&handle))
}

async fn list_gyms() -> Response {
    ok(list_atlas_gyms().map(|gyms| json!({ "gyms": gyms })))
}

async fn create_gym(body: Bytes) -> Response {
    created(read_json(&body).and_then(|b| create_atlas_gym(&b)))
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SearchParams {
    q: Option<String>,
    mode: Option<String>,
    category: Option<String>,
    tags: Option<String>,
    status: Option<String>,
    grading: Option<String>,
    max_price: Option<String>,
}

/// `GET /api/gyms/search?q=&mode=meaning|exact&category=&tags=a,b&status=&grading=&maxPrice=`
async fn search(Query(p): Query<SearchParams>) -> Response {
    let mut filters = SearchFilters { category: category_by_id(p.category.as_deref()).map(|c| c.id.clone()), ..Default::default() };
    filters.tags =
        p.tags.as_deref().unwrap_or("").split(',').filter(|t| all_tags().iter().any(|a| a == t)).map(String::from).collect();
    filters.status = p.status.filter(|s| ["open", "exclusive", "soon"].contains(&s.as_str()));
    filters.grading = p.grading.filter(|g| grading_methods().contains(g));
    if let Some(raw) = p.max_price.as_deref().filter(|s| !s.is_empty()) {
        let max = js::parse_number(raw);
        if max.is_finite() && max > 0.0 {
            filters.max_price = Some(max);
        }
    }
    let exact = p.mode.as_deref() == Some("exact");
    let q = js::slice(p.q.as_deref().unwrap_or(""), 200);
    let results = search_gyms(&q, if exact { SearchMode::Exact } else { SearchMode::Meaning }, &filters);
    Json(json!({ "mode": if exact { "exact" } else { "meaning" }, "results": results })).into_response()
}

async fn gym(Path(id): Path<String>) -> Response {
    ok((|| {
        Ok(json!({
            "gym": require_atlas_gym(&id)?,
            "activity": gym_activity(&id)?,
            "gradingVolumeCents": public_grading_volume_cents(&id)?,
        }))
    })())
}

/// What the Gym page shows: an atlas Gym, or a registered catalogue Gym with its onchain values.
async fn gym_view(Path(id): Path<String>) -> Response {
    match find_atlas_gym(&id) {
        Err(e) => e.into_response(),
        Ok(Some(gym)) => Json(json!({ "kind": "atlas", "gym": gym })).into_response(),
        Ok(None) => match gym_by_id(&id) {
            Some(registered) => Json(json!({ "kind": "registered", "gym": with_onchain_data(registered).await })).into_response(),
            None => ApiError::not_found("Gym not found").into_response(),
        },
    }
}

async fn attestations(Path(id): Path<String>) -> Response {
    ok(gym_attestations(&id).await)
}

async fn evaluations(Path(id): Path<String>, body: Bytes) -> Response {
    ok(read_json(&body).and_then(|b| evaluate_session(&id, &b)))
}

async fn examples(Path(id): Path<String>) -> Response {
    ok(require_atlas_gym(&id).map(|gym| {
        let mut out = json!({ "examples": training_examples(&gym) });
        if let Some(source) = gym.source {
            out["source"] = source;
        }
        out
    }))
}

async fn submissions(Path(id): Path<String>, body: Bytes) -> Response {
    created(read_json(&body).and_then(|b| accept_model_submission(&id, &b)))
}

async fn transactions(Path(id): Path<String>, body: Bytes) -> Response {
    ok(read_json(&body).and_then(|b| record_session(&id, &b)))
}

#[derive(serde::Deserialize)]
struct LeagueParams {
    view: Option<String>,
}

async fn league(Query(p): Query<LeagueParams>) -> Response {
    let bots = list_league_bots();
    if p.view.as_deref() == Some("bots") {
        return ok(bots);
    }
    ok(bots.map(|b| service::league(&b)))
}

/* ---------- Models and runs ---------- */

async fn list_models() -> Response {
    Json(service::list_models()).into_response()
}

async fn create_model(Body(body): Body<Value>) -> Response {
    created(service::create_model(&body).await)
}

async fn get_model(Path(id): Path<String>) -> Response {
    ok(service::get_model(&id))
}

async fn configure_model(Path(id): Path<String>, body: Bytes) -> Response {
    ok(read_json(&body).and_then(|b| service::configure_model(&id, &b)))
}

/// `POST { amount }`: deposit USDC into this model's vault.
async fn add_credits(Path(id): Path<String>, Body(body): Body<Value>) -> Response {
    ok(service::add_credits(&id, &body).await)
}

async fn list_runs() -> Response {
    Json(service::list_runs()).into_response()
}

async fn start_run(Body(body): Body<Value>) -> Response {
    created(service::start_run(&body).await)
}

async fn get_run(Path(id): Path<String>) -> Response {
    ok(service::get_run(&id))
}

async fn settle_run(Path(id): Path<String>) -> Response {
    ok(service::settle_run(&id).await)
}

async fn sealed_test(Path(id): Path<String>) -> Response {
    ok(service::run_sealed_test(&id).await)
}

/* ---------- Monitor ---------- */

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MonitorParams {
    run: Option<String>,
    sample_start: Option<String>,
    trainer: Option<String>,
    stream: Option<String>,
}

const MONITOR_COOKIE: &str = "monitor_view";

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// `encodeURIComponent`.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `GET /api/monitor`: one snapshot, or with `?stream` a server-sent event every 1.2 s for up to five minutes.
async fn monitor(Query(p): Query<MonitorParams>, headers: HeaderMap) -> Response {
    let query = MonitorQuery {
        sample_start: MonitorQuery::sample_start(p.sample_start.as_deref()),
        selected: p.run,
        trainer: p.trainer,
        key: cookie(&headers, MONITOR_COOKIE),
    };
    let private = [(header::CACHE_CONTROL, "no-store, private, no-transform"), (header::VARY, "Cookie")];
    if p.stream.is_none() {
        let mut last_active = None;
        return match snapshot(&query, &mut last_active) {
            Ok(s) => (private, Json(s)).into_response(),
            Err(e) => e.into_response(),
        };
    }
    let connected_at = Instant::now();
    let state = (query, None::<String>, true);
    let stream = futures::stream::unfold(state, move |(query, mut last_active, first)| async move {
        if !first {
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
        if connected_at.elapsed() >= Duration::from_secs(300) {
            return None;
        }
        let snap = snapshot(&query, &mut last_active).ok()?;
        let line = format!("data: {}\n\n", serde_json::to_string(&snap).ok()?);
        Some((Ok::<_, Infallible>(Bytes::from(line)), (query, last_active, false)))
    });
    (
        private,
        [(header::CONTENT_TYPE, "text/event-stream"), (header::HeaderName::from_static("x-accel-buffering"), "no")],
        RawBody::from_stream(stream),
    )
        .into_response()
}

/// `POST /api/monitor/connect` with `Authorization: Bearer <viewer key>`: sets the viewer cookie for an hour.
async fn connect(headers: HeaderMap) -> Response {
    let key = bearer(&headers, false);
    let Some((trainer, key)) = identify(key, Access::ViewerKey).zip(key) else {
        return ApiError::new(401, "The viewer key was not recognized.").into_response();
    };
    let https = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) == Some("https");
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(3600)).format("%a, %d %b %Y %H:%M:%S GMT");
    let cookie = format!(
        "{MONITOR_COOKIE}={}; Path=/api/monitor; Expires={expires}; Max-Age=3600; {}HttpOnly; SameSite=strict",
        percent_encode(key),
        if https { "Secure; " } else { "" }
    );
    set_cookie(Json(json!({ "trainer": trainer })).into_response(), &cookie)
}

async fn disconnect() -> Response {
    set_cookie(Json(json!({ "disconnected": true })).into_response(), &format!("{MONITOR_COOKIE}=; Path=/api/monitor; Max-Age=0"))
}

fn set_cookie(mut res: Response, cookie: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

/* ---------- Wallet links ---------- */

/// `POST { address }`: a one-time message for that wallet to sign.
async fn wallet_challenge(body: Bytes) -> Response {
    ok(read_json(&body).and_then(|b| create_challenge(&b)))
}

#[derive(serde::Deserialize)]
struct AddressParams {
    address: Option<String>,
}

/// `GET ?address=`: which trainer this wallet is linked to, or null.
async fn wallet_link(Query(p): Query<AddressParams>) -> Response {
    ok(linked_trainer(p.address.as_deref().unwrap_or("")))
}

/// `POST { address, signature, trainer }`: verify the signed challenge and link the wallet to that trainer.
async fn link(body: Bytes) -> Response {
    ok(read_json(&body).and_then(|b| link_wallet(&b)))
}

/* ---------- Integrations ---------- */

/// `POST /v1/telemetry` with a trainer key: a run report for the trainer's monitor.
async fn telemetry(headers: HeaderMap, body: RawBody) -> Response {
    let trainer = match require_key(&headers, Access::TrainerKey) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let report = match limited_body(body, 512 * 1024).await {
        Ok(bytes) => read_json(&bytes),
        Err(e) => Err(e),
    };
    ok(report.and_then(|r| save_report(&trainer, &r)))
}

/// `POST /v1/gyms/{id}/packages` with a creator key: an encrypted Gym package.
/// MMG1 + recipient's 32-byte key + a libsodium sealed box. The web host never opens the package.
async fn packages(Path(id): Path<String>, headers: HeaderMap, body: RawBody) -> Response {
    let work = async {
        let creator = require_key(&headers, Access::CreatorKey)?;
        static ID: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        if !ID.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9-]{0,79}$").unwrap()).is_match(&id) {
            return Err(ApiError::bad_request("Invalid gym ID."));
        }
        if headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) != Some("application/octet-stream") {
            return Err(ApiError::new(415, "Send an encrypted Gym package."));
        }
        let body = limited_body(body, 16 * 1024 * 1024).await?;
        if body.len() <= 84 || &body[..4] != b"MMG1" {
            return Err(ApiError::bad_request("Invalid encrypted Gym package."));
        }
        let digest = hex::encode(Sha256::digest(&body));
        store_sealed_package(&creator, &id, &digest, &body)?;
        Ok(json!({ "gym": id, "creator": creator, "digest": format!("sha256:{digest}"), "status": "Awaiting grader import" }))
    };
    created(work.await)
}
