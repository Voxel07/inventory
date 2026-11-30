//! HTTP adapter for `stock::damage`: routes and handlers that only extract, delegate and respond.

use crate::operations::kernel::Ctx;
use crate::operations::kernel::like_pattern;
use crate::operations::stock::damage as service;
use crate::operations::stock::damage::*;
use crate::operations::{kernel::Failure, kernel::http};
use axum::{
    Router,
    extract::{Path, RawQuery, State},
    response::Response,
    routing::{get, patch},
};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/damage-reports", get(list).post(create))
        .route("/api/damage-reports/{id}", patch(resolve))
}

async fn list(
    ctx: Ctx,
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (mut item, mut asset, mut assembly, mut search) = (None, None, None, String::new());
    let (mut statuses, mut page, mut size) = (
        Vec::<String>::new(),
        0u32,
        crate::operations::kernel::page_size(),
    );
    let invalid = || Failure::Invalid("Invalid damage filter".into());
    for (key, value) in http::query_pairs(raw).ok_or_else(invalid)? {
        match key.as_str() {
            "itemId" => item = Some(value.parse::<Uuid>().map_err(|_| invalid())?),
            "assetInstanceId" => asset = Some(value.parse::<Uuid>().map_err(|_| invalid())?),
            "assemblyId" => assembly = Some(value.parse::<Uuid>().map_err(|_| invalid())?),
            "search" => search = like_pattern(value.trim()),
            "status" => {
                if !STATES.contains(&value.as_str()) {
                    return Err(invalid());
                }
                statuses.push(value);
            }
            "page" => page = value.parse().map_err(|_| invalid())?,
            "size" => size = value.parse().map_err(|_| invalid())?,
            _ => {}
        }
    }
    let page = crate::operations::kernel::Page::new(page, size);
    service::list(
        &ctx,
        &pool,
        DamageFilter {
            item,
            asset,
            assembly,
            search,
            statuses,
            page,
        },
    )
    .await
}

async fn create(
    ctx: Ctx,
    State(pool): State<PgPool>,
    http::Body(input): http::Body<DamageInput>,
) -> Result<Response, Failure> {
    service::create(&ctx, &pool, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}

async fn resolve(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    http::Body(input): http::Body<ResolutionInput>,
) -> Result<Response, Failure> {
    service::resolve(&ctx, &pool, id, input)
        .await
        .map(|value| crate::operations::kernel::http::resource(axum::http::StatusCode::OK, value))
}
