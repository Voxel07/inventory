use std::collections::{BTreeMap, BTreeSet};

use crate::operations::contracts::{
    ReceiptInput, ReceiptLine, StockCommand, Transfer, TransferInput, TransferStatus,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    kernel::Failure, kernel::commands, kernel::timestamp, kernel::validated_text, stock::levels,
    storage::locations,
};

const COLUMNS: &str = "jsonb_build_object('id',t.id,'transferNumber',t.transfer_number,
    'sourceLocationId',t.source_location_id,'destinationLocationId',t.destination_location_id,'status',t.status,
    'requestedById',t.requested_by,'receivedById',t.received_by,'dispatchedAt',t.dispatched_at,
    'receivedAt',t.received_at,'idempotencyKey',t.idempotency_key,'notes',t.notes,
    'lines',(SELECT COALESCE(jsonb_agg(jsonb_build_object(
        'id', line.id, 'itemId', i.id, 'itemName', i.name, 'assetInstanceId', line.asset_instance_id,
        'assetCode', a.asset_code, 'lotId', line.lot_id,
        'requestedQuantity', line.requested_quantity, 'pickedQuantity', line.picked_quantity,
        'receivedQuantity', line.received_quantity, 'discrepancyQuantity', line.discrepancy_quantity,
        'discrepancyNotes', line.discrepancy_notes
    ) ORDER BY i.id), '[]') FROM inventory_transfer_lines line JOIN items i ON i.id = line.item_id
      LEFT JOIN asset_instances a ON a.id = line.asset_instance_id WHERE line.transfer_id = t.id))";
const FROM: &str = "FROM inventory_transfers t
    JOIN storage_locations src ON src.id = t.source_location_id
    JOIN storage_locations dst ON dst.id = t.destination_location_id";
const VISIBLE: &str = "src.access_policy_id IS NULL AND dst.access_policy_id IS NULL
    AND NOT EXISTS (SELECT 1 FROM inventory_transfer_lines line JOIN items i ON i.id = line.item_id
        WHERE line.transfer_id = t.id AND (i.access_policy_id IS NOT NULL
        OR i.tracking_mode <> 'bulk' OR i.quantity_decimals <> 0
        OR line.lot_id IS NOT NULL OR line.asset_instance_id IS NOT NULL))";

type TransferRow = (Json<Transfer>,);

fn transfer((row,): TransferRow) -> Result<Transfer, Failure> {
    Ok(row.0)
}

pub(crate) struct ListFilters<'a> {
    pub(crate) search: &'a str,
    pub(crate) status: Option<&'a str>,
    pub(crate) location: Option<Uuid>,
    pub(crate) item: Option<Uuid>,
}

/// All transfers by default; `status` is one state, `open` (not received or cancelled) or `history`.
pub(crate) async fn list(
    pool: &PgPool,
    filters: ListFilters<'_>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Transfer>, Failure> {
    let status = filters.status.filter(|status| !status.trim().is_empty());
    if status.is_some_and(|status| {
        !matches!(
            status,
            "open"
                | "history"
                | "requested"
                | "picking"
                | "in_transit"
                | "partially_received"
                | "received"
                | "cancelled"
        )
    }) {
        return Err(Failure::Invalid("Unknown task status".into()));
    }
    let sql = format!(
        "SELECT {COLUMNS} {FROM} WHERE {VISIBLE}
           AND (CASE WHEN $3::text IS NULL THEN true
             WHEN $3='open' THEN t.status NOT IN ('received','cancelled')
             WHEN $3='history' THEN t.status IN ('received','cancelled') ELSE t.status=$3 END)
           AND ($4='' OR concat_ws(' ',t.transfer_number,src.name,dst.name,t.notes) ILIKE '%'||$4||'%'
             OR EXISTS(SELECT 1 FROM inventory_transfer_lines line JOIN items i ON i.id=line.item_id
               WHERE line.transfer_id=t.id AND concat_ws(' ',i.name,i.sku) ILIKE '%'||$4||'%'))
           AND ($5::uuid IS NULL OR t.source_location_id=$5 OR t.destination_location_id=$5)
           AND ($6::uuid IS NULL OR EXISTS(SELECT 1 FROM inventory_transfer_lines line
               WHERE line.transfer_id=t.id AND line.item_id=$6))
         ORDER BY t.created_at DESC, t.id DESC LIMIT $1 OFFSET $2"
    );
    let rows: Vec<TransferRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .bind(offset)
        .bind(status)
        .bind(crate::operations::kernel::like_pattern(
            filters.search.trim(),
        ))
        .bind(filters.location)
        .bind(filters.item)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(transfer).collect()
}

