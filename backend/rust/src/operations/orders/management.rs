use std::collections::{BTreeMap, HashMap, HashSet};

use crate::operations::contracts::{ItemQuantity, OrderDraftUpdate, OrderInput, OrderKind, Role};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use uuid::Uuid;

pub(crate) use super::reconciliation::Reconciliation;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::Page, kernel::like_pattern, orders::fulfilment};

pub(crate) fn kind(value: &str) -> Result<OrderKind, Failure> {
    match value {
        "faction" => Ok(OrderKind::Faction),
        "general" => Ok(OrderKind::General),
        _ => Err(Failure::NotFound),
    }
}
fn kind_name(kind: OrderKind) -> &'static str {
    match kind {
        OrderKind::Faction => "faction",
        OrderKind::General => "general",
    }
}

const SCOPE:&str="($2 OR o.kind='faction') AND NOT EXISTS(
    SELECT 1 FROM order_lines l JOIN items i ON i.id=l.item_id
    WHERE l.order_id=o.id AND l.requested_quantity>0 AND NOT rust_policy_visible(i.access_policy_id,$1,false))";

const VIEW:&str="jsonb_build_object(
    'id',o.id,'kind',o.kind,'created',(o.created_at),'updated',(o.updated_at),
    'name',o.name,'purpose',o.purpose,'orderCode',o.order_code,'status',o.status,
    'eventType',e.event_type,'eventOccurrenceId',e.id,'eventDate',(e.start_date),
    'requestedPickupDate',(o.requested_pickup_date),'faction',f.name,'factionId',f.id,
    'factionKey',f.event_type||':'||f.slug,'pickupLocation',case when visible.location then pickup.id end,
    'pickupLatitude',case when visible.location then o.pickup_latitude end,
    'pickupLongitude',case when visible.location then o.pickup_longitude end,'collectorName',o.collector_name,'notes',o.notes,
    'createdBy',o.created_by,'preparedBy',o.prepared_by,'readyBy',o.ready_by,'pickedUpBy',o.picked_up_by,'returnedBy',o.returned_by,
    'itemIds',facts.items,'itemNames',facts.names,'requestedQuantities',facts.requested,'preparedQuantities',facts.prepared,
    'allocatedQuantities',facts.allocated,'reservedQuantities',facts.reserved,'handedOverQuantities',facts.handover,
    'returnedQuantities',facts.returned,'consumedQuantities',facts.consumed,'missingQuantities',facts.missing,
    'damagedQuantities',facts.damaged,'writtenOffQuantities',facts.written_off,'lines',facts.lines,
    'assemblyIds',coalesce(kit.ids,'[]'),'requestedAssemblyQuantities',coalesce(kit.requested,'{}'),'preparedAssemblyQuantities',coalesce(kit.prepared,'{}'),
    'itemRequests',requests.rows,'assetAssignments',assets.assigned,'reconciledAssets',assets.reconciled,'sourceAllocations',allocations.by_item,
    '_private',facts.private or coalesce(pickup.access_policy_id is not null,false) or allocations.private)";

