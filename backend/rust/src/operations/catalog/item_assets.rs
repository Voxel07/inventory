use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    access::sharing,
    catalog::items,
    kernel::Failure,
    kernel::Page,
    kernel::catalog_changed,
    kernel::optional_note,
    kernel::timestamp,
    kernel::validated_text,
    stock::lots::{self, PositionQuery},
    storage::locations,
};

pub(crate) const SCOPE: &str = "rust_policy_visible(i.access_policy_id,$1,false)
    AND (l.id IS NULL OR rust_policy_visible(l.access_policy_id,$1,false))";
pub(crate) const VIEW:&str="jsonb_build_object('id',a.id,'itemId',a.item_id,'createdAt',(a.created_at),'updatedAt',(a.updated_at),
    'assetCode',a.asset_code,'serialNumber',a.serial_number,'manufacturer',a.manufacturer,'model',a.model,
    'purchaseDate',(a.purchase_date),'purchasePrice',a.purchase_price_cents::numeric/100,
    'replacementValue',a.replacement_value_cents::numeric/100,
    'conditionStatus',a.condition_status,'availabilityStatus',a.availability_status,
    'serviceStatus',case when a.out_of_service then 'out_of_service' else 'certified' end,
    'maintenanceBlocked',a.out_of_service or i.out_of_service,
    'nextMaintenanceDue',(select min((floor(s.next_due_at/86400000.0)*86400000)::bigint) from maintenance_schedules s
        where s.item_id=i.id and s.active and s.interval_type='date' and (s.asset_instance_id is null or s.asset_instance_id=a.id)),
    'operatingHours',a.operating_hours,'currentLocationId',l.id,'currentLocationName',(select string_agg(p.name,' / ' order by p.depth desc) from (
        with recursive up as (select x.id,x.name,x.parent_location_id,x.access_policy_id,0 depth from storage_locations x where x.id=l.id
          union all select y.id,y.name,y.parent_location_id,y.access_policy_id,up.depth+1 from storage_locations y join up on y.id=up.parent_location_id where up.depth<16)
        select * from up) p where rust_policy_visible(p.access_policy_id,$1,false)),
    'currentLocationCode',case when rust_location_path_visible(l.parent_location_id,$1) then l.full_code else l.code end,
    'currentCustodianId',u.id,'currentCustodianName',u.name,'notes',a.notes,'active',a.active,'version',a.version,
    '_private',i.access_policy_id is not null or l.access_policy_id is not null)
    || coalesce((SELECT to_jsonb(reservation) FROM (
        SELECT to_jsonb(holder) AS \"reservedFor\" FROM (
            SELECT o.kind||'_order' AS kind,
                CASE WHEN permitted.visible THEN o.id END AS \"orderId\",
                CASE WHEN permitted.visible THEN coalesce(o.order_code,o.name) ELSE 'restricted' END AS label
            FROM order_line_asset_assignments x JOIN orders o ON o.id=x.order_id CROSS JOIN rust_actor($1) actor
            CROSS JOIN LATERAL (
                SELECT inventory_resource_visible('order',o.id,actor.id,actor.is_admin,actor.sees_public) visible
            ) permitted
            WHERE x.asset_instance_id=a.id AND NOT x.reconciled AND a.availability_status IN ('reserved','staged')
              AND o.status IN ('submitted','preparing','ready')
            LIMIT 1
        ) holder
    ) reservation),'{}'::jsonb)";
pub(crate) const FROM:&str="FROM asset_instances a JOIN items i ON i.id=a.item_id
    LEFT JOIN storage_locations l ON l.id=a.current_location_id LEFT JOIN app_users u ON u.id=a.current_custodian_id";

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: PositionQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    rows(
        ctx,
        pool,
        Page::new(query.page, query.size),
        query.item_id,
        query.location_id,
    )
    .await
}

pub(crate) async fn for_item(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    rows(ctx, pool, page, Some(id), None).await
}

