//! HTTP adapter for `data_exchange::csv_import`: routes and handlers that only extract, delegate and respond.

use crate::operations::data_exchange::csv_import as service;
use crate::operations::data_exchange::csv_import::*;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::http};
use axum::response::IntoResponse;
use axum::{
    Json, Router,
    extract::{Path, State},
    response::Response,
    routing,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/csv-imports", routing::get(recent).post(upload))
        .route("/api/csv-imports/{id}", routing::get(job))
}

async fn recent(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Vec<Value>>, Failure> {
    service::recent(&ctx, &pool).await.map(axum::Json)
}

async fn upload(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<Upload>,
) -> Result<Response, Failure> {
    let job = service::upload(&ctx, &pool, input).await?;
    let location = format!(
        "/api/csv-imports/{}",
        job["id"].as_str().unwrap_or_default()
    );
    let mut response = (axum::http::StatusCode::ACCEPTED, axum::Json(job)).into_response();
    if let Ok(location) = axum::http::HeaderValue::from_str(&location) {
        response
            .headers_mut()
            .insert(axum::http::header::LOCATION, location);
    }
    Ok(response)
}

async fn job(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::job(&ctx, &pool, id).await.map(axum::Json)
}