const FROM:&str="LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id LEFT JOIN factions f ON f.id=o.faction_id
    LEFT JOIN storage_locations pickup ON pickup.id=o.pickup_location_id
    CROSS JOIN LATERAL (SELECT pickup.id IS NULL OR rust_policy_visible(pickup.access_policy_id,$1,false) AS location) visible
    CROSS JOIN LATERAL (
        SELECT coalesce(jsonb_agg(items.item_id order by items.first_line) filter(where items.requested IS NOT NULL),'[]') items,
           coalesce(jsonb_object_agg(items.item_id,items.name),'{}') names,
           coalesce(jsonb_object_agg(items.item_id,items.requested) filter(where items.requested IS NOT NULL),'{}') requested,
           coalesce(jsonb_object_agg(items.item_id,items.prepared) filter(where items.prepared IS NOT NULL),'{}') prepared,
           coalesce(jsonb_object_agg(items.item_id,items.allocated),'{}') allocated,
           coalesce(jsonb_object_agg(items.item_id,items.reserved),'{}') reserved,
           coalesce(jsonb_object_agg(items.item_id,items.handover),'{}') handover,
           coalesce(jsonb_object_agg(items.item_id,items.returned),'{}') returned,
           coalesce(jsonb_object_agg(items.item_id,items.consumed),'{}') consumed,
           coalesce(jsonb_object_agg(items.item_id,items.missing),'{}') missing,
           coalesce(jsonb_object_agg(items.item_id,items.damaged),'{}') damaged,
           coalesce(jsonb_object_agg(items.item_id,items.written_off),'{}') written_off,
           coalesce(bool_or(items.private),false) private,
           ";

// The faction detail includes individual lines; aggregate quantities are shared by all views.
const LINES: &str = "(select coalesce(jsonb_agg(jsonb_build_object('id',l.id,'itemId',l.item_id,'itemName',i.name,'sourceAssemblyId',l.source_assembly_id,
              'sourceAssemblyName',(SELECT name FROM assemblies WHERE id=l.source_assembly_id),
              'requestedQuantity',l.requested_quantity,'allocatedQuantity',l.allocated_quantity,'reservedQuantity',l.reserved_quantity,
              'preparedQuantity',l.prepared_quantity,'handedOverQuantity',l.handed_over_quantity,'returnedQuantity',l.returned_quantity,
              'consumedQuantity',l.consumed_quantity,'missingQuantity',l.missing_quantity,'damagedQuantity',l.damaged_quantity,
              'writtenOffQuantity',l.written_off_quantity) order by l.line_number,l.id),'[]')
             from order_lines l join items i on i.id=l.item_id where l.order_id=o.id and l.requested_quantity>0)";
const FROM_FACTS: &str = " lines
        FROM (
            select l.item_id,i.name,i.access_policy_id is not null private,min(l.line_number) first_line,
              sum(l.requested_quantity) filter(where l.source_assembly_id IS NULL) requested,
              sum(l.prepared_quantity) filter(where l.source_assembly_id IS NULL) prepared,sum(l.allocated_quantity) allocated,
              sum(l.reserved_quantity) reserved,sum(l.handed_over_quantity) handover,sum(l.returned_quantity) returned,
              sum(l.consumed_quantity) consumed,sum(l.missing_quantity) missing,sum(l.damaged_quantity) damaged,
              sum(l.written_off_quantity) written_off
            from order_lines l join items i on i.id=l.item_id where l.order_id=o.id and l.requested_quantity>0
            group by l.item_id,i.name,i.access_policy_id
        ) items
    ) facts
    CROSS JOIN LATERAL (
        SELECT jsonb_agg(id ORDER BY first_line,id) ids,jsonb_object_agg(id,requested) requested,
           jsonb_object_agg(id,prepared) prepared
        FROM (
          SELECT a.id,min(l.line_number) first_line,min(l.requested_quantity/coalesce(c.quantity,1)) requested,
                 min(l.prepared_quantity/coalesce(c.quantity,1)) prepared
          FROM order_lines l JOIN assemblies a ON a.id=l.source_assembly_id
          LEFT JOIN assembly_items c ON c.assembly_id=a.id AND c.item_id=l.item_id
          WHERE l.order_id=o.id AND l.requested_quantity>0 AND rust_policy_visible(a.access_policy_id,$1,false)
          GROUP BY a.id
        ) counts
    ) kit
    CROSS JOIN LATERAL (
        select coalesce(jsonb_agg(jsonb_build_object('id',r.id,'name',r.name,'quantity',r.quantity,
            'receivedQuantity',r.received_quantity,'note',r.note,'link',r.link,
            'itemId',i.id,'itemName',i.name,'purchaseOrderId',r.purchase_order_id,'purchaseOrderNumber',p.order_number,
            'purchaseOrderStatus',p.status,'declineReason',r.decline_reason,'resolvedBy',resolver.name,
            'declinedAt',(r.declined_at),'status',case when r.declined_at is not null then 'declined'
              when r.received_quantity>=r.quantity then 'received' when r.purchase_order_id is not null then 'ordered'
              when r.item_id is not null then 'item_created' else 'open' end)
            order by r.line_number,r.id),'[]') rows
        from order_item_requests r left join items i on i.id=r.item_id and rust_policy_visible(i.access_policy_id,$1,false)
        left join purchase_orders p on p.id=r.purchase_order_id
        left join app_users resolver on resolver.id=r.resolved_by
        where r.order_id=o.id and (r.item_id is null or i.id is not null)
    ) requests";