pub(crate) async fn get(pool: &PgPool, id: Uuid) -> Result<Transfer, Failure> {
    let mut connection = pool.acquire().await?;
    read(&mut connection, id).await
}

async fn read(connection: &mut PgConnection, id: Uuid) -> Result<Transfer, Failure> {
    let sql = format!("SELECT {COLUMNS} {FROM} WHERE t.id = $1 AND {VISIBLE}");
    let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    transfer(row)
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    input: TransferInput,
) -> Result<Transfer, Failure> {
    if input.source_location_id == input.destination_location_id {
        return Err(Failure::Invalid(
            "Source and destination must differ".into(),
        ));
    }
    if !(1..=200).contains(&input.lines.len()) {
        return Err(Failure::Invalid(
            "A transfer needs between 1 and 200 lines".into(),
        ));
    }
    let notes = match input.notes.as_deref().map(str::trim) {
        Some(notes) if !notes.is_empty() => Some(validated_text(notes, 255, "Notes")?),
        _ => None,
    };
    let mut lines = BTreeMap::new();
    for line in input.lines {
        if line.quantity < 1 || lines.insert(line.item_id, line.quantity).is_some() {
            return Err(Failure::Invalid(
                "Use a positive quantity and one line per item".into(),
            ));
        }
    }
    let payload = json!({
        "source": input.source_location_id,
        "destination": input.destination_location_id,
        "lines": lines,
    });
    let mut transaction = pool.begin().await?;
    let key = input.idempotency_key;
    let kind = "transfer.requested";
    if let Some(result) = replay(ctx, &mut transaction, key, kind, &payload).await? {
        return Ok(result);
    }
    let items: Vec<_> = lines.keys().copied().collect();
    lock_items(&mut transaction, &items).await?;
    lock_locations(
        &mut transaction,
        input.source_location_id,
        input.destination_location_id,
    )
    .await?;
    for (item, quantity) in &lines {
        let available: Option<i32> = sqlx::query_scalar(
            "SELECT quantity_on_hand - quantity_damaged FROM inventory_positions
             WHERE item_id = $1 AND location_id = $2 AND lot_id IS NULL",
        )
        .bind(item)
        .bind(input.source_location_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let reserved =
            levels::reserved_at(&mut transaction, *item, Some(input.source_location_id)).await?;
        if i64::from(available.unwrap_or(0)) - reserved < i64::from(*quantity) {
            return Err(Failure::Conflict(
                "Insufficient stock at the source location",
            ));
        }
    }

    let id = Uuid::new_v4();
    let year: i32 = sqlx::query_scalar("SELECT extract(year FROM now() AT TIME ZONE $1)::int")
        .bind(crate::platform::api::business_timezone())
        .fetch_one(&mut *transaction)
        .await?;
    let number = format!(
        "TR-{year}-{}",
        id.simple().to_string()[..8].to_ascii_uppercase()
    );
    let now = timestamp(&mut transaction).await?;
    sqlx::query(
        "INSERT INTO inventory_transfers
            (id, transfer_number, source_location_id, destination_location_id, requested_by,
             idempotency_key, status, created_at, updated_at, notes)
         VALUES ($1, $2, $3, $4, $5, $6, 'requested', $7, $7, $8)",
    )
    .bind(id)
    .bind(number)
    .bind(input.source_location_id)
    .bind(input.destination_location_id)
    .bind(ctx.actor_id())
    .bind(key)
    .bind(now)
    .bind(notes)
    .execute(&mut *transaction)
    .await?;
    for (item, quantity) in lines {
        sqlx::query(
            "INSERT INTO inventory_transfer_lines
                (id, transfer_id, item_id, requested_quantity, picked_quantity,
                 received_quantity, discrepancy_quantity, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 0, 0, 0, $5, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(id)
        .bind(item)
        .bind(quantity)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
    }
    finish(ctx, transaction, id, key, kind, payload, now).await
}

/// Transfers move whole-unit bulk stock, including externally owned equipment (loan collection and return).
async fn lock_items(
    transaction: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<(), Failure> {
    let locked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM items WHERE id=ANY($1) AND active AND tracking_mode='bulk' AND quantity_decimals=0
           AND access_policy_id IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(ids)
    .fetch_all(&mut **transaction)
    .await?;
    if locked.len() != ids.len() {
        return Err(Failure::NotFound);
    }
    Ok(())
}

/// Replaces the transfer notes when the command carries some.
async fn set_notes(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    notes: Option<&str>,
) -> Result<(), Failure> {
    if let Some(notes) = notes {
        let notes = validated_text(notes, 255, "Notes")?;
        sqlx::query("UPDATE inventory_transfers SET notes=$2 WHERE id=$1")
            .bind(id)
            .bind(notes)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

pub(crate) async fn dispatch(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    command: StockCommand,
) -> Result<Transfer, Failure> {
    let kind = "transfer.dispatched";
    let key = command.idempotency_key;
    let payload = json!({"id": id});
    let mut transaction = pool.begin().await?;
    if let Some(result) = replay(ctx, &mut transaction, key, kind, &payload).await? {
        return Ok(result);
    }
    let transfer = lock_transfer(&mut transaction, id).await?;
    if transfer.status != TransferStatus::Requested {
        return Err(Failure::Conflict(
            "Only requested transfers can be dispatched",
        ));
    }
    lock_stock(&mut transaction, &transfer).await?;
    let now = timestamp(&mut transaction).await?;
    for line in &transfer.lines {
        let reserved = levels::reserved_at(
            &mut transaction,
            line.item_id,
            Some(transfer.source_location_id),
        )
        .await?;
        let dispatched = ledger::dispatch(
            &mut transaction,
            line.item_id,
            transfer.source_location_id,
            line.requested_quantity,
            reserved,
            now,
        )
        .await?;
        if !dispatched {
            return Err(Failure::Conflict(
                "Insufficient stock at the source location",
            ));
        }
        movement(
            ctx,
            &mut transaction,
            &transfer,
            line.item_id,
            "transfer_out",
            line.requested_quantity,
            key,
            now,
        )
        .await?;
    }
    sqlx::query("UPDATE inventory_transfer_lines SET picked_quantity = requested_quantity, updated_at = $2 WHERE transfer_id = $1")
        .bind(id).bind(now).execute(&mut *transaction).await?;
    sqlx::query("UPDATE inventory_transfers SET status = 'in_transit', dispatched_at = $2, updated_at = $2 WHERE id = $1")
        .bind(id).bind(now).execute(&mut *transaction).await?;
    set_notes(&mut transaction, id, command.notes.as_deref()).await?;
    finish(ctx, transaction, id, key, kind, payload, now).await
}

pub(crate) async fn receive(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ReceiptInput,
) -> Result<Transfer, Failure> {
    let kind = "transfer.received";
    let key = input.idempotency_key;
    let input_notes = input.notes.clone();
    let entries = validate_receipt(input.lines)?;
    let payload = json!({"id": id, "lines": entries});
    let mut transaction = pool.begin().await?;
    if let Some(result) = replay(ctx, &mut transaction, key, kind, &payload).await? {
        return Ok(result);
    }
    let transfer = lock_transfer(&mut transaction, id).await?;
    if !matches!(
        transfer.status,
        TransferStatus::InTransit | TransferStatus::PartiallyReceived
    ) {
        return Err(Failure::Conflict("Transfer is not in transit"));
    }
    lock_stock(&mut transaction, &transfer).await?;
    let now = timestamp(&mut transaction).await?;
    for (line_id, receipt) in entries {
        let line = transfer
            .lines
            .iter()
            .find(|line| line.id == line_id)
            .ok_or_else(|| {
                Failure::Invalid("Receipt line does not belong to the transfer".into())
            })?;
        let received = receipt.received_quantity;
        let missing = receipt.discrepancy_quantity;
        let accounted = received + missing;
        let outstanding = line.picked_quantity - line.received_quantity - line.discrepancy_quantity;
        if accounted > outstanding {
            return Err(Failure::Conflict(
                "Receipt exceeds the outstanding quantity",
            ));
        }
        let settled = ledger::settle_in_transit(
            &mut transaction,
            line.item_id,
            transfer.source_location_id,
            accounted,
            now,
        )
        .await?;
        if !settled {
            return Err(Failure::Conflict(
                "In-transit stock no longer matches the transfer",
            ));
        }
        if received > 0 {
            ledger::adjust_on_hand(
                &mut transaction,
                line.item_id,
                transfer.destination_location_id,
                received,
                now,
            )
            .await?;
            movement(
                ctx,
                &mut transaction,
                &transfer,
                line.item_id,
                "transfer_in",
                received,
                key,
                now,
            )
            .await?;
        }
        if missing > 0 {
            movement(
                ctx,
                &mut transaction,
                &transfer,
                line.item_id,
                "missing",
                missing,
                key,
                now,
            )
            .await?;
        }
        sqlx::query(
            "UPDATE inventory_transfer_lines SET received_quantity = received_quantity + $2,
                 discrepancy_quantity = discrepancy_quantity + $3,
                 discrepancy_notes = COALESCE($4, discrepancy_notes), updated_at = $5 WHERE id = $1",
        )
        .bind(line_id).bind(received).bind(missing).bind(receipt.discrepancy_notes).bind(now)
        .execute(&mut *transaction).await?;
    }
    let complete: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM inventory_transfer_lines
         WHERE transfer_id = $1 AND received_quantity + discrepancy_quantity <> picked_quantity)",
    )
    .bind(id)
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query(
        "UPDATE inventory_transfers SET status = $2, received_by = $3,
            received_at = CASE WHEN $4 THEN $5 ELSE NULL END, updated_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(if complete {
        "received"
    } else {
        "partially_received"
    })
    .bind(ctx.actor_id())
    .bind(complete)
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    set_notes(&mut transaction, id, input_notes.as_deref()).await?;
    finish(ctx, transaction, id, key, kind, payload, now).await
}

fn validate_receipt(lines: Vec<ReceiptLine>) -> Result<BTreeMap<Uuid, ReceiptLine>, Failure> {
    if !(1..=200).contains(&lines.len()) {
        return Err(Failure::Invalid(
            "A receipt needs between 1 and 200 lines".into(),
        ));
    }
    let mut entries = BTreeMap::new();
    for mut line in lines {
        if line.received_quantity < 0
            || line.discrepancy_quantity < 0
            || !line
                .received_quantity
                .checked_add(line.discrepancy_quantity)
                .is_some_and(|quantity| quantity > 0)
        {
            return Err(Failure::Invalid(
                "Receipt quantities must account for at least one unit per line".into(),
            ));
        }
        if line.discrepancy_quantity > 0 {
            line.discrepancy_notes = Some(validated_text(
                line.discrepancy_notes.as_deref().unwrap_or_default(),
                255,
                "Discrepancy note",
            )?);
        } else {
            line.discrepancy_notes = None;
        }
        if entries.insert(line.transfer_line_id, line).is_some() {
            return Err(Failure::Invalid(
                "A receipt cannot repeat a transfer line".into(),
            ));
        }
    }
    Ok(entries)
}

pub(crate) async fn cancel(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    command: StockCommand,
) -> Result<Transfer, Failure> {
    let kind = "transfer.cancelled";
    let key = command.idempotency_key;
    let command_notes = command.notes.clone();
    let payload = json!({"id": id});
    let mut transaction = pool.begin().await?;
    if let Some(result) = replay(ctx, &mut transaction, key, kind, &payload).await? {
        return Ok(result);
    }
    let transfer = lock_transfer(&mut transaction, id).await?;
    if transfer.status != TransferStatus::Requested {
        return Err(Failure::Conflict(
            "Only undispatched transfers can be cancelled",
        ));
    }
    let now = timestamp(&mut transaction).await?;
    sqlx::query(
        "UPDATE inventory_transfers SET status = 'cancelled', updated_at = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    set_notes(&mut transaction, id, command_notes.as_deref()).await?;
    finish(ctx, transaction, id, key, kind, payload, now).await
}

async fn lock_transfer(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Transfer, Failure> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM inventory_transfers WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(Failure::NotFound)?;
    read(transaction, id).await
}

async fn lock_locations(
    transaction: &mut Transaction<'_, Postgres>,
    source: Uuid,
    destination: Uuid,
) -> Result<(), Failure> {
    let ids = if source < destination {
        [source, destination]
    } else {
        [destination, source]
    };
    for id in ids {
        locations::lock_active(transaction, id).await?;
    }
    Ok(())
}

async fn lock_stock(
    transaction: &mut Transaction<'_, Postgres>,
    transfer: &Transfer,
) -> Result<(), Failure> {
    let ids = transfer
        .lines
        .iter()
        .map(|line| line.item_id)
        .collect::<BTreeSet<_>>();
    let ids: Vec<_> = ids.into_iter().collect();
    lock_items(transaction, &ids).await?;
    lock_locations(
        transaction,
        transfer.source_location_id,
        transfer.destination_location_id,
    )
    .await
}

async fn movement(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    transfer: &Transfer,
    item: Uuid,
    kind: &str,
    quantity: i32,
    command: Uuid,
    now: i64,
) -> Result<(), sqlx::Error> {
    let source = (kind == "transfer_out").then_some(transfer.source_location_id);
    let destination = (kind == "transfer_in").then_some(transfer.destination_location_id);
    let reason = format!("Transfer {}", transfer.transfer_number);
    ledger::record(
        transaction,
        &Movement {
            client_command: Some(command),
            reason: Some(&reason),
            related: Some(("inventory_transfer", transfer.id)),
            source,
            destination,
            ..Movement::new(item, kind, quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    Ok(())
}

async fn replay(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    command: Uuid,
    kind: &str,
    payload: &Value,
) -> Result<Option<Transfer>, Failure> {
    commands::lock(transaction, command).await?;
    let previous: Option<Transfer> =
        commands::result(ctx, transaction, command, kind, payload).await?;
    if let Some(result) = &previous {
        read(transaction, result.id).await?;
    }
    Ok(previous)
}

async fn finish(
    ctx: &Ctx,
    mut transaction: Transaction<'_, Postgres>,
    id: Uuid,
    command: Uuid,
    kind: &str,
    payload: Value,
    now: i64,
) -> Result<Transfer, Failure> {
    let result = read(&mut transaction, id).await?;
    commands::record(ctx, &mut transaction, command, kind, payload, &result, now).await?;
    api::record(
        &mut transaction,
        api::Event {
            aggregate_type: "inventory_transfer",
            aggregate_id: id,
            event_type: kind,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: Some(command),
            // Quarkus: the transfer number, and for receipts whether everything arrived.
            payload: if kind == "transfer.received" {
                json!({"transferNumber": result.transfer_number, "complete": matches!(result.status, crate::operations::contracts::TransferStatus::Received)})
            } else {
                json!({"transferNumber": result.transfer_number})
            },
            occurred_at: now,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(result)
}
