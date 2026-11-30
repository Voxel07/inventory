//! The stock ledger: the only code that writes `stock_transactions` and `inventory_positions`.
//!
//! Workflows decide what moves; the ledger books it. Every movement row goes through [`record`] and every
//! position balance through one of the position operations below, so balance rules, version bumps and the
//! movement columns live in one place. `scripts/check-architecture.py` rejects writes to these tables elsewhere.

use serde_json::{Value, json};
use sqlx::{Postgres, Transaction, types::Json as SqlJson};
use uuid::Uuid;

use crate::operations::{kernel::Failure, stock::levels};

/// One row of the movement ledger. Build it with [`Movement::new`] and struct update syntax.
pub(crate) struct Movement<'a> {
    pub(crate) id: Uuid,
    pub(crate) item: Uuid,
    pub(crate) kind: &'a str,
    pub(crate) quantity: i32,
    pub(crate) actor: Uuid,
    /// Booking time; also the occurrence time unless `occurred_at` is set.
    pub(crate) at: i64,
    pub(crate) occurred_at: Option<i64>,
    pub(crate) asset: Option<Uuid>,
    pub(crate) lot: Option<Uuid>,
    pub(crate) source: Option<Uuid>,
    pub(crate) destination: Option<Uuid>,
    pub(crate) order: Option<Uuid>,
    pub(crate) custody_write_off: bool,
    pub(crate) event_occurrence: Option<Uuid>,
    pub(crate) event_type: Option<&'a str>,
    pub(crate) faction: Option<&'a str>,
    pub(crate) damage_report: Option<Uuid>,
    /// `related_entity_type` and `related_entity_id`.
    pub(crate) related: Option<(&'a str, Uuid)>,
    pub(crate) reason: Option<&'a str>,
    pub(crate) notes: Option<&'a str>,
    pub(crate) idempotency_key: Option<Uuid>,
    pub(crate) client_command: Option<Uuid>,
    pub(crate) availability_before: Option<i32>,
    pub(crate) availability_after: Option<i32>,
    pub(crate) position_quantities: Option<Value>,
    pub(crate) issue_quantities: Option<Value>,
    pub(crate) asset_before: Option<Value>,
}

impl<'a> Movement<'a> {
    pub(crate) fn new(item: Uuid, kind: &'a str, quantity: i32, actor: Uuid, at: i64) -> Self {
        Self {
            id: Uuid::new_v4(),
            item,
            kind,
            quantity,
            actor,
            at,
            occurred_at: None,
            asset: None,
            lot: None,
            source: None,
            destination: None,
            order: None,
            custody_write_off: false,
            event_occurrence: None,
            event_type: None,
            faction: None,
            damage_report: None,
            related: None,
            reason: None,
            notes: None,
            idempotency_key: None,
            client_command: None,
            availability_before: None,
            availability_after: None,
            position_quantities: None,
            issue_quantities: None,
            asset_before: None,
        }
    }
}

/// Books a movement and returns its id.
pub(crate) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    movement: &Movement<'_>,
) -> Result<Uuid, sqlx::Error> {
    let empty = || json!({});
    sqlx::query(
        "INSERT INTO stock_transactions
            (id, item_id, user_id, type, quantity, asset_instance_id, lot_id, source_location_id,
             destination_location_id, order_id, event_occurrence_id, event_type, faction, damage_report_id,
             related_entity_type, related_entity_id, reason, notes, idempotency_key, client_command_id,
             availability_before, availability_after, position_quantities, issue_quantities, asset_before,
             occurred_at, created_at, updated_at, custody_write_off)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
                 $21, $22, $23, $24, $25, $26, $27, $27, $28)",
    )
    .bind(movement.id)
    .bind(movement.item)
    .bind(movement.actor)
    .bind(movement.kind)
    .bind(movement.quantity)
    .bind(movement.asset)
    .bind(movement.lot)
    .bind(movement.source)
    .bind(movement.destination)
    .bind(movement.order)
    .bind(movement.event_occurrence)
    .bind(movement.event_type)
    .bind(movement.faction)
    .bind(movement.damage_report)
    .bind(movement.related.map(|(kind, _)| kind))
    .bind(movement.related.map(|(_, id)| id))
    .bind(movement.reason)
    .bind(movement.notes)
    .bind(movement.idempotency_key)
    .bind(movement.client_command)
    .bind(movement.availability_before)
    .bind(movement.availability_after)
    .bind(SqlJson(movement.position_quantities.clone().unwrap_or_else(empty)))
    .bind(SqlJson(movement.issue_quantities.clone().unwrap_or_else(empty)))
    .bind(SqlJson(movement.asset_before.clone().unwrap_or_else(empty)))
    .bind(movement.occurred_at.unwrap_or(movement.at))
    .bind(movement.at)
    .bind(movement.custody_write_off)
    .execute(&mut **tx)
    .await?;
    Ok(movement.id)
}

