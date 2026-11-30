use crate::operations::contracts::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    kernel::Failure, kernel::Page, kernel::commands, kernel::like_pattern, kernel::optional_note,
    kernel::timestamp, stock::damage,
};

const VIEW: &str = "SELECT jsonb_build_object('id',r.id,'damageReportId',d.id,'itemId',i.id,'itemName',i.name,
    'assemblyName',a.name,'assetCode',asset.asset_code,'damageDescription',d.description,
    'unresolvedQuantity',d.quantity-d.repaired_quantity-d.written_off_quantity,
    'repairedPendingQuantity',r.repaired_pending_quantity,'assetInstanceId',r.asset_instance_id,
    'handoverId',r.handover_id,'status',r.status,'repairOwnerId',u.id,'repairOwnerName',u.name,
    'vendorId',v.id,'vendorName',v.name,'safetyImpact',r.safety_impact,'partsAndCostNotes',r.parts_and_cost_notes,
    'startedAt',r.started_at,'completedAt',r.completed_at,'verificationResult',r.verification_result,
    'approvedById',r.approved_by,'notes',r.notes,'createdAt',r.created_at,'updatedAt',r.updated_at,
    '_private',coalesce(i.access_policy_id,a.access_policy_id) IS NOT NULL)
    FROM repair_cases r JOIN damage_reports d ON d.id=r.damage_report_id
    LEFT JOIN items i ON i.id=d.item_id LEFT JOIN assemblies a ON a.id=d.assembly_id
    LEFT JOIN asset_instances asset ON asset.id=r.asset_instance_id
    LEFT JOIN app_users u ON u.id=r.repair_owner_id LEFT JOIN vendors v ON v.id=r.repair_vendor_id";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Filters {
    search: Option<String>,
    status: Option<String>,
    item_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    filters: Filters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!("{VIEW} WHERE inventory_resource_visible('damage',d.id,$1,$2,true)
        AND ($3='' OR concat_ws(' ',i.name,i.sku,a.name,asset.asset_code,d.description,r.notes) ILIKE '%'||$3||'%')
        AND ($4::text IS NULL OR r.status=$4) AND ($5::uuid IS NULL OR i.id=$5)
        ORDER BY r.created_at DESC,r.id LIMIT $6 OFFSET $7");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ctx.actor.account.role == Role::Admin)
        .bind(like_pattern(filters.search.as_deref().unwrap_or_default()))
        .bind(filters.status)
        .bind(filters.item_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

async fn view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("{VIEW} WHERE r.id=$1");
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Create {
    damage_report_id: Uuid,
    repair_owner_id: Option<Uuid>,
    vendor_id: Option<Uuid>,
    parts_and_cost_notes: Option<String>,
    notes: Option<String>,
    occurred_at: Option<i64>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: Create) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    let report = damage::lock_report(&mut tx, input.damage_report_id).await?;
    if let Some(id) =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM repair_cases WHERE damage_report_id=$1")
            .bind(report.id)
            .fetch_optional(&mut *tx)
            .await?
    {
        return view(&mut tx, id).await;
    }
    if report.quantity <= report.repaired + report.written_off {
        return Err(Failure::Conflict("Damage report is already resolved"));
    }
    let now = timestamp(&mut tx).await?;
    let occurred = input.occurred_at.unwrap_or(now);
    let created: i64 = sqlx::query_scalar("SELECT created_at FROM damage_reports WHERE id=$1")
        .bind(report.id)
        .fetch_one(&mut *tx)
        .await?;
    if occurred < created || occurred > now {
        return Err(Failure::Invalid(
            "Repair date must be after the damage report and no later than now".into(),
        ));
    }
    let owner = input.repair_owner_id.unwrap_or_else(|| ctx.actor_id());
    validate_assignments(&mut tx, Some(owner), input.vendor_id).await?;
    let notes = note(input.notes.as_deref())?;
    let parts = note(input.parts_and_cost_notes.as_deref())?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO repair_cases (id,damage_report_id,asset_instance_id,handover_id,repair_owner_id,
        repair_vendor_id,safety_impact,status,notes,parts_and_cost_notes,created_at,updated_at)
        SELECT $1,d.id,d.asset_instance_id,d.handover_id,$3,$4,d.safety_impact,'reported',$5,$6,$7,$8
        FROM damage_reports d WHERE d.id=$2")
        .bind(id).bind(report.id).bind(owner).bind(input.vendor_id).bind(notes).bind(parts).bind(occurred).bind(now)
        .execute(&mut *tx).await?;
    emit(ctx, &mut tx, id, report.id, "created", None, now).await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transition {
    status: String,
    amount: Option<i32>,
    repair_owner_id: Option<Uuid>,
    vendor_id: Option<Uuid>,
    verification_result: Option<String>,
    notes: Option<String>,
    idempotency_key: Option<Uuid>,
    occurred_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Stage {
    status: String,
    repaired_pending_quantity: i32,
    created_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
}

pub(crate) async fn transition(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Transition,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    let key = input.idempotency_key.unwrap_or_else(Uuid::new_v4);
    let action = "repair.transition";
    let payload = json!({"id":id,"input":input});
    if input.status == "written_off" {
        ctx.actor.require(Role::Admin)?;
    }
    commands::lock(&mut tx, key).await?;
    let report_id =
        sqlx::query_scalar::<_, Uuid>("SELECT damage_report_id FROM repair_cases WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    let report = damage::lock_report(&mut tx, report_id).await?;
    if let Some(result) = commands::result::<Value>(ctx, &mut tx, key, action, &payload).await? {
        return Ok(result);
    }
    let current: Stage = sqlx::query_as(
        "SELECT status,repaired_pending_quantity,created_at,started_at,completed_at
        FROM repair_cases WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !matches!(
        (current.status.as_str(), input.status.as_str()),
        ("reported", "triaged")
            | ("triaged", "awaiting_repair")
            | ("awaiting_repair", "in_repair")
            | ("in_repair", "repaired")
            | ("repaired", "verified")
            | ("verified", "returned_to_service")
            | (
                "reported" | "triaged" | "awaiting_repair" | "in_repair",
                "written_off"
            )
    ) {
        return Err(Failure::Conflict("Invalid repair transition"));
    }
    validate_assignments(&mut tx, input.repair_owner_id, input.vendor_id).await?;
    let now = timestamp(&mut tx).await?;
    let occurred = input.occurred_at.unwrap_or(now);
    if occurred > now
        || occurred < current.created_at
        || current.started_at.is_some_and(|time| occurred < time)
        || current.completed_at.is_some_and(|time| occurred < time)
    {
        return Err(Failure::Invalid("Invalid repair transition date".into()));
    }
    let notes = note(input.notes.as_deref())?;
    let verification = note(input.verification_result.as_deref())?;
    let mut pending = current.repaired_pending_quantity;
    let mut unresolved = report.quantity - report.repaired - report.written_off;
    let mut status = input.status.as_str();
    let mut completed = current.completed_at;
    match status {
        "in_repair" => {
            pending = 0;
            completed = None;
        }
        "repaired" | "written_off" => {
            let amount = input.amount.unwrap_or(0);
            if !(1..=unresolved).contains(&amount) {
                return Err(Failure::Invalid(
                    "Enter a quantity within the unresolved damage".into(),
                ));
            }
            completed = Some(occurred);
            if status == "repaired" {
                pending = amount;
            } else {
                damage::apply_resolution(
                    ctx,
                    &mut tx,
                    &report,
                    amount,
                    true,
                    notes.as_deref(),
                    key,
                    occurred,
                )
                .await?;
                unresolved -= amount;
            }
        }
        "verified" if verification.is_none() => {
            return Err(Failure::Invalid("verificationResult is required".into()));
        }
        "returned_to_service" if pending > 0 => {
            damage::apply_resolution(
                ctx,
                &mut tx,
                &report,
                pending,
                false,
                notes.as_deref(),
                key,
                occurred,
            )
            .await?;
            unresolved -= pending;
            pending = 0;
        }
        _ => {}
    }
    if matches!(status, "returned_to_service" | "written_off") && unresolved > 0 {
        status = "awaiting_repair";
        completed = None;
    }
    sqlx::query("UPDATE repair_cases SET status=$2,repaired_pending_quantity=$3,completed_at=$4,
        started_at=CASE WHEN $5='in_repair' THEN coalesce(started_at,$6) ELSE started_at END,
        repair_owner_id=coalesce($7,repair_owner_id),repair_vendor_id=coalesce($8,repair_vendor_id),
        verification_result=CASE WHEN $5='in_repair' THEN NULL WHEN $5='verified' THEN $9 ELSE verification_result END,
        approved_by=CASE WHEN $5='in_repair' THEN NULL WHEN $5='verified' THEN $10 ELSE approved_by END,
        notes=concat_ws(chr(10),nullif(notes,''),$11),updated_at=$12 WHERE id=$1")
        .bind(id).bind(status).bind(pending).bind(completed).bind(&input.status).bind(occurred)
        .bind(input.repair_owner_id).bind(input.vendor_id).bind(verification).bind(ctx.actor_id()).bind(notes).bind(now)
        .execute(&mut *tx).await?;
    if unresolved > 0 {
        let damage_status = if matches!(status, "reported" | "triaged" | "awaiting_repair") {
            status
        } else {
            "in_repair"
        };
        sqlx::query("UPDATE damage_reports SET status=$2,handler_id=$3,updated_at=$4 WHERE id=$1")
            .bind(report.id)
            .bind(damage_status)
            .bind(ctx.actor_id())
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    let result = view(&mut tx, id).await?;
    commands::record(ctx, &mut tx, key, action, payload, &result, now).await?;
    emit(ctx, &mut tx, id, report.id, &input.status, Some(key), now).await?;
    tx.commit().await?;
    Ok(result)
}

fn note(value: Option<&str>) -> Result<Option<String>, Failure> {
    optional_note(value.unwrap_or_default(), 16000, "Repair text")
}

async fn validate_assignments(
    tx: &mut Transaction<'_, Postgres>,
    owner: Option<Uuid>,
    vendor: Option<Uuid>,
) -> Result<(), Failure> {
    if let Some(owner) = owner {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM app_users WHERE id=$1")
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    if let Some(vendor) = vendor {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM vendors WHERE id=$1")
            .bind(vendor)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    Ok(())
}

async fn emit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    report: Uuid,
    stage: &str,
    key: Option<Uuid>,
    now: i64,
) -> Result<(), Failure> {
    // Quarkus: transitions also report the stored status and the damage still unresolved.
    let payload = if stage == "created" {
        json!({"damageReportId": report})
    } else {
        let (status, unresolved): (String, i32) = sqlx::query_as(
            "SELECT r.status,d.quantity-d.repaired_quantity-d.written_off_quantity
             FROM repair_cases r JOIN damage_reports d ON d.id=r.damage_report_id WHERE r.id=$1",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
        json!({"damageReportId": report, "status": status, "unresolvedQuantity": unresolved})
    };
    api::record(
        tx,
        api::Event {
            aggregate_type: "repair_case",
            aggregate_id: id,
            event_type: &format!("repair.{stage}"),
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: key,
            payload,
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}