const ASSETS: &str = "CROSS JOIN LATERAL (
        select coalesce(jsonb_object_agg(item_id,codes),'{}') assigned,
            coalesce(jsonb_object_agg(item_id,settled) filter(where settled is not null),'{}') reconciled
        from (select l.item_id,jsonb_agg(
                CASE WHEN o.kind='faction' THEN {asset_view} ELSE to_jsonb(a.id) END ORDER BY a.asset_code,a.id
            ) codes,
            jsonb_agg(a.id order by a.asset_code,a.id) filter(where x.reconciled) settled
            from order_line_asset_assignments x join order_lines l on l.id=x.order_line_id
            join asset_instances a on a.id=x.asset_instance_id
            where l.order_id=o.id and not exists (select 1 from storage_locations l2 where l2.id=a.current_location_id
                and not rust_policy_visible(l2.access_policy_id,$1,false)) group by l.item_id) units
    ) assets";

const ALLOCATIONS: &str = "CROSS JOIN LATERAL (
        select coalesce(jsonb_object_agg(item_id,locations),'{}') by_item,coalesce(bool_or(private),false) private
        from (select item_id,jsonb_object_agg(position_id,quantity) locations,bool_or(private) private from (
            select r.item_id,r.position_id,sum(case when r.status='converted_to_custody' then r.reserved_quantity else r.reserved_quantity-r.released_quantity end) quantity,
                l.access_policy_id is not null private from stock_reservations r
            join storage_locations l on l.id=r.location_id where r.order_id=o.id
              and r.status in ('active','partially_released','converted_to_custody') and r.position_id is not null and rust_policy_visible(l.access_policy_id,$1,false)
            group by r.item_id,r.position_id,l.access_policy_id
        ) portions group by item_id) by_item
    ) allocations";

const EMPTY_ASSETS: &str =
    "CROSS JOIN LATERAL (SELECT NULL::jsonb AS assigned,'{}'::jsonb AS reconciled) assets";
const ALLOCATION_PRIVACY: &str = "CROSS JOIN LATERAL (
    SELECT NULL::jsonb AS by_item, EXISTS (
        SELECT 1 FROM stock_reservations r JOIN storage_locations l ON l.id=r.location_id
        WHERE r.order_id=o.id AND r.status IN ('active','partially_released','converted_to_custody')
          AND r.position_id IS NOT NULL AND l.access_policy_id IS NOT NULL
          AND rust_policy_visible(l.access_policy_id,$1,false)
    ) AS private
) allocations";

fn order_from(lines: bool, allocations: bool) -> String {
    let lines = if lines { LINES } else { "NULL::jsonb" };
    let (assets, allocations) = if allocations {
        let asset_view = crate::operations::catalog::item_assets::view_of("x.asset_instance_id");
        (ASSETS.replace("{asset_view}", &asset_view), ALLOCATIONS)
    } else {
        (EMPTY_ASSETS.to_owned(), ALLOCATION_PRIVACY)
    };
    format!("{FROM}{lines}{FROM_FACTS} {assets} {allocations}")
}

