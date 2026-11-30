//! HTTP adapter for `storage::locations`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::storage::locations as service;
use crate::operations::storage::locations::*;
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::{get, put},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/storage-locations", get(list).post(create))
        .route("/api/storage-locations/structure", put(structure))
        .route(
            "/api/storage-locations/{id}",
            get(read).patch(update).delete(retire),
        )
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<LocationQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, query).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        LocationInput,
    >,
) -> Result<axum::response::Response, Failure> {
    service::create(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn structure(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        StructureInput,
    >,
) -> Result<Response, Failure> {
    service::structure(&ctx, &pool, input)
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
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        LocationInput,
    >,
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
