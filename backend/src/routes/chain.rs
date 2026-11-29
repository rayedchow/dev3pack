//! Routes: onchain views and run attestations. Same paths, methods, JSON,
//! status codes and error bodies as the old Next.js route handlers.
//!
//! - `/api/v1/verification`: the program, its config and every known grader's record.
//! - `/api/v1/gyms/{id}/verification`, `/api/v1/gyms/{id}/results`: one Gym's registry entry and result records.
//! - `/api/v1/channels/{channel}/rollouts`: what the sealed grader did on a payment channel.
//! - `/api/runs/{id}/attest...`: attesting a finished devnet run with a browser wallet.

use axum::extract::{Path, Query};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::http::{require_deployment, ApiError, ApiResult, Body};
use crate::js;
use crate::run_attestations::{attest_run, attestation_challenge, attestation_status, gym_results};
use crate::verification::{channel_view, gym_verification, trust_overview};

pub fn router() -> Router {
    Router::new()
        .route("/api/runs/{id}/attest", get(attest_status).post(attest))
        .route("/api/runs/{id}/attest/challenge", post(challenge))
        .route("/api/v1/verification", get(verification))
        .route("/api/v1/gyms/{id}/verification", get(gym_verification_route))
        .route("/api/v1/gyms/{id}/results", get(results))
        .route("/api/v1/channels/{channel}/rollouts", get(rollouts))
}

/// `v1(work)`: the value as JSON, or `{"error": ...}` with the error's status.
fn v1<T: serde::Serialize>(value: ApiResult<T>) -> Response {
    match value {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `GET`: whether this run can be attested, and its attestation if it has one.
async fn attest_status(Path(id): Path<String>) -> Response {
    v1(attestation_status(&id))
}

/// `POST { address, signature }`: verify the signed challenge, then write the onchain record (once per run).
async fn attest(Path(id): Path<String>, Body(body): Body<Value>) -> Response {
    let work = async {
        require_deployment()?;
        attest_run(&id, &body).await
    };
    v1(work.await)
}

/// `POST { address }`: the message the wallet signs (run, channel, Gym, score, nonce).
async fn challenge(Path(id): Path<String>, Body(body): Body<Value>) -> Response {
    v1(require_deployment().and_then(|_| attestation_challenge(&id, body.get("address"))))
}

/// The program, its config, and every known grader's onchain record (read from devnet, cached for a few seconds).
async fn verification() -> Response {
    let work = async {
        require_deployment()?;
        Ok::<_, ApiError>(trust_overview().await?)
    };
    v1(work.await)
}

/// A Gym's registry entry plus the onchain record of the grader that holds it.
async fn gym_verification_route(Path(id): Path<String>) -> Response {
    let work = async {
        require_deployment()?;
        gym_verification(&id).await?.ok_or_else(|| ApiError::not_found(format!("Gym {id} is not registered on devnet.")))
    };
    v1(work.await)
}

/// The Gym's onchain result records (badges, held-out tests, training-run attestations), read from devnet.
async fn results(Path(id): Path<String>) -> Response {
    let work = async {
        require_deployment()?;
        Ok::<_, ApiError>(json!({ "records": gym_results(&id).await? }))
    };
    v1(work.await)
}

#[derive(serde::Deserialize)]
struct RolloutParams {
    rep: Option<String>,
    limit: Option<String>,
}

/// What the sealed grader did on one payment channel: the running voucher total,
/// the latest rollouts it graded (rewards and flags only, never outputs or
/// answers), and the channel's onchain transactions. `?rep=N` adds one rollout's
/// grading detail.
async fn rollouts(Path(channel): Path<String>, Query(p): Query<RolloutParams>) -> Response {
    let limit = p.limit.as_deref().map_or(30.0, js::parse_number);
    let rep = p.rep.as_deref().map(js::parse_number);
    let work = async {
        require_deployment()?;
        channel_view(&channel, limit, rep).await?.ok_or_else(|| ApiError::not_found("No grader tab for that channel."))
    };
    v1(work.await)
}
