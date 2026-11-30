pub(crate) use super::outbox;

use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(crate) struct Event<'a> {
    pub(crate) aggregate_type: &'a str,
    pub(crate) aggregate_id: Uuid,
    pub(crate) event_type: &'a str,
    pub(crate) actor: Uuid,
    /// The signed-in administrator when `actor` was impersonated.
    pub(crate) impersonator: Option<Uuid>,
    pub(crate) command: Option<Uuid>,
    pub(crate) payload: Value,
    pub(crate) occurred_at: i64,
}

pub(crate) async fn record(
    transaction: &mut Transaction<'_, Postgres>,
    event: Event<'_>,
) -> Result<(), sqlx::Error> {
    let actor = Some(event.actor);
    insert(transaction, event, actor).await
}

/// An event no account caused, such as a clock-driven availability change (no actor).
pub(crate) async fn record_system(
    transaction: &mut Transaction<'_, Postgres>,
    aggregate_type: &str,
    aggregate_id: Uuid,
    event_type: &str,
    payload: Value,
    occurred_at: i64,
) -> Result<(), sqlx::Error> {
    let event = Event {
        aggregate_type,
        aggregate_id,
        event_type,
        actor: Uuid::nil(),
        impersonator: None,
        command: None,
        payload,
        occurred_at,
    };
    insert(transaction, event, None).await
}

async fn insert(
    transaction: &mut Transaction<'_, Postgres>,
    event: Event<'_>,
    actor: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let revision: i64 = sqlx::query_scalar(
        "INSERT INTO integration_aggregate_sequences (aggregate_type, aggregate_id, revision)
         VALUES ($1, $2, 1)
         ON CONFLICT (aggregate_type, aggregate_id) DO UPDATE
         SET revision = integration_aggregate_sequences.revision + 1
         RETURNING revision",
    )
    .bind(event.aggregate_type)
    .bind(event.aggregate_id)
    .fetch_one(&mut **transaction)
    .await?;

    sqlx::query(
        "INSERT INTO domain_event_outbox
            (id, event_id, aggregate_type, aggregate_id, aggregate_revision, event_type,
             actor_id, impersonator_id, idempotency_key, payload, trace_context, status, attempt_count,
             occurred_at, available_at, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $11, $8, $9, '{}', 'pending', 0, $10, $10, $10, $10)",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(event.aggregate_type)
    .bind(event.aggregate_id)
    .bind(revision)
    .bind(event.event_type)
    .bind(actor)
    .bind(event.command)
    .bind(event.payload)
    .bind(event.occurred_at)
    .bind(event.impersonator)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

pub(crate) async fn user_audit(
    pool: &sqlx::PgPool,
    account: Uuid,
    limit: i64,
    offset: i64,
) -> Result<Vec<(Uuid, Option<Uuid>, i64, Value)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT event_id,actor_id,occurred_at,payload FROM domain_event_outbox
         WHERE aggregate_type='user' AND aggregate_id=$1
           AND event_type='user.changed' ORDER BY aggregate_revision DESC
         LIMIT $2 OFFSET $3",
    )
    .bind(account)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}
