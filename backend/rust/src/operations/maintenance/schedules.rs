//! Maintenance (Quarkus contract): schedules, inspection records that advance schedules and set the
//! out-of-service state, and category default intervals.

use crate::integration::api;
use crate::operations::contracts::Role;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::timestamp;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::Transaction;
use uuid::Uuid;

const ITEMS: &str = "i.active AND i.ownership_type='organization' AND i.access_policy_id IS NULL
    AND NOT EXISTS (SELECT 1 FROM storage_locations home WHERE home.id=i.storage_location_id AND home.access_policy_id IS NOT NULL)";
const FAILED: &str = "EXISTS (SELECT 1 FROM (
    SELECT DISTINCT ON (r.type,r.asset_instance_id) r.result FROM maintenance_records r
    WHERE r.item_id=i.id AND (r.asset_instance_id IS NULL OR r.asset_instance_id=a.id) AND r.result<>'advisory'
    ORDER BY r.type,r.asset_instance_id,r.performed_at DESC,r.created_at DESC,r.id DESC
) latest WHERE latest.result='failed')";
pub(crate) const METER: &str = "CASE s.interval_type WHEN 'operating_hours'
    THEN CASE WHEN s.asset_instance_id IS NULL THEN i.current_operating_hours ELSE a.operating_hours END
    WHEN 'usage_count' THEN COALESCE((SELECT SUM(sign(t.quantity)) FROM stock_transactions t
        WHERE t.item_id=i.id AND t.type='checkout' AND (s.asset_instance_id IS NULL OR t.asset_instance_id=s.asset_instance_id)),0)
    ELSE (extract(epoch FROM now()) * 1000) END";
pub(crate) const DUE: &str =
    "CASE WHEN s.interval_type='date' THEN s.next_due_at::numeric ELSE s.next_due_value END";
pub(crate) const WARNING: &str =
    "CASE WHEN s.interval_type='date' THEN s.warning_window * 86400000 ELSE s.warning_window END";

