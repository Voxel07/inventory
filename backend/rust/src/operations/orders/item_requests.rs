use std::collections::BTreeSet;

use crate::operations::contracts::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::operations::kernel::Ctx;
use crate::operations::{
    kernel::Failure, kernel::optional_note, kernel::timestamp, kernel::validated_text,
    orders::fulfilment, stock::levels,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Draft {
    id: Option<Uuid>,
    name: String,
    quantity: i32,
    link: Option<String>,
    note: Option<String>,
}

pub(crate) async fn replace(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    inputs: Option<Vec<Draft>>,
    now: i64,
) -> Result<(), Failure> {
    let Some(inputs) = inputs else {
        return Ok(());
    };
    if inputs.len() > 200 {
        return Err(Failure::Invalid(
            "An order can contain up to 200 item requests".into(),
        ));
    }
    let mut keep = BTreeSet::new();
    let count = inputs.len() as i32;
    for (line, input) in inputs.into_iter().enumerate() {
        let position = line as i32;
        let id = input.id.unwrap_or_else(Uuid::new_v4);
        if !keep.insert(id) {
            return Err(Failure::Invalid("Include each item request once".into()));
        }
        let name = validated_text(&input.name, 160, "Request name")?;
        if input.quantity < 1 {
            return Err(Failure::Invalid(
                "Request quantity must be at least 1".into(),
            ));
        }
        let link = optional_note(
            input.link.as_deref().unwrap_or_default(),
            2000,
            "Request link",
        )?;
        if link.as_deref().is_some_and(|url| {
            !reqwest::Url::parse(url)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
        }) {
            return Err(Failure::Invalid(
                "Request link must be an HTTP(S) URL".into(),
            ));
        }
        let notes = optional_note(
            input.note.as_deref().unwrap_or_default(),
            2000,
            "Request note",
        )?;
        if input.id.is_some() {
            let updated = sqlx::query(
                "UPDATE order_item_requests SET line_number=$3,updated_at=$4,
                    name=CASE WHEN item_id IS NULL AND declined_at IS NULL AND purchase_order_id IS NULL THEN $5 ELSE name END,
                    quantity=CASE WHEN item_id IS NULL AND declined_at IS NULL AND purchase_order_id IS NULL THEN $6 ELSE quantity END,
                    link=CASE WHEN item_id IS NULL AND declined_at IS NULL AND purchase_order_id IS NULL THEN $7 ELSE link END,
                    note=CASE WHEN item_id IS NULL AND declined_at IS NULL AND purchase_order_id IS NULL THEN $8 ELSE note END
                 WHERE id=$1 AND order_id=$2",
            ).bind(id).bind(order).bind(position).bind(now).bind(name).bind(input.quantity).bind(link).bind(notes)
                .execute(&mut **tx).await?;
            if updated.rows_affected() == 0 {
                return Err(Failure::Invalid(
                    "Item request not found on this order".into(),
                ));
            }
        } else {
            sqlx::query("INSERT INTO order_item_requests (id,order_id,line_number,created_at,updated_at,name,quantity,link,note)
                VALUES ($1,$2,$3,$4,$4,$5,$6,$7,$8)")
                .bind(id).bind(order).bind(position).bind(now).bind(name).bind(input.quantity)
                .bind(link).bind(notes).execute(&mut **tx).await?;
        }
    }
    let keep: Vec<_> = keep.into_iter().collect();
    sqlx::query(
        "DELETE FROM order_item_requests WHERE order_id=$1 AND id<>ALL($2)
         AND item_id IS NULL AND declined_at IS NULL AND purchase_order_id IS NULL",
    )
    .bind(order)
    .bind(&keep)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "WITH kept AS (SELECT id,row_number() over (ORDER BY line_number,id)-1 AS position
        FROM order_item_requests WHERE order_id=$1 AND id<>ALL($2))
        UPDATE order_item_requests r SET line_number=$3+kept.position FROM kept WHERE r.id=kept.id",
    )
    .bind(order)
    .bind(keep)
    .bind(count)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

const VIEW: &str = "SELECT jsonb_build_object('request',jsonb_build_object(
    'id',r.id,'name',r.name,'quantity',r.quantity,'receivedQuantity',r.received_quantity,'link',r.link,'note',r.note,
    'itemId',item.id,'itemName',item.name,'purchaseOrderId',p.id,'purchaseOrderNumber',p.order_number,
    'purchaseOrderStatus',p.status,'declineReason',r.decline_reason,'resolvedBy',resolver.name,
    'declinedAt',r.declined_at,'status',state.value),
    'orderId',o.id,'orderKind',o.kind,'orderLabel',coalesce(o.order_code,o.name),'orderStatus',o.status,
    'faction',f.name,'eventOccurrenceId',e.id,'eventName',e.name,'eventDate',e.start_date,
    'requestedBy',requester.name,'_private',item.access_policy_id IS NOT NULL)
    FROM order_item_requests r JOIN orders o ON o.id=r.order_id JOIN app_users requester ON requester.id=o.created_by
    LEFT JOIN app_users resolver ON resolver.id=r.resolved_by
    LEFT JOIN items item ON item.id=r.item_id AND rust_policy_visible(item.access_policy_id,$1,false)
    LEFT JOIN purchase_orders p ON p.id=r.purchase_order_id
    LEFT JOIN factions f ON f.id=o.faction_id LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id
    CROSS JOIN LATERAL (SELECT CASE WHEN r.declined_at IS NOT NULL THEN 'declined'
        WHEN r.received_quantity>=r.quantity THEN 'received' WHEN p.id IS NOT NULL THEN 'ordered'
        WHEN r.item_id IS NOT NULL THEN 'item_created' ELSE 'open' END AS value) state";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Queue {
    event_occurrence_id: Option<Uuid>,
    #[serde(default)]
    include_resolved: bool,
}

