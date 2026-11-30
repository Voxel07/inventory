use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    access::sharing, kernel::Failure, kernel::Page, kernel::RawPage, kernel::SqlArgs,
    kernel::catalog_changed, kernel::commands, kernel::like_pattern, kernel::raw_page_sql,
    kernel::timestamp, kernel::validated_text, storage::locations,
};

const ITEM_COLUMNS: &str = "jsonb_build_object(
    'id',i.id,'created',(i.created_at),'updated',(i.updated_at),
    'sku',i.sku,'name',i.name,'description',i.description,'minStock',i.min_stock,
    'value',i.unit_value_cents::numeric/100,'category',i.category,'subcategory',i.subcategory,'supplier',i.supplier,
    'purchaseUrl',i.purchase_url,'eventTypes',i.event_tags,'isConsumable',i.inventory_role='consumable',
    'trackingMode',i.tracking_mode,'inventoryRole',i.inventory_role,'unit',i.unit,
    'quantityDecimals',i.quantity_decimals,'unitCapacity',i.unit_capacity,
    'storageLocation',case when home.visible then i.storage_location_id end,
    'returnLocation',case when home.return_visible then i.return_location_id end,
    'locationRestricted',i.storage_location_id is not null and not home.visible,
    'status',case when i.active then 'available' else 'retired' end,
    'images',coalesce((select jsonb_agg(img.object_key order by img.display_order,img.id) from item_images img where img.item_id=i.id),'[]'),
    'hint',i.hint,'positionDetails',case when home.visible then i.position_details end,'containerSize',i.container_size,
    'containerCount',case when i.container_size is not null then (greatest(s.on_hand,0)::bigint/i.container_size::bigint) end,
    'containerRemainingCount',case when i.container_size is not null then (greatest(s.on_hand,0)::bigint%i.container_size::bigint) end,
    'nextMaintenanceDue', (select min((floor(m.next_due_at/86400000.0)*86400000)::bigint) from maintenance_schedules m
        where m.item_id=i.id and m.active and m.interval_type='date'),
    'currentOperatingHours',i.current_operating_hours,'tracksRuntime',i.tracks_runtime,
    'fuelConsumptionLitersPer100Km',i.fuel_consumption_l_100km,'batteryReplacementDue',(i.battery_replacement_due),
    'bestBeforeDate',(i.best_before_date),
    'maintenanceStatus',case when i.out_of_service then 'out_of_service'
        when inventory_maintenance_attention(i.id) then 'due_soon' else 'certified' end,
    'blockingMaintenance',coalesce((select jsonb_agg(jsonb_build_object('scheduleId',m.id,'maintenanceType',m.maintenance_type,
        'status',case when m.next_due_at is null and m.next_due_value is null then 'unknown' else 'due' end,
        'intervalType',m.interval_type,'nextDueAt',(m.next_due_at),'nextDueValue',m.next_due_value) order by m.id)
        from maintenance_schedules m where m.item_id=i.id and m.active and m.checkout_blocking and m.asset_instance_id is null
          and m.interval_type='date' and (m.next_due_at is null or m.next_due_at<=extract(epoch from now())*1000)),'[]'),
    'stock',jsonb_build_object('totalOwned',case when i.ownership_type='external' then 0 else s.total_owned end,
        'onHand',s.on_hand,'checkedOut',s.checked_out,
        'inTransit',s.in_transit,'damaged',s.damaged,'reserved',s.reserved,
        -- Restricted (external or commitment-gated) stock is only available through an event commitment.
        'available',case when i.access_policy_id is null and (i.ownership_type<>'organization'
          or i.availability_policy<>'available') then 0 else s.available end,
        'maintenance',s.maintenance,'ordered',s.ordered),
    'access',rust_inventory_access(i.access_policy_id,$1))";

/// Item view including the visible home and return locations (`expand`, omitted when empty), as in the
/// Quarkus contract.
pub(crate) fn item_columns() -> String {
    let home = locations::view_of("i.storage_location_id");
    let returns = locations::view_of("i.return_location_id");
    item_columns_with_locations(&home, &returns)
}

fn item_columns_with_locations(home: &str, returns: &str) -> String {
    // `expand` joins the item object directly: concatenating with `||` re-walks the nested location views per row.
    let storage = "i.storage_location_id IS NOT NULL AND home.visible";
    let returned = "i.return_location_id IS NOT NULL AND home.return_visible";
    let open = ITEM_COLUMNS
        .strip_suffix(')')
        .expect("ITEM_COLUMNS is a single JSON object constructor");
    format!(
        "CASE WHEN ({storage}) OR ({returned}) THEN {open},'expand',CASE
              WHEN NOT ({returned}) THEN jsonb_build_object('storageLocation',{home})
              WHEN NOT ({storage}) THEN jsonb_build_object('returnLocation',{returns})
              ELSE jsonb_build_object('storageLocation',{home},'returnLocation',{returns}) END)
            ELSE {ITEM_COLUMNS} END"
    )
}

