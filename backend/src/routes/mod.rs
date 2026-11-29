//! HTTP routes. Each group lives in its own file and returns a `Router`.
//! - `grader`: the x402 grading API and sealed grader (`/api/v1/...`).
//! - `app`: the app's product API (`/api/gyms`, `/api/models`, `/api/runs`, ...).
//! - `chain`: onchain views and attestations (verification, results, wallets).

pub mod app;
pub mod chain;
pub mod grader;

use axum::Router;

pub fn router() -> Router {
    Router::new().merge(grader::router()).merge(app::router()).merge(chain::router())
}
