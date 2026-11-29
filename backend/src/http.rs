//! Shared HTTP helpers for the route handlers: one error type that renders as
//! `{"error": "..."}` with a status code, and a lenient JSON body extractor.

use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::solana::{maybe_deployment, Deployment};

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), message: message.into() }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApiError {}

/// Any other error is a 500, unless it wraps an `ApiError` (then its status is kept).
impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        match err.downcast::<ApiError>() {
            Ok(api) => api,
            Err(err) => {
                tracing::error!("{err:#}");
                Self::new(500, err.to_string())
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Shorthand for returning an `ApiError` from functions that use `anyhow::Result`.
pub fn fail<T>(status: u16, message: impl Into<String>) -> anyhow::Result<T> {
    Err(ApiError::new(status, message).into())
}

pub fn require_deployment() -> Result<Deployment, ApiError> {
    maybe_deployment().ok_or_else(|| ApiError::new(503, "Devnet is not set up yet. Run `cargo run --bin setup-devnet` with the server running."))
}

/// A JSON body that falls back to `T::default()` when the body is missing or
/// not valid JSON, like `req.json().catch(() => ({}))` in the old handlers.
pub struct Body<T>(pub T);

impl<S, T> FromRequest<S> for Body<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state).await.map_err(|e| ApiError::bad_request(e.to_string()))?;
        if bytes.is_empty() {
            return Ok(Body(T::default()));
        }
        Ok(Body(serde_json::from_slice(&bytes).unwrap_or_default()))
    }
}

/// `Json(value)` with a status code.
pub fn json_status<T: serde::Serialize>(status: u16, value: T) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), Json(value)).into_response()
}
