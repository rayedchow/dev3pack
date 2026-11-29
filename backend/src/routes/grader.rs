//! Routes: the x402 grading API and the sealed grader (`/api/v1/...`).
//!
//! Same paths, methods, status codes, headers and JSON bodies as the old
//! Next.js route handlers under `web/app/api/v1/`.

use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body as HttpBody;
use axum::extract::{Path, Query};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::devnet_runs::{is_live_gym, note_for_channel};
use crate::enclave::grader::{enclave, enclave_named, iso, new_run_id, RecordResultInput, ResultKind, SealEnvelope};
use crate::enclave::identity::Tamper;
use crate::env::{env, explorer_address, explorer_tx, is_devnet, Tee};
use crate::events::{emit, recent_events, subscribe, FeedEvent, Lane, NewEvent};
use crate::http::{json_status, require_deployment, ApiError, ApiResult, Body};
use crate::policy::{open_ai_compatible_policy, scripted_policy, Policy};
use crate::solana::{config_pda, fetch, grader_pda, gym_pda, hex, maybe_deployment};
use crate::types::MonitorEvent;
use crate::x402::{parse_payment_header, payment_required};

pub fn router() -> Router {
    Router::new()
        .route("/api/v1/enclave", get(enclave_info))
        .route("/api/v1/enclave/attest", post(attest))
        .route("/api/v1/enclave/seal", post(seal))
        .route("/api/v1/enclave/cosign", post(cosign))
        .route("/api/v1/gyms/{id}", get(gym))
        .route("/api/v1/gyms/{id}/tasks", get(tasks))
        .route("/api/v1/gyms/{id}/grade", post(grade))
        .route("/api/v1/gyms/{id}/sealed-test", post(sealed_test))
        .route("/api/v1/channels/{channel}", get(channel_tab))
        .route("/api/v1/channels/{channel}/settle", post(settle))
        .route("/api/v1/demo/tamper", post(tamper))
        .route("/api/v1/events", get(events))
        .route("/api/v1/status", get(status))
}

const HARDWARE_NAMES: [&str; 3] = ["none", "tdx", "sev-snp"];

fn hardware_name(code: u8) -> Value {
    HARDWARE_NAMES.get(code as usize).map_or(Value::Null, |n| json!(n))
}

/// The request's full URL, as `req.url` was in the old handlers (the x402 `resource`).
fn request_url(headers: &HeaderMap, uri: &Uri) -> String {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    let proto = headers.get("x-forwarded-proto").and_then(|h| h.to_str().ok()).unwrap_or("http");
    format!("{proto}://{host}{uri}")
}

/// Turns any error into a 400 (the old handlers' `catch → HttpError(400, message)`).
fn bad_request(err: anyhow::Error) -> ApiError {
    match err.downcast::<ApiError>() {
        Ok(api) => api,
        Err(err) => ApiError::bad_request(err.to_string()),
    }
}

/* ---------- Enclave ---------- */

/// The grader's public identity and its onchain record (the SCC-style record Solana checks).
async fn enclave_info() -> ApiResult<Json<Value>> {
    let e = enclave().await?;
    let rec = e.record().await.ok().flatten();
    let mut out = serde_json::to_value(e.info()).map_err(anyhow::Error::from)?;
    out["record"] = match rec {
        None => Value::Null,
        Some(rec) => json!({
            "codeHash": hex(&rec.code_hash),
            "hardware": hardware_name(rec.hardware),
            "source": if rec.source == 1 { "scc" } else { "attestation-authority" },
            "reportSlot": rec.report_slot.to_string(),
            "expiresAt": iso(rec.expires_at),
        }),
    };
    Ok(Json(out))
}

#[derive(Deserialize, Default)]
struct AttestBody {
    #[serde(default)]
    force: Option<bool>,
}

/// Gets a hardware report and has the attestation authority write (or renew) the grader record.
async fn attest(Body(body): Body<AttestBody>) -> ApiResult<Json<Value>> {
    require_deployment()?;
    let r = enclave().await?.ensure_registered(body.force.unwrap_or(false)).await?;
    Ok(Json(serde_json::to_value(r).map_err(anyhow::Error::from)?))
}

