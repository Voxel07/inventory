//! HTTP adapter for `accounts::lifecycle`: routes and handlers that only extract, delegate and respond.

use crate::operations::accounts::lifecycle as service;
use crate::operations::accounts::lifecycle::*;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/users/{id}/lifecycle", get(overview).patch(status))
        .route(
            "/api/users/{id}/lifecycle/transfer",
            axum::routing::post(transfer),
        )
}

async fn overview(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::overview(&ctx, &pool, id).await.map(axum::Json)
}

async fn status(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Status>,
) -> Result<StatusCode, Failure> {
    service::status(&ctx, &pool, id, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn transfer(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(owner): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Transfer>,
) -> Result<Json<Value>, Failure> {
    service::transfer(&ctx, &pool, owner, input)
        .await
        .map(axum::Json)
}