/// Schedule attention (`out_of_service`, `overdue`, `due_soon`, `current`) for `s`, `i` and `a`.
pub(crate) fn attention_sql() -> String {
    format!("CASE WHEN i.out_of_service OR COALESCE(a.out_of_service,false) OR {FAILED} THEN 'out_of_service'
        WHEN {DUE} IS NULL OR ({METER}) >= ({DUE}) THEN 'overdue'
        WHEN ({METER}) + ({WARNING}) >= ({DUE}) THEN 'due_soon' ELSE 'current' END")
}

pub(crate) async fn record_hours(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Option<Uuid>,
    hours: f64,
    now: i64,
    notes: Option<&str>,
) -> Result<(), Failure> {
    let (target, read, update) = match asset {
        Some(asset) => (
            asset,
            "SELECT operating_hours::float8 FROM asset_instances WHERE id=$1",
            "UPDATE asset_instances SET operating_hours=$2::float8::numeric,updated_at=$3,version=version+1 WHERE id=$1",
        ),
        None => (
            item,
            "SELECT current_operating_hours::float8 FROM items WHERE id=$1",
            "UPDATE items SET current_operating_hours=$2::float8::numeric,updated_at=$3 WHERE id=$1",
        ),
    };
    let previous: f64 = sqlx::query_scalar(read)
        .bind(target)
        .fetch_one(&mut **tx)
        .await?;
    let rounded = (hours * 100.0).round() / 100.0;
    if rounded < previous {
        return Err(Failure::Conflict("Operating hours cannot go backwards"));
    }
    if rounded == previous {
        return Ok(());
    }
    sqlx::query(update)
        .bind(target)
        .bind(rounded)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO runtime_entries(id,created_at,updated_at,item_id,asset_instance_id,recorded_by_id,
          hours,reading_after,source,recorded_at,notes)
        VALUES($1,$2,$2,$3,$4,$5,($6::float8::numeric - $7::float8::numeric),$6::float8::numeric,'maintenance',$2,$8)")
        .bind(Uuid::new_v4()).bind(now).bind(item).bind(asset).bind(ctx.actor_id()).bind(rounded).bind(previous).bind(notes)
        .execute(&mut **tx).await?;
    crate::operations::kernel::runtime_recorded(
        ctx,
        tx,
        item,
        asset,
        rounded - previous,
        "maintenance",
        now,
    )
    .await?;
    Ok(())
}

pub(crate) fn blocking_predicate() -> String {
    format!("{FAILED} OR EXISTS (
        SELECT 1 FROM maintenance_schedules s WHERE s.item_id=i.id AND s.active AND s.checkout_blocking
        AND (s.asset_instance_id IS NULL OR s.asset_instance_id=a.id) AND (({DUE}) IS NULL OR ({METER})>=({DUE})))")
}

pub(crate) async fn require_usable(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Option<Uuid>,
) -> Result<(), Failure> {
    let blocking = blocking_predicate();
    let sql = format!(
        "SELECT i.out_of_service OR COALESCE(a.out_of_service,false) OR ({blocking})
         FROM items i LEFT JOIN asset_instances a ON a.id=$2 WHERE i.id=$1"
    );
    let blocked: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(item)
        .bind(asset)
        .fetch_one(&mut **tx)
        .await?;
    if blocked {
        return Err(Failure::Conflict(
            "Maintenance is blocking checkout or reservation",
        ));
    }
    Ok(())
}

pub(crate) async fn apply_defaults(
    tx: &mut Transaction<'_, Postgres>,
    category: Option<&str>,
    item: Option<Uuid>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let sql=format!("INSERT INTO maintenance_schedules (id,item_id,asset_instance_id,maintenance_type,
        interval_type,interval_value,warning_window,next_due_at,checkout_blocking,active,created_at,updated_at,category_template)
        SELECT gen_random_uuid(),i.id,a.id,CASE WHEN i.tracks_runtime THEN 'generator_service' ELSE 'dguv_v3' END,
         'date',p.interval_days,30,$3::bigint+p.interval_days*86400000::bigint,true,true,$3,$3,p.category
        FROM items i JOIN category_maintenance_policies p ON p.category=i.category
        LEFT JOIN asset_instances a ON a.item_id=i.id AND a.active AND i.tracking_mode='serialized'
        LEFT JOIN storage_locations l ON l.id=a.current_location_id
        WHERE {ITEMS} AND ($1::text IS NULL OR p.category=$1) AND ($2::uuid IS NULL OR i.id=$2)
          AND (i.tracking_mode<>'serialized' OR a.id IS NOT NULL) AND l.access_policy_id IS NULL
          AND NOT EXISTS (SELECT 1 FROM maintenance_schedules s WHERE s.item_id=i.id AND s.active
            AND s.asset_instance_id IS NOT DISTINCT FROM a.id AND s.category_template=p.category)
        ON CONFLICT DO NOTHING");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(category)
        .bind(item)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn reconcile_defaults(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE maintenance_schedules s SET active=false,updated_at=$2
        FROM items i WHERE i.id=$1 AND s.item_id=i.id AND s.active
            AND s.category_template IS NOT NULL AND s.category_template<>i.category",
    )
    .bind(item)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    apply_defaults(tx, None, Some(item), now).await
}

const TYPES: [&str; 4] = ["dguv_v3", "generator_service", "battery_test", "chrono_fps"];
const INTERVALS: [&str; 3] = ["date", "operating_hours", "usage_count"];
const RESULTS: [&str; 3] = ["passed", "failed", "advisory"];
const DAY: i64 = 86_400_000;

const SCHEDULE_VIEW: &str = "jsonb_build_object('id',s.id,'itemId',i.id,'itemName',i.name,'itemSku',i.sku,
    'assetInstanceId',s.asset_instance_id,'assetCode',a.asset_code,'maintenanceType',s.maintenance_type,
    'intervalType',s.interval_type,'intervalValue',s.interval_value,'nextDueAt',s.next_due_at,
    'nextDueValue',s.next_due_value,'warningWindow',s.warning_window,'responsiblePersonId',s.responsible_person_id,
    'requiredChecklist',s.required_checklist,'checkoutBlocking',s.checkout_blocking,'active',s.active,
    '_private',i.access_policy_id IS NOT NULL)
    FROM maintenance_schedules s JOIN items i ON i.id=s.item_id LEFT JOIN asset_instances a ON a.id=s.asset_instance_id";

