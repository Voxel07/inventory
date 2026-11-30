//! Damage reports (Quarkus contract): report damage on an item position, a serialized asset or a kit, then
//! repair, write off or triage it. Repair cases resolve their own reports through the repair workflow.

use crate::integration::api;
use crate::operations::contracts::BulkDamageReport;
use crate::operations::contracts::Role;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::Page;
use crate::operations::kernel::timestamp;
use crate::operations::stock::ledger;
use crate::operations::stock::ledger::Movement;
use crate::operations::stock::levels;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::Transaction;
use uuid::Uuid;

const SELECT: &str = "SELECT d.id,d.item_id,i.name,p.location_id,l.full_code,d.quantity,
    d.repaired_quantity,d.written_off_quantity,d.severity,d.status,d.description,d.resolution_notes
    FROM damage_reports d JOIN items i ON i.id=d.item_id
    JOIN LATERAL jsonb_object_keys(d.position_quantities) AS allocation(position_id)
        ON d.position_quantities <> '{}' AND NOT EXISTS (
           SELECT 1 FROM jsonb_object_keys(d.position_quantities) AS other(position_id)
           WHERE other.position_id <> allocation.position_id)
    JOIN inventory_positions p ON p.id=allocation.position_id::uuid AND p.item_id=i.id
    JOIN storage_locations l ON l.id=p.location_id";

const VISIBLE: &str = "i.access_policy_id IS NULL AND i.ownership_type='organization'
    AND i.tracking_mode='bulk' AND i.quantity_decimals=0 AND d.asset_instance_id IS NULL
    AND p.lot_id IS NULL AND l.access_policy_id IS NULL";

type DamageRow = (
    Uuid,
    Uuid,
    String,
    Uuid,
    String,
    i32,
    i32,
    i32,
    String,
    String,
    String,
    Option<String>,
);

fn report(
    (
        id,
        item_id,
        item_name,
        location_id,
        location_code,
        quantity,
        repaired,
        written_off,
        severity,
        status,
        description,
        resolution_notes,
    ): DamageRow,
) -> BulkDamageReport {
    BulkDamageReport {
        id,
        item_id,
        item_name,
        location_id,
        location_code,
        quantity,
        repaired,
        written_off,
        severity,
        status,
        description,
        resolution_notes,
    }
}

async fn read(connection: &mut PgConnection, id: Uuid) -> Result<BulkDamageReport, Failure> {
    let sql = format!("{SELECT} WHERE {VISIBLE} AND d.id=$1");
    let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(report(row))
}

