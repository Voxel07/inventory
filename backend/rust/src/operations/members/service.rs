//! Member self-service: own custody, kept storage, requests to the warehouse and personal returns.

use crate::operations::contracts::{ReturnReportInput, Role};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    kernel::Failure, kernel::commands, kernel::timestamp, orders::return_review, stock::custody,
};

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

/// The actor's custody; serialized faction-order units are listed per handed-over asset.
async fn custody_rows(ctx: &Ctx, connection: &mut PgConnection) -> Result<Vec<Value>, Failure> {
    let balances = custody::balances(ctx, &mut *connection, Some(ctx.actor_id())).await?;
    let mut rows = Vec::new();
    for balance in balances {
        let item = uuid(&balance["itemId"]).unwrap_or_default();
        if let Some(asset) = uuid(&balance["assetInstanceId"]) {
            let code: Option<String> =
                sqlx::query_scalar("SELECT asset_code FROM asset_instances WHERE id=$1")
                    .bind(asset)
                    .fetch_optional(&mut *connection)
                    .await?;
            let mut row = balance;
            row["name"] = json!(format!(
                "{} · {}",
                row["name"].as_str().unwrap_or_default(),
                code.unwrap_or_default()
            ));
            rows.push(row);
            continue;
        }
        let serialized: bool =
            sqlx::query_scalar("SELECT tracking_mode='serialized' FROM items WHERE id=$1")
                .bind(item)
                .fetch_one(&mut *connection)
                .await?;
        let order = uuid(&balance["orderId"]);
        if balance["orderKind"] != "faction" || !serialized || order.is_none() {
            rows.push(balance);
            continue;
        }
        let assets: Vec<(Uuid, String, i64)> = sqlx::query_as(
            "SELECT DISTINCT ON (a.id) a.id,a.asset_code,coalesce((SELECT sum(r.quantity) FROM return_submissions r
                WHERE r.order_id=h.order_id AND r.asset_instance_id=a.id AND r.status='pending'),0)::bigint
             FROM custody_handover_lines l JOIN custody_handovers h ON h.id=l.handover_id
             JOIN asset_instances a ON a.id=l.asset_instance_id
             WHERE h.order_id=$1 AND l.item_id=$2 AND h.handover_type='checkout'
               AND NOT EXISTS (SELECT 1 FROM return_reconciliations r WHERE r.order_id=h.order_id
                 AND r.asset_instance_id=a.id AND r.outcome<>'missing')
             ORDER BY a.id",
        )
        .bind(order)
        .bind(item)
        .fetch_all(&mut *connection)
        .await?;
        for (asset, code, pending) in assets {
            let mut row = balance.clone();
            row["key"] = json!(format!(
                "{}:{asset}",
                balance["key"].as_str().unwrap_or_default()
            ));
            row["name"] = json!(format!(
                "{} · {code}",
                balance["name"].as_str().unwrap_or_default()
            ));
            row["checkedOut"] = json!(1);
            row["pendingQuantity"] = json!(pending);
            row["assetInstanceId"] = json!(asset);
            rows.push(row);
        }
    }
    Ok(rows)
}

pub(crate) async fn custody(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    let rows = custody_rows(ctx, &mut *pool.acquire().await?).await?;
    Ok(Value::Array(rows))
}

/// Stock and assets in places the actor keeps.
async fn stored(ctx: &Ctx, connection: &mut PgConnection) -> Result<Vec<Value>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object('itemId',i.id,'name',i.name,'locationId',l.id,'location',l.name,
            'assetId',null,'assetCode',null,'quantity',p.quantity_on_hand)
         FROM inventory_positions p JOIN items i ON i.id=p.item_id JOIN storage_locations l ON l.id=p.location_id
         WHERE l.keeper_user_id=$1 AND l.active AND p.quantity_on_hand>0
         UNION ALL
         SELECT jsonb_build_object('itemId',i.id,'name',i.name,'locationId',l.id,'location',l.name,
            'assetId',a.id,'assetCode',a.asset_code,'quantity',1)
         FROM asset_instances a JOIN items i ON i.id=a.item_id JOIN storage_locations l ON l.id=a.current_location_id
         WHERE l.keeper_user_id=$1 AND l.active AND a.active",
    )
    .bind(ctx.actor_id())
    .fetch_all(connection)
    .await?)
}

