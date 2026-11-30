//! HTTP adapter for `stock::levels` (item positions, detail and adjustments) and `stock::transfers`.

use crate::operations::contracts::{
    Adjustment, AdjustmentInput, ItemDetail, ReceiptInput, StockCommand, StockPosition, Transfer,
    TransferInput,
};
use crate::operations::kernel::Ctx;
use crate::operations::kernel::{Failure, request_body, validated_text};
use crate::operations::stock::{levels, transfers};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/items/{id}/positions", get(positions))
        .route("/api/items/{id}/detail", get(detail))
        .route("/api/items/{id}/adjustments", get(history).post(adjust))
        .route("/api/transfers", get(transfer_list).post(create_transfer))
        .route("/api/transfers/{id}", get(transfer))
        .route("/api/transfers/{id}/dispatch", post(dispatch_transfer))
        .route("/api/transfers/{id}/receive", post(receive_transfer))
        .route("/api/transfers/{id}/cancel", post(cancel_transfer))
}

async fn history(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<Adjustment>>, Failure> {
    Ok(Json(levels::history(&ctx, &pool, id).await?))
}

async fn adjust(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    payload: Result<Json<AdjustmentInput>, JsonRejection>,
) -> Result<Json<Adjustment>, Failure> {
    Ok(Json(
        levels::adjust(
            &ctx,
            &pool,
            id,
            validate_adjustment(request_body(payload)?)?,
        )
        .await?,
    ))
}

fn validate_adjustment(mut input: AdjustmentInput) -> Result<AdjustmentInput, Failure> {
    input.reason = validated_text(&input.reason, 255, "Reason")?;
    if input.quantity == 0 {
        return Err(Failure::Invalid("Quantity must be nonzero".into()));
    }
    Ok(input)
}

async fn positions(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<StockPosition>>, Failure> {
    Ok(Json(levels::positions(&ctx, &pool, id).await?))
}

async fn detail(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<ItemDetail>, Failure> {
    Ok(Json(levels::detail(&ctx, &pool, id).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferQuery {
    #[serde(default)]
    search: String,
    status: Option<String>,
    location_id: Option<Uuid>,
    item_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

async fn transfer_list(
    State(pool): State<PgPool>,
    Query(query): Query<TransferQuery>,
) -> Result<Response, Failure> {
    let page = crate::operations::kernel::Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let filters = transfers::ListFilters {
        search: &query.search,
        status: query.status.as_deref(),
        location: query.location_id,
        item: query.item_id,
    };
    let rows = transfers::list(&pool, filters, limit, offset).await?;
    Ok(axum::response::IntoResponse::into_response(
        page.paged(rows.into_iter().map(|row| json!(row)).collect()),
    ))
}

async fn transfer(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Transfer>, Failure> {
    Ok(Json(transfers::get(&pool, id).await?))
}

async fn create_transfer(
    ctx: Ctx,
    State(pool): State<PgPool>,
    payload: Result<Json<TransferInput>, JsonRejection>,
) -> Result<(StatusCode, Json<Transfer>), Failure> {
    Ok((
        StatusCode::CREATED,
        Json(transfers::create(&ctx, &pool, request_body(payload)?).await?),
    ))
}

async fn dispatch_transfer(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    payload: Result<Json<StockCommand>, JsonRejection>,
) -> Result<Json<Transfer>, Failure> {
    Ok(Json(
        transfers::dispatch(&ctx, &pool, id, request_body(payload)?).await?,
    ))
}

async fn receive_transfer(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    payload: Result<Json<ReceiptInput>, JsonRejection>,
) -> Result<Json<Transfer>, Failure> {
    Ok(Json(
        transfers::receive(&ctx, &pool, id, request_body(payload)?).await?,
    ))
}

async fn cancel_transfer(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    payload: Result<Json<StockCommand>, JsonRejection>,
) -> Result<Json<Transfer>, Failure> {
    Ok(Json(
        transfers::cancel(&ctx, &pool, id, request_body(payload)?).await?,
    ))
}