async fn rows(
    ctx: &Ctx,
    pool: &PgPool,
    page: Page,
    item: Option<Uuid>,
    location: Option<Uuid>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    lots::check_visible_location(ctx, &mut tx, location).await?;
    if let Some(item) = item {
        items::item_policy(ctx, &mut tx, item).await?;
    }
    let sql = format!(
        "SELECT {VIEW} {FROM} WHERE a.active AND i.active AND {SCOPE}
        AND ($2::uuid IS NULL OR a.item_id=$2) AND ($3::uuid IS NULL OR l.id=$3)
        ORDER BY lower(a.asset_code),a.id LIMIT $4 OFFSET $5"
    );
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(item)
        .bind(location)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(page.paged(rows))
}

pub(crate) async fn by_code(ctx: &Ctx, pool: &PgPool, code: String) -> Result<Value, Failure> {
    let sql = format!(
        "SELECT {VIEW} {FROM} WHERE lower(a.asset_code)=lower($2) AND a.active AND i.active AND {SCOPE}"
    );
    let row = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(code)
        .fetch_optional(pool)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(row)
}

async fn view(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {VIEW} {FROM} WHERE a.id=$2 AND a.active AND i.active AND {SCOPE}");
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    asset_code: Option<String>,
    serial_number: Option<String>,
    manufacturer: Option<String>,
    model: Option<String>,
    purchase_date: Option<crate::operations::kernel::CalendarDate>,
    purchase_price: Option<f64>,
    replacement_value: Option<f64>,
    condition_status: Option<String>,
    availability_status: Option<String>,
    current_location_id: Option<Uuid>,
    current_custodian_id: Option<Uuid>,
    operating_hours: Option<f64>,
    notes: Option<String>,
    expected_version: Option<i64>,
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: Input,
) -> Result<Value, Failure> {
    save(ctx, pool, item, None, input).await
}
pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    (item, asset): (Uuid, Uuid),
    input: Input,
) -> Result<Value, Failure> {
    save(ctx, pool, item, Some(asset), input).await
}

type Unit = (Option<Uuid>, Option<Uuid>, String, String, i64, String);
async fn lock_existing(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Uuid,
) -> Result<Unit, Failure> {
    sqlx::query_as("SELECT a.current_location_id,a.current_custodian_id,a.availability_status,a.condition_status,a.version,a.asset_code
        FROM asset_instances a LEFT JOIN storage_locations l ON l.id=a.current_location_id
        WHERE a.id=$1 AND a.item_id=$2 AND a.active AND (l.id IS NULL OR rust_policy_visible(l.access_policy_id,$3,true))
        FOR UPDATE OF a").bind(asset).bind(item).bind(ctx.actor_id()).fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)
}

fn cents(value: Option<f64>) -> Result<Option<i32>, Failure> {
    value
        .map(|value| {
            let cents = (value * 100.0).round();
            if !(0.0..=f64::from(i32::MAX)).contains(&cents) {
                return Err(Failure::Invalid(
                    "Asset value is outside the supported range".into(),
                ));
            }
            Ok(cents as i32)
        })
        .transpose()
}

const CONDITIONS: [&str; 6] = ["new_condition", "good", "fair", "damaged", "unsafe", "lost"];

/// `StockPolicy.returnedState`: damaged or unsafe units are held as damaged, everything else is available.
fn returned_state(condition: &str) -> &'static str {
    if matches!(condition, "damaged" | "unsafe") {
        "damaged"
    } else {
        "available"
    }
}

/// Serialized item of an asset command: (sku, home, tracks runtime, private policy).
async fn serialized_item(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    message: &str,
) -> Result<(String, Option<Uuid>, bool, Option<Uuid>), Failure> {
    let policy = items::lock_item_edit(ctx, tx, item).await?;
    let (sku, home, tracked, tracking): (String, Option<Uuid>, bool, String) = sqlx::query_as(
        "SELECT sku,storage_location_id,tracks_runtime,tracking_mode FROM items WHERE id=$1",
    )
    .bind(item)
    .fetch_one(&mut **tx)
    .await?;
    if tracking != "serialized" {
        return Err(Failure::Invalid(message.into()));
    }
    Ok((sku, home, tracked, policy))
}

async fn code_taken(
    tx: &mut Transaction<'_, Postgres>,
    code: &str,
    except: &[Uuid],
) -> Result<bool, Failure> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(lower($1), 17))")
        .bind(code)
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM asset_instances WHERE lower(asset_code)=lower($1) AND NOT id=ANY($2))")
        .bind(code).bind(except).fetch_one(&mut **tx).await?)
}

