use crate::operations::contracts::{
    AddAsset, AssetChange, AssetUnit, Role, SerializedInput, SerializedItem, SerializedPage,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    access::sharing, kernel::Failure, kernel::commands, kernel::like_pattern, kernel::timestamp,
    kernel::validated_text, storage::locations,
};

const FIELDS:&str="i.id,i.sku,i.name,i.category,i.storage_location_id,
    (SELECT COALESCE(jsonb_agg(jsonb_build_object('id',a.id,'code',a.asset_code,'status',a.availability_status,
          'condition',a.condition_status,'locationId',a.current_location_id,'version',a.version,
          'heldByMe',a.current_custodian_id IS NOT DISTINCT FROM $ACTOR)
          ORDER BY lower(a.asset_code),a.id),'[]')
     FROM asset_instances a LEFT JOIN storage_locations l ON l.id=a.current_location_id
     WHERE a.item_id=i.id AND a.active AND (a.current_location_id IS NULL OR l.access_policy_id IS NULL))";

pub(crate) const SCOPE:&str="i.active AND i.tracking_mode='serialized' AND i.access_policy_id IS NULL
    AND i.ownership_type='organization' AND NOT EXISTS (
        SELECT 1 FROM storage_locations l WHERE l.id=i.storage_location_id AND l.access_policy_id IS NOT NULL)";