/// Item view without stock facts, used for assembly components (Quarkus projects them with a null stock state).
pub(crate) fn item_columns_without_stock() -> String {
    format!(
        "{} || jsonb_build_object('stock',null,'containerCount',null,'containerRemainingCount',null)",
        item_columns()
    )
}

pub(crate) const ITEM_JOINS: &str = "cross join lateral rust_item_stock(i.id) s
    cross join lateral (select
        not exists(select 1 from storage_locations l where l.id=i.storage_location_id and not rust_policy_visible(l.access_policy_id,$1,false)) as visible,
        not exists(select 1 from storage_locations l where l.id=i.return_location_id and not rust_policy_visible(l.access_policy_id,$1,false)) as return_visible
    ) home";

fn page_location_ctes() -> String {
    format!(
        ", location_ids AS (
        SELECT storage_location_id AS id FROM page WHERE storage_location_id IS NOT NULL
        UNION SELECT return_location_id FROM page WHERE return_location_id IS NOT NULL
    ), location_views AS MATERIALIZED (
        SELECT l.id,{view} AS value
        FROM location_ids ids JOIN storage_locations l ON l.id=ids.id {relations}
        WHERE rust_policy_visible(l.access_policy_id,$1,false)
    ), attention AS MATERIALIZED (
        SELECT DISTINCT t.id FROM inventory_maintenance_attention_items(ARRAY(SELECT id FROM page)) t(id)
    )",
        view = locations::VIEW,
        relations = locations::RELATIONS
    )
}

/// Item view for a `page` relation joined with [`PAGE_LOCATION_JOINS`] under [`page_location_ctes`].
fn page_item_columns() -> String {
    debug_assert!(ITEM_COLUMNS.contains("inventory_maintenance_attention(i.id)"));
    item_columns_with_locations("storage.value", "returns.value").replace(
        "inventory_maintenance_attention(i.id)",
        "i.id IN (SELECT id FROM attention)",
    )
}

const PAGE_LOCATION_JOINS: &str = "LEFT JOIN location_views storage ON storage.id=i.storage_location_id
    LEFT JOIN location_views returns ON returns.id=i.return_location_id
    CROSS JOIN LATERAL (SELECT i.storage_location_id IS NULL OR storage.id IS NOT NULL AS visible,
                               i.return_location_id IS NULL OR returns.id IS NOT NULL AS return_visible) home
    CROSS JOIN LATERAL rust_item_stock(i.id) s";

/// Catalog listing filters.
#[derive(Default)]
pub(crate) struct CatalogQuery {
    pub(crate) search: String,
    pub(crate) category: String,
    pub(crate) event: Option<String>,
    pub(crate) include_untagged: bool,
    pub(crate) mine: bool,
    pub(crate) attention: bool,
    pub(crate) ids: Vec<Uuid>,
    pub(crate) locations: Vec<Uuid>,
    pub(crate) sort: String,
}

/// One catalog page as values, for callers that inspect the rows.
pub(crate) async fn items(
    ctx: &Ctx,
    pool: &PgPool,
    query: CatalogQuery,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    items_json(ctx, pool, query, page).await?.into_paged()
}

/// One catalog page rendered by PostgreSQL.
pub(crate) async fn items_json(
    ctx: &Ctx,
    pool: &PgPool,
    query: CatalogQuery,
    page: Page,
) -> Result<RawPage, Failure> {
    let invalid = || Failure::Invalid("Invalid catalog filter".into());
    if query.search.chars().count() > 255
        || query.category.chars().count() > 255
        || query.ids.len() > 2000
        || query.locations.len() > 2000
    {
        return Err(invalid());
    }
    let order = match query.sort.as_str() {
        "name" => "lower(i.name),i.id",
        "sku" => "lower(i.sku),i.id",
        _ => "i.updated_at DESC,lower(i.name),i.id",
    };
    let (limit, offset) = page.bounds()?;
    // `$1` is the actor: the item, location and access projections refer to it.
    let mut args = SqlArgs::default();
    args.bind(ctx.actor_id());
    let (limit, offset) = (args.bind(limit), args.bind(offset));
    let mut filters = String::new();
    let search = like_pattern(query.search.trim());
    if !search.is_empty() {
        let search = args.bind(search);
        filters += &format!(" AND (lower(i.name) LIKE lower('%'||{search}||'%') OR lower(i.sku) LIKE lower('%'||{search}||'%')
            OR lower(i.category) LIKE lower('%'||{search}||'%'))");
    }
    if !query.category.is_empty() {
        filters += &format!(
            " AND lower(i.category)=lower({})",
            args.bind(query.category)
        );
    }
    if let Some(event) = query.event {
        let event = args.bind(event);
        filters += &if query.include_untagged {
            format!(" AND (i.event_tags ? {event} OR i.event_tags='[]')")
        } else {
            format!(" AND i.event_tags ? {event}")
        };
    }
    if query.mine {
        filters += " AND EXISTS (SELECT 1 FROM inventory_access_policies p WHERE p.id=i.access_policy_id AND p.owner_user_id=$1)";
    }
    if query.attention {
        filters += " AND inventory_maintenance_attention(i.id)";
    }
    if !query.ids.is_empty() {
        filters += &format!(" AND i.id=ANY({})", args.bind(query.ids));
    }
    let subtree = if query.locations.is_empty() {
        String::new()
    } else {
        filters += " AND (i.storage_location_id IN (SELECT id FROM subtree)
            OR EXISTS (SELECT 1 FROM inventory_positions p JOIN subtree t ON t.id=p.location_id
                       WHERE p.item_id=i.id AND p.quantity_on_hand>0))";
        format!("subtree AS MATERIALIZED (
            SELECT l.id FROM storage_locations l WHERE l.id=ANY({}::uuid[]) AND rust_policy_visible(l.access_policy_id,$1,false)
            UNION SELECT c.id FROM storage_locations c JOIN subtree t ON c.parent_location_id=t.id
              WHERE rust_policy_visible(c.access_policy_id,$1,false)
        ), ", args.bind(query.locations))
    };
    let sql = format!("WITH RECURSIVE {subtree}actor AS MATERIALIZED (SELECT * FROM rust_actor($1)
    ), page AS MATERIALIZED (
        SELECT i.* FROM items i CROSS JOIN actor a
        WHERE i.active AND rust_actor_visible(i.access_policy_id,a.id,a.is_admin,a.sees_public,false){filters}
        ORDER BY {order} LIMIT {limit} OFFSET {offset}
    ) {location_ctes}
    {rendered}", location_ctes = page_location_ctes(),
    rendered = raw_page_sql(&format!("SELECT {columns} AS v, row_number() OVER (ORDER BY {order}) AS n
        FROM page i {PAGE_LOCATION_JOINS}",
        columns = page_item_columns()), &format!("({limit}-1)")));
    let (json, more, private) = sqlx::query_as_with(AssertSqlSafe(sql), args.finish()?)
        .fetch_one(pool)
        .await?;
    Ok(RawPage {
        json,
        more,
        private,
    })
}

