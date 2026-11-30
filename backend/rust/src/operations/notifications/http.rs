//! HTTP adapter for `notifications::service`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::notifications::service;
use crate::operations::notifications::service::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post, put},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/notifications", get(list))
        .route("/api/notifications/read-all", post(read_all))
        .route("/api/notifications/unread-count", get(unread_count))
        .route("/api/notifications/{id}/read", patch(read))
        .route(
            "/api/notifications/settings",
            get(settings).put(update_settings),
        )
        .route(
            "/api/notifications/settings/webhook-test",
            post(webhook_test),
        )
        .route("/api/notifications/settings/ntfy-test", post(ntfy_test))
        .route("/api/action-inbox", get(inbox))
        .route("/api/action-inbox/reminder", put(remind))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<ListQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, query).await
}

async fn read_all(
    ctx: Ctx,
    State(pool): State<PgPool>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Failure> {
    let before = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<Option<ReadAllInput>>(&body)
            .map_err(|error| Failure::Validation(error.to_string()))?
            .and_then(|input| input.before)
    };
    service::read_all(&ctx, &pool, before).await.map(axum::Json)
}

async fn unread_count(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    service::unread_count(&ctx, &pool).await.map(axum::Json)
}

async fn read(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    service::read(&ctx, &pool, id).await.map(axum::Json)
}

async fn settings(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    service::settings(&ctx, &pool).await.map(axum::Json)
}

async fn update_settings(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<SettingsInput>,
) -> Result<Json<Value>, Failure> {
    service::update_settings(&ctx, &pool, input)
        .await
        .map(axum::Json)
}

async fn webhook_test(ctx: Ctx, State(pool): State<PgPool>) -> Result<StatusCode, Failure> {
    service::webhook_test(&ctx, &pool)
        .await
        .map(|()| StatusCode::NO_CONTENT)
}

async fn ntfy_test(ctx: Ctx, State(pool): State<PgPool>) -> Result<StatusCode, Failure> {
    service::ntfy_test(&ctx, &pool)
        .await
        .map(|()| StatusCode::NO_CONTENT)
}

async fn inbox(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Vec<Value>>, Failure> {
    service::inbox(&ctx, &pool).await.map(axum::Json)
}

async fn remind(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<ReminderInput>,
) -> Result<StatusCode, Failure> {
    service::remind(&ctx, &pool, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
