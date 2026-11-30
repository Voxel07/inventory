//! HTTP adapter for `orders::item_requests`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::orders::item_requests as service;
use crate::operations::orders::item_requests::*;
use crate::operations::{kernel::Failure, kernel::http::Body};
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
        .route("/api/procurement/item-requests", get(queue))
        .route("/api/procurement/item-requests/{id}/item", post(link))
        .route("/api/procurement/item-requests/{id}/decline", post(decline))
}

async fn queue(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<Queue>,
) -> Result<Response, Failure> {
    service::queue(&ctx, &pool, query)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn link(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Body(input): Body<Link>,
) -> Result<axum::response::Response, Failure> {
    service::link(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn decline(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Body(input): Body<Decline>,
) -> Result<axum::response::Response, Failure> {
    service::decline(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
