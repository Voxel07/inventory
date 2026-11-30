//! Live change stream (SSE), outbox operations and the admin-only durable integration feed.

use std::{collections::HashSet, convert::Infallible, time::Duration};

use crate::operations::contracts::Role;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post, put},
};
use futures_util::stream::{self, Stream};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use crate::integration::api::outbox;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::http};

const MAX_STREAM: Duration = Duration::from_secs(3600);
const RENEW_BEFORE: Duration = Duration::from_secs(30);
const CATALOG_RESOURCES: [&str; 6] = [
    "items",
    "assemblies",
    "storage-locations",
    "events",
    "factions",
    "category-maintenance",
];

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/events/stream", get(stream_events))
        .route("/api/outbox/status", get(outbox_status))
        .route("/api/outbox/dead-letters", get(dead_letters))
        .route(
            "/api/outbox/dead-letters/{id}/retry",
            post(retry_dead_letter),
        )
        .route(
            "/api/integration/consumers/{consumer}",
            put(register).delete(remove),
        )
        .route("/api/integration/consumers/{consumer}/poll", post(poll))
        .route(
            "/api/integration/consumers/{consumer}/ack",
            post(acknowledge),
        )
        .route(
            "/api/integration/consumers/{consumer}/dead-letters",
            get(consumer_dead_letters),
        )
        .route(
            "/api/integration/consumers/{consumer}/dead-letters/{event}/retry",
            post(retry_delivery),
        )
        .route(
            "/api/integration/consumers/{consumer}/status",
            get(consumer_status),
        )
}

/// Broadcast classification: only the event family (and the catalog resource kind) leaves the server.
fn public_event(event: &Value, own: &HashSet<String>) -> Value {
    let kind = event["type"].as_str().unwrap_or_default();
    if kind == "heartbeat" {
        return json!({"type":"heartbeat"});
    }
    let family = kind
        .split_once('.')
        .map_or("inventory", |(family, _)| family);
    match family {
        "access" => json!({"type":"access.changed"}),
        "user" => {
            let aggregate = event["aggregateId"].as_str().unwrap_or_default();
            json!({"type": if own.contains(aggregate) { "user.changed" } else { "users.changed" }})
        }
        "catalog" => match event["resource"].as_str() {
            Some(resource) if CATALOG_RESOURCES.contains(&resource) => {
                json!({"type":"catalog.changed","resource":resource})
            }
            _ => json!({"type":"catalog.changed"}),
        },
        family => json!({"type": format!("{family}.changed")}),
    }
}

async fn stream_events(ctx: Ctx) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // The signed-in administrator's own events also count while impersonating, as in Quarkus.
    let own: HashSet<String> = [ctx.actor_id().to_string(), ctx.signed_in_id().to_string()].into();
    let receiver = outbox::subscribe();
    let deadline = tokio::time::Instant::now() + MAX_STREAM;
    let expiring_at = deadline - RENEW_BEFORE;
    let heartbeat = tokio::time::interval(Duration::from_secs(10));
    let state = (receiver, own, heartbeat, false);
    let events = stream::unfold(
        state,
        move |(mut receiver, own, mut heartbeat, warned)| async move {
            loop {
                let wake = if warned { deadline } else { expiring_at };
                tokio::select! {
                    message = receiver.recv() => match message {
                        Ok(event) => {
                            let data = public_event(&event, &own).to_string();
                            return Some((Ok(Event::default().data(data)), (receiver, own, heartbeat, warned)));
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => return None,
                    },
                    _ = heartbeat.tick() => {
                        let data = json!({"type":"heartbeat"}).to_string();
                        return Some((Ok(Event::default().data(data)), (receiver, own, heartbeat, warned)));
                    }
                    () = tokio::time::sleep_until(wake) => {
                        if warned {
                            return None;
                        }
                        let data = json!({"type":"stream.expiring"}).to_string();
                        return Some((Ok(Event::default().data(data)), (receiver, own, heartbeat, true)));
                    }
                }
            }
        },
    );
    Sse::new(events)
}

fn require_admin(ctx: &Ctx) -> Result<(), Failure> {
    ctx.actor.require(Role::Admin)
}

async fn outbox_status(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    require_admin(&ctx)?;
    Ok(Json(json!({"counts":outbox::status_counts(&pool).await?})))
}

