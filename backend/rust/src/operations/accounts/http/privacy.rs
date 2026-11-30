//! HTTP adapter for `accounts::privacy`: routes and handlers that only extract, delegate and respond.

use crate::operations::accounts::privacy as service;
use crate::operations::accounts::privacy::*;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/users/{id}/personal-data/export", get(export))
        .route(
            "/api/users/{id}/personal-data/pseudonymize",
            post(pseudonymize),
        )
}

async fn export(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<crate::operations::kernel::Download, Failure> {
    service::export(&ctx, &pool, id).await
}

async fn pseudonymize(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<EraseInput>,
) -> Result<StatusCode, Failure> {
    service::pseudonymize(&ctx, &pool, id, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
