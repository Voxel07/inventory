//! HTTP adapter for `media::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::media::service;
use crate::operations::media::service::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::Json;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route(
            "/api/media",
            post(upload).layer(DefaultBodyLimit::max(max_upload_bytes() + 64 * 1024)),
        )
        .route("/api/media/{*key}", get(download).delete(delete_staged))
        .route(
            "/api/vendor-documents",
            get(documents).post(attach_document),
        )
}

async fn upload(
    ctx: Ctx,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Failure> {
    let part =
        file_part(&headers, &body).ok_or_else(|| Failure::Invalid("A file is required".into()))?;
    service::upload(&ctx, &pool, part).await.map(Json)
}

async fn download(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(key): Path<String>,
) -> Result<Response, Failure> {
    let file = service::download(&ctx, &pool, key).await?;
    let mut response = (StatusCode::OK, file.content).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(file.content_type),
    );
    if !file.inline {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Authorization"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

async fn delete_staged(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(key): Path<String>,
) -> Result<StatusCode, Failure> {
    service::delete_staged(&ctx, &pool, key)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn documents(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<DocumentFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::documents(&ctx, &pool, filters).await
}

async fn attach_document(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<DocumentInput>,
) -> Result<Response, Failure> {
    let view = service::attach_document(&ctx, &pool, input).await?;
    let mut response = (StatusCode::CREATED, Json(view.clone())).into_response();
    if let Some(id) = view["id"].as_str()
        && let Ok(location) = HeaderValue::from_str(&format!("/api/vendor-documents/{id}"))
    {
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(response)
}

/// The `file` part of a multipart/form-data body.
fn file_part(headers: &HeaderMap, body: &[u8]) -> Option<service::Part> {
    let kind = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !kind.to_ascii_lowercase().starts_with("multipart/form-data") {
        return None;
    }
    let boundary = kind.split(';').find_map(|piece| {
        let (name, value) = piece.trim().split_once('=')?;
        name.eq_ignore_ascii_case("boundary")
            .then(|| value.trim_matches('"').to_string())
    })?;
    let delimiter = format!("--{boundary}");
    let delimiter = delimiter.as_bytes();
    let find = |haystack: &[u8], needle: &[u8], from: usize| {
        haystack
            .get(from..)?
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|at| at + from)
    };
    let mut cursor = find(body, delimiter, 0)? + delimiter.len();
    loop {
        if body.get(cursor..cursor + 2) == Some(b"--") {
            return None;
        }
        cursor += 2; // CRLF after the delimiter
        let headers_end = find(body, b"\r\n\r\n", cursor)?;
        let head = String::from_utf8_lossy(&body[cursor..headers_end]).to_string();
        let start = headers_end + 4;
        let next = find(body, delimiter, start)?;
        let end = next.checked_sub(2)?; // CRLF before the delimiter
        let disposition = head
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("content-disposition"))
            .unwrap_or_default();
        let field = |name: &str| {
            disposition.split(';').find_map(|piece| {
                let (key, value) = piece.trim().split_once('=')?;
                (key.trim() == name).then(|| value.trim().trim_matches('"').to_string())
            })
        };
        if field("name").as_deref() == Some("file") {
            return Some(service::Part {
                filename: field("filename"),
                content: body[start..end].to_vec(),
            });
        }
        cursor = next + delimiter.len();
    }
}
