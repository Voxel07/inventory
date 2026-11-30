//! At-least-once outbox dispatch to SSE subscribers, operator dead-letter handling, and the durable consumer
//! feed. Consumers must deduplicate by `eventId`. With `EVENT_BACKEND=redis` every node publishes dispatched
//! events to the shared `ash-inventory-events` channel (Valkey/Redis, `REDIS_URL`) and streams what any node
//! published; delivery is local first and deduplicated by `eventId`, the same protocol as the Quarkus nodes.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use futures_util::StreamExt;

use redis::AsyncCommands;

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

const MAX_ATTEMPTS: i32 = 10;

fn channel() -> &'static broadcast::Sender<Value> {
    static CHANNEL: OnceLock<broadcast::Sender<Value>> = OnceLock::new();
    CHANNEL.get_or_init(|| broadcast::channel(1024).0)
}

/// Every dispatched event, as `{type,timestamp,...payload,eventId,aggregateType,aggregateId,...}`.
pub(crate) fn subscribe() -> broadcast::Receiver<Value> {
    // The shared subscription starts with the node's first stream client.
    static LISTENING: OnceLock<()> = OnceLock::new();
    LISTENING.get_or_init(listen);
    channel().subscribe()
}

const REDIS_CHANNEL: &str = "ash-inventory-events";

fn redis_client() -> Option<&'static redis::Client> {
    static CLIENT: OnceLock<Option<redis::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let backend = std::env::var("EVENT_BACKEND").unwrap_or_default();
            if !backend.trim().eq_ignore_ascii_case("redis") {
                return None;
            }
            let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
            match redis::Client::open(url.trim()) {
                Ok(client) => Some(client),
                Err(error) => {
                    tracing::warn!(kind = ?error.kind(), "EVENT_BACKEND=redis but REDIS_URL is invalid; events stay on this node");
                    None
                }
            }
        })
        .as_ref()
}

/// Streams an event to this node's subscribers once per `eventId`.
fn deliver(message: Value) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    if let Some(id) = message.get("eventId").and_then(Value::as_str) {
        let mut seen = SEEN
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if seen.len() >= 10_000 {
            seen.clear();
        }
        if !seen.insert(id.to_string()) {
            return;
        }
    }
    // No subscribers is not a failure: the event is still published for the record and the feed.
    let _ = channel().send(message);
}

/// Delivers locally, then to the other nodes; a failed shared publication keeps the event for retry.
async fn publish(message: Value) -> Result<(), String> {
    let encoded = message.to_string();
    deliver(message);
    let Some(client) = redis_client() else {
        return Ok(());
    };
    static CONNECTION: tokio::sync::Mutex<Option<redis::aio::MultiplexedConnection>> =
        tokio::sync::Mutex::const_new(None);
    let connection_error =
        |error: redis::RedisError| format!("Redis event publication failed ({:?})", error.kind());
    let mut cached = CONNECTION.lock().await;
    // Keep the connection only after a successful publish. A timed-out publish drops it too.
    let mut connection = match cached.take() {
        Some(connection) => connection,
        None => client
            .get_multiplexed_async_connection()
            .await
            .map_err(connection_error)?,
    };
    connection
        .publish::<_, _, ()>(REDIS_CHANNEL, encoded)
        .await
        .map_err(connection_error)?;
    *cached = Some(connection);
    Ok(())
}