const HISTORY:&str=" || jsonb_build_object('history',coalesce((select jsonb_agg(jsonb_build_object(
        'id',h.id::text,'action',h.action,'userId',h.actor_id,'userName',u.name,'timestamp',(h.occurred_at),
        'fromStatus',h.from_status,'toStatus',h.to_status,'note',h.notes,'deltaSnapshot',h.delta_snapshot)
        order by h.id) from order_history h join app_users u on u.id=h.actor_id where h.order_id=o.id),'[]'))";

/// Order listing filters.
pub(crate) struct OrderFilter {
    pub(crate) page: Page,
    pub(crate) search: String,
    pub(crate) status: Vec<String>,
    pub(crate) event_id: Option<Uuid>,
    pub(crate) event_type: Option<String>,
    pub(crate) faction: Option<String>,
    pub(crate) code: Option<String>,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    order_kind: String,
    filter: OrderFilter,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let order_kind = kind(&order_kind)?;
    let actor = ctx.actor.clone();
    let OrderFilter {
        page,
        search,
        status,
        event_id,
        event_type,
        faction,
        code,
    } = filter;
    let invalid = || Failure::Invalid("Invalid order filter".into());
    if search.len() > 255 || status.len() > 10 {
        return Err(invalid());
    }
    let (limit, offset) = page.bounds()?;
    let order_by = match order_kind {
        OrderKind::Faction => "e.start_date DESC,o.order_code,o.id",
        OrderKind::General => "o.created_at DESC,o.id DESC",
    };
    let relations = order_from(false, order_kind == OrderKind::General);
    let sql=format!("WITH page AS MATERIALIZED (SELECT o.* FROM orders o
        LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id LEFT JOIN factions f ON f.id=o.faction_id
        WHERE {SCOPE} AND o.kind=$3 AND (cardinality($4::text[])=0 OR o.status=ANY($4))
          AND ($5::uuid IS NULL OR o.event_occurrence_id=$5) AND ($6::text IS NULL OR upper(e.event_type)=upper($6))
          AND ($7::text IS NULL OR lower(f.name)=lower($7) OR f.slug=lower($7)) AND ($8::text IS NULL OR lower(o.order_code)=lower($8))
          AND ($9='' OR o.name ILIKE '%'||$9||'%' OR o.order_code ILIKE '%'||$9||'%' OR f.name ILIKE '%'||$9||'%' OR o.notes ILIKE '%'||$9||'%' OR o.purpose ILIKE '%'||$9||'%')
        ORDER BY {order_by} LIMIT $10 OFFSET $11)
        SELECT {VIEW} FROM page o {relations} ORDER BY {order_by}");
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let mut rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(actor.account.id)
        .bind(actor.account.role != Role::FactionLeader)
        .bind(kind_name(order_kind))
        .bind(status)
        .bind(event_id)
        .bind(event_type)
        .bind(faction)
        .bind(code)
        .bind(like_pattern(search.trim()))
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    let expansion = OrderExpansion::load(ctx, &mut tx, &rows, false).await?;
    for row in &mut rows {
        project(ctx, &mut tx, row, false, &expansion).await?;
    }
    tx.commit().await?;
    Ok(page.paged(rows))
}

pub(crate) async fn view(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
    kind: Option<OrderKind>,
) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let relations = order_from(kind != Some(OrderKind::General), true);
    let sql = format!(
        "SELECT {VIEW} {HISTORY} FROM orders o {relations}
        WHERE o.id=$3 AND {SCOPE} AND ($4::text IS NULL OR o.kind=$4)
          "
    );
    let mut value = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(actor.account.id)
        .bind(actor.account.role != Role::FactionLeader)
        .bind(id)
        .bind(kind.map(kind_name))
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Failure::NotFound)?;
    let expansion =
        OrderExpansion::load(ctx, connection, std::slice::from_ref(&value), true).await?;
    project(ctx, connection, &mut value, true, &expansion).await?;
    Ok(value)
}