const RECORD_VIEW: &str = "jsonb_build_object('id',m.id,'itemId',i.id,'itemName',i.name,'type',m.type,
    'inspectorUserId',m.inspector_user_id,'performedAt',m.performed_at,'nextDueAt',m.next_due_at,
    'operatingHours',m.operating_hours,'result',m.result,'certificateNumber',m.certificate_number,
    'certificateObjectKey',m.certificate_object_key,'notes',m.notes,'created',m.created_at,
    'assetInstanceId',m.asset_instance_id,'scheduleId',m.maintenance_schedule_id,'_private',i.access_policy_id IS NOT NULL)
    FROM maintenance_records m JOIN items i ON i.id=m.item_id";

fn require_warehouse(ctx: &Ctx) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)
}

async fn schedule_view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {SCHEDULE_VIEW} WHERE s.id=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScheduleFilters {
    item_id: Option<Uuid>,
    asset_instance_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn schedules(
    ctx: &Ctx,
    pool: &PgPool,
    filters: ScheduleFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {SCHEDULE_VIEW} WHERE rust_policy_visible(i.access_policy_id,$1,false)
           AND ($2::uuid IS NULL OR s.item_id=$2) AND ($3::uuid IS NULL OR s.asset_instance_id=$3)
         ORDER BY s.active DESC,s.next_due_at NULLS LAST,s.id LIMIT $4 OFFSET $5"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(filters.item_id)
        .bind(filters.asset_instance_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScheduleInput {
    item_id: Option<Uuid>,
    asset_instance_id: Option<Uuid>,
    maintenance_type: Option<String>,
    interval_type: Option<String>,
    interval_value: Option<f64>,
    next_due_at: Option<i64>,
    next_due_value: Option<f64>,
    warning_window: Option<f64>,
    responsible_person_id: Option<Uuid>,
    required_checklist: Option<String>,
    #[serde(default)]
    checkout_blocking: bool,
    active: Option<bool>,
}

/// Validates and stores the schedule fields shared by create and edit.
async fn apply(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    input: &ScheduleInput,
    now: i64,
) -> Result<Uuid, Failure> {
    let (Some(item), Some(kind), Some(interval), Some(value)) = (
        input.item_id,
        input.maintenance_type.as_deref(),
        input.interval_type.as_deref(),
        input.interval_value,
    ) else {
        return Err(Failure::Validation(
            "itemId, maintenanceType, intervalType, intervalValue: must not be null".into(),
        ));
    };
    if !TYPES.contains(&kind) || !INTERVALS.contains(&interval) {
        return Err(Failure::Validation(
            "maintenanceType, intervalType: invalid value".into(),
        ));
    }
    if value < 0.01
        || input.next_due_value.is_some_and(|v| v < 0.0)
        || input.warning_window.is_some_and(|v| v < 0.0)
    {
        return Err(Failure::Validation(
            "intervalValue: must be greater than or equal to 0.01".into(),
        ));
    }
    if input
        .required_checklist
        .as_ref()
        .is_some_and(|text| text.chars().count() > 4000)
    {
        return Err(Failure::Validation(
            "requiredChecklist: must be at most 4000 characters".into(),
        ));
    }
    let active: bool = sqlx::query_scalar(
        "SELECT active FROM items WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE",
    )
    .bind(item)
    .bind(ctx.actor_id())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)?;
    let mut asset_active = true;
    if let Some(asset) = input.asset_instance_id {
        let (owner, live): (Uuid, bool) =
            sqlx::query_as("SELECT item_id,active FROM asset_instances WHERE id=$1")
                .bind(asset)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(Failure::NotFound)?;
        if owner != item {
            return Err(Failure::Invalid(
                "Maintenance asset does not belong to item".into(),
            ));
        }
        asset_active = live;
    }
    if !active || !asset_active {
        return Err(Failure::Conflict(
            "Cannot schedule maintenance for retired equipment",
        ));
    }
    if interval == "date" && value.fract() != 0.0 {
        return Err(Failure::Invalid(
            "Date maintenance intervals must be whole days".into(),
        ));
    }
    if interval == "date" && input.next_due_at.is_none() {
        return Err(Failure::Invalid(
            "nextDueAt is required for date-based schedules".into(),
        ));
    }
    if interval != "date" && input.next_due_value.is_none() {
        return Err(Failure::Invalid(
            "nextDueValue is required for meter-based schedules".into(),
        ));
    }
    if let Some(person) = input.responsible_person_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM app_users WHERE id=$1")
            .bind(person)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    sqlx::query(
        "INSERT INTO maintenance_schedules (id,item_id,asset_instance_id,maintenance_type,interval_type,interval_value,
           next_due_at,next_due_value,warning_window,responsible_person_id,required_checklist,checkout_blocking,active,
           created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6::float8::numeric,$7,$8::float8::numeric,coalesce($9,0)::float8::numeric,$10,$11,$12,
           coalesce($13,true),$14,$14)
         ON CONFLICT (id) DO UPDATE SET item_id=excluded.item_id,asset_instance_id=excluded.asset_instance_id,
           maintenance_type=excluded.maintenance_type,interval_type=excluded.interval_type,interval_value=excluded.interval_value,
           next_due_at=excluded.next_due_at,next_due_value=excluded.next_due_value,warning_window=excluded.warning_window,
           responsible_person_id=excluded.responsible_person_id,required_checklist=excluded.required_checklist,
           checkout_blocking=excluded.checkout_blocking,active=coalesce($13,maintenance_schedules.active),
           updated_at=excluded.updated_at",
    )
    .bind(id)
    .bind(item)
    .bind(input.asset_instance_id)
    .bind(kind)
    .bind(interval)
    .bind(value)
    .bind(input.next_due_at)
    .bind(input.next_due_value)
    .bind(input.warning_window)
    .bind(input.responsible_person_id)
    .bind(&input.required_checklist)
    .bind(input.checkout_blocking)
    .bind(input.active)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(item)
}

async fn event(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
    name: &str,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: kind,
            aggregate_id: id,
            event_type: name,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload,
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

/// Audit payload: what changes checkout blocking and due-date evaluation for other sessions.
async fn evidence(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Value, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_strip_nulls(jsonb_build_object('itemId',item_id::text,'assetInstanceId',asset_instance_id::text,
           'active',active,'checkoutBlocking',checkout_blocking,'nextDueAt',next_due_at,'nextDueValue',next_due_value::text))
         FROM maintenance_schedules WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

pub(crate) async fn create_schedule(
    ctx: &Ctx,
    pool: &PgPool,
    input: ScheduleInput,
) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let id = Uuid::new_v4();
    let item = apply(ctx, &mut tx, id, &input, now).await?;
    event(
        ctx,
        &mut tx,
        "maintenance_schedule",
        id,
        "maintenance_schedule.created",
        json!({"itemId":item.to_string()}),
        now,
    )
    .await?;
    let view = schedule_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

async fn locked(ctx: &Ctx, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), Failure> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT s.id FROM maintenance_schedules s JOIN items i ON i.id=s.item_id
         WHERE s.id=$1 AND rust_policy_visible(i.access_policy_id,$2,false) FOR UPDATE OF s",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)?;
    Ok(())
}

pub(crate) async fn update_schedule(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ScheduleInput,
) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    let mut tx = pool.begin().await?;
    locked(ctx, &mut tx, id).await?;
    let now = timestamp(&mut tx).await?;
    apply(ctx, &mut tx, id, &input, now).await?;
    let payload = evidence(&mut tx, id).await?;
    event(
        ctx,
        &mut tx,
        "maintenance_schedule",
        id,
        "maintenance_schedule.updated",
        payload,
        now,
    )
    .await?;
    let view = schedule_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

pub(crate) async fn retire_schedule(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    require_warehouse(ctx)?;
    let mut tx = pool.begin().await?;
    locked(ctx, &mut tx, id).await?;
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE maintenance_schedules SET active=false,updated_at=$2 WHERE id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let payload = evidence(&mut tx, id).await?;
    event(
        ctx,
        &mut tx,
        "maintenance_schedule",
        id,
        "maintenance_schedule.retired",
        payload,
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordFilters {
    item_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn records(
    ctx: &Ctx,
    pool: &PgPool,
    filters: RecordFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    // The organization-wide history is warehouse data; one item's history is scoped by access.
    if filters.item_id.is_none() {
        require_warehouse(ctx)?;
    }
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {RECORD_VIEW} WHERE rust_policy_visible(i.access_policy_id,$1,false) AND ($2::uuid IS NULL OR m.item_id=$2)
         ORDER BY m.performed_at DESC,m.id DESC LIMIT $3 OFFSET $4"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(filters.item_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordInput {
    item_id: Option<Uuid>,
    #[serde(rename = "type")]
    kind: Option<String>,
    performed_at: Option<i64>,
    next_due_at: Option<i64>,
    operating_hours: Option<f64>,
    result: Option<String>,
    certificate_number: Option<String>,
    notes: Option<String>,
    asset_instance_id: Option<Uuid>,
    schedule_id: Option<Uuid>,
    certificate_object_key: Option<String>,
}

type ScheduleRow = (
    bool,
    String,
    Uuid,
    Option<Uuid>,
    String,
    f64,
    Option<String>,
);

pub(crate) async fn record(ctx: &Ctx, pool: &PgPool, input: RecordInput) -> Result<Value, Failure> {
    let (Some(item), Some(kind), Some(result)) = (
        input.item_id,
        input.kind.as_deref(),
        input.result.as_deref(),
    ) else {
        return Err(Failure::Validation(
            "itemId, type, result: must not be null".into(),
        ));
    };
    if !TYPES.contains(&kind) || !RESULTS.contains(&result) {
        return Err(Failure::Validation("type, result: invalid value".into()));
    }
    if input.operating_hours.is_some_and(|hours| hours < 0.0) {
        return Err(Failure::Validation(
            "operatingHours: must be greater than or equal to 0".into(),
        ));
    }
    for (value, field) in [
        (&input.certificate_number, "certificateNumber"),
        (&input.notes, "notes"),
    ] {
        if value
            .as_ref()
            .is_some_and(|text| text.chars().count() > 255)
        {
            return Err(Failure::Validation(format!(
                "{field}: must be at most 255 characters"
            )));
        }
    }
    require_warehouse(ctx)?;
    let attachment = match input
        .certificate_object_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
    {
        Some(key) => {
            Some(crate::operations::media::prepare_attachment(ctx, pool, key, "maintenance").await?)
        }
        None => None,
    };
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    if input.performed_at.is_some_and(|at| at > now) {
        return Err(Failure::Validation(
            "performedAt: must be a date in the past or in the present".into(),
        ));
    }
    let (tracking, current_hours): (String, f64) = sqlx::query_as(
        "SELECT tracking_mode,current_operating_hours::float8 FROM items
         WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,true) FOR UPDATE",
    )
    .bind(item)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    let mut asset_hours = None;
    if let Some(asset) = input.asset_instance_id {
        let row: Option<(Uuid, bool, f64)> = sqlx::query_as(
            "SELECT item_id,active,operating_hours::float8 FROM asset_instances WHERE id=$1 FOR UPDATE",
        )
        .bind(asset)
        .fetch_optional(&mut *tx)
        .await?;
        match row {
            Some((owner, true, hours)) if owner == item => asset_hours = Some(hours),
            _ => {
                return Err(Failure::Invalid(
                    "Asset does not belong to the maintenance item".into(),
                ));
            }
        }
    } else if tracking == "serialized" && input.schedule_id.is_none() {
        return Err(Failure::Invalid(
            "assetInstanceId is required for serialized item maintenance".into(),
        ));
    }
    let performed = input.performed_at.unwrap_or(now);
    let mut next_due = input.next_due_at;
    if let Some(schedule) = input.schedule_id {
        let row: Option<ScheduleRow> = sqlx::query_as(
            "SELECT active,maintenance_type,item_id,asset_instance_id,interval_type,interval_value::float8,required_checklist
             FROM maintenance_schedules WHERE id=$1 FOR UPDATE",
        )
        .bind(schedule)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((active, schedule_kind, owner, schedule_asset, interval, value, checklist)) = row
        else {
            return Err(Failure::NotFound);
        };
        if !active || schedule_kind != kind {
            return Err(Failure::Invalid(
                "Inspection must match an active schedule's maintenance type".into(),
            ));
        }
        if owner != item
            || tracking == "serialized"
                && schedule_asset.is_none()
                && input.asset_instance_id.is_some()
            || schedule_asset.is_some() && schedule_asset != input.asset_instance_id
        {
            return Err(Failure::Invalid(
                "Maintenance schedule does not apply to this item or asset".into(),
            ));
        }
        if checklist.is_some_and(|text| !text.trim().is_empty())
            && input
                .notes
                .as_deref()
                .is_none_or(|notes| notes.trim().is_empty())
        {
            return Err(Failure::Invalid(
                "Record the required checklist results in the maintenance notes".into(),
            ));
        }
        if result != "failed" {
            match interval.as_str() {
                "date" => {
                    if value.fract() != 0.0 {
                        return Err(Failure::Invalid(
                            "Date maintenance intervals must be whole days".into(),
                        ));
                    }
                    let due = next_due.unwrap_or(performed + value as i64 * DAY);
                    next_due = Some(due);
                    sqlx::query(
                        "UPDATE maintenance_schedules SET next_due_at=$2,updated_at=$3 WHERE id=$1",
                    )
                    .bind(schedule)
                    .bind(due)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                }
                "operating_hours" => {
                    let Some(hours) = input.operating_hours else {
                        return Err(Failure::Invalid(
                            "operatingHours is required for this maintenance schedule".into(),
                        ));
                    };
                    sqlx::query("UPDATE maintenance_schedules SET next_due_value=($2::float8+interval_value::float8)::numeric,updated_at=$3 WHERE id=$1")
                        .bind(schedule).bind(hours).bind(now).execute(&mut *tx).await?;
                }
                _ => {
                    sqlx::query(
                        "UPDATE maintenance_schedules SET next_due_value=coalesce((SELECT sum(sign(t.quantity)) FROM stock_transactions t
                           WHERE t.item_id=$2 AND t.type='checkout' AND ($3::uuid IS NULL OR t.asset_instance_id=$3)),0)+interval_value,
                           updated_at=$4 WHERE id=$1",
                    )
                    .bind(schedule).bind(item).bind(input.asset_instance_id).bind(now).execute(&mut *tx).await?;
                }
            }
        }
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO maintenance_records (id,item_id,asset_instance_id,maintenance_schedule_id,type,result,notes,
           certificate_number,operating_hours,performed_at,created_at,next_due_at,inspector_user_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::float8::numeric,$10,$11,$12,$13)",
    )
    .bind(id).bind(item).bind(input.asset_instance_id).bind(input.schedule_id).bind(kind).bind(result)
    .bind(&input.notes).bind(&input.certificate_number).bind(input.operating_hours).bind(performed).bind(now)
    .bind(next_due).bind(ctx.actor_id())
    .execute(&mut *tx).await?;
    if let Some(attachment) = attachment {
        let destination = crate::operations::media::attach_to_record(
            ctx,
            &mut tx,
            &attachment,
            "maintenance",
            id,
        )
        .await?;
        sqlx::query("UPDATE maintenance_records SET certificate_object_key=$2 WHERE id=$1")
            .bind(id)
            .bind(destination)
            .execute(&mut *tx)
            .await?;
    }
    // Readings only move forward; the meter feeds hour-based schedules.
    let current = asset_hours.unwrap_or(current_hours);
    if let Some(hours) = input.operating_hours.filter(|hours| *hours > current) {
        record_hours(
            ctx,
            &mut tx,
            item,
            input.asset_instance_id,
            hours,
            now,
            Some(&format!("Maintenance {kind}")),
        )
        .await?;
    }
    // Advisory results keep the current state; otherwise the latest result per type decides.
    let failed = if result == "advisory" {
        None
    } else {
        Some(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM (SELECT DISTINCT ON (r.type) r.result FROM maintenance_records r
               WHERE r.item_id=$1 AND r.asset_instance_id IS NOT DISTINCT FROM $2 AND r.result<>'advisory'
               ORDER BY r.type,r.performed_at DESC,r.created_at DESC,r.id DESC) latest WHERE latest.result='failed')",
        )
        .bind(item).bind(input.asset_instance_id).fetch_one(&mut *tx).await?)
    };
    if let Some(failed) = failed {
        match input.asset_instance_id {
            None => {
                sqlx::query("UPDATE items SET out_of_service=$2,updated_at=$3 WHERE id=$1")
                    .bind(item)
                    .bind(failed)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(asset) => {
                sqlx::query(
                    "UPDATE asset_instances SET out_of_service=$2,
                       availability_status=CASE WHEN $2 AND availability_status='available' THEN 'in_maintenance'
                         WHEN NOT $2 AND availability_status='in_maintenance' THEN
                           CASE WHEN condition_status IN ('damaged','unsafe') THEN 'damaged' ELSE 'available' END
                         ELSE availability_status END,
                       version=version+1,updated_at=$3 WHERE id=$1",
                )
                .bind(asset).bind(failed).bind(now).execute(&mut *tx).await?;
            }
        }
    }
    event(
        ctx,
        &mut tx,
        "item",
        item,
        "maintenance.recorded",
        json!({"itemId":item.to_string(),"result":result,"type":kind}),
        now,
    )
    .await?;
    let sql = format!("SELECT {RECORD_VIEW} WHERE m.id=$1");
    let view: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(view)
}

pub(crate) async fn policies(pool: &PgPool) -> Result<Value, Failure> {
    let rows: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('category',category,'intervalDays',interval_days) ORDER BY category),'[]')
         FROM category_maintenance_policies",
    )
    .fetch_one(pool)
    .await?;
    Ok(rows)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Policy {
    category: Option<String>,
    #[serde(default)]
    interval_days: i32,
}

