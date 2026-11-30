use std::collections::{BTreeMap, BTreeSet};

use crate::operations::contracts::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction, types::Json as SqlJson};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{
    access::sharing,
    kernel::Failure,
    kernel::Page,
    kernel::SqlArgs,
    kernel::commands,
    kernel::like_pattern,
    kernel::optional_note,
    kernel::timestamp,
    kernel::validated_text,
    stock::lots::{self, LotInput},
    storage::locations,
};

const VISIBLE:&str="rust_policy_visible(i.access_policy_id,$1,false)
    AND NOT EXISTS(SELECT 1 FROM storage_locations l WHERE l.id IN (t.source_location_id,t.destination_location_id)
         AND NOT rust_policy_visible(l.access_policy_id,$1,false))
    AND (t.order_id IS NULL OR inventory_resource_visible('order',t.order_id,$1,$2,$3))";
/// Transaction view as in the Quarkus `ApiMapper.transaction`, including `expand` (event, actor, asset).
fn view_sql() -> String {
    let asset = crate::operations::catalog::item_assets::view_of("t.asset_instance_id");
    VIEW.replace("'expand',jsonb_build_object('userId',jsonb_build_object('id',u.id,'name',u.name)),",
        &format!("'expand',coalesce((select jsonb_build_object('eventOccurrence',jsonb_build_object(
            'id',e.id,'name',e.name,'eventType',e.event_type,'startDate',e.start_date,'endDate',e.end_date))
            from event_occurrences e where e.id=coalesce(t.event_occurrence_id,
              (select o.event_occurrence_id from orders o where o.id=t.order_id))),'{{}}'::jsonb)
          || jsonb_build_object('userId',jsonb_build_object('id',u.id,'name',u.name))
          || coalesce((select jsonb_build_object('order',jsonb_strip_nulls(jsonb_build_object(
              'id',o.id,'kind',o.kind,'orderCode',coalesce(o.order_code,o.name),'eventType',e.event_type,
              'eventOccurrenceId',e.id,'eventDate',e.start_date,'requestedPickupDate',o.requested_pickup_date,
              'faction',coalesce(f.name,'General order'),'factionId',f.id,'status',o.status)))
            from orders o left join factions f on f.id=o.faction_id
            left join event_occurrences e on e.id=o.event_occurrence_id where o.id=t.order_id),'{{}}'::jsonb)
          || case when t.asset_instance_id is null then '{{}}'::jsonb
             else jsonb_build_object('assetInstanceId',{asset}) end,"))
}

const VIEW:&str="jsonb_build_object(
    'id',t.id,'created',(t.created_at),'updated',(t.updated_at),'timestamp',(t.occurred_at),
    'itemId',t.item_id,'itemName',i.name,'userId',t.user_id,'transactionType',t.type,'quantityChanged',t.quantity,
    'assetInstanceId',t.asset_instance_id,'sourceLocationId',t.source_location_id,'destinationLocationId',t.destination_location_id,
    'availabilityBefore',t.availability_before,'availabilityAfter',t.availability_after,'orderId',t.order_id,
    'eventOccurrenceId',case when $3 then t.event_occurrence_id end,'eventType',case when $3 then t.event_type end,
    'faction',case when $3 then t.faction end,'damageReportId',t.damage_report_id,'clientCommandId',t.client_command_id,
    'reason',t.reason,'notes',t.notes,'reversesId',t.reverses_id,'reversedBy',
      (select jsonb_build_object('id',id,'name',name) from app_users where id=t.reversed_by_id),
    'expand',jsonb_build_object('userId',jsonb_build_object('id',u.id,'name',u.name)),
    '_private',i.access_policy_id is not null OR exists(select 1 from storage_locations l
      where l.id in (t.source_location_id,t.destination_location_id) and l.access_policy_id is not null))";
