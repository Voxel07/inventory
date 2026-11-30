//! HTTP adapter for `stock::repairs`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::stock::repairs as service;
use crate::operations::stock::repairs::*;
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
        .route("/api/repairs", get(list).post(create))
        .route("/api/repairs/{id}/transitions", post(transition))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<Filters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, filters).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Body(input): Body<Create>,
) -> Result<Response, Failure> {
    service::create(&ctx, &pool, input).await.map(|value| {
        crate::operations::kernel::http::resource(axum::http::StatusCode::CREATED, value)
    })
}

async fn transition(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Body(input): Body<Transition>,
) -> Result<Response, Failure> {
    service::transition(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
