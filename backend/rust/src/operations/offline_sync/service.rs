use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::operations::catalog::{assemblies, item_assets, items};
use crate::operations::kernel::{Ctx, Page, output::redact, page_size};
use crate::operations::orders::{fulfilment, management, return_review};
use crate::operations::stock::{counts, damage, transfers};
use crate::operations::{kernel::Failure, stock::movements};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Action {
    idempotency_key: Uuid,
    #[serde(rename = "type")]
    kind: String,
    payload: Value,
    owner_id: Option<Uuid>,
    device_id: Option<String>,
    local_timestamp: Option<i64>,
    retry_count: Option<i32>,
    supersedes: Option<Uuid>,
    resolution_note: Option<String>,
}

/// Tenant replay is limited to private-inventory workflows; each handler still authorizes every resource.
const TENANT_ACTIONS: [&str; 5] = [
    "transaction",
    "count.submit",
    "count.recount",
    "transfer.receive",
    "return.accept",
];

struct Previous {
    user: Uuid,
    operation: String,
    payload: Value,
    status: String,
    result: Option<Value>,
    message: Option<String>,
    root: Option<Uuid>,
}

async fn previous(
    pool: &PgPool,
    command: Uuid,
    supersedes: Option<Uuid>,
) -> Result<(Option<Previous>, Option<Previous>), Failure> {
    type AuditRow = (
        Uuid,
        Uuid,
        String,
        Value,
        String,
        Option<Value>,
        Option<String>,
        Option<Uuid>,
    );
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT command_id,user_id,operation_type,payload,sync_status,server_result,conflict_message,resolution_root
         FROM sync_command_audit WHERE command_id=$1 OR command_id=$2",
    )
    .bind(command)
    .bind(supersedes)
    .fetch_all(pool)
    .await?;
    let (mut prior, mut source) = (None, None);
    for (key, user, operation, payload, status, result, message, root) in rows {
        let audit = Some(Previous {
            user,
            operation,
            payload,
            status,
            result,
            message,
            root,
        });
        if key == command {
            prior = audit;
        } else {
            source = audit;
        }
    }
    Ok((prior, source))
}

fn outcome(key: Uuid, status: &str, entity: Option<Value>, error: Option<String>) -> Value {
    json!({"idempotencyKey":key,"status":status,"entity":entity,"error":error})
}

/// Records the sync evidence of a command: payload, device, queue time and correction chain.
async fn record(
    ctx: &Ctx,
    pool: &PgPool,
    action: &Action,
    status: &str,
    result: Option<&Value>,
    message: Option<&str>,
    root: Option<Uuid>,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO sync_command_audit (id,command_id,user_id,operation_type,sync_status,payload,server_result,
           conflict_message,device_id,local_timestamp,retry_count,supersedes,resolution_note,resolution_root,
           created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,
           (extract(epoch FROM now())*1000)::bigint,(extract(epoch FROM now())*1000)::bigint)
         ON CONFLICT (command_id) DO UPDATE SET operation_type=excluded.operation_type,payload=excluded.payload,
           server_result=excluded.server_result,device_id=excluded.device_id,local_timestamp=excluded.local_timestamp,
           retry_count=excluded.retry_count,supersedes=excluded.supersedes,resolution_note=excluded.resolution_note,
           resolution_root=excluded.resolution_root,updated_at=excluded.updated_at
         WHERE sync_command_audit.user_id=excluded.user_id",
    )
    .bind(Uuid::new_v4())
    .bind(action.idempotency_key)
    .bind(ctx.actor_id())
    .bind(&action.kind)
    .bind(status)
    .bind(&action.payload)
    .bind(result)
    .bind(message)
    .bind(&action.device_id)
    .bind(action.local_timestamp)
    .bind(action.retry_count.unwrap_or(1).max(1))
    .bind(action.supersedes)
    .bind(&action.resolution_note)
    .bind(root)
    .execute(pool)
    .await?;
    Ok(())
}