/// Movement of one asset with the reason and notes the Quarkus workflow records.
#[allow(clippy::too_many_arguments)]
async fn asset_movement(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Option<Uuid>,
    kind: &str,
    source: Option<Uuid>,
    destination: Option<Uuid>,
    reason: &str,
    notes: Option<&str>,
    now: i64,
) -> Result<Uuid, Failure> {
    let key = Uuid::new_v4();
    ledger::record(
        tx,
        &Movement {
            asset,
            source,
            destination,
            reason: Some(reason),
            notes,
            idempotency_key: Some(key),
            ..Movement::new(item, kind, 1, ctx.actor_id(), now)
        },
    )
    .await?;
    Ok(key)
}

async fn asset_event(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    asset: Uuid,
    kind: &'static str,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "asset",
            aggregate_id: asset,
            event_type: kind,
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

async fn finish(
    ctx: &Ctx,
    mut tx: Transaction<'_, Postgres>,
    item: Uuid,
    asset: Uuid,
    now: i64,
) -> Result<Value, Failure> {
    catalog_changed(ctx, &mut tx, "items", item, "updated", now).await?;
    let row = view(ctx, &mut tx, asset).await?;
    tx.commit().await?;
    Ok(row)
}

/// Quarkus `CatalogService.createAsset`.
async fn create_asset(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: Input,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    let (sku, home, tracked, policy) = serialized_item(
        ctx,
        &mut tx,
        item,
        "Asset instances can only be registered for serialized items",
    )
    .await?;
    if input
        .availability_status
        .as_deref()
        .is_some_and(|state| state != "available")
    {
        return Err(Failure::Invalid(
            "New assets must start in the available state".into(),
        ));
    }
    if input.current_custodian_id.is_some() {
        return Err(Failure::Invalid(
            "Custody can only be assigned through a checkout or handover workflow".into(),
        ));
    }
    if input.operating_hours.is_some() && !tracked {
        return Err(Failure::Invalid(
            "This item does not record operating hours".into(),
        ));
    }
    let code = match input
        .asset_code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        Some(code) => {
            if code_taken(&mut tx, code, &[]).await? {
                return Err(Failure::Conflict("Asset code already exists"));
            }
            validated_text(code, 255, "Asset code")?.to_uppercase()
        }
        None => {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM asset_instances WHERE item_id=$1")
                    .bind(item)
                    .fetch_one(&mut *tx)
                    .await?;
            let mut number = count.max(0) + 1;
            loop {
                let candidate = format!("{sku}-{number:03}");
                if !code_taken(&mut tx, &candidate, &[]).await? {
                    break candidate;
                }
                number += 1;
            }
        }
    };
    let condition = input.condition_status.as_deref().unwrap_or("good");
    if !CONDITIONS.contains(&condition) {
        return Err(Failure::Invalid("Invalid asset condition".into()));
    }
    let location = input.current_location_id.or(home);
    if let Some(location) = location {
        items::require_stock_location(&mut tx, location).await?;
        locations::lock_for_catalog(ctx, &mut tx, location, policy.is_some()).await?;
    }
    if input
        .operating_hours
        .is_some_and(|hours| !(0.0..1e36).contains(&hours))
    {
        return Err(Failure::Invalid("Invalid operating-hour reading".into()));
    }
    let now = timestamp(&mut tx).await?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO asset_instances (id,item_id,asset_code,serial_number,manufacturer,model,condition_status,
        availability_status,current_location_id,operating_hours,purchase_date,purchase_price_cents,replacement_value_cents,
        notes,active,version,out_of_service,created_at,updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,'available',$8,coalesce($9::double precision::numeric,0),$10,$11,$12,$13,true,0,false,$14,$14)")
        .bind(id).bind(item).bind(&code).bind(&input.serial_number).bind(&input.manufacturer).bind(&input.model)
        .bind(condition).bind(location).bind(input.operating_hours).bind(input.purchase_date.map(|date| date.0))
        .bind(cents(input.purchase_price)?).bind(cents(input.replacement_value)?).bind(&input.notes).bind(now)
        .execute(&mut *tx).await?;
    crate::operations::maintenance::schedules::reconcile_defaults(&mut tx, item, now).await?;
    ledger::record(
        &mut tx,
        &Movement {
            reason: Some("Asset registration"),
            notes: Some("Added 1 serialized asset(s)"),
            idempotency_key: Some(Uuid::new_v4()),
            ..Movement::new(item, "added", 1, ctx.actor_id(), now)
        },
    )
    .await?;
    // Quarkus announces registrations on the item aggregate, with the number of assets added.
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "item",
            aggregate_id: item,
            event_type: "asset.created",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"itemId": item, "count": 1}),
            occurred_at: now,
        },
    )
    .await?;
    finish(ctx, tx, item, id, now).await
}

