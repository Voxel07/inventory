use crate::operations::contracts::{Adjustment, AdjustmentInput, Item, ItemDetail, StockPosition};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    access::sharing, kernel::Failure, kernel::catalog_changed, kernel::commands, kernel::timestamp,
    storage::locations,
};

pub(crate) const IN_SCOPE: &str = "i.tracking_mode = 'bulk' AND i.quantity_decimals = 0
     AND i.ownership_type = 'organization' AND i.access_policy_id IS NULL
     AND NOT EXISTS (SELECT 1 FROM storage_locations l WHERE l.id = i.storage_location_id
                     AND l.access_policy_id IS NOT NULL)
     AND NOT EXISTS (SELECT 1 FROM inventory_positions p JOIN storage_locations l ON l.id = p.location_id
                     WHERE p.item_id = i.id AND (l.access_policy_id IS NOT NULL OR p.lot_id IS NOT NULL
                     OR p.quantity_quarantined <> 0))
     AND NOT EXISTS (SELECT 1 FROM stock_transactions t WHERE t.item_id = i.id
                     AND NOT (t.type IN ('added', 'adjusted', 'received')
                          OR (t.type IN ('transfer_out', 'transfer_in', 'missing')
                              AND t.related_entity_type IS NOT DISTINCT FROM 'inventory_transfer')
                          OR t.type IN ('checkout', 'checkin', 'consumed')
                          OR (t.type = 'written_off' AND t.custody_write_off)
                          OR (t.type IN ('damaged', 'repaired', 'written_off') AND t.damage_report_id IS NOT NULL))
                     OFFSET 0)
     AND NOT EXISTS (SELECT 1 FROM stock_reservations r WHERE r.item_id = i.id AND r.asset_instance_id IS NOT NULL)";

const PRIVATE_BULK: &str = "i.access_policy_id IS NOT NULL
    AND i.tracking_mode='bulk' AND i.quantity_decimals=0
    AND NOT EXISTS (SELECT 1 FROM inventory_positions p WHERE p.item_id=i.id
        AND (p.lot_id IS NOT NULL OR p.quantity_quarantined<>0))";

pub(crate) fn catalog_scope(actor: &str) -> String {
    format!(
        "(({IN_SCOPE}) OR ({PRIVATE_BULK})) AND rust_policy_visible(i.access_policy_id,{actor},false)"
    )
}

fn order_scope() -> &'static str {
    "((i.access_policy_id IS NULL AND i.ownership_type='organization') OR EXISTS (
        SELECT 1 FROM inventory_access_policies offer WHERE offer.id=i.access_policy_id AND offer.public_use))"
}

pub(crate) async fn lock_order_item(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    sharing::lock_changes(tx).await?;
    let scope = order_scope();
    let sql = format!("SELECT i.id FROM items i WHERE i.id=$1 AND i.active AND {scope} FOR UPDATE");
    sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(())
}

fn catalog_columns(actor: &str) -> String {
    let visible = sharing::location_visible("i.storage_location_id", actor);
    ITEM_COLUMNS.replace("i.description, i.storage_location_id,",
        &format!("i.description, CASE WHEN {visible} THEN i.storage_location_id END AS storage_location_id,"))
}

const ITEM_COLUMNS: &str = "i.id, i.sku, i.name, i.category, i.description, i.storage_location_id,
     stock.on_hand,
     stock.in_transit,
     stock.reserved,
     stock.checked_out,
     stock.damaged,
     stock.ordered";

const ADJUSTMENT_COLUMNS: &str =
    "id, item_id, quantity, COALESCE(reason, '') AS reason,
     COALESCE(destination_location_id, source_location_id) AS location_id, occurred_at,
     COALESCE(availability_before, 0) AS balance_before, COALESCE(availability_after, 0) AS balance_after";

#[derive(sqlx::FromRow)]
struct ItemRow {
    id: Uuid,
    sku: String,
    name: String,
    category: String,
    description: Option<String>,
    storage_location_id: Option<Uuid>,
    on_hand: i64,
    in_transit: i64,
    reserved: i64,
    checked_out: i64,
    damaged: i64,
    ordered: i64,
}

