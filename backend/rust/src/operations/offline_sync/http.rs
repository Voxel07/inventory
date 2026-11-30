//! HTTP adapter for `offline_sync::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::offline_sync::service;
use crate::operations::offline_sync::service::*;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    response::Response,
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/sync", post(sync))
        .route("/api/sync/audit", get(audit))
        .route("/api/sync/audit/mine", get(my_audit))
        .route("/api/sync/{id}/context", get(context))
}

async fn sync(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(batch): crate::operations::kernel::http::Body<Batch>,
) -> Result<Response, Failure> {
    service::sync(&ctx, &pool, batch)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn audit(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<AuditQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::audit(&ctx, &pool, query).await
}

async fn my_audit(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<AuditQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::my_audit(&ctx, &pool, query).await
}

async fn context(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::context(&ctx, &pool, id).await.map(axum::Json)
}