pub(crate) fn catalog_scope(actor: &str) -> String {
    format!("(({SCOPE}) OR (i.active AND i.tracking_mode='serialized' AND i.access_policy_id IS NOT NULL))
        AND rust_policy_visible(i.access_policy_id,{actor},false)")
}

fn fields(actor: &str) -> String {
    let home = sharing::location_visible("i.storage_location_id", actor);
    FIELDS
        .replace(
            "i.storage_location_id,",
            &format!("CASE WHEN {home} THEN i.storage_location_id END,"),
        )
        .replace(
            "l.access_policy_id IS NULL",
            &format!("rust_policy_visible(l.access_policy_id,{actor},false)"),
        )
        .replace("$ACTOR", actor)
}

type ItemRow = (
    Uuid,
    String,
    String,
    String,
    Option<Uuid>,
    Json<Vec<AssetUnit>>,
    bool,
    bool,
);
type AssetRow = (
    Uuid,
    String,
    String,
    String,
    Option<Uuid>,
    i64,
    bool,
    Option<Uuid>,
);

fn item(
    (id, sku, name, category, location_id, assets, can_edit, private_resource): ItemRow,
) -> SerializedItem {
    SerializedItem {
        can_edit,
        private_resource,
        id,
        sku,
        name,
        category,
        location_id,
        assets: assets.0,
    }
}

pub(crate) async fn get(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<SerializedItem, Failure> {
    let mut connection = pool.acquire().await?;
    read(ctx, &mut connection, id).await
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    search: &str,
    page: u32,
    size: u32,
) -> Result<SerializedPage, Failure> {
    let scope = catalog_scope("$4");
    let columns = fields("$4");
    let sql=format!("SELECT {columns},rust_policy_visible(i.access_policy_id,$4,true),i.access_policy_id IS NOT NULL FROM items i WHERE {scope}
        AND ($1='' OR lower(i.name) LIKE lower('%'||$1||'%') OR lower(i.sku) LIKE lower('%'||$1||'%'))
        ORDER BY lower(i.name),i.id LIMIT $2 OFFSET $3");
    let mut rows: Vec<ItemRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(like_pattern(search))
        .bind(i64::from(size) + 1)
        .bind(i64::from(page) * i64::from(size))
        .bind(ctx.actor_id())
        .fetch_all(pool)
        .await?;
    let has_more = rows.len() > size as usize;
    rows.truncate(size as usize);
    Ok(SerializedPage {
        items: rows.into_iter().map(item).collect(),
        has_more,
    })
}

async fn read(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<SerializedItem, Failure> {
    let scope = catalog_scope("$2");
    let columns = fields("$2");
    let sql = format!(
        "SELECT {columns},rust_policy_visible(i.access_policy_id,$2,true),i.access_policy_id IS NOT NULL FROM items i WHERE i.id=$1 AND {scope}"
    );
    let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(item(row))
}

async fn lock_editable(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    organization_takeout: bool,
) -> Result<(String, Option<Uuid>, bool), Failure> {
    sharing::lock_changes(transaction).await?;
    let scope = catalog_scope("$2");
    let sql = format!("SELECT i.sku,i.storage_location_id,i.access_policy_id IS NOT NULL,
        rust_policy_visible(i.access_policy_id,$2,true) FROM items i WHERE i.id=$1 AND {scope} FOR UPDATE");
    let (sku, home, private, editable): (String, Option<Uuid>, bool, bool) =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(ctx.actor_id())
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or(Failure::NotFound)?;
    if !(editable || !private && organization_takeout) {
        return Err(Failure::Forbidden(
            "You cannot edit or take out this equipment",
        ));
    }
    Ok((sku, home, private))
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    input: SerializedInput,
) -> Result<SerializedItem, Failure> {
    let sku = validated_text(&input.sku, 245, "SKU")?;
    let name = validated_text(&input.name, 255, "Item name")?;
    let category = validated_text(&input.category, 255, "Category")?;
    if !(0..=500).contains(&input.initial_quantity) {
        return Err(Failure::Invalid(
            "Opening quantity must be between 0 and 500 assets".into(),
        ));
    }
    let key = input.idempotency_key;
    let action = "asset_item.created";
    let payload = json!({"sku":sku,"name":name,"category":category,"location":input.location_id,"quantity":input.initial_quantity,"privateResource":input.private_resource});
    let mut transaction = pool.begin().await?;
    if let Some(prior) = replay(ctx, &mut transaction, key, action, &payload).await? {
        return Ok(prior);
    }
    sharing::lock_changes(&mut transaction).await?;
    if let Some(location) = input.location_id {
        locations::lock_for_catalog(ctx, &mut transaction, location, input.private_resource)
            .await?;
    }
    let id = Uuid::new_v4();
    let now = timestamp(&mut transaction).await?;
    let policy = sharing::creation_policy(
        ctx,
        &mut transaction,
        input.private_resource,
        input.location_id,
        now,
    )
    .await?;
    sqlx::query(
        "INSERT INTO items (id,sku,name,category,storage_location_id,created_at,updated_at,active,
             current_operating_hours,min_stock,unit_value_cents,inventory_role,out_of_service,tracking_mode,event_tags,access_policy_id,ownership_type,owner_name)
         VALUES ($1,$2,$3,$4,$5,$6,$6,true,0,0,0,'returnable',false,'serialized','[]',$7,CASE WHEN $7::uuid IS NULL THEN 'organization' ELSE 'private_owner' END,$8)",
    ).bind(id).bind(&sku).bind(name).bind(category).bind(input.location_id).bind(now).bind(policy).bind(policy.map(|_| ctx.actor.account.name.clone()))
        .execute(&mut *transaction).await.map_err(|error|conflict(error,"SKU already exists"))?;
    for number in 1..=input.initial_quantity {
        insert_unit(
            ctx,
            &mut transaction,
            id,
            &format!("{sku}-{number:03}"),
            input.location_id,
            key,
            now,
        )
        .await?;
    }
    finish(ctx, transaction, id, key, action, payload, now).await
}

pub(crate) async fn add(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: AddAsset,
) -> Result<SerializedItem, Failure> {
    let key = input.idempotency_key;
    let action = "asset.added";
    let code = input
        .code
        .as_deref()
        .filter(|code| !code.trim().is_empty())
        .map(|code| validated_text(code, 255, "Asset code"))
        .transpose()?;
    let payload = json!({"item":id,"code":code,"location":input.location_id});
    let mut transaction = pool.begin().await?;
    commands::lock(&mut transaction, key).await?;
    let (sku, home, private) = lock_editable(ctx, &mut transaction, id, false).await?;
    if let Some(prior) = replay(ctx, &mut transaction, key, action, &payload).await? {
        return Ok(prior);
    }
    let location = input.location_id.or(home);
    if let Some(location) = location {
        locations::lock_for_catalog(ctx, &mut transaction, location, private).await?;
    }
    let code = match code {
        Some(code) => code,
        None => {
            let prefix = format!("{sku}-");
            let existing:Vec<String>=sqlx::query_scalar(
                "SELECT asset_code FROM asset_instances WHERE item_id=$1 OR starts_with(lower(asset_code),lower($2))"
            ).bind(id).bind(&prefix).fetch_all(&mut *transaction).await?;
            (1..=100_000)
                .map(|sequence| format!("{prefix}{sequence:03}"))
                .find(|candidate| {
                    !existing
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(candidate))
                })
                .ok_or(Failure::Conflict("No generated code is available"))?
        }
    };
    let now = timestamp(&mut transaction).await?;
    insert_unit(ctx, &mut transaction, id, &code, location, key, now).await?;
    finish(ctx, transaction, id, key, action, payload, now).await
}

pub(crate) async fn insert_unit(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    code: &str,
    location: Option<Uuid>,
    key: Uuid,
    now: i64,
) -> Result<Uuid, Failure> {
    unique_code(transaction, code, None).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO asset_instances (id,item_id,asset_code,current_location_id,active,operating_hours,
             created_at,updated_at,version,availability_status,condition_status,out_of_service)
         VALUES ($1,$2,$3,$4,true,0,$5,$5,0,'available','new_condition',false)",
    ).bind(id).bind(item).bind(code).bind(location).bind(now).execute(&mut **transaction).await
        .map_err(|error|conflict(error,"Asset code already exists"))?;
    movement(
        ctx,
        transaction,
        item,
        id,
        "added",
        None,
        location,
        key,
        now,
    )
    .await?;
    Ok(id)
}

/// Registers a unit created together with its item (Quarkus contract): condition `good`, and the opening
/// stock is booked once for all units by the caller.
pub(crate) async fn register_unit(
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    code: &str,
    location: Option<Uuid>,
    now: i64,
) -> Result<Uuid, Failure> {
    unique_code(transaction, code, None).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO asset_instances (id,item_id,asset_code,current_location_id,active,operating_hours,
             created_at,updated_at,version,availability_status,condition_status,out_of_service)
         VALUES ($1,$2,$3,$4,true,0,$5,$5,0,'available','good',false)",
    ).bind(id).bind(item).bind(code).bind(location).bind(now).execute(&mut **transaction).await
        .map_err(|error|conflict(error,"Asset code already exists"))?;
    Ok(id)
}

pub(crate) async fn unique_code(
    transaction: &mut Transaction<'_, Postgres>,
    code: &str,
    except: Option<Uuid>,
) -> Result<(), Failure> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(lower($1), 17))")
        .bind(code)
        .execute(&mut **transaction)
        .await?;
    let exists:bool=sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM asset_instances WHERE lower(asset_code)=lower($1) AND id IS DISTINCT FROM $2)",
    ).bind(code).bind(except).fetch_one(&mut **transaction).await?;
    if exists {
        return Err(Failure::Conflict("Asset code already exists"));
    }
    Ok(())
}

