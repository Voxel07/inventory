//! Purchase orders and goods receipts (Quarkus contract): drafts linked to waiting item requests, confirmed
//! orders, and receipts that book accepted and damaged units (bulk, lot-tracked or serialized) into stock.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    catalog::assets, catalog::items, kernel::CalendarDate, kernel::Failure, kernel::like_pattern,
    kernel::timestamp, stock::lots,
};
use crate::platform::api::business_timezone;

fn require_warehouse(ctx: &Ctx) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)
}

fn optional_text(value: Option<String>, field: &str) -> Result<Option<String>, Failure> {
    match value {
        Some(value) if value.chars().count() > 255 => Err(Failure::Validation(format!(
            "{field}: must be at most 255 characters"
        ))),
        other => Ok(other),
    }
}

async fn year(connection: &mut PgConnection) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT extract(year FROM now() AT TIME ZONE $1)::int")
        .bind(business_timezone())
        .fetch_one(connection)
        .await
}

const ORDER_VIEW: &str = "jsonb_build_object('id',po.id,'orderNumber',po.order_number,'vendorId',v.id,
    'vendorName',v.name,'orderDate',po.order_date,'expectedDeliveryDate',po.expected_delivery_date,'status',po.status,
    'eventOccurrenceId',po.event_occurrence_id,'createdById',u.id,'createdByName',u.name,'notes',po.notes,
    'lines',coalesce((SELECT jsonb_agg(jsonb_build_object('id',l.id,'itemId',i.id,'sku',i.sku,'itemName',i.name,
        'orderedQuantity',l.ordered_quantity,'unitPriceCents',l.unit_price_cents,'receivedQuantity',l.received_quantity,
        'remainingQuantity',greatest(l.ordered_quantity-l.received_quantity,0),'notes',l.notes) ORDER BY l.created_at,l.id)
      FROM purchase_order_lines l JOIN items i ON i.id=l.item_id WHERE l.purchase_order_id=po.id),'[]'))
    FROM purchase_orders po JOIN vendors v ON v.id=po.vendor_id JOIN app_users u ON u.id=po.created_by";

/// Orders whose lines are all visible to the caller.
const ORDER_SCOPE: &str =
    "NOT EXISTS (SELECT 1 FROM purchase_order_lines line JOIN items i ON i.id=line.item_id
    WHERE line.purchase_order_id=po.id AND NOT rust_policy_visible(i.access_policy_id,$1,false))";

