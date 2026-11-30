//! Procurement planning: event demand against usable supply, and admin forecast overrides.

use std::collections::{BTreeSet, HashMap};

use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::timestamp, lending};
use crate::platform::api::business_timezone;

const DAY: i64 = 86_400_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverrideInput {
    event_id: Option<Uuid>,
    item_id: Option<Uuid>,
    #[serde(default)]
    quantity: i32,
    reason: Option<String>,
}

pub(crate) async fn override_forecast(
    ctx: &Ctx,
    pool: &PgPool,
    input: OverrideInput,
) -> Result<(), Failure> {
    ctx.actor.require(Role::Admin)?;
    let reason = input.reason.as_deref().map(str::trim).unwrap_or_default();
    let (Some(event), Some(item)) = (input.event_id, input.item_id) else {
        return Err(Failure::Invalid(
            "Event, item, non-negative forecast and reason are required".into(),
        ));
    };
    if input.quantity < 0 || reason.is_empty() {
        return Err(Failure::Invalid(
            "Event, item, non-negative forecast and reason are required".into(),
        ));
    }
    if reason.chars().count() > 255 {
        return Err(Failure::Validation(
            "reason: must be at most 255 characters".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM event_occurrences WHERE id=$1) AND EXISTS(SELECT 1 FROM items WHERE id=$2)",
    )
    .bind(event)
    .bind(item)
    .fetch_one(&mut *tx)
    .await?;
    if !found {
        return Err(Failure::NotFound);
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "INSERT INTO planning_overrides (id,created_at,updated_at,event_id,item_id,actor_id,quantity,reason)
         VALUES ($1,$2,$2,$3,$4,$5,$6,$7)",
    )
    .bind(Uuid::new_v4())
    .bind(now)
    .bind(event)
    .bind(item)
    .bind(ctx.actor_id())
    .bind(input.quantity)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "event",
            aggregate_id: event,
            event_type: "planning.overridden",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"itemId":item.to_string(),"quantity":input.quantity,"reason":reason}),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeficitQuery {
    event_occurrence_id: Option<Uuid>,
}

struct Event {
    id: Uuid,
    start: i64,
    end: i64,
    planned: Value,
}

struct Item {
    id: Uuid,
    sku: String,
    name: String,
    category: String,
    supplier: Option<String>,
    consumable: bool,
    organization: bool,
    min_stock: i64,
}