/// Category default interval: template schedules follow it; 0 removes the default and retires its schedules.
pub(crate) async fn save_policy(ctx: &Ctx, pool: &PgPool, input: Policy) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    let name = input
        .category
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if name.is_empty() || name.chars().count() > 255 {
        return Err(Failure::Invalid("Invalid category".into()));
    }
    if input.interval_days < 0 {
        return Err(Failure::Invalid("Interval must not be negative".into()));
    }
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let id: Option<Uuid> = if input.interval_days == 0 {
        sqlx::query_scalar(
            "DELETE FROM category_maintenance_policies WHERE category=$1 RETURNING id",
        )
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        Some(sqlx::query_scalar(
            "INSERT INTO category_maintenance_policies (id,category,interval_days,created_at,updated_at) VALUES ($1,$2,$3,$4,$4)
             ON CONFLICT (category) DO UPDATE SET interval_days=excluded.interval_days,updated_at=excluded.updated_at RETURNING id",
        )
        .bind(Uuid::new_v4()).bind(&name).bind(input.interval_days).bind(now).fetch_one(&mut *tx).await?)
    };
    sqlx::query(
        "UPDATE maintenance_schedules s SET active=false,updated_at=$2 FROM items i
         WHERE s.item_id=i.id AND s.category_template IS NOT NULL AND i.category=$1",
    )
    .bind(&name)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if input.interval_days > 0 {
        // One stored template per item and asset scope comes back; apply_defaults creates the missing ones.
        sqlx::query(
            "UPDATE maintenance_schedules SET active=true,interval_value=$2,updated_at=$3 WHERE id IN (
               SELECT DISTINCT ON (s.item_id,s.asset_instance_id) s.id FROM maintenance_schedules s JOIN items i ON i.id=s.item_id
               WHERE s.category_template=$1 AND i.category=$1 AND i.active AND i.access_policy_id IS NULL
                 AND (i.tracking_mode='serialized') = (s.asset_instance_id IS NOT NULL)
                 AND (s.asset_instance_id IS NULL OR EXISTS(SELECT 1 FROM asset_instances a WHERE a.id=s.asset_instance_id AND a.active))
               ORDER BY s.item_id,s.asset_instance_id,s.updated_at DESC,s.id)",
        )
        .bind(&name).bind(input.interval_days).bind(now).execute(&mut *tx).await?;
        apply_defaults(&mut tx, Some(&name), None, now).await?;
    }
    event(
        ctx,
        &mut tx,
        "category-maintenance",
        id.unwrap_or_else(Uuid::new_v4),
        "catalog.changed",
        json!({"resource":"category-maintenance","category":name,"action":"updated"}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(json!({"category":name,"intervalDays":input.interval_days}))
}