pub(crate) async fn storage(ctx: &Ctx, pool: &PgPool) -> Result<Vec<Value>, Failure> {
    stored(ctx, &mut *pool.acquire().await?).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Assignment {
    user_id: Option<Uuid>,
}

pub(crate) async fn assign(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Assignment,
) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM storage_locations WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,true) FOR UPDATE",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    if let Some(user) = input.user_id {
        let eligible: Option<bool> = sqlx::query_scalar(
            "SELECT active AND role IN ('faction_leader','ash','warehouse_crew','admin') FROM app_users WHERE id=$1",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        if eligible != Some(true) {
            return Err(Failure::Invalid("Choose a contributor account".into()));
        }
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE storage_locations SET keeper_user_id=$2,updated_at=$3 WHERE id=$1")
        .bind(id)
        .bind(input.user_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "storage_location",
            aggregate_id: id,
            event_type: "location.keeper_assigned",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"userId":input.user_id.map(|user| user.to_string()).unwrap_or_default()}),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

const REQUEST_VIEW: &str = "jsonb_build_object('id',r.id,'itemId',i.id,'item',i.name,'requester',u.name,'kind',r.kind,
    'quantity',r.quantity,'notes',r.notes,'status',r.status,'response',r.response,'createdAt',r.created_at,
    'revision',r.revision,'assetId',r.asset_id,'locationId',r.location_id,'damageReportId',r.damage_report_id)
    FROM member_requests r JOIN items i ON i.id=r.item_id JOIN app_users u ON u.id=r.requester_id";

async fn request_view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {REQUEST_VIEW} WHERE r.id=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

pub(crate) async fn requests(
    ctx: &Ctx,
    pool: &PgPool,
    page: crate::operations::kernel::Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let (limit, offset) = page.bounds()?;
    let staff = ctx.actor.account.role >= Role::WarehouseCrew;
    let sql = format!(
        "SELECT {REQUEST_VIEW}
         LEFT JOIN storage_locations l ON l.id=r.location_id
         WHERE ($2 OR r.requester_id=$1) AND rust_policy_visible(i.access_policy_id,$1,false)
           AND (l.id IS NULL OR rust_policy_visible(l.access_policy_id,$1,false))
         ORDER BY r.created_at DESC,r.id DESC LIMIT $3 OFFSET $4"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(staff)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestInput {
    item_id: Option<Uuid>,
    asset_id: Option<Uuid>,
    location_id: Option<Uuid>,
    kind: Option<String>,
    #[serde(default)]
    quantity: i32,
    notes: Option<String>,
    command_id: Option<Uuid>,
    severity: Option<String>,
}

fn required_text(value: Option<&str>, field: &str, max: usize) -> Result<String, Failure> {
    let text = value.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(Failure::Validation(format!("{field}: must not be blank")));
    }
    if text.chars().count() > max {
        return Err(Failure::Validation(format!(
            "{field}: must be at most {max} characters"
        )));
    }
    Ok(text.trim().to_string())
}

async fn prior_request(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    command: Uuid,
) -> Result<Option<Value>, Failure> {
    let prior: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id,requester_id FROM member_requests WHERE command_id=$1")
            .bind(command)
            .fetch_optional(&mut **tx)
            .await?;
    match prior {
        Some((_, requester)) if requester != ctx.actor_id() => {
            Err(Failure::Conflict("Command already used"))
        }
        Some((id, _)) => Ok(Some(request_view(tx, id).await?)),
        None => Ok(None),
    }
}