async fn order_view(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {ORDER_VIEW} WHERE po.id=$2 AND {ORDER_SCOPE}");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderFilters {
    #[serde(default)]
    search: String,
    status: Option<String>,
    vendor_id: Option<Uuid>,
    event_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

const ORDER_STATES: [&str; 6] = [
    "draft",
    "ordered",
    "partially_received",
    "received",
    "cancelled",
    "closed",
];

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    filters: OrderFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    require_warehouse(ctx)?;
    let status = filters
        .status
        .as_deref()
        .filter(|status| !status.trim().is_empty());
    if status.is_some_and(|status| {
        !ORDER_STATES.contains(&status) && !matches!(status, "open" | "history" | "incoming")
    }) {
        return Err(Failure::Invalid("Unknown purchase order status".into()));
    }
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {ORDER_VIEW} WHERE {ORDER_SCOPE}
           AND (CASE WHEN $2::text IS NULL THEN true
             WHEN $2='incoming' THEN po.status IN ('ordered','partially_received')
             WHEN $2='open' THEN po.status NOT IN ('received','cancelled')
             WHEN $2='history' THEN po.status IN ('received','cancelled') ELSE po.status=$2 END)
           AND ($3::uuid IS NULL OR po.vendor_id=$3) AND ($4::uuid IS NULL OR po.event_occurrence_id=$4)
           AND ($5='' OR concat_ws(' ',po.order_number,v.name,po.notes) ILIKE '%'||$5||'%'
             OR EXISTS(SELECT 1 FROM purchase_order_lines line JOIN items i ON i.id=line.item_id
               WHERE line.purchase_order_id=po.id AND concat_ws(' ',i.name,i.sku) ILIKE '%'||$5||'%'))
         ORDER BY po.expected_delivery_date NULLS LAST,po.order_date DESC,po.id DESC LIMIT $6 OFFSET $7"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(status)
        .bind(filters.vendor_id)
        .bind(filters.event_id)
        .bind(like_pattern(filters.search.trim()))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    let view = order_view(ctx, &mut *pool.acquire().await?, id).await?;
    Ok(view)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LineInput {
    item_id: Option<Uuid>,
    #[serde(default)]
    ordered_quantity: i32,
    #[serde(default)]
    unit_price_cents: i32,
    notes: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderInput {
    order_number: Option<String>,
    vendor_id: Option<Uuid>,
    order_date: Option<CalendarDate>,
    expected_delivery_date: Option<CalendarDate>,
    event_occurrence_id: Option<Uuid>,
    notes: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
    item_request_ids: Option<Vec<Uuid>>,
}

fn validate(input: &OrderInput) -> Result<Uuid, Failure> {
    let Some(vendor) = input.vendor_id else {
        return Err(Failure::Validation("vendorId: must not be null".into()));
    };
    if input.lines.is_empty() || input.lines.len() > 2000 {
        return Err(Failure::Validation(
            "lines: size must be between 1 and 2000".into(),
        ));
    }
    if input
        .item_request_ids
        .as_ref()
        .is_some_and(|ids| ids.len() > 200)
    {
        return Err(Failure::Validation(
            "itemRequestIds: size must be between 0 and 200".into(),
        ));
    }
    for line in &input.lines {
        if line.item_id.is_none() {
            return Err(Failure::Validation(
                "lines[].itemId: must not be null".into(),
            ));
        }
        if line.ordered_quantity < 1 {
            return Err(Failure::Validation(
                "lines[].orderedQuantity: must be greater than or equal to 1".into(),
            ));
        }
        if line.unit_price_cents < 0 {
            return Err(Failure::Validation(
                "lines[].unitPriceCents: must be greater than or equal to 0".into(),
            ));
        }
    }
    Ok(vendor)
}

/// Applies the header fields shared by create and edit.
async fn header_checks(
    tx: &mut Transaction<'_, Postgres>,
    vendor: Uuid,
    order_date: i64,
    due: Option<i64>,
    event: Option<Uuid>,
) -> Result<(), Failure> {
    let active: bool = sqlx::query_scalar("SELECT active FROM vendors WHERE id=$1 FOR SHARE")
        .bind(vendor)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
    if !active {
        return Err(Failure::Conflict("Vendor is inactive"));
    }
    if due.is_some_and(|due| due < order_date) {
        return Err(Failure::Invalid(
            "Expected delivery date cannot precede order date".into(),
        ));
    }
    if let Some(event) = event {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM event_occurrences WHERE id=$1")
            .bind(event)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    Ok(())
}

/// Replaces the lines, then reserves their quantities for waiting item requests, oldest first. A request is
/// linked only when the line covers its outstanding quantity.
async fn replace_lines(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    event: Option<Uuid>,
    lines: Vec<LineInput>,
    requested: Option<Vec<Uuid>>,
    now: i64,
) -> Result<(), Failure> {
    sqlx::query("DELETE FROM purchase_order_lines WHERE purchase_order_id=$1")
        .bind(order)
        .execute(&mut **tx)
        .await?;
    let mut items = HashSet::new();
    let mut remaining: HashMap<Uuid, i64> = HashMap::new();
    for line in lines {
        let item = line.item_id.expect("validated");
        if !items.insert(item) {
            return Err(Failure::Invalid(
                "Each item may occur only once per purchase order".into(),
            ));
        }
        let active: bool = sqlx::query_scalar(
            "SELECT active FROM items WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false) FOR SHARE",
        )
        .bind(item)
        .bind(ctx.actor_id())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
        if !active {
            return Err(Failure::Conflict("Purchase order item is inactive"));
        }
        sqlx::query(
            "INSERT INTO purchase_order_lines (id,purchase_order_id,item_id,ordered_quantity,received_quantity,
               unit_price_cents,notes,created_at,updated_at) VALUES ($1,$2,$3,$4,0,$5,$6,$7,$7)",
        )
        .bind(Uuid::new_v4())
        .bind(order)
        .bind(item)
        .bind(line.ordered_quantity)
        .bind(line.unit_price_cents)
        .bind(optional_text(line.notes, "lines[].notes")?)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        remaining.insert(item, i64::from(line.ordered_quantity));
    }
    let linked: Vec<(Uuid, Option<Uuid>, i32, i32, bool)> = sqlx::query_as(
        "SELECT id,item_id,quantity,received_quantity,declined_at IS NOT NULL FROM order_item_requests
         WHERE purchase_order_id=$1 ORDER BY created_at,line_number,id FOR UPDATE",
    )
    .bind(order)
    .fetch_all(&mut **tx)
    .await?;
    for (id, item, quantity, received, declined) in linked {
        let needed = i64::from(quantity - received);
        let available = item
            .and_then(|item| remaining.get(&item).copied())
            .unwrap_or(0);
        if declined || needed > available {
            sqlx::query(
                "UPDATE order_item_requests SET purchase_order_id=NULL,updated_at=$2 WHERE id=$1",
            )
            .bind(id)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        } else if let Some(item) = item {
            remaining.insert(item, available - needed);
        }
    }
    let waiting: Vec<(Uuid, Uuid, i32, i32)> = sqlx::query_as(
        "SELECT r.id,r.item_id,r.quantity,r.received_quantity FROM order_item_requests r JOIN orders o ON o.id=r.order_id
         LEFT JOIN purchase_orders p ON p.id=r.purchase_order_id
         WHERE r.item_id=ANY($1) AND r.declined_at IS NULL AND r.received_quantity<r.quantity AND o.status<>'cancelled'
           AND (p.id IS NULL OR p.status='cancelled')
           AND ($2::uuid IS NULL OR o.event_occurrence_id IS NULL OR o.event_occurrence_id=$2)
         ORDER BY r.created_at,r.line_number,r.id FOR UPDATE OF r",
    )
    .bind(remaining.keys().copied().collect::<Vec<_>>())
    .bind(event)
    .fetch_all(&mut **tx)
    .await?;
    for (id, item, quantity, received) in waiting {
        if requested.as_ref().is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }
        let needed = i64::from(quantity - received);
        let available = remaining.get(&item).copied().unwrap_or(0);
        if needed > available {
            continue;
        }
        sqlx::query(
            "UPDATE order_item_requests SET purchase_order_id=$2,updated_at=$3 WHERE id=$1",
        )
        .bind(id)
        .bind(order)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        remaining.insert(item, available - needed);
    }
    if let Some(requested) = requested {
        let assigned: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM order_item_requests WHERE purchase_order_id=$1")
                .bind(order)
                .fetch_all(&mut **tx)
                .await?;
        if !requested.iter().all(|id| assigned.contains(id)) {
            return Err(Failure::Conflict(
                "The draft must cover the selected requests' outstanding quantities and event scope",
            ));
        }
    }
    Ok(())
}

async fn record(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
    event: &str,
    command: Option<Uuid>,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: kind,
            aggregate_id: id,
            event_type: event,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command,
            payload,
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: OrderInput) -> Result<Value, Failure> {
    let vendor = validate(&input)?;
    require_warehouse(ctx)?;
    let notes = optional_text(input.notes, "notes")?;
    let mut tx = pool.begin().await?;
    let today: i64 = sqlx::query_scalar(
        "SELECT ((now() AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint*86400000",
    )
    .bind(business_timezone())
    .fetch_one(&mut *tx)
    .await?;
    let order_date = input.order_date.map_or(today, |date| date.0);
    let due = input.expected_delivery_date.map(|date| date.0);
    header_checks(&mut tx, vendor, order_date, due, input.event_occurrence_id).await?;
    let id = Uuid::new_v4();
    let number = match input
        .order_number
        .as_deref()
        .map(str::trim)
        .filter(|number| !number.is_empty())
    {
        Some(number) => crate::operations::kernel::validated_text(number, 255, "Order number")?,
        None => format!(
            "PO-{}-{}",
            year(&mut tx).await?,
            id.simple().to_string()[..8].to_ascii_uppercase()
        ),
    };
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM purchase_orders WHERE order_number=$1)")
            .bind(&number)
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(Failure::Conflict("Purchase order number already exists"));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "INSERT INTO purchase_orders (id,order_number,vendor_id,order_date,expected_delivery_date,event_occurrence_id,
           created_by,notes,status,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'draft',$9,$9)",
    )
    .bind(id)
    .bind(&number)
    .bind(vendor)
    .bind(order_date)
    .bind(due)
    .bind(input.event_occurrence_id)
    .bind(ctx.actor_id())
    .bind(notes)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    replace_lines(
        ctx,
        &mut tx,
        id,
        input.event_occurrence_id,
        input.lines,
        input.item_request_ids,
        now,
    )
    .await?;
    record(
        ctx,
        &mut tx,
        "purchase_order",
        id,
        "purchase_order.created",
        None,
        json!({"orderNumber":number}),
        now,
    )
    .await?;
    let view = order_view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

