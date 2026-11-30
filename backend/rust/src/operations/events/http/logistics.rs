//! HTTP adapter for `events::logistics`: routes and handlers that only extract, delegate and respond.

use crate::operations::contracts::{
    AttendeeInput, CateringSettings, EventAccount, EventDirectoryEntry, EventPersonInput,
    TimelineInput,
};
use crate::operations::events::logistics as service;
use crate::operations::events::logistics::*;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, put},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/event-people", get(people).post(add_person))
        .route("/api/event-people/accounts", get(accounts))
        .route(
            "/api/event-people/{id}",
            put(update_person).delete(remove_person),
        )
        .route(
            "/api/events/{event}/catering",
            get(catering).put(update_catering),
        )
        .route(
            "/api/events/{event}/attendees",
            get(attendees).post(add_attendee),
        )
        .route(
            "/api/events/{event}/attendees/{id}",
            put(update_attendee).delete(remove_attendee),
        )
        .route(
            "/api/events/{event}/timeline",
            get(timeline).post(add_timeline),
        )
        .route(
            "/api/events/{event}/timeline/{id}",
            put(update_timeline).delete(remove_timeline),
        )
}

async fn people(
    State(pool): State<PgPool>,
    Query(query): Query<PeopleQuery>,
) -> Result<Json<Vec<EventDirectoryEntry>>, Failure> {
    service::people(&pool, query).await.map(axum::Json)
}

async fn add_person(
    ctx: Ctx,
    State(pool): State<PgPool>,
    body: Result<Json<EventPersonInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::add_person(
        &ctx,
        &pool,
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn accounts(
    ctx: Ctx,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<EventAccount>>, Failure> {
    service::accounts(&ctx, &pool).await.map(axum::Json)
}

async fn update_person(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: Result<Json<EventPersonInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::update_person(
        &ctx,
        &pool,
        id,
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn remove_person(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    service::remove_person(&ctx, &pool, id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn catering(
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::catering(&pool, event).await.map(axum::Json)
}

async fn update_catering(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
    body: Result<Json<CateringSettings>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::update_catering(
        &ctx,
        &pool,
        event,
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn attendees(
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::attendees(&pool, event).await.map(axum::Json)
}

async fn add_attendee(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
    body: Result<Json<AttendeeInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::add_attendee(
        &ctx,
        &pool,
        event,
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn update_attendee(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((event, id)): Path<(Uuid, Uuid)>,
    body: Result<Json<AttendeeInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::update_attendee(
        &ctx,
        &pool,
        (event, id),
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn remove_attendee(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((event, id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Failure> {
    service::remove_attendee(&ctx, &pool, (event, id))
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn timeline(
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::timeline(&pool, event).await.map(axum::Json)
}

async fn add_timeline(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(event): Path<Uuid>,
    body: Result<Json<TimelineInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::add_timeline(
        &ctx,
        &pool,
        event,
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn update_timeline(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((event, id)): Path<(Uuid, Uuid)>,
    body: Result<Json<TimelineInput>, JsonRejection>,
) -> Result<Json<Value>, Failure> {
    service::update_timeline(
        &ctx,
        &pool,
        (event, id),
        body.map(|axum::Json(value)| value)
            .map_err(crate::operations::kernel::Failure::from),
    )
    .await
    .map(axum::Json)
}

async fn remove_timeline(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((event, id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Failure> {
    service::remove_timeline(&ctx, &pool, (event, id))
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
