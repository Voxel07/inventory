//! HTTP adapter for `members::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::members::service;
use crate::operations::members::service::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/member/custody", get(custody))
        .route("/api/member/storage", get(storage))
        .route("/api/member/assignments/{id}", put(assign))
        .route("/api/member/requests", get(requests).post(request))
        .route("/api/member/requests/{id}", post(decide))
        .route("/api/member/returns", post(submit_return))
}

async fn custody(
    ctx: Ctx,
    State(pool): State<PgPool>,
) -> Result<axum::response::Response, Failure> {
    service::custody(&ctx, &pool)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn storage(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Vec<Value>>, Failure> {
    service::storage(&ctx, &pool).await.map(axum::Json)
}

async fn assign(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Assignment>,
) -> Result<StatusCode, Failure> {
    service::assign(&ctx, &pool, id, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn requests(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(page): Query<crate::operations::kernel::Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::requests(&ctx, &pool, page).await
}

async fn request(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<RequestInput>,
) -> Result<Json<Value>, Failure> {
    service::request(&ctx, &pool, input).await.map(axum::Json)
}

async fn decide(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Decision>,
) -> Result<Json<Value>, Failure> {
    service::decide(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn submit_return(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<ReturnInput>,
) -> Result<Json<Value>, Failure> {
    service::submit_return(&ctx, &pool, input)
        .await
        .map(axum::Json)
}
