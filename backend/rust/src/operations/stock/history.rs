//! Availability history for changes no command makes: lots expiring, maintenance falling due or
//! commitments starting as time passes (`stock-history` worker job, every minute). Commands snapshot
//! their own items through the `stock_history_pending` trigger; this pass compares every active item
//! with its last snapshot, records the difference and announces it, as the Quarkus
//! `StockHistoryService.observeClockChanges` does.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::timestamp;

const BATCH_SIZE: i64 = 200;

pub(crate) async fn observe_clock_changes(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut after = Uuid::nil();
    while let Some(last) = capture_page(pool, after).await? {
        after = last;
    }
    Ok(())
}

/// One page in its own transaction. Command-held rows are skipped; their own commit captures them,
/// and the item lock serializes this snapshot with stock commands.
async fn capture_page(pool: &PgPool, after: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let items: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM items WHERE active=true AND id>$1 ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED",
    )
    .bind(after)
    .bind(BATCH_SIZE)
    .fetch_all(&mut *tx)
    .await?;
    let Some(last) = items.last().copied() else {
        return Ok(None);
    };
    let now = timestamp(&mut tx).await?;
    let changed: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO item_stock_history(id,item_id,created_at,updated_at,total_stock,available_stock)
         SELECT gen_random_uuid(),i.id,$2,$2,s.total_owned,s.available
         FROM unnest($1::uuid[]) AS i(id) CROSS JOIN LATERAL rust_history_stock(i.id) s
         WHERE NOT EXISTS(SELECT 1 FROM (SELECT total_stock,available_stock FROM item_stock_history h
             WHERE h.item_id=i.id ORDER BY sequence DESC LIMIT 1) previous
           WHERE previous.total_stock=s.total_owned AND previous.available_stock=s.available)
         RETURNING item_id",
    )
    .bind(&items)
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    for item in changed {
        api::record_system(
            &mut tx,
            "item",
            item,
            "stock.changed",
            json!({"itemId": item, "reason": "availability"}),
            now,
        )
        .await?;
    }
    sqlx::query("DELETE FROM stock_history_pending WHERE item_id=ANY($1)")
        .bind(&items)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(last))
}
