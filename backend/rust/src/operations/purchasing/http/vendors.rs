//! HTTP adapter for `purchasing::vendors`.

use crate::operations::contracts::{Vendor, VendorInput};
use crate::operations::kernel::Ctx;
use crate::operations::kernel::{Failure, request_body};
use crate::operations::purchasing::vendors;
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
    routing::{get, put},
};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/vendors", get(vendor_list).post(create_vendor))
        .route(
            "/api/vendors/{id}",
            put(update_vendor).delete(retire_vendor),
        )
}

#[derive(Deserialize)]
struct VendorQuery {
    #[serde(default)]
    search: String,
    status: Option<String>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

async fn vendor_list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<VendorQuery>,
) -> Result<Response, Failure> {
    let page = crate::operations::kernel::Page::new(query.page, query.size);
    let paged = vendors::list(
        &ctx,
        &pool,
        query.search.trim(),
        query.status.as_deref(),
        page,
    )
    .await?;
    Ok(axum::response::IntoResponse::into_response(paged))
}

async fn create_vendor(
    ctx: Ctx,
    State(pool): State<PgPool>,
    body: Result<Json<VendorInput>, JsonRejection>,
) -> Result<(StatusCode, Json<Vendor>), Failure> {
    Ok((
        StatusCode::CREATED,
        Json(vendors::save_vendor(&ctx, &pool, None, request_body(body)?).await?),
    ))
}

async fn update_vendor(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    body: Result<Json<VendorInput>, JsonRejection>,
) -> Result<Json<Vendor>, Failure> {
    Ok(Json(
        vendors::save_vendor(&ctx, &pool, Some(id), request_body(body)?).await?,
    ))
}

async fn retire_vendor(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Failure> {
    ctx.actor
        .require(crate::operations::contracts::Role::WarehouseCrew)?;
    vendors::retire_vendor(&ctx, &pool, id).await?;
    Ok(StatusCode::NO_CONTENT)
}