pub(crate) async fn change(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    asset: Uuid,
    operation: &str,
    input: AssetChange,
) -> Result<SerializedItem, Failure> {
    if !matches!(operation, "edit" | "checkout" | "checkin" | "write-off") {
        return Err(Failure::NotFound);
    }
    let actor = ctx.actor.clone();
    if operation == "write-off" && !actor.development {
        actor.require(Role::Admin)?;
    }
    let key = input.idempotency_key;
    let action = "asset.changed";
    let payload = json!({"item":item,"asset":asset,"operation":operation,"input":input});
    let mut transaction = pool.begin().await?;
    commands::lock(&mut transaction, key).await?;
    let takeout = actor.account.role >= Role::Ash && matches!(operation, "checkout" | "checkin");
    let (_, home, private) = lock_editable(ctx, &mut transaction, item, takeout).await?;
    if let Some(prior) = replay(ctx, &mut transaction, key, action, &payload).await? {
        return Ok(prior);
    }
    let (_,old_code,state,condition,location,version,held,current_custodian):AssetRow=sqlx::query_as(
        "SELECT a.id,a.asset_code,a.availability_status,a.condition_status,a.current_location_id,a.version,a.out_of_service,a.current_custodian_id
         FROM asset_instances a LEFT JOIN storage_locations l ON l.id=a.current_location_id
         WHERE a.item_id=$1 AND a.id=$2 AND a.active AND (a.current_location_id IS NULL OR
              ((NOT $4 AND l.access_policy_id IS NULL) OR ($4 AND rust_policy_visible(l.access_policy_id,$3,true)))) FOR UPDATE OF a",
    ).bind(item).bind(asset).bind(ctx.actor_id()).bind(private).fetch_optional(&mut *transaction).await?.ok_or(Failure::NotFound)?;
    if version != input.version {
        return Err(Failure::Conflict("Asset was changed by another operation"));
    }
    let now = timestamp(&mut transaction).await?;
    let (new_state, new_condition, new_location, code, custodian, stock_type) =
        match (operation, state.as_str()) {
            ("edit", "available" | "damaged") => {
                let code = input
                    .code
                    .as_deref()
                    .map(|code| validated_text(code, 255, "Asset code"))
                    .transpose()?
                    .unwrap_or(old_code);
                unique_code(&mut transaction, &code, Some(asset)).await?;
                let condition = input.condition.unwrap_or(condition);
                if !matches!(
                    condition.as_str(),
                    "new_condition" | "good" | "fair" | "damaged" | "unsafe"
                ) {
                    return Err(Failure::Invalid("Unsupported asset condition".into()));
                }
                let state = if matches!(condition.as_str(), "damaged" | "unsafe") {
                    "damaged"
                } else {
                    "available"
                };
                (state, condition, input.location_id, code, None, None)
            }
            ("checkout", "available")
                if !held && !matches!(condition.as_str(), "damaged" | "unsafe" | "lost") =>
            {
                crate::operations::maintenance::schedules::require_usable(
                    &mut transaction,
                    item,
                    Some(asset),
                )
                .await?;
                if let Some(location) = location {
                    lock_asset_location(ctx, &mut transaction, location, private).await?;
                }
                (
                    "in_custody",
                    condition,
                    None,
                    old_code,
                    Some(ctx.actor_id()),
                    Some("checkout"),
                )
            }
            ("checkin", "in_custody")
                if private
                    || actor.account.role >= Role::WarehouseCrew
                    || current_custodian == Some(actor.account.id) =>
            {
                (
                    "available",
                    condition,
                    input.location_id.or(home),
                    old_code,
                    None,
                    Some("checkin"),
                )
            }
            ("write-off", "available" | "damaged") => (
                "written_off",
                "lost".into(),
                None,
                old_code,
                None,
                Some("written_off"),
            ),
            _ => return Err(Failure::Conflict("Asset is unavailable for that operation")),
        };
    if let Some(location) = new_location {
        lock_asset_location(ctx, &mut transaction, location, private).await?;
    }
    sqlx::query(
        "UPDATE asset_instances SET asset_code=$2,availability_status=$3,condition_status=$4,
             current_location_id=$5,current_custodian_id=$6,version=version+1,updated_at=$7 WHERE id=$1",
    ).bind(asset).bind(code).bind(new_state).bind(new_condition).bind(new_location).bind(custodian).bind(now)
        .execute(&mut *transaction).await.map_err(|error|conflict(error,"Asset code already exists"))?;
    if let Some(kind) = stock_type {
        movement(
            ctx,
            &mut transaction,
            item,
            asset,
            kind,
            location,
            new_location,
            key,
            now,
        )
        .await?;
    }
    finish(ctx, transaction, item, key, action, payload, now).await
}

