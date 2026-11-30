//! HTTP adapter for `catalog::assemblies`: routes and handlers that only extract, delegate and respond.

use crate::operations::catalog::assemblies as service;
use crate::operations::catalog::assemblies::*;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/assemblies", get(list).post(create))
        .route(
            "/api/assemblies/{id}",
            get(read).patch(update).delete(retire),
        )
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<AssemblyQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, query).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Input>,
) -> Result<axum::response::Response, Failure> {
    service::create(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn read(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, Failure> {
    service::read(&ctx, &pool, id)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn update(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Input>,
) -> Result<axum::response::Response, Failure> {
    service::update(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn retire(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    service::retire(&ctx, &pool, id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
