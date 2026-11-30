//! HTTP adapter for `purchasing::planning`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::purchasing::planning as service;
use crate::operations::purchasing::planning::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/procurement/deficits", get(deficits))
        .route("/api/procurement/overrides", post(override_forecast))
}

async fn deficits(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<DeficitQuery>,
) -> Result<Json<Vec<Value>>, Failure> {
    service::deficits(&ctx, &pool, query).await.map(axum::Json)
}

async fn override_forecast(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<OverrideInput>,
) -> Result<StatusCode, Failure> {
    service::override_forecast(&ctx, &pool, input)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
}