impl From<ItemRow> for Item {
    fn from(row: ItemRow) -> Self {
        let ItemRow {
            id,
            sku,
            name,
            category,
            description,
            storage_location_id,
            on_hand,
            in_transit,
            reserved,
            checked_out,
            damaged,
            ordered,
        } = row;
        Self {
            id,
            sku,
            name,
            category,
            description,
            storage_location_id,
            on_hand,
            in_transit,
            reserved,
            checked_out,
            damaged,
            ordered,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AdjustmentRow {
    id: Uuid,
    item_id: Uuid,
    quantity: i32,
    reason: String,
    location_id: Option<Uuid>,
    occurred_at: i64,
    balance_before: i32,
    balance_after: i32,
}

impl From<AdjustmentRow> for Adjustment {
    fn from(row: AdjustmentRow) -> Self {
        let AdjustmentRow {
            id,
            item_id,
            quantity,
            reason,
            location_id,
            occurred_at,
            balance_before,
            balance_after,
        } = row;
        Self {
            id,
            item_id,
            quantity,
            reason,
            location_id,
            occurred_at,
            balance_before,
            balance_after,
        }
    }
}

async fn read_catalog_item(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Item>, sqlx::Error> {
    let scope = catalog_scope("$2");
    let columns = catalog_columns("$2");
    let sql = format!(
        "SELECT {columns} FROM items i CROSS JOIN LATERAL rust_item_stock(i.id) stock WHERE i.id=$1 AND i.active AND {scope}"
    );
    let row: Option<ItemRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?;
    Ok(row.map(Item::from))
}

async fn lock_catalog_item(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Uuid>, Failure> {
    sharing::lock_changes(tx).await?;
    let scope = catalog_scope("$2");
    let sql = format!(
        "SELECT i.access_policy_id, rust_policy_visible(i.access_policy_id,$2,true)
        FROM items i WHERE i.id=$1 AND i.active AND {scope} FOR UPDATE"
    );
    let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(&mut **tx)
        .await?;
    let (policy, editable) = row.ok_or(Failure::NotFound)?;
    if !editable {
        return Err(Failure::Forbidden("You cannot edit this item"));
    }
    Ok(policy)
}

pub(crate) async fn detail(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<ItemDetail, Failure> {
    let mut transaction = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *transaction)
        .await?;
    let item = read_catalog_item(ctx, &mut transaction, id)
        .await?
        .ok_or(Failure::NotFound)?;
    let (private_resource, can_edit): (bool, bool) = sqlx::query_as(
        "SELECT access_policy_id IS NOT NULL,rust_policy_visible(access_policy_id,$2,true) FROM items WHERE id=$1"
    ).bind(id).bind(ctx.actor_id()).fetch_one(&mut *transaction).await?;
    let positions = read_positions(ctx, &mut transaction, id).await?;
    let adjustments = read_history(ctx, &mut transaction, id).await?;
    transaction.commit().await?;
    Ok(ItemDetail {
        private_resource,
        can_edit,
        item,
        adjustments,
        positions,
    })
}

pub(crate) async fn history(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
) -> Result<Vec<Adjustment>, Failure> {
    Ok(detail(ctx, pool, id).await?.adjustments)
}

async fn read_history(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Vec<Adjustment>, sqlx::Error> {
    let location = sharing::location_visible("destination_location_id", "$2");
    let sql = format!(
        "SELECT {ADJUSTMENT_COLUMNS} FROM stock_transactions
         WHERE item_id = $1 AND type = 'adjusted' AND {location}
         ORDER BY occurred_at DESC, id DESC LIMIT 50"
    );
    let rows: Vec<AdjustmentRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_all(connection)
        .await?;
    Ok(rows.into_iter().map(Adjustment::from).collect())
}

pub(crate) async fn adjust(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: AdjustmentInput,
) -> Result<Adjustment, Failure> {
    let mut transaction = pool.begin().await?;
    let command = input.idempotency_key;
    let action = "stock.adjusted";
    let payload = json!({"itemId": item, "input": input});
    commands::lock(&mut transaction, command).await?;
    let policy = lock_catalog_item(ctx, &mut transaction, item).await?;
    if let Some(location) = input.location_id {
        locations::lock_for_catalog(ctx, &mut transaction, location, policy.is_some()).await?;
    }
    if let Some(previous) =
        commands::result(ctx, &mut transaction, command, action, &payload).await?
    {
        transaction.commit().await?;
        return Ok(previous);
    }

    let now = timestamp(&mut transaction).await?;
    let result = apply_adjustment(ctx, &mut transaction, item, &input, now).await?;
    commands::record(
        ctx,
        &mut transaction,
        command,
        action,
        payload,
        &result,
        now,
    )
    .await?;
    transaction.commit().await?;
    Ok(result)
}

async fn apply_adjustment(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    input: &AdjustmentInput,
    now: i64,
) -> Result<Adjustment, Failure> {
    let command = Some(input.idempotency_key);
    // Read the balance after acquiring the row lock so it includes the previous writer's commit.
    let state = read_catalog_item(ctx, transaction, item)
        .await?
        .ok_or(Failure::NotFound)?;
    let before = i32::try_from(state.on_hand)
        .map_err(|_| Failure::Conflict("Stock balance is out of range"))?;
    let after = before
        .checked_add(input.quantity)
        .ok_or(Failure::Conflict("Stock balance is out of range"))?;
    if after < 0 {
        return Err(Failure::Conflict("Adjustment would take stock below zero"));
    }
    if i64::from(after) + state.in_transit + state.checked_out > i64::from(i32::MAX) {
        return Err(Failure::Conflict(
            "Stock including in-transit units exceeds the supported range",
        ));
    }

    let allocations = update_position(transaction, item, input, before, now).await?;
    let movement = ledger::record(
        transaction,
        &Movement {
            idempotency_key: command,
            client_command: command,
            reason: Some(&input.reason),
            availability_before: Some(before),
            availability_after: Some(after),
            destination: input.location_id,
            position_quantities: Some(allocations),
            ..Movement::new(item, "adjusted", input.quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    let sql = format!("SELECT {ADJUSTMENT_COLUMNS} FROM stock_transactions WHERE id = $1");
    let row: AdjustmentRow = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(movement)
        .fetch_one(&mut **transaction)
        .await?;
    let result = Adjustment::from(row);
    api::record(
        transaction,
        api::Event {
            aggregate_type: "item",
            aggregate_id: item,
            event_type: "stock.changed",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command,
            payload: json!({"itemId": item, "type": "adjusted", "quantity": input.quantity}),
            occurred_at: now,
        },
    )
    .await?;
    Ok(result)
}

pub(crate) async fn lock_item(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    let sql =
        format!("SELECT i.id FROM items i WHERE i.id = $1 AND i.active AND {IN_SCOPE} FOR UPDATE");
    sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(())
}

async fn update_position(
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    input: &AdjustmentInput,
    balance_before: i32,
    now: i64,
) -> Result<Value, Failure> {
    if let Some(location) = input.location_id {
        return ledger::adjust_on_hand(transaction, item, location, input.quantity, now).await;
    }

    let located: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(quantity_on_hand), 0) FROM inventory_positions WHERE item_id = $1",
    )
    .bind(item)
    .fetch_one(&mut **transaction)
    .await?;
    let reserved = reserved_at(transaction, item, None).await?;
    if i64::from(balance_before) - located - reserved + i64::from(input.quantity) < 0 {
        return Err(Failure::Conflict(
            "Not enough unlocated stock for this adjustment",
        ));
    }
    Ok(json!({}))
}

pub(crate) async fn positions(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
) -> Result<Vec<StockPosition>, Failure> {
    Ok(detail(ctx, pool, id).await?.positions)
}

async fn read_positions(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Vec<StockPosition>, sqlx::Error> {
    let sql = "SELECT l.id, CASE WHEN rust_location_path_visible(l.parent_location_id,$2) THEN l.full_code ELSE l.code END, l.active, p.quantity_on_hand, p.quantity_damaged FROM items i
         JOIN inventory_positions p ON p.item_id = i.id
         JOIN storage_locations l ON l.id = p.location_id
         WHERE i.id = $1 AND rust_policy_visible(l.access_policy_id,$2,false) AND p.quantity_on_hand <> 0
         ORDER BY l.full_code, l.id".to_string();
    let rows: Vec<(Uuid, String, bool, i32, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_all(connection)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(location_id, full_code, location_active, quantity, damaged)| StockPosition {
                location_id,
                full_code,
                location_active,
                quantity,
                damaged,
            },
        )
        .collect())
}

pub(crate) async fn retire_in(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    let active_custody:bool=sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM asset_instances WHERE item_id=$1 AND active
        AND availability_status IN ('reserved','staged','in_custody','in_field','returned_pending_check','in_transit'))
        OR EXISTS (SELECT 1 FROM stock_reservations WHERE item_id=$1 AND status IN ('active','partially_released'))")
        .bind(id).fetch_one(&mut **transaction).await?;
    if active_custody {
        return Err(Failure::Conflict(
            "Resolve the item's reservations and custody before retiring it",
        ));
    }

    let open_transfer: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM inventory_transfer_lines line
         JOIN inventory_transfers t ON t.id = line.transfer_id
         WHERE line.item_id = $1 AND t.status NOT IN ('received', 'cancelled'))",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    if open_transfer {
        return Err(Failure::Conflict(
            "Complete or cancel open transfers before retiring the item",
        ));
    }
    let open_order: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM order_lines line JOIN orders o ON o.id = line.order_id
         WHERE line.item_id = $1 AND o.status NOT IN ('closed', 'cancelled'))",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    if open_order {
        return Err(Failure::Conflict(
            "Complete or cancel open orders before retiring this item",
        ));
    }
    let open_purchase: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM purchase_order_lines line JOIN purchase_orders p ON p.id = line.purchase_order_id
         WHERE line.item_id = $1 AND p.status IN ('draft','ordered','partially_received'))",
    ).bind(id).fetch_one(&mut **transaction).await?;
    if open_purchase {
        return Err(Failure::Conflict(
            "Complete or cancel pending purchases before retiring the item",
        ));
    }
    let now = timestamp(transaction).await?;
    sqlx::query("UPDATE items SET active = false, updated_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut **transaction)
        .await?;
    catalog_changed(ctx, transaction, "items", id, "deleted", now).await?;
    Ok(())
}

pub(crate) async fn reserved_at(
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Option<Uuid>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(reserved_quantity - released_quantity), 0)
         FROM stock_reservations WHERE item_id = $1 AND location_id IS NOT DISTINCT FROM $2
           AND status IN ('active','partially_released')",
    )
    .bind(item)
    .bind(location)
    .fetch_one(&mut **transaction)
    .await
}