const FROM: &str =
    "FROM stock_transactions t JOIN items i ON i.id=t.item_id JOIN app_users u ON u.id=t.user_id";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Filters {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    item_id: Option<Uuid>,
    asset_instance_id: Option<Uuid>,
    user_id: Option<Uuid>,
    event_occurrence_id: Option<Uuid>,
    transaction_type: Option<String>,
    start_date: Option<i64>,
    end_date: Option<i64>,
    #[serde(default)]
    search: String,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: Filters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let actor = ctx.actor.clone();
    if actor.account.role == Role::Tenant
        && query.item_id.is_none()
        && query.asset_instance_id.is_none()
    {
        return Err(Failure::Forbidden("Select one of your private resources"));
    }
    if query.item_id.is_none() && query.asset_instance_id.is_none() {
        actor.require(Role::WarehouseCrew)?;
    }
    if query.search.len() > 255 {
        return Err(Failure::Invalid("Transaction search is too long".into()));
    }
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    // `$1`-`$3` are the actor and its admin and public-inventory flags, used by the view and visibility SQL.
    let mut args = SqlArgs::default();
    args.bind(actor.account.id);
    args.bind(actor.account.role == Role::Admin);
    args.bind(actor.account.role >= Role::ReadOnly);
    let (limit, offset) = (args.bind(limit), args.bind(offset));
    let mut filters = String::new();
    let mut filter = |clause: &str, placeholder: String| {
        filters += &format!(" AND {}", clause.replace("{}", &placeholder));
    };
    if let Some(item) = query.item_id {
        filter("t.item_id={}", args.bind(item));
    }
    if let Some(asset) = query.asset_instance_id {
        filter("t.asset_instance_id={}", args.bind(asset));
    }
    if let Some(user) = query.user_id {
        filter("t.user_id={}", args.bind(user));
    }
    if let Some(event) = query.event_occurrence_id {
        filter("$3 AND t.event_occurrence_id={}", args.bind(event));
    }
    if let Some(kind) = query.transaction_type {
        filter("t.type={}", args.bind(kind));
    }
    if let Some(start) = query.start_date {
        filter("t.occurred_at>={}", args.bind(start));
    }
    if let Some(end) = query.end_date {
        filter("t.occurred_at<{}", args.bind(end));
    }
    let search = like_pattern(query.search.trim());
    if !search.is_empty() {
        filter(
            "(i.name ILIKE '%'||{}||'%' OR i.sku ILIKE '%'||{}||'%' OR t.reason ILIKE '%'||{}||'%')",
            args.bind(search),
        );
    }
    let sql = format!(
        "SELECT {view} {FROM} WHERE {VISIBLE}{filters}
       ORDER BY t.occurred_at DESC,t.sequence DESC LIMIT {limit} OFFSET {offset}",
        view = view_sql()
    );
    let rows = sqlx::query_scalar_with(AssertSqlSafe(sql), args.finish()?)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

/// The movement as the command's recorded server result (Quarkus stores the response).
async fn server_result(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Value, Failure> {
    let mut value = view(ctx, connection, id).await?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("_private");
    }
    Ok(value)
}

fn recorded_id(result: &Value) -> Result<Uuid, Failure> {
    result["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or(Failure::Conflict(
            "Command ID already belongs to another operation",
        ))
}