pub(crate) async fn request(
    ctx: &Ctx,
    pool: &PgPool,
    input: RequestInput,
) -> Result<Value, Failure> {
    let (Some(item), Some(command)) = (input.item_id, input.command_id) else {
        return Err(Failure::Validation(
            "itemId, commandId: must not be null".into(),
        ));
    };
    let kind = required_text(input.kind.as_deref(), "kind", 255)?;
    if input.quantity < 1 {
        return Err(Failure::Validation(
            "quantity: must be greater than or equal to 1".into(),
        ));
    }
    let notes = required_text(input.notes.as_deref(), "notes", 2000)?;
    ctx.actor.require(Role::FactionLeader)?;
    let mut tx = pool.begin().await?;
    commands::lock(&mut tx, command).await?;
    if let Some(prior) = prior_request(ctx, &mut tx, command).await? {
        return Ok(prior);
    }
    let (name, private): (String, bool) = sqlx::query_as(
        "SELECT name,access_policy_id IS NOT NULL FROM items WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE",
    )
    .bind(item)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    if !matches!(kind.as_str(), "damage" | "pickup") {
        return Err(Failure::Invalid("Choose damage or pickup".into()));
    }
    let kept = stored(ctx, &mut tx).await?.iter().any(|row| {
        uuid(&row["itemId"]) == Some(item)
            && uuid(&row["locationId"]) == input.location_id
            && uuid(&row["assetId"]) == input.asset_id
            && row["quantity"].as_i64().unwrap_or(0) >= i64::from(input.quantity)
    });
    let held = if input.location_id.is_some() {
        None
    } else {
        custody_rows(ctx, &mut tx).await?.into_iter().find(|row| {
            uuid(&row["itemId"]) == Some(item)
                && uuid(&row["assetInstanceId"]) == input.asset_id
                && row["checkedOut"].as_i64().unwrap_or(0) >= i64::from(input.quantity)
        })
    };
    if !kept && held.is_none() {
        return Err(Failure::Forbidden(
            "Equipment must be in your custody or explicitly assigned storage",
        ));
    }
    let now = timestamp(&mut tx).await?;
    let mut damage = None;
    if kind == "damage"
        && let Some(asset) = input.asset_id
    {
        let Some(severity) = input.severity.as_deref() else {
            return Err(Failure::Invalid("Choose the damage severity".into()));
        };
        if !matches!(
            severity,
            "low" | "medium" | "high" | "critical" | "total_loss"
        ) {
            return Err(Failure::Validation("severity: invalid value".into()));
        }
        let updated = sqlx::query(
            "UPDATE asset_instances SET condition_status='damaged',
               availability_status=CASE WHEN availability_status IN ('available','damaged') THEN 'damaged' ELSE availability_status END,
               version=version+1,updated_at=$3 WHERE id=$1 AND item_id=$2 AND active",
        )
        .bind(asset)
        .bind(item)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(Failure::Invalid(
                "Asset does not belong to the damaged item".into(),
            ));
        }
        let report = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO damage_reports (id,item_id,asset_instance_id,order_id,reporter_id,quantity,repaired_quantity,
               written_off_quantity,safety_impact,description,severity,status,idempotency_key,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$5,1,0,0,false,$6,$7,'reported',$8,$9,$9)",
        )
        .bind(report)
        .bind(item)
        .bind(asset)
        .bind(held.as_ref().and_then(|row| uuid(&row["orderId"])))
        .bind(ctx.actor_id())
        .bind(&notes)
        .bind(severity)
        .bind(command)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        api::record(
            &mut tx,
            api::Event {
                aggregate_type: "damage_report",
                aggregate_id: report,
                event_type: "damage.reported",
                actor: ctx.actor_id(),
                impersonator: ctx.impersonator(),
                command: Some(command),
                payload: json!({"itemId":item.to_string(),"quantity":1}),
                occurred_at: now,
            },
        )
        .await?;
        damage = Some(report);
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO member_requests (id,created_at,updated_at,requester_id,item_id,asset_id,location_id,
           damage_report_id,kind,quantity,notes,status,command_id)
         VALUES ($1,$2,$2,$3,$4,$5,$6,$7,$8,$9,$10,'open',$11)",
    )
    .bind(id)
    .bind(now)
    .bind(ctx.actor_id())
    .bind(item)
    .bind(input.asset_id)
    .bind(input.location_id)
    .bind(damage)
    .bind(&kind)
    .bind(input.quantity)
    .bind(&notes)
    .bind(command)
    .execute(&mut *tx)
    .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "member_request",
            aggregate_id: id,
            event_type: "member_request.created",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: Some(command),
            payload: json!({"kind":kind,"itemId":item.to_string()}),
            occurred_at: now,
        },
    )
    .await?;
    if private {
        crate::operations::orders::fulfilment::notify_item_owners(
            ctx,
            &mut tx,
            &[(item, name)],
            &format!("{kind}_request"),
            &id.to_string(),
            "",
            now,
        )
        .await?;
    }
    let view = request_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Decision {
    revision: Option<i64>,
    response: Option<String>,
    #[serde(default)]
    resolved: bool,
}

