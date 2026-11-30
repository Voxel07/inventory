use std::collections::BTreeMap;

use crate::operations::contracts::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    catalog::items, kernel::Failure, kernel::Page, kernel::commands, kernel::timestamp,
    kernel::validated_text, orders::management,
};

pub(crate) async fn responsibility(ctx: &Ctx, pool: &PgPool, item: Uuid) -> Result<Value, Failure> {
    let mut connection = pool.acquire().await?;
    items::item_policy(ctx, &mut connection, item).await?;
    responsibility_view(&mut connection, item).await
}

async fn responsibility_view(connection: &mut PgConnection, item: Uuid) -> Result<Value, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object('responsiblePersonId',u.id,
        'responsiblePersonName',coalesce(u.name,i.responsible_person_name),
        '_private',i.access_policy_id IS NOT NULL)
        FROM items i LEFT JOIN app_users u ON u.id=i.responsible_person_id WHERE i.id=$1",
    )
    .bind(item)
    .fetch_one(connection)
    .await?)
}

const RESPONSIBILITY_CANDIDATES: &str =
    "FROM app_users u WHERE u.active AND ($2 OR u.id=$1 OR EXISTS (
    SELECT 1 FROM inventory_access_groups g WHERE (g.owner_user_id=$1 OR EXISTS (
      SELECT 1 FROM inventory_access_group_members m WHERE m.group_id=g.id AND m.user_id=$1))
    AND (g.owner_user_id=u.id OR EXISTS (
      SELECT 1 FROM inventory_access_group_members m WHERE m.group_id=g.id AND m.user_id=u.id))))";

