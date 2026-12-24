use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("Internal server error: {0}")]
    Internal(#[from] anyhow::Error),
    /// The deadline expired while running a named sub-query (#237). `phase`
    /// tells clients which part to narrow: `count` or `page`.
    #[error("the {1} query did not answer within {0:?}")]
    TimeoutInPhase(Duration, &'static str),
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
    code: &'static str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match &self {
            ApiError::BadRequest(message) => {
                (StatusCode::BAD_REQUEST, "bad_request", message.clone())
            }
            ApiError::NotFound(message) => (StatusCode::NOT_FOUND, "not_found", message.clone()),
            ApiError::Internal(error) => {
                tracing::error!(?error, "internal API error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "An internal server error occurred".to_string(),
                )
            }
            ApiError::TimeoutInPhase(_, phase) => {
                tracing::warn!("{self}");
                let message = match *phase {
                    "count" => "The count query took too long; narrow the filters or reduce the matching dataset",
                    "page" => "The page query took too long; reduce the page size or narrow the filters",
                    _ => "The events query took too long; narrow the filters and try again",
                };
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "timeout",
                    message.to_string(),
                )
            }
        };

        (
            status,
            Json(ErrorResponse {
                error: message,
                code,
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_timeout_names_the_sub_query() {
        let count = ApiError::TimeoutInPhase(Duration::from_secs(2), "count");
        assert_eq!(
            count.to_string(),
            "the count query did not answer within 2s"
        );
        let page = ApiError::TimeoutInPhase(Duration::from_secs(2), "page");
        assert_eq!(page.to_string(), "the page query did not answer within 2s");
    }
}
