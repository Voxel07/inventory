//! HTTP adapter for `orders::management`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Page;
use crate::operations::orders::management as service;
use crate::operations::orders::management::*;
use crate::operations::{kernel::Failure, kernel::http, orders::fulfilment};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{
    Router,
    extract::{Path, RawQuery, State},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/orders/{kind}", get(list).post(create))
        .route("/api/orders/faction/previous", get(previous))
        .route("/api/orders/{kind}/{id}", get(read).patch(update))
        .route(
            "/api/orders/{kind}/{id}/transitions/{status}",
            post(transition),
        )
        .route("/api/orders/{kind}/{id}/prepare", post(prepare))
        .route("/api/orders/{kind}/{id}/return", post(reconcile))
        .route("/api/orders/faction/{id}/return-all", post(return_all))
        .route("/api/orders/{kind}/{id}/restock", post(restock))
        .route("/api/order-copies", post(copy))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(order_kind): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    kind(&order_kind)?;
    let mut page = Page::new(0, 100);
    let mut search = String::new();
    let mut status = Vec::<String>::new();
    let (mut event_id, mut event_type, mut faction, mut code) =
        (None::<Uuid>, None::<String>, None::<String>, None::<String>);
    let invalid = || Failure::Invalid("Invalid order filter".into());
    for (key, value) in http::query_pairs(raw).ok_or_else(invalid)? {
        match key.as_str() {
            "page" => page.page = value.parse().map_err(|_| invalid())?,
            "size" => page.size = value.parse().map_err(|_| invalid())?,
            "search" => search = value,
            "status" => status.push(value),
            "eventId" => event_id = Some(value.parse().map_err(|_| invalid())?),
            "eventType" => event_type = Some(value),
            "faction" => faction = Some(value),
            "orderCode" => code = Some(value),
            _ => {}
        }
    }
    service::list(
        &ctx,
        &pool,
        order_kind,
        OrderFilter {
            page,
            search,
            status,
            event_id,
            event_type,
            faction,
            code,
        },
    )
    .await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(order_kind): Path<String>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Draft>,
) -> Result<Response, Failure> {
    service::create(&ctx, &pool, order_kind, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn previous(
    ctx: Ctx,
    State(pool): State<PgPool>,
    axum::extract::Query(query): axum::extract::Query<Prior>,
) -> Result<Response, Failure> {
    Ok(match service::previous(&ctx, &pool, query).await? {
        Some(order) => http::resource(StatusCode::OK, order),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

async fn read(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id)): Path<(String, Uuid)>,
) -> Result<Response, Failure> {
    service::read(&ctx, &pool, (order_kind, id))
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn update(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id)): Path<(String, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Draft>,
) -> Result<Response, Failure> {
    service::update(&ctx, &pool, (order_kind, id), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn transition(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id, status)): Path<(String, Uuid, String)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<Transition>,
) -> Result<Response, Failure> {
    // Unknown transitions are unknown routes.
    if !crate::operations::orders::fulfilment::known_status(&status) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    service::transition(&ctx, &pool, (order_kind, id, status), input)
        .await
        .map(|order| http::resource(StatusCode::OK, order))
}

async fn prepare(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id)): Path<(String, Uuid)>,
    http::Body(input): http::Body<fulfilment::Preparation>,
) -> Result<Response, Failure> {
    service::prepare(&ctx, &pool, (order_kind, id), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn reconcile(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id)): Path<(String, Uuid)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<
        Reconciliation,
    >,
) -> Result<Response, Failure> {
    service::reconcile(&ctx, &pool, (order_kind, id), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn return_all(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<Transition>,
) -> Result<Response, Failure> {
    service::return_all(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn restock(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((order_kind, id)): Path<(String, Uuid)>,
    http::Body(input): http::Body<fulfilment::Restock>,
) -> Result<Response, Failure> {
    service::restock(&ctx, &pool, (order_kind, id), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn copy(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<CopyInput>,
) -> Result<Response, Failure> {
    service::copy(&ctx, &pool, input)
        .await
        .map(|order| http::resource(StatusCode::OK, order))
}