pub(crate) async fn responsibility_people(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    items::lock_item_edit(ctx, &mut tx, item).await?;
    let sql = format!(
        "SELECT jsonb_build_object('id',u.id,'name',u.name,'active',u.active)
        {RESPONSIBILITY_CANDIDATES} ORDER BY u.name,u.id"
    );
    let rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ctx.actor.account.role >= Role::WarehouseCrew)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Value::Array(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Responsibility {
    responsible_person_id: Option<Uuid>,
    responsible_person_name: Option<String>,
}

pub(crate) async fn set_responsibility(
    ctx: &Ctx,
    pool: &PgPool,
    item: Uuid,
    input: Responsibility,
) -> Result<Value, Failure> {
    let name = crate::operations::kernel::optional_note(
        input.responsible_person_name.as_deref().unwrap_or_default(),
        255,
        "Responsible person",
    )?;
    let person = input.responsible_person_id;
    if name.is_some() && person.is_some() {
        return Err(Failure::Invalid(
            "Select a person or enter a name, not both".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    crate::operations::access::sharing::lock_changes(&mut tx).await?;
    items::lock_item_edit(ctx, &mut tx, item).await?;
    if let Some(person) = person {
        let sql = format!("SELECT EXISTS (SELECT 1 {RESPONSIBILITY_CANDIDATES} AND u.id=$3)");
        let eligible: bool = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(ctx.actor_id())
            .bind(ctx.actor.account.role >= Role::WarehouseCrew)
            .bind(person)
            .fetch_one(&mut *tx)
            .await?;
        if !eligible {
            return Err(Failure::Invalid(
                "Choose yourself or someone in your sharing groups".into(),
            ));
        }
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE items SET responsible_person_id=$2,responsible_person_name=$3,updated_at=$4 WHERE id=$1")
        .bind(item).bind(person).bind(name).bind(now).execute(&mut *tx).await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "item",
            aggregate_id: item,
            event_type: "item.responsibility_changed",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({}),
            occurred_at: now,
        },
    )
    .await?;
    let value = responsibility_view(&mut tx, item).await?;
    tx.commit().await?;
    Ok(value)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Assignment {
    responsible_person_id: Option<Uuid>,
    group_name: Option<String>,
    pickup_location_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub(crate) struct Assignments {
    assignments: BTreeMap<Uuid, Assignment>,
}

#[derive(sqlx::FromRow)]
struct PickupOrder {
    name: String,
    status: String,
    creator: Uuid,
    faction: Option<String>,
    assignments: Value,
    default_pickup: Option<Uuid>,
}

async fn pickup_order(
    connection: &mut PgConnection,
    kind: &str,
    id: Uuid,
) -> Result<PickupOrder, Failure> {
    management::kind(kind)?;
    sqlx::query_as("SELECT coalesce(o.name,o.order_code) AS name,o.status,o.created_by AS creator,
        upper(f.event_type)||':'||lower(f.slug) AS faction,o.pickup_assignments AS assignments,
        o.pickup_location_id AS default_pickup FROM orders o LEFT JOIN factions f ON f.id=o.faction_id
        WHERE o.id=$1 AND o.kind=$2")
        .bind(id).bind(kind).fetch_optional(connection).await?.ok_or(Failure::NotFound)
}

fn can_edit(ctx: &Ctx, order: &PickupOrder) -> bool {
    let actor = ctx.actor.clone();
    matches!(
        order.status.as_str(),
        "draft" | "submitted" | "preparing" | "ready"
    ) && (actor.account.role >= Role::WarehouseCrew
        || actor.account.id == order.creator
            && if let Some(faction) = &order.faction {
                actor.account.role >= Role::FactionLeader
                    && actor.account.factions.contains(faction)
            } else {
                actor.account.role >= Role::Ash
            })
}

pub(crate) async fn pickup_plan(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
) -> Result<Value, Failure> {
    let mut connection = pool.acquire().await?;
    let order = pickup_order(&mut connection, &kind, id).await?;
    plan(ctx, &mut connection, &order, id).await
}

async fn plan(
    ctx: &Ctx,
    connection: &mut PgConnection,
    order: &PickupOrder,
    id: Uuid,
) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let can_view_all = actor.account.role
        >= if order.faction.is_some() {
            Role::ReadOnly
        } else {
            Role::Ash
        };
    if !can_view_all && actor.account.role == Role::FactionLeader {
        return Err(Failure::Forbidden("Order belongs to another faction"));
    }
    let groups: Vec<Value> = sqlx::query_scalar(
        "WITH items AS (
           SELECT i.id,i.name,i.category,i.responsible_person_name,i.responsible_person_id,
              sum(l.requested_quantity) ordered,sum(l.prepared_quantity) prepared,$2::jsonb->i.id::text a,
              i.access_policy_id IS NOT NULL private
           FROM order_lines l JOIN items i ON i.id=l.item_id
           WHERE l.order_id=$1 AND l.requested_quantity>0 AND rust_policy_visible(i.access_policy_id,$3,false)
           GROUP BY i.id
         ), grouped AS (
           SELECT i.*,coalesce(i.a->>'groupName',i.category) group_name,u.id responsible_id,
              CASE WHEN u.id IS NOT NULL THEN u.name WHEN i.a IS NULL THEN i.responsible_person_name END responsible_name,
              p.id pickup_id,p.name pickup_name, p.access_policy_id IS NOT NULL pickup_private
           FROM items i LEFT JOIN app_users u ON u.id=CASE WHEN i.a IS NULL THEN i.responsible_person_id ELSE (i.a->>'responsiblePersonId')::uuid END
           LEFT JOIN storage_locations p ON p.id=CASE WHEN i.a IS NULL THEN $4 ELSE (i.a->>'pickupLocationId')::uuid END
              AND rust_policy_visible(p.access_policy_id,$3,false)
         )
         SELECT jsonb_build_object('key',coalesce(responsible_id::text,'name:'||coalesce(responsible_name,''))||':'||
              group_name||':'||coalesce(pickup_id::text,''),'name',group_name,'responsiblePersonId',responsible_id,
              'responsiblePersonName',responsible_name,'pickupLocationId',pickup_id,'pickupLocationName',pickup_name,
              'items',jsonb_agg(jsonb_build_object('itemId',id,'name',name,'ordered',ordered,'prepared',prepared) ORDER BY name,id),
              '_private',bool_or(private OR pickup_private))
         FROM grouped WHERE $5 OR responsible_id=$3
         GROUP BY group_name,responsible_id,responsible_name,pickup_id,pickup_name
         ORDER BY responsible_name NULLS LAST,group_name,pickup_id",
    ).bind(id).bind(&order.assignments).bind(ctx.actor_id()).bind(order.default_pickup).bind(can_view_all)
        .fetch_all(&mut *connection).await?;
    if !can_view_all && groups.is_empty() {
        return Err(Failure::Forbidden(
            "Order belongs to another user or faction",
        ));
    }
    Ok(
        json!({"orderName":order.name,"status":order.status,"canEdit":can_edit(ctx, order),
        "pickupPointsComplete":complete(ctx, connection,id).await?,"groups":groups}),
    )
}

pub(crate) async fn complete(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<bool, Failure> {
    Ok(sqlx::query_scalar("SELECT coalesce(bool_and(p.id IS NOT NULL),false)
        FROM orders o JOIN order_lines line ON line.order_id=o.id AND line.requested_quantity>0
        LEFT JOIN storage_locations p ON p.id=(o.pickup_assignments->line.item_id::text->>'pickupLocationId')::uuid
            AND p.active AND rust_policy_visible(p.access_policy_id,$2,false)
        WHERE o.id=$1").bind(id).bind(ctx.actor_id()).fetch_one(connection).await?)
}

async fn lock(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
) -> Result<PickupOrder, Failure> {
    management::kind(kind)?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM orders WHERE id=$1 AND kind=$2 FOR UPDATE")
        .bind(id)
        .bind(kind)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
    let order = pickup_order(tx, kind, id).await?;
    if !can_edit(ctx, &order) {
        return Err(Failure::Forbidden(
            "Only the order owner or an order manager may coordinate active orders",
        ));
    }
    Ok(order)
}

pub(crate) async fn save(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
    input: Assignments,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    let mut order = lock(ctx, &mut tx, &kind, id).await?;
    if input.assignments.len() > 2000 {
        return Err(Failure::Invalid(
            "Pickup assignments must contain at most 2000 items".into(),
        ));
    }
    let mut assignments: Value = sqlx::query_scalar("SELECT coalesce(jsonb_object_agg(i.id::text,
        o.pickup_assignments->i.id::text),'{}') FROM orders o JOIN items i ON o.pickup_assignments ? i.id::text
        WHERE o.id=$1 AND NOT rust_policy_visible(i.access_policy_id,$2,false)")
        .bind(id).bind(ctx.actor_id()).fetch_one(&mut *tx).await?;
    for (item, mut assignment) in input.assignments {
        let (category, policy): (String, Option<Uuid>) = sqlx::query_as(
            "SELECT i.category,i.access_policy_id FROM items i WHERE i.id=$2 AND EXISTS
               (SELECT 1 FROM order_lines l WHERE l.order_id=$1 AND l.item_id=i.id AND l.requested_quantity>0)
             AND rust_policy_visible(i.access_policy_id,$3,false)",
        ).bind(id).bind(item).bind(ctx.actor_id()).fetch_optional(&mut *tx).await?
            .ok_or_else(|| Failure::Invalid("Pickup assignment must reference a visible ordered item".into()))?;
        if let Some(person) = assignment.responsible_person_id {
            let visible: bool = sqlx::query_scalar(
                "SELECT rust_policy_visible($2,id,false) FROM app_users WHERE id=$1",
            )
            .bind(person)
            .bind(policy)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
            if !visible {
                return Err(Failure::Invalid(
                    "Responsible person needs access to this item".into(),
                ));
            }
        }
        if let Some(location) = assignment.pickup_location_id {
            items::require_stock_location(&mut tx, location).await?;
            crate::operations::storage::locations::view(ctx, &mut tx, location).await?;
        }
        let name = assignment
            .group_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        assignment.group_name = Some(validated_text(
            name.unwrap_or(&category),
            160,
            "Pickup group name",
        )?);
        assignments[item.to_string()] = json!(assignment);
    }
    sqlx::query("UPDATE orders SET pickup_assignments=$2 WHERE id=$1")
        .bind(id)
        .bind(&assignments)
        .execute(&mut *tx)
        .await?;
    order.assignments = assignments;
    let now = timestamp(&mut tx).await?;
    emit(
        ctx,
        &mut tx,
        &kind,
        id,
        "order.pickup_groups_changed",
        json!({}),
        now,
    )
    .await?;
    let value = plan(ctx, &mut tx, &order, id).await?;
    tx.commit().await?;
    Ok(value)
}

pub(crate) async fn notify(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    let order = lock(ctx, &mut tx, &kind, id).await?;
    let now = timestamp(&mut tx).await?;
    let count = send(
        &mut tx,
        &order,
        &kind,
        id,
        "order_items_assigned",
        false,
        now,
    )
    .await?;
    emit(
        ctx,
        &mut tx,
        &kind,
        id,
        "order.responsible_people_notified",
        json!({"recipients":count}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(json!(count))
}

pub(crate) async fn notify_transition(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
    target: &str,
    now: i64,
) -> Result<(), Failure> {
    let order = pickup_order(tx, kind, id).await?;
    let path = format!("/orders?pickupOrder={id}&pickupKind={kind}");
    if target == "ready"
        && !crate::notification::api::notified(tx, order.creator, "order_ready", &path).await?
    {
        let mut payload = json!({"orderCode":order.name,"path":path});
        if order.faction.is_some() {
            let plan = plan(ctx, tx, &order, id).await?;
            let extra: Value = sqlx::query_scalar(
                "SELECT jsonb_strip_nulls(jsonb_build_object('event',e.name,'faction',coalesce(f.name,'General order'),
                   'collectorName',o.collector_name,'pickupLocation',p.name,'latitude',p.latitude,'longitude',p.longitude))
                 FROM orders o JOIN event_occurrences e ON e.id=o.event_occurrence_id LEFT JOIN factions f ON f.id=o.faction_id
                 LEFT JOIN storage_locations p ON p.id=o.pickup_location_id WHERE o.id=$1",
            )
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
            let fields = payload.as_object_mut().expect("object payload");
            if let Value::Object(extra) = extra {
                fields.extend(extra);
            }
            fields.insert(
                "groupCount".into(),
                json!(plan["groups"].as_array().map_or(0, Vec::len)),
            );
            if plan["pickupPointsComplete"] == json!(true) {
                fields.remove("pickupLocation");
            } else if !fields.contains_key("pickupLocation") {
                fields.remove("latitude");
                fields.remove("longitude");
            }
        }
        crate::notification::api::enqueue(
            tx,
            order.creator,
            Some(id),
            "order_ready",
            Some(format!("ready:{id}")),
            payload,
            now,
        )
        .await?;
    }
    let notice = if target == "ready" {
        "order_group_ready"
    } else {
        "order_items_assigned"
    };
    send(tx, &order, kind, id, notice, true, now).await?;
    Ok(())
}

async fn send(
    tx: &mut Transaction<'_, Postgres>,
    order: &PickupOrder,
    kind: &str,
    id: Uuid,
    notice: &str,
    once: bool,
    now: i64,
) -> Result<u64, Failure> {
    let recipients: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT u.id,count(DISTINCT (coalesce(a.value->>'groupName',i.category),
                    CASE WHEN a.value IS NULL THEN $3::uuid ELSE (a.value->>'pickupLocationId')::uuid END))
         FROM order_lines line JOIN items i ON i.id=line.item_id
         LEFT JOIN LATERAL (SELECT $2::jsonb->i.id::text value) a ON true
         JOIN app_users u ON u.id=CASE WHEN a.value IS NULL THEN i.responsible_person_id ELSE (a.value->>'responsiblePersonId')::uuid END
         WHERE line.order_id=$1 AND line.requested_quantity>0 AND u.active
           AND rust_policy_visible(i.access_policy_id,u.id,false) AND (u.role<>'faction_leader' OR $4)
           AND ($5<>'order_group_ready' OR u.id<>$6) GROUP BY u.id",
    ).bind(id).bind(&order.assignments).bind(order.default_pickup).bind(order.faction.is_some())
        .bind(notice).bind(order.creator).fetch_all(&mut **tx).await?;
    let path = format!("/orders?pickupOrder={id}&pickupKind={kind}");
    let mut count = 0;
    for (person, groups) in recipients {
        if once && crate::notification::api::notified(tx, person, notice, &path).await? {
            continue;
        }
        count += crate::notification::api::enqueue(
            tx,
            person,
            Some(id),
            notice,
            once.then(|| format!("{notice}:{path}")),
            json!({"path":path,"orderCode":order.name,"groupCount":groups}),
            now,
        )
        .await?;
    }
    Ok(count)
}

async fn emit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
    event: &str,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: &format!("{kind}_order"),
            aggregate_id: id,
            event_type: event,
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

const EVIDENCE: &str = "jsonb_build_object('id',e.id,'recordedById',e.recorded_by_id,'recordedAt',e.created_at,
    'conditionConfirmed',e.condition_confirmed,'conditionNotes',e.condition_notes,'acknowledgementObjectKey',e.acknowledgement_object_key)";
const HANDOVER: &str = "jsonb_build_object('id',h.id,'orderId',h.order_id,'handoverCode',h.handover_code,'type',h.handover_type,
    'marshalId',h.marshal_id,'collectorId',h.collector_id,'collectorName',h.collector_name,
    'locationId',h.location_id,'occurredAt',h.occurred_at,'conditionConfirmed',h.condition_confirmed,
    'acknowledgementObjectKey',h.acknowledgement_object_key,'notes',h.notes,'lines',coalesce((
        SELECT jsonb_agg(jsonb_build_object('id',d.id,'orderLineId',d.order_line_id,'itemId',i.id,'itemName',i.name,
            'assetInstanceId',d.asset_instance_id,'assetCode',a.asset_code,'quantity',d.quantity,'conditionNotes',d.condition_notes)
            ORDER BY line.line_number,d.id)
        FROM custody_handover_lines d JOIN items i ON i.id=d.item_id JOIN order_lines line ON line.id=d.order_line_id
        LEFT JOIN asset_instances a ON a.id=d.asset_instance_id WHERE d.handover_id=h.id),'[]'))";
const RECONCILIATION: &str = "jsonb_build_object('id',r.id,'orderId',r.order_id,'orderLineId',r.order_line_id,
    'itemId',i.id,'itemName',i.name,'assetInstanceId',a.id,'assetCode',a.asset_code,'outcome',r.outcome,
    'quantity',r.quantity,'conditionBefore',r.condition_before,'conditionAfter',r.condition_after,
    'recordedById',r.recorded_by,'idempotencyKey',r.idempotency_key,'notes',r.notes,'createdAt',r.created_at)";

async fn require_visible(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
    kind: Option<&str>,
) -> Result<bool, Failure> {
    let actor = ctx.actor.clone();
    let private: Option<bool> = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM order_lines l JOIN items i ON i.id=l.item_id WHERE l.order_id=o.id AND i.access_policy_id IS NOT NULL)
            OR EXISTS(SELECT 1 FROM storage_locations loc WHERE loc.id=o.pickup_location_id AND loc.access_policy_id IS NOT NULL)
         FROM orders o WHERE o.id=$1 AND ($2::text IS NULL OR o.kind=$2)
           AND (o.kind='faction' OR $3) AND inventory_resource_visible('order',o.id,$4,$5,true)",
    ).bind(id).bind(kind).bind(actor.account.role >= Role::Ash).bind(ctx.actor_id()).bind(actor.account.role == Role::Admin)
        .fetch_optional(connection).await?;
    private.ok_or(Failure::NotFound)
}

