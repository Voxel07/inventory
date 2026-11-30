pub(crate) use super::{delivery, outbound};

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(crate) async fn offer_requested(
    tx: &mut Transaction<'_, Postgres>,
    recipient: Uuid,
    dedupe_key: String,
    payload: Value,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notifications (id,recipient_id,type,dedupe_key,payload,
        delivery_status,delivery_attempts,created_at,updated_at)
        VALUES ($1,$2,'item_requested',$3,$4,'pending',0,$5,$5)
        ON CONFLICT (recipient_id,type,dedupe_key) WHERE dedupe_key IS NOT NULL DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(recipient)
    .bind(dedupe_key)
    .bind(payload)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

const NOTICE: &str =
    "jsonb_build_object('id',id,'type',type,'payload',payload,'createdAt',created_at,
    'readAt',read_at,'orderId',order_id)";

/// Generic enqueue with the Quarkus dedupe rule: an existing (recipient, type, key) notice is reused.
pub(crate) async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    recipient: Uuid,
    order: Option<Uuid>,
    kind: &str,
    dedupe_key: Option<String>,
    payload: Value,
    now: i64,
) -> Result<u64, sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(659743254, hashtext($1))")
        .bind(recipient.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query(
        "INSERT INTO notifications (id,recipient_id,order_id,type,dedupe_key,payload,
        delivery_status,delivery_attempts,created_at,updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,'pending',0,$7,$7)
        ON CONFLICT (recipient_id,type,dedupe_key) WHERE dedupe_key IS NOT NULL DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(recipient)
    .bind(order)
    .bind(kind)
    .bind(dedupe_key)
    .bind(payload)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// True when the recipient already has a notice of this type pointing at `path`.
pub(crate) async fn notified(
    tx: &mut Transaction<'_, Postgres>,
    recipient: Uuid,
    kind: &str,
    path: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM notifications WHERE recipient_id=$1 AND type=$2 AND payload->>'path'=$3)",
    )
    .bind(recipient)
    .bind(kind)
    .bind(path)
    .fetch_one(&mut **tx)
    .await
}

pub(crate) async fn for_recipient(
    pool: &PgPool,
    recipient: Uuid,
    unread: bool,
    offset: i64,
    limit: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let sql = format!(
        "SELECT {NOTICE} FROM notifications WHERE recipient_id=$1 AND (NOT $2 OR read_at IS NULL)
         ORDER BY created_at DESC,id DESC OFFSET $3 LIMIT $4"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(recipient)
        .bind(unread)
        .bind(offset)
        .bind(limit)
        .fetch_all(pool)
        .await
}

pub(crate) async fn unread_count(pool: &PgPool, recipient: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM notifications WHERE recipient_id=$1 AND read_at IS NULL",
    )
    .bind(recipient)
    .fetch_one(pool)
    .await
}

pub(crate) async fn mark_all_read(
    pool: &PgPool,
    recipient: Uuid,
    before: Option<i64>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "WITH now AS (SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint at)
         UPDATE notifications SET read_at=now.at,updated_at=now.at FROM now
         WHERE recipient_id=$1 AND read_at IS NULL AND created_at<=least(coalesce($2,now.at),now.at)",
    )
    .bind(recipient)
    .bind(before)
    .execute(pool)
    .await?
    .rows_affected())
}

/// The updated notice, or `None` when it does not belong to the recipient.
pub(crate) async fn mark_read(
    pool: &PgPool,
    recipient: Uuid,
    id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let sql = format!(
        "UPDATE notifications SET read_at=(extract(epoch FROM clock_timestamp())*1000)::bigint,
           updated_at=(extract(epoch FROM clock_timestamp())*1000)::bigint
         WHERE id=$1 AND recipient_id=$2 RETURNING {NOTICE}"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(recipient)
        .fetch_optional(pool)
        .await
}

/// Personal-data export rows, oldest first.
pub(crate) async fn personal_data(
    connection: &mut PgConnection,
    recipient: Uuid,
    limit: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT to_jsonb(n) FROM notifications n WHERE n.recipient_id=$1 ORDER BY n.created_at,n.id LIMIT $2",
    )
    .bind(recipient)
    .bind(limit)
    .fetch_all(connection)
    .await
}

pub(crate) async fn erase(
    tx: &mut Transaction<'_, Postgres>,
    recipient: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM notifications WHERE recipient_id=$1")
        .bind(recipient)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Deletes up to 1000 delivered, skipped or failed notices older than `days` (retention job).
pub(crate) async fn purge(
    tx: &mut Transaction<'_, Postgres>,
    days: i64,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM notifications WHERE id IN (SELECT id FROM notifications
           WHERE created_at<(extract(epoch FROM now())*1000)::bigint-$1::bigint*86400000
             AND delivery_status IN ('sent','skipped','failed') ORDER BY created_at LIMIT 1000)",
    )
    .bind(days)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}