pub(crate) async fn decide(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Decision,
) -> Result<Value, Failure> {
    let Some(revision) = input.revision else {
        return Err(Failure::Validation("revision: must not be null".into()));
    };
    let response = required_text(input.response.as_deref(), "response", 2000)?;
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    let (current, status): (i64, String) = sqlx::query_as(
        "SELECT r.revision,r.status FROM member_requests r JOIN items i ON i.id=r.item_id
         WHERE r.id=$1 AND rust_policy_visible(i.access_policy_id,$2,false) FOR UPDATE OF r",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    if current != revision || status == "resolved" {
        return Err(Failure::Conflict("Request changed; reload"));
    }
    let status = if input.resolved {
        "resolved"
    } else {
        "coordinating"
    };
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE member_requests SET response=$2,status=$3,handled_by_id=$4,handled_at=$5,updated_at=$5,
           revision=revision+1 WHERE id=$1",
    )
    .bind(id)
    .bind(&response)
    .bind(status)
    .bind(ctx.actor_id())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "member_request",
            aggregate_id: id,
            event_type: "member_request.responded",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"response":response,"status":status}),
            occurred_at: now,
        },
    )
    .await?;
    let view = request_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReturnInput {
    custody_key: Option<String>,
    #[serde(default)]
    quantity: i32,
    asset_id: Option<Uuid>,
    notes: Option<String>,
    command_id: Option<Uuid>,
}

pub(crate) async fn submit_return(
    ctx: &Ctx,
    pool: &PgPool,
    input: ReturnInput,
) -> Result<Value, Failure> {
    personal_return(ctx, pool, input).await
}

/// The `member.return` offline command.
pub(crate) async fn submit_return_value(
    ctx: &Ctx,
    pool: &PgPool,
    input: Value,
) -> Result<Value, Failure> {
    let input: ReturnInput = serde_json::from_value(input)
        .map_err(|_| Failure::Invalid("Invalid action input fields".into()))?;
    personal_return(ctx, pool, input).await
}

async fn personal_return(ctx: &Ctx, pool: &PgPool, input: ReturnInput) -> Result<Value, Failure> {
    let key = required_text(input.custody_key.as_deref(), "custodyKey", 255)?;
    let Some(command) = input.command_id else {
        return Err(Failure::Validation("commandId: must not be null".into()));
    };
    if input.quantity < 1 {
        return Err(Failure::Validation(
            "quantity: must be greater than or equal to 1".into(),
        ));
    }
    ctx.actor.require(Role::FactionLeader)?;
    {
        let mut tx = pool.begin().await?;
        commands::lock(&mut tx, command).await?;
        let prior: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id,returned_for_user_id FROM return_submissions WHERE member_command_id=$1",
        )
        .bind(command)
        .fetch_optional(&mut *tx)
        .await?;
        match prior {
            Some((_, owner)) if owner != ctx.actor_id() => {
                return Err(Failure::Conflict("Command already used"));
            }
            Some((id, _)) => return Ok(json!({"id":id})),
            None => {}
        }
    }
    let row = custody_rows(ctx, &mut *pool.acquire().await?)
        .await?
        .into_iter()
        .find(|row| row["key"].as_str() == Some(key.as_str()))
        .ok_or(Failure::NotFound)?;
    let outstanding =
        row["checkedOut"].as_i64().unwrap_or(0) - row["pendingQuantity"].as_i64().unwrap_or(0);
    if i64::from(input.quantity) > outstanding {
        return Err(Failure::Conflict(
            "Quantity already submitted or no longer outstanding",
        ));
    }
    let report = ReturnReportInput {
        item_id: uuid(&row["itemId"]).unwrap_or_default(),
        quantity: input.quantity,
        asset_instance_id: uuid(&row["assetInstanceId"]).or(input.asset_id),
        returned_for_user_id: Some(ctx.actor_id()),
        order_id: uuid(&row["orderId"]),
        placement_image: None,
        notes: input.notes,
        event_occurrence_id: uuid(&row["eventOccurrenceId"]),
    };
    let (id, _) = return_review::submit(ctx, pool, report, Some(command)).await?;
    Ok(json!({"id":id}))
}
