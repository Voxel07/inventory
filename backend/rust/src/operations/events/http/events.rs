//! HTTP adapter for `events::records`: routes and handlers that only extract, delegate and respond.

use crate::operations::events::records as service;
use crate::operations::events::records::*;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/events", get(list).post(create))
        .route("/api/events/{id}", get(read).patch(update).delete(remove))
        .route("/api/event-types", get(types))
        .route("/api/factions", get(factions).post(create_faction))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<EventQuery>,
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

async fn remove(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    service::remove(&ctx, &pool, id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn types(State(pool): State<PgPool>) -> Result<Json<Vec<String>>, Failure> {
    service::types(&pool).await.map(axum::Json)
}

async fn factions(
    State(pool): State<PgPool>,
    Query(query): Query<FactionQuery>,
) -> Result<Json<Vec<Value>>, Failure> {
    service::factions(&pool, query).await.map(axum::Json)
}

async fn create_faction(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        FactionInput,
    >,
) -> Result<Json<Value>, Failure> {
    service::create_faction(&ctx, &pool, input)
        .await
        .map(axum::Json)
}