async fn locked(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(String, String, i64), Failure> {
    sqlx::query_as(
        "SELECT status,order_number,order_date FROM purchase_orders WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)
}

pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: OrderInput,
) -> Result<Value, Failure> {
    let vendor = validate(&input)?;
    require_warehouse(ctx)?;
    let notes = optional_text(input.notes, "notes")?;
    let mut tx = pool.begin().await?;
    let (status, number, current_date) = locked(&mut tx, id).await?;
    order_view(ctx, &mut tx, id).await?;
    if status != "draft" {
        return Err(Failure::Conflict(
            "Only draft purchase orders can be edited",
        ));
    }
    let order_date = input.order_date.map_or(current_date, |date| date.0);
    let due = input.expected_delivery_date.map(|date| date.0);
    header_checks(&mut tx, vendor, order_date, due, input.event_occurrence_id).await?;
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE purchase_orders SET vendor_id=$2,order_date=$3,expected_delivery_date=$4,event_occurrence_id=$5,
           notes=$6,updated_at=$7 WHERE id=$1",
    )
    .bind(id)
    .bind(vendor)
    .bind(order_date)
    .bind(due)
    .bind(input.event_occurrence_id)
    .bind(notes)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    replace_lines(
        ctx,
        &mut tx,
        id,
        input.event_occurrence_id,
        input.lines,
        input.item_request_ids,
        now,
    )
    .await?;
    record(
        ctx,
        &mut tx,
        "purchase_order",
        id,
        "purchase_order.updated",
        None,
        json!({"orderNumber":number}),
        now,
    )
    .await?;
    let view = order_view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

#[derive(Deserialize)]
pub(crate) struct TransitionInput {
    status: Option<String>,
    notes: Option<String>,
}

pub(crate) async fn transition(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: TransitionInput,
) -> Result<Value, Failure> {
    let Some(target) = input
        .status
        .filter(|status| ORDER_STATES.contains(&status.as_str()))
    else {
        return Err(Failure::Validation(
            "status: must be a purchase order status".into(),
        ));
    };
    let notes = optional_text(input.notes, "notes")?;
    require_warehouse(ctx)?;
    let mut tx = pool.begin().await?;
    let (status, number, _) = locked(&mut tx, id).await?;
    order_view(ctx, &mut tx, id).await?;
    let allowed = match status.as_str() {
        "draft" => matches!(target.as_str(), "ordered" | "cancelled"),
        "ordered" | "partially_received" => target == "cancelled",
        "received" => target == "closed",
        _ => false,
    };
    if !allowed {
        return Err(Failure::ConflictText(format!(
            "Invalid purchase order transition: {status} -> {target}"
        )));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE purchase_orders SET status=$2,notes=coalesce($3,notes),updated_at=$4 WHERE id=$1",
    )
    .bind(id)
    .bind(&target)
    .bind(notes)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    record(
        ctx,
        &mut tx,
        "purchase_order",
        id,
        &format!("purchase_order.{target}"),
        None,
        json!({"orderNumber":number}),
        now,
    )
    .await?;
    let view = order_view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

const RECEIPT_VIEW: &str = "jsonb_build_object('id',r.id,'receiptNumber',r.receipt_number,'purchaseOrderId',po.id,
    'orderNumber',po.order_number,'vendorName',v.name,'receivedById',r.received_by,'receivedAt',r.received_at,
    'receivingLocationId',r.receiving_location_id,'status',r.status,'idempotencyKey',r.idempotency_key,'notes',r.notes,
    'lines',coalesce((SELECT jsonb_agg(jsonb_build_object('id',l.id,'purchaseOrderLineId',l.purchase_order_line_id,
        'itemId',i.id,'itemName',i.name,'expectedQuantity',l.expected_quantity,'acceptedQuantity',l.received_quantity,
        'damagedQuantity',l.damaged_quantity,'rejectedQuantity',l.rejected_quantity,'lotId',l.lot_id,
        'receivingNotes',l.receiving_notes) ORDER BY l.created_at,l.id)
      FROM goods_receipt_lines l JOIN items i ON i.id=l.item_id WHERE l.goods_receipt_id=r.id),'[]'))
    FROM goods_receipts r JOIN purchase_orders po ON po.id=r.purchase_order_id JOIN vendors v ON v.id=po.vendor_id";

async fn receipt_view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {RECEIPT_VIEW} WHERE r.id=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceiptFilters {
    purchase_order_id: Option<Uuid>,
    location_id: Option<Uuid>,
    status: Option<String>,
    #[serde(default)]
    search: String,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn receipts(
    ctx: &Ctx,
    pool: &PgPool,
    filters: ReceiptFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    require_warehouse(ctx)?;
    let status = filters
        .status
        .as_deref()
        .filter(|status| !status.trim().is_empty());
    if status.is_some_and(|status| {
        !matches!(
            status,
            "draft" | "posted" | "partially_accepted" | "rejected" | "reversed"
        )
    }) {
        return Err(Failure::Invalid("Unknown task status".into()));
    }
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {RECEIPT_VIEW} WHERE {ORDER_SCOPE}
           AND ($2::uuid IS NULL OR r.purchase_order_id=$2) AND ($3::uuid IS NULL OR r.receiving_location_id=$3)
           AND ($4::text IS NULL OR r.status=$4)
           AND ($5='' OR concat_ws(' ',r.receipt_number,po.order_number,v.name) ILIKE '%'||$5||'%'
             OR EXISTS(SELECT 1 FROM goods_receipt_lines line JOIN items i ON i.id=line.item_id
               WHERE line.goods_receipt_id=r.id AND concat_ws(' ',i.name,i.sku) ILIKE '%'||$5||'%'))
         ORDER BY r.received_at DESC,r.id DESC LIMIT $6 OFFSET $7"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(filters.purchase_order_id)
        .bind(filters.location_id)
        .bind(status)
        .bind(like_pattern(filters.search.trim()))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptLineInput {
    purchase_order_line_id: Option<Uuid>,
    #[serde(default)]
    accepted_quantity: i32,
    #[serde(default)]
    damaged_quantity: i32,
    #[serde(default)]
    rejected_quantity: i32,
    lot_id: Option<Uuid>,
    new_lot: Option<lots::LotInput>,
    asset_codes: Option<Vec<String>>,
    receiving_notes: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceiptInput {
    purchase_order_id: Option<Uuid>,
    receipt_number: Option<String>,
    receiving_location_id: Option<Uuid>,
    received_at: Option<i64>,
    idempotency_key: Option<Uuid>,
    notes: Option<String>,
    #[serde(default)]
    lines: Vec<ReceiptLineInput>,
}

/// Deterministic per-line command keys derived from the receipt key (UUIDv3-like, name-based).
fn derived(base: Uuid, suffix: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{base}:{suffix}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

struct Booking {
    item: Uuid,
    serialized: bool,
    lot: Option<Uuid>,
    accepted: i32,
    damaged: i32,
    codes: Vec<String>,
    line: Uuid,
}

pub(crate) async fn receive(
    ctx: &Ctx,
    pool: &PgPool,
    input: ReceiptInput,
) -> Result<Value, Failure> {
    let (Some(order), Some(location), Some(key)) = (
        input.purchase_order_id,
        input.receiving_location_id,
        input.idempotency_key,
    ) else {
        return Err(Failure::Validation(
            "purchaseOrderId, receivingLocationId, idempotencyKey: must not be null".into(),
        ));
    };
    if input.lines.is_empty() || input.lines.len() > 2000 {
        return Err(Failure::Validation(
            "lines: size must be between 1 and 2000".into(),
        ));
    }
    if input.lines.iter().any(|line| {
        line.purchase_order_line_id.is_none()
            || line.accepted_quantity < 0
            || line.damaged_quantity < 0
            || line.rejected_quantity < 0
    }) {
        return Err(Failure::Validation(
            "lines: purchaseOrderLineId is required and quantities must be non-negative".into(),
        ));
    }
    require_warehouse(ctx)?;
    let notes = optional_text(input.notes, "notes")?;
    let mut tx = pool.begin().await?;
    crate::operations::kernel::commands::lock(&mut tx, key).await?;
    let existing: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM goods_receipts WHERE idempotency_key=$1")
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(existing) = existing {
        let view = receipt_view(&mut tx, existing).await?;
        tx.commit().await?;
        return Ok(view);
    }
    let (status, _, _) = locked(&mut tx, order).await?;
    order_view(ctx, &mut tx, order).await?;
    if !matches!(status.as_str(), "ordered" | "partially_received") {
        return Err(Failure::Conflict(
            "Purchase order is not open for receiving",
        ));
    }
    let active: bool = sqlx::query_scalar("SELECT active FROM storage_locations WHERE id=$1")
        .bind(location)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    if !active {
        return Err(Failure::Conflict("Receiving location is inactive"));
    }
    items::require_stock_location(&mut tx, location).await?;
    let id = Uuid::new_v4();
    let number = match input
        .receipt_number
        .as_deref()
        .map(str::trim)
        .filter(|number| !number.is_empty())
    {
        Some(number) => crate::operations::kernel::validated_text(number, 255, "Receipt number")?,
        None => format!(
            "GR-{}-{}",
            year(&mut tx).await?,
            id.simple().to_string()[..8].to_ascii_uppercase()
        ),
    };
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM goods_receipts WHERE receipt_number=$1)")
            .bind(&number)
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(Failure::Conflict("Receipt number already exists"));
    }
    let now = timestamp(&mut tx).await?;
    let received_at = input.received_at.unwrap_or(now);
    sqlx::query(
        "INSERT INTO goods_receipts (id,receipt_number,purchase_order_id,received_by,received_at,receiving_location_id,
           idempotency_key,notes,status,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'posted',$9,$9)",
    )
    .bind(id)
    .bind(&number)
    .bind(order)
    .bind(ctx.actor_id())
    .bind(received_at)
    .bind(location)
    .bind(key)
    .bind(notes)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let order_lines: Vec<(Uuid, Uuid, i32, i32, String, String)> = sqlx::query_as(
        "SELECT l.id,l.item_id,l.ordered_quantity,l.received_quantity,i.tracking_mode,i.name
         FROM purchase_order_lines l JOIN items i ON i.id=l.item_id WHERE l.purchase_order_id=$1 FOR UPDATE OF l",
    )
    .bind(order)
    .fetch_all(&mut *tx)
    .await?;
    let mut seen = HashSet::new();
    let mut codes_in_receipt = BTreeSet::new();
    let mut new_lots: HashMap<String, Uuid> = HashMap::new();
    let mut bookings = Vec::new();
    let (mut accepted_total, mut damaged_total, mut rejected_total) = (0i64, 0i64, 0i64);
    let mut received_by_item: HashMap<Uuid, i64> = HashMap::new();
    for line in input.lines {
        let target = line.purchase_order_line_id.expect("validated");
        if !seen.insert(target) {
            return Err(Failure::Invalid(
                "A purchase order line can occur only once per receipt".into(),
            ));
        }
        let Some((_, item, ordered, received, tracking, name)) =
            order_lines.iter().find(|row| row.0 == target).cloned()
        else {
            return Err(Failure::Invalid(
                "Receipt line does not belong to purchase order".into(),
            ));
        };
        if i64::from(line.accepted_quantity)
            + i64::from(line.damaged_quantity)
            + i64::from(line.rejected_quantity)
            < 1
        {
            return Err(Failure::Invalid(
                "Receipt line must contain at least one processed unit".into(),
            ));
        }
        let stock = line
            .accepted_quantity
            .checked_add(line.damaged_quantity)
            .ok_or_else(|| Failure::Invalid("Receipt line quantity is too large".into()))?;
        let remaining = (ordered - received).max(0);
        if stock > remaining {
            return Err(Failure::ConflictText(format!(
                "Received quantity exceeds the remaining quantity for {name}"
            )));
        }
        let codes = line.asset_codes.clone().unwrap_or_default();
        let mut lot = None;
        if tracking == "serialized" {
            if codes.len() != stock as usize {
                return Err(Failure::Invalid(format!(
                    "Provide exactly one asset code for every received serialized unit of {name}"
                )));
            }
            for code in &codes {
                let code = code.trim().to_uppercase();
                if code.is_empty() {
                    return Err(Failure::Invalid("assetCode is required".into()));
                }
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM asset_instances WHERE lower(asset_code)=lower($1))",
                )
                .bind(&code)
                .fetch_one(&mut *tx)
                .await?;
                if !codes_in_receipt.insert(code.clone()) || exists {
                    return Err(Failure::ConflictText(format!(
                        "Asset code already exists: {code}"
                    )));
                }
            }
            if line.lot_id.is_some() || line.new_lot.is_some() {
                return Err(Failure::Invalid(
                    "Serialized receipt lines cannot reference a lot".into(),
                ));
            }
            if codes_in_receipt.len() > 1000 {
                return Err(Failure::Invalid(
                    "Receive at most 1000 serialized assets per receipt".into(),
                ));
            }
        } else {
            if !codes.is_empty() {
                return Err(Failure::Invalid(
                    "Asset codes are only valid for serialized receipt lines".into(),
                ));
            }
            if tracking == "lot_tracked" {
                lot = match (line.lot_id, line.new_lot) {
                    (Some(_), Some(_)) => {
                        return Err(Failure::Invalid(
                            "Choose an existing lot or a new lot, not both".into(),
                        ));
                    }
                    (None, Some(new_lot)) => {
                        if stock < 1 {
                            return Err(Failure::Invalid("A new lot needs received stock".into()));
                        }
                        let label = format!("{item}:{}", new_lot.number_key());
                        match new_lots.get(&label) {
                            Some(lot) => Some(*lot),
                            None => {
                                let created =
                                    lots::create_lot(ctx, &mut tx, item, new_lot, now).await?;
                                new_lots.insert(label, created);
                                Some(created)
                            }
                        }
                    }
                    (Some(lot), None) => {
                        let owner: Uuid =
                            sqlx::query_scalar("SELECT item_id FROM inventory_lots WHERE id=$1")
                                .bind(lot)
                                .fetch_optional(&mut *tx)
                                .await?
                                .ok_or(Failure::NotFound)?;
                        if owner != item {
                            return Err(Failure::Invalid(
                                "Lot does not belong to receipt item".into(),
                            ));
                        }
                        Some(lot)
                    }
                    (None, None) => {
                        return Err(Failure::Invalid(
                            "lotId or newLot is required for lot-tracked receipts".into(),
                        ));
                    }
                };
            } else if line.lot_id.is_some() || line.new_lot.is_some() {
                return Err(Failure::Invalid(
                    "Bulk receipt lines cannot reference a lot".into(),
                ));
            }
        }
        let receipt_line = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO goods_receipt_lines (id,goods_receipt_id,purchase_order_line_id,item_id,lot_id,expected_quantity,
               received_quantity,damaged_quantity,rejected_quantity,receiving_notes,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11)",
        )
        .bind(receipt_line)
        .bind(id)
        .bind(target)
        .bind(item)
        .bind(lot)
        .bind(remaining)
        .bind(line.accepted_quantity)
        .bind(line.damaged_quantity)
        .bind(line.rejected_quantity)
        .bind(optional_text(line.receiving_notes, "receivingNotes")?)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE purchase_order_lines SET received_quantity=received_quantity+$2,updated_at=$3 WHERE id=$1")
            .bind(target)
            .bind(stock)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        *received_by_item.entry(item).or_default() += i64::from(stock);
        bookings.push(Booking {
            item,
            serialized: tracking == "serialized",
            lot,
            accepted: line.accepted_quantity,
            damaged: line.damaged_quantity,
            codes: codes
                .iter()
                .map(|code| code.trim().to_uppercase())
                .collect(),
            line: target,
        });
        accepted_total += i64::from(line.accepted_quantity);
        damaged_total += i64::from(line.damaged_quantity);
        rejected_total += i64::from(line.rejected_quantity);
    }
    // Received units satisfy linked item requests, oldest first.
    let requests: Vec<(Uuid, Uuid, i32, i32)> = sqlx::query_as(
        "SELECT id,item_id,quantity,received_quantity FROM order_item_requests
         WHERE purchase_order_id=$1 AND declined_at IS NULL AND item_id IS NOT NULL
         ORDER BY created_at,line_number,id FOR UPDATE",
    )
    .bind(order)
    .fetch_all(&mut *tx)
    .await?;
    for (request, item, quantity, received) in requests {
        let left = received_by_item.entry(item).or_default();
        let assigned = (*left).min(i64::from(quantity - received)).max(0);
        if assigned > 0 {
            sqlx::query("UPDATE order_item_requests SET received_quantity=received_quantity+$2,updated_at=$3 WHERE id=$1")
                .bind(request)
                .bind(assigned as i32)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            *left -= assigned;
        }
    }
    // Lock every receipt item in a canonical order before booking any stock.
    let mut items: Vec<Uuid> = bookings.iter().map(|booking| booking.item).collect();
    items.sort();
    items.dedup();
    for item in &items {
        sqlx::query("SELECT 1 FROM items WHERE id=$1 FOR UPDATE")
            .bind(item)
            .execute(&mut *tx)
            .await?;
    }
    for booking in &bookings {
        book(ctx, &mut tx, id, &number, key, location, booking, now).await?;
    }
    let receipt_status = if accepted_total + damaged_total == 0 {
        "rejected"
    } else if damaged_total > 0 || rejected_total > 0 {
        "partially_accepted"
    } else {
        "posted"
    };
    let complete: bool = sqlx::query_scalar(
        "SELECT bool_and(received_quantity>=ordered_quantity) FROM purchase_order_lines WHERE purchase_order_id=$1",
    )
    .bind(order)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE goods_receipts SET status=$2 WHERE id=$1")
        .bind(id)
        .bind(receipt_status)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE purchase_orders SET status=$2,updated_at=$3 WHERE id=$1")
        .bind(order)
        .bind(if complete {
            "received"
        } else {
            "partially_received"
        })
        .bind(now)
        .execute(&mut *tx)
        .await?;
    record(ctx,
        &mut tx,
        "goods_receipt",
        id,
        "goods_receipt.posted",
        Some(key),
        json!({"purchaseOrderId":order.to_string(),"accepted":accepted_total,"damaged":damaged_total,
            "rejected":rejected_total}),
        now,
    )
    .await?;
    let view = receipt_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