/// Streams events published by any node; reconnects every 10 seconds while the server is unavailable.
fn listen() {
    let Some(client) = redis_client() else {
        return;
    };
    tokio::spawn(async move {
        let mut unavailable = false;
        loop {
            match client.get_async_pubsub().await {
                Ok(mut pubsub) => match pubsub.subscribe(REDIS_CHANNEL).await {
                    Ok(()) => {
                        if std::mem::take(&mut unavailable) {
                            tracing::info!("Redis inventory event subscription recovered");
                        }
                        let mut messages = pubsub.on_message();
                        while let Some(message) = messages.next().await {
                            match message
                                .get_payload::<String>()
                                .ok()
                                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                            {
                                Some(event @ Value::Object(_)) => deliver(event),
                                _ => tracing::warn!("Ignoring malformed Redis inventory event"),
                            }
                        }
                    }
                    Err(error) => report(&mut unavailable, &format!("{:?}", error.kind())),
                },
                Err(error) => report(&mut unavailable, &format!("{:?}", error.kind())),
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
    });
}

fn report(unavailable: &mut bool, kind: &str) {
    if !std::mem::replace(unavailable, true) {
        tracing::warn!(%kind, "Redis inventory event subscription unavailable; reconnecting");
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// Claims up to 50 deliverable events, broadcasts them and marks them published.
pub(crate) async fn dispatch(pool: &PgPool) -> Result<usize, sqlx::Error> {
    let claim_started = std::time::Instant::now();
    // Use the shared outbox's processing status and retry timestamp as the lease.
    #[derive(sqlx::FromRow)]
    struct Claimed {
        id: Uuid,
        event_id: Uuid,
        event_type: String,
        aggregate_type: String,
        aggregate_id: Uuid,
        actor_id: Option<Uuid>,
        idempotency_key: Option<Uuid>,
        occurred_at: i64,
        payload: Value,
        attempt_count: i32,
        available_at: i64,
    }
    let rows: Vec<Claimed> = sqlx::query_as(
        "WITH ready AS MATERIALIZED (
           SELECT id FROM domain_event_outbox
           WHERE available_at<=(extract(epoch FROM now())*1000)::bigint AND status IN ('pending','failed','processing')
           ORDER BY occurred_at,id LIMIT 50 FOR UPDATE SKIP LOCKED
         ), claimed AS (
           UPDATE domain_event_outbox e SET
             status=CASE WHEN attempt_count<$1 THEN 'processing' ELSE 'dead_letter' END,
             available_at=CASE WHEN attempt_count<$1 THEN (extract(epoch FROM now())*1000)::bigint+300000 ELSE available_at END,
             last_error=CASE WHEN attempt_count<$1 THEN last_error ELSE 'Delivery lease expired after '||attempt_count||' attempts' END,
             attempt_count=attempt_count+(attempt_count<$1)::int,
             updated_at=(extract(epoch FROM now())*1000)::bigint
           FROM ready WHERE e.id=ready.id RETURNING e.*
         )
         SELECT * FROM claimed WHERE status='processing' ORDER BY occurred_at,id",
    )
    .bind(MAX_ATTEMPTS)
    .fetch_all(pool)
    .await?;
    let claim_ms = claim_started.elapsed().as_secs_f64() * 1000.0;
    let oldest_claimed_ms = rows
        .first()
        .map_or(0, |event| now_ms().saturating_sub(event.occurred_at));
    let publishing = std::time::Instant::now();
    let mut ids = Vec::with_capacity(rows.len());
    let mut attempts = Vec::with_capacity(rows.len());
    let mut leases = Vec::with_capacity(rows.len());
    let mut errors = Vec::with_capacity(rows.len());
    for Claimed {
        id,
        event_id: event,
        event_type: kind,
        aggregate_type,
        aggregate_id: aggregate,
        actor_id: actor,
        idempotency_key: key,
        occurred_at: occurred,
        payload,
        attempt_count,
        available_at,
    } in rows
    {
        let mut message = Map::new();
        message.insert("type".into(), json!(kind));
        message.insert("timestamp".into(), json!(now_ms()));
        if let Value::Object(fields) = payload {
            message.extend(fields);
        }
        message.insert("eventId".into(), json!(event));
        message.insert("aggregateType".into(), json!(aggregate_type));
        message.insert("aggregateId".into(), json!(aggregate));
        message.insert("occurredAt".into(), json!(occurred));
        if let Some(actor) = actor {
            message.insert("actorId".into(), json!(actor));
        }
        if let Some(key) = key {
            message.insert("idempotencyKey".into(), json!(key));
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            publish(Value::Object(message)),
        )
        .await
        .unwrap_or_else(|_| Err("Event publication timed out".into()));
        ids.push(id);
        attempts.push(attempt_count);
        leases.push(available_at);
        errors.push(result.err());
    }
    if ids.is_empty() {
        return Ok(0);
    }
    let publish_ms = publishing.elapsed().as_secs_f64() * 1000.0;
    let settlement = std::time::Instant::now();
    let published: i64 = sqlx::query_scalar(
        "WITH settled AS (
           UPDATE domain_event_outbox e SET
             status=CASE WHEN delivery.error IS NULL THEN 'published' ELSE 'failed' END,
             published_at=CASE WHEN delivery.error IS NULL THEN (extract(epoch FROM now())*1000)::bigint END,
             last_error=delivery.error,
             available_at=CASE WHEN delivery.error IS NULL THEN e.available_at ELSE (extract(epoch FROM now())*1000)::bigint+10000 END,
             updated_at=(extract(epoch FROM now())*1000)::bigint
           FROM unnest($1::uuid[],$2::int[],$3::bigint[],$4::text[]) AS delivery(id,attempt,expires,error)
           WHERE e.id=delivery.id AND e.status='processing'
             AND e.attempt_count=delivery.attempt AND e.available_at=delivery.expires
           RETURNING e.status
         ) SELECT count(*) FROM settled WHERE status='published'",
    )
    .bind(&ids)
    .bind(&attempts)
    .bind(&leases)
    .bind(&errors)
    .fetch_one(pool)
    .await?;
    tracing::debug!(
        claimed = ids.len(),
        published,
        oldest_claimed_ms,
        claim_ms,
        publish_ms,
        settlement_ms = settlement.elapsed().as_secs_f64() * 1000.0,
        "Outbox batch settled"
    );
    Ok(published as usize)
}

/// Deletes published events older than `retention` unless a durable consumer still needs them.
pub(crate) async fn purge(
    pool: &PgPool,
    retention: std::time::Duration,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM domain_event_outbox e WHERE e.status='published'
           AND e.published_at<(extract(epoch FROM now())*1000)::bigint-$1::bigint
           AND e.event_type<>'user.changed'
           AND NOT EXISTS(SELECT 1 FROM integration_subscriptions s WHERE s.enabled AND e.occurred_at>=s.since
             AND EXISTS(SELECT 1 FROM jsonb_array_elements_text(s.prefixes) p(prefix) WHERE left(e.event_type,length(p.prefix))=p.prefix)
             AND NOT EXISTS(SELECT 1 FROM integration_deliveries d WHERE d.consumer=s.name AND d.event_id=e.event_id
               AND d.state='acknowledged'))",
    )
    .bind(i64::try_from(retention.as_millis()).unwrap_or(i64::MAX))
    .execute(pool)
    .await?
    .rows_affected())
}

