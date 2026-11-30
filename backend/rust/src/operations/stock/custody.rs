use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;

#[derive(Deserialize)]
pub(crate) struct Filters {
    #[serde(default)]
    mine: bool,
}

pub(crate) async fn list(ctx: &Ctx, pool: &PgPool, query: Filters) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let subject =
        (query.mine || actor.account.role < Role::WarehouseCrew).then_some(actor.account.id);
    let rows = balances(ctx, &mut *pool.acquire().await?, subject).await?;
    Ok(Value::Array(rows))
}

pub(crate) async fn balances(
    ctx: &Ctx,
    connection: &mut PgConnection,
    subject: Option<Uuid>,
) -> Result<Vec<Value>, Failure> {
    snapshot(ctx, connection, subject, false).await
}

/// Balances; `unscoped` skips the reader's visibility (report snapshots authorize each row at read time).
pub(crate) async fn snapshot(
    ctx: &Ctx,
    connection: &mut PgConnection,
    subject: Option<Uuid>,
    unscoped: bool,
) -> Result<Vec<Value>, Failure> {
    let actor = ctx.actor.clone();
    Ok(sqlx::query_scalar("WITH direct AS (
      SELECT t.item_id,t.user_id,t.event_occurrence_id,null::uuid order_id,null::varchar order_kind,t.asset_instance_id,
        sum(case when t.type='checkout' then t.quantity::bigint else -t.quantity::bigint end) checked_out
      FROM stock_transactions t JOIN items i ON i.id=t.item_id
      WHERE t.order_id IS NULL AND ($2::uuid IS NULL OR t.user_id=$2)
        AND t.type IN ('checkout','checkin','consumed','written_off')
        AND (t.type<>'written_off' OR t.custody_write_off) AND ($5 OR rust_policy_visible(i.access_policy_id,$1,false))
      GROUP BY t.item_id,t.user_id,t.event_occurrence_id,t.asset_instance_id
    ), picks AS (
      SELECT l.item_id,o.created_by user_id,o.event_occurrence_id,o.id order_id,o.kind order_kind,
        asset.asset_id asset_instance_id,
        sum(CASE WHEN asset.asset_id IS NOT NULL THEN 1 ELSE
          l.handed_over_quantity::bigint-l.returned_quantity-l.consumed_quantity-l.damaged_quantity-l.written_off_quantity END) checked_out
      FROM order_lines l JOIN orders o ON o.id=l.order_id JOIN items i ON i.id=l.item_id
      CROSS JOIN LATERAL (
        SELECT x.asset_instance_id asset_id FROM order_line_asset_assignments x
          WHERE o.kind='general' AND i.tracking_mode='serialized' AND x.order_line_id=l.id AND NOT x.reconciled
        UNION ALL SELECT NULL::uuid WHERE o.kind='faction' OR i.tracking_mode<>'serialized'
      ) asset
      WHERE l.handed_over_quantity>l.returned_quantity+l.consumed_quantity+l.damaged_quantity+l.written_off_quantity
        AND o.status IN ('picked_up','partially_returned','returned') AND ($2::uuid IS NULL OR o.created_by=$2)
        AND ($3 OR $5) AND ($5 OR inventory_resource_visible('order',o.id,$1,$4,$3) AND rust_policy_visible(i.access_policy_id,$1,false))
      GROUP BY l.item_id,o.id,asset.asset_id
    ), combined AS (
      SELECT * FROM direct UNION ALL SELECT * FROM picks
    ) SELECT jsonb_build_object(
        'key',r.item_id::text||':'||u.id::text||':'||coalesce(r.event_occurrence_id::text,'null')||':'
            ||coalesce(r.order_id::text,'null')||':'||coalesce(r.asset_instance_id::text,'null'),
        'itemId',r.item_id,'name',i.name,'category',i.category,
        'storageLocation',case when $5 OR rust_policy_visible(l.access_policy_id,$1,false) then coalesce(l.name,'') else '' end,
        'checkedOut',r.checked_out,'pendingQuantity',coalesce((select sum(returned.quantity) FROM return_submissions returned
           where returned.item_id=r.item_id and returned.returned_for_user_id=r.user_id and returned.status='pending'
             and returned.order_id IS NOT DISTINCT FROM r.order_id and (r.order_kind='faction' or returned.asset_instance_id IS NOT DISTINCT FROM r.asset_instance_id)),0),
        'personId',u.id,'person',coalesce(o.collector_name,f.name,u.name),'eventKey',case when $3 OR $5 then coalesce(r.event_occurrence_id::text,'') else '' end,
        'event',case when $3 OR $5 then coalesce(e.name,'') else '' end,'orderId',r.order_id,'orderKind',r.order_kind,
        'assetInstanceId',r.asset_instance_id,'eventOccurrenceId',case when $3 OR $5 then r.event_occurrence_id end,
        '_private',i.access_policy_id is not null)
      FROM combined r JOIN items i ON i.id=r.item_id JOIN app_users u ON u.id=r.user_id
        LEFT JOIN storage_locations l ON l.id=coalesce(i.return_location_id,i.storage_location_id)
        LEFT JOIN event_occurrences e ON e.id=r.event_occurrence_id
        LEFT JOIN orders o ON o.id=r.order_id AND o.kind='faction'
        LEFT JOIN factions f ON f.id=o.faction_id
      WHERE r.checked_out>0 ORDER BY lower(i.name),r.item_id,u.id,r.asset_instance_id")
       .bind(ctx.actor_id()).bind(subject).bind(actor.account.role>=Role::ReadOnly).bind(actor.account.role==Role::Admin).bind(unscoped)
       .fetch_all(connection).await?)
}