pub(crate) async fn queue(ctx: &Ctx, pool: &PgPool, query: Queue) -> Result<Value, Failure> {
    ctx.actor.require(Role::Admin)?;
    let sql=format!("{VIEW} WHERE o.status<>'cancelled' AND ($2::uuid IS NULL OR o.event_occurrence_id=$2)
        AND ($3 OR r.declined_at IS NULL AND r.received_quantity<r.quantity AND (p.id IS NULL OR p.status IN ('draft','cancelled')))
        ORDER BY array_position(ARRAY['open','item_created','ordered','received','declined'],state.value),r.created_at,r.line_number,r.id");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(query.event_occurrence_id)
        .bind(query.include_resolved)
        .fetch_all(pool)
        .await?;
    Ok(Value::Array(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Link {
    item_id: Uuid,
}
#[derive(Deserialize)]
pub(crate) struct Decline {
    reason: String,
}

pub(crate) async fn link(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Link,
) -> Result<Value, Failure> {
    resolve(ctx, pool, id, Some(input.item_id), None).await
}

pub(crate) async fn decline(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Decline,
) -> Result<Value, Failure> {
    resolve(
        ctx,
        pool,
        id,
        None,
        Some(validated_text(&input.reason, 2000, "Decline reason")?),
    )
    .await
}

async fn resolve(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    item: Option<Uuid>,
    reason: Option<String>,
) -> Result<Value, Failure> {
    ctx.actor.require(Role::Admin)?;
    let mut tx = pool.begin().await?;
    let order_id =
        sqlx::query_scalar::<_, Uuid>("SELECT order_id FROM order_item_requests WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    let order = fulfilment::lock(ctx, &mut tx, order_id).await?;
    if order.status == "cancelled" {
        return Err(Failure::Conflict("The order was cancelled"));
    }
    let now = timestamp(&mut tx).await?;
    if let Some(item) = item {
        levels::lock_order_item(&mut tx, item).await?;
    }
    let row:Option<(String,i32)>=sqlx::query_as("UPDATE order_item_requests SET item_id=$2,decline_reason=$3,
        declined_at=CASE WHEN $3::text IS NULL THEN NULL ELSE $4 END,resolved_by=$5,updated_at=$4
        WHERE id=$1 AND order_id=$6 AND item_id IS NULL AND purchase_order_id IS NULL AND declined_at IS NULL RETURNING name,quantity")
        .bind(id).bind(item).bind(&reason).bind(now).bind(ctx.actor_id()).bind(order_id).fetch_optional(&mut *tx).await?;
    let (name, quantity) = row.ok_or(Failure::Conflict("Only open requests can be resolved"))?;
    let (action, delta) = if let Some(item) = item {
        let add = matches!(order.status.as_str(), "draft" | "submitted" | "preparing");
        if add {
            fulfilment::add_requested_item(&mut tx, order_id, item, quantity, now).await?;
        }
        (
            "item_request_resolved",
            json!({"request":name,"itemId":item,"quantity":quantity,"lineAdded":add}),
        )
    } else {
        (
            "item_request_declined",
            json!({"request":name,"quantity":quantity}),
        )
    };
    fulfilment::record_history(
        ctx,
        &mut tx,
        order_id,
        None,
        action,
        reason.as_deref(),
        Some(&order.status),
        Some(&delta),
        now,
    )
    .await?;
    fulfilment::order_event(
        ctx,
        &mut tx,
        &order,
        &format!("order.{action}"),
        &order.status,
        None,
        now,
    )
    .await?;
    let sql = format!("{VIEW} WHERE r.id=$2");
    let row = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(row)
}
