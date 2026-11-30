//! HTTP adapter for `stock::counts`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::stock::counts as service;
use crate::operations::stock::counts::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/inventory-counts", get(list).post(create))
        .route("/api/inventory-counts/{id}", get(read))
        .route("/api/inventory-counts/{id}/start", post(start))
        .route("/api/inventory-counts/{id}/submit", post(submit))
        .route("/api/inventory-counts/{id}/recount", post(recount))
        .route("/api/inventory-counts/{id}/approve", post(approve))
        .route("/api/inventory-counts/{id}/post", post(post_count))
        .route("/api/inventory-counts/{id}/cancel", post(cancel))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<Filters>,
) -> Result<crate::operations::kernel::Paged<CountSession>, Failure> {
    service::list(&ctx, &pool, filters).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<CountInput>,
) -> Result<Response, Failure> {
    let count = service::create(&ctx, &pool, input).await?;
    let location = format!("/api/inventory-counts/{}", count.id);
    Ok(http::created(serde_json::json!(count), &location))
}

async fn read(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, Failure> {
    service::read(&ctx, &pool, id).await.map(ok)
}

async fn start(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Response, Failure> {
    service::start(&ctx, &pool, id, command(body)?)
        .await
        .map(ok)
}

async fn submit(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<SubmissionInput>,
) -> Result<Response, Failure> {
    service::submit(&ctx, &pool, id, input).await.map(ok)
}

async fn recount(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<SubmissionInput>,
) -> Result<Response, Failure> {
    service::recount(&ctx, &pool, id, input).await.map(ok)
}

async fn approve(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Response, Failure> {
    service::approve(&ctx, &pool, id, command(body)?)
        .await
        .map(ok)
}

async fn post_count(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Response, Failure> {
    service::post_count(&ctx, &pool, id, command(body)?)
        .await
        .map(ok)
}

async fn cancel(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Response, Failure> {
    service::cancel(&ctx, &pool, id, command(body)?)
        .await
        .map(ok)
}

/// Count commands accept an empty body or JSON notes.
fn command(body: axum::body::Bytes) -> Result<CommandInput, Failure> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(CommandInput::default());
    }
    let input: Option<CommandInput> =
        serde_json::from_slice(&body).map_err(|error| Failure::Validation(error.to_string()))?;
    let input = input.unwrap_or_default();
    optional_text(input.notes.clone(), "notes")?;
    Ok(input)
}

fn ok(session: CountSession) -> Response {
    http::resource(StatusCode::OK, serde_json::json!(session))
}