/// Stores the availability observed after a movement whose own effect had to be booked first.
pub(crate) async fn set_availability_after(
    tx: &mut Transaction<'_, Postgres>,
    movement: Uuid,
    after: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE stock_transactions SET availability_after=$2 WHERE id=$1")
        .bind(movement)
        .bind(after)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The compensating movement for `original`: same context, negated quantity, and the reversed position
/// and issue quantities.
pub(crate) struct Reversal<'a> {
    pub(crate) id: Uuid,
    pub(crate) original: Uuid,
    pub(crate) position_quantities: Value,
    pub(crate) issue_quantities: Value,
    pub(crate) availability_before: i32,
    pub(crate) command: Uuid,
    pub(crate) reversed_by: Uuid,
    pub(crate) reason: &'a str,
    pub(crate) at: i64,
}

pub(crate) async fn reverse(
    tx: &mut Transaction<'_, Postgres>,
    reversal: &Reversal<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO stock_transactions (id,item_id,user_id,type,quantity,source_location_id,destination_location_id,
            lot_id,event_occurrence_id,event_type,faction,position_quantities,issue_quantities,availability_before,
            idempotency_key,client_command_id,reverses_id,reversed_by_id,reason,notes,occurred_at,created_at,updated_at)
         SELECT $2,item_id,user_id,type,-quantity,source_location_id,destination_location_id,lot_id,
            event_occurrence_id,event_type,faction,$3,$4,$5,$6,$6,id,$7,$8,'Reversal of '||id,$9,$9,$9
         FROM stock_transactions WHERE id=$1",
    )
    .bind(reversal.original)
    .bind(reversal.id)
    .bind(SqlJson(&reversal.position_quantities))
    .bind(SqlJson(&reversal.issue_quantities))
    .bind(reversal.availability_before)
    .bind(reversal.command)
    .bind(reversal.reversed_by)
    .bind(reversal.reason)
    .bind(reversal.at)
    .execute(&mut **tx)
    .await?;
    // A direct checkout of a consumable also booked its consumption; that row is reversed with it.
    sqlx::query(
        "INSERT INTO stock_transactions (id,item_id,user_id,type,quantity,lot_id,event_occurrence_id,event_type,faction,
            client_command_id,reverses_id,reversed_by_id,reason,notes,occurred_at,created_at,updated_at)
         SELECT gen_random_uuid(),item_id,user_id,type,-quantity,lot_id,event_occurrence_id,event_type,faction,$2,id,$3,$4,
            'Reversal of '||id,$5,$5,$5
         FROM stock_transactions WHERE type='consumed' AND related_entity_type='direct_checkout' AND related_entity_id=$1",
    )
    .bind(reversal.original)
    .bind(reversal.command)
    .bind(reversal.reversed_by)
    .bind(reversal.reason)
    .bind(reversal.at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Sets the lot-less on-hand balance at a location by `quantity`, refusing to dip into reserved or
/// damaged stock. Returns the position quantities (`{position: quantity}`) for the movement row.
pub(crate) async fn adjust_on_hand(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Uuid,
    quantity: i32,
    now: i64,
) -> Result<Value, Failure> {
    let existing: Option<(Uuid, i32, i32)> = sqlx::query_as(
        "SELECT id, quantity_on_hand, quantity_damaged FROM inventory_positions
         WHERE item_id = $1 AND location_id = $2 AND lot_id IS NULL",
    )
    .bind(item)
    .bind(location)
    .fetch_optional(&mut **tx)
    .await?;
    let (position, before, damaged) = existing.unwrap_or_else(|| (Uuid::new_v4(), 0, 0));
    let after = before
        .checked_add(quantity)
        .filter(|balance| *balance >= 0)
        .ok_or(Failure::Conflict(
            "Adjustment exceeds stock at this location or the supported range",
        ))?;
    if quantity < 0
        && i64::from(after) - i64::from(damaged)
            < levels::reserved_at(tx, item, Some(location)).await?
    {
        return Err(Failure::Conflict(
            "Stock at this location is reserved or damaged",
        ));
    }
    sqlx::query(
        "INSERT INTO inventory_positions
             (id, item_id, location_id, quantity_on_hand, quantity_in_transit, quantity_damaged,
              quantity_quarantined, version, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 0, 0, 0, 0, $5, $5)
         ON CONFLICT (item_id, location_id, lot_id) DO UPDATE
         SET quantity_on_hand = EXCLUDED.quantity_on_hand,
             version = inventory_positions.version + 1, updated_at = EXCLUDED.updated_at",
    )
    .bind(position)
    .bind(item)
    .bind(location)
    .bind(after)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(json!({ (position.to_string()): quantity }))
}

/// Changes the on-hand balance of the position for an item, location and lot by `delta`, refusing to take
/// more than its FEFO-available stock. Returns the position id.
pub(crate) async fn apply_position(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Uuid,
    lot: Option<Uuid>,
    delta: i32,
    now: i64,
) -> Result<Uuid, Failure> {
    let position: Option<(Uuid, i32, i64)> = sqlx::query_as(
        "SELECT p.id,p.quantity_on_hand,f.available
         FROM inventory_positions p JOIN rust_fefo_positions($1) f ON f.position_id=p.id
         WHERE p.item_id=$1 AND p.location_id=$2 AND p.lot_id IS NOT DISTINCT FROM $3 FOR UPDATE OF p",
    )
    .bind(item)
    .bind(location)
    .bind(lot)
    .fetch_optional(&mut **tx)
    .await?;
    let (id, before, available) = position.unwrap_or_else(|| (Uuid::new_v4(), 0, 0));
    if delta < 0 && -i64::from(delta) > available {
        return Err(Failure::Conflict(
            "Stock is reserved, quarantined or unavailable at this position",
        ));
    }
    let after = before
        .checked_add(delta)
        .filter(|balance| *balance >= 0)
        .ok_or(Failure::Conflict(
            "Position balance is outside the supported range",
        ))?;
    sqlx::query(
        "INSERT INTO inventory_positions(id,item_id,location_id,lot_id,quantity_on_hand,
            quantity_damaged,quantity_quarantined,quantity_in_transit,version,created_at,updated_at)
         VALUES($1,$2,$3,$4,$5,0,0,0,0,$6,$6) ON CONFLICT(id) DO UPDATE
           SET quantity_on_hand=excluded.quantity_on_hand,version=inventory_positions.version+1,updated_at=excluded.updated_at",
    )
    .bind(id)
    .bind(item)
    .bind(location)
    .bind(lot)
    .bind(after)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Books an approved count: the position's on-hand balance becomes `quantity`.
pub(crate) async fn set_counted(
    tx: &mut Transaction<'_, Postgres>,
    position: Uuid,
    quantity: i32,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE inventory_positions SET quantity_on_hand=$2,last_counted_at=$3,version=version+1,updated_at=$3 WHERE id=$1",
    )
    .bind(position)
    .bind(quantity)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Holds `quantity` units of a position as damaged; they stay on hand.
pub(crate) async fn hold_damaged(
    tx: &mut Transaction<'_, Postgres>,
    position: Uuid,
    quantity: i32,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE inventory_positions SET quantity_damaged=quantity_damaged+$2,version=version+1,updated_at=$3 WHERE id=$1")
        .bind(position)
        .bind(quantity)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Releases damaged units of the lot-less position at a location: repaired units return to use, written-off
/// units leave stock. Returns false when the position no longer holds that many damaged units.
pub(crate) async fn release_damaged(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Uuid,
    quantity: i32,
    write_off: bool,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE inventory_positions SET quantity_damaged=quantity_damaged-$3,
             quantity_on_hand=quantity_on_hand-CASE WHEN $4 THEN $3 ELSE 0 END,version=version+1,updated_at=$5
         WHERE item_id=$1 AND location_id=$2 AND lot_id IS NULL AND quantity_damaged >= $3",
    )
    .bind(item)
    .bind(location)
    .bind(quantity)
    .bind(write_off)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Releases damaged units of a specific position, never below zero damaged units.
pub(crate) async fn release_damaged_at(
    tx: &mut Transaction<'_, Postgres>,
    position: Uuid,
    quantity: i32,
    write_off: bool,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE inventory_positions SET quantity_damaged=greatest(0,quantity_damaged-$2),
           quantity_on_hand=quantity_on_hand-CASE WHEN $3 THEN $2 ELSE 0 END,version=version+1,updated_at=$4 WHERE id=$1",
    )
    .bind(position)
    .bind(quantity)
    .bind(write_off)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Moves on-hand units of the lot-less position at a location into transit, keeping `reserved` units and
/// damaged units back. Returns false when the location lacks that much free stock.
pub(crate) async fn dispatch(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Uuid,
    quantity: i32,
    reserved: i64,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE inventory_positions SET quantity_on_hand = quantity_on_hand - $3,
            quantity_in_transit = quantity_in_transit + $3, version = version + 1, updated_at = $4
         WHERE item_id = $1 AND location_id = $2 AND lot_id IS NULL AND quantity_on_hand::bigint - quantity_damaged - $5 >= $3",
    )
    .bind(item)
    .bind(location)
    .bind(quantity)
    .bind(now)
    .bind(reserved)
    .execute(&mut **tx)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Settles in-transit units of the source position once a transfer line is accounted for. Returns false
/// when the position no longer has that much in transit.
pub(crate) async fn settle_in_transit(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    location: Uuid,
    quantity: i32,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE inventory_positions SET quantity_in_transit = quantity_in_transit - $3,
             version = version + 1, updated_at = $4
         WHERE item_id = $1 AND location_id = $2 AND lot_id IS NULL AND quantity_in_transit >= $3",
    )
    .bind(item)
    .bind(location)
    .bind(quantity)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(updated.rows_affected() == 1)
}

pub(crate) struct SettledIssue {
    pub(crate) positions: std::collections::BTreeMap<Uuid, i32>,
    pub(crate) issues: std::collections::BTreeMap<String, i32>,
}

/// Applies a physical return or custody write-off against the exact quantities issued on the order.
pub(crate) async fn settle_order_issue(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    item: Uuid,
    quantity: i32,
    destination: Option<Uuid>,
    requires_lot: bool,
    now: i64,
) -> Result<SettledIssue, Failure> {
    use std::collections::BTreeMap;

    let allocations: Vec<(String, Option<Uuid>, i64)> = sqlx::query_as(
        "WITH settled AS (
            SELECT issue.key,sum(issue.value::bigint) quantity
            FROM stock_transactions t CROSS JOIN LATERAL jsonb_each_text(t.issue_quantities) issue
            WHERE t.order_id=$1 AND t.item_id=$2 AND t.type IN ('checkin','written_off')
            GROUP BY issue.key
         )
         SELECT t.id::text||':'||allocation.key,coalesce(p.lot_id,t.lot_id),
            -allocation.value::bigint-coalesce(s.quantity,0)::bigint
         FROM stock_transactions t
         CROSS JOIN LATERAL (
            SELECT key,value FROM jsonb_each_text(t.position_quantities)
            UNION ALL SELECT 'unlocated',(-t.quantity)::text WHERE t.position_quantities='{}'
         ) allocation
         LEFT JOIN inventory_positions p ON p.id=nullif(allocation.key,'unlocated')::uuid
         LEFT JOIN settled s ON s.key=t.id::text||':'||allocation.key
         WHERE t.order_id=$1 AND t.item_id=$2 AND t.type='checkout' AND t.quantity>0
           AND t.asset_instance_id IS NULL AND t.reverses_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM stock_transactions r WHERE r.reverses_id=t.id)
           AND allocation.value::bigint<0
         ORDER BY t.created_at,t.id,allocation.key",
    )
    .bind(order)
    .bind(item)
    .fetch_all(&mut **tx)
    .await?;
    let mut result = SettledIssue {
        positions: BTreeMap::new(),
        issues: BTreeMap::new(),
    };
    let mut remaining = quantity;
    for (issue, lot, open) in allocations {
        if remaining == 0 {
            break;
        }
        if requires_lot && lot.is_none() {
            return Err(Failure::Conflict("Issued stock has no lot provenance"));
        }
        let take = open.clamp(0, i64::from(remaining)) as i32;
        if take == 0 {
            continue;
        }
        if let Some(location) = destination {
            let position = apply_position(tx, item, location, lot, take, now).await?;
            *result.positions.entry(position).or_default() += take;
        }
        result.issues.insert(issue, take);
        remaining -= take;
    }
    if remaining > 0 {
        return Err(Failure::Conflict(
            "Return exceeds the remaining issued quantities for the selected custody or lot",
        ));
    }
    Ok(result)
}

pub(crate) async fn available(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT available::integer FROM rust_item_stock($1)")
        .bind(item)
        .fetch_one(&mut **tx)
        .await
}
