//! HTTP adapter for `catalog::items`: routes and handlers that only extract, delegate and respond.

use crate::operations::catalog::items as service;
use crate::operations::catalog::items::*;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::http;
use crate::operations::{kernel::Failure, kernel::Page};
use axum::{
    Json, Router,
    extract::{Path, Query, RawQuery, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/items", get(items).post(create_item))
        .route("/api/items/batch", axum::routing::post(save_items))
        .route(
            "/api/items/{id}",
            get(item).patch(update_item).delete(retire_item),
        )
        .route("/api/items/by-sku/{sku}", get(item_by_sku))
        .route("/api/items/{id}/stock-history", get(history))
        .route("/api/item-categories", get(categories))
        .route("/api/item-names", get(names))
        .route("/api/inventory-summary", get(summary))
}

async fn items(
    ctx: Ctx,
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
) -> Result<crate::operations::kernel::RawPage, Failure> {
    let invalid = || Failure::Invalid("Invalid catalog filter".into());
    let mut query = CatalogQuery::default();
    let mut page = Page::new(0, 100);
    for (key, value) in http::query_pairs(raw).ok_or_else(invalid)? {
        match key.as_str() {
            "page" => page.page = value.parse().map_err(|_| invalid())?,
            "size" => page.size = value.parse().map_err(|_| invalid())?,
            "search" => query.search = value,
            "category" => query.category = value,
            "eventType" => query.event = Some(value),
            "includeUntagged" => query.include_untagged = value.parse().map_err(|_| invalid())?,
            "mine" => query.mine = value.parse().map_err(|_| invalid())?,
            "maintenanceAttention" => query.attention = value.parse().map_err(|_| invalid())?,
            "sort" => query.sort = value,
            "id" => query.ids.push(value.parse().map_err(|_| invalid())?),
            "locationId" => query.locations.push(value.parse().map_err(|_| invalid())?),
            _ => {}
        }
    }
    service::items_json(&ctx, &pool, query, page).await
}

async fn create_item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<ItemInput>,
) -> Result<Response, Failure> {
    service::create_item(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn save_items(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(batch): crate::operations::kernel::http::Body<Batch>,
) -> Result<Response, Failure> {
    service::save_items(&ctx, &pool, batch)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, Failure> {
    service::item(&ctx, &pool, id)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn update_item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<ItemInput>,
) -> Result<Response, Failure> {
    service::update_item(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn retire_item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    service::retire_item(&ctx, &pool, id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}

async fn item_by_sku(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(sku): Path<String>,
) -> Result<Response, Failure> {
    service::item_by_sku(&ctx, &pool, sku)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn history(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::history(&ctx, &pool, id, page).await
}

async fn categories(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Vec<String>>, Failure> {
    service::categories(&ctx, &pool).await.map(axum::Json)
}

async fn names(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<NameQuery>,
) -> Result<Json<Vec<String>>, Failure> {
    service::names(&ctx, &pool, query).await.map(axum::Json)
}

async fn summary(ctx: Ctx, State(pool): State<PgPool>) -> Result<Response, Failure> {
    service::summary(&ctx, &pool)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
