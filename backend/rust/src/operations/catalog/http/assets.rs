//! HTTP adapter for `catalog::assets` (serialized items) and the code lookup.

use crate::operations::catalog::assets;
use crate::operations::contracts::{
    AddAsset, AssetChange, SerializedInput, SerializedItem, SerializedPage,
};
use crate::operations::kernel::Ctx;
use crate::operations::kernel::{CatalogQuery, Failure, request_body};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route(
            "/api/serialized-items",
            get(serialized_list).post(create_serialized),
        )
        .route("/api/serialized-items/{id}", get(serialized_item))
        .route("/api/serialized-items/{id}/assets", post(add_asset))
        .route(
            "/api/serialized-items/{id}/assets/{asset}/{operation}",
            post(change_asset),
        )
}

async fn serialized_item(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<SerializedItem>, Failure> {
    Ok(Json(assets::get(&ctx, &pool, id).await?))
}

async fn serialized_list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<SerializedPage>, Failure> {
    Ok(Json(
        assets::list(&ctx, &pool, query.validate()?, query.page, query.size).await?,
    ))
}
async fn create_serialized(
    ctx: Ctx,
    State(pool): State<PgPool>,
    body: Result<Json<SerializedInput>, JsonRejection>,
) -> Result<(StatusCode, Json<SerializedItem>), Failure> {
    Ok((
        StatusCode::CREATED,
        Json(assets::create(&ctx, &pool, request_body(body)?).await?),
    ))
}
async fn add_asset(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: Result<Json<AddAsset>, JsonRejection>,
) -> Result<(StatusCode, Json<SerializedItem>), Failure> {
    Ok((
        StatusCode::CREATED,
        Json(assets::add(&ctx, &pool, id, request_body(body)?).await?),
    ))
}
async fn change_asset(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((id, asset, operation)): Path<(Uuid, Uuid, String)>,
    body: Result<Json<AssetChange>, JsonRejection>,
) -> Result<Json<SerializedItem>, Failure> {
    Ok(Json(
        assets::change(&ctx, &pool, id, asset, &operation, request_body(body)?).await?,
    ))
}