pub(crate) async fn status_counts(pool: &PgPool) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(jsonb_object_agg(status,count),'{}') FROM
           (SELECT status,count(*) FROM domain_event_outbox GROUP BY status) counts",
    )
    .fetch_one(pool)
    .await
}

const EVENT_VIEW: &str = "jsonb_build_object('id',id,'eventId',event_id,'eventType',event_type,
    'aggregateType',aggregate_type,'aggregateId',aggregate_id,'actorId',actor_id,'idempotencyKey',idempotency_key,
    'occurredAt',occurred_at,'status',status,'attemptCount',attempt_count,'availableAt',available_at,
    'publishedAt',published_at,'lastError',last_error,'payload',payload)";

pub(crate) async fn dead_letters(
    pool: &PgPool,
    offset: i64,
    limit: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let sql = format!(
        "SELECT {EVENT_VIEW} FROM domain_event_outbox WHERE status='dead_letter'
         ORDER BY occurred_at,id OFFSET $1 LIMIT $2"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(offset)
        .bind(limit)
        .fetch_all(pool)
        .await
}

pub(crate) enum Retry {
    Done(Value),
    NotFound,
    NotDeadLetter,
}

pub(crate) async fn retry_dead_letter(pool: &PgPool, id: Uuid) -> Result<Retry, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM domain_event_outbox WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match status.as_deref() {
        None => return Ok(Retry::NotFound),
        Some("dead_letter") => {}
        Some(_) => return Ok(Retry::NotDeadLetter),
    }
    let sql = format!(
        "UPDATE domain_event_outbox SET status='failed',attempt_count=0,last_error=null,published_at=null,
           available_at=(extract(epoch FROM now())*1000)::bigint,updated_at=(extract(epoch FROM now())*1000)::bigint
         WHERE id=$1 RETURNING {EVENT_VIEW}"
    );
    let view = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Retry::Done(view))
}

