//! HTTP adapter for `stock::custody`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::stock::custody as service;
use crate::operations::stock::custody::*;
use axum::{
    Router,
    extract::{Query, State},
    response::Response,
    routing::get,
};
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new().route("/api/custody-balances", get(list))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(query): Query<Filters>,
) -> Result<Response, Failure> {
    service::list(&ctx, &pool, query)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