async fn dead_letters(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Query(page): Query<crate::operations::kernel::Page>,
) -> Result<Response, Failure> {
    require_admin(&ctx)?;
    let (limit, offset) = page.bounds()?;
    let rows = outbox::dead_letters(&pool, offset, limit).await?;
    Ok(axum::response::IntoResponse::into_response(
        page.paged(rows),
    ))
}

async fn retry_dead_letter(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Failure> {
    require_admin(&ctx)?;
    match outbox::retry_dead_letter(&pool, id).await? {
        outbox::Retry::Done(view) => Ok(Json(view)),
        outbox::Retry::NotFound => Err(Failure::NotFound),
        outbox::Retry::NotDeadLetter => {
            Err(Failure::Conflict("Only dead-letter events can be retried"))
        }
    }
}

fn consumer_name(ctx: &Ctx, consumer: &str) -> Result<(), Failure> {
    require_admin(ctx)?;
    if !outbox::valid_consumer(consumer) {
        return Err(Failure::Invalid("Invalid consumer name".into()));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Registration {
    #[serde(default)]
    prefixes: Option<Vec<String>>,
    since: Option<i64>,
}

async fn register(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
    http::Body(input): http::Body<Option<Registration>>,
) -> Result<StatusCode, Failure> {
    consumer_name(&ctx, &consumer)?;
    let Some(Registration {
        prefixes,
        since: Some(since),
    }) = input
    else {
        return Err(Failure::Invalid(
            "Consumer requires a start time and 1 to 32 event prefixes".into(),
        ));
    };
    let prefixes = prefixes.unwrap_or_default();
    if !outbox::valid_prefixes(&prefixes) {
        return Err(Failure::Invalid(
            "Consumer requires a start time and 1 to 32 event prefixes".into(),
        ));
    }
    if !outbox::register(&pool, &consumer, &prefixes, since).await? {
        return Err(Failure::Conflict(
            "Consumer already registered; use a new consumer name to change its replay scope",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Limit {
    #[serde(default = "default_limit")]
    limit: i64,
}

const fn default_limit() -> i64 {
    50
}

async fn poll(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
    Query(query): Query<Limit>,
) -> Result<Json<Value>, Failure> {
    consumer_name(&ctx, &consumer)?;
    if !(1..=100).contains(&query.limit) {
        return Err(Failure::Invalid(
            "Consumer batch must contain 1 to 100 events".into(),
        ));
    }
    outbox::poll(&pool, &consumer, query.limit)
        .await?
        .map(Json)
        .ok_or(Failure::NotFound)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    event_id: Option<Uuid>,
    lease: Option<Uuid>,
}

async fn acknowledge(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
    http::Body(receipt): http::Body<Option<Receipt>>,
) -> Result<StatusCode, Failure> {
    consumer_name(&ctx, &consumer)?;
    let Some(Receipt {
        event_id: Some(event),
        lease: Some(lease),
    }) = receipt
    else {
        return Err(Failure::Invalid("Event and lease are required".into()));
    };
    if !outbox::acknowledge(&pool, &consumer, event, lease).await? {
        return Err(Failure::Conflict(
            "Consumer delivery lease changed; poll again",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn retry_delivery(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path((consumer, event)): Path<(String, Uuid)>,
) -> Result<StatusCode, Failure> {
    consumer_name(&ctx, &consumer)?;
    if !outbox::retry_delivery(&pool, &consumer, event).await? {
        return Err(Failure::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn consumer_status(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
) -> Result<Json<Value>, Failure> {
    consumer_name(&ctx, &consumer)?;
    Ok(Json(outbox::consumer_status(&pool, &consumer).await?))
}

async fn consumer_dead_letters(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
    Query(query): Query<Limit>,
) -> Result<Json<Vec<Uuid>>, Failure> {
    consumer_name(&ctx, &consumer)?;
    if !(1..=100).contains(&query.limit) {
        return Err(Failure::Invalid("Invalid consumer page size".into()));
    }
    Ok(Json(
        outbox::consumer_dead_letters(&pool, &consumer, query.limit).await?,
    ))
}

async fn remove(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Path(consumer): Path<String>,
) -> Result<impl IntoResponse, Failure> {
    consumer_name(&ctx, &consumer)?;
    outbox::remove(&pool, &consumer).await?;
    Ok(StatusCode::NO_CONTENT)
}
