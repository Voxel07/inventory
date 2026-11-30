//! HTTP adapter for `catalog::item_assets`: routes and handlers that only extract, delegate and respond.

use crate::operations::catalog::item_assets as service;
use crate::operations::catalog::item_assets::*;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::Page, stock::lots::PositionQuery};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/inventory-assets", get(list))
        .route("/api/assets/by-code/{code}", get(by_code))
        .route("/api/items/{id}/assets", get(for_item).post(create))
        .route(
            "/api/items/{id}/assets/{asset}",
            axum::routing::patch(update).delete(retire),
        )
        .route(
            "/api/items/{id}/assets/{asset}/runtime",
            get(asset_runtime).post(log_runtime),
        )
        .route("/api/items/{id}/runtime", get(item_runtime))
        .route(
            "/api/items/{id}/assets/{asset}/relocate",
            axum::routing::post(relocate),
        )
        .route(
            "/api/items/{id}/assets/{asset}/condition",
            axum::routing::post(condition),
        )
        .route("/api/items/{id}/assets/recode", axum::routing::post(recode))
        .route(
            "/api/items/{id}/assets/write-off",
            axum::routing::post(write_off),
        )
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<PositionQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, query).await
}

async fn by_code(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(code): Path<String>,
) -> Result<Response, Failure> {
    service::by_code(&ctx, &pool, code)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn for_item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::for_item(&ctx, &pool, id, page).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Input>,
) -> Result<axum::response::Response, Failure> {
    service::create(&ctx, &pool, item, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn update(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, asset)): Path<(Uuid, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Input>,
) -> Result<axum::response::Response, Failure> {
    service::update(&ctx, &pool, (item, asset), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn retire(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Failure> {
    service::retire(&ctx, &pool, (item, id))
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn asset_runtime(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, asset)): Path<(Uuid, Uuid)>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::asset_runtime(&ctx, &pool, (item, asset), page).await
}

async fn log_runtime(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, asset)): Path<(Uuid, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        RuntimeInput,
    >,
) -> Result<Response, Failure> {
    service::log_runtime(&ctx, &pool, (item, asset), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn item_runtime(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::item_runtime(&ctx, &pool, item, page).await
}

async fn relocate(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, asset)): Path<(Uuid, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Relocation>,
) -> Result<Response, Failure> {
    service::relocate(&ctx, &pool, (item, asset), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn condition(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((item, asset)): Path<(Uuid, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        ConditionChange,
    >,
) -> Result<Response, Failure> {
    service::condition(&ctx, &pool, (item, asset), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn recode(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Recode>,
) -> Result<Response, Failure> {
    service::recode(&ctx, &pool, item, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn write_off(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<AssetIds>,
) -> Result<StatusCode, Failure> {
    service::write_off(&ctx, &pool, item, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
