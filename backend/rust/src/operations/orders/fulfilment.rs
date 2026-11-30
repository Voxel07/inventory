use std::collections::{BTreeMap, BTreeSet};

use crate::operations::contracts::{
    InventoryOrder, ItemQuantity, OrderDraftUpdate, OrderInput, OrderKind, OrderLine, Role,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use super::reconciliation::{self, Reconciliation};
use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    kernel::Failure, kernel::commands, kernel::timestamp, kernel::validated_text, stock::levels,
    storage::locations,
};

const COLUMNS: &str = "o.id, o.kind, COALESCE(o.name, o.order_code, ''), o.purpose, o.order_code,
    o.event_occurrence_id, o.faction_id, o.status,
    (SELECT COALESCE(MAX(h.id), 0) FROM order_history h WHERE h.order_id = o.id) AS revision,
    (SELECT COALESCE(jsonb_agg(jsonb_build_object(
        'id', line.id, 'itemId', i.id, 'itemName', i.name, 'requested', line.requested_quantity,
        'prepared', line.prepared_quantity, 'pickedUp', line.handed_over_quantity,
        'receivedBack', line.returned_quantity, 'consumed', line.consumed_quantity,
        'damaged', line.damaged_quantity, 'writtenOff', line.written_off_quantity, 'missing', line.missing_quantity
    ) ORDER BY line.line_number), '[]')
     FROM order_lines line JOIN items i ON i.id = line.item_id
     WHERE line.order_id = o.id AND line.requested_quantity > 0) AS lines";

const VISIBLE: &str = "NOT EXISTS (
        SELECT 1 FROM order_lines line JOIN items i ON i.id=line.item_id
        WHERE line.order_id=o.id AND line.requested_quantity>0
          AND NOT rust_policy_visible(i.access_policy_id,$3,false))";

type OrderRow = (
    Uuid,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    Option<Uuid>,
    String,
    i64,
    Json<Vec<OrderLine>>,
);
type Allocation = (Uuid, Option<Uuid>, Option<Uuid>, Option<Uuid>, i32);

fn from_row(
    (id, kind, name, purpose, code, event_id, faction_id, status, revision, lines): OrderRow,
) -> InventoryOrder {
    let kind = if kind == "faction" {
        OrderKind::Faction
    } else {
        OrderKind::General
    };
    InventoryOrder {
        id,
        kind,
        name,
        purpose,
        code,
        event_id,
        faction_id,
        status,
        revision,
        lines: lines.0,
    }
}

pub(crate) async fn get(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<InventoryOrder, Failure> {
    let mut connection = pool.acquire().await?;
    read(ctx, &mut connection, id).await
}

async fn read(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<InventoryOrder, Failure> {
    let sql = format!(
        "SELECT {COLUMNS} FROM orders o WHERE o.id = $1 AND {VISIBLE} AND ($2 OR o.kind='faction')"
    );
    let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor.account.role != Role::FactionLeader)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(from_row(row))
}

fn validated_lines(
    lines: Vec<ItemQuantity>,
    allow_empty: bool,
) -> Result<Vec<ItemQuantity>, Failure> {
    if lines.len() > 2000 || (!allow_empty && lines.is_empty()) {
        return Err(Failure::Invalid(
            "Include between 1 and 2000 order lines".into(),
        ));
    }
    let mut items = BTreeSet::new();
    for line in &lines {
        if line.quantity < 0 || !items.insert(line.item_id) {
            return Err(Failure::Invalid(
                "Include each item once with a nonnegative quantity".into(),
            ));
        }
    }
    Ok(lines.into_iter().filter(|line| line.quantity > 0).collect())
}

type DraftLine = (Uuid, i32, Option<Uuid>);

async fn draft_lines(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    items: Vec<ItemQuantity>,
    kits: &BTreeMap<Uuid, i32>,
) -> Result<Vec<DraftLine>, Failure> {
    let mut lines: Vec<_> = items
        .into_iter()
        .map(|line| (line.item_id, line.quantity, None))
        .collect();
    for (&kit, &count) in kits {
        if count <= 0 {
            continue;
        }
        let scope = crate::operations::catalog::assemblies::accessible("$2");
        let sql = format!("SELECT a.id FROM assemblies a WHERE a.id=$1 AND {scope} FOR SHARE");
        sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
            .bind(kit)
            .bind(ctx.actor_id())
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
        let parts: Vec<(Uuid, i32)> = sqlx::query_as(
            "SELECT item_id,quantity FROM assembly_items
            WHERE assembly_id=$1 ORDER BY item_id",
        )
        .bind(kit)
        .fetch_all(&mut **tx)
        .await?;
        for (item, per_kit) in parts {
            let quantity = per_kit
                .checked_mul(count)
                .ok_or_else(|| Failure::Invalid("Assembly quantity is too large".into()))?;
            lines.push((item, quantity, Some(kit)));
        }
    }
    let mut totals = BTreeMap::<Uuid, i32>::new();
    for &(item, quantity, _) in &lines {
        let total = totals.entry(item).or_default();
        *total = total
            .checked_add(quantity)
            .ok_or_else(|| Failure::Invalid("Total requested quantity is too large".into()))?;
    }
    if lines.len() > 2000 {
        return Err(Failure::Invalid(
            "An order can contain up to 2000 lines".into(),
        ));
    }
    for item in totals.keys() {
        levels::lock_order_item(tx, *item).await?;
    }
    Ok(lines)
}

async fn require_order_write(
    ctx: &Ctx,
    connection: &mut PgConnection,
    faction: Option<Uuid>,
) -> Result<(), Failure> {
    let actor = ctx.actor.clone();
    if actor.account.role >= Role::WarehouseCrew {
        return Ok(());
    }
    let Some(faction) = faction else {
        return actor.require(Role::Ash);
    };
    let key: Option<String> =
        sqlx::query_scalar("SELECT upper(event_type)||':'||lower(slug) FROM factions WHERE id=$1")
            .bind(faction)
            .fetch_optional(connection)
            .await?;
    if !key.is_some_and(|key| actor.account.factions.contains(&key)) {
        return Err(Failure::Forbidden(
            "Your account cannot change orders for this faction",
        ));
    }
    Ok(())
}

async fn require_existing_order_write(
    ctx: &Ctx,
    connection: &mut PgConnection,
    order: &InventoryOrder,
) -> Result<(), Failure> {
    let actor = ctx.actor.clone();
    if order.kind == OrderKind::General && actor.account.role < Role::WarehouseCrew {
        actor.require(Role::Ash)?;
        let creator: Uuid = sqlx::query_scalar("SELECT created_by FROM orders WHERE id=$1")
            .bind(order.id)
            .fetch_one(connection)
            .await?;
        if creator != actor.account.id {
            return Err(Failure::Forbidden(
                "Only the owner or a warehouse worker may change this order",
            ));
        }
        return Ok(());
    }
    require_order_write(ctx, connection, order.faction_id).await
}

fn require_transition(ctx: &Ctx, current: &str, target: &str) -> Result<(), Failure> {
    let actor = ctx.actor.clone();
    match (current, target) {
        ("draft", "submitted" | "cancelled") | ("submitted", "draft" | "cancelled") => Ok(()),
        ("ready", "picked_up") => actor.require(Role::Ash),
        _ => actor.require(Role::WarehouseCrew),
    }
}

#[derive(Default, Serialize)]
pub(crate) struct OrderMetadata {
    pub(crate) notes: Option<String>,
    pub(crate) collector_name: Option<String>,
    pub(crate) pickup_location: Option<Uuid>,
    pub(crate) pickup_latitude: Option<f64>,
    pub(crate) pickup_longitude: Option<f64>,
    pub(crate) requested_pickup_date: Option<i64>,
    pub(crate) requested_assemblies: BTreeMap<Uuid, i32>,
    pub(crate) item_requests: Option<Vec<crate::operations::orders::item_requests::Draft>>,
}

impl OrderMetadata {
    async fn save(self, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), Failure> {
        if self
            .pickup_latitude
            .is_some_and(|n| !(-90.0..=90.0).contains(&n))
            || self
                .pickup_longitude
                .is_some_and(|n| !(-180.0..=180.0).contains(&n))
        {
            return Err(Failure::Invalid("Invalid pickup coordinates".into()));
        }
        if let Some(location) = self.pickup_location {
            locations::lock_active(tx, location).await?;
        }
        let notes = self
            .notes
            .as_deref()
            .map(|note| crate::operations::kernel::optional_note(note, 255, "Order notes"))
            .transpose()?
            .flatten();
        let collector = self
            .collector_name
            .as_deref()
            .map(|name| crate::operations::kernel::optional_note(name, 255, "Collector name"))
            .transpose()?
            .flatten();
        sqlx::query("UPDATE orders SET notes=coalesce($2,notes),collector_name=coalesce($3,collector_name),
            pickup_location_id=coalesce($4,pickup_location_id),pickup_latitude=coalesce($5,pickup_latitude),
            pickup_longitude=coalesce($6,pickup_longitude),requested_pickup_date=coalesce($7,requested_pickup_date)
            WHERE id=$1").bind(id).bind(notes).bind(collector).bind(self.pickup_location)
            .bind(self.pickup_latitude).bind(self.pickup_longitude).bind(self.requested_pickup_date).execute(&mut **tx).await?;
        Ok(())
    }
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    input: OrderInput,
    mut metadata: OrderMetadata,
) -> Result<InventoryOrder, Failure> {
    let lines = validated_lines(input.lines, true)?;
    let id = Uuid::new_v4();
    let mut transaction = pool.begin().await?;
    let now = timestamp(&mut transaction).await?;
    let (kind, name, purpose, mut code): (&str, Option<String>, Option<String>, Option<String>) =
        match input.kind {
            OrderKind::General => {
                if input.faction_id.is_some() {
                    return Err(Failure::Invalid(
                        "General orders do not have a faction".into(),
                    ));
                }
                let name =
                    validated_text(input.name.as_deref().unwrap_or_default(), 160, "Order name")?;
                let purpose = validated_text(
                    input.purpose.as_deref().unwrap_or_default(),
                    4000,
                    "Order purpose",
                )?;
                ("general", Some(name), Some(purpose), None)
            }
            OrderKind::Faction => {
                if input.faction_id.is_none() || input.event_id.is_none() {
                    return Err(Failure::Invalid(
                        "A faction order needs an event and a faction".into(),
                    ));
                }
                ("faction", None, None, None)
            }
        };
    require_order_write(ctx, &mut transaction, input.faction_id).await?;
    let key = input.idempotency_key;
    let action = "order.created";
    let payload = json!({"kind":kind,"name":name,"purpose":purpose,"event":input.event_id,"faction":input.faction_id,"lines":lines,"metadata":metadata});
    if let Some(previous) = replay(ctx, &mut transaction, key, action, &payload).await? {
        return Ok(previous);
    }
    if let Some(event) = input.event_id {
        check_event(&mut transaction, event, input.faction_id, now).await?;
    }
    if let (Some(event), Some(faction)) = (input.event_id, input.faction_id) {
        sqlx::query("SELECT id FROM factions WHERE id=$1 FOR UPDATE")
            .bind(faction)
            .execute(&mut *transaction)
            .await?;
        code = Some(
            sqlx::query_scalar(
                "WITH scope AS (SELECT upper(e.event_type) ||
                to_char(to_timestamp(e.start_date / 1000.0) AT TIME ZONE 'UTC','YY') || '-' ||
                upper(regexp_replace(f.slug,'[^a-zA-Z0-9]','','g')) || '-' AS prefix
             FROM event_occurrences e CROSS JOIN factions f WHERE e.id=$1 AND f.id=$2)
             SELECT prefix || CASE WHEN sequence < 10 THEN '0' ELSE '' END || sequence
             FROM scope CROSS JOIN LATERAL (SELECT count(*) + 1 AS sequence FROM orders
                WHERE starts_with(order_code, prefix)) numbered",
            )
            .bind(event)
            .bind(faction)
            .fetch_one(&mut *transaction)
            .await?,
        );
    }
    let lines = draft_lines(ctx, &mut transaction, lines, &metadata.requested_assemblies).await?;
    if lines.is_empty()
        && input.kind == OrderKind::Faction
        && metadata.item_requests.as_ref().is_none_or(Vec::is_empty)
    {
        return Err(Failure::Invalid(
            "Add at least one item or assembly to the order".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO orders (id, kind, name, purpose, order_code, event_occurrence_id, faction_id,
             status, created_by, created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,'draft',$8,$9,$9)",
    )
    .bind(id)
    .bind(kind)
    .bind(name)
    .bind(purpose)
    .bind(code)
    .bind(input.event_id)
    .bind(input.faction_id)
    .bind(ctx.actor_id())
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    for (index, (item, quantity, kit)) in lines.into_iter().enumerate() {
        insert_line(
            &mut transaction,
            id,
            item,
            index as i32 + 1,
            quantity,
            kit,
            now,
        )
        .await?;
    }
    crate::operations::orders::item_requests::replace(
        &mut transaction,
        id,
        metadata.item_requests.take(),
        now,
    )
    .await?;
    metadata.save(&mut transaction, id).await?;
    finish(ctx, transaction, id, key, action, payload, None, now).await
}

async fn insert_line(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    item: Uuid,
    number: i32,
    quantity: i32,
    kit: Option<Uuid>,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO order_lines (id, order_id, item_id, line_number, requested_quantity,
             allocated_quantity, consumed_quantity, damaged_quantity, handed_over_quantity,
             missing_quantity, prepared_quantity, reserved_quantity, returned_quantity,
             written_off_quantity, created_at, updated_at, source_assembly_id)
         VALUES ($1,$2,$3,$4,$5,0,0,0,0,0,0,0,0,0,$6,$6,$7)",
    )
    .bind(Uuid::new_v4())
    .bind(order)
    .bind(item)
    .bind(number)
    .bind(quantity)
    .bind(now)
    .bind(kit)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// CSV uses stable, server-generated command IDs to resume an order from its current status.
pub(crate) async fn imported_order_id(
    ctx: &Ctx,
    connection: &mut sqlx::PgConnection,
    command: Uuid,
    operation: &str,
) -> Result<Option<Uuid>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT (result->>'id')::uuid FROM rust_command_results
         WHERE command_id=$1 AND user_id=$2 AND operation_type=$3",
    )
    .bind(command)
    .bind(ctx.actor_id())
    .bind(operation)
    .fetch_optional(connection)
    .await?)
}