pub(crate) fn valid_consumer(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && name.len() <= 128
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub(crate) fn valid_prefixes(prefixes: &[String]) -> bool {
    !prefixes.is_empty()
        && prefixes.len() <= 32
        && prefixes.iter().all(|prefix| {
            let Some((family, rest)) = prefix.split_once('.') else {
                return false;
            };
            !family.is_empty()
                && family.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                && rest.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
}

/// Registers an internal consumer, or updates its prefixes and re-enables it (Quarkus `IntegrationFeed.subscribe`).
pub(crate) async fn subscribe_consumer(
    pool: &PgPool,
    consumer: &str,
    prefixes: &[&str],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO integration_subscriptions(name,prefixes,since) VALUES ($1,$2,(extract(epoch FROM now())*1000)::bigint)
         ON CONFLICT(name) DO UPDATE SET prefixes=excluded.prefixes,enabled=true",
    )
    .bind(consumer)
    .bind(json!(prefixes))
    .execute(pool)
    .await?;
    Ok(())
}

/// `false` when the consumer name is already registered.
pub(crate) async fn register(
    pool: &PgPool,
    consumer: &str,
    prefixes: &[String],
    since: i64,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO integration_subscriptions(name,prefixes,since) VALUES ($1,$2,$3) ON CONFLICT(name) DO NOTHING",
    )
    .bind(consumer)
    .bind(json!(prefixes))
    .bind(since)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// `None` when the consumer is not registered.
pub(crate) async fn poll(
    pool: &PgPool,
    consumer: &str,
    limit: i64,
) -> Result<Option<Value>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let enabled: Option<bool> =
        sqlx::query_scalar("SELECT enabled FROM integration_subscriptions WHERE name=$1")
            .bind(consumer)
            .fetch_optional(&mut *tx)
            .await?;
    if enabled != Some(true) {
        return Ok(None);
    }
    let rows: Vec<(Uuid, i32, Value)> = sqlx::query_as(
        "WITH candidates AS MATERIALIZED (
           SELECT e.id,e.event_id,e.occurred_at,jsonb_build_object('databaseId',e.id,'eventId',e.event_id,'type',e.event_type,
             'aggregateType',e.aggregate_type,'aggregateId',e.aggregate_id,'actorId',e.actor_id,
             'idempotencyKey',e.idempotency_key,'occurredAt',e.occurred_at,'payload',e.payload,
             'traceContext',e.trace_context,'attemptCount',e.attempt_count,'aggregateRevision',e.aggregate_revision) AS envelope
           FROM domain_event_outbox e JOIN integration_subscriptions s ON s.name=$1
           WHERE s.enabled AND e.occurred_at>=s.since
             AND EXISTS(SELECT 1 FROM jsonb_array_elements_text(s.prefixes) p(prefix) WHERE left(e.event_type,length(p.prefix))=p.prefix)
             AND NOT EXISTS(SELECT 1 FROM integration_deliveries d WHERE d.consumer=s.name AND d.event_id=e.event_id
               AND (d.state IN ('acknowledged','dead_letter') OR d.lease_until>(extract(epoch FROM now())*1000)::bigint))
           ORDER BY e.occurred_at,e.id LIMIT $2 FOR UPDATE OF e SKIP LOCKED
         ), claimed AS (
           INSERT INTO integration_deliveries AS d(consumer,event_id,state,attempts,lease,lease_until)
           SELECT $1,event_id,'leased',1,gen_random_uuid(),(extract(epoch FROM now())*1000)::bigint+120000 FROM candidates
           ON CONFLICT(consumer,event_id) DO UPDATE SET
             state=CASE WHEN d.attempts>=10 THEN 'dead_letter' ELSE 'leased' END,
             attempts=d.attempts+1,
             lease=CASE WHEN d.attempts<10 THEN excluded.lease END,
             lease_until=CASE WHEN d.attempts<10 THEN excluded.lease_until END
           WHERE d.state='leased' AND coalesce(d.lease_until,0)<=(extract(epoch FROM now())*1000)::bigint
           RETURNING event_id,state,attempts,lease
         )
         SELECT d.lease,d.attempts,c.envelope FROM claimed d JOIN candidates c ON c.event_id=d.event_id
         WHERE d.state='leased' ORDER BY c.occurred_at,c.id",
    )
    .bind(consumer)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let deliveries: Vec<_> = rows.into_iter().map(|(lease, attempts, envelope)| {
        json!({"lease":lease,"attempt":attempts,"event":envelope})
    }).collect();
    let oldest: Option<i64> =
        sqlx::query_scalar("SELECT min(occurred_at) FROM domain_event_outbox")
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Some(
        json!({"oldestRetained":oldest,"deliveries":deliveries}),
    ))
}

