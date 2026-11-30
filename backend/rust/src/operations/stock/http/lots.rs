//! HTTP adapter for `stock::lots`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::{Page, http};
use crate::operations::stock::lots as service;
use crate::operations::stock::lots::*;
use axum::{
    Router,
    extract::{Path, Query, RawQuery, State},
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/inventory-positions", get(positions))
        .route("/api/inventory-lots", get(lots))
        .route("/api/inventory-lots/{id}", axum::routing::put(update_lot))
}

async fn positions(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<PositionQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::positions(&ctx, &pool, query).await
}

async fn lots(
    ctx: Ctx,
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let mut page = Page::new(0, 100);
    let mut ids = Vec::<Uuid>::new();
    let mut location = None::<Uuid>;
    let mut search = String::new();
    let mut status = None::<String>;
    let invalid = || Failure::Invalid("Invalid lot filter".into());
    for (key, value) in http::query_pairs(raw).ok_or_else(invalid)? {
        match key.as_str() {
            "page" => page.page = value.parse().map_err(|_| invalid())?,
            "size" => page.size = value.parse().map_err(|_| invalid())?,
            "itemId" => ids.push(value.parse().map_err(|_| invalid())?),
            "locationId" => location = Some(value.parse().map_err(|_| invalid())?),
            "search" => search = value,
            "status" => status = Some(value),
            _ => {}
        }
    }
    service::lots(
        &ctx,
        &pool,
        LotFilter {
            page,
            ids,
            location,
            search,
            status,
        },
    )
    .await
}

async fn update_lot(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(lot): Path<Uuid>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<LotInput>,
) -> Result<Response, Failure> {
    service::update_lot(&ctx, &pool, lot, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
