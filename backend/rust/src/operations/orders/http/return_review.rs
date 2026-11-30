//! HTTP adapter for `orders::return_review`: routes and handlers that only extract, delegate and respond.

use crate::operations::contracts::{ReturnDecision, ReturnReportInput};
use crate::operations::kernel::Ctx;
use crate::operations::orders::return_review as service;
use crate::operations::orders::return_review::*;
use crate::operations::{kernel::Failure, kernel::http::Body};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/returns", get(list).post(report))
        .route("/api/returns/{id}/acknowledge", post(acknowledge))
        .route("/api/returns/{id}/reject", post(reject))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<Filters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, filters).await
}

async fn report(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Body(input): Body<ReturnReportInput>,
) -> Result<Response, Failure> {
    service::report(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn acknowledge(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: Result<Option<Json<ReturnDecision>>, JsonRejection>,
) -> Result<axum::response::Response, Failure> {
    service::acknowledge(
        &ctx,
        &pool,
        id,
        body.map(|body| body.map(|Json(input)| input))
            .map_err(Failure::from),
    )
    .await
    .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn reject(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: Result<Option<Json<ReturnDecision>>, JsonRejection>,
) -> Result<axum::response::Response, Failure> {
    service::reject(
        &ctx,
        &pool,
        id,
        body.map(|body| body.map(|Json(input)| input))
            .map_err(Failure::from),
    )
    .await
    .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
