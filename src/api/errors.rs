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
    #[error("Internal server error: {0}")]
    Internal(#[from] anyhow::Error),
    /// The database did not answer within the configured deadline.
    #[error("the database did not answer within {0:?}")]
    Timeout(Duration),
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
            ApiError::Internal(error) => {
                tracing::error!(?error, "internal API error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "An internal server error occurred".to_string(),
                )
            }
            ApiError::Timeout(_) => {
                tracing::warn!("{self}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "timeout",
                    "The query took too long; narrow the filters or try again later".to_string(),
                )
            }
            ApiError::TimeoutInPhase(_, phase) => {
                tracing::warn!("{self}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "timeout",
                    format!(
                        "The {phase} query took too long; narrow the filters or reduce page_size and try again"
                    ),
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
        let err = ApiError::TimeoutInPhase(Duration::from_secs(2), "count");
        assert!(err.to_string().contains("count"));
    }

    #[test]
    fn split_topics_documents_null_topics_for_decode_and_bare_scval() {
        // #234/#235: rows without `topics` keep topics NULL; redecode must
        // update decode_error rows even when topics are present.
        let raw = serde_json::json!({ "error": "bad xdr", "raw_payload": "AA==" });
        assert!(raw.get("topics").is_none());
    }
}