pub(crate) async fn view(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let sql = format!(
        "SELECT {view} {FROM} WHERE t.id=$4 AND {VISIBLE}",
        view = view_sql()
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(actor.account.id)
        .bind(actor.account.role == Role::Admin)
        .bind(actor.account.role >= Role::ReadOnly)
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    item_id: Uuid,
    transaction_type: String,
    quantity_changed: i32,
    reason: Option<String>,
    notes: Option<String>,
    event_type: Option<String>,
    faction: Option<String>,
    asset_instance_id: Option<Uuid>,
    user_id: Option<Uuid>,
    pub(crate) idempotency_key: Option<Uuid>,
    event_occurrence_id: Option<Uuid>,
    location_id: Option<Uuid>,
    lot_id: Option<Uuid>,
    new_lot: Option<LotInput>,
    occurred_at: Option<i64>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: Input) -> Result<Value, Failure> {
    execute(ctx, pool, input, false).await
}

pub(crate) async fn execute(
    ctx: &Ctx,
    pool: &PgPool,
    input: Input,
    offline: bool,
) -> Result<Value, Failure> {
    let acquisition = std::time::Instant::now();
    let mut tx = pool.begin().await?;
    let acquire_ms = acquisition.elapsed().as_secs_f64() * 1000.0;
    if let Some(key) = input.idempotency_key {
        commands::lock(&mut tx, key).await?;
    }
    let guard_wait = std::time::Instant::now();
    let shared_guard = input.transaction_type == "added";
    if shared_guard {
        sharing::guard_changes(&mut tx).await?;
    } else {
        sharing::lock_changes(&mut tx).await?;
    }
    let guard_held = std::time::Instant::now();
    let row = transact(ctx, &mut tx, input, offline).await?;
    let commit = std::time::Instant::now();
    tx.commit().await?;
    tracing::debug!(
        acquire_ms,
        shared_guard,
        guard_wait_ms = guard_held.duration_since(guard_wait).as_secs_f64() * 1000.0,
        guard_held_ms = guard_held.elapsed().as_secs_f64() * 1000.0,
        commit_ms = commit.elapsed().as_secs_f64() * 1000.0,
        "Stock movement committed"
    );
    Ok(row)
}

pub(crate) async fn accept_return(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    quantity: i32,
    asset: Option<Uuid>,
    user: Uuid,
    event: Option<Uuid>,
    notes: Option<String>,
    key: Uuid,
) -> Result<(), Failure> {
    transact(
        ctx,
        tx,
        Input {
            item_id: item,
            transaction_type: "checkin".into(),
            quantity_changed: quantity,
            reason: Some("Return accepted by warehouse".into()),
            notes,
            event_type: None,
            faction: None,
            asset_instance_id: asset,
            user_id: Some(user),
            idempotency_key: Some(key),
            event_occurrence_id: event,
            location_id: None,
            lot_id: None,
            new_lot: None,
            occurred_at: None,
        },
        false,
    )
    .await?;
    Ok(())
}

pub(crate) async fn batch(ctx: &Ctx, pool: &PgPool, inputs: Vec<Input>) -> Result<Value, Failure> {
    if !(1..=200).contains(&inputs.len()) {
        return Err(Failure::Invalid("Use 1 to 200 movements per batch".into()));
    }
    let mut tx = pool.begin().await?;
    for key in inputs
        .iter()
        .filter_map(|input| input.idempotency_key)
        .collect::<BTreeSet<_>>()
    {
        commands::lock(&mut tx, key).await?;
    }
    sharing::lock_changes(&mut tx).await?;
    let mut rows = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.into_iter().enumerate() {
        rows.push(
            transact(ctx, &mut tx, input, false)
                .await
                .map_err(|cause| Failure::Batch {
                    index,
                    cause: Box::new(cause),
                })?,
        );
    }
    tx.commit().await?;
    Ok(Value::Array(rows))
}

struct ItemStock {
    policy: Option<Uuid>,
    tracking: String,
    consumable: bool,
    home: Option<Uuid>,
    returns: Option<Uuid>,
}

async fn lock_item(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    takeout: bool,
    offline: bool,
) -> Result<ItemStock, Failure> {
    let actor = ctx.actor.clone();
    let(policy,tracking,consumable,home,returns,edit):(Option<Uuid>,String,bool,Option<Uuid>,Option<Uuid>,bool)=
        sqlx::query_as("SELECT access_policy_id,tracking_mode,inventory_role='consumable',
            storage_location_id,return_location_id,rust_policy_visible(access_policy_id,$2,true)
            FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE")
            .bind(id).bind(actor.account.id).fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)?;
    if offline && policy.is_some() {
        return Err(Failure::Forbidden(
            "Private stock requires a live connection",
        ));
    }
    if !(edit || takeout && policy.is_none() && actor.account.role >= Role::Ash) {
        return Err(Failure::Forbidden("You cannot move stock for this item"));
    }
    Ok(ItemStock {
        policy,
        tracking,
        consumable,
        home,
        returns,
    })
}

async fn transact(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    mut input: Input,
    offline: bool,
) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let kind = input.transaction_type.as_str();
    let takeout = matches!(kind, "checkout" | "checkin");
    // Quarkus `TransactionInput`: the quantity is a positive amount; the type gives the direction.
    if input.quantity_changed < 1 {
        return Err(Failure::Validation(
            "quantityChanged: must be greater than or equal to 1".into(),
        ));
    }
    if !matches!(kind, "added" | "adjusted" | "checkout" | "checkin") {
        return Err(Failure::Invalid(format!(
            "Transaction type {kind} must be created by its owning inventory workflow"
        )));
    }
    let item = lock_item(ctx, tx, input.item_id, takeout, offline).await?;
    // A known command key returns the recorded movement, as Quarkus does; only another item conflicts.
    if let Some(key) = input.idempotency_key {
        let prior: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id,item_id FROM stock_transactions WHERE idempotency_key=$1 AND type<>'consumed'
             ORDER BY created_at LIMIT 1",
        )
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((prior, item_id)) = prior {
            if item_id != input.item_id {
                return Err(Failure::Conflict(
                    "Idempotency key belongs to a different item",
                ));
            }
            return view(ctx, tx, prior).await;
        }
    }
    if item.tracking != "serialized" && input.asset_instance_id.is_some() {
        return Err(Failure::Invalid(
            "Only serialized items move exact assets".into(),
        ));
    }
    if kind == "checkout" {
        crate::operations::maintenance::schedules::require_usable(tx, input.item_id, None).await?;
        crate::operations::lending::require_pickup(
            tx,
            input.item_id,
            input.event_occurrence_id,
            None,
            i64::from(input.quantity_changed),
        )
        .await?;
    }
    if kind == "checkin" && item.consumable {
        return Err(Failure::Conflict(
            "Use unused-consumable restock for a consumable issue",
        ));
    }
    let user = input.user_id.unwrap_or(actor.account.id);
    if user != actor.account.id {
        actor.require(Role::WarehouseCrew)?;
        let active: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active)")
                .bind(user)
                .fetch_one(&mut **tx)
                .await?;
        if !active {
            return Err(Failure::NotFound);
        }
    }
    input.faction = optional_note(input.faction.as_deref().unwrap_or_default(), 255, "Faction")?;
    input.event_type = optional_note(
        input.event_type.as_deref().unwrap_or_default(),
        255,
        "Event type",
    )?;
    let event_type = event_context(ctx, tx, &input).await?;
    let reason = optional_note(input.reason.as_deref().unwrap_or_default(), 255, "Reason")?;
    let notes = optional_note(input.notes.as_deref().unwrap_or_default(), 255, "Notes")?;
    let payload = serde_json::to_value(&input)
        .map_err(|_| Failure::Invalid("Invalid stock movement".into()))?;
    let action = "transaction";
    if let Some(key) = input.idempotency_key
        && let Some(prior) = commands::result::<Value>(ctx, tx, key, action, &payload).await?
    {
        return view(ctx, tx, recorded_id(&prior)?).await;
    }
    let now = timestamp(tx).await?;
    let occurred_at = input.occurred_at.unwrap_or(now);
    if occurred_at > now {
        return Err(Failure::Invalid(
            "The movement timestamp cannot be in the future".into(),
        ));
    }
    if item.tracking == "serialized" {
        return transact_serialized(
            ctx,
            tx,
            &input,
            &item,
            user,
            event_type,
            reason,
            notes,
            occurred_at,
            now,
        )
        .await;
    }
    let quantity = input.quantity_changed;
    let delta = if kind == "checkout" {
        -quantity
    } else {
        quantity
    };
    let before = stock_available(tx, input.item_id).await?;
    let location = input.location_id.or(match kind {
        "added" => item.home,
        "checkin" => item.returns.or(item.home),
        _ => None,
    });
    if offline {
        let private_location:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM storage_locations WHERE id=$1 AND access_policy_id IS NOT NULL)")
            .bind(location).fetch_one(&mut **tx).await?;
        if private_location {
            return Err(Failure::Forbidden(
                "Private stock locations require a live connection",
            ));
        }
    }
    if let Some(location) = location {
        lock_location(ctx, tx, location, item.policy.is_some(), takeout).await?;
    }
    let lot = lot_for(ctx, tx, &input, &item, location, delta, now).await?;
    let mut allocations = BTreeMap::new();
    let issues = if kind == "checkin" {
        settle_issues(tx, &input, user, lot).await?
    } else {
        BTreeMap::new()
    };
    if delta < 0 {
        allocations = take_stock(
            ctx,
            tx,
            input.item_id,
            &item,
            location,
            lot,
            -i64::from(delta),
            kind == "checkout",
            now,
        )
        .await?;
    } else if let Some(location) = location {
        let position = ledger::apply_position(tx, input.item_id, location, lot, delta, now).await?;
        allocations.insert(position, delta);
    }
    let id = Uuid::new_v4();
    let source = if delta < 0 { location } else { None };
    let destination = if delta > 0 { location } else { None };
    ledger::record(
        tx,
        &Movement {
            id,
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            source,
            destination,
            lot,
            event_occurrence: input.event_occurrence_id,
            event_type: event_type.as_deref(),
            faction: input.faction.as_deref(),
            position_quantities: Some(json!(allocations)),
            issue_quantities: Some(json!(issues)),
            availability_before: Some(before),
            idempotency_key: input.idempotency_key,
            client_command: input.idempotency_key,
            occurred_at: Some(occurred_at),
            ..Movement::new(input.item_id, kind, quantity, user, now)
        },
    )
    .await?;
    let after = stock_available(tx, input.item_id).await?;
    ledger::set_availability_after(tx, id, after).await?;
    // Quarkus `consumeOnCheckout`: consumables are consumed when issued; the row repeats the checkout's context.
    if kind == "checkout" && item.consumable {
        ledger::record(
            tx,
            &Movement {
                reason: reason.as_deref(),
                notes: notes.as_deref(),
                lot,
                event_occurrence: input.event_occurrence_id,
                event_type: event_type.as_deref(),
                faction: input.faction.as_deref(),
                related: Some(("direct_checkout", id)),
                client_command: input.idempotency_key,
                availability_before: Some(after),
                availability_after: Some(after),
                occurred_at: Some(occurred_at),
                ..Movement::new(input.item_id, "consumed", quantity, user, now)
            },
        )
        .await?;
    }
    let result = view(ctx, tx, id).await?;
    if let Some(key) = input.idempotency_key {
        let mut recorded = result.clone();
        if let Some(fields) = recorded.as_object_mut() {
            fields.remove("_private");
        }
        commands::record(ctx, tx, key, action, payload, &recorded, now).await?;
    }
    record(
        ctx,
        tx,
        "stock.changed",
        input.item_id,
        json!({"itemId": input.item_id, "type": kind, "quantity": quantity}),
        input.idempotency_key,
        now,
    )
    .await?;
    Ok(result)
}