/// Quarkus `CatalogService.updateAsset`: metadata only; omitted fields keep their value.
async fn update_asset(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    asset: Uuid,
    input: Input,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    let (_, _, tracked, _) = serialized_item(
        ctx,
        &mut tx,
        item,
        "Asset instances can only be registered for serialized items",
    )
    .await?;
    let (location, custodian, state, condition, version, code) =
        lock_existing(ctx, &mut tx, item, asset).await?;
    let expected = input
        .expected_version
        .ok_or(Failure::Invalid("expectedVersion is required".into()))?;
    if expected != version {
        return Err(Failure::Conflict(
            "Asset version conflict; reload the asset",
        ));
    }
    if input
        .availability_status
        .as_deref()
        .is_some_and(|value| value != state)
    {
        return Err(Failure::Invalid(
            "Asset availability can only be changed through a lifecycle command".into(),
        ));
    }
    if input
        .condition_status
        .as_deref()
        .is_some_and(|value| value != condition)
    {
        return Err(Failure::Invalid(
            "Asset condition can only be changed through a condition command".into(),
        ));
    }
    if input.current_location_id.is_some() && input.current_location_id != location {
        return Err(Failure::Invalid(
            "Asset location can only be changed through the relocation command".into(),
        ));
    }
    if input.current_custodian_id.is_some() && input.current_custodian_id != custodian {
        return Err(Failure::Invalid(
            "Asset custody can only be changed through a handover workflow".into(),
        ));
    }
    let mut new_code = code.clone();
    if let Some(requested) = input
        .asset_code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && !requested.eq_ignore_ascii_case(&code)
    {
        if code_taken(&mut tx, requested, &[asset]).await? {
            return Err(Failure::Conflict("Asset code already exists"));
        }
        new_code = validated_text(requested, 255, "Asset code")?.to_uppercase();
    }
    let meter: f64 = sqlx::query_scalar(
        "SELECT operating_hours::double precision FROM asset_instances WHERE id=$1",
    )
    .bind(asset)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(hours) = input.operating_hours {
        if !tracked && (hours - meter).abs() > f64::EPSILON {
            return Err(Failure::Invalid(
                "This item does not record operating hours".into(),
            ));
        }
        if !(0.0..1e36).contains(&hours) {
            return Err(Failure::Invalid("Invalid operating-hour reading".into()));
        }
    }
    let blank = |value: &Option<String>| {
        value
            .as_ref()
            .map(|text| text.trim().to_owned())
            .map(|text| (!text.is_empty()).then_some(text))
    };
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE asset_instances SET asset_code=$2,
        serial_number=CASE WHEN $3 THEN $4 ELSE serial_number END,
        manufacturer=CASE WHEN $5 THEN $6 ELSE manufacturer END,
        model=CASE WHEN $7 THEN $8 ELSE model END,
        purchase_date=coalesce($9,purchase_date),purchase_price_cents=coalesce($10,purchase_price_cents),
        replacement_value_cents=coalesce($11,replacement_value_cents),notes=CASE WHEN $12 THEN $13 ELSE notes END,
        operating_hours=coalesce($14::double precision::numeric,operating_hours),version=version+1,updated_at=$15 WHERE id=$1")
        .bind(asset).bind(&new_code)
        .bind(input.serial_number.is_some()).bind(blank(&input.serial_number).flatten())
        .bind(input.manufacturer.is_some()).bind(blank(&input.manufacturer).flatten())
        .bind(input.model.is_some()).bind(blank(&input.model).flatten())
        .bind(input.purchase_date.map(|date| date.0)).bind(cents(input.purchase_price)?).bind(cents(input.replacement_value)?)
        .bind(input.notes.is_some()).bind(&input.notes).bind(input.operating_hours).bind(now)
        .execute(&mut *tx).await?;
    if let Some(hours) = input
        .operating_hours
        .filter(|hours| (hours - meter).abs() > f64::EPSILON)
    {
        sqlx::query("INSERT INTO runtime_entries (id,item_id,asset_instance_id,recorded_by_id,hours,reading_after,source,
            recorded_at,notes,created_at,updated_at)
            VALUES (gen_random_uuid(),$1,$2,$3,$4::double precision::numeric,$5::double precision::numeric,'correction',$6,
              'Meter reading corrected',$6,$6)")
            .bind(item).bind(asset).bind(ctx.actor_id()).bind(hours - meter).bind(hours).bind(now).execute(&mut *tx).await?;
        crate::operations::kernel::runtime_recorded(
            ctx,
            &mut tx,
            item,
            Some(asset),
            hours - meter,
            "correction",
            now,
        )
        .await?;
    }
    asset_event(
        ctx,
        &mut tx,
        asset,
        "asset.updated",
        json!({"itemId":item,"assetCode":new_code}),
        now,
    )
    .await?;
    finish(ctx, tx, item, asset, now).await
}