/// Accepts a Gym bundle encrypted to the grader's key. Only the grader can open it.
async fn seal(Body(envelope): Body<SealEnvelope>) -> ApiResult<Json<Value>> {
    let e = enclave().await?;
    let out = e.seal(&envelope).map_err(bad_request)?;
    Ok(Json(serde_json::to_value(out).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize, Default)]
struct CosignBody {
    #[serde(default)]
    transaction: Option<String>,
}

/// The grader co-signs create_gym only for a Gym it holds, at the version it holds.
async fn cosign(Body(body): Body<CosignBody>) -> ApiResult<Json<Value>> {
    let Some(transaction) = body.transaction.filter(|t| !t.is_empty()) else {
        return Err(ApiError::bad_request("Send { transaction: base64 }."));
    };
    let e = enclave().await?;
    let signed = e.cosign_create_gym(&transaction).map_err(bad_request)?;
    Ok(Json(json!({ "transaction": signed })))
}

/* ---------- Gyms ---------- */

/// A Gym's onchain registry entry plus the record of the grader that holds it.
async fn gym(Path(id): Path<String>) -> ApiResult<Json<Value>> {
    require_deployment()?;
    let address = gym_pda(&id);
    let Some(gym) = fetch::<modelmon::Gym>(&address).await? else {
        return Err(ApiError::not_found(format!("Gym {id} is not registered on devnet.")));
    };
    let rec = fetch::<modelmon::GraderRecord>(&grader_pda(&gym.grader)).await?;
    let e = enclave().await?;
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let exclusive = if gym.exclusive_until as f64 > now {
        json!({ "holder": gym.exclusive_holder.to_string(), "until": iso(gym.exclusive_until) })
    } else {
        Value::Null
    };
    Ok(Json(json!({
        "gymId": gym.gym_id,
        "address": address.to_string(),
        "explorer": explorer_address(&address.to_string()),
        "leader": gym.leader.to_string(),
        "pricePerRep": gym.price_per_rep.to_string(),
        "split": { "leaderBps": gym.leader_bps, "contributorBps": gym.contributor_bps, "platformBps": gym.platform_bps },
        "graderVersion": format!("sha256:{}", hex(&gym.grader_version)),
        "trainTasks": gym.train_tasks,
        "heldoutTasks": gym.heldout_tasks,
        "exclusive": exclusive,
        "grader": {
            "key": gym.grader.to_string(),
            "record": grader_pda(&gym.grader).to_string(),
            "codeHash": rec.as_ref().map(|r| hex(&r.code_hash)),
            "hardware": rec.as_ref().map_or(Value::Null, |r| hardware_name(r.hardware)),
            "expiresAt": rec.as_ref().map(|r| iso(r.expires_at)),
            "servedHere": e.grader_key() == gym.grader,
        },
    })))
}

/// The training set's public half: prompts, addresses, starting balances. Held-out tasks never appear.
async fn tasks(Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let e = enclave().await?;
    let Some(version) = e.grader_version(&id) else {
        return Err(ApiError::not_found(format!("Gym {id} is not sealed in this grader.")));
    };
    let tasks = e.train_tasks(&id)?;
    Ok(Json(json!({ "gym_id": id, "grader_version": format!("sha256:{version}"), "tasks": tasks })))
}

/// `POST /api/v1/gyms/{id}/grade`, x402-gated.
/// Without X-PAYMENT: 402 with payment requirements (open a channel, then sign vouchers).
/// With X-PAYMENT: a voucher covering everything graded so far plus this call.
async fn grade(Path(id): Path<String>, headers: HeaderMap, uri: Uri, Body(body): Body<Value>) -> ApiResult<Response> {
    require_deployment()?;
    let e = enclave().await?;
    let body = if body.is_object() { body } else { json!({}) };
    let n = body["rollouts"].as_array().map_or(1, Vec::len);
    let url = request_url(&headers, &uri);
    let header = headers.get("x-payment").and_then(|h| h.to_str().ok());
    let payment = match parse_payment_header(header) {
        Some(Ok(payment)) => payment,
        problem => {
            let reqs = e.requirements(&id, &url, n).await?;
            let error = match problem {
                Some(Err(error)) => error,
                _ => {
                    emit(NewEvent::new(
                        Lane::Enclave,
                        "x402.challenge",
                        format!("402 Payment Required for {n} rollouts at {id}"),
                    ));
                    "Payment required: open a payment channel and send a signed voucher in X-PAYMENT.".into()
                }
            };
            return Ok(payment_required(&error, &reqs));
        }
    };
    let out = e.grade(&id, &body, &payment, &url).await?;
    let mut res = json_status(out.status, out.body);
    for (name, value) in out.headers {
        if let Ok(v) = value.parse() {
            res.headers_mut().insert(name, v);
        }
    }
    Ok(res)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum PolicySpec {
    Scripted {
        skill: Value,
    },
    #[serde(rename_all = "camelCase")]
    Openai {
        base_url: String,
        model: String,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        weights_hash: Option<String>,
    },
}

const POLICY_HELP: &str = "Send { policy: { type: 'scripted', skill } | { type: 'openai', baseUrl, model } }.";

fn to_policy(spec: &Value) -> Result<std::sync::Arc<dyn Policy>, ApiError> {
    if spec.is_null() {
        return Err(ApiError::bad_request(POLICY_HELP));
    }
    match spec["type"].as_str() {
        Some("scripted") | Some("openai") => {}
        _ => return Err(ApiError::bad_request("Unknown policy type.")),
    }
    let spec: PolicySpec = serde_json::from_value(spec.clone()).map_err(|_| ApiError::bad_request(POLICY_HELP))?;
    Ok(match spec {
        PolicySpec::Scripted { skill } => {
            let skill = match &skill {
                Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                Value::String(s) => s.trim().parse().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            scripted_policy(skill, "scripted demo policy")
        }
        PolicySpec::Openai { base_url, model, api_key, weights_hash } => {
            open_ai_compatible_policy(&base_url, &model, api_key, weights_hash)
        }
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SealedTestBody {
    policy: Value,
    baseline: Value,
    record: Option<bool>,
    reps: Option<Value>,
    cost: Option<Value>,
}

/// Runs the held-out tasks inside the grader and returns one score.
/// With `baseline`, also scores the before-model and, with `record: true`,
/// writes an improvement record onchain signed by the verified grader.
async fn sealed_test(Path(id): Path<String>, Body(body): Body<SealedTestBody>) -> ApiResult<Json<Value>> {
    require_deployment()?;
    let e = enclave().await?;
    let after = e.sealed_test(&id, to_policy(&body.policy)?.as_ref(), None).await?;
    let before = if body.baseline.is_null() {
        None
    } else {
        Some(e.sealed_test(&id, to_policy(&body.baseline)?.as_ref(), None).await?)
    };
    let mut record = Value::Null;
    if body.record == Some(true) {
        let reps = match &body.reps {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) => s.parse().unwrap_or(0.0),
            _ => 0.0,
        };
        // `BigInt(body.cost ?? "0")`: a decimal string or a whole number.
        let cost = match &body.cost {
            None | Some(Value::Null) => Some(0),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            Some(Value::Number(n)) => n.as_u64(),
            Some(_) => None,
        }
        .ok_or_else(|| ApiError::new(500, "Cannot convert cost to a BigInt"))?;
        let r = e
            .record_result(RecordResultInput {
                gym_id: id.clone(),
                run_id: new_run_id(),
                kind: if before.is_some() { ResultKind::Evolution } else { ResultKind::Badge },
                model_before: before.as_ref().unwrap_or(&after).policy_id.clone(),
                model_after: after.policy_id.clone(),
                before: before.as_ref().unwrap_or(&after).score as f64,
                after: after.score as f64,
                ci: after.ci as f64,
                n: after.n as u32,
                reps: reps.max(0.0) as u64,
                cost,
            })
            .await?;
        record = serde_json::to_value(r).map_err(anyhow::Error::from)?;
    }
    Ok(Json(json!({ "before": before, "after": after, "record": record })))
}

/* ---------- Channels ---------- */

/// The grader's tab for a channel: running total, reps, flags. Vouchers are not secret.
async fn channel_tab(Path(channel): Path<String>) -> ApiResult<Json<Value>> {
    let tab = enclave().await?.tab(&channel).ok_or_else(|| ApiError::not_found("No tab for that channel."))?;
    let mut out = serde_json::to_value(tab).map_err(anyhow::Error::from)?;
    if let Value::Object(map) = &mut out {
        map.shift_remove("idempotency");
    }
    Ok(Json(out))
}

/// Closes the tab: one transaction pays the Gym Leader, contributors and platform, and refunds the trainer.
async fn settle(Path(channel): Path<String>) -> ApiResult<Json<Value>> {
    require_deployment()?;
    let r = enclave().await?.settle(&channel).await.map_err(bad_request)?;
    if !r.ok {
        return Err(ApiError::new(409, format!("Settlement rejected: {}", r.error.clone().unwrap_or_default())));
    }
    let mut out = serde_json::to_value(&r).map_err(anyhow::Error::from)?;
    out["explorer"] = json!(explorer_tx(r.tx.as_deref().unwrap_or("")));
    Ok(Json(out))
}

/* ---------- Tamper demo ---------- */

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TamperBody {
    channel: Option<String>,
    gym_id: Option<String>,
}

/// The "we try to cheat" demo. Builds a modified grader (every reward forced
/// to 1.0), which changes its code fingerprint, then has it:
///  1. ask for a grader record: refused onchain (code not approved),
///  2. try to settle a real channel with the trainer's real voucher: refused
///     (GraderNotVerified),
///  3. try to write a fake 100% improvement record: refused.
///
/// All three are real devnet transactions that land and fail, visible on Explorer.
/// The channel is untouched; the real grader can still settle it.
async fn tamper(Body(body): Body<TamperBody>) -> ApiResult<Json<Value>> {
    require_deployment()?;
    let gym_id = body.gym_id.unwrap_or_else(|| "solana-transactions".into());
    let channel = body.channel.filter(|c| !c.is_empty());
    let real = enclave().await?;
    let fake = enclave_named("grader-tampered", Tamper::Inflate).await?;
    let (real_hash, fake_hash) = (&real.id.code_hash, &fake.id.code_hash);
    emit(
        NewEvent::new(
            Lane::Enclave,
            "tamper.start",
            format!(
                "Swapped in a modified grader that forces every reward to 1.0. Code fingerprint {}… → {}…",
                &real_hash[..real_hash.len().min(8)],
                &fake_hash[..fake_hash.len().min(8)]
            ),
        )
        .ok(false)
        .data(json!({ "approved": real_hash, "tampered": fake_hash, "grader": fake.grader_key().to_string() })),
    );

    let registration = fake.ensure_registered(true).await?;

    let mut settlement = None;
    if let Some(tab) = channel.as_deref().and_then(|c| real.tab(c)) {
        if tab.settled.is_none() && tab.signature.is_some() {
            fake.adopt_tab(&tab);
            settlement = Some(fake.settle(&tab.channel).await?);
        }
    }

    let record = fake
        .record_result(RecordResultInput {
            gym_id,
            run_id: new_run_id(),
            kind: ResultKind::Evolution,
            model_before: "00".repeat(32),
            model_after: "ff".repeat(32),
            before: 41.0,
            after: 100.0,
            ci: 0.0,
            n: 1,
            reps: 0,
            cost: 0,
        })
        .await?;

    if let Some(channel) = &channel {
        // Show each refusal in the run monitor's Solana lane, with its failed transaction.
        let sigs = [registration.signature.clone(), settlement.as_ref().and_then(|s| s.tx.clone()), record.tx.clone()];
        for sig in sigs.into_iter().flatten() {
            note_for_channel(
                channel,
                MonitorEvent { kind: "rejected".into(), signature: Some(sig), ..Default::default() },
            );
        }
    }
    Ok(Json(json!({
        "approvedCodeHash": real_hash,
        "tamperedCodeHash": fake_hash,
        "tamperedGrader": fake.grader_key().to_string(),
        "registration": with_explorer(&registration, &registration.signature),
        "settlement": settlement.as_ref().map_or(Value::Null, |s| with_explorer(s, &s.tx)),
        "record": with_explorer(&record, &record.tx),
    })))
}

/// An outcome as JSON plus an `explorer` link for its transaction (null when none).
fn with_explorer<T: serde::Serialize>(outcome: &T, tx: &Option<String>) -> Value {
    let mut v = serde_json::to_value(outcome).unwrap_or(Value::Null);
    v["explorer"] = tx.as_deref().map_or(Value::Null, |t| json!(explorer_tx(t)));
    v
}

/* ---------- Events ---------- */

#[derive(Deserialize, Default)]
struct EventsQuery {
    since: Option<String>,
    format: Option<String>,
}

/// One SSE frame: `id`, `event` (the kind) and `data` (the event as JSON).
fn sse_frame(e: &FeedEvent) -> String {
    format!("id: {}\nevent: {}\ndata: {}\n\n", e.id, e.kind, serde_json::to_string(e).unwrap_or_default())
}

/// Server-sent events for the live visualizer. Replays recent events after
/// `?since=<id>` (or Last-Event-ID), then streams new ones, with a `: ping`
/// comment every 15 seconds. Add `?format=json` to get the recent events once
/// as JSON instead.
async fn events(Query(q): Query<EventsQuery>, headers: HeaderMap) -> Response {
    let raw = q.since.or_else(|| headers.get("last-event-id").and_then(|h| h.to_str().ok()).map(str::to_string));
    // `Number(x)` semantics: missing or empty is 0; anything unparsable matches nothing.
    let since = match raw.as_deref().map(str::trim) {
        None | Some("") => 0,
        Some(s) => s.parse::<f64>().ok().filter(|f| f.is_finite()).map_or(u64::MAX, |f| f.max(0.0) as u64),
    };
    if q.format.as_deref() == Some("json") {
        return Json(recent_events(since)).into_response();
    }
    // Subscribe before replaying, then skip anything the replay already sent.
    let rx = subscribe();
    let replay = recent_events(since);
    let last = replay.last().map_or(0, |e| e.id);
    let replayed = futures::stream::iter(replay.into_iter().map(|e| sse_frame(&e)));
    let ping = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(15), Duration::from_secs(15));
    let live = futures::stream::unfold((rx, ping, last), |(mut rx, mut ping, mut last)| async move {
        let frame = loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Ok(e) if e.id > last => {
                        last = e.id;
                        break Some(sse_frame(&e));
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break None,
                },
                _ = ping.tick() => break Some(": ping\n\n".to_string()),
            }
        };
        frame.map(|f| (f, (rx, ping, last)))
    });
    let stream = replayed.chain(live).map(Ok::<_, Infallible>);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header(header::CONNECTION, "keep-alive")
        .body(HttpBody::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/* ---------- Status ---------- */

/// What is deployed on devnet and what the program currently trusts.
async fn status() -> ApiResult<Json<Value>> {
    let d = maybe_deployment();
    let cfg = match d {
        Some(_) => fetch::<modelmon::Config>(&config_pda()).await?,
        None => None,
    };
    let e = env();
    let live_gyms: Vec<&str> = ["solana-transactions"].into_iter().filter(|g| is_live_gym(g)).collect();
    let tee = if e.tee == Tee::Dstack { "dstack" } else { "dev" };
    Ok(Json(json!({
        "mode": if is_devnet() { "devnet" } else { "mock" },
        "liveGyms": live_gyms,
        "tee": tee,
        "network": "devnet",
        "programId": e.program_id,
        "deployment": d,
        "config": cfg.map(config_view),
    })))
}

fn config_view(cfg: modelmon::Config) -> Value {
    let pending = if cfg.has_pending {
        json!({ "codeHash": hex(&cfg.pending_hash), "effectiveAt": iso(cfg.pending_effective_at) })
    } else {
        Value::Null
    };
    json!({
        "admin": cfg.admin.to_string(),
        "attestationAuthority": cfg.attestation_authority.to_string(),
        "approvedCodeHashes": cfg.approved.iter().map(|h| hex(h)).collect::<Vec<_>>(),
        "pending": pending,
        "timelockSeconds": cfg.timelock_secs,
        "allowUnattested": cfg.allow_unattested,
    })
}