pub(crate) async fn lock_report(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<BulkDamageReport, Failure> {
    let initial = read(transaction, id).await?;
    levels::lock_item(transaction, initial.item_id).await?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM damage_reports WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(Failure::NotFound)?;
    read(transaction, id).await
}

pub(crate) async fn apply_resolution(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    report: &BulkDamageReport,
    quantity: i32,
    write_off: bool,
    notes: Option<&str>,
    key: Uuid,
    now: i64,
) -> Result<(), Failure> {
    let outstanding = report.quantity - report.repaired - report.written_off;
    if !(1..=outstanding).contains(&quantity) {
        return Err(Failure::Invalid(
            "Resolution exceeds the outstanding damaged quantity".into(),
        ));
    }
    let before: i64 = sqlx::query_scalar("SELECT available FROM rust_item_stock($1)")
        .bind(report.item_id)
        .fetch_one(&mut **transaction)
        .await?;
    if !ledger::release_damaged(
        transaction,
        report.item_id,
        report.location_id,
        quantity,
        write_off,
        now,
    )
    .await?
    {
        return Err(Failure::Conflict("The damaged stock position changed"));
    }
    let (repaired, written_off, kind) = if write_off {
        (
            report.repaired,
            report.written_off + quantity,
            "written_off",
        )
    } else {
        (report.repaired + quantity, report.written_off, "repaired")
    };
    let status = if quantity != outstanding {
        "in_review"
    } else if written_off == 0 {
        "repaired"
    } else if repaired == 0 {
        "written_off"
    } else {
        "resolved"
    };
    sqlx::query(
        "UPDATE damage_reports SET repaired_quantity=$2,written_off_quantity=$3,status=$4,
             resolution_notes=$5,handler_id=$6,updated_at=$7 WHERE id=$1",
    )
    .bind(report.id)
    .bind(repaired)
    .bind(written_off)
    .bind(status)
    .bind(notes)
    .bind(ctx.actor_id())
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    record_movement(
        ctx,
        transaction,
        report,
        kind,
        quantity,
        notes,
        before,
        key,
        now,
    )
    .await?;
    // Repair cases resolve damage like the damage endpoint, so they announce it the same way.
    api::record(
        transaction,
        api::Event {
            aggregate_type: "damage_report",
            aggregate_id: report.id,
            event_type: "damage.resolved",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: Some(key),
            payload: json!({"itemId": report.item_id.to_string(), "type": kind, "quantity": quantity}),
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

async fn record_movement(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    report: &BulkDamageReport,
    kind: &str,
    quantity: i32,
    notes: Option<&str>,
    before: i64,
    key: Uuid,
    now: i64,
) -> Result<(), sqlx::Error> {
    let after: i64 = sqlx::query_scalar("SELECT available FROM rust_item_stock($1)")
        .bind(report.item_id)
        .fetch_one(&mut **transaction)
        .await?;
    let write_off = kind == "written_off";
    ledger::record(
        transaction,
        &Movement {
            source: write_off.then_some(report.location_id),
            damage_report: Some(report.id),
            client_command: Some(key),
            related: Some(("damage_report", report.id)),
            reason: Some(if write_off {
                "Damage written off"
            } else {
                "Damage repaired"
            }),
            notes,
            availability_before: Some(before as i32),
            availability_after: Some(after as i32),
            ..Movement::new(report.item_id, kind, quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    Ok(())
}

const SEVERITIES: [&str; 5] = ["low", "medium", "high", "critical", "total_loss"];
pub(crate) const STATES: [&str; 10] = [
    "reported",
    "triaged",
    "awaiting_repair",
    "in_review",
    "in_repair",
    "repaired",
    "verified",
    "returned_to_service",
    "written_off",
    "resolved",
];

const VIEW: &str = "jsonb_build_object('id',d.id,'created',d.created_at,'updated',d.updated_at,'itemId',d.item_id,
    'itemName',i.name,'assemblyId',d.assembly_id,'assemblyName',s.name,'amount',d.quantity,
    'repairedAmount',d.repaired_quantity,'writtenOffAmount',d.written_off_quantity,'reportedBy',d.reporter_id,
    'handledBy',d.handler_id,'orderId',d.order_id,'description',d.description,'severity',d.severity,'status',d.status,
    'timestamp',d.created_at,'assetInstanceId',d.asset_instance_id,'assetCode',a.asset_code,'handoverId',d.handover_id,
    'safetyImpact',d.safety_impact,'resolutionNotes',d.resolution_notes,'repairCaseId',c.id,'repairStatus',c.status,
    'expand',jsonb_strip_nulls(jsonb_build_object('reportedBy',jsonb_build_object('id',r.id,'name',r.name),
      'handledBy',CASE WHEN h.id IS NULL THEN NULL ELSE jsonb_build_object('id',h.id,'name',h.name) END)),
    '_private',coalesce(i.access_policy_id IS NOT NULL,false))
    FROM damage_reports d LEFT JOIN items i ON i.id=d.item_id LEFT JOIN assemblies s ON s.id=d.assembly_id
    LEFT JOIN asset_instances a ON a.id=d.asset_instance_id LEFT JOIN repair_cases c ON c.damage_report_id=d.id
    JOIN app_users r ON r.id=d.reporter_id LEFT JOIN app_users h ON h.id=d.handler_id";

async fn view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {VIEW} WHERE d.id=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

/// Damage report listing filters.
pub(crate) struct DamageFilter {
    pub(crate) item: Option<Uuid>,
    pub(crate) asset: Option<Uuid>,
    pub(crate) assembly: Option<Uuid>,
    /// A LIKE pattern; empty matches every report.
    pub(crate) search: String,
    pub(crate) statuses: Vec<String>,
    pub(crate) page: Page,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    filter: DamageFilter,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let DamageFilter {
        item,
        asset,
        assembly,
        search,
        statuses,
        page,
    } = filter;
    // The organization-wide history is warehouse data; one item's, asset's or kit's history is scoped by access.
    if item.is_none() && asset.is_none() && assembly.is_none() {
        ctx.actor.require(Role::WarehouseCrew)?;
    }
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {VIEW} WHERE (i.id IS NULL OR rust_policy_visible(i.access_policy_id,$1,false))
           AND ($2::uuid IS NULL OR d.item_id=$2) AND ($3::uuid IS NULL OR d.asset_instance_id=$3)
           AND ($4::uuid IS NULL OR d.assembly_id=$4) AND (cardinality($5::text[])=0 OR d.status=ANY($5))
           AND ($6='' OR concat_ws(' ',d.description,i.name,s.name,a.asset_code) ILIKE '%'||$6||'%')
         ORDER BY d.created_at DESC,d.id DESC LIMIT $7 OFFSET $8"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(item)
        .bind(asset)
        .bind(assembly)
        .bind(&statuses)
        .bind(search)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

/// Explicit historical dates are administrator-controlled imports; audit updates remain at server time.
fn historical(ctx: &Ctx, value: Option<i64>, now: i64) -> Result<i64, Failure> {
    match value {
        None => Ok(now),
        Some(value) => {
            ctx.actor.require(Role::Admin)?;
            if value > now {
                return Err(Failure::Invalid(
                    "Historical date must not be in the future".into(),
                ));
            }
            Ok(value)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DamageInput {
    item_id: Option<Uuid>,
    #[serde(default)]
    amount: i32,
    description: Option<String>,
    severity: Option<String>,
    order_id: Option<Uuid>,
    idempotency_key: Option<Uuid>,
    asset_instance_id: Option<Uuid>,
    handover_id: Option<Uuid>,
    #[serde(default)]
    safety_impact: bool,
    assembly_id: Option<Uuid>,
    occurred_at: Option<i64>,
    position_id: Option<Uuid>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: DamageInput) -> Result<Value, Failure> {
    if input.amount < 1 {
        return Err(Failure::Validation(
            "amount: must be greater than or equal to 1".into(),
        ));
    }
    let description = input
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if description.is_empty() || description.chars().count() > 2000 {
        return Err(Failure::Validation("description: must not be blank".into()));
    }
    let Some(severity) = input
        .severity
        .as_deref()
        .filter(|severity| SEVERITIES.contains(severity))
    else {
        return Err(Failure::Validation("severity: must not be null".into()));
    };
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    if let Some(key) = input.idempotency_key {
        crate::operations::kernel::commands::lock(&mut tx, key).await?;
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM damage_reports WHERE idempotency_key=$1")
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(existing) = existing {
            let result = view(&mut tx, existing).await?;
            tx.commit().await?;
            return Ok(result);
        }
    }
    let now = timestamp(&mut tx).await?;
    let occurred = historical(ctx, input.occurred_at, now)?;
    if input.item_id.is_some() == input.assembly_id.is_some() {
        return Err(Failure::Invalid(
            "Exactly one of itemId or assemblyId is required".into(),
        ));
    }
    let mut tracking = None;
    if let Some(item) = input.item_id {
        tracking = Some(
            sqlx::query_scalar::<_, String>(
                "SELECT tracking_mode FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,true) FOR UPDATE",
            )
            .bind(item)
            .bind(ctx.actor_id())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?,
        );
    }
    if let Some(assembly) = input.assembly_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM assemblies WHERE id=$1 AND active")
            .bind(assembly)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    if let Some(order) = input.order_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM orders WHERE id=$1")
            .bind(order)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    if let Some(handover) = input.handover_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM custody_handovers WHERE id=$1")
            .bind(handover)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    let id = Uuid::new_v4();
    let mut positions = json!({});
    if let Some(asset) = input.asset_instance_id {
        let Some(item) = input.item_id else {
            return Err(Failure::Invalid(
                "An asset can only be reported with its item".into(),
            ));
        };
        let condition = if input.safety_impact {
            "unsafe"
        } else {
            "damaged"
        };
        let updated = sqlx::query(
            "UPDATE asset_instances SET condition_status=$3,
               availability_status=CASE WHEN availability_status IN ('available','damaged') THEN 'damaged' ELSE availability_status END,
               version=version+1,updated_at=$4 WHERE id=$1 AND item_id=$2 AND active",
        )
        .bind(asset)
        .bind(item)
        .bind(condition)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(Failure::Invalid(
                "Asset does not belong to the damaged item".into(),
            ));
        }
        if input.amount != 1 {
            return Err(Failure::Invalid(
                "Serialized asset damage quantity must be 1".into(),
            ));
        }
        if input.position_id.is_some() {
            return Err(Failure::Invalid(
                "Select a stock position only for bulk or lot damage".into(),
            ));
        }
    } else if tracking.as_deref() == Some("serialized") {
        return Err(Failure::Invalid(
            "assetInstanceId is required for serialized item damage".into(),
        ));
    } else if let Some(item) = input.item_id {
        positions = damage_position(
            &mut tx,
            item,
            tracking.as_deref(),
            input.position_id,
            input.amount,
            now,
        )
        .await?;
    } else if input.position_id.is_some() {
        return Err(Failure::Invalid(
            "Select a stock position only for bulk or lot damage".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO damage_reports (id,item_id,assembly_id,asset_instance_id,order_id,handover_id,reporter_id,quantity,
           repaired_quantity,written_off_quantity,safety_impact,description,severity,status,idempotency_key,
           position_quantities,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,0,0,$9,$10,$11,'reported',$12,$13,$14,$15)",
    )
    .bind(id)
    .bind(input.item_id)
    .bind(input.assembly_id)
    .bind(input.asset_instance_id)
    .bind(input.order_id)
    .bind(input.handover_id)
    .bind(ctx.actor_id())
    .bind(input.amount)
    .bind(input.safety_impact)
    .bind(&description)
    .bind(severity)
    .bind(input.idempotency_key)
    .bind(&positions)
    .bind(occurred)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let mut payload = json!({"quantity":input.amount});
    if let Some(item) = input.item_id {
        payload["itemId"] = json!(item.to_string());
    }
    if let Some(assembly) = input.assembly_id {
        payload["assemblyId"] = json!(assembly.to_string());
    }
    record(
        ctx,
        &mut tx,
        id,
        "damage.reported",
        input.idempotency_key,
        payload,
        now,
    )
    .await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

/// Holds the damaged units on the physical position they were found at (bulk and lot stock).
async fn damage_position(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    tracking: Option<&str>,
    requested: Option<Uuid>,
    quantity: i32,
    now: i64,
) -> Result<Value, Failure> {
    let candidates: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT id,quantity_on_hand-quantity_damaged-quantity_quarantined FROM inventory_positions
         WHERE item_id=$1 AND quantity_on_hand-quantity_damaged-quantity_quarantined>0 ORDER BY created_at,id FOR UPDATE",
    )
    .bind(item)
    .fetch_all(&mut **tx)
    .await?;
    if requested.is_none() && candidates.len() > 1 {
        return Err(Failure::Invalid(
            "Select the physical stock position where the damage occurred".into(),
        ));
    }
    let position = match requested {
        Some(requested) => Some(
            candidates
                .iter()
                .find(|(id, _)| *id == requested)
                .copied()
                .ok_or_else(|| {
                    Failure::Invalid(
                        "Damage position does not hold undamaged stock of this item".into(),
                    )
                })?,
        ),
        None => candidates.first().copied(),
    };
    let Some((position, undamaged)) = position else {
        let (unlocated, held): (i64, i64) = sqlx::query_as(
            "SELECT greatest(0,(SELECT on_hand FROM rust_item_stock($1))-coalesce((SELECT sum(quantity_on_hand)
               FROM inventory_positions WHERE item_id=$1),0))::bigint,
              coalesce((SELECT sum(quantity-repaired_quantity-written_off_quantity) FROM damage_reports
               WHERE item_id=$1 AND position_quantities='{}' AND asset_instance_id IS NULL
                 AND status NOT IN ('resolved','returned_to_service','written_off')),0)::bigint",
        )
        .bind(item)
        .fetch_one(&mut **tx)
        .await?;
        if tracking != Some("bulk") || unlocated - held < i64::from(quantity) {
            return Err(Failure::Conflict(
                "No stored stock matches the damage; report issued damage through its custody/return workflow",
            ));
        }
        return Ok(json!({}));
    };
    if quantity > undamaged {
        return Err(Failure::Invalid(
            "Damage exceeds stock at the selected position".into(),
        ));
    }
    ledger::hold_damaged(tx, position, quantity, now).await?;
    Ok(json!({(position.to_string()):quantity}))
}

async fn record(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    event: &str,
    command: Option<Uuid>,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "damage_report",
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolutionInput {
    status: Option<String>,
    amount: Option<i32>,
    notes: Option<String>,
    idempotency_key: Option<Uuid>,
    description: Option<String>,
    severity: Option<String>,
    occurred_at: Option<i64>,
}

type ReportRow = (
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    i32,
    i32,
    i32,
    i64,
    Option<String>,
    Value,
    Option<String>,
);

pub(crate) async fn resolve(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ResolutionInput,
) -> Result<Value, Failure> {
    if input.amount.is_some_and(|amount| amount < 1) {
        return Err(Failure::Validation(
            "amount: must be greater than or equal to 1".into(),
        ));
    }
    if input
        .status
        .as_deref()
        .is_some_and(|status| !STATES.contains(&status))
        || input
            .severity
            .as_deref()
            .is_some_and(|severity| !SEVERITIES.contains(&severity))
    {
        return Err(Failure::Validation(
            "status, severity: invalid value".into(),
        ));
    }
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    let row: Option<ReportRow> = sqlx::query_as(
        "SELECT d.item_id,d.assembly_id,d.asset_instance_id,d.quantity,d.repaired_quantity,d.written_off_quantity,
           d.created_at,c.status,d.position_quantities,d.resolution_notes
         FROM damage_reports d LEFT JOIN items i ON i.id=d.item_id LEFT JOIN repair_cases c ON c.damage_report_id=d.id
         WHERE d.id=$1 AND (i.id IS NULL OR rust_policy_visible(i.access_policy_id,$2,true)) FOR UPDATE OF d",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *tx)
    .await?;
    let Some((
        item,
        assembly,
        asset,
        quantity,
        repaired,
        written_off,
        created,
        repair,
        positions,
        notes_before,
    )) = row
    else {
        return Err(Failure::NotFound);
    };
    if input.status.is_some()
        && repair
            .as_deref()
            .is_some_and(|status| !matches!(status, "returned_to_service" | "written_off"))
    {
        return Err(Failure::Conflict(
            "Resolve this damage through its active repair case",
        ));
    }
    if let Some(key) = input.idempotency_key {
        let existing: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT damage_report_id FROM stock_transactions WHERE idempotency_key=$1",
        )
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(Some(report)) if report == id => {
                let result = view(&mut tx, id).await?;
                tx.commit().await?;
                return Ok(result);
            }
            Some(_) => {
                return Err(Failure::Conflict(
                    "Idempotency key is already used by another stock transaction",
                ));
            }
            None => {}
        }
    }
    if input.status.as_deref() == Some("written_off") {
        ctx.actor.require(Role::Admin)?;
    }
    if let Some(item) = item {
        sqlx::query("SELECT 1 FROM items WHERE id=$1 FOR UPDATE")
            .bind(item)
            .execute(&mut *tx)
            .await?;
    }
    let now = timestamp(&mut tx).await?;
    let occurred = historical(ctx, input.occurred_at, now)?;
    if occurred < created {
        return Err(Failure::Invalid(
            "Resolution date precedes damage report".into(),
        ));
    }
    if let Some(description) = &input.description {
        if description.trim().is_empty() {
            return Err(Failure::Invalid(
                "Damage description must not be blank".into(),
            ));
        }
        sqlx::query("UPDATE damage_reports SET description=$2 WHERE id=$1")
            .bind(id)
            .bind(description.trim())
            .execute(&mut *tx)
            .await?;
    }
    if let Some(severity) = &input.severity {
        sqlx::query("UPDATE damage_reports SET severity=$2 WHERE id=$1")
            .bind(id)
            .bind(severity)
            .execute(&mut *tx)
            .await?;
    }
    let Some(status) = input.status.as_deref() else {
        sqlx::query("UPDATE damage_reports SET updated_at=$2 WHERE id=$1")
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let severity: String =
            sqlx::query_scalar("SELECT severity FROM damage_reports WHERE id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        record(
            ctx,
            &mut tx,
            id,
            "damage.updated",
            input.idempotency_key,
            json!({"severity":severity}),
            now,
        )
        .await?;
        let result = view(&mut tx, id).await?;
        tx.commit().await?;
        return Ok(result);
    };
    let amount = input.amount.unwrap_or(1);
    let unresolved = quantity - repaired - written_off;
    if amount > unresolved {
        return Err(Failure::Invalid(format!(
            "Resolution quantity exceeds unresolved damage quantity {unresolved}"
        )));
    }
    if !matches!(status, "repaired" | "written_off" | "in_review") {
        return Err(Failure::Invalid(
            "Unsupported damage resolution status".into(),
        ));
    }
    let notes = input
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|notes| !notes.is_empty());
    let combined = match (
        notes_before.filter(|before| !before.trim().is_empty()),
        notes,
    ) {
        (Some(before), Some(note)) => Some(format!("{before}\n{note}")),
        (before, note) => note.map(str::to_string).or(before),
    };
    let mut payload = json!({"quantity":amount});
    if let Some(item) = item {
        payload["itemId"] = json!(item.to_string());
    }
    if let Some(assembly) = assembly {
        payload["assemblyId"] = json!(assembly.to_string());
    }
    if status == "in_review" {
        sqlx::query("UPDATE damage_reports SET status='in_review',handler_id=$2,resolution_notes=$3,updated_at=$4 WHERE id=$1")
            .bind(id).bind(ctx.actor_id()).bind(&combined).bind(now).execute(&mut *tx).await?;
        record(
            ctx,
            &mut tx,
            id,
            "damage.triaged",
            input.idempotency_key,
            payload,
            now,
        )
        .await?;
        let result = view(&mut tx, id).await?;
        tx.commit().await?;
        return Ok(result);
    }
    let write_off = status == "written_off";
    let (repaired, written_off) = if write_off {
        (repaired, written_off + amount)
    } else {
        (repaired + amount, written_off)
    };
    let next = if quantity - repaired - written_off > 0 {
        "in_review"
    } else if repaired == quantity {
        "repaired"
    } else if written_off == quantity {
        "written_off"
    } else {
        "resolved"
    };
    let Some(item) = item else {
        sqlx::query("UPDATE damage_reports SET repaired_quantity=$2,written_off_quantity=$3,status=$4,handler_id=$5,
            resolution_notes=$6,updated_at=$7 WHERE id=$1")
            .bind(id).bind(repaired).bind(written_off).bind(next).bind(ctx.actor_id()).bind(&combined).bind(now)
            .execute(&mut *tx).await?;
        record(
            ctx,
            &mut tx,
            id,
            "damage.resolved",
            input.idempotency_key,
            json!({"assemblyId":assembly.map(|a| a.to_string()),"type":status,"quantity":amount}),
            now,
        )
        .await?;
        let result = view(&mut tx, id).await?;
        tx.commit().await?;
        return Ok(result);
    };
    let before: i64 = sqlx::query_scalar("SELECT available FROM rust_item_stock($1)")
        .bind(item)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE damage_reports SET repaired_quantity=$2,written_off_quantity=$3,status=$4,handler_id=$5,
        resolution_notes=$6,updated_at=$7 WHERE id=$1")
        .bind(id).bind(repaired).bind(written_off).bind(next).bind(ctx.actor_id()).bind(&combined).bind(now)
        .execute(&mut *tx).await?;
    // The held units leave the damaged count of their position; written-off units leave stock as well.
    if let Some(position) = positions
        .as_object()
        .and_then(|map| map.keys().next())
        .and_then(|key| key.parse::<Uuid>().ok())
    {
        ledger::release_damaged_at(&mut tx, position, amount, write_off, now).await?;
    }
    let mut source: Option<Uuid> = None;
    if let Some(asset) = asset {
        if write_off {
            source =
                sqlx::query_scalar("SELECT current_location_id FROM asset_instances WHERE id=$1")
                    .bind(asset)
                    .fetch_one(&mut *tx)
                    .await?;
            sqlx::query("UPDATE asset_instances SET availability_status='written_off',active=false,version=version+1,updated_at=$2 WHERE id=$1")
                .bind(asset).bind(now).execute(&mut *tx).await?;
        } else {
            sqlx::query(
                "UPDATE asset_instances SET condition_status=CASE WHEN EXISTS(SELECT 1 FROM damage_reports d WHERE d.asset_instance_id=$1
                     AND d.status NOT IN ('resolved','repaired','returned_to_service','written_off')) THEN condition_status ELSE 'good' END,
                   version=version+1,updated_at=$2 WHERE id=$1",
            )
            .bind(asset).bind(now).execute(&mut *tx).await?;
            sqlx::query(
                "UPDATE asset_instances SET availability_status=CASE WHEN condition_status IN ('damaged','unsafe') THEN 'damaged' ELSE 'available' END
                 WHERE id=$1 AND availability_status IN ('available','damaged')",
            )
            .bind(asset).execute(&mut *tx).await?;
        }
    } else if write_off {
        source = sqlx::query_scalar("SELECT storage_location_id FROM items WHERE id=$1")
            .bind(item)
            .fetch_one(&mut *tx)
            .await?;
    }
    let after: i64 = sqlx::query_scalar("SELECT available FROM rust_item_stock($1)")
        .bind(item)
        .fetch_one(&mut *tx)
        .await?;
    let order: Option<Uuid> = sqlx::query_scalar("SELECT order_id FROM damage_reports WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    ledger::record(
        &mut tx,
        &Movement {
            asset,
            damage_report: Some(id),
            order,
            reason: Some(if write_off {
                "Damage written off"
            } else {
                "Damage repaired"
            }),
            notes: input.notes.as_deref(),
            idempotency_key: input.idempotency_key,
            client_command: input.idempotency_key,
            source,
            related: Some(("damage_report", id)),
            availability_before: Some(before as i32),
            availability_after: Some(after as i32),
            occurred_at: Some(occurred),
            ..Movement::new(item, status, amount, ctx.actor_id(), now)
        },
    )
    .await?;
    record(
        ctx,
        &mut tx,
        id,
        "damage.resolved",
        input.idempotency_key,
        json!({"itemId":item.to_string(),"type":status,"quantity":amount}),
        now,
    )
    .await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}