#[allow(clippy::too_many_arguments)]
async fn movement(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    receipt: Uuid,
    number: &str,
    key: Uuid,
    command: Uuid,
    booking: &Booking,
    asset: Option<Uuid>,
    kind: &str,
    quantity: i32,
    location: Uuid,
    damage: Option<Uuid>,
    now: i64,
) -> Result<(), Failure> {
    let reason = format!("Goods receipt {number}");
    ledger::record(
        tx,
        &Movement {
            reason: Some(&reason),
            related: Some(("goods_receipt", receipt)),
            idempotency_key: Some(command),
            client_command: Some(key),
            destination: Some(location),
            lot: booking.lot,
            asset,
            damage_report: damage,
            ..Movement::new(booking.item, kind, quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    Ok(())
}

async fn damage_report(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    booking: &Booking,
    asset: Option<Uuid>,
    quantity: i32,
    number: &str,
    key: Uuid,
    positions: Value,
    now: i64,
) -> Result<Uuid, Failure> {
    let report = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO damage_reports (id,item_id,asset_instance_id,reporter_id,quantity,repaired_quantity,
           written_off_quantity,safety_impact,description,severity,status,idempotency_key,position_quantities,
           created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,0,0,false,$6,'medium','reported',$7,$8,$9,$9)",
    )
    .bind(report)
    .bind(booking.item)
    .bind(asset)
    .bind(ctx.actor_id())
    .bind(quantity)
    .bind(format!("Damaged on receipt {number}"))
    .bind(key)
    .bind(positions)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(report)
}

/// Books one receipt line: positions (or new assets), the `received` movement and damage evidence.
async fn book(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    receipt: Uuid,
    number: &str,
    key: Uuid,
    location: Uuid,
    booking: &Booking,
    now: i64,
) -> Result<(), Failure> {
    let line = booking.line;
    if booking.serialized {
        for (index, code) in booking.codes.iter().enumerate() {
            let asset = assets::register_unit(tx, booking.item, code, Some(location), now).await?;
            let damaged = index as i32 >= booking.accepted;
            if damaged {
                sqlx::query(
                    "UPDATE asset_instances SET condition_status='damaged',availability_status='damaged' WHERE id=$1",
                )
                .bind(asset)
                .execute(&mut **tx)
                .await?;
            }
            movement(
                ctx,
                tx,
                receipt,
                number,
                key,
                derived(key, &format!("{line}:received:{index}")),
                booking,
                Some(asset),
                "received",
                1,
                location,
                None,
                now,
            )
            .await?;
            if damaged {
                let report = damage_report(
                    ctx,
                    tx,
                    booking,
                    Some(asset),
                    1,
                    number,
                    derived(key, &format!("{line}:damage:{index}")),
                    json!({}),
                    now,
                )
                .await?;
                movement(
                    ctx,
                    tx,
                    receipt,
                    number,
                    key,
                    derived(key, &format!("{line}:damage-transaction:{index}")),
                    booking,
                    Some(asset),
                    "damaged",
                    1,
                    location,
                    Some(report),
                    now,
                )
                .await?;
            }
        }
        return Ok(());
    }
    let stock = booking.accepted + booking.damaged;
    if stock < 1 {
        return Ok(());
    }
    let position =
        ledger::apply_position(tx, booking.item, location, booking.lot, stock, now).await?;
    if booking.damaged > 0 {
        ledger::hold_damaged(tx, position, booking.damaged, now).await?;
    }
    movement(
        ctx,
        tx,
        receipt,
        number,
        key,
        derived(key, &format!("{line}:received")),
        booking,
        None,
        "received",
        stock,
        location,
        None,
        now,
    )
    .await?;
    if booking.damaged > 0 {
        let report = damage_report(
            ctx,
            tx,
            booking,
            None,
            booking.damaged,
            number,
            derived(key, &format!("{line}:damage:0")),
            json!({(position.to_string()):booking.damaged}),
            now,
        )
        .await?;
        movement(
            ctx,
            tx,
            receipt,
            number,
            key,
            derived(key, &format!("{line}:damage-transaction:0")),
            booking,
            None,
            "damaged",
            booking.damaged,
            location,
            Some(report),
            now,
        )
        .await?;
    }
    Ok(())
}