async fn lock_asset_location(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    location: Uuid,
    private: bool,
) -> Result<(), Failure> {
    if private {
        locations::lock_for_catalog(ctx, tx, location, true).await?;
    } else {
        locations::lock_active(tx, location).await?;
    }
    Ok(())
}

pub(crate) async fn movement(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Uuid,
    kind: &str,
    source: Option<Uuid>,
    destination: Option<Uuid>,
    key: Uuid,
    now: i64,
) -> Result<(), sqlx::Error> {
    ledger::record(
        transaction,
        &Movement {
            asset: Some(asset),
            source,
            destination,
            client_command: Some(key),
            ..Movement::new(item, kind, 1, ctx.actor_id(), now)
        },
    )
    .await?;
    Ok(())
}

async fn replay(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    key: Uuid,
    action: &str,
    payload: &Value,
) -> Result<Option<SerializedItem>, Failure> {
    commands::lock(transaction, key).await?;
    let prior: Option<SerializedItem> =
        commands::result(ctx, transaction, key, action, payload).await?;
    match prior {
        Some(item) => Ok(Some(read(ctx, transaction, item.id).await?)),
        None => Ok(None),
    }
}

async fn finish(
    ctx: &Ctx,
    mut transaction: Transaction<'_, Postgres>,
    id: Uuid,
    key: Uuid,
    action: &str,
    payload: Value,
    now: i64,
) -> Result<SerializedItem, Failure> {
    if matches!(action, "asset_item.created" | "asset.added") {
        crate::operations::maintenance::schedules::apply_defaults(
            &mut transaction,
            None,
            Some(id),
            now,
        )
        .await?;
    }
    let item = read(ctx, &mut transaction, id).await?;
    commands::record(ctx, &mut transaction, key, action, payload, &item, now).await?;
    api::record(
        &mut transaction,
        api::Event {
            aggregate_type: "item",
            aggregate_id: id,
            event_type: action,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: Some(key),
            payload: json!({"itemId":id}),
            occurred_at: now,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(item)
}

fn conflict(error: sqlx::Error, message: &'static str) -> Failure {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => Failure::Conflict(message),
        _ => Failure::Database(error),
    }
}