pub(crate) async fn item_view(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Option<Uuid>,
    sku: Option<&str>,
) -> Result<Value, Failure> {
    let sql = format!("SELECT {columns} FROM items i {ITEM_JOINS}
        WHERE i.active AND rust_policy_visible(i.access_policy_id,$1,false)
          AND ($2::uuid IS NOT NULL AND i.id=$2 OR $3::text IS NOT NULL AND lower(i.sku)=lower($3))", columns = item_columns());
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .bind(sku)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

pub(crate) async fn item_views(
    ctx: &Ctx,
    connection: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "WITH page AS MATERIALIZED (
           SELECT i.*, requested.ordinal FROM unnest($2::uuid[]) WITH ORDINALITY AS requested(id,ordinal)
           JOIN items i ON i.id=requested.id
           WHERE i.active AND rust_policy_visible(i.access_policy_id,$1,false)
         ) {location_ctes}
         SELECT {columns} FROM page i {PAGE_LOCATION_JOINS} ORDER BY i.ordinal",
        location_ctes = page_location_ctes(),
        columns = page_item_columns(),
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ids)
        .fetch_all(connection)
        .await?)
}

pub(crate) async fn item(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    item_view(ctx, &mut *pool.acquire().await?, Some(id), None).await
}

pub(crate) async fn item_by_sku(ctx: &Ctx, pool: &PgPool, sku: String) -> Result<Value, Failure> {
    item_view(ctx, &mut *pool.acquire().await?, None, Some(&sku)).await
}

pub(crate) async fn import_reference(
    ctx: &Ctx,
    pool: &PgPool,
    reference: &str,
) -> Result<Option<Uuid>, Failure> {
    let matches: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT i.id, (i.id=$2 OR lower(btrim(i.sku))=$3) IS TRUE AS exact
         FROM items i WHERE i.active AND rust_policy_visible(i.access_policy_id,$1,false)
           AND (i.id=$2 OR lower(btrim(i.sku))=$3 OR lower(btrim(i.name))=$3)
         ORDER BY exact DESC,i.id LIMIT 2",
    )
    .bind(ctx.actor_id())
    .bind(reference.parse::<Uuid>().ok())
    .bind(reference)
    .fetch_all(pool)
    .await?;
    Ok(match matches.as_slice() {
        [(id, _)] | [(id, true), (_, false)] => Some(*id),
        _ => None,
    })
}

pub(crate) async fn item_policy(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Uuid>, Failure> {
    sqlx::query_scalar("SELECT access_policy_id FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false)")
        .bind(id).bind(ctx.actor_id()).fetch_optional(connection).await?.ok_or(Failure::NotFound)
}

pub(crate) async fn categories(ctx: &Ctx, pool: &PgPool) -> Result<Vec<String>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT category FROM items WHERE active AND rust_policy_visible(access_policy_id,$1,false)
        GROUP BY category ORDER BY lower(category),category",
    )
    .bind(ctx.actor_id())
    .fetch_all(pool)
    .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NameQuery {
    storage_location: Option<Uuid>,
}