async fn event_context(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    input: &Input,
) -> Result<Option<String>, Failure> {
    let event = if let Some(event) = input.event_occurrence_id {
        ctx.actor.require(Role::ReadOnly)?;
        let event_type: String =
            sqlx::query_scalar("SELECT event_type FROM event_occurrences WHERE id=$1")
                .bind(event)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(Failure::NotFound)?;
        if input
            .event_type
            .as_ref()
            .is_some_and(|supplied| !supplied.eq_ignore_ascii_case(&event_type))
        {
            return Err(Failure::Invalid(
                "The selected occurrence belongs to another event type".into(),
            ));
        }
        Some(event_type)
    } else {
        input
            .event_type
            .as_ref()
            .map(|value| crate::operations::events::records::normalize_type(value))
            .transpose()?
    };
    if let Some(faction) = input.faction.as_deref() {
        ctx.actor.require(Role::ReadOnly)?;
        let faction = validated_text(faction, 255, "Faction")?;
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM factions WHERE is_active AND event_type=$1 AND
            (lower(slug)=lower($2) OR lower(name)=lower($2)))",
        )
        .bind(event.as_deref())
        .bind(faction)
        .fetch_one(&mut **tx)
        .await?;
        if !known {
            return Err(Failure::Invalid(
                "Faction must belong to the selected event type".into(),
            ));
        }
    }
    Ok(event)
}

async fn lock_location(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    private: bool,
    takeout: bool,
) -> Result<(), Failure> {
    if !private && takeout {
        locations::lock_active(tx, id).await?;
    } else {
        locations::lock_for_catalog(ctx, tx, id, private).await?;
    }
    Ok(())
}

async fn lot_for(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    input: &Input,
    item: &ItemStock,
    location: Option<Uuid>,
    delta: i32,
    now: i64,
) -> Result<Option<Uuid>, Failure> {
    if item.tracking != "lot_tracked" {
        if input.lot_id.is_some() || input.new_lot.is_some() {
            return Err(Failure::Invalid("This item does not use lots".into()));
        }
        return Ok(None);
    }
    if delta > 0 && location.is_none() {
        return Err(Failure::Invalid("Select a location for the lot".into()));
    }
    match (input.lot_id, input.new_lot.clone()) {
        (Some(id), None) => {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM inventory_lots WHERE id=$1 AND item_id=$2)",
            )
            .bind(id)
            .bind(input.item_id)
            .fetch_one(&mut **tx)
            .await?;
            if !valid {
                return Err(Failure::NotFound);
            }
            Ok(Some(id))
        }
        (None, Some(lot))
            if delta > 0 && matches!(input.transaction_type.as_str(), "added" | "adjusted") =>
        {
            Ok(Some(
                lots::create_lot(ctx, tx, input.item_id, lot, now).await?,
            ))
        }
        (None, None) if delta < 0 => Ok(None),
        _ => Err(Failure::Invalid(
            "Select a lot or enter its opening lot details".into(),
        )),
    }
}