async fn sync_command(ctx: &Ctx, pool: &PgPool, action: Action) -> Result<Value, Failure> {
    let key = action.idempotency_key;
    if ctx.actor.account.role == Role::Tenant && !TENANT_ACTIONS.contains(&action.kind.as_str()) {
        return Ok(outcome(
            key,
            "rejected",
            None,
            Some("Offline action is not available for tenant accounts".into()),
        ));
    }
    let (prior, source) = previous(pool, key, action.supersedes).await?;
    let mut root = None;
    if prior.as_ref().is_some_and(|prior| {
        prior.user != ctx.actor_id()
            || prior.operation != action.kind
            || prior.payload != action.payload
    }) {
        return Ok(outcome(
            key,
            "rejected",
            None,
            Some("Command ID belongs to a different actor or payload; create a correction with a new ID".into()),
        ));
    }
    if let Some(original) = action.supersedes {
        let note = action.resolution_note.as_deref().unwrap_or_default();
        let valid = source.as_ref().is_some_and(|source| {
            source.user == ctx.actor_id()
                && source.status != "applied"
                && source.operation == action.kind
        }) && !note.trim().is_empty()
            && note.chars().count() <= 2000
            && original != key;
        if !valid {
            return Ok(outcome(
                key,
                "rejected",
                None,
                Some("Correction requires your failed command and a resolution note".into()),
            ));
        }
        let correction_root = source.and_then(|source| source.root).unwrap_or(original);
        root = Some(correction_root);
        let corrected: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sync_command_audit WHERE resolution_root=$1 AND sync_status='applied')",
        )
        .bind(correction_root)
        .fetch_one(pool)
        .await?;
        if corrected {
            let message = "This command already has an applied correction";
            record(ctx, pool, &action, "conflict", None, Some(message), root).await?;
            return Ok(outcome(key, "conflict", None, Some(message.into())));
        }
    }
    if let Some(prior) = prior {
        let mut result = prior.result;
        if let (Some(Value::String(id)), "transaction") = (&result, action.kind.as_str())
            && let Ok(id) = id.parse::<Uuid>()
        {
            result = Some(movements::view(ctx, &mut *pool.acquire().await?, id).await?);
        }
        return Ok(outcome(key, &prior.status, result, prior.message));
    }
    let evidence = crate::operations::kernel::commands::SyncEvidence {
        command: key,
        operation: action.kind.clone(),
        payload: action.payload.clone(),
        device_id: action.device_id.clone(),
        local_timestamp: action.local_timestamp,
        retry_count: action.retry_count.unwrap_or(1).max(1),
        supersedes: action.supersedes,
        resolution_note: action.resolution_note.clone(),
        resolution_root: root,
    };
    let replay = ctx.replaying(evidence);
    match apply(&replay, pool, &action).await {
        Ok(entity) => {
            // Commands that do not keep an idempotency record of their own get one now.
            if previous(pool, key, None).await?.0.is_none() {
                record(ctx, pool, &action, "applied", Some(&entity), None, root).await?;
            }
            Ok(outcome(key, "applied", Some(entity), None))
        }
        Err(error @ (Failure::Database(_) | Failure::Unavailable(_))) => Err(error),
        Err(error) => {
            let (status, message) = error.response_parts();
            let status = if status.as_u16() == 409 {
                "conflict"
            } else {
                "rejected"
            };
            record(ctx, pool, &action, status, None, Some(&message), root).await?;
            Ok(outcome(key, status, None, Some(message)))
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Batch {
    actions: Vec<Action>,
}

pub(crate) async fn sync(ctx: &Ctx, pool: &PgPool, batch: Batch) -> Result<Value, Failure> {
    if !(1..=100).contains(&batch.actions.len()) {
        return Err(Failure::Invalid("Send 1 to 100 commands per batch".into()));
    }
    let mut results = Vec::with_capacity(batch.actions.len());
    for action in batch.actions {
        results.push(sync_command(ctx, pool, action).await?);
    }
    // Entities carry the internal private marker; `resource` turns it into the response header.
    Ok(json!({"results":results}))
}

fn payload_uuid(payload: &Value, key: &str) -> Result<Uuid, Failure> {
    let value = payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Failure::Invalid(format!(
                "Missing required property in sync action payload: {key}"
            ))
        })?;
    value
        .parse()
        .map_err(|_| Failure::Invalid(format!("Invalid UUID format for property '{key}': {value}")))
}

fn input(payload: &Value) -> Result<Value, Failure> {
    payload
        .get("input")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| Failure::Invalid("Action input is required".into()))
}

async fn order_kind(pool: &PgPool, order: Uuid) -> Result<String, Failure> {
    sqlx::query_scalar("SELECT kind FROM orders WHERE id=$1")
        .bind(order)
        .fetch_optional(pool)
        .await?
        .ok_or(Failure::NotFound)
}

/// The sync outcome of a replayed command's failure, as the REST API would report it to the device:
/// conflicts and missing records keep their meaning; anything else rejects the command with its message.
fn replay_failure(error: Failure) -> Failure {
    let (status, message) = match error {
        Failure::Validation(_) => (400, "Validation failed".to_string()),
        other => {
            let (status, message) = other.response_parts();
            (status.as_u16(), message)
        }
    };
    match status {
        409 => Failure::ConflictText(message),
        404 => Failure::NotFound,
        500..=599 => Failure::Invalid("Unexpected sync command failure".into()),
        _ => Failure::Invalid(message),
    }
}

