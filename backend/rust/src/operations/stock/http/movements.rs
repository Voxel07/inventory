//! HTTP adapter for `stock::movements`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::stock::movements as service;
use crate::operations::stock::movements::*;
use axum::{
    Router,
    extract::{Path, Query, State},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/transactions", get(list).post(create))
        .route("/api/transactions/batch", post(batch))
        .route("/api/transactions/{id}/reversal", post(reverse))
        .route("/api/transactions/{id}/restock", post(restock))
        .route("/api/transactions/restockable", get(restockable))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<Filters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, query).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Input>,
) -> Result<Response, Failure> {
    service::create(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn batch(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(inputs): crate::operations::kernel::http::Body<
        Vec<Input>,
    >,
) -> Result<Response, Failure> {
    service::batch(&ctx, &pool, inputs)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn reverse(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(original): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Reversal>,
) -> Result<Response, Failure> {
    service::reverse(&ctx, &pool, original, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn restock(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(checkout): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        RestockInput,
    >,
) -> Result<Response, Failure> {
    service::restock(&ctx, &pool, checkout, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn restockable(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<RestockableQuery>,
) -> Result<Response, Failure> {
    service::restockable(&ctx, &pool, query)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