pub(crate) async fn names(
    ctx: &Ctx,
    pool: &PgPool,
    query: NameQuery,
) -> Result<Vec<String>, Failure> {
    Ok(sqlx::query_scalar("SELECT i.name FROM items i
        WHERE i.active AND i.storage_location_id IS NOT DISTINCT FROM $2 AND rust_policy_visible(i.access_policy_id,$1,false)
          AND NOT EXISTS (SELECT 1 FROM storage_locations l WHERE l.id=$2 AND NOT rust_policy_visible(l.access_policy_id,$1,false))
        ORDER BY lower(i.name),i.id").bind(ctx.actor_id()).bind(query.storage_location).fetch_all(pool).await?)
}

pub(crate) async fn history(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let private = item_policy(ctx, &mut tx, id).await?.is_some();
    let rows=sqlx::query_scalar("SELECT jsonb_build_object('id',id,'timestamp',(created_at),'total',total_stock,
        'available',available_stock) FROM item_stock_history WHERE item_id=$1 ORDER BY sequence LIMIT $2 OFFSET $3")
        .bind(id).bind(limit).bind(offset).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let mut paged = page.paged(rows);
    paged.private = private;
    Ok(paged)
}

pub(crate) async fn summary(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    let totals: Value=sqlx::query_scalar("WITH visible AS MATERIALIZED (
        SELECT id,access_policy_id,min_stock FROM items WHERE active AND rust_policy_visible(access_policy_id,$1,false)
    ) SELECT jsonb_build_object('items',count(*),'totalUnits',coalesce(sum(s.total_owned),0),
        'lowStockItems',count(*) filter(where i.min_stock>0 and s.available<i.min_stock),
        'transactionsLast7Days',(select count(*) from stock_transactions t join visible d on d.id=t.item_id
            where t.occurred_at >= extract(epoch from now()-interval '7 days')*1000
              and not exists(select 1 from storage_locations l where l.id in (t.source_location_id,t.destination_location_id)
                  and not rust_policy_visible(l.access_policy_id,$1,false))),
        'openDamageReports',(select count(*) from damage_reports d join visible v on v.id=d.item_id
            where d.status not in ('resolved','written_off','returned_to_service')),
        '_private',coalesce(bool_or(i.access_policy_id is not null),false))
      FROM visible i cross join lateral rust_item_stock(i.id) s")
        .bind(ctx.actor_id()).fetch_one(pool).await?;
    Ok(totals)
}

pub(crate) async fn operational_counts(
    ctx: &Ctx,
    pool: &PgPool,
) -> Result<(i64, i64, i64, i64), Failure> {
    Ok(sqlx::query_as(
        "WITH visible_items AS MATERIALIZED (
           SELECT id FROM items WHERE active AND rust_policy_visible(access_policy_id,$1,false)
         )
         SELECT (SELECT count(*) FROM visible_items),
           (SELECT count(*) FROM asset_instances a JOIN visible_items i ON i.id=a.item_id WHERE a.active),
           (SELECT count(*) FROM storage_locations l WHERE l.active AND rust_policy_visible(l.access_policy_id,$1,false)),
           (SELECT count(*) FROM event_occurrences e WHERE lower(e.status)<>'cancelled'
              AND e.start_date>=((now() AT TIME ZONE $2)::date - DATE '1970-01-01')::bigint*86400000)",
    )
    .bind(ctx.actor_id())
    .bind(crate::platform::api::business_timezone())
    .fetch_one(pool)
    .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemInput {
    sku: Option<String>,
    name: String,
    category: String,
    description: Option<String>,
    subcategory: Option<String>,
    supplier: Option<String>,
    purchase_url: Option<String>,
    event_types: Option<Vec<String>>,
    amount: Option<i32>,
    min_stock: Option<i32>,
    value: Option<f64>,
    storage_location: Option<Uuid>,
    return_location: Option<Uuid>,
    position_details: Option<String>,
    hint: Option<String>,
    container_size: Option<i32>,
    current_operating_hours: Option<f64>,
    tracking_mode: Option<String>,
    inventory_role: Option<String>,
    fuel_consumption_liters_per100_km: Option<f64>,
    battery_replacement_due: Option<crate::operations::kernel::CalendarDate>,
    best_before_date: Option<crate::operations::kernel::CalendarDate>,
    private_resource: Option<bool>,
    public_use: Option<bool>,
    tracks_runtime: Option<bool>,
    asset_code_prefix: Option<String>,
    asset_start_number: Option<i32>,
    unit: Option<String>,
    quantity_decimals: Option<i32>,
    unit_capacity: Option<f64>,
    images: Option<Vec<String>>,
    #[serde(default)]
    maintenance_schedules: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItem {
    id: Option<Uuid>,
    item: ItemInput,
    #[serde(default)]
    asset_codes: Vec<String>,
}
#[derive(Deserialize)]
pub(crate) struct Batch {
    items: Vec<BatchItem>,
}

pub(crate) async fn create_item(
    ctx: &Ctx,
    pool: &PgPool,
    input: ItemInput,
) -> Result<Value, Failure> {
    let images = prepare_images(ctx, pool, input.images.as_deref()).await?;
    let mut tx = pool.begin().await?;
    let id = save_item(ctx, &mut tx, None, input, &[], images).await?;
    let result = item_view(ctx, &mut tx, Some(id), None).await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn update_item(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ItemInput,
) -> Result<Value, Failure> {
    let images = prepare_images(ctx, pool, input.images.as_deref()).await?;
    let mut tx = pool.begin().await?;
    save_item(ctx, &mut tx, Some(id), input, &[], images).await?;
    let result = item_view(ctx, &mut tx, Some(id), None).await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn save_items(ctx: &Ctx, pool: &PgPool, batch: Batch) -> Result<Value, Failure> {
    save_items_command(ctx, pool, batch, None).await
}

pub(crate) async fn save_items_command(
    ctx: &Ctx,
    pool: &PgPool,
    batch: Batch,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    if !(1..=100).contains(&batch.items.len()) {
        return Err(Failure::Invalid(
            "An item batch must contain 1 to 100 items".into(),
        ));
    }
    let mut prepared = Vec::with_capacity(batch.items.len());
    for row in &batch.items {
        // Retain row errors in order and consult a committed CSV result first.
        prepared.push(prepare_images(ctx, pool, row.item.images.as_deref()).await);
    }
    let mut tx = pool.begin().await?;
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
        if let Some(result) = commands::result(ctx, &mut tx, key, "csv.items", &Value::Null).await?
        {
            return Ok(result);
        }
    }
    let mut results = Vec::with_capacity(batch.items.len());
    for (index, (row, images)) in batch.items.into_iter().zip(prepared).enumerate() {
        let result = async {
            let id = save_item(ctx, &mut tx, row.id, row.item, &row.asset_codes, images?).await?;
            item_view(ctx, &mut tx, Some(id), None).await
        }
        .await
        .map_err(|error| Failure::Batch {
            index,
            cause: Box::new(error),
        })?;
        results.push(result);
    }
    let result = Value::Array(results);
    if let Some(key) = command {
        let now = timestamp(&mut tx).await?;
        commands::record(ctx, &mut tx, key, "csv.items", Value::Null, &result, now).await?;
    }
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn lock_item_edit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Uuid>, Failure> {
    let (policy, can_edit): (Option<Uuid>,bool)=sqlx::query_as("SELECT access_policy_id,rust_policy_visible(access_policy_id,$2,true)
        FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE")
        .bind(id).bind(ctx.actor_id()).fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)?;
    if !can_edit {
        return Err(Failure::Forbidden("You cannot edit this item"));
    }
    Ok(policy)
}

fn optional_text(
    value: Option<String>,
    max: usize,
    field: &str,
) -> Result<Option<String>, Failure> {
    value
        .filter(|s| !s.trim().is_empty())
        .map(|s| validated_text(&s, max, field))
        .transpose()
}

async fn save_item(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
    mut input: ItemInput,
    asset_codes: &[String],
    images: Option<Vec<crate::operations::media::Attachment>>,
) -> Result<Uuid, Failure> {
    let actor = ctx.actor.clone();
    sharing::lock_changes(tx).await?;
    let now = timestamp(tx).await?;
    // Single-spaced, so duplicate checks compare the same form the client does.
    let name = validated_text(
        &input.name.split_whitespace().collect::<Vec<_>>().join(" "),
        255,
        "Item name",
    )?;
    let category = validated_text(&input.category, 255, "Category")?;
    let amount = input.amount.unwrap_or(0);
    let value = input.value.map(|v| (v * 100.0).round());
    if amount < 0
        || input.min_stock.is_some_and(|n| n < 0)
        || value.is_some_and(|v| !(0.0..=f64::from(i32::MAX)).contains(&v))
        || input
            .container_size
            .is_some_and(|s| !(1..=999_999_999).contains(&s))
        || input.current_operating_hours.is_some_and(|n| n < 0.0)
        || input
            .fuel_consumption_liters_per100_km
            .is_some_and(|n| n < 0.0)
        || input
            .unit_capacity
            .is_some_and(|n| !(0.001..1_000_000_000.0).contains(&n))
        || asset_codes.len() > 1000
    {
        return Err(Failure::Invalid(
            "Invalid item quantity or measurement".into(),
        ));
    }
    let existing = if let Some(id) = id {
        let policy = lock_item_edit(ctx, tx, id).await?;
        let (sku,tracking,decimals,home,returns): (String,String,i32,Option<Uuid>,Option<Uuid>)=sqlx::query_as(
            "SELECT sku,tracking_mode,quantity_decimals,storage_location_id,return_location_id FROM items WHERE id=$1")
            .bind(id).fetch_one(&mut **tx).await?;
        Some((policy, sku, tracking, decimals, home, returns))
    } else {
        None
    };
    let tracking = input
        .tracking_mode
        .as_deref()
        .or(existing.as_ref().map(|row| row.2.as_str()))
        .unwrap_or("bulk");
    let decimals = input
        .quantity_decimals
        .or(existing.as_ref().map(|row| row.3))
        .unwrap_or(0);
    let inventory_role = input.inventory_role.as_deref().unwrap_or("returnable");
    if !matches!(tracking, "bulk" | "serialized" | "lot_tracked")
        || !matches!(decimals, 0 | 2)
        || !matches!(inventory_role, "returnable" | "consumable")
        || decimals == 2
            && (tracking != "bulk"
                || inventory_role != "consumable"
                || input.unit_capacity.is_none()
                || input.unit.as_deref().is_none_or(|s| s.trim().is_empty()))
    {
        return Err(Failure::Invalid(
            "Fixed-point stock requires a bulk consumable, a unit and a capacity".into(),
        ));
    }
    if tracking == "lot_tracked" && amount > 0 && input.storage_location.is_none() {
        return Err(Failure::Invalid(
            "Opening lot stock needs a storage location".into(),
        ));
    }
    if tracking != "serialized" && !asset_codes.is_empty() {
        return Err(Failure::Invalid(
            "Asset codes require serialized tracking".into(),
        ));
    }
    if !input.maintenance_schedules.is_empty() {
        return Err(Failure::Invalid(
            "Save item-wide inspection schedules through maintenance".into(),
        ));
    }
    let id_new = id.unwrap_or_else(Uuid::new_v4);
    let sku = optional_text(input.sku.take(), 255, "SKU")?
        .map(|sku| sku.to_uppercase())
        .or(existing.as_ref().map(|r| r.1.clone()))
        .unwrap_or_else(|| format!("INV-{}", id_new.simple()));
    let private =
        if let Some((policy, _, previous_tracking, previous_decimals, home, returns)) = &existing {
            if input
                .private_resource
                .is_some_and(|private| private != policy.is_some())
                || tracking != previous_tracking
                || decimals != *previous_decimals
                || amount != 0
            {
                return Err(Failure::Invalid(
                    "Ownership, tracking and opening balance are set at creation".into(),
                ));
            }
            input.storage_location = keep_hidden(ctx, tx, input.storage_location, *home).await?;
            input.return_location = keep_hidden(ctx, tx, input.return_location, *returns).await?;
            input.return_location = input.return_location.or(input.storage_location);
            policy.is_some()
        } else {
            input.return_location = input.return_location.or(input.storage_location);
            input
                .private_resource
                .unwrap_or(actor.account.role < Role::WarehouseCrew)
                || location_is_private(ctx, tx, input.storage_location).await?
        };
    for location in [input.storage_location, input.return_location]
        .into_iter()
        .flatten()
    {
        require_stock_location(tx, location).await?;
    }
    for (requested, existing) in [
        (
            input.storage_location,
            existing.as_ref().and_then(|row| row.4),
        ),
        (
            input.return_location,
            existing.as_ref().and_then(|row| row.5),
        ),
    ] {
        if let Some(location) = requested.filter(|_| id.is_none() || requested != existing) {
            locations::lock_for_catalog(ctx, tx, location, private).await?;
        }
    }
    let policy = match existing.as_ref() {
        Some(row) => row.0,
        None => sharing::creation_policy(ctx, tx, private, input.storage_location, now).await?,
    };

    let description = optional_text(input.description, 16000, "Description")?;
    let subcategory = optional_text(input.subcategory, 255, "Subcategory")?;
    let supplier = optional_text(input.supplier, 255, "Supplier")?;
    let url = optional_text(input.purchase_url, 2048, "Purchase URL")?;
    let hint = optional_text(input.hint, 255, "Hint")?;
    let position = optional_text(input.position_details, 255, "Position details")?;
    let unit = optional_text(input.unit, 32, "Unit")?;
    let event_types = input.event_types.unwrap_or_default();
    if event_types.len() > 100
        || event_types
            .iter()
            .any(|tag| tag.len() > 255 || tag.trim().is_empty() || tag.contains('\0'))
    {
        return Err(Failure::Invalid("Invalid event types".into()));
    }
    let metadata = json!({"description":description,"subcategory":subcategory,"supplier":supplier,"url":url,"hint":hint,
        "position":position,"unit":unit,"tags":event_types,"min":input.min_stock,"cents":value.map(|v|v as i32),
        "container":input.container_size,"hours":input.current_operating_hours,"runtime":input.tracks_runtime,
        "fuel":input.fuel_consumption_liters_per100_km,"battery":input.battery_replacement_due.map(|date| date.0),
        "bestBefore":input.best_before_date.map(|date| date.0),"capacity":input.unit_capacity});
    let result=sqlx::query("INSERT INTO items (id,sku,name,category,access_policy_id,ownership_type,owner_name,
        responsible_person_id,storage_location_id,return_location_id,created_at,updated_at,active,tracking_mode,quantity_decimals,
        inventory_role,description,subcategory,supplier,purchase_url,hint,position_details,unit,event_tags,min_stock,
        unit_value_cents,container_size,current_operating_hours,tracks_runtime,fuel_consumption_l_100km,
        battery_replacement_due,best_before_date,unit_capacity,out_of_service)
        VALUES ($1,$2,$3,$4,$5,case when $5::uuid is null then 'organization' else 'private_owner' end,$6,
          $14,$7,$8,$9,$9,true,$10,$11,$12,$13->>'description',$13->>'subcategory',$13->>'supplier',$13->>'url',
          $13->>'hint',$13->>'position',$13->>'unit',$13->'tags',coalesce(($13->>'min')::int,0),
          coalesce(($13->>'cents')::int,0),($13->>'container')::numeric,0,
          coalesce(($13->>'runtime')::bool,false),($13->>'fuel')::numeric,($13->>'battery')::bigint,
          ($13->>'bestBefore')::bigint,($13->>'capacity')::numeric,false)
        ON CONFLICT (id) DO UPDATE SET sku=excluded.sku,name=excluded.name,category=excluded.category,
          storage_location_id=excluded.storage_location_id,return_location_id=excluded.return_location_id,updated_at=excluded.updated_at,
          inventory_role=excluded.inventory_role,description=excluded.description,subcategory=excluded.subcategory,
          supplier=excluded.supplier,purchase_url=excluded.purchase_url,hint=excluded.hint,position_details=excluded.position_details,
          unit=excluded.unit,event_tags=excluded.event_tags,min_stock=excluded.min_stock,unit_value_cents=excluded.unit_value_cents,
          container_size=excluded.container_size,tracks_runtime=excluded.tracks_runtime,
          fuel_consumption_l_100km=excluded.fuel_consumption_l_100km,battery_replacement_due=excluded.battery_replacement_due,
          best_before_date=excluded.best_before_date,unit_capacity=excluded.unit_capacity")
        .bind(id_new).bind(&sku).bind(name).bind(category).bind(policy).bind(policy.map(|_|&actor.account.name))
        .bind(input.storage_location).bind(input.return_location).bind(now).bind(tracking).bind(decimals).bind(inventory_role)
        .bind(metadata).bind(actor.account.id).execute(&mut **tx).await;
    if let Err(error) = result {
        return Err(unique(error, "SKU already exists"));
    }
    // The item meter moves only through the runtime log: a reading on the item form is a correction.
    if let Some(hours) = input.current_operating_hours {
        let note = if existing.is_some() {
            "Meter reading corrected"
        } else {
            "Opening meter reading"
        };
        book_meter_reading(ctx, tx, id_new, hours, note, now).await?;
    }
    if let Some(policy) = policy {
        if existing
            .as_ref()
            .is_some_and(|row| row.4 != input.storage_location)
        {
            sharing::inherit_location(tx, policy, input.storage_location, now).await?;
        }
        if let Some(public_use) = input.public_use {
            sharing::set_public_use(ctx, tx, id_new, policy, public_use, now).await?;
        }
    } else if input.public_use == Some(true) {
        return Err(Failure::Invalid(
            "Organization inventory is already public".into(),
        ));
    }
    if let Some(images) = images {
        save_images(ctx, tx, id_new, images, now).await?;
    }
    let mut opening = 0;
    if tracking == "serialized" {
        let mut codes: Vec<String> = asset_codes
            .iter()
            .map(|code| code.trim().to_uppercase())
            .collect();
        if codes.is_empty() && amount > 0 {
            if amount > 1000 {
                return Err(Failure::Invalid(
                    "Create at most 1000 units per item".into(),
                ));
            }
            let prefix = optional_text(input.asset_code_prefix, 200, "Asset code prefix")?
                .map(|prefix| prefix.to_uppercase())
                .unwrap_or_else(|| format!("{sku}-"));
            let start = input.asset_start_number.unwrap_or(1);
            if start < 1 || start.checked_add(amount).is_none() {
                return Err(Failure::Invalid("Invalid asset numbering".into()));
            }
            codes.extend((start..start + amount).map(|number| format!("{prefix}{number:03}")));
        }
        for code in codes {
            let code = validated_text(&code, 255, "Asset code")?;
            crate::operations::catalog::assets::register_unit(
                tx,
                id_new,
                &code,
                input.storage_location,
                now,
            )
            .await?;
            opening += 1;
        }
    } else {
        opening = amount;
    }
    if opening > 0 {
        let mut lot = None;
        let allocations = match input.storage_location.filter(|_| tracking != "serialized") {
            Some(location) if tracking == "lot_tracked" => {
                let first = crate::operations::stock::lots::opening_lot(
                    tx,
                    id_new,
                    &sku,
                    input.best_before_date.map(|date| date.0),
                    now,
                )
                .await?;
                lot = Some(first);
                let position =
                    ledger::apply_position(tx, id_new, location, lot, opening, now).await?;
                json!({ (position.to_string()): opening })
            }
            Some(location) => ledger::adjust_on_hand(tx, id_new, location, opening, now).await?,
            None => json!({}),
        };
        ledger::record(
            tx,
            &Movement {
                reason: Some("Initial stock"),
                notes: Some("Initial stock on item creation"),
                idempotency_key: Some(Uuid::new_v4()),
                lot,
                availability_before: Some(0),
                availability_after: Some(opening),
                destination: input.storage_location,
                position_quantities: Some(allocations),
                ..Movement::new(id_new, "added", opening, ctx.actor_id(), now)
            },
        )
        .await?;
    }
    crate::operations::maintenance::schedules::reconcile_defaults(tx, id_new, now).await?;
    catalog_changed(
        ctx,
        tx,
        "items",
        id_new,
        if id.is_some() { "updated" } else { "created" },
        now,
    )
    .await?;
    Ok(id_new)
}

async fn prepare_images(
    ctx: &Ctx,
    pool: &PgPool,
    images: Option<&[String]>,
) -> Result<Option<Vec<crate::operations::media::Attachment>>, Failure> {
    let Some(images) = images else {
        return Ok(None);
    };
    if images.len() > 8 {
        return Err(Failure::Invalid("An item can have at most 8 images".into()));
    }
    let mut prepared = Vec::new();
    for key in images
        .iter()
        .map(|key| key.trim())
        .filter(|key| !key.is_empty())
    {
        prepared.push(crate::operations::media::prepare_attachment(ctx, pool, key, "items").await?);
    }
    Ok(Some(prepared))
}

async fn save_images(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    images: Vec<crate::operations::media::Attachment>,
    now: i64,
) -> Result<(), Failure> {
    let old: Vec<String> =
        sqlx::query_scalar("SELECT object_key FROM item_images WHERE item_id=$1")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    sqlx::query("DELETE FROM item_images WHERE item_id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    // Staged uploads move under the item; kept images stay; removed ones are deleted after commit.
    let mut attached: Vec<String> = Vec::new();
    for attachment in &images {
        let key =
            crate::operations::media::attach_to_record(ctx, tx, attachment, "items", id).await?;
        if !attached.contains(&key) {
            attached.push(key);
        }
    }
    for key in old.iter().filter(|key| !attached.contains(key)) {
        crate::operations::media::discard(tx, key).await?;
    }
    let images = attached;
    sqlx::query("INSERT INTO item_images (id,item_id,object_key,display_order,created_at)
        SELECT gen_random_uuid(),$1,key,(seq-1)::int,$3 FROM unnest($2::text[]) WITH ORDINALITY AS x(key,seq)")
        .bind(id).bind(images).bind(now).execute(&mut **tx).await?;
    Ok(())
}

async fn location_is_private(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
) -> Result<bool, Failure> {
    let Some(id) = id else { return Ok(false) };
    sqlx::query_scalar(
        "SELECT access_policy_id IS NOT NULL FROM storage_locations
        WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false)",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)
}

async fn keep_hidden(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    requested: Option<Uuid>,
    previous: Option<Uuid>,
) -> Result<Option<Uuid>, Failure> {
    if requested.is_none()
        && let Some(id) = previous
    {
        let visible:bool=sqlx::query_scalar("SELECT rust_policy_visible(access_policy_id,$2,false) FROM storage_locations WHERE id=$1")
            .bind(id).bind(ctx.actor_id()).fetch_one(&mut **tx).await?;
        if !visible {
            return Ok(previous);
        }
    }
    Ok(requested)
}

fn unique(error: sqlx::Error, message: &'static str) -> Failure {
    if error
        .as_database_error()
        .is_some_and(|e| e.is_unique_violation())
    {
        Failure::Conflict(message)
    } else {
        error.into()
    }
}

pub(crate) async fn retire_item(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    lock_item_edit(ctx, &mut tx, id).await?;
    crate::operations::stock::levels::retire_in(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

/// Top-level locations (sites) only group sections; stock lives in sections and storage places.
pub(crate) async fn require_stock_location(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    let (name, top_level): (String, bool) =
        sqlx::query_as("SELECT name,parent_location_id IS NULL FROM storage_locations WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?;
    if top_level {
        return Err(Failure::Invalid(format!(
            "Location {name} holds no stock; choose a section or storage place"
        )));
    }
    Ok(())
}

/// Books `reading` (rounded to hundredths) as a correction entry when it differs from the item meter.
async fn book_meter_reading(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    reading: f64,
    note: &str,
    now: i64,
) -> Result<(), Failure> {
    let current: f64 = sqlx::query_scalar(
        "SELECT coalesce(current_operating_hours,0)::float8 FROM items WHERE id=$1",
    )
    .bind(item)
    .fetch_one(&mut **tx)
    .await?;
    let next = (reading * 100.0).round() / 100.0;
    if (next - current).abs() < 0.005 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE items SET current_operating_hours=$2::float8::numeric,updated_at=$3 WHERE id=$1",
    )
    .bind(item)
    .bind(next)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO runtime_entries (id,item_id,recorded_by_id,hours,reading_after,source,recorded_at,notes,created_at,updated_at)
         VALUES (gen_random_uuid(),$1,$2,($3::float8-$4::float8)::numeric,$3::float8::numeric,'correction',$5,$6,$5,$5)",
    )
    .bind(item)
    .bind(ctx.actor_id())
    .bind(next)
    .bind(current)
    .bind(now)
    .bind(note)
    .execute(&mut **tx)
    .await?;
    crate::operations::kernel::runtime_recorded(
        ctx,
        tx,
        item,
        None,
        next - current,
        "correction",
        now,
    )
    .await?;
    Ok(())
}
