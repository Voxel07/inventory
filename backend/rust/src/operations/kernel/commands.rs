use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqlx::{Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;

/// Offline-replay evidence for the command being executed; `record` stores it with the command.
#[derive(Clone)]
pub(crate) struct SyncEvidence {
    pub(crate) command: Uuid,
    /// The queued action type (`transfer.receive`), which the sync audit and replay checks use.
    pub(crate) operation: String,
    pub(crate) payload: Value,
    pub(crate) device_id: Option<String>,
    pub(crate) local_timestamp: Option<i64>,
    pub(crate) retry_count: i32,
    pub(crate) supersedes: Option<Uuid>,
    pub(crate) resolution_note: Option<String>,
    pub(crate) resolution_root: Option<Uuid>,
}

pub(crate) async fn lock(
    transaction: &mut Transaction<'_, Postgres>,
    command: Uuid,
) -> Result<(), Failure> {
    if command.is_nil() {
        return Err(Failure::Invalid("A non-nil command ID is required".into()));
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(command.to_string())
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(crate) async fn result<T: DeserializeOwned>(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    command: Uuid,
    kind: &str,
    payload: &Value,
) -> Result<Option<T>, Failure> {
    let prior: Option<(Uuid, String, Value, Option<Value>)> = sqlx::query_as(
        "SELECT user_id, operation_type, payload, result FROM rust_command_results WHERE command_id = $1",
    )
    .bind(command).fetch_optional(&mut **transaction).await?;
    let Some((actor, operation, previous, result)) = prior else {
        return Ok(None);
    };
    if actor != ctx.actor_id() || operation != kind || &previous != payload {
        return Err(Failure::Conflict(
            "Command ID already belongs to another operation",
        ));
    }
    let result = serde_json::from_value(result.unwrap_or(Value::Null))
        .map_err(|error| Failure::Database(sqlx::Error::Decode(Box::new(error))))?;
    Ok(Some(result))
}

pub(crate) async fn record<T: Serialize + Sync>(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    command: Uuid,
    kind: &str,
    payload: Value,
    result: &T,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rust_command_results (command_id, user_id, operation_type, payload, result, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(command)
    .bind(ctx.actor_id())
    .bind(kind)
    .bind(&payload)
    .bind(Json(result))
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    // Offline replays are also audited with their device evidence, in the same transaction.
    let Some(evidence) = ctx
        .sync
        .as_deref()
        .filter(|evidence| evidence.command == command)
    else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO sync_command_audit
            (id, command_id, user_id, operation_type, sync_status, payload, server_result,
             retry_count, created_at, updated_at, device_id, local_timestamp, supersedes, resolution_note,
             resolution_root)
         VALUES ($1, $2, $3, $4, 'applied', $5, $6, $7, $8, $8, $9, $10, $11, $12, $13)",
    )
    .bind(Uuid::new_v4())
    .bind(command)
    .bind(ctx.actor_id())
    .bind(&evidence.operation)
    .bind(&evidence.payload)
    .bind(Json(result))
    .bind(evidence.retry_count)
    .bind(now)
    .bind(&evidence.device_id)
    .bind(evidence.local_timestamp)
    .bind(evidence.supersedes)
    .bind(&evidence.resolution_note)
    .bind(evidence.resolution_root)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}
