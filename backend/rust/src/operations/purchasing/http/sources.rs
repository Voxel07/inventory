//! HTTP adapter for `purchasing::sources`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::purchasing::sources as service;
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/vendors/sources", get(sources))
        .route("/api/vendors/sources/scan", post(scan))
}

async fn sources(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    service::sources(&ctx, &pool).await.map(axum::Json)
}

async fn scan(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    service::scan(&ctx, &pool).await.map(axum::Json)
}