/// Runs the online command as the caller; its failure becomes the command's sync outcome.
async fn replay<T, R, F>(body: &Value, command: impl FnOnce(T) -> F) -> Result<Value, Failure>
where
    T: serde::de::DeserializeOwned,
    R: serde::Serialize,
    F: std::future::Future<Output = Result<R, Failure>>,
{
    // Quarkus reports an action input that does not bind to the command's fields with one fixed message.
    let input = serde_json::from_value(body.clone())
        .map_err(|_| Failure::Invalid("Invalid action input fields".into()))?;
    command(input)
        .await
        .map(|result| json!(result))
        .map_err(replay_failure)
}

async fn apply(ctx: &Ctx, pool: &PgPool, action: &Action) -> Result<Value, Failure> {
    if action.owner_id.is_some_and(|owner| owner != ctx.actor_id()) {
        return Err(Failure::Forbidden(
            "The command was queued under another account",
        ));
    }
    if action.idempotency_key.is_nil() {
        return Err(Failure::Invalid("A command ID is required".into()));
    }
    match action.kind.as_str() {
        "transaction" => {
            let mut input: movements::Input = serde_json::from_value(action.payload.clone())
                .map_err(|_| Failure::Invalid("Invalid stock movement payload".into()))?;
            input.idempotency_key = Some(action.idempotency_key);
            movements::execute(ctx, pool, input, action.owner_id.is_some()).await
        }
        "member.return" => {
            let mut input = action.payload.clone();
            input["commandId"] = json!(action.idempotency_key);
            crate::operations::members::submit_return_value(ctx, pool, input).await
        }
        "count.submit" | "count.recount" => {
            let count = payload_uuid(&action.payload, "countId")?;
            let step = if action.kind == "count.submit" {
                "submit"
            } else {
                "recount"
            };
            let body = input(&action.payload)?;
            if step == "submit" {
                replay(&body, |input| counts::submit(ctx, pool, count, input)).await
            } else {
                replay(&body, |input| counts::recount(ctx, pool, count, input)).await
            }
        }
        "transfer.receive" => {
            let transfer = payload_uuid(&action.payload, "transferId")?;
            let mut body = input(&action.payload)?;
            body["idempotencyKey"] = json!(action.idempotency_key);
            replay(&body, |input| {
                transfers::receive(ctx, pool, transfer, input)
            })
            .await
        }
        "return.accept" => {
            let id = payload_uuid(&action.payload, "returnId")?;
            replay(&input(&action.payload)?, |input| {
                return_review::acknowledge(ctx, pool, id, Ok(input))
            })
            .await
        }
        "order.create" => {
            let kind = match action.payload.get("kind").and_then(Value::as_str) {
                Some(kind @ ("general" | "faction")) => kind,
                _ => return Err(Failure::Invalid("Unknown order kind".into())),
            };
            let mut body = action.payload.clone();
            if let Some(fields) = body.as_object_mut() {
                fields.remove("kind");
            }
            body["idempotencyKey"] = json!(action.idempotency_key);
            replay(&body, |input| {
                management::create(ctx, pool, kind.to_string(), input)
            })
            .await
        }
        "order.prepare" | "order.return" => {
            let order = payload_uuid(&action.payload, "orderId")?;
            let kind = order_kind(pool, order).await?;
            let mut body = input(&action.payload).map_err(|_| {
                Failure::Invalid(format!(
                    "Missing required property 'input' in {} payload",
                    action.kind
                ))
            })?;
            body["idempotencyKey"] = json!(action.idempotency_key);
            let step = if action.kind == "order.prepare" {
                "prepare"
            } else {
                "return"
            };
            if step == "prepare" {
                replay(&body, |input| {
                    management::prepare(ctx, pool, (kind, order), input)
                })
                .await
            } else {
                replay(&body, |input| {
                    management::reconcile(ctx, pool, (kind, order), input)
                })
                .await
            }
        }
        "order.transition" => {
            let order = payload_uuid(&action.payload, "orderId")?;
            let raw = action
                .payload
                .get("status")
                .and_then(Value::as_str)
                .filter(|status| !status.trim().is_empty())
                .ok_or_else(|| {
                    Failure::Invalid(
                        "Missing required property 'status' in order.transition payload".into(),
                    )
                })?;
            let status = raw.trim();
            if !fulfilment::known_status(status) {
                return Err(Failure::Invalid(format!("Invalid order status: {raw}")));
            }
            let kind = order_kind(pool, order).await?;
            let mut body = action.payload.clone();
            if let Some(fields) = body.as_object_mut() {
                fields.remove("orderId");
                fields.remove("status");
            }
            body["idempotencyKey"] = json!(action.idempotency_key);
            replay(&body, |input| {
                management::transition(ctx, pool, (kind, order, status.to_string()), input)
            })
            .await
        }
        "damage.create" => {
            let mut body = action.payload.clone();
            body["idempotencyKey"] = json!(action.idempotency_key);
            replay(&body, |input| damage::create(ctx, pool, input)).await
        }
        other => Err(Failure::Invalid(format!(
            "Unsupported offline action type: {other}"
        ))),
    }
}

