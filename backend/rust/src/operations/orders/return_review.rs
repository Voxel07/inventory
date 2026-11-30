use super::reconciliation::{self, AssetReturn, Outcome, Reconciliation, ReturnLine};
use crate::operations::contracts::{ReturnDecision, ReturnReportInput, Role};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    access::sharing, catalog::items, kernel::Failure, kernel::Page, kernel::optional_note,
    kernel::timestamp, orders::fulfilment, stock::custody, stock::movements,
};

const VIEW: &str = "jsonb_build_object('id',r.id,'created',r.created_at,'updated',r.updated_at,
    'itemId',i.id,'itemName',i.name,'quantity',r.quantity,'assetInstanceId',a.id,'assetCode',a.asset_code,
    'returnedForUserId',subject.id,'returnedForUserName',subject.name,'submittedById',submitter.id,
    'submittedByName',submitter.name,'orderId',r.order_id,'expectedReturnLocationId',l.id,
    'expectedReturnLocationName',l.name,'placementImage',r.placement_image_object_key,'notes',r.notes,
    'status',r.status,'acknowledgedById',reviewer.id,'acknowledgedByName',reviewer.name,
    'acknowledgedAt',r.acknowledged_at,'acknowledgementNotes',r.acknowledgement_notes,
    'reportedDamage',coalesce(damage.rows,'[]'::jsonb)||coalesce(member_damage.rows,'[]'::jsonb),'tracksRuntime',i.tracks_runtime,
    'currentOperatingHours',coalesce(a.operating_hours,i.current_operating_hours,0),
    'runtimeHours',r.runtime_hours,'eventName',e.name,'_private',i.access_policy_id IS NOT NULL)";
const FROM: &str = "FROM return_submissions r JOIN items i ON i.id=r.item_id
    JOIN app_users subject ON subject.id=r.returned_for_user_id
    JOIN app_users submitter ON submitter.id=r.submitted_by_id
    LEFT JOIN app_users reviewer ON reviewer.id=r.acknowledged_by_id
    LEFT JOIN asset_instances a ON a.id=r.asset_instance_id
    LEFT JOIN storage_locations l ON l.id=r.expected_return_location_id
        AND rust_policy_visible(l.access_policy_id,$1,false)
    LEFT JOIN event_occurrences e ON e.id=r.event_occurrence_id
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(jsonb_build_object('id',d.id,'assetCode',da.asset_code,'quantity',d.quantity,
            'severity',d.severity,'status',d.status,'description',d.description,'reportedByName',u.name,
            'reportedAt',d.created_at) ORDER BY d.created_at DESC,d.id) rows
        FROM damage_reports d JOIN app_users u ON u.id=d.reporter_id LEFT JOIN asset_instances da ON da.id=d.asset_instance_id
        WHERE d.item_id=r.item_id AND d.status IN ('reported','triaged','awaiting_repair','in_review','in_repair')
          AND CASE WHEN r.asset_instance_id IS NOT NULL THEN d.asset_instance_id=r.asset_instance_id
            ELSE d.reporter_id IN (r.returned_for_user_id,r.submitted_by_id) OR d.order_id=r.order_id END
    ) damage ON true
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(jsonb_build_object('id',m.id,'assetCode',null,'quantity',m.quantity,
            'severity',null,'status',m.status,'description',m.notes,'reportedByName',u.name,
            'reportedAt',m.created_at) ORDER BY m.created_at DESC,m.id) rows
        FROM member_requests m JOIN app_users u ON u.id=m.requester_id
        WHERE r.asset_instance_id IS NULL AND m.item_id=r.item_id AND m.kind='damage'
          AND m.status<>'resolved' AND m.damage_report_id IS NULL
          AND m.requester_id IN (r.returned_for_user_id,r.submitted_by_id)
    ) member_damage ON true";