async fn take_stock(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    item: &ItemStock,
    location: Option<Uuid>,
    lot: Option<Uuid>,
    mut remaining: i64,
    takeout: bool,
    now: i64,
) -> Result<BTreeMap<Uuid, i32>, Failure> {
    let positions:Vec<(Uuid,Option<Uuid>,i64)>=sqlx::query_as("SELECT p.location_id,p.lot_id,f.available
        FROM inventory_positions p JOIN storage_locations l ON l.id=p.location_id
        JOIN rust_fefo_positions($1) f ON f.position_id=p.id LEFT JOIN inventory_lots lot ON lot.id=p.lot_id
        WHERE p.item_id=$1 AND l.active AND ($2::uuid IS NULL OR l.id=$2)
          AND ($3::uuid IS NULL OR p.lot_id=$3)
          AND (($5 AND rust_policy_visible(l.access_policy_id,$4,true)) OR (NOT $5 AND l.access_policy_id IS NULL))
          AND f.available>0
        ORDER BY lot.expiry_date NULLS LAST,lower(l.full_code),p.id")
        .bind(id).bind(location).bind(lot).bind(ctx.actor_id()).bind(item.policy.is_some()).fetch_all(&mut **tx).await?;
    let mut allocations = BTreeMap::new();
    for (position_location, position_lot, available) in positions {
        if remaining == 0 {
            break;
        }
        lock_location(ctx, tx, position_location, item.policy.is_some(), takeout).await?;
        let remove = remaining.min(available).min(i64::from(i32::MAX)) as i32;
        let position =
            ledger::apply_position(tx, id, position_location, position_lot, -remove, now).await?;
        allocations.insert(position, -remove);
        remaining -= i64::from(remove);
    }
    if remaining > 0 && location.is_none() && item.tracking == "bulk" {
        let unlocated:i64=sqlx::query_scalar("SELECT greatest(0,s.on_hand
           -coalesce((SELECT sum(p.quantity_on_hand) FROM inventory_positions p WHERE p.item_id=$1),0)
           -coalesce((SELECT sum(r.reserved_quantity-r.released_quantity) FROM stock_reservations r WHERE r.item_id=$1
                   AND r.location_id IS NULL AND r.status IN ('active','partially_released')),0)-$2)
           FROM rust_item_stock($1) s")
           .bind(id).bind(allocations.values().map(|&quantity| -i64::from(quantity)).sum::<i64>())
           .fetch_one(&mut **tx).await?;
        remaining -= remaining.min(unlocated);
    }
    if remaining != 0 {
        return Err(Failure::Conflict(
            "Insufficient unreserved and eligible stock",
        ));
    }
    Ok(allocations)
}

async fn settle_issues(
    tx: &mut Transaction<'_, Postgres>,
    input: &Input,
    user: Uuid,
    lot: Option<Uuid>,
) -> Result<BTreeMap<Uuid, i32>, Failure> {
    let rows:Vec<(Uuid,i64)>=sqlx::query_as("SELECT t.id,
        (CASE WHEN $5::uuid IS NULL THEN t.quantity::bigint ELSE coalesce((SELECT sum(-(a.value::int)::bigint)
          FROM jsonb_each_text(t.position_quantities) a JOIN inventory_positions p ON p.id=a.key::uuid WHERE p.lot_id=$5),0) END)
        -coalesce((SELECT sum((r.issue_quantities->>t.id::text)::int) FROM stock_transactions r
          WHERE r.item_id=t.item_id AND r.type IN ('checkin','missing','written_off') AND r.issue_quantities ? t.id::text
            AND ($5::uuid IS NULL OR r.lot_id=$5)),0)
        FROM stock_transactions t WHERE t.item_id=$1 AND t.user_id=$2 AND t.type='checkout' AND t.order_id IS NULL
          AND t.reverses_id IS NULL AND t.event_occurrence_id IS NOT DISTINCT FROM $3 AND t.faction IS NOT DISTINCT FROM $4
          AND NOT EXISTS (SELECT 1 FROM stock_transactions undo WHERE undo.reverses_id=t.id)
        ORDER BY t.occurred_at,t.sequence")
        .bind(input.item_id).bind(user).bind(input.event_occurrence_id).bind(input.faction.as_deref()).bind(lot)
        .fetch_all(&mut **tx).await?;
    let mut remaining = i64::from(input.quantity_changed);
    let mut issues = BTreeMap::new();
    for (id, open) in rows {
        let settled = remaining.min(open.max(0)).min(i64::from(i32::MAX));
        if settled > 0 {
            issues.insert(id, settled as i32);
            remaining -= settled;
        }
        if remaining == 0 {
            break;
        }
    }
    if remaining > 0 {
        return Err(Failure::Conflict(
            "This return exceeds the person's outstanding direct custody",
        ));
    }
    Ok(issues)
}

async fn stock_available(tx: &mut Transaction<'_, Postgres>, item: Uuid) -> Result<i32, Failure> {
    let (total, available): (i64, i64) =
        sqlx::query_as("SELECT total_owned,available FROM rust_item_stock($1)")
            .bind(item)
            .fetch_one(&mut **tx)
            .await?;
    if total > i64::from(i32::MAX) {
        return Err(Failure::Conflict("Stock exceeds the supported range"));
    }
    i32::try_from(available).map_err(|_| Failure::Conflict("Stock exceeds the supported range"))
}

/// A stock event on the item aggregate, with the Quarkus payload of `kind`.
async fn record(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    item: Uuid,
    payload: Value,
    command: Option<Uuid>,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "item",
            aggregate_id: item,
            event_type: kind,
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
pub(crate) struct Reversal {
    command_id: Uuid,
    reason: String,
}

pub(crate) async fn reverse(
    ctx: &Ctx,
    pool: &PgPool,
    original: Uuid,
    input: Reversal,
) -> Result<Value, Failure> {
    ctx.actor.require(Role::Admin)?;
    let reason = validated_text(&input.reason, 255, "Reversal reason")?;
    let mut tx = pool.begin().await?;
    commands::lock(&mut tx, input.command_id).await?;
    sharing::lock_changes(&mut tx).await?;
    let action = "transaction.reversal";
    let payload = json!({"transactionId":original,"reason":reason});
    if let Some(previous) =
        commands::result::<Value>(ctx, &mut tx, input.command_id, action, &payload).await?
    {
        return view(ctx, &mut tx, recorded_id(&previous)?).await;
    }
    let (item,kind,quantity,sequence,attached,asset,SqlJson(positions),SqlJson(issues)):
          (Uuid,String,i32,i64,bool,Option<Uuid>,SqlJson<BTreeMap<Uuid,i32>>,SqlJson<BTreeMap<Uuid,i32>>)=
        sqlx::query_as("SELECT item_id,type,quantity,sequence,reverses_id IS NOT NULL OR order_id IS NOT NULL
             OR related_entity_id IS NOT NULL OR damage_report_id IS NOT NULL OR custody_write_off,
             asset_instance_id,position_quantities,issue_quantities FROM stock_transactions WHERE id=$1")
             .bind(original).fetch_optional(&mut *tx).await?.ok_or(Failure::NotFound)?;
    lock_item(ctx, &mut tx, item, false, false).await?;
    if attached
        || asset.is_some()
        || !matches!(kind.as_str(), "added" | "adjusted" | "checkout" | "checkin")
    {
        return Err(Failure::Conflict(
            "Use the originating document's reconciliation workflow",
        ));
    }
    let later: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stock_transactions WHERE item_id=$1 AND sequence>$2
        AND NOT (type='consumed' AND related_entity_type IS NOT DISTINCT FROM 'direct_checkout'
            AND related_entity_id IS NOT DISTINCT FROM $3 AND reverses_id IS NULL)",
    )
    .bind(item)
    .bind(sequence)
    .bind(original)
    .fetch_one(&mut *tx)
    .await?;
    if later != 0 {
        return Err(Failure::Conflict("Reverse later movements first"));
    }
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM return_submissions WHERE item_id=$1 AND status='pending')",
    )
    .bind(item)
    .fetch_one(&mut *tx)
    .await?;
    if pending {
        return Err(Failure::Conflict("Resolve pending returns first"));
    }
    let now = timestamp(&mut tx).await?;
    let before = stock_available(&mut tx, item).await?;
    if matches!(kind.as_str(), "added" | "adjusted") && quantity > before {
        return Err(Failure::Conflict(
            "Release reservations or restore eligible stock before reversing this movement",
        ));
    }
    let mut deltas = BTreeMap::new();
    for (position, delta) in positions {
        let (location, lot): (Uuid, Option<Uuid>) = sqlx::query_as(
            "SELECT location_id,lot_id FROM inventory_positions WHERE id=$1 AND item_id=$2",
        )
        .bind(position)
        .bind(item)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
        let undone = delta
            .checked_neg()
            .ok_or(Failure::Conflict("Movement quantity cannot be reversed"))?;
        ledger::apply_position(&mut tx, item, location, lot, undone, now).await?;
        deltas.insert(position, undone);
    }
    let undone_issues = issues
        .into_iter()
        .map(|(id, quantity)| (id, -quantity))
        .collect::<BTreeMap<_, _>>();
    let id = Uuid::new_v4();
    ledger::reverse(
        &mut tx,
        &ledger::Reversal {
            id,
            original,
            position_quantities: json!(deltas),
            issue_quantities: json!(undone_issues),
            availability_before: before,
            command: input.command_id,
            reversed_by: ctx.actor_id(),
            reason: &reason,
            at: now,
        },
    )
    .await?;
    let after = stock_available(&mut tx, item).await?;
    ledger::set_availability_after(&mut tx, id, after).await?;
    let result = server_result(ctx, &mut tx, id).await?;
    commands::record(
        ctx,
        &mut tx,
        input.command_id,
        action,
        payload,
        &result,
        now,
    )
    .await?;
    record(
        ctx,
        &mut tx,
        "stock.reversed",
        item,
        json!({"originalId": original, "reversalId": id, "reason": reason}),
        Some(input.command_id),
        now,
    )
    .await?;
    let result = view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

/// Quarkus `InventoryOperationsService.transactSerialized`: checkout and check-in of one exact asset.
#[allow(clippy::too_many_arguments)]
async fn transact_serialized(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    input: &Input,
    item: &ItemStock,
    user: Uuid,
    event_type: Option<String>,
    reason: Option<String>,
    notes: Option<String>,
    occurred_at: i64,
    now: i64,
) -> Result<Value, Failure> {
    let kind = input.transaction_type.as_str();
    if !matches!(kind, "checkout" | "checkin") {
        return Err(Failure::Conflict(
            "Serialized stock changes must be made through individual asset records",
        ));
    }
    if input.quantity_changed != 1 {
        return Err(Failure::Invalid(
            "A serialized asset transaction must have quantity 1".into(),
        ));
    }
    let asset = input
        .asset_instance_id
        .ok_or(Failure::Conflict("Select the serialized asset"))?;
    let (code, state, condition, location, custodian, version): (String, String, String, Option<Uuid>, Option<Uuid>, i64) =
        sqlx::query_as("SELECT asset_code,availability_status,condition_status,current_location_id,current_custodian_id,version
            FROM asset_instances WHERE id=$1 AND item_id=$2 AND active FOR UPDATE")
            .bind(asset).bind(input.item_id).fetch_optional(&mut **tx).await?
            .ok_or(Failure::NotFound)?;
    let mut asset_before = json!({"state": state, "version": version.to_string()});
    if let Some(location) = location {
        asset_before["location"] = json!(location);
    }
    if let Some(custodian) = custodian {
        asset_before["custodian"] = json!(custodian);
    }
    let before = stock_available(tx, input.item_id).await?;
    let (source, destination, next_state, next_location, next_custodian, user) = if kind
        == "checkout"
    {
        crate::operations::maintenance::schedules::require_usable(tx, input.item_id, Some(asset))
            .await?;
        crate::operations::lending::require_pickup(
            tx,
            input.item_id,
            input.event_occurrence_id,
            Some(asset),
            1,
        )
        .await?;
        if state != "available" {
            return Err(Failure::Conflict("Asset is not available"));
        }
        (
            location.or(item.home),
            None,
            "in_field".to_owned(),
            None,
            Some(user),
            user,
        )
    } else {
        if !matches!(
            state.as_str(),
            "in_field" | "in_custody" | "returned_pending_check"
        ) {
            return Err(Failure::Conflict("Asset is not checked out"));
        }
        let destination = input.location_id.or(item.returns).or(item.home);
        if let Some(destination) = destination {
            lock_location(ctx, tx, destination, item.policy.is_some(), true).await?;
        }
        let user = if input.user_id.is_some() {
            user
        } else {
            custodian.unwrap_or(user)
        };
        let returned = if matches!(condition.as_str(), "damaged" | "unsafe") {
            "damaged"
        } else {
            "available"
        };
        (
            location,
            destination,
            returned.to_owned(),
            destination,
            None,
            user,
        )
    };
    sqlx::query("UPDATE asset_instances SET availability_status=$2,current_location_id=$3,current_custodian_id=$4,
        version=version+1,updated_at=$5 WHERE id=$1")
        .bind(asset).bind(&next_state).bind(next_location).bind(next_custodian).bind(now).execute(&mut **tx).await?;
    let id = Uuid::new_v4();
    ledger::record(
        tx,
        &Movement {
            id,
            asset: Some(asset),
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            source,
            destination,
            event_occurrence: input.event_occurrence_id,
            event_type: event_type.as_deref(),
            faction: input.faction.as_deref(),
            availability_before: Some(before),
            idempotency_key: input.idempotency_key,
            client_command: input.idempotency_key,
            asset_before: Some(json!(asset_before)),
            occurred_at: Some(occurred_at),
            ..Movement::new(input.item_id, kind, 1, user, now)
        },
    )
    .await?;
    let after = stock_available(tx, input.item_id).await?;
    ledger::set_availability_after(tx, id, after).await?;
    record(
        ctx,
        tx,
        "stock.changed",
        input.item_id,
        json!({"itemId":input.item_id,"assetInstanceId":asset,"assetCode":code,"type":kind,"quantity":1}),
        input.idempotency_key,
        now,
    )
    .await?;
    view(ctx, tx, id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestockInput {
    quantity: i32,
    idempotency_key: Option<Uuid>,
    location_id: Option<Uuid>,
    notes: Option<String>,
}

const RESTOCK: &str = "restock";

/// Quarkus `InventoryOperationsService.restockUnused`: unused consumables of one direct checkout return as a
/// check-in plus a negative consumption, both linked to the checkout.
pub(crate) async fn restock(
    ctx: &Ctx,
    pool: &PgPool,
    checkout: Uuid,
    input: RestockInput,
) -> Result<Value, Failure> {
    if input.quantity < 1 {
        return Err(Failure::Validation(
            "quantity: must be greater than or equal to 1".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    if let Some(key) = input.idempotency_key {
        commands::lock(&mut tx, key).await?;
    }
    sharing::lock_changes(&mut tx).await?;
    if let Some(key) = input.idempotency_key {
        let prior: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT id,related_entity_id FROM stock_transactions WHERE idempotency_key=$1 ORDER BY created_at LIMIT 1")
            .bind(key).fetch_optional(&mut *tx).await?;
        if let Some((prior, related)) = prior {
            if related != Some(checkout) {
                return Err(Failure::Conflict(
                    "Idempotency key belongs to a different movement",
                ));
            }
            let row = view(ctx, &mut tx, prior).await?;
            tx.commit().await?;
            return Ok(row);
        }
    }
    let original: Option<(Uuid, String, Option<Uuid>, Option<Uuid>, i32, Option<Uuid>, Option<String>, Option<String>, Option<Uuid>)> =
        sqlx::query_as("SELECT item_id,type,order_id,reverses_id,quantity,event_occurrence_id,event_type,faction,lot_id
            FROM stock_transactions WHERE id=$1").bind(checkout).fetch_optional(&mut *tx).await?;
    let (item_id, kind, order, reverses, issued, event, event_type, faction, lot) =
        original.ok_or(Failure::NotFound)?;
    let item = lock_item(ctx, &mut tx, item_id, false, false).await?;
    if kind != "checkout" || order.is_some() || reverses.is_some() || !item.consumable {
        return Err(Failure::Invalid(
            "Only a direct checkout of a consumable can be restocked".into(),
        ));
    }
    let restocked: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(quantity),0) FROM stock_transactions
        WHERE related_entity_type='restock' AND related_entity_id=$1 AND type='checkin'",
    )
    .bind(checkout)
    .fetch_one(&mut *tx)
    .await?;
    let remaining = i64::from(issued) - restocked;
    if i64::from(input.quantity) > remaining {
        return Err(Failure::Invalid(format!(
            "Only {remaining} can still be restocked from this checkout"
        )));
    }
    let destination = input.location_id.or(item.returns).or(item.home);
    let now = timestamp(&mut tx).await?;
    let mut allocations = BTreeMap::new();
    if let Some(destination) = destination {
        lock_location(ctx, &mut tx, destination, item.policy.is_some(), true).await?;
        let position =
            ledger::apply_position(&mut tx, item_id, destination, lot, input.quantity, now).await?;
        allocations.insert(position, input.quantity);
    }
    let notes = optional_note(input.notes.as_deref().unwrap_or_default(), 255, "Notes")?;
    let before = stock_available(&mut tx, item_id).await?;
    let id = Uuid::new_v4();
    ledger::record(
        &mut tx,
        &Movement {
            id,
            reason: Some("Unused consumable restocked"),
            notes: notes.as_deref(),
            destination,
            lot,
            event_occurrence: event,
            event_type: event_type.as_deref(),
            faction: faction.as_deref(),
            related: Some((RESTOCK, checkout)),
            position_quantities: Some(json!(allocations)),
            issue_quantities: Some(json!(BTreeMap::from([(checkout, input.quantity)]))),
            availability_before: Some(before),
            idempotency_key: input.idempotency_key,
            client_command: input.idempotency_key,
            ..Movement::new(item_id, "checkin", input.quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    let after = stock_available(&mut tx, item_id).await?;
    ledger::set_availability_after(&mut tx, id, after).await?;
    ledger::record(
        &mut tx,
        &Movement {
            reason: Some("Unused consumable restocked"),
            notes: notes.as_deref(),
            lot,
            event_occurrence: event,
            event_type: event_type.as_deref(),
            faction: faction.as_deref(),
            related: Some((RESTOCK, checkout)),
            client_command: input.idempotency_key,
            availability_before: Some(after),
            availability_after: Some(after),
            ..Movement::new(item_id, "consumed", -input.quantity, ctx.actor_id(), now)
        },
    )
    .await?;
    record(
        ctx,
        &mut tx,
        "stock.changed",
        item_id,
        json!({"itemId": item_id, "type": "restocked", "quantity": input.quantity}),
        input.idempotency_key,
        now,
    )
    .await?;
    let row = view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(row)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestockableQuery {
    item_id: Uuid,
}

/// Quarkus `restockable`: direct consumable checkouts that can still take restocked units, newest first.
pub(crate) async fn restockable(
    ctx: &Ctx,
    pool: &PgPool,
    query: RestockableQuery,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    let item = lock_item(ctx, &mut tx, query.item_id, false, false).await?;
    if !item.consumable {
        tx.commit().await?;
        return Ok(Value::Array(Vec::new()));
    }
    let rows: Vec<Value> = sqlx::query_scalar("SELECT row FROM (
        SELECT jsonb_build_object('checkoutId',t.id,'occurredAt',t.occurred_at,'person',u.name,'event',e.name,
          'faction',t.faction,'issued',t.quantity,'restocked',coalesce(r.restocked,0)) row, t.occurred_at, t.quantity issued,
          coalesce(r.restocked,0) restocked
        FROM stock_transactions t JOIN app_users u ON u.id=t.user_id LEFT JOIN event_occurrences e ON e.id=t.event_occurrence_id
        LEFT JOIN LATERAL (SELECT sum(x.quantity) restocked FROM stock_transactions x
          WHERE x.related_entity_type='restock' AND x.related_entity_id=t.id AND x.type='checkin') r ON true
        WHERE t.item_id=$1 AND t.type='checkout' AND t.order_id IS NULL AND t.reverses_id IS NULL
          AND NOT EXISTS (SELECT 1 FROM stock_transactions v WHERE v.reverses_id=t.id)
        ORDER BY t.occurred_at DESC LIMIT 100) checkouts WHERE restocked<issued ORDER BY occurred_at DESC")
        .bind(query.item_id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Value::Array(rows))
}