#[derive(Deserialize)]
pub(crate) struct AuditQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    status: Option<String>,
}

pub(crate) async fn audit(
    ctx: &Ctx,
    pool: &PgPool,
    query: AuditQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::Admin)?;
    audit_rows(pool, query, None).await
}

pub(crate) async fn my_audit(
    ctx: &Ctx,
    pool: &PgPool,
    query: AuditQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    audit_rows(pool, query, Some(ctx.actor_id())).await
}

async fn audit_rows(
    pool: &PgPool,
    query: AuditQuery,
    owner: Option<Uuid>,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let sql=format!("SELECT {AUDIT_VIEW} FROM sync_command_audit s WHERE ($1::uuid IS NULL OR s.user_id=$1)
        AND ($2::text IS NULL OR s.sync_status=$2) ORDER BY s.created_at DESC,s.id LIMIT $3 OFFSET $4");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(owner)
        .bind(query.status)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

const AUDIT_VIEW: &str = "jsonb_build_object('id',s.id,'commandId',s.command_id,'supersedes',s.supersedes,
    'resolutionNote',s.resolution_note,'userId',s.user_id,'deviceId',s.device_id,'operationType',s.operation_type,
    'payload',s.payload,'localTimestamp',s.local_timestamp,'syncStatus',s.sync_status,'retryCount',s.retry_count,
    'serverResult',s.server_result,'conflictMessage',s.conflict_message,'createdAt',s.created_at,'updatedAt',s.updated_at)";

fn payload_id(payload: &Value, key: &str) -> Option<Uuid> {
    payload.get(key)?.as_str()?.trim().parse().ok()
}

/// A projection as the API returns it, or none when it is missing or hidden from the caller.
fn found(result: Result<Value, Failure>) -> Option<Value> {
    result.ok().map(|value| redact(value).0)
}

async fn item_assets(ctx: &Ctx, pool: &PgPool, item: Uuid) -> Option<Value> {
    found(
        item_assets::for_item(ctx, pool, item, Page::new(0, page_size()))
            .await
            .map(|page| Value::Array(page.rows)),
    )
}

/// The server's current view of the records a queued command touches, for resolving a sync issue.
pub(crate) async fn context(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    let sql = format!(
        "SELECT {AUDIT_VIEW} FROM sync_command_audit s WHERE s.command_id=$1 AND s.user_id=$2"
    );
    let command: Value = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(pool)
        .await?
        .ok_or(Failure::NotFound)?;
    let checked: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(pool)
            .await?;
    let payload = command["payload"].clone();
    let mut result = serde_json::Map::new();
    result.insert("command".into(), command);
    result.insert("checkedAt".into(), json!(checked));
    if let Some(order) = payload_id(&payload, "orderId") {
        let detail = match found(management::read(ctx, pool, ("faction".into(), order)).await) {
            Some(detail) => Some(detail),
            None => found(management::read(ctx, pool, ("general".into(), order)).await),
        };
        result.insert("order".into(), detail.unwrap_or(Value::Null));
    }
    if let Some(item) = payload_id(&payload, "itemId") {
        result.insert(
            "item".into(),
            found(items::item(ctx, pool, item).await).unwrap_or(Value::Null),
        );
        if payload
            .get("assetInstanceId")
            .is_some_and(|value| !value.is_null())
        {
            result.insert(
                "assets".into(),
                item_assets(ctx, pool, item).await.unwrap_or(json!([])),
            );
        }
    }
    if let Some(assembly) = payload_id(&payload, "assemblyId") {
        result.insert(
            "assembly".into(),
            found(assemblies::read(ctx, pool, assembly).await).unwrap_or(Value::Null),
        );
    }
    if let Some(requested) = payload
        .get("requestedQuantities")
        .and_then(Value::as_object)
    {
        let mut items = Vec::new();
        for key in requested.keys() {
            items.push(match key.parse() {
                Ok(id) => found(items::item(ctx, pool, id).await).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            });
        }
        result.insert("requestedItems".into(), Value::Array(items));
    }
    if let Some(prepared) = payload
        .pointer("/input/preparedQuantities")
        .and_then(Value::as_object)
    {
        let (mut items, mut assets) = (Vec::new(), Vec::new());
        for key in prepared.keys() {
            items.push(match key.parse() {
                Ok(id) => found(items::item(ctx, pool, id).await).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            });
            if let Ok(id) = key.parse()
                && let Some(Value::Array(rows)) = item_assets(ctx, pool, id).await
            {
                assets.extend(rows);
            }
        }
        result.insert("requestedItems".into(), Value::Array(items));
        result.insert("assets".into(), Value::Array(assets));
    }
    Ok(Value::Object(result))
}
