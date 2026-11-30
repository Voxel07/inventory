//! HTTP adapter for `reports::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::reports::service;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::HashMap;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/reports", get(definitions))
        .route("/api/reports/{name}", get(show))
        .route("/api/reports/{name}/rebuild", post(rebuild))
        .route("/api/reports/{name}/job", get(job))
        .route("/api/reports/{name}/export", get(export))
}

async fn definitions(ctx: Ctx) -> Result<Json<Value>, Failure> {
    service::definitions(&ctx).await.map(axum::Json)
}

async fn show(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, Failure> {
    service::show(&ctx, &pool, name, query)
        .await
        .map(axum::Json)
}

async fn rebuild(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<(StatusCode, Json<Value>), Failure> {
    service::rebuild(&ctx, &pool, name)
        .await
        .map(|job| (axum::http::StatusCode::ACCEPTED, axum::Json(job)))
}

async fn job(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Failure> {
    service::job(&ctx, &pool, name).await.map(axum::Json)
}

async fn export(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, Failure> {
    service::export(&ctx, &pool, name, query)
        .await
        .map(axum::Json)
}