pub(crate) async fn handovers(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let sql = format!(
        "SELECT {HANDOVER} FROM custody_handovers h
        WHERE h.order_id=$1 ORDER BY h.occurred_at DESC,h.id LIMIT $2 OFFSET $3"
    );
    records(ctx, pool, id, Some(&kind), page, sql).await
}

pub(crate) async fn reconciliations(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let sql = format!(
        "SELECT {RECONCILIATION} FROM return_reconciliations r JOIN items i ON i.id=r.item_id
        LEFT JOIN asset_instances a ON a.id=r.asset_instance_id
        WHERE r.order_id=$1 ORDER BY r.created_at DESC,r.id LIMIT $2 OFFSET $3"
    );
    records(ctx, pool, id, Some(&kind), page, sql).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvidenceQuery {
    order_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn evidence_list(
    ctx: &Ctx,
    pool: &PgPool,
    query: EvidenceQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let id = query
        .order_id
        .ok_or_else(|| Failure::Invalid("orderId is required".into()))?;
    let sql = format!("SELECT jsonb_build_object('id',h.id,'code',h.handover_code,'type',h.handover_type,
        'occurredAt',h.occurred_at,'collector',h.collector_name,'evidence',coalesce((
            SELECT jsonb_agg({EVIDENCE} ORDER BY e.created_at,e.id) FROM handover_evidence e WHERE e.handover_id=h.id),'[]'))
        FROM custody_handovers h WHERE h.order_id=$1 ORDER BY h.occurred_at DESC,h.id LIMIT $2 OFFSET $3");
    records(ctx, pool, id, None, Page::new(query.page, query.size), sql).await
}

async fn records(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    kind: Option<&str>,
    page: Page,
    sql: String,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let private = require_visible(ctx, &mut tx, id, kind).await?;
    let mut rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    if private {
        for row in &mut rows {
            row["_private"] = json!(true);
        }
    }
    tx.commit().await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvidenceInput {
    command_id: Uuid,
    #[serde(default)]
    condition_confirmed: bool,
    condition_notes: String,
    acknowledgement_object_key: Option<String>,
}

pub(crate) async fn record_evidence(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: EvidenceInput,
) -> Result<Value, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let notes = validated_text(&input.condition_notes, 2000, "Condition notes")?;
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&input).expect("evidence serializes"))
    );
    let attachment = match input
        .acknowledgement_object_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        Some(key) => crate::operations::media::prepare_attachment(ctx, pool, key, "handovers")
            .await
            .map(Some),
        None => Ok(None),
    };
    let mut tx = pool.begin().await?;
    commands::lock(&mut tx, input.command_id).await?;
    let order: Uuid = sqlx::query_scalar("SELECT order_id FROM custody_handovers WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    let private = require_visible(ctx, &mut tx, order, None).await?;
    let sql = format!(
        "SELECT e.handover_id,e.recorded_by_id,e.input_hash,{EVIDENCE}
        FROM handover_evidence e WHERE e.command_id=$1"
    );
    let prior: Option<(Uuid, Uuid, String, Value)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(input.command_id)
        .fetch_optional(&mut *tx)
        .await?;
    let mut value = if let Some((handover, recorder, hash, value)) = prior {
        if handover != id || recorder != ctx.actor_id() || hash != fingerprint {
            return Err(Failure::Conflict("Command belongs to different evidence"));
        }
        value
    } else {
        let now = timestamp(&mut tx).await?;
        let sql = format!("INSERT INTO handover_evidence AS e (handover_id,recorded_by_id,condition_confirmed,
             condition_notes,command_id,input_hash,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$7) RETURNING {EVIDENCE}");
        let mut value: Value = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id)
            .bind(ctx.actor_id())
            .bind(input.condition_confirmed)
            .bind(notes)
            .bind(input.command_id)
            .bind(fingerprint)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        if let Some(attachment) = attachment? {
            let key = crate::operations::media::attach_to_record(
                ctx,
                &mut tx,
                &attachment,
                "handovers",
                id,
            )
            .await?;
            sqlx::query(
                "UPDATE handover_evidence SET acknowledgement_object_key=$2 WHERE command_id=$1",
            )
            .bind(input.command_id)
            .bind(&key)
            .execute(&mut *tx)
            .await?;
            value["acknowledgementObjectKey"] = Value::String(key);
        }
        api::record(
            &mut tx,
            api::Event {
                aggregate_type: "order",
                aggregate_id: order,
                event_type: "order.handover_evidence",
                actor: ctx.actor_id(),
                impersonator: ctx.impersonator(),
                command: Some(input.command_id),
                payload: json!({"handoverId":id}),
                occurred_at: now,
            },
        )
        .await?;
        value
    };
    if private {
        value["_private"] = json!(true);
    }
    tx.commit().await?;
    Ok(value)
}