/// For each item, the peak shortfall over the selected event's planning dates: demand (orders, forecasts and
/// overrides) plus safety stock against usable stock, commitments and incoming purchases.
pub(crate) async fn deficits(
    ctx: &Ctx,
    pool: &PgPool,
    query: DeficitQuery,
) -> Result<Vec<Value>, Failure> {
    ctx.actor.require(Role::Admin)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let selected: Option<(Uuid, i64, i64)> = match query.event_occurrence_id {
        Some(id) => Some(
            sqlx::query_as("SELECT id,start_date,end_date FROM event_occurrences WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Failure::NotFound)?,
        ),
        None => None,
    };
    // Keep earlier demand: reusable overlap and cumulative consumables need more than the selected event.
    let scope: Vec<Event> = sqlx::query_as::<_, (Uuid, i64, i64, Option<Value>)>(
        "SELECT id,start_date,end_date,planned_quantities FROM event_occurrences
         WHERE status='planned' AND ($1::bigint IS NULL OR start_date<=$1) ORDER BY start_date,id",
    )
    .bind(selected.map(|(_, _, end)| end + DAY))
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id, start, end, planned)| Event {
        id,
        start,
        end,
        planned: planned.unwrap_or(Value::Null),
    })
    .collect();
    let scope_ids: Vec<Uuid> = scope.iter().map(|event| event.id).collect();
    let items: Vec<Item> = sqlx::query_as::<_, (Uuid, String, String, String, Option<String>, bool, bool, i32)>(
        "SELECT id,sku,name,category,supplier,inventory_role='consumable',ownership_type='organization',min_stock
         FROM items WHERE active ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(
        |(id, sku, name, category, supplier, consumable, organization, min_stock)| Item {
            id,
            sku,
            name,
            category,
            supplier,
            consumable,
            organization,
            min_stock: i64::from(min_stock),
        },
    )
    .collect();
    let lines: Vec<(Uuid, Uuid, String, i32, i32, i32)> = sqlx::query_as(
        "SELECT o.event_occurrence_id,l.item_id,o.status,l.handed_over_quantity,l.requested_quantity,l.reserved_quantity
         FROM order_lines l JOIN orders o ON o.id=l.order_id
         WHERE o.event_occurrence_id=ANY($1) AND o.status IN
           ('draft','submitted','preparing','ready','picked_up','partially_returned','returned','closed')",
    )
    .bind(&scope_ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut handed: HashMap<(Uuid, Uuid), i64> = HashMap::new();
    let mut demand: HashMap<(Uuid, Uuid), i64> = HashMap::new();
    let mut reservations: HashMap<Uuid, i64> = HashMap::new();
    for (event, item, status, handed_over, requested, reserved) in lines {
        *handed.entry((event, item)).or_default() += i64::from(handed_over);
        if matches!(
            status.as_str(),
            "draft" | "submitted" | "preparing" | "ready"
        ) {
            *demand.entry((event, item)).or_default() += i64::from(requested);
        }
        *reservations.entry(item).or_default() += i64::from(reserved);
    }
    let mut override_events = scope_ids.clone();
    if let Some((id, _, _)) = selected {
        override_events.push(id);
    }
    let overrides: HashMap<(Uuid, Uuid), (i64, String, String)> = sqlx::query_as::<
        _,
        (Uuid, Uuid, i32, String, String),
    >(
        "SELECT DISTINCT ON (p.event_id,p.item_id) p.event_id,p.item_id,p.quantity,p.reason,u.name
             FROM planning_overrides p JOIN app_users u ON u.id=p.actor_id WHERE p.event_id=ANY($1)
             ORDER BY p.event_id,p.item_id,p.created_at DESC,p.id DESC",
    )
    .bind(&override_events)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(event, item, quantity, reason, actor)| {
        ((event, item), (i64::from(quantity), reason, actor))
    })
    .collect();
    let incoming_rows: Vec<(Uuid, i64, Option<i64>)> = sqlx::query_as(
        "SELECT l.item_id,sum(l.ordered_quantity-l.received_quantity),o.expected_delivery_date
         FROM purchase_order_lines l JOIN purchase_orders o ON o.id=l.purchase_order_id
         WHERE l.ordered_quantity>l.received_quantity AND o.status IN ('ordered','partially_received')
         GROUP BY l.item_id,o.expected_delivery_date",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut incoming: HashMap<Uuid, Vec<(i64, Option<i64>)>> = HashMap::new();
    for (item, quantity, date) in incoming_rows {
        incoming.entry(item).or_default().push((quantity, date));
    }
    let stock = lending::planning_stock(&mut tx).await?;
    let today: i64 = sqlx::query_scalar(
        "SELECT ((now() AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint*86400000",
    )
    .bind(business_timezone())
    .fetch_one(&mut *tx)
    .await?;
    let latest_start = scope.iter().map(|event| event.start).fold(today, i64::max);
    let earliest_end = scope.iter().map(|event| event.end).fold(today, i64::min);
    let commitments =
        lending::planning_commitments(&mut tx, &scope_ids, latest_start, earliest_end).await?;
    let mut dates: BTreeSet<i64> = scope
        .iter()
        .filter(|event| selected.is_none_or(|(_, start, _)| event.start >= start))
        .map(|event| event.start)
        .collect();
    if let Some((_, start, _)) = selected {
        dates.insert(start);
    }
    if dates.is_empty() {
        dates.insert(today);
    }
    let mut result = Vec::new();
    for item in &items {
        let item_stock = stock.get(&item.id).ok_or(Failure::NotFound)?;
        let (physical_available, reserved) = item_stock.physical();
        let conditional = !item_stock.freely_available();
        let available = item_stock
            .available(&mut tx, item.id, (None, today, today), 0, &commitments)
            .await?;
        let credited = reserved.min(reservations.get(&item.id).copied().unwrap_or(0));
        let usable = if conditional { 0 } else { available + credited };
        let item_incoming = incoming
            .get(&item.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let all_incoming: i64 = item_incoming.iter().map(|line| line.0).sum();
        let mut peak: Option<(i64, i64, i64, i64, i64, i64)> = None; // net, demand, due, gross, date, committed
        let mut event_supply: HashMap<Uuid, i64> = HashMap::new();
        for &date in &dates {
            let (mut needed, mut committed) = (0, 0);
            let mut capacity = physical_available + credited;
            for event in &scope {
                // Reusable equipment is assumed ready the day after the event ends.
                if event.start > date || !item.consumable && event.end + DAY < date {
                    continue;
                }
                let forecast = match overrides.get(&(event.id, item.id)) {
                    Some((quantity, _, _)) => *quantity,
                    None => event
                        .planned
                        .get(item.id.to_string())
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                };
                let forecast =
                    (forecast - handed.get(&(event.id, item.id)).copied().unwrap_or(0)).max(0);
                let need = forecast.max(demand.get(&(event.id, item.id)).copied().unwrap_or(0));
                needed += need;
                if conditional && (need > 0 || capacity < 0) {
                    let for_event = match event_supply.get(&event.id) {
                        Some(units) => *units,
                        None => {
                            let units = item_stock
                                .available(
                                    &mut tx,
                                    item.id,
                                    (Some(event.id), event.start, event.end),
                                    credited,
                                    &commitments,
                                )
                                .await?;
                            event_supply.insert(event.id, units);
                            units
                        }
                    };
                    let supply = need.min(capacity.min(for_event));
                    committed += supply;
                    capacity -= supply;
                }
            }
            // Purchasing alone cannot create an owner's consent for restricted stock.
            let due: i64 = if conditional {
                0
            } else {
                item_incoming
                    .iter()
                    .filter(|line| line.1.is_some_and(|expected| expected <= date))
                    .map(|line| line.0)
                    .sum()
            };
            let gross = (needed + item.min_stock - usable - committed).max(0);
            let net = (gross - due).max(0);
            if peak.is_none_or(|(best, _, _, best_gross, _, _)| {
                net > best || net == best && gross > best_gross
            }) {
                peak = Some((net, needed, due, gross, date, committed));
            }
        }
        let Some((net, needed, due, gross, date, committed)) = peak else {
            continue;
        };
        if gross == 0 {
            continue;
        }
        let chosen = selected.and_then(|(id, _, _)| overrides.get(&(id, item.id)));
        result.push(json!({
            "itemId":item.id,"sku":item.sku,"name":item.name,"category":item.category,
            "supplier":item.supplier.clone().unwrap_or_else(|| "Unassigned".into()),
            "classification":if item.consumable { "consumable" } else { "asset" },
            "demand":needed,"onHandStock":item_stock.on_hand,"inTransitStock":item_stock.in_transit,
            "totalOwnedStock":if item.organization { item_stock.total_owned } else { 0 },
            "availableStock":available,"reservedStock":reserved,
            "projectedStock":usable + committed - needed,"netDeficit":gross,"orderedStock":due,
            "recommendedAction":if conditional { "obtain_commitment" } else if item.consumable { "purchase" } else { "rent_or_purchase" },
            "requiredDate":date,"lateOrderedStock":(all_incoming - due).max(0),"safetyStock":item.min_stock,
            "overrideReason":chosen.map(|(_, reason, _)| reason),"overrideActor":chosen.map(|(_, _, actor)| actor),
            "committedStock":committed,
        }));
        let _ = net;
    }
    tx.commit().await?;
    result.sort_by_key(|row| {
        std::cmp::Reverse(
            row["netDeficit"].as_i64().unwrap_or(0) - row["orderedStock"].as_i64().unwrap_or(0),
        )
    });
    Ok(result)
}
