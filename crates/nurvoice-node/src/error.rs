//! Every non-2xx answer is an [`ErrorBody`] with the status its
//! [`ErrorCode`] implies, plus `Retry-After` when the error carries one.

use axum::Json;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::endpoints::RETRY_AFTER;

/// An [`ApiError`] as an axum response.
#[derive(Debug, Clone)]
pub struct Failure(pub ApiError);

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self(ApiError::new(code, message))
    }
}

impl From<ApiError> for Failure {
    fn from(e: ApiError) -> Self {
        Self(e)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry = self.0.retry_after_s;
        let mut resp = (status, Json(self.0.into_body())).into_response();
        if let Some(s) = retry {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

pub(crate) fn bad_request(msg: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::BadRequest, msg)
}

pub(crate) fn not_found(what: &str) -> Failure {
    Failure::new(ErrorCode::NotFound, format!("{what} not found"))
}
