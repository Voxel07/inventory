//! HTTP adapter for `orders::coordination`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::orders::coordination as service;
use crate::operations::orders::coordination::*;
use crate::operations::{
    kernel::Failure,
    kernel::{Page, http::Body},
};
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
        .route(
            "/api/items/{id}/responsibility",
            get(responsibility).patch(set_responsibility),
        )
        .route(
            "/api/items/{id}/responsibility/people",
            get(responsibility_people),
        )
        .route(
            "/api/orders/{kind}/{id}/pickup-groups",
            get(pickup_plan).patch(save),
        )
        .route("/api/orders/{kind}/{id}/pickup-groups/notify", post(notify))
        .route("/api/orders/{kind}/{id}/handovers", get(handovers))
        .route(
            "/api/orders/{kind}/{id}/reconciliations",
            get(reconciliations),
        )
        .route("/api/handovers", get(evidence_list))
        .route("/api/handovers/{id}/evidence", post(record_evidence))
}

async fn responsibility(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
) -> Result<Response, Failure> {
    service::responsibility(&ctx, &pool, item)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn set_responsibility(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
    Body(input): Body<Responsibility>,
) -> Result<Response, Failure> {
    service::set_responsibility(&ctx, &pool, item, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn responsibility_people(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(item): Path<Uuid>,
) -> Result<Response, Failure> {
    service::responsibility_people(&ctx, &pool, item)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn pickup_plan(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Response, Failure> {
    service::pickup_plan(&ctx, &pool, (kind, id))
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn save(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
    Body(input): Body<Assignments>,
) -> Result<Response, Failure> {
    service::save(&ctx, &pool, (kind, id), input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn notify(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Response, Failure> {
    service::notify(&ctx, &pool, (kind, id))
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn handovers(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::handovers(&ctx, &pool, (kind, id), page).await
}

async fn reconciliations(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((kind, id)): Path<(String, Uuid)>,
    Query(page): Query<Page>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::reconciliations(&ctx, &pool, (kind, id), page).await
}

async fn evidence_list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<EvidenceQuery>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    service::evidence_list(&ctx, &pool, query).await
}

async fn record_evidence(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Body(input): Body<EvidenceInput>,
) -> Result<Response, Failure> {
    service::record_evidence(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
