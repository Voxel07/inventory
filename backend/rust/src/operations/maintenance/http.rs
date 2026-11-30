//! HTTP adapter for `maintenance::schedules`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::maintenance::schedules as service;
use crate::operations::maintenance::schedules::*;
use crate::operations::{kernel::Failure, kernel::http};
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
        .route(
            "/api/maintenance-schedules",
            get(schedules).post(create_schedule),
        )
        .route(
            "/api/maintenance-schedules/{id}",
            axum::routing::put(update_schedule).delete(retire_schedule),
        )
        .route("/api/maintenance", get(records).post(record))
        .route("/api/category-maintenance", get(policies).put(save_policy))
}

async fn schedules(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<ScheduleFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::schedules(&ctx, &pool, filters).await
}

async fn create_schedule(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<ScheduleInput>,
) -> Result<Response, Failure> {
    let schedule = service::create_schedule(&ctx, &pool, input).await?;
    let location = format!(
        "/api/maintenance-schedules/{}",
        schedule["id"].as_str().unwrap_or_default()
    );
    Ok(crate::operations::kernel::http::created(
        schedule, &location,
    ))
}

async fn update_schedule(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<ScheduleInput>,
) -> Result<Response, Failure> {
    service::update_schedule(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn retire_schedule(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    service::retire_schedule(&ctx, &pool, id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn records(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<RecordFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::records(&ctx, &pool, filters).await
}

async fn record(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<RecordInput>,
) -> Result<Response, Failure> {
    service::record(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn policies(State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    service::policies(&pool).await.map(axum::Json)
}

async fn save_policy(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<Policy>,
) -> Result<Json<Value>, Failure> {
    service::save_policy(&ctx, &pool, input)
        .await
        .map(axum::Json)
}
