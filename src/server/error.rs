//! Errors as HTTP responses: `{"error": "…"}` with the matching status.

use crate::error::NotFound;
use crate::relay::client::RegisterError;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

pub(super) type ApiResult<T = Json<Value>> = Result<T, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl From<NotFound> for ApiError {
    fn from(e: NotFound) -> Self {
        ApiError(StatusCode::NOT_FOUND, e.to_string())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let status = if e.is::<NotFound>() {
            StatusCode::NOT_FOUND
        } else {
            match e.downcast_ref() {
                Some(RegisterError::Name(_)) => StatusCode::CONFLICT,
                Some(RegisterError::Relay(_)) => StatusCode::BAD_GATEWAY,
                None => StatusCode::INTERNAL_SERVER_ERROR,
            }
        };
        ApiError(status, format!("{e:#}"))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(e: tokio::task::JoinError) -> Self {
        anyhow::Error::from(e).into()
    }
}

pub(super) fn bad(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

pub(super) fn not_found(message: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, message.into())
}

pub(super) fn forbidden(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn statuses_come_from_the_error_not_its_text() {
        let status = |e: anyhow::Error| ApiError::from(e).0;
        assert_eq!(status(NotFound("chat").into()), StatusCode::NOT_FOUND);
        assert_eq!(status(anyhow::anyhow!("ffmpeg not found")), StatusCode::INTERNAL_SERVER_ERROR);
        let taken = Err::<(), _>(RegisterError::Name("taken".into())).context("registering").unwrap_err();
        assert_eq!(status(taken), StatusCode::CONFLICT);
    }
}
