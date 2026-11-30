//! HTTP adapter for `lending::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::lending::service;
use crate::operations::lending::service::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/items/{item}/equipment", get(profile).put(update))
        .route("/api/items/{item}/equipment/commitments", post(commit))
        .route(
            "/api/items/{item}/equipment/commitments/{id}/cancel",
            post(cancel),
        )
        .route("/api/equipment-availability", get(availability))
        .route("/api/loans", get(list).post(create))
        .route("/api/loans/{id}/collect", post(collect))
        .route("/api/loans/{id}/return", post(give_back))
        .route("/api/loans/{id}/extend", post(extend))
}

async fn profile(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::profile(&ctx, &pool, id).await.map(axum::Json)
}

async fn update(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<ProfileInput>,
) -> Result<Json<Value>, Failure> {
    service::update(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn commit(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<CommitmentInput>,
) -> Result<Json<Value>, Failure> {
    service::commit(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn cancel(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((id, commitment)): Path<(Uuid, Uuid)>,
    http::Body(input): http::Body<CancelInput>,
) -> Result<Json<Value>, Failure> {
    service::cancel(&ctx, &pool, (id, commitment), input)
        .await
        .map(axum::Json)
}

async fn availability(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<AvailabilityQuery>,
) -> Result<Json<Value>, Failure> {
    service::availability(&ctx, &pool, query)
        .await
        .map(axum::Json)
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<LoanFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, filters).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<LoanInput>,
) -> Result<Json<Value>, Failure> {
    service::create(&ctx, &pool, input).await.map(axum::Json)
}

async fn collect(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Movement>,
) -> Result<Json<Value>, Failure> {
    service::collect(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn give_back(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Movement>,
) -> Result<Json<Value>, Failure> {
    service::give_back(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn extend(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Extension>,
) -> Result<Json<Value>, Failure> {
    service::extend(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}