const USER_FIELDS: [&str; 5] = [
    "createdBy",
    "preparedBy",
    "readyBy",
    "pickedUpBy",
    "returnedBy",
];

struct OrderExpansion {
    users: HashMap<Uuid, String>,
    locations: HashMap<Uuid, Value>,
}

impl OrderExpansion {
    async fn load(
        ctx: &Ctx,
        connection: &mut PgConnection,
        rows: &[Value],
        detail: bool,
    ) -> Result<Self, Failure> {
        let mut users = HashSet::new();
        let mut pickups = HashSet::new();
        for row in rows {
            if row["kind"] == "general" {
                users.extend(uuid(&row["createdBy"]));
            } else {
                pickups.extend(uuid(&row["pickupLocation"]));
                if detail {
                    users.extend(USER_FIELDS.iter().filter_map(|field| uuid(&row[*field])));
                }
            }
        }
        let users: Vec<_> = users.into_iter().collect();
        let users = if users.is_empty() {
            HashMap::new()
        } else {
            sqlx::query_as("SELECT id,name FROM app_users WHERE id=ANY($1)")
                .bind(&users)
                .fetch_all(&mut *connection)
                .await?
                .into_iter()
                .collect()
        };
        let pickups: Vec<_> = pickups.into_iter().collect();
        let locations =
            crate::operations::storage::locations::views(ctx, connection, &pickups).await?;
        Ok(Self { users, locations })
    }
}