#[derive(Deserialize)]
pub(crate) struct Filters {
    status: Option<String>,
    #[serde(default)]
    mine: bool,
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
    if filters
        .status
        .as_deref()
        .is_some_and(|status| !matches!(status, "pending" | "accepted" | "rejected"))
    {
        return Err(Failure::Invalid("Choose a valid review status".into()));
    }
    let page = Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let actor = ctx.actor.clone();
    let sql = format!("SELECT {VIEW} {FROM} WHERE rust_policy_visible(i.access_policy_id,$1,false)
        AND ($2::text IS NULL OR r.status=$2)
        AND (r.expected_return_location_id IS NULL OR l.id IS NOT NULL)
        AND (r.returned_for_user_id=$1 OR NOT $3 AND (r.submitted_by_id=$1 OR $4
            OR r.order_id IS NULL AND i.access_policy_id IS NOT NULL AND rust_policy_visible(i.access_policy_id,$1,true)))
        ORDER BY r.created_at DESC,r.id DESC LIMIT $5 OFFSET $6");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(actor.account.id)
        .bind(filters.status)
        .bind(filters.mine)
        .bind(actor.account.role >= Role::WarehouseCrew)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn report(
    ctx: &Ctx,
    pool: &PgPool,
    input: ReturnReportInput,
) -> Result<Value, Failure> {
    Ok(submit(ctx, pool, input, None).await?.1)
}

/// Records a return submission; `member_command` is the member self-service command that created it.
pub(crate) async fn submit(
    ctx: &Ctx,
    pool: &PgPool,
    input: ReturnReportInput,
    member_command: Option<Uuid>,
) -> Result<(Uuid, Value), Failure> {
    if input.quantity < 1 {
        return Err(Failure::Validation(
            "quantity: must be greater than or equal to 1".into(),
        ));
    }
    let notes = optional_note(
        input.notes.as_deref().unwrap_or_default(),
        255,
        "Return notes",
    )?;
    let attachment = match input
        .placement_image
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        Some(key) => {
            Some(crate::operations::media::prepare_attachment(ctx, pool, key, "returns").await?)
        }
        None => None,
    };
    let mut tx = pool.begin().await?;
    if let Some(command) = member_command {
        crate::operations::kernel::commands::lock(&mut tx, command).await?;
    }
    if let Some(order) = input.order_id {
        fulfilment::lock(ctx, &mut tx, order).await?;
    }
    sharing::lock_changes(&mut tx).await?;
    let (tracking, home, private_edit): (String, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT tracking_mode,coalesce(return_location_id,storage_location_id),
            access_policy_id IS NOT NULL AND rust_policy_visible(access_policy_id,$2,true)
         FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE",
    ).bind(input.item_id).bind(ctx.actor_id()).fetch_optional(&mut *tx).await?.ok_or(Failure::NotFound)?;
    let actor = ctx.actor.clone();
    if !private_edit {
        actor.require(Role::FactionLeader)?;
    }
    let subject = input.returned_for_user_id.unwrap_or(actor.account.id);
    if subject != actor.account.id {
        if !private_edit {
            actor.require(Role::WarehouseCrew)?;
        }
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM app_users WHERE id=$1")
            .bind(subject)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    let asset = input.asset_instance_id;
    if tracking == "serialized" && (input.quantity != 1 || asset.is_none()) {
        return Err(Failure::Invalid(
            "Serialized returns require exactly one asset instance".into(),
        ));
    }
    if tracking != "serialized" && asset.is_some() {
        return Err(Failure::Invalid(
            "Asset instance is only valid for serialized items".into(),
        ));
    }
    let rows = custody::balances(ctx, &mut tx, Some(subject)).await?;
    let row = rows
        .iter()
        .find(|row| {
            uuid(&row["itemId"]) == Some(input.item_id)
                && uuid(&row["orderId"]) == input.order_id
                && (input.order_id.is_some()
                    || uuid(&row["eventOccurrenceId"]) == input.event_occurrence_id)
                && (row["orderKind"] == "faction" || uuid(&row["assetInstanceId"]) == asset)
        })
        .ok_or(Failure::Conflict("No matching outstanding custody"))?;
    let outstanding = row["checkedOut"].as_i64().unwrap_or(0);
    let pending = row["pendingQuantity"].as_i64().unwrap_or(0);
    if i64::from(input.quantity) + pending > outstanding {
        return Err(Failure::Conflict(
            "Return quantity exceeds the user's outstanding quantity",
        ));
    }
    let event = uuid(&row["eventOccurrenceId"]);
    let now = timestamp(&mut tx).await?;
    let (old_state, version) = if let Some(asset) = asset {
        let state = sqlx::query_scalar::<_, String>(
            "SELECT a.availability_status FROM asset_instances a WHERE a.id=$1 AND a.item_id=$2 AND a.active
              AND (($4::uuid IS NULL AND a.current_custodian_id=$3) OR
                   EXISTS (SELECT 1 FROM order_line_asset_assignments x WHERE x.order_id=$4
                     AND x.asset_instance_id=a.id AND NOT x.reconciled)) FOR UPDATE",
        )
        .bind(asset)
        .bind(input.item_id)
        .bind(subject)
        .bind(input.order_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::Conflict("The asset is not checked out by this person or assigned to this order"))?;
        if !matches!(state.as_str(), "in_custody" | "in_field") {
            return Err(Failure::Conflict("The asset is not currently checked out"));
        }
        let version: i64 = sqlx::query_scalar(
            "UPDATE asset_instances SET availability_status='returned_pending_check',
            version=version+1,updated_at=$2 WHERE id=$1 RETURNING version",
        )
        .bind(asset)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        (Some(state), Some(version))
    } else {
        (None, None)
    };
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO return_submissions(id,item_id,quantity,asset_instance_id,returned_for_user_id,submitted_by_id,
            order_id,expected_return_location_id,event_occurrence_id,notes,previous_asset_state,pending_asset_version,status,created_at,updated_at,
            member_command_id)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'pending',$13,$13,$14)",
    ).bind(id).bind(input.item_id).bind(input.quantity).bind(asset).bind(subject).bind(ctx.actor_id())
        .bind(input.order_id).bind(home).bind(event).bind(notes).bind(old_state).bind(version).bind(now)
        .bind(member_command)
        .execute(&mut *tx).await?;
    if let Some(attachment) = attachment {
        let key =
            crate::operations::media::attach_to_record(ctx, &mut tx, &attachment, "returns", id)
                .await?;
        sqlx::query("UPDATE return_submissions SET placement_image_object_key=$2 WHERE id=$1")
            .bind(id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    let response = finish(
        ctx,
        tx,
        id,
        input.item_id,
        input.quantity,
        "return.submitted",
        None,
        now,
    )
    .await?;
    Ok((id, response))
}

pub(crate) async fn acknowledge(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    body: Result<Option<ReturnDecision>, Failure>,
) -> Result<Value, Failure> {
    review(ctx, pool, id, body?.unwrap_or_default(), true).await
}

pub(crate) async fn reject(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    body: Result<Option<ReturnDecision>, Failure>,
) -> Result<Value, Failure> {
    review(ctx, pool, id, body?.unwrap_or_default(), false).await
}

#[derive(sqlx::FromRow)]
struct Submission {
    item_id: Uuid,
    asset_instance_id: Option<Uuid>,
    order_id: Option<Uuid>,
    returned_for_user_id: Uuid,
    event_occurrence_id: Option<Uuid>,
    notes: Option<String>,
    quantity: i32,
}

async fn review(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ReturnDecision,
    accept: bool,
) -> Result<Value, Failure> {
    let notes = optional_note(
        input.notes.as_deref().unwrap_or_default(),
        255,
        "Review notes",
    )?;
    let mut tx = pool.begin().await?;
    let row: Submission = sqlx::query_as(
        "SELECT order_id,item_id,asset_instance_id,returned_for_user_id,event_occurrence_id,notes,quantity
         FROM return_submissions WHERE id=$1",
    ).bind(id).fetch_optional(&mut *tx).await?.ok_or(Failure::NotFound)?;
    let order = if let Some(id) = row.order_id {
        Some(fulfilment::lock(ctx, &mut tx, id).await?)
    } else {
        None
    };
    sharing::lock_changes(&mut tx).await?;
    if let Some(order) = &order {
        ctx.actor.require(Role::WarehouseCrew)?;
        fulfilment::lock_items(&mut tx, order).await?;
    }
    let policy = items::lock_item_edit(ctx, &mut tx, row.item_id).await?;
    if policy.is_none() {
        ctx.actor.require(Role::WarehouseCrew)?;
    }
    if let Some(asset) = row.asset_instance_id {
        sqlx::query("SELECT id FROM asset_instances WHERE id=$1 FOR UPDATE")
            .bind(asset)
            .execute(&mut *tx)
            .await?;
    }
    let now = timestamp(&mut tx).await?;
    let next = if accept { "accepted" } else { "rejected" };
    let pending: Option<Uuid> = sqlx::query_scalar("UPDATE return_submissions SET status=$2,acknowledgement_notes=$3,
        acknowledged_by_id=$4,acknowledged_at=$5,updated_at=$5 WHERE id=$1 AND status='pending' RETURNING id")
        .bind(id).bind(next).bind(&notes).bind(ctx.actor_id()).bind(now).fetch_optional(&mut *tx).await?;
    if pending.is_none() {
        return Err(Failure::Conflict(
            "Return submission has already been processed",
        ));
    }
    if accept {
        let runtime = reading(&mut tx, &row, &input).await?;
        if let Some(order) = order {
            let lines: Vec<_> = order
                .lines
                .iter()
                .filter(|line| line.item_id == row.item_id)
                .collect();
            let outstanding = lines
                .iter()
                .map(|line| reconciliation::outstanding(line))
                .sum::<i32>();
            let missing = lines.iter().map(|line| line.missing).sum::<i32>();
            let after = runtime.map(|(_, after)| after);
            let line = ReturnLine {
                returned: row.quantity,
                missing: missing.min((outstanding - row.quantity).max(0)),
                operating_hours: after.filter(|_| row.asset_instance_id.is_none()),
                notes: row.notes.clone(),
                ..ReturnLine::default()
            };
            let assets = row.asset_instance_id.map(|asset| {
                [(
                    asset,
                    AssetReturn {
                        outcome: Outcome::ReturnedGood,
                        operating_hours: after,
                        notes: row.notes.clone(),
                    },
                )]
                .into()
            });
            reconciliation::apply(
                ctx,
                &mut tx,
                &order,
                Reconciliation {
                    lines: [(row.item_id, line)].into(),
                    assets,
                    idempotency_key: Some(id),
                    notes: row.notes.clone(),
                },
                id,
                now,
            )
            .await?;
            let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=$1")
                .bind(order.id)
                .fetch_one(&mut *tx)
                .await?;
            fulfilment::record_history(
                ctx,
                &mut tx,
                order.id,
                Some(id),
                &status,
                row.notes.as_deref(),
                Some(&order.status),
                None,
                now,
            )
            .await?;
            let event = format!("order.{status}");
            fulfilment::order_event(ctx, &mut tx, &order, &event, &status, Some(id), now).await?;
        } else {
            movements::accept_return(
                ctx,
                &mut tx,
                row.item_id,
                row.quantity,
                row.asset_instance_id,
                row.returned_for_user_id,
                row.event_occurrence_id,
                row.notes,
                id,
            )
            .await?;
            if let Some((before, after)) = runtime {
                reconciliation::record_reading(
                    ctx,
                    &mut tx,
                    row.item_id,
                    row.asset_instance_id,
                    row.event_occurrence_id,
                    None,
                    before,
                    after,
                    notes.as_deref(),
                    now,
                )
                .await?;
            }
        }
        if let Some((before, after)) = runtime {
            sqlx::query("UPDATE return_submissions SET runtime_hours=($2::double precision::numeric-$3::double precision::numeric) WHERE id=$1")
                .bind(id).bind(after).bind(before).execute(&mut *tx).await?;
        }
    } else if let Some(asset) = row.asset_instance_id {
        sqlx::query("UPDATE asset_instances a SET availability_status=r.previous_asset_state,version=a.version+1,updated_at=$2
            FROM return_submissions r WHERE r.id=$1 AND a.id=$3 AND a.active
              AND a.availability_status='returned_pending_check' AND a.version=r.pending_asset_version
              AND (r.order_id IS NOT NULL OR a.current_custodian_id=r.returned_for_user_id) AND r.previous_asset_state IN ('in_custody','in_field')")
            .bind(id).bind(now).bind(asset).execute(&mut *tx).await?;
    }
    finish(
        ctx,
        tx,
        id,
        row.item_id,
        row.quantity,
        if accept {
            "return.accepted"
        } else {
            "return.rejected"
        },
        Some(id),
        now,
    )
    .await
}

async fn reading(
    tx: &mut Transaction<'_, Postgres>,
    row: &Submission,
    input: &ReturnDecision,
) -> Result<Option<(f64, f64)>, Failure> {
    let (tracked, before): (bool, f64) = sqlx::query_as(
        "SELECT i.tracks_runtime,
        coalesce(a.operating_hours,i.current_operating_hours,0)::double precision
        FROM items i LEFT JOIN asset_instances a ON a.id=$2 WHERE i.id=$1",
    )
    .bind(row.item_id)
    .bind(row.asset_instance_id)
    .fetch_one(&mut **tx)
    .await?;
    let after = match (input.hours_run, input.meter_reading) {
        (Some(hours), None) if hours >= 0.0 => before + hours,
        (None, Some(reading)) => reading,
        (None, None) if !tracked => return Ok(None),
        (None, None) => {
            return Err(Failure::Invalid(
                "Record the hours run before returning to stock".into(),
            ));
        }
        _ => {
            return Err(Failure::Invalid(
                "Provide either hoursRun or meterReading".into(),
            ));
        }
    };
    if !after.is_finite() || after < before || after >= 1e10 {
        return Err(Failure::Invalid("Invalid meter reading".into()));
    }
    Ok(Some((before, (after * 100.0).round() / 100.0)))
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

async fn read(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {VIEW} {FROM} WHERE r.id=$2");
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_one(connection)
        .await?)
}

async fn finish(
    ctx: &Ctx,
    mut tx: Transaction<'_, Postgres>,
    id: Uuid,
    item: Uuid,
    quantity: i32,
    action: &str,
    command: Option<Uuid>,
    now: i64,
) -> Result<Value, Failure> {
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "return_submission",
            aggregate_id: id,
            event_type: action,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command,
            payload: json!({"itemId":item,"quantity":quantity}),
            occurred_at: now,
        },
    )
    .await?;
    let row = read(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(row)
}
