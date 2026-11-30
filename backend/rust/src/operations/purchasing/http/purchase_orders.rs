//! HTTP adapter for `purchasing::purchase_orders`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::purchasing::purchase_orders as service;
use crate::operations::purchasing::purchase_orders::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Router,
    extract::{Path, Query, State},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/purchase-orders", get(list).post(create))
        .route("/api/purchase-orders/{id}", get(read).put(update))
        .route("/api/purchase-orders/{id}/transitions", post(transition))
        .route("/api/goods-receipts", get(receipts).post(receive))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<OrderFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::list(&ctx, &pool, filters).await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<OrderInput>,
) -> Result<Response, Failure> {
    let view = service::create(&ctx, &pool, input).await?;
    let location = format!(
        "/api/purchase-orders/{}",
        view["id"].as_str().unwrap_or_default()
    );
    Ok(http::created(view, &location))
}

async fn read(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, Failure> {
    service::read(&ctx, &pool, id)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn update(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<OrderInput>,
) -> Result<Response, Failure> {
    service::update(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn transition(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<TransitionInput>,
) -> Result<Response, Failure> {
    service::transition(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn receipts(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(filters): Query<ReceiptFilters>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::receipts(&ctx, &pool, filters).await
}

async fn receive(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<ReceiptInput>,
) -> Result<Response, Failure> {
    let view = service::receive(&ctx, &pool, input).await?;
    let location = format!(
        "/api/goods-receipts/{}",
        view["id"].as_str().unwrap_or_default()
    );
    Ok(http::created(view, &location))
}