async fn project(
    ctx: &Ctx,
    connection: &mut PgConnection,
    value: &mut Value,
    detail: bool,
    expansion: &OrderExpansion,
) -> Result<(), Failure> {
    let row = value.as_object_mut().ok_or(Failure::NotFound)?;
    let general = row["kind"] == "general";
    let mut expand = Map::new();
    if general || detail {
        for field in USER_FIELDS {
            if general && field != "createdBy" {
                continue;
            }
            if let Some(id) = uuid(&row[field]) {
                let name = expansion.users.get(&id).ok_or(sqlx::Error::RowNotFound)?;
                expand.insert(field.into(), json!({"id":id,"name":name}));
            }
        }
    }
    if general {
        for field in [
            "orderCode",
            "eventType",
            "eventDate",
            "requestedPickupDate",
            "faction",
            "factionId",
            "factionKey",
            "pickupLocation",
            "pickupLatitude",
            "pickupLongitude",
            "collectorName",
            "notes",
            "preparedBy",
            "readyBy",
            "pickedUpBy",
            "returnedBy",
            "itemIds",
            "allocatedQuantities",
            "reservedQuantities",
            "assemblyIds",
            "requestedAssemblyQuantities",
            "preparedAssemblyQuantities",
            "lines",
        ] {
            row.remove(field);
        }
        for field in [
            "preparedQuantities",
            "handedOverQuantities",
            "returnedQuantities",
            "consumedQuantities",
            "missingQuantities",
            "damagedQuantities",
            "writtenOffQuantities",
        ] {
            if let Some(quantities) = row.get_mut(field).and_then(Value::as_object_mut) {
                quantities.retain(|_, quantity| quantity.as_i64().is_some_and(|n| n > 0));
            }
        }
    } else {
        row.remove("reconciledAssets");
        row.remove("itemNames");
        row.remove("name");
        row.remove("purpose");
        if let Some(id) = uuid(&row["pickupLocation"]) {
            let pickup = expansion.locations.get(&id).ok_or(Failure::NotFound)?;
            expand.insert("pickupLocation".into(), pickup.clone());
        }
        if detail {
            // Every line's item in line order, kit components included.
            let mut seen = HashSet::new();
            let ids: Vec<_> = row["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|line| uuid(&line["itemId"]))
                .filter(|id| seen.insert(*id))
                .collect();
            let items =
                crate::operations::catalog::items::item_views(ctx, connection, &ids).await?;
            expand.insert("itemIds".into(), json!(items));

            let kits: Vec<_> = row["assemblyIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(uuid)
                .collect();
            let kits =
                crate::operations::catalog::assemblies::views(ctx, connection, &kits).await?;
            expand.insert("assemblyIds".into(), json!(kits));
        } else {
            for field in [
                "assetAssignments",
                "createdBy",
                "preparedBy",
                "readyBy",
                "pickedUpBy",
                "returnedBy",
                "lines",
                "sourceAllocations",
            ] {
                row.remove(field);
            }
        }
    }
    if !expand.is_empty() {
        row.insert("expand".into(), Value::Object(expand));
    }
    Ok(())
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

pub(crate) async fn read(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
) -> Result<Value, Failure> {
    let kind = kind(&order_kind)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let result = view(ctx, &mut tx, id, Some(kind)).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Prior {
    event_type: String,
    faction: String,
    before: crate::operations::kernel::CalendarDate,
    exclude_id: Option<Uuid>,
}

/// The caller's latest earlier order for the same event type and faction, if any.
pub(crate) async fn previous(
    ctx: &Ctx,
    pool: &PgPool,
    query: Prior,
) -> Result<Option<Value>, Failure> {
    let sql = format!(
        "SELECT o.id FROM orders o JOIN event_occurrences e ON e.id=o.event_occurrence_id
        JOIN factions f ON f.id=o.faction_id WHERE {SCOPE} AND o.kind='faction' AND upper(e.event_type)=upper($3)
        AND f.name=$4 AND e.start_date<extract(epoch FROM date_trunc('year',to_timestamp($5::bigint/1000.0) AT TIME ZONE 'UTC'))*1000
        AND o.id IS DISTINCT FROM $6 AND o.status<>'cancelled' 
        ORDER BY e.start_date DESC,o.created_at DESC,o.id LIMIT 1"
    );
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let id: Option<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(true)
        .bind(query.event_type)
        .bind(query.faction)
        .bind(query.before.0)
        .bind(query.exclude_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(id) = id else {
        return Ok(None);
    };
    let row = view(ctx, &mut tx, id, Some(OrderKind::Faction)).await?;
    tx.commit().await?;
    Ok(Some(row))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Draft {
    name: Option<String>,
    purpose: Option<String>,
    event_occurrence_id: Option<Uuid>,
    faction_id: Option<Uuid>,
    #[serde(default, deserialize_with = "requested_lines")]
    requested_quantities: Vec<ItemQuantity>,
    #[serde(default)]
    requested_assembly_quantities: BTreeMap<Uuid, i32>,
    item_requests: Option<Vec<crate::operations::orders::item_requests::Draft>>,
    idempotency_key: Option<Uuid>,
    notes: Option<String>,
    collector_name: Option<String>,
    pickup_location: Option<Uuid>,
    pickup_latitude: Option<f64>,
    pickup_longitude: Option<f64>,
    requested_pickup_date: Option<crate::operations::kernel::CalendarDate>,
}

fn requested_lines<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ItemQuantity>, D::Error> {
    struct Lines;
    impl<'de> Visitor<'de> for Lines {
        type Value = Vec<ItemQuantity>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object mapping item IDs to quantities")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut entries: M) -> Result<Self::Value, M::Error> {
            let mut lines = Vec::new();
            while let Some((item_id, quantity)) = entries.next_entry()? {
                lines.push(ItemQuantity { item_id, quantity });
            }
            Ok(lines)
        }
    }
    deserializer.deserialize_map(Lines)
}

impl Draft {
    fn metadata(&mut self) -> fulfilment::OrderMetadata {
        fulfilment::OrderMetadata {
            notes: self.notes.take(),
            collector_name: self.collector_name.take(),
            pickup_location: self.pickup_location,
            pickup_latitude: self.pickup_latitude,
            pickup_longitude: self.pickup_longitude,
            requested_pickup_date: self.requested_pickup_date.map(|date| date.0),
            requested_assemblies: std::mem::take(&mut self.requested_assembly_quantities),
            item_requests: self.item_requests.take(),
        }
    }
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    order_kind: String,
    input: Draft,
) -> Result<Value, Failure> {
    create_draft(ctx, pool, kind(&order_kind)?, input).await
}

pub(crate) async fn create_draft(
    ctx: &Ctx,
    pool: &PgPool,
    kind: OrderKind,
    mut input: Draft,
) -> Result<Value, Failure> {
    ctx.actor.require(Role::FactionLeader)?;
    let metadata = input.metadata();
    let order = fulfilment::create(
        ctx,
        pool,
        OrderInput {
            kind,
            name: input.name,
            purpose: input.purpose,
            event_id: input.event_occurrence_id,
            faction_id: input.faction_id,
            lines: input.requested_quantities,
            idempotency_key: input.idempotency_key.unwrap_or_else(Uuid::new_v4),
        },
        metadata,
    )
    .await?;
    view(ctx, &mut *pool.acquire().await?, order.id, Some(kind)).await
}

pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
    input: Draft,
) -> Result<Value, Failure> {
    update_draft(ctx, pool, (order_kind, id), input, None).await
}

pub(crate) async fn update_draft(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
    mut input: Draft,
    import_command: Option<Uuid>,
) -> Result<Value, Failure> {
    let kind = kind(&order_kind)?;
    let current = fulfilment::get(ctx, pool, id).await?;
    if current.kind != kind {
        return Err(Failure::NotFound);
    }
    if input.event_occurrence_id.is_some() && current.event_id != input.event_occurrence_id
        || input.faction_id.is_some() && current.faction_id != input.faction_id
    {
        return Err(Failure::Invalid(
            "The draft's event and faction are fixed".into(),
        ));
    }
    let metadata = input.metadata();
    fulfilment::update_draft(
        ctx,
        pool,
        id,
        OrderDraftUpdate {
            name: input.name,
            purpose: input.purpose,
            lines: input.requested_quantities,
            expected_revision: current.revision,
            idempotency_key: import_command.unwrap_or_else(Uuid::new_v4),
        },
        metadata,
        import_command.is_some(),
    )
    .await?;
    view(ctx, &mut *pool.acquire().await?, id, Some(kind)).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transition {
    idempotency_key: Option<Uuid>,
    notes: Option<String>,
    collector_name: Option<String>,
    pickup_location: Option<Uuid>,
    pickup_latitude: Option<f64>,
    pickup_longitude: Option<f64>,
}

pub(crate) async fn transition(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id, status): (String, Uuid, String),
    input: Transition,
) -> Result<Value, Failure> {
    change(ctx, pool, id, Some(kind(&order_kind)?), &status, input).await
}

pub(crate) async fn change(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    kind: Option<OrderKind>,
    status: &str,
    input: Transition,
) -> Result<Value, Failure> {
    let metadata = fulfilment::OrderMetadata {
        notes: input.notes,
        collector_name: input.collector_name,
        pickup_location: input.pickup_location,
        pickup_latitude: input.pickup_latitude,
        pickup_longitude: input.pickup_longitude,
        ..Default::default()
    };
    if let Some(kind) = kind
        && fulfilment::get(ctx, pool, id).await?.kind != kind
    {
        return Err(Failure::NotFound);
    }
    fulfilment::transition(
        ctx,
        pool,
        id,
        status,
        input.idempotency_key.unwrap_or_else(Uuid::new_v4),
        metadata,
    )
    .await?;
    view(ctx, &mut *pool.acquire().await?, id, kind).await
}

pub(crate) async fn prepare(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
    input: fulfilment::Preparation,
) -> Result<Value, Failure> {
    let kind = kind(&order_kind)?;
    fulfilment::prepare(ctx, pool, id, kind, input).await?;
    view(ctx, &mut *pool.acquire().await?, id, Some(kind)).await
}

pub(crate) async fn reconcile(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
    input: Reconciliation,
) -> Result<Value, Failure> {
    let kind = kind(&order_kind)?;
    fulfilment::receive(ctx, pool, id, kind, input).await?;
    view(ctx, &mut *pool.acquire().await?, id, Some(kind)).await
}

pub(crate) async fn return_all(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Transition,
) -> Result<Value, Failure> {
    fulfilment::return_all(
        ctx,
        pool,
        id,
        input.idempotency_key.unwrap_or_else(Uuid::new_v4),
    )
    .await?;
    view(
        ctx,
        &mut *pool.acquire().await?,
        id,
        Some(OrderKind::Faction),
    )
    .await
}

pub(crate) async fn restock(
    ctx: &Ctx,
    pool: &PgPool,
    (order_kind, id): (String, Uuid),
    input: fulfilment::Restock,
) -> Result<Value, Failure> {
    let kind = kind(&order_kind)?;
    fulfilment::restock(ctx, pool, id, kind, input).await?;
    view(ctx, &mut *pool.acquire().await?, id, Some(kind)).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyInput {
    source_order_id: Uuid,
    event_id: Uuid,
    command_id: Uuid,
}

pub(crate) async fn copy(ctx: &Ctx, pool: &PgPool, input: CopyInput) -> Result<Value, Failure> {
    let original = fulfilment::get(ctx, pool, input.source_order_id).await?;
    let notes: Option<String> = sqlx::query_scalar("SELECT notes FROM orders WHERE id=$1")
        .bind(original.id)
        .fetch_one(pool)
        .await?;
    let mut conn = pool.acquire().await?;
    let source = view(ctx, &mut conn, original.id, Some(original.kind)).await?;
    let requested_assembly_quantities = if original.kind == OrderKind::Faction {
        serde_json::from_value(source["requestedAssemblyQuantities"].clone())
            .map_err(|error| Failure::Database(sqlx::Error::Decode(Box::new(error))))?
    } else {
        BTreeMap::new()
    };
    let direct: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT item_id,sum(requested_quantity) FROM order_lines
         WHERE order_id=$1 AND (source_assembly_id IS NULL OR $2) AND requested_quantity>0
         GROUP BY item_id ORDER BY min(line_number)",
    )
    .bind(original.id)
    .bind(original.kind == OrderKind::General)
    .fetch_all(&mut *conn)
    .await?;
    let sql = "SELECT coalesce(jsonb_agg(jsonb_build_object(
        'name',name,'quantity',quantity,'link',link,'note',note) ORDER BY line_number,id),'[]')
        FROM order_item_requests WHERE order_id=$1 AND item_id IS NULL
        AND purchase_order_id IS NULL AND declined_at IS NULL AND received_quantity<quantity";
    let sqlx::types::Json(requests) = sqlx::query_scalar(sql)
        .bind(original.id)
        .fetch_one(&mut *conn)
        .await?;
    drop(conn);
    let requested = direct
        .into_iter()
        .map(|(item_id, quantity)| {
            let quantity = i32::try_from(quantity)
                .map_err(|_| Failure::Invalid("Requested quantity is too large".into()))?;
            Ok(ItemQuantity { item_id, quantity })
        })
        .collect::<Result<_, Failure>>()?;
    let result = create_draft(
        ctx,
        pool,
        original.kind,
        Draft {
            name: Some(original.name),
            purpose: original.purpose,
            event_occurrence_id: Some(input.event_id),
            faction_id: original.faction_id,
            requested_quantities: requested,
            requested_assembly_quantities,
            item_requests: Some(requests),
            idempotency_key: Some(input.command_id),
            notes,
            collector_name: None,
            pickup_location: None,
            pickup_latitude: None,
            pickup_longitude: None,
            requested_pickup_date: None,
        },
    )
    .await?;
    Ok(result)
}
