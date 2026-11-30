//! The HTTP adapter kernel: request extraction, response rendering and the error response contract.

use axum::{
    Json,
    extract::{FromRequestParts, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{Ctx, Download, Failure, Paged, RawPage, output::redact};

impl<S: Send + Sync> FromRequestParts<S> for Ctx {
    type Rejection = Failure;

    /// The caller that authentication attached to the request.
    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Failure> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(Failure::Unauthorized("Sign in to inventory"))
    }
}

/// JSON request body whose decoding errors use the API's validation response (400).
pub(crate) struct Body<T>(pub(crate) T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> axum::extract::FromRequest<S> for Body<T> {
    type Rejection = Failure;

    async fn from_request(request: axum::extract::Request, state: &S) -> Result<Self, Failure> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(Failure::from)
    }
}

pub(crate) fn request_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    body.map(|Json(value)| value).map_err(Failure::from)
}

/// The key/value pairs of a raw query string, keeping repeated keys; `None` when it does not decode.
pub(crate) fn query_pairs(raw: Option<String>) -> Option<Vec<(String, String)>> {
    let url = reqwest::Url::parse(&format!(
        "http://inventory.invalid/?{}",
        raw.unwrap_or_default()
    ))
    .ok()?;
    Some(
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect(),
    )
}

/// Projections mark private rows with an internal `_private` flag; it sets the private-response header
/// and never reaches the client.
pub(crate) fn resource(status: StatusCode, payload: Value) -> Response {
    let (payload, private) = redact(payload);
    let mut response = (status, Json(payload)).into_response();
    if private {
        response
            .headers_mut()
            .insert("x-private-inventory", HeaderValue::from_static("true"));
    }
    response
}

/// A 201 response for a created resource, with its location.
pub(crate) fn created(payload: Value, location: &str) -> Response {
    let mut response = resource(StatusCode::CREATED, payload);
    if let Ok(location) = HeaderValue::from_str(location) {
        response
            .headers_mut()
            .insert(axum::http::header::LOCATION, location);
    }
    response
}

impl<T: serde::Serialize> IntoResponse for Paged<T> {
    fn into_response(self) -> Response {
        let page = self.into_values();
        let (more, private) = (page.more, page.private);
        let mut response = resource(StatusCode::OK, Value::Array(page.rows));
        if private {
            response
                .headers_mut()
                .insert("x-private-inventory", HeaderValue::from_static("true"));
        }
        response.headers_mut().insert(
            "x-has-more",
            HeaderValue::from_static(if more { "true" } else { "false" }),
        );
        response
    }
}

impl IntoResponse for RawPage {
    fn into_response(self) -> Response {
        let mut response = (
            [(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            self.json,
        )
            .into_response();
        if self.private {
            response
                .headers_mut()
                .insert("x-private-inventory", HeaderValue::from_static("true"));
        }
        response.headers_mut().insert(
            "x-has-more",
            HeaderValue::from_static(if self.more { "true" } else { "false" }),
        );
        response
    }
}

impl IntoResponse for Download {
    fn into_response(self) -> Response {
        (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    self.content_type.to_owned(),
                ),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", self.name),
                ),
            ],
            self.body,
        )
            .into_response()
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message, details) = match self {
            Self::Validation(message) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"Validation failed","details":message})),
                )
                    .into_response();
            }
            Self::Batch { index, cause } => {
                let (status, message) = cause.response_parts();
                (status, message, json!({"index":index}))
            }
            other => {
                let (status, message) = other.response_parts();
                (status, message, Value::Null)
            }
        };
        let problem = json!({"type":"about:blank","title":status.canonical_reason().unwrap_or("Request failed"),
            "status":status.as_u16(),"detail":message,"error":message,"details":details});
        let mut response = (status, Json(problem)).into_response();
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

impl From<JsonRejection> for Failure {
    fn from(error: JsonRejection) -> Self {
        Self::Validation(error.body_text())
    }
}

impl Failure {
    /// The HTTP status and client message of this failure.
    pub(crate) fn response_parts(self) -> (StatusCode, String) {
        match self {
            Self::Unauthorized(message) => (StatusCode::UNAUTHORIZED, message.into()),
            Self::Unavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message.into()),
            Self::Invalid(message) | Self::Validation(message) => {
                (StatusCode::BAD_REQUEST, message)
            }
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, message.into()),
            Self::NotFound => (StatusCode::NOT_FOUND, "Resource not found".into()),
            Self::Conflict(message) => (StatusCode::CONFLICT, message.into()),
            Self::ConflictText(message) => (StatusCode::CONFLICT, message),
            Self::TooLarge(message) => (StatusCode::PAYLOAD_TOO_LARGE, message.into()),
            Self::UnsupportedMediaType(message) => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, message.into())
            }
            Self::TooMany(message) => (StatusCode::TOO_MANY_REQUESTS, message.into()),
            Self::BadGateway(message) => (StatusCode::BAD_GATEWAY, message),
            Self::Database(error) => {
                tracing::error!(%error, "Database operation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Database operation failed".into(),
                )
            }
            Self::Batch { cause, .. } => cause.response_parts(),
        }
    }
}
