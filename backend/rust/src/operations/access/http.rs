//! HTTP adapter for `access::sharing`: routes and handlers that only extract, delegate and respond.

use crate::operations::access::sharing as service;
use crate::operations::access::sharing::*;
use crate::operations::contracts::{
    GroupDeletion, GroupInput, Person, Sharing, SharingGroup, SharingInput,
};
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::Page};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/access/people", get(people))
        .route("/api/access/groups", get(groups).post(create_group))
        .route(
            "/api/access/groups/{id}",
            axum::routing::patch(update_group),
        )
        .route(
            "/api/access/groups/{id}/delete",
            axum::routing::post(delete_group),
        )
        .route(
            "/api/access/{kind}/{id}",
            get(get_policy).put(update_policy),
        )
        .route("/api/users", get(accounts))
        .route("/api/users/{id}/history", get(history))
        .route("/api/users/assignable", get(assignable))
        .route("/api/users/{id}", axum::routing::patch(update_account))
}

async fn people(State(pool): State<PgPool>) -> Result<Json<Vec<Person>>, Failure> {
    service::people(&pool).await.map(axum::Json)
}

async fn groups(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Vec<SharingGroup>>, Failure> {
    service::groups(&ctx, &pool).await.map(axum::Json)
}

async fn create_group(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<GroupInput>,
) -> Result<Json<SharingGroup>, Failure> {
    service::create_group(&ctx, &pool, input)
        .await
        .map(axum::Json)
}

async fn update_group(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<GroupInput>,
) -> Result<Json<SharingGroup>, Failure> {
    service::update_group(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}

async fn delete_group(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        GroupDeletion,
    >,
) -> Result<StatusCode, Failure> {
    service::delete_group(&ctx, &pool, id, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn get_policy(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Json<Sharing>, Failure> {
    service::get_policy(&ctx, &pool, (kind, id))
        .await
        .map(axum::Json)
}

async fn update_policy(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        SharingInput,
    >,
) -> Result<Json<Sharing>, Failure> {
    service::update_policy(&ctx, &pool, (kind, id), input)
        .await
        .map(axum::Json)
}

async fn accounts(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<UserQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::accounts(&ctx, &pool, query).await
}

async fn history(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::history(&ctx, &pool, id, page).await
}

async fn assignable(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<UserQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::assignable(&ctx, &pool, query).await
}

async fn update_account(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<UserAccess>,
) -> Result<Json<Value>, Failure> {
    service::update_account(&ctx, &pool, id, input)
        .await
        .map(axum::Json)
}