pub(crate) async fn update_draft(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: OrderDraftUpdate,
    mut metadata: OrderMetadata,
    import: bool,
) -> Result<InventoryOrder, Failure> {
    let lines = validated_lines(input.lines, true)?;
    let key = input.idempotency_key;
    let action = "order.draft_updated";
    let mut payload = json!({ "id": id, "name": input.name, "purpose": input.purpose,
        "lines": lines, "expectedRevision": input.expected_revision, "metadata":metadata });
    let mut tx = pool.begin().await?;
    if import {
        commands::lock(&mut tx, key).await?;
    }
    let order = lock(ctx, &mut tx, id).await?;
    require_existing_order_write(ctx, &mut tx, &order).await?;
    if import && let Some(saved) = imported_order_id(ctx, &mut tx, key, action).await? {
        if saved != id {
            return Err(Failure::Conflict(
                "Import command belongs to a different order",
            ));
        }
        return Ok(order);
    }
    if order.status != "draft" && !(order.kind == OrderKind::Faction && order.status == "submitted")
    {
        return Err(Failure::Conflict("Only draft orders can be edited"));
    }
    if order.revision != input.expected_revision {
        return Err(Failure::Conflict(
            "The order changed; reopen it before editing",
        ));
    }
    let (name, purpose) = match order.kind {
        OrderKind::General => (
            Some(validated_text(
                input.name.as_deref().unwrap_or_default(),
                160,
                "Order name",
            )?),
            Some(validated_text(
                input.purpose.as_deref().unwrap_or_default(),
                4000,
                "Order purpose",
            )?),
        ),
        OrderKind::Faction => (None, None),
    };
    let lines = draft_lines(ctx, &mut tx, lines, &metadata.requested_assemblies).await?;
    if order.kind == OrderKind::Faction {
        if lines.is_empty() && metadata.item_requests.as_ref().is_some_and(Vec::is_empty) {
            return Err(Failure::Invalid(
                "Add at least one item or assembly to the order".into(),
            ));
        }
        let before: Json<BTreeMap<Uuid, i32>> = sqlx::query_scalar(
            "SELECT coalesce(
            jsonb_object_agg(item_id,requested_quantity),'{}') FROM order_lines WHERE order_id=$1
            AND source_assembly_id IS NULL AND requested_quantity>0",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let previous_kits: Json<BTreeMap<Uuid,i32>> = sqlx::query_scalar("SELECT coalesce(jsonb_object_agg(assembly,quantity),'{}') FROM (
           SELECT l.source_assembly_id assembly,min(l.requested_quantity/coalesce(c.quantity,1)) quantity
           FROM order_lines l LEFT JOIN assembly_items c ON c.assembly_id=l.source_assembly_id AND c.item_id=l.item_id
           WHERE l.order_id=$1 AND l.source_assembly_id IS NOT NULL AND l.requested_quantity>0 GROUP BY l.source_assembly_id) x")
            .bind(id).fetch_one(&mut *tx).await?;
        let after = lines
            .iter()
            .filter_map(|&(item, quantity, kit)| kit.is_none().then_some((item, quantity)))
            .collect();
        let next_kits = metadata
            .requested_assemblies
            .iter()
            .filter_map(|(&kit, &quantity)| (quantity > 0).then_some((kit, quantity)))
            .collect();
        let (added, removed, changed) = quantity_changes(&before.0, &after);
        let (kits_added, kits_removed, kits_changed) =
            quantity_changes(&previous_kits.0, &next_kits);
        payload["auditDelta"] = json!({"items":after,"assemblies":next_kits,"itemRequests":[],
            "addedItems":added,"removedItems":removed,"changedItems":changed,
            "addedAssemblies":kits_added,"removedAssemblies":kits_removed,"changedAssemblies":kits_changed});
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE orders SET name=$2, purpose=$3, updated_at=$4 WHERE id=$1")
        .bind(id)
        .bind(name)
        .bind(purpose)
        .bind(now)
        .execute(&mut *tx)
        .await?;

    // Released reservations can still reference removed lines.
    sqlx::query("UPDATE order_lines SET requested_quantity=0, updated_at=$2 WHERE order_id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let stored = sqlx::query_as::<_, (Uuid, Option<Uuid>, Uuid)>(
        "SELECT item_id, source_assembly_id, id FROM order_lines WHERE order_id=$1 ORDER BY line_number, id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let mut existing = BTreeMap::new();
    for (item, kit, line) in stored {
        existing.entry((item, kit)).or_insert(line);
    }
    for (index, (item, quantity, kit)) in lines.into_iter().enumerate() {
        let number = index as i32 + 1;
        if let Some(line) = existing.get(&(item, kit)) {
            sqlx::query("UPDATE order_lines SET requested_quantity=$2, line_number=$3 WHERE id=$1")
                .bind(line)
                .bind(quantity)
                .bind(number)
                .execute(&mut *tx)
                .await?;
        } else {
            insert_line(&mut tx, id, item, number, quantity, kit, now).await?;
        }
    }
    crate::operations::orders::item_requests::replace(
        &mut tx,
        id,
        metadata.item_requests.take(),
        now,
    )
    .await?;
    if let Some(delta) = payload.get_mut("auditDelta") {
        delta["itemRequests"] = request_snapshot(&mut tx, id).await?;
    }
    metadata.save(&mut tx, id).await?;
    finish(ctx, tx, id, key, action, payload, Some(&order.status), now).await
}

fn quantity_changes(
    before: &BTreeMap<Uuid, i32>,
    after: &BTreeMap<Uuid, i32>,
) -> (Value, Value, Value) {
    let added: BTreeMap<_, _> = after
        .iter()
        .filter(|(id, _)| !before.contains_key(id))
        .collect();
    let removed: BTreeMap<_, _> = before
        .iter()
        .filter(|(id, _)| !after.contains_key(id))
        .collect();
    let changed: BTreeMap<_, _> = after
        .iter()
        .filter_map(|(id, new)| {
            let old = before.get(id)?;
            (old != new).then_some((id, json!({"before":old,"after":new})))
        })
        .collect();
    (json!(added), json!(removed), json!(changed))
}

async fn check_event(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    faction: Option<Uuid>,
    now: i64,
) -> Result<(), Failure> {
    let event: Option<(String, Option<i64>, String)> = sqlx::query_as(
        "SELECT status, order_deadline, event_type FROM event_occurrences WHERE id = $1 FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await?;
    let (status, deadline, event_type) = event.ok_or(Failure::NotFound)?;
    if status == "completed" || deadline.is_some_and(|deadline| deadline <= now) {
        return Err(Failure::Conflict("This event is closed to new orders"));
    }
    if let Some(faction) = faction {
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM factions WHERE id = $1 AND event_type = $2 AND is_active)",
        ).bind(faction).bind(event_type).fetch_one(&mut **transaction).await?;
        if !matches {
            return Err(Failure::Invalid(
                "Faction must be active for this event type".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn known_status(status: &str) -> bool {
    matches!(
        status,
        "draft"
            | "submitted"
            | "preparing"
            | "ready"
            | "picked_up"
            | "partially_returned"
            | "returned"
            | "closed"
            | "cancelled"
    )
}

pub(crate) async fn transition(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    target: &str,
    key: Uuid,
    metadata: OrderMetadata,
) -> Result<InventoryOrder, Failure> {
    if !known_status(target) {
        return Err(Failure::NotFound);
    }
    let action = "order.transition";
    let payload = json!({"id":id,"target":target,"metadata":metadata});
    let mut transaction = pool.begin().await?;
    if let Some(previous) = replay(ctx, &mut transaction, key, action, &payload).await? {
        return Ok(previous);
    }
    let order = lock(ctx, &mut transaction, id).await?;
    let previous = order.status.as_str();
    require_existing_order_write(ctx, &mut transaction, &order).await?;
    if matches!(target, "partially_returned" | "returned") {
        return Err(Failure::Invalid(
            "Record returns through the return endpoint".into(),
        ));
    }
    require_transition(ctx, previous, target)?;
    if order.kind == OrderKind::General && matches!(target, "draft" | "preparing") {
        return Err(Failure::Conflict(
            "Use preparation to start preparing a general order",
        ));
    }
    let now = timestamp(&mut transaction).await?;
    if matches!(target, "preparing" | "ready" | "picked_up") {
        require_open_event(&mut transaction, order.event_id).await?;
    }
    match (previous, target) {
        ("draft", "submitted") => {
            lock_items(&mut transaction, &order).await?;
            if let Some(event) = order.event_id {
                check_event(&mut transaction, event, order.faction_id, now).await?;
            }
            if order.kind == OrderKind::General && order.lines.is_empty() {
                return Err(Failure::Invalid("Select at least one item".into()));
            }
            notify_offer_owners(ctx, &mut transaction, &order, now).await?;
        }
        ("submitted", "draft" | "preparing") | ("ready", "preparing") => {}
        ("preparing", "ready") => {
            if order.lines.iter().all(|line| line.prepared == 0) {
                return Err(Failure::Conflict(
                    "An order cannot be ready before any items are prepared",
                ));
            }
            save_pickup_point(ctx, &mut transaction, &order, &metadata).await?;
        }
        ("ready", "picked_up") => {
            sqlx::query("UPDATE orders SET collector_name=coalesce($2,collector_name) WHERE id=$1")
                .bind(id)
                .bind(&metadata.collector_name)
                .execute(&mut *transaction)
                .await?;
            pickup(ctx, &mut transaction, &order, key, now).await?;
        }
        ("returned", "closed") => {
            if has_outstanding(&mut transaction, id).await? {
                return Err(Failure::Conflict("Order still has outstanding units"));
            }
        }
        ("preparing", "submitted")
        | ("draft" | "submitted" | "preparing" | "ready", "cancelled") => {
            lock_items(&mut transaction, &order).await?;
            release(&mut transaction, id, "released", now).await?;
            sqlx::query(
                "UPDATE order_lines SET allocated_quantity=0,prepared_quantity=0 WHERE order_id=$1",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        }
        _ => {
            return Err(Failure::Conflict(
                "Order cannot transition from its current status to that stage",
            ));
        }
    }
    sqlx::query(
        "UPDATE orders SET status=$2,updated_at=$3,
            ready_by=CASE WHEN $2='ready' THEN $4 ELSE ready_by END,
            picked_up_by=CASE WHEN $2='picked_up' THEN $4 ELSE picked_up_by END WHERE id=$1",
    )
    .bind(id)
    .bind(target)
    .bind(now)
    .bind(ctx.actor_id())
    .execute(&mut *transaction)
    .await?;
    if matches!(target, "submitted" | "ready") {
        let kind = if order.kind == OrderKind::General {
            "general"
        } else {
            "faction"
        };
        crate::operations::orders::coordination::notify_transition(
            ctx,
            &mut transaction,
            kind,
            id,
            target,
            now,
        )
        .await?;
    }
    if target == "picked_up" && !has_outstanding(&mut transaction, id).await? {
        record_history(
            ctx,
            &mut transaction,
            id,
            None,
            "picked_up",
            metadata.notes.as_deref(),
            Some(previous),
            None,
            now,
        )
        .await?;
        sqlx::query("UPDATE orders SET status='returned',returned_by=$2 WHERE id=$1")
            .bind(id)
            .bind(ctx.actor_id())
            .execute(&mut *transaction)
            .await?;
        return finish(
            ctx,
            transaction,
            id,
            key,
            action,
            payload,
            Some("picked_up"),
            now,
        )
        .await;
    }
    finish(
        ctx,
        transaction,
        id,
        key,
        action,
        payload,
        Some(previous),
        now,
    )
    .await
}

pub(super) async fn has_outstanding(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM order_lines WHERE order_id=$1
        AND handed_over_quantity > returned_quantity + consumed_quantity + damaged_quantity + written_off_quantity)")
        .bind(id).fetch_one(&mut **tx).await
}

async fn require_open_event(
    tx: &mut Transaction<'_, Postgres>,
    event: Option<Uuid>,
) -> Result<(), Failure> {
    if let Some(id) = event {
        let status: String =
            sqlx::query_scalar("SELECT status FROM event_occurrences WHERE id=$1 FOR SHARE")
                .bind(id)
                .fetch_one(&mut **tx)
                .await?;
        if status == "completed" {
            return Err(Failure::Conflict("This event is closed to outbound orders"));
        }
    }
    Ok(())
}

async fn save_pickup_point(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    metadata: &OrderMetadata,
) -> Result<(), Failure> {
    let (location, saved_lat, saved_lon): (Option<Uuid>, Option<f64>, Option<f64>) =
        sqlx::query_as(
            "SELECT pickup_location_id,pickup_latitude,pickup_longitude FROM orders WHERE id=$1",
        )
        .bind(order.id)
        .fetch_one(&mut **tx)
        .await?;
    let group_points = crate::operations::orders::coordination::complete(ctx, tx, order.id).await?;
    let location = metadata.pickup_location.or(location);
    let (mut lat, mut lon) = (saved_lat, saved_lon);
    if let Some(location) = location {
        crate::operations::catalog::items::require_stock_location(tx, location).await?;
        let (location_lat, location_lon): (Option<f64>, Option<f64>) =
            sqlx::query_as("SELECT latitude,longitude FROM storage_locations WHERE id=$1")
                .bind(location)
                .fetch_one(&mut **tx)
                .await?;
        lat = lat.or(location_lat);
        lon = lon.or(location_lon);
    }
    if order.kind == OrderKind::Faction
        && !(group_points
            && metadata.pickup_latitude.is_none()
            && metadata.pickup_longitude.is_none())
    {
        lat = metadata.pickup_latitude.or(lat);
        lon = metadata.pickup_longitude.or(lon);
        if !lat.is_some_and(|n| (-90.0..=90.0).contains(&n))
            || !lon.is_some_and(|n| (-180.0..=180.0).contains(&n))
        {
            return Err(Failure::Invalid(
                "Select an exact pickup point on the map".into(),
            ));
        }
    } else {
        (lat, lon) = (saved_lat, saved_lon);
    }
    sqlx::query("UPDATE orders SET pickup_location_id=$2,pickup_latitude=$3,pickup_longitude=$4 WHERE id=$1")
        .bind(order.id).bind(location).bind(lat).bind(lon).execute(&mut **tx).await?;
    Ok(())
}

async fn notify_offer_owners(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    now: i64,
) -> Result<(), sqlx::Error> {
    let items: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT i.id,i.name FROM order_lines l JOIN items i ON i.id=l.item_id
         WHERE l.order_id=$1 AND l.requested_quantity>0",
    )
    .bind(order.id)
    .fetch_all(&mut **tx)
    .await?;
    let kind = match order.kind {
        OrderKind::General => "general_order",
        OrderKind::Faction => "faction_order",
    };
    let reference = order.code.as_deref().unwrap_or(&order.name);
    notify_item_owners(ctx, tx, &items, kind, &order.id.to_string(), reference, now).await
}

/// Tells owners of publicly usable private items that someone asked for them (once per source and item).
pub(crate) async fn notify_item_owners(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    items: &[(Uuid, String)],
    source_kind: &str,
    scope: &str,
    reference: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    let actor = ctx.actor.clone();
    for (item, name) in items {
        let owner: Option<Uuid> = sqlx::query_scalar(
            "SELECT p.owner_user_id FROM items i JOIN inventory_access_policies p ON p.id=i.access_policy_id AND p.public_use
             WHERE i.id=$1 AND p.owner_user_id<>$2",
        )
        .bind(item)
        .bind(actor.account.id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(owner) = owner else { continue };
        crate::notification::api::offer_requested(
            tx,
            owner,
            format!("{source_kind}:{scope}:{item}"),
            json!({"itemId":item,"itemName":name,"requesterName":actor.account.name,
                "sourceKind":source_kind,"reference":reference,"path":format!("/items/{item}")}),
            now,
        )
        .await?;
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preparation {
    prepared_quantities: Option<BTreeMap<Uuid, i32>>,
    #[serde(default)]
    source_allocations: BTreeMap<Uuid, BTreeMap<Uuid, i32>>,
    #[serde(default)]
    asset_assignments: BTreeMap<Uuid, Vec<Uuid>>,
    #[serde(default)]
    acknowledge_shortages: bool,
    pub(crate) idempotency_key: Option<Uuid>,
    notes: Option<String>,
}

pub(crate) async fn prepare(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    kind: OrderKind,
    input: Preparation,
) -> Result<InventoryOrder, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let key = input.idempotency_key.unwrap_or_else(Uuid::new_v4);
    let action = "order.prepared";
    let payload = json!({"id":id,"preparation":input,"notes":input.notes});
    let mut tx = pool.begin().await?;
    if let Some(prior) = replay(ctx, &mut tx, key, action, &payload).await? {
        return Ok(prior);
    }
    let order = lock(ctx, &mut tx, id).await?;
    if order.kind != kind {
        return Err(Failure::NotFound);
    }
    require_open_event(&mut tx, order.event_id).await?;
    if !matches!(order.status.as_str(), "submitted" | "preparing") {
        return Err(Failure::Conflict("Order must be submitted or preparing"));
    }
    if kind == OrderKind::General && input.prepared_quantities.is_none() {
        return Err(Failure::Invalid("Enter prepared quantities".into()));
    }
    let mut prepared = input.prepared_quantities.unwrap_or_default();
    let ordered: BTreeSet<_> = order.lines.iter().map(|line| line.item_id).collect();
    if prepared
        .keys()
        .chain(input.source_allocations.keys())
        .chain(input.asset_assignments.keys())
        .any(|item| !ordered.contains(item))
    {
        return Err(Failure::Invalid(
            "Preparation must reference ordered items".into(),
        ));
    }
    let mut requested = BTreeMap::new();
    for line in &order.lines {
        *requested.entry(line.item_id).or_insert(0) += line.requested;
    }
    let mut sources = input.source_allocations;
    let mut assets = input.asset_assignments;
    for (item, &qty) in &prepared {
        if !(0..=requested[item]).contains(&qty) {
            return Err(Failure::Invalid(
                "Prepared quantity is outside the requested range".into(),
            ));
        }
    }
    let mut selected_assets = BTreeSet::new();
    for selections in assets.values() {
        if selections.len() > 1000
            || selections
                .iter()
                .any(|asset| !selected_assets.insert(*asset))
        {
            return Err(Failure::Invalid(
                "A serialized asset can only be assigned once".into(),
            ));
        }
    }
    for (item, selected) in &sources {
        if selected.values().any(|&n| n <= 0)
            || selected.values().map(|&n| i64::from(n)).sum::<i64>()
                != i64::from(prepared.get(item).copied().unwrap_or(0))
        {
            return Err(Failure::Invalid(
                "Source quantities must match prepared quantity".into(),
            ));
        }
    }
    lock_items(&mut tx, &order).await?;
    let now = timestamp(&mut tx).await?;
    if order.status == "submitted" {
        sqlx::query("UPDATE orders SET status='preparing' WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        record_history(
            ctx,
            &mut tx,
            id,
            None,
            "preparation_started",
            input.notes.as_deref(),
            Some("submitted"),
            None,
            now,
        )
        .await?;
        // Quarkus announces the start of preparation before the saved preparation itself.
        order_event(
            ctx,
            &mut tx,
            &order,
            "order.preparing",
            "preparing",
            None,
            now,
        )
        .await?;
    }
    release(&mut tx, id, "released", now).await?;
    let allow_shortage = input.acknowledge_shortages && kind == OrderKind::Faction;
    let mut serialized = BTreeSet::new();
    for (item, &requested) in &prepared {
        let (tracking, available): (String, i64) = sqlx::query_as(
            "SELECT i.tracking_mode,s.available FROM items i CROSS JOIN LATERAL rust_item_stock(i.id) s WHERE i.id=$1",
        ).bind(item).fetch_one(&mut *tx).await?;
        if tracking == "serialized" {
            serialized.insert(*item);
            if sources.contains_key(item) {
                return Err(Failure::Invalid(
                    "Serialized preparation selects assets, not quantity positions".into(),
                ));
            }
            let selected = assets.entry(*item).or_default();
            let actual = if allow_shortage {
                i64::from(requested).min(available)
            } else {
                i64::from(requested)
            };
            if i64::from(requested) > available && !allow_shortage {
                return Err(Failure::Conflict(
                    "There is insufficient unreserved stock for this order",
                ));
            }
            if selected.len() as i64 != actual {
                return Err(Failure::Invalid(format!(
                    "Select exactly {actual} serialized assets"
                )));
            }
            // Pop in request order as the selected units are distributed to lines.
            selected.reverse();
        } else if assets
            .get(item)
            .is_some_and(|selected| !selected.is_empty())
        {
            return Err(Failure::Invalid(
                "Asset assignments can only be used with serialized items".into(),
            ));
        }
    }
    if assets
        .iter()
        .any(|(item, selected)| !prepared.contains_key(item) && !selected.is_empty())
    {
        return Err(Failure::Invalid(
            "Asset assignments require a prepared quantity".into(),
        ));
    }
    for line in &order.lines {
        let remaining = prepared.entry(line.item_id).or_default();
        let quantity = (*remaining).min(line.requested);
        *remaining -= quantity;
        let actual = if quantity == 0 {
            0
        } else if serialized.contains(&line.item_id) {
            let selected = assets
                .get_mut(&line.item_id)
                .expect("validated serialized selections");
            let actual = (selected.len() as i32).min(quantity);
            for _ in 0..actual {
                let asset = selected.pop().expect("validated serialized asset count");
                stage_asset(ctx, &mut tx, &order, line, asset, now).await?;
            }
            if actual > 0 {
                reserve(ctx, &mut tx, order.id, line, None, actual, now).await?;
            }
            actual
        } else {
            let selected = sources.get_mut(&line.item_id).map(|sources| {
                let mut left = quantity;
                let mut selected = BTreeMap::new();
                for (&position, available) in sources.iter_mut() {
                    let take = (*available).min(left);
                    if take > 0 {
                        selected.insert(position, take);
                    }
                    left -= take;
                    *available -= take;
                }
                selected
            });
            crate::operations::maintenance::schedules::require_usable(&mut tx, line.item_id, None)
                .await?;
            allocate_line(
                ctx,
                &mut tx,
                id,
                line,
                quantity,
                selected.as_ref(),
                allow_shortage,
                now,
            )
            .await?
        };
        sqlx::query(
            "UPDATE order_lines SET allocated_quantity=$2,reserved_quantity=$2,
             prepared_quantity=$2,updated_at=$3,source_location_id=(
                SELECT location_id FROM stock_reservations WHERE order_line_id=$1 AND status='active'
                  AND location_id IS NOT NULL ORDER BY created_at,id LIMIT 1) WHERE id=$1",
        )
        .bind(line.id)
        .bind(actual)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE orders SET prepared_by=$2,updated_at=$3 WHERE id=$1")
        .bind(id)
        .bind(ctx.actor_id())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    finish(ctx, tx, id, key, action, payload, Some("preparing"), now).await
}

async fn allocate_line(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    line: &OrderLine,
    requested: i32,
    selected: Option<&BTreeMap<Uuid, i32>>,
    allow_shortage: bool,
    now: i64,
) -> Result<i32, Failure> {
    let (tracking, on_hand, available): (String, i64, i64) = sqlx::query_as(
        "SELECT i.tracking_mode,s.on_hand,s.available FROM items i CROSS JOIN LATERAL rust_item_stock(i.id) s WHERE i.id=$1",
    ).bind(line.item_id).fetch_one(&mut **tx).await?;
    let available = available.clamp(0, i64::from(requested)) as i32;
    let positions: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
        "SELECT p.id,p.location_id,f.available FROM rust_fefo_positions($1) f
         JOIN inventory_positions p ON p.id=f.position_id
         JOIN storage_locations l ON l.id=p.location_id JOIN items i ON i.id=p.item_id
         LEFT JOIN inventory_lots lot ON lot.id=p.lot_id
         WHERE p.item_id=$1 AND (i.tracking_mode<>'lot_tracked' OR p.lot_id IS NOT NULL) AND l.active
           AND (l.access_policy_id IS NULL OR i.access_policy_id IS NOT NULL)
           AND rust_policy_visible(l.access_policy_id,$2,true)
         ORDER BY lot.expiry_date NULLS LAST,l.full_code,p.id",
    )
    .bind(line.item_id)
    .bind(ctx.actor_id())
    .fetch_all(&mut **tx)
    .await?;
    if let Some(sources) = selected {
        if sources.values().any(|&qty| qty <= 0)
            || sources.values().map(|&qty| i64::from(qty)).sum::<i64>() != i64::from(requested)
        {
            return Err(Failure::Invalid(
                "Source quantities must match prepared quantity".into(),
            ));
        }
        if sources
            .keys()
            .any(|location| !positions.iter().any(|entry| entry.0 == *location))
        {
            return Err(Failure::Invalid(
                "Source location has no stock for this item".into(),
            ));
        }
    }
    let mut left = available;
    for (position, location, quantity) in positions {
        let wanted = selected.map_or(left, |sources| sources.get(&position).copied().unwrap_or(0));
        if wanted == 0 {
            continue;
        }
        locations::lock_for_catalog(ctx, tx, location, true).await?;
        let take = quantity.clamp(0, i64::from(wanted.min(left))) as i32;
        if take > 0 {
            reserve(ctx, tx, order, line, Some((position, location)), take, now).await?;
            left -= take;
        }
    }
    if left > 0 && selected.is_none() && tracking == "bulk" {
        let located: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(quantity_on_hand),0)
            FROM inventory_positions WHERE item_id=$1",
        )
        .bind(line.item_id)
        .fetch_one(&mut **tx)
        .await?;
        let held = levels::reserved_at(tx, line.item_id, None).await?;
        let take = (on_hand - located - held).clamp(0, i64::from(left)) as i32;
        if take > 0 {
            reserve(ctx, tx, order, line, None, take, now).await?;
            left -= take;
        }
    }
    let actual = available - left;
    if actual < requested && (!allow_shortage || selected.is_some()) {
        return Err(Failure::Conflict(
            "There is insufficient unreserved stock for this order",
        ));
    }
    Ok(actual)
}

async fn stage_asset(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    line: &OrderLine,
    asset: Uuid,
    now: i64,
) -> Result<(), Failure> {
    let (ready, location): (bool, Option<Uuid>) = sqlx::query_as(
        "SELECT availability_status='available' AND condition_status NOT IN ('damaged','unsafe','lost'),
            current_location_id FROM asset_instances WHERE id=$1 AND item_id=$2 AND active FOR UPDATE",
    ).bind(asset).bind(line.item_id).fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)?;
    if !ready {
        return Err(Failure::Conflict("The selected asset is not available"));
    }
    if let Some(location) = location {
        locations::lock_for_catalog(ctx, tx, location, true).await?;
    }
    crate::operations::maintenance::schedules::require_usable(tx, line.item_id, Some(asset))
        .await?;
    sqlx::query("INSERT INTO order_line_asset_assignments(id,order_id,order_line_id,asset_instance_id,reconciled,created_at,updated_at)
        VALUES($1,$2,$3,$4,false,$5,$5)")
        .bind(Uuid::new_v4()).bind(order.id).bind(line.id).bind(asset).bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "UPDATE asset_instances SET availability_status='staged',current_custodian_id=NULL,
        version=version+1,updated_at=$2 WHERE id=$1",
    )
    .bind(asset)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn reserve(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    order: Uuid,
    line: &OrderLine,
    position: Option<(Uuid, Uuid)>,
    quantity: i32,
    now: i64,
) -> Result<(), sqlx::Error> {
    let (position_id, location) = position
        .map(|(position, location)| (Some(position), Some(location)))
        .unwrap_or((None, None));
    sqlx::query(
        "INSERT INTO stock_reservations (id, position_id, location_id, order_id, item_id, order_line_id,
             created_by, requested_quantity, reserved_quantity, released_quantity, status, active_asset_key, version,
             created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,0,'active','ACTIVE',0,$10,$10)",
    )
    .bind(Uuid::new_v4()).bind(position_id).bind(location).bind(order).bind(line.item_id).bind(line.id)
    .bind(ctx.actor_id()).bind(line.requested).bind(quantity).bind(now).execute(&mut **transaction).await?;
    Ok(())
}

async fn release(
    transaction: &mut Transaction<'_, Postgres>,
    order: Uuid,
    status: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    if status == "released" {
        sqlx::query("UPDATE asset_instances a SET availability_status='available',current_custodian_id=NULL,
            version=version+1,updated_at=$2 FROM order_line_asset_assignments x
            WHERE x.order_id=$1 AND x.asset_instance_id=a.id AND a.availability_status IN ('staged','reserved')")
            .bind(order).bind(now).execute(&mut **transaction).await?;
        sqlx::query("DELETE FROM order_line_asset_assignments WHERE order_id=$1")
            .bind(order)
            .execute(&mut **transaction)
            .await?;
    }
    sqlx::query(
        "UPDATE stock_reservations SET status = $2, released_quantity = reserved_quantity, active_asset_key = NULL,
             released_at = $3, updated_at = $3, version = version + 1
         WHERE order_id = $1 AND status IN ('active', 'partially_released')",
    )
    .bind(order)
    .bind(status)
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "UPDATE order_lines SET reserved_quantity = 0, updated_at = $2 WHERE order_id = $1",
    )
    .bind(order)
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

pub(super) struct OrderMovement {
    pub(super) label: String,
    pub(super) actor: Uuid,
    pub(super) pickup: Option<Uuid>,
    event: Option<Uuid>,
    event_type: Option<String>,
    faction: Option<String>,
}

impl OrderMovement {
    pub(super) async fn load(
        ctx: &Ctx,
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Self, sqlx::Error> {
        let (label, pickup, creator, event, event_type, faction):
            (String, Option<Uuid>, Option<Uuid>, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT coalesce(o.order_code,o.name),o.pickup_location_id,
                CASE WHEN o.kind='general' THEN o.created_by END,o.event_occurrence_id,e.event_type,coalesce(f.name,'General order')
             FROM orders o LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id LEFT JOIN factions f ON f.id=o.faction_id
             WHERE o.id=$1",
        ).bind(id).fetch_one(&mut **tx).await?;
        Ok(Self {
            label,
            actor: creator.unwrap_or_else(|| ctx.actor_id()),
            pickup,
            event,
            event_type,
            faction,
        })
    }

    pub(super) async fn book(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        movement: Movement<'_>,
        command: Uuid,
    ) -> Result<(), sqlx::Error> {
        let item = movement.item;
        let capture_after = movement.availability_after.is_none();
        let id = ledger::record(
            tx,
            &Movement {
                event_occurrence: self.event,
                event_type: self.event_type.as_deref(),
                faction: self.faction.as_deref(),
                client_command: Some(command),
                ..movement
            },
        )
        .await?;
        if capture_after {
            let after = ledger::available(tx, item).await?;
            ledger::set_availability_after(tx, id, after).await?;
        }
        Ok(())
    }
}

async fn pickup(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    key: Uuid,
    now: i64,
) -> Result<(), Failure> {
    lock_items(transaction, order).await?;
    let allocations: Vec<Allocation> = sqlx::query_as(
        "SELECT r.order_line_id,r.position_id,r.location_id,p.lot_id,r.reserved_quantity-r.released_quantity
         FROM stock_reservations r LEFT JOIN inventory_positions p ON p.id=r.position_id
         WHERE r.order_id=$1 AND r.status IN ('active','partially_released') ORDER BY r.order_line_id,r.location_id,r.position_id",
    ).bind(order.id).fetch_all(&mut **transaction).await?;
    for location in allocations
        .iter()
        .filter_map(|allocation| allocation.2)
        .collect::<BTreeSet<_>>()
    {
        match locations::lock_active(transaction, location).await {
            Ok(_) => {}
            Err(Failure::NotFound) => {
                locations::lock_for_catalog(ctx, transaction, location, true).await?;
            }
            Err(error) => return Err(error),
        }
    }
    release(transaction, order.id, "converted_to_custody", now).await?;
    let handover = record_handover(ctx, transaction, order.id, "checkout", key, None, now).await?;
    let context = OrderMovement::load(ctx, transaction, order.id).await?;
    let reason = format!("Order pickup {}", context.label);
    let mut prepared_by_item = BTreeMap::<Uuid, i32>::new();
    for line in &order.lines {
        *prepared_by_item.entry(line.item_id).or_default() += line.prepared;
    }
    for line in order.lines.iter().filter(|line| line.prepared > 0) {
        crate::operations::maintenance::schedules::require_usable(transaction, line.item_id, None)
            .await?;
        let (serialized, consumable, home): (bool, bool, Option<Uuid>) = sqlx::query_as(
            "SELECT tracking_mode='serialized',inventory_role='consumable',storage_location_id FROM items WHERE id=$1",
        ).bind(line.item_id).fetch_one(&mut **transaction).await?;
        if serialized {
            let assets: Vec<(Uuid, Option<Uuid>, bool)> = sqlx::query_as(
                "SELECT a.id,a.current_location_id,a.active AND a.availability_status='staged'
                   AND a.condition_status NOT IN ('damaged','unsafe','lost')
                 FROM order_line_asset_assignments x JOIN asset_instances a ON a.id=x.asset_instance_id
                 WHERE x.order_line_id=$1 AND NOT x.reconciled ORDER BY a.id FOR UPDATE OF a",
            ).bind(line.id).fetch_all(&mut **transaction).await?;
            if assets.len() != line.prepared as usize || assets.iter().any(|asset| !asset.2) {
                return Err(Failure::Conflict(
                    "Serialized asset assignments for this order are incomplete or unavailable",
                ));
            }
            for (asset, source, _) in assets {
                if let Some(location) = source.or(home) {
                    locations::lock_for_catalog(ctx, transaction, location, true).await?;
                }
                crate::operations::maintenance::schedules::require_usable(
                    transaction,
                    line.item_id,
                    Some(asset),
                )
                .await?;
                let before = ledger::available(transaction, line.item_id).await?;
                sqlx::query("UPDATE asset_instances SET availability_status='in_field',current_location_id=$2,
                    current_custodian_id=NULL,version=version+1,updated_at=$3 WHERE id=$1")
                    .bind(asset).bind(context.pickup).bind(now).execute(&mut **transaction).await?;
                context
                    .book(
                        transaction,
                        Movement {
                            asset: Some(asset),
                            order: Some(order.id),
                            source: source.or(home),
                            destination: context.pickup,
                            reason: Some(&reason),
                            availability_before: Some(before),
                            ..Movement::new(line.item_id, "checkout", 1, context.actor, now)
                        },
                        key,
                    )
                    .await?;
                handover_line(transaction, handover, line, Some(asset), 1, None, now).await?;
            }
        } else {
            let portions: Vec<_> = allocations
                .iter()
                .filter(|allocation| allocation.0 == line.id)
                .collect();
            if portions
                .iter()
                .map(|allocation| i64::from(allocation.4))
                .sum::<i64>()
                != i64::from(line.prepared)
            {
                return Err(Failure::Conflict(
                    "The order has incomplete stock reservations",
                ));
            }
            for (_, position, location, lot, quantity) in portions {
                let before = ledger::available(transaction, line.item_id).await?;
                let mut positions = None;
                if let (Some(position), Some(location)) = (*position, *location) {
                    let debited = ledger::apply_position(
                        transaction,
                        line.item_id,
                        location,
                        *lot,
                        -*quantity,
                        now,
                    )
                    .await?;
                    if debited != position {
                        return Err(Failure::Conflict(
                            "Prepared source allocations changed; prepare the order again",
                        ));
                    }
                    positions = Some(json!({ (position.to_string()): -*quantity }));
                }
                // Quarkus samples availability after checkout before the order's reservations are released.
                let after = (before - *quantity)
                    .saturating_sub(prepared_by_item[&line.item_id])
                    .max(0);
                context
                    .book(
                        transaction,
                        Movement {
                            order: Some(order.id),
                            source: *location,
                            destination: context.pickup,
                            lot: *lot,
                            position_quantities: positions,
                            reason: Some(&reason),
                            availability_before: Some(before),
                            availability_after: Some(after),
                            ..Movement::new(line.item_id, "checkout", *quantity, context.actor, now)
                        },
                        key,
                    )
                    .await?;
                if consumable {
                    context
                        .book(
                            transaction,
                            Movement {
                                order: Some(order.id),
                                source: context.pickup,
                                lot: *lot,
                                reason: Some(&reason),
                                availability_before: Some(after),
                                availability_after: Some(after),
                                ..Movement::new(
                                    line.item_id,
                                    "consumed",
                                    *quantity,
                                    context.actor,
                                    now,
                                )
                            },
                            key,
                        )
                        .await?;
                }
            }
            handover_line(transaction, handover, line, None, line.prepared, None, now).await?;
        }
        if consumable {
            record_reconciliation(
                ctx,
                transaction,
                order.id,
                line,
                None,
                "consumed",
                line.prepared,
                key,
                Some("Consumed at pickup"),
                now,
            )
            .await?;
        }
        sqlx::query("UPDATE order_lines SET handed_over_quantity=prepared_quantity,
            consumed_quantity=CASE WHEN $2 THEN prepared_quantity ELSE 0 END,updated_at=$3 WHERE id=$1")
            .bind(line.id).bind(consumable).bind(now).execute(&mut **transaction).await?;
    }
    Ok(())
}

pub(crate) async fn receive(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    kind: OrderKind,
    input: Reconciliation,
) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let key = input.idempotency_key.unwrap_or_else(Uuid::new_v4);
    let action = "order.returned";
    let payload =
        json!({"id":id,"kind":kind,"lines":input.lines,"assets":input.assets,"notes":input.notes});
    let mut tx = pool.begin().await?;
    if replay(ctx, &mut tx, key, action, &payload).await?.is_some() {
        return Ok(());
    }
    let order = lock(ctx, &mut tx, id).await?;
    if order.kind != kind {
        return Err(Failure::NotFound);
    }
    let now = timestamp(&mut tx).await?;
    reconciliation::apply(ctx, &mut tx, &order, input, key, now).await?;
    finish(ctx, tx, id, key, action, payload, Some(&order.status), now).await?;
    Ok(())
}

pub(crate) async fn return_all(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    key: Uuid,
) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    let action = "order.return_all";
    let note = "Full order return";
    let payload = json!({"id":id,"notes":note});
    if replay(ctx, &mut tx, key, action, &payload).await?.is_some() {
        return Ok(());
    }
    let order = lock(ctx, &mut tx, id).await?;
    if order.kind != OrderKind::Faction {
        return Err(Failure::NotFound);
    }
    let input = reconciliation::full_return(&mut tx, &order, note).await?;
    let now = timestamp(&mut tx).await?;
    reconciliation::apply(ctx, &mut tx, &order, input, key, now).await?;
    finish(ctx, tx, id, key, action, payload, Some(&order.status), now).await?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Restock {
    quantities: BTreeMap<Uuid, i32>,
    location_id: Option<Uuid>,
    idempotency_key: Option<Uuid>,
    notes: Option<String>,
}

pub(crate) async fn restock(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    kind: OrderKind,
    input: Restock,
) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let key = input.idempotency_key.unwrap_or_else(Uuid::new_v4);
    let mut tx = pool.begin().await?;
    let action = "order.restocked";
    let payload = json!({"id":id,"input":input,"notes":input.notes});
    if replay(ctx, &mut tx, key, action, &payload).await?.is_some() {
        return Ok(());
    }
    let order = lock(ctx, &mut tx, id).await?;
    if order.kind != kind {
        return Err(Failure::NotFound);
    }
    if !matches!(
        order.status.as_str(),
        "picked_up" | "partially_returned" | "returned" | "closed"
    ) {
        return Err(Failure::Conflict(
            "Consumables can be restocked once the order is picked up",
        ));
    }
    if input.quantities.is_empty() || input.quantities.values().any(|&n| n <= 0) {
        return Err(Failure::Invalid(
            "Enter positive unused quantities to restock".into(),
        ));
    }
    let now = timestamp(&mut tx).await?;
    let notes = crate::operations::kernel::optional_note(
        input.notes.as_deref().unwrap_or_default(),
        255,
        "Restock notes",
    )?;
    let handover = record_handover(ctx, &mut tx, id, "checkin", key, notes.as_deref(), now).await?;
    let context = OrderMovement::load(ctx, &mut tx, id).await?;
    let reason = format!("Unused consumable restocked {}", context.label);
    for (item, quantity) in input.quantities {
        levels::lock_order_item(&mut tx, item).await?;
        let (consumable, requires_lot, home, private): (bool, bool, Option<Uuid>, bool) =
            sqlx::query_as(
                "SELECT inventory_role='consumable',tracking_mode='lot_tracked',
                coalesce(return_location_id,storage_location_id),access_policy_id IS NOT NULL
             FROM items WHERE id=$1",
            )
            .bind(item)
            .fetch_one(&mut *tx)
            .await?;
        if !consumable {
            return Err(Failure::Invalid(
                "Only unused consumables can be restocked".into(),
            ));
        }
        let relevant: Vec<_> = order
            .lines
            .iter()
            .filter(|line| line.item_id == item && line.consumed > 0)
            .collect();
        if relevant
            .iter()
            .map(|line| i64::from(line.consumed))
            .sum::<i64>()
            < i64::from(quantity)
        {
            return Err(Failure::Invalid(
                "Restock quantity exceeds consumed units on this order".into(),
            ));
        }
        let location = input.location_id.or(home);
        if let Some(location) = location {
            reconciliation::lock_destination(ctx, &mut tx, location, private).await?;
        }
        let before = ledger::available(&mut tx, item).await?;
        let allocation =
            ledger::settle_order_issue(&mut tx, id, item, quantity, location, requires_lot, now)
                .await?;
        context
            .book(
                &mut tx,
                Movement {
                    order: Some(id),
                    source: context.pickup,
                    destination: location,
                    related: Some(("restock", id)),
                    reason: Some(&reason),
                    notes: notes.as_deref(),
                    availability_before: Some(before),
                    issue_quantities: Some(json!(allocation.issues)),
                    position_quantities: Some(json!(allocation.positions)),
                    ..Movement::new(item, "checkin", quantity, ctx.actor_id(), now)
                },
                key,
            )
            .await?;
        let after = ledger::available(&mut tx, item).await?;
        context
            .book(
                &mut tx,
                Movement {
                    order: Some(id),
                    related: Some(("restock", id)),
                    reason: Some(&reason),
                    notes: notes.as_deref(),
                    availability_before: Some(after),
                    ..Movement::new(item, "consumed", -quantity, ctx.actor_id(), now)
                },
                key,
            )
            .await?;
        let mut remaining = quantity;
        for line in relevant {
            let take = remaining.min(line.consumed);
            if take == 0 {
                break;
            }
            sqlx::query("UPDATE order_lines SET consumed_quantity=consumed_quantity-$2,returned_quantity=returned_quantity+$2,
            updated_at=$3 WHERE id=$1").bind(line.id).bind(take).bind(now).execute(&mut *tx).await?;
            record_reconciliation(
                ctx,
                &mut tx,
                id,
                line,
                None,
                "returned_good",
                take,
                key,
                Some(notes.as_deref().unwrap_or("Unused consumable restocked")),
                now,
            )
            .await?;
            handover_line(&mut tx, handover, line, None, take, notes.as_deref(), now).await?;
            remaining -= take;
        }
    }
    finish(ctx, tx, id, key, action, payload, Some(&order.status), now).await?;
    Ok(())
}

pub(super) async fn record_handover(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    kind: &str,
    key: Uuid,
    notes: Option<&str>,
    now: i64,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let direction = if kind == "checkout" { "OUT" } else { "IN" };
    let suffix = format!(
        "-{direction}-{}",
        id.simple().to_string()[..8].to_uppercase()
    );
    sqlx::query(
        "INSERT INTO custody_handovers(id,order_id,marshal_id,collector_name,location_id,
            handover_code,handover_type,condition_confirmed,idempotency_key,notes,occurred_at,created_at,updated_at)
         SELECT $1,o.id,$3,coalesce(nullif(btrim(o.collector_name),''),f.name,u.name),o.pickup_location_id,
            coalesce(o.order_code,o.name)||$4,$5,false,$6,$7,$8,$8,$8
         FROM orders o JOIN app_users u ON u.id=o.created_by LEFT JOIN factions f ON f.id=o.faction_id WHERE o.id=$2",
    ).bind(id).bind(order).bind(ctx.actor_id()).bind(suffix).bind(kind).bind(key).bind(notes).bind(now)
        .execute(&mut **tx).await?;
    Ok(id)
}

pub(super) async fn handover_line(
    tx: &mut Transaction<'_, Postgres>,
    handover: Uuid,
    line: &OrderLine,
    asset: Option<Uuid>,
    quantity: i32,
    notes: Option<&str>,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO custody_handover_lines (id,handover_id,item_id,order_line_id,quantity,condition_notes,created_at,updated_at,asset_instance_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$7,$8)",
    ).bind(Uuid::new_v4()).bind(handover).bind(line.item_id).bind(line.id).bind(quantity).bind(notes).bind(now).bind(asset)
        .execute(&mut **tx).await?;
    Ok(())
}

pub(super) async fn record_reconciliation(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    line: &OrderLine,
    asset: Option<Uuid>,
    outcome: &str,
    quantity: i32,
    key: Uuid,
    notes: Option<&str>,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO return_reconciliations (id,order_id,item_id,order_line_id,recorded_by,
        quantity,outcome,idempotency_key,notes,created_at,updated_at,asset_instance_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$10,$11)")
        .bind(Uuid::new_v4()).bind(order).bind(line.item_id).bind(line.id).bind(ctx.actor_id())
        .bind(quantity).bind(outcome).bind(key).bind(notes).bind(now).bind(asset).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn lock(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<InventoryOrder, Failure> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM orders WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(Failure::NotFound)?;
    read(ctx, transaction, id).await
}

pub(super) async fn lock_items(
    transaction: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
) -> Result<(), Failure> {
    for id in order
        .lines
        .iter()
        .map(|line| line.item_id)
        .collect::<BTreeSet<_>>()
    {
        levels::lock_order_item(transaction, id).await?;
    }
    Ok(())
}

async fn replay(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    key: Uuid,
    action: &str,
    payload: &Value,
) -> Result<Option<InventoryOrder>, Failure> {
    commands::lock(transaction, key).await?;
    let prior: Option<InventoryOrder> =
        commands::result(ctx, transaction, key, action, payload).await?;
    if let Some(order) = &prior {
        let current = read(ctx, transaction, order.id).await?;
        require_existing_order_write(ctx, transaction, &current).await?;
        if action == "order.transition" {
            match payload["target"].as_str().unwrap_or_default() {
                "draft" | "submitted" | "cancelled" => {}
                "picked_up" => ctx.actor.require(Role::Ash)?,
                _ => ctx.actor.require(Role::WarehouseCrew)?,
            }
        }
    }
    Ok(prior)
}

async fn finish(
    ctx: &Ctx,
    mut transaction: Transaction<'_, Postgres>,
    id: Uuid,
    key: Uuid,
    action: &str,
    payload: Value,
    previous: Option<&str>,
    now: i64,
) -> Result<InventoryOrder, Failure> {
    let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *transaction)
        .await?;
    let note = payload["notes"]
        .as_str()
        .or_else(|| payload["metadata"]["notes"].as_str());
    let history_action = match action {
        "order.created" => "created",
        "order.draft_updated" => "updated",
        "order.prepared" => "preparation_saved",
        "order.restocked" => "restocked",
        "order.transition" => match status.as_str() {
            "draft" => "submission_reopened",
            "preparing" => "preparation_reopened",
            other => other,
        },
        _ => &status,
    };
    let automatic =
        action == "order.transition" && previous == Some("picked_up") && status == "returned";
    let delta = payload.get("auditDelta");
    let order = record_history(
        ctx,
        &mut transaction,
        id,
        Some(key),
        history_action,
        if automatic {
            Some("Only consumables: consumed at pickup")
        } else {
            note
        },
        previous,
        delta,
        now,
    )
    .await?;
    commands::record(ctx, &mut transaction, key, action, payload, &order, now).await?;
    // The Quarkus order events: transitions and returns announce the status reached, a consumables-only
    // pickup announces the pickup and the automatic return.
    match action {
        "order.created" | "order.prepared" | "order.restocked" => {
            order_event(
                ctx,
                &mut transaction,
                &order,
                action,
                &status,
                Some(key),
                now,
            )
            .await?;
        }
        "order.draft_updated" => {
            order_event(
                ctx,
                &mut transaction,
                &order,
                "order.updated",
                &status,
                Some(key),
                now,
            )
            .await?;
        }
        _ if automatic => {
            order_event(
                ctx,
                &mut transaction,
                &order,
                "order.picked_up",
                "picked_up",
                Some(key),
                now,
            )
            .await?;
            order_event(
                ctx,
                &mut transaction,
                &order,
                "order.returned",
                "returned",
                None,
                now,
            )
            .await?;
        }
        _ => {
            let event = format!("order.{status}");
            order_event(
                ctx,
                &mut transaction,
                &order,
                &event,
                &status,
                Some(key),
                now,
            )
            .await?;
        }
    }
    transaction.commit().await?;
    Ok(order)
}

/// Records an order event with the Quarkus payload `{orderId, orderCode, kind, status}`; the code is the
/// faction order code or the general order's name.
pub(crate) async fn order_event(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    event_type: &str,
    status: &str,
    command: Option<Uuid>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let code = match order.kind {
        OrderKind::Faction => order.code.as_deref().unwrap_or(&order.name),
        OrderKind::General => order.name.as_str(),
    };
    api::record(
        transaction,
        api::Event {
            aggregate_type: "order",
            aggregate_id: order.id,
            event_type,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command,
            payload: json!({"orderId": order.id, "orderCode": code, "kind": order.kind, "status": status}),
            occurred_at: now,
        },
    )
    .await
}

async fn request_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar("SELECT coalesce(jsonb_agg(jsonb_build_object('name',name,'quantity',quantity,'status',
        CASE WHEN declined_at IS NOT NULL THEN 'declined' WHEN received_quantity>=quantity THEN 'received'
        WHEN purchase_order_id IS NOT NULL THEN 'ordered' WHEN item_id IS NOT NULL THEN 'item_created' ELSE 'open' END)
        ORDER BY line_number,id),'[]') FROM order_item_requests WHERE order_id=$1").bind(id).fetch_one(&mut **tx).await
}

pub(crate) async fn add_requested_item(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    item: Uuid,
    quantity: i32,
    now: i64,
) -> Result<(), Failure> {
    let (number, count, total):(i32,i64,i64)=sqlx::query_as("SELECT coalesce(max(line_number),0)+1,count(*) FILTER (WHERE requested_quantity>0),
        coalesce(sum(requested_quantity) FILTER (WHERE item_id=$2),0) FROM order_lines WHERE order_id=$1")
        .bind(order).bind(item).fetch_one(&mut **tx).await?;
    if count >= 2000 || total + i64::from(quantity) > i64::from(i32::MAX) {
        return Err(Failure::Invalid(
            "The order line limit would be exceeded".into(),
        ));
    }
    insert_line(tx, order, item, number, quantity, None, now).await?;
    Ok(())
}

pub(crate) async fn record_history(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    key: Option<Uuid>,
    action: &str,
    note: Option<&str>,
    previous: Option<&str>,
    delta: Option<&Value>,
    now: i64,
) -> Result<InventoryOrder, Failure> {
    let mut order = read(ctx, transaction, id).await?;
    let requests = request_snapshot(transaction, id).await?;
    order.revision = sqlx::query_scalar(
        "INSERT INTO order_history (occurred_at,actor_id,order_id,idempotency_key,action,from_status,to_status,notes,delta_snapshot)
         SELECT $1,$2,$3,$4,$5,$6,$7,$8,coalesce($9::jsonb,CASE WHEN $5='preparation_started' THEN '{}'::jsonb ELSE
           jsonb_build_object('items',coalesce(jsonb_object_agg(item_id,requested_quantity)
               FILTER (WHERE source_assembly_id IS NULL),'{}'),
             'assemblies',coalesce((SELECT jsonb_object_agg(assembly,quantity) FROM (
                SELECT l.source_assembly_id assembly,min(l.requested_quantity/coalesce(c.quantity,1)) quantity
                FROM order_lines l LEFT JOIN assembly_items c ON c.assembly_id=l.source_assembly_id AND c.item_id=l.item_id
                WHERE l.order_id=$3 AND l.source_assembly_id IS NOT NULL AND l.requested_quantity>0 GROUP BY l.source_assembly_id) kits),'{}'),
             'itemRequests',$10::jsonb,
             'lines',coalesce(jsonb_agg((jsonb_build_object('itemId',item_id,'requested',requested_quantity,
               'prepared',prepared_quantity,'handedOver',handed_over_quantity,'returned',returned_quantity,
               'consumed',consumed_quantity,'writtenOff',written_off_quantity,'missing',missing_quantity,
               'damaged',damaged_quantity) || CASE WHEN source_assembly_id IS NULL THEN '{}'::jsonb
                  ELSE jsonb_build_object('sourceAssemblyId',source_assembly_id) END) ORDER BY line_number,id),'[]'))
           END) FROM order_lines WHERE order_id=$3 AND requested_quantity>0 RETURNING id",
    ).bind(now).bind(ctx.actor_id()).bind(id).bind(key).bind(action).bind(previous).bind(&order.status).bind(note).bind(delta).bind(requests)
        .fetch_one(&mut **transaction).await?;
    Ok(order)
}