/// `false` when the lease no longer matches.
pub(crate) async fn acknowledge(
    pool: &PgPool,
    consumer: &str,
    event: Uuid,
    lease: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE integration_deliveries SET state='acknowledged',acknowledged_at=(extract(epoch FROM now())*1000)::bigint,
           lease_until=null WHERE consumer=$1 AND event_id=$2 AND lease=$3 AND state IN ('leased','acknowledged')",
    )
    .bind(consumer)
    .bind(event)
    .bind(lease)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

pub(crate) async fn retry_delivery(
    pool: &PgPool,
    consumer: &str,
    event: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE integration_deliveries SET state='leased',attempts=0,lease=null,lease_until=null
         WHERE consumer=$1 AND event_id=$2 AND state='dead_letter'",
    )
    .bind(consumer)
    .bind(event)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

pub(crate) async fn consumer_status(pool: &PgPool, consumer: &str) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(jsonb_object_agg(state,count),'{}') FROM
           (SELECT state,count(*) FROM integration_deliveries WHERE consumer=$1 GROUP BY state) counts",
    )
    .bind(consumer)
    .fetch_one(pool)
    .await
}

pub(crate) async fn consumer_dead_letters(
    pool: &PgPool,
    consumer: &str,
    limit: i64,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT event_id FROM integration_deliveries WHERE consumer=$1 AND state='dead_letter' ORDER BY event_id LIMIT $2",
    )
    .bind(consumer)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub(crate) async fn remove(pool: &PgPool, consumer: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM integration_subscriptions WHERE name=$1")
        .bind(consumer)
        .execute(pool)
        .await?;
    Ok(())
}

/// Dispatch loop (`outbox` worker job), as in Quarkus: committed events dispatch at once (the
/// `inventory_outbox` notification), a poll every `EVENT_OUTBOX_DISPATCH_EVERY` (5 s) covers other
/// nodes' leftovers, retries and missed wake-ups, and an hourly purge drops published events older
/// than `EVENT_OUTBOX_RETENTION` (30 days).
pub(crate) fn launch(pool: PgPool, every: Duration, retention: Duration) {
    tokio::spawn(async move {
        let mut listener: Option<sqlx::postgres::PgListener> = None;
        let mut poll = tokio::time::interval(every);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut purge_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(300),
            Duration::from_secs(3600),
        );
        loop {
            if listener.is_none() {
                listener = match sqlx::postgres::PgListener::connect_with(&pool).await {
                    Ok(mut connection) => match connection.listen("inventory_outbox").await {
                        Ok(()) => Some(connection),
                        Err(error) => {
                            tracing::warn!(%error, "Outbox wake-ups unavailable; polling only");
                            None
                        }
                    },
                    Err(error) => {
                        tracing::warn!(%error, "Outbox wake-ups unavailable; polling only");
                        None
                    }
                };
            }
            tokio::select! {
                woken = async {
                    match listener.as_mut() {
                        Some(connection) => connection.recv().await.map(|_| ()),
                        None => std::future::pending().await,
                    }
                } => {
                    if let Err(error) = woken {
                        tracing::warn!(%error, "Outbox wake-up listener failed; reconnecting");
                        listener = None;
                        continue;
                    }
                }
                _ = poll.tick() => {}
                _ = purge_tick.tick() => {
                    match purge(&pool, retention).await {
                        Ok(0) => {}
                        Ok(deleted) => tracing::info!(deleted, ?retention, "Purged published outbox events"),
                        Err(error) => tracing::error!(%error, "Outbox purge failed"),
                    }
                    continue;
                }
            }
            while matches!(dispatch(&pool).await, Ok(50)) {}
        }
    });
}
