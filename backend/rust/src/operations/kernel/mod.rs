pub(crate) mod commands;
pub(crate) mod context;
pub(crate) mod error;
pub(crate) mod http;
pub(crate) mod input;
pub(crate) mod output;
pub(crate) mod paging;
pub(crate) mod sql;

use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(crate) use context::{Actor, Ctx};
pub(crate) use error::Failure;
pub(crate) use http::request_body;
pub(crate) use input::{CalendarDate, decode, like_pattern, optional_note, validated_text};
pub(crate) use output::Download;
pub(crate) use paging::{CatalogQuery, Page, Paged, RawPage, page_size, raw_page_sql};
pub(crate) use sql::SqlArgs;

use crate::integration::api;

pub(crate) async fn timestamp(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(&mut **transaction)
        .await
}

/// `runtime.recorded` for a new runtime entry, on the asset (or the item without one). Quarkus sends
/// the hours booked as a two-decimal string.
pub(crate) async fn runtime_recorded(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Option<Uuid>,
    hours: f64,
    source: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    api::record(
        transaction,
        api::Event {
            aggregate_type: if asset.is_some() { "asset" } else { "item" },
            aggregate_id: asset.unwrap_or(item),
            event_type: "runtime.recorded",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"itemId": item, "hours": format!("{hours:.2}"), "source": source}),
            occurred_at: now,
        },
    )
    .await
}

pub(crate) async fn catalog_changed(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    resource: &str,
    id: Uuid,
    action: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    api::record(
        transaction,
        api::Event {
            aggregate_type: resource,
            aggregate_id: id,
            event_type: "catalog.changed",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"resource": resource, "id": id, "action": action}),
            occurred_at: now,
        },
    )
    .await
}