async fn save(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    asset: Option<Uuid>,
    input: Input,
) -> Result<Value, Failure> {
    match asset {
        Some(asset) => update_asset(ctx, pool, item, asset, input).await,
        None => create_asset(ctx, pool, item, input).await,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Relocation {
    location_id: Uuid,
    expected_version: i64,
    notes: Option<String>,
}

/// Quarkus `CatalogService.relocateAsset`.
pub(crate) async fn relocate(
    ctx: &Ctx,
    pool: &PgPool,
    (item, asset): (Uuid, Uuid),
    input: Relocation,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    let (_, _, _, policy) = serialized_item(
        ctx,
        &mut tx,
        item,
        "Asset codes only exist on serialized items",
    )
    .await?;
    let (location, _, state, _, version, _) = lock_existing(ctx, &mut tx, item, asset).await?;
    if input.expected_version != version {
        return Err(Failure::Conflict(
            "Asset version conflict; reload the asset",
        ));
    }
    if !matches!(
        state.as_str(),
        "available" | "damaged" | "in_repair" | "in_maintenance"
    ) {
        return Err(Failure::Conflict(
            "Asset cannot be relocated in its current state",
        ));
    }
    items::require_stock_location(&mut tx, input.location_id).await?;
    locations::lock_for_catalog(ctx, &mut tx, input.location_id, policy.is_some()).await?;
    let now = timestamp(&mut tx).await?;
    if location == Some(input.location_id) {
        let row = view(ctx, &mut tx, asset).await?;
        tx.commit().await?;
        return Ok(row);
    }
    let notes = optional_note(input.notes.as_deref().unwrap_or_default(), 255, "Notes")?;
    asset_movement(
        ctx,
        &mut tx,
        item,
        Some(asset),
        "adjusted",
        location,
        Some(input.location_id),
        "Asset relocation",
        notes.as_deref(),
        now,
    )
    .await?;
    sqlx::query("UPDATE asset_instances SET current_location_id=$2,version=version+1,updated_at=$3 WHERE id=$1")
        .bind(asset).bind(input.location_id).bind(now).execute(&mut *tx).await?;
    asset_event(
        ctx,
        &mut tx,
        asset,
        "asset.relocated",
        json!({"itemId":item,"locationId":input.location_id}),
        now,
    )
    .await?;
    let row = view(ctx, &mut tx, asset).await?;
    tx.commit().await?;
    Ok(row)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConditionChange {
    condition_status: String,
    expected_version: i64,
}

/// Quarkus `CatalogService.updateAssetCondition`.
pub(crate) async fn condition(
    ctx: &Ctx,
    pool: &PgPool,
    (item, asset): (Uuid, Uuid),
    input: ConditionChange,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    let (_, _, _, policy) = serialized_item(
        ctx,
        &mut tx,
        item,
        "Asset codes only exist on serialized items",
    )
    .await?;
    if policy.is_none() {
        ctx.actor.require(Role::WarehouseCrew)?;
    }
    let (_, _, state, previous, version, _) = lock_existing(ctx, &mut tx, item, asset).await?;
    if input.expected_version != version {
        return Err(Failure::Conflict(
            "Asset version conflict; reload the asset",
        ));
    }
    if !CONDITIONS.contains(&input.condition_status.as_str()) {
        return Err(Failure::Validation(
            "conditionStatus: unknown condition".into(),
        ));
    }
    if input.condition_status == "lost" {
        return Err(Failure::Invalid(
            "Lost assets must be recorded through custody reconciliation".into(),
        ));
    }
    let next = if matches!(state.as_str(), "available" | "damaged") {
        returned_state(&input.condition_status).to_owned()
    } else {
        state
    };
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE asset_instances SET condition_status=$2,availability_status=$3,version=version+1,updated_at=$4 WHERE id=$1")
        .bind(asset).bind(&input.condition_status).bind(next).bind(now).execute(&mut *tx).await?;
    asset_event(
        ctx,
        &mut tx,
        asset,
        "asset.condition_changed",
        json!({"itemId":item,"from":previous,"to":input.condition_status}),
        now,
    )
    .await?;
    let row = view(ctx, &mut tx, asset).await?;
    tx.commit().await?;
    Ok(row)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Recode {
    code_prefix: String,
    start_number: i64,
    asset_ids: Vec<Uuid>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AssetIds {
    asset_ids: Vec<Uuid>,
}

async fn owned_active(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Unit>, Failure> {
    if ids.is_empty() {
        return Err(Failure::Validation("assetIds: must not be empty".into()));
    }
    let mut seen = std::collections::HashSet::new();
    let mut units = Vec::with_capacity(ids.len());
    for id in ids {
        if !seen.insert(*id) {
            return Err(Failure::Invalid("An asset is listed twice".into()));
        }
        units.push(lock_existing(ctx, tx, item, *id).await?);
    }
    Ok(units)
}

/// Quarkus `CatalogService.recodeAssets`: renames the units in order to `prefix + NNN` from `startNumber`.
pub(crate) async fn recode(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: Recode,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    serialized_item(
        ctx,
        &mut tx,
        item,
        "Asset codes only exist on serialized items",
    )
    .await?;
    owned_active(ctx, &mut tx, item, &input.asset_ids).await?;
    if input.start_number < 1 {
        return Err(Failure::Validation(
            "startNumber: must be greater than or equal to 1".into(),
        ));
    }
    let prefix = validated_text(&input.code_prefix, 200, "Code prefix")?.to_uppercase();
    let codes: Vec<String> = (0..input.asset_ids.len() as i64)
        .map(|offset| format!("{prefix}{:03}", input.start_number + offset))
        .collect();
    for code in &codes {
        if code_taken(&mut tx, code, &input.asset_ids).await? {
            return Err(Failure::Conflict("Asset code already exists"));
        }
    }
    let now = timestamp(&mut tx).await?;
    // Park the units on unique placeholders first so swapped codes never collide.
    sqlx::query("UPDATE asset_instances SET asset_code='~RECODE-'||id WHERE id=ANY($1)")
        .bind(&input.asset_ids)
        .execute(&mut *tx)
        .await?;
    for (id, code) in input.asset_ids.iter().zip(&codes) {
        sqlx::query(
            "UPDATE asset_instances SET asset_code=$2,version=version+1,updated_at=$3 WHERE id=$1",
        )
        .bind(id)
        .bind(code)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        asset_event(
            ctx,
            &mut tx,
            *id,
            "asset.updated",
            json!({"itemId":item,"assetCode":code}),
            now,
        )
        .await?;
    }
    catalog_changed(ctx, &mut tx, "items", item, "updated", now).await?;
    let sql = format!(
        "SELECT {VIEW} {FROM} WHERE a.id=ANY($2) AND {SCOPE} ORDER BY array_position($2,a.id)"
    );
    let rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(&input.asset_ids)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Value::Array(rows))
}

/// Quarkus `CatalogService.writeOff`: only idle units without outstanding custody leave the inventory.
async fn write_off_unit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Uuid,
    unit: &Unit,
    now: i64,
) -> Result<(), Failure> {
    let (location, custodian, state, _, _, code) = unit;
    if !matches!(
        state.as_str(),
        "available" | "damaged" | "in_repair" | "in_maintenance" | "lost"
    ) || custodian.is_some()
    {
        return Err(Failure::Conflict(
            "Reconcile the asset's reservation, custody, transfer or pending return before write-off",
        ));
    }
    asset_movement(
        ctx,
        tx,
        item,
        Some(asset),
        "written_off",
        *location,
        None,
        "Asset write-off",
        Some(&format!("Retired asset {code}")),
        now,
    )
    .await?;
    sqlx::query("UPDATE asset_instances SET availability_status='written_off',active=false,version=version+1,updated_at=$2 WHERE id=$1")
        .bind(asset).bind(now).execute(&mut **tx).await?;
    asset_event(
        ctx,
        tx,
        asset,
        "asset.written_off",
        json!({"itemId":item,"assetCode":code}),
        now,
    )
    .await
}

async fn require_write_off(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
) -> Result<(), Failure> {
    let (_, _, _, policy) =
        serialized_item(ctx, tx, item, "Asset codes only exist on serialized items").await?;
    if policy.is_none() {
        ctx.actor.require(Role::Admin)?;
    }
    Ok(())
}

/// Quarkus `CatalogService.writeOffAssets`: all or nothing.
pub(crate) async fn write_off(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: AssetIds,
) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    require_write_off(ctx, &mut tx, item).await?;
    let units = owned_active(ctx, &mut tx, item, &input.asset_ids).await?;
    let now = timestamp(&mut tx).await?;
    for (id, unit) in input.asset_ids.iter().zip(&units) {
        write_off_unit(ctx, &mut tx, item, *id, unit, now).await?;
    }
    catalog_changed(ctx, &mut tx, "items", item, "updated", now).await?;
    tx.commit().await?;
    Ok(())
}

/// Quarkus `CatalogService.deleteAsset`: retiring an inactive unit is a no-op.
pub(crate) async fn retire(
    ctx: &Ctx,
    pool: &PgPool,
    (item, id): (Uuid, Uuid),
) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    require_write_off(ctx, &mut tx, item).await?;
    let active: bool =
        sqlx::query_scalar("SELECT active FROM asset_instances WHERE id=$1 AND item_id=$2")
            .bind(id)
            .bind(item)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    if active {
        let unit = lock_existing(ctx, &mut tx, item, id).await?;
        let now = timestamp(&mut tx).await?;
        write_off_unit(ctx, &mut tx, item, id, &unit, now).await?;
        catalog_changed(ctx, &mut tx, "items", item, "updated", now).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeInput {
    hours: Option<f64>,
    reading: Option<f64>,
    event_occurrence_id: Option<Uuid>,
    notes: Option<String>,
    expected_version: i64,
}

const RUNTIME:&str="jsonb_build_object('id',r.id,'itemId',r.item_id,'assetInstanceId',r.asset_instance_id,
    'assetCode',a.asset_code,'eventOccurrenceId',case when $1 then e.id end,'eventName',case when $1 then e.name end,
    'eventStartDate',case when $1 then (e.start_date) end,
    'orderId',case when $1 then r.order_id end,'orderLabel',case when $1 then coalesce(o.name,o.order_code) end,
    'hours',r.hours,'readingAfter',r.reading_after,'source',r.source,'recordedAt',(r.recorded_at),
    'recordedByName',u.name,'notes',r.notes,'_private',i.access_policy_id is not null
        or exists(select 1 from storage_locations l where l.id=a.current_location_id and l.access_policy_id is not null))";
const RUNTIME_FROM:&str="FROM runtime_entries r JOIN items i ON i.id=r.item_id
    LEFT JOIN asset_instances a ON a.id=r.asset_instance_id LEFT JOIN event_occurrences e ON e.id=r.event_occurrence_id
    LEFT JOIN orders o ON o.id=r.order_id JOIN app_users u ON u.id=r.recorded_by_id";

pub(crate) async fn log_runtime(
    ctx: &Ctx,
    pool: &PgPool,
    (item, asset): (Uuid, Uuid),
    input: RuntimeInput,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    items::lock_item_edit(ctx, &mut tx, item).await?;
    let (_, _, _, _, version, _) = lock_existing(ctx, &mut tx, item, asset).await?;
    if version != input.expected_version {
        return Err(Failure::Conflict(
            "The asset changed. Reload the meter reading.",
        ));
    }
    let (tracked, before): (bool, f64) = sqlx::query_as(
        "SELECT i.tracks_runtime,a.operating_hours::double precision
        FROM items i JOIN asset_instances a ON a.item_id=i.id WHERE i.id=$1 AND a.id=$2",
    )
    .bind(item)
    .bind(asset)
    .fetch_one(&mut *tx)
    .await?;
    let reading = match (input.hours, input.reading) {
        (Some(hours), None) if hours > 0.0 => before + hours,
        (None, Some(reading)) => reading,
        _ => {
            return Err(Failure::Invalid(
                "Enter either hours run or a new meter reading".into(),
            ));
        }
    };
    let reading = (reading * 100.0).round() / 100.0;
    if !tracked || reading <= before || reading >= 1e36 {
        return Err(Failure::Invalid(
            "The meter must advance on a runtime-tracked item".into(),
        ));
    }
    if let Some(event) = input.event_occurrence_id {
        ctx.actor.require(Role::ReadOnly)?;
        let valid: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM event_occurrences WHERE id=$1)")
                .bind(event)
                .fetch_one(&mut *tx)
                .await?;
        if !valid {
            return Err(Failure::NotFound);
        }
    }
    let now = timestamp(&mut tx).await?;
    let id = Uuid::new_v4();
    sqlx::query("UPDATE asset_instances SET operating_hours=$2::double precision::numeric,version=version+1,updated_at=$3 WHERE id=$1")
        .bind(asset).bind(reading).bind(now).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO runtime_entries (id,item_id,asset_instance_id,event_occurrence_id,recorded_by_id,
        hours,reading_after,source,recorded_at,notes,created_at,updated_at)
        VALUES($1,$2,$3,$4,$5,$6::double precision::numeric,$7::double precision::numeric,'manual',$8,$9,$8,$8)")
        .bind(id).bind(item).bind(asset).bind(input.event_occurrence_id).bind(ctx.actor_id()).bind(reading-before).bind(reading).bind(now)
        .bind(optional_note(input.notes.as_deref().unwrap_or_default(),255,"Runtime notes")?).execute(&mut *tx).await?;
    crate::operations::kernel::runtime_recorded(
        ctx,
        &mut tx,
        item,
        Some(asset),
        reading - before,
        "manual",
        now,
    )
    .await?;
    let sql = format!("SELECT {RUNTIME} {RUNTIME_FROM} WHERE r.id=$2");
    let row = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor.account.role >= Role::ReadOnly)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(row)
}

pub(crate) async fn asset_runtime(
    ctx: &Ctx,
    pool: &PgPool,
    (item, asset): (Uuid, Uuid),
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    runtime_rows(ctx, pool, item, Some(asset), page).await
}

pub(crate) async fn item_runtime(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    runtime_rows(ctx, pool, item, None, page).await
}

async fn runtime_rows(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    asset: Option<Uuid>,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    items::item_policy(ctx, &mut tx, item).await?;
    if let Some(id) = asset {
        let visible:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM asset_instances a LEFT JOIN storage_locations l ON l.id=a.current_location_id
            WHERE a.item_id=$1 AND a.id=$2 AND (l.id IS NULL OR rust_policy_visible(l.access_policy_id,$3,false)))")
            .bind(item).bind(id).bind(ctx.actor_id()).fetch_one(&mut *tx).await?;
        if !visible {
            return Err(Failure::NotFound);
        }
    }
    let sql=format!("SELECT {RUNTIME} {RUNTIME_FROM}
        WHERE r.item_id=$2 AND ($3::uuid IS NULL OR r.asset_instance_id=$3)
          AND NOT EXISTS(SELECT 1 FROM storage_locations l WHERE l.id=a.current_location_id AND NOT rust_policy_visible(l.access_policy_id,$4,false))
        ORDER BY r.recorded_at DESC,r.id LIMIT $5 OFFSET $6");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor.account.role >= Role::ReadOnly)
        .bind(item)
        .bind(asset)
        .bind(ctx.actor_id())
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(page.paged(rows))
}

/// Asset view of `id_sql` for embedding in other projections (`$1` is the actor).
pub(crate) fn view_of(id_sql: &str) -> String {
    format!("(SELECT {VIEW} {FROM} WHERE a.id={id_sql})")
}
