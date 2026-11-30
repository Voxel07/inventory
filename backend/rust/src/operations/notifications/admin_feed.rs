//! Posts item and assembly changes and user management to the fixed admin ntfy topics.
//!
//! A durable integration consumer (`ntfy-topics`) collects the events of one interval
//! (`INVENTORY_NOTIFICATION_NTFY_TOPICS_INTERVAL`) and posts one message per topic and action, so bulk
//! changes produce a summary instead of a message per record. Private resources are never posted.
//! Same topics, actions, texts and retry policy as the Quarkus `NtfyTopicFeed`.

use std::{collections::BTreeSet, time::Duration};

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::integration::api::outbox;
use crate::notification::api::delivery;

const CONSUMER: &str = "ntfy-topics";
const ACTIONS: [&str; 3] = ["created", "updated", "deleted"];
const MAX_LINES: usize = 10;
const MAX_POLLS: usize = 10;
const MAX_ATTEMPTS: i64 = 5;

struct Catalog {
    resource: &'static str,
    topic: String,
    actions: BTreeSet<String>,
    singular: &'static str,
    plural: &'static str,
    path: &'static str,
}

pub(crate) struct Feed {
    catalog: Vec<Catalog>,
    users: Option<String>,
    interval: Duration,
}

fn setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

/// `None` for an empty topic or `none`; an invalid name stops startup.
fn topic(configured: &str) -> Result<Option<String>, String> {
    let topic = configured.trim();
    if topic.is_empty() || topic == "none" {
        return Ok(None);
    }
    if !delivery::valid_topic(topic) {
        return Err(format!("Invalid ntfy topic: {topic}"));
    }
    Ok(Some(topic.to_owned()))
}

fn catalog(
    resource: &'static str,
    topic_variable: &str,
    actions_variable: &str,
    names: (&'static str, &'static str, &'static str),
) -> Result<Option<Catalog>, String> {
    let topic = topic(&setting(topic_variable, &format!("inventory-{resource}")))?;
    let mut actions = BTreeSet::new();
    for action in setting(actions_variable, "created,deleted").split(',') {
        let action = action.trim().to_ascii_lowercase();
        if action.is_empty() || action == "none" {
            continue;
        }
        if !ACTIONS.contains(&action.as_str()) {
            return Err(format!("Unknown ntfy {resource} action: {action}"));
        }
        actions.insert(action);
    }
    Ok(topic.filter(|_| !actions.is_empty()).map(|topic| Catalog {
        resource,
        topic,
        actions,
        singular: names.0,
        plural: names.1,
        path: names.2,
    }))
}

/// Reads and validates the feed settings; call it at startup so a bad value stops the process.
pub(crate) fn configure() -> Result<Feed, String> {
    let catalog = [
        catalog(
            "items",
            "INVENTORY_NOTIFICATION_NTFY_ITEMS_TOPIC",
            "INVENTORY_NOTIFICATION_NTFY_ITEMS_ACTIONS",
            ("Item", "items", "/items"),
        )?,
        catalog(
            "assemblies",
            "INVENTORY_NOTIFICATION_NTFY_ASSEMBLIES_TOPIC",
            "INVENTORY_NOTIFICATION_NTFY_ASSEMBLIES_ACTIONS",
            ("Assembly", "assemblies", "/assemblies"),
        )?,
    ]
    .into_iter()
    .flatten()
    .collect();
    Ok(Feed {
        catalog,
        users: topic(&setting(
            "INVENTORY_NOTIFICATION_NTFY_USERS_TOPIC",
            "inventory-users",
        ))?,
        interval: crate::platform::api::settings::duration(
            "INVENTORY_NOTIFICATION_NTFY_TOPICS_INTERVAL",
            Duration::from_secs(60),
        )?,
    })
}

/// Subscribes the consumer and posts every interval (`notifications` worker job). Without ntfy or
/// topics the subscription is removed, so an abandoned consumer cannot hold events from the purge.
pub(crate) fn launch(pool: PgPool, feed: Feed) {
    tokio::spawn(async move {
        let mut prefixes = Vec::new();
        if !feed.catalog.is_empty() {
            prefixes.push("catalog.changed");
        }
        if feed.users.is_some() {
            prefixes.push("user.");
        }
        let active = delivery::ntfy_enabled() && !prefixes.is_empty();
        let registered = if active {
            outbox::subscribe_consumer(&pool, CONSUMER, &prefixes).await
        } else {
            outbox::remove(&pool, CONSUMER).await
        };
        if let Err(error) = registered {
            tracing::error!(%error, "Registering the ntfy admin feed failed");
            return;
        }
        if !active {
            return;
        }
        let mut tick = tokio::time::interval(feed.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(error) = publish(&pool, &feed).await {
                tracing::error!(%error, "ntfy admin feed failed");
            }
        }
    });
}

struct Line {
    event: Uuid,
    lease: Uuid,
    attempt: i64,
    aggregate: Option<Uuid>,
    text: String,
}

async fn publish(pool: &PgPool, feed: &Feed) -> Result<(), sqlx::Error> {
    let mut deliveries = Vec::new();
    for _ in 0..MAX_POLLS {
        let Some(batch) = outbox::poll(pool, CONSUMER, 100).await? else {
            return Ok(());
        };
        let batch = batch["deliveries"].as_array().cloned().unwrap_or_default();
        let full = batch.len() == 100;
        deliveries.extend(batch);
        if !full {
            break;
        }
    }
    // One message per (topic, action) in first-seen order.
    let mut messages: Vec<((String, String), Vec<Line>)> = Vec::new();
    for delivery in deliveries {
        let event = &delivery["event"];
        let (Some(event_id), Some(lease)) = (uuid(&event["eventId"]), uuid(&delivery["lease"]))
        else {
            continue;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        let aggregate_type = event["aggregateType"].as_str().unwrap_or_default();
        let (key, text) = if kind == "catalog.changed"
            && let Some(target) = feed.catalog.iter().find(|c| c.resource == aggregate_type)
        {
            let action = match &event["payload"]["action"] {
                Value::String(action) => action.clone(),
                other => other.to_string(),
            };
            let text = if target.actions.contains(&action) {
                catalog_line(pool, event).await?
            } else {
                None
            };
            ((aggregate_type.to_owned(), action), text)
        } else if feed.users.is_some() && kind.starts_with("user.") {
            (
                ("users".into(), String::new()),
                user_line(pool, event).await?,
            )
        } else {
            ((String::new(), String::new()), None)
        };
        let Some(text) = text else {
            acknowledge(pool, event_id, lease).await?;
            continue;
        };
        let line = Line {
            event: event_id,
            lease,
            attempt: delivery["attempt"].as_i64().unwrap_or(1),
            aggregate: uuid(&event["aggregateId"]),
            text,
        };
        match messages.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, lines)) => lines.push(line),
            None => messages.push((key, vec![line])),
        }
    }
    for ((resource, action), lines) in messages {
        let (topic, title, click, tag) = message(feed, &resource, &action, &lines);
        let body = body(&lines);
        let sent = delivery::publish_ntfy(&topic, &title, &body, Some(&click), &[tag])
            .await
            .unwrap_or(false);
        if !sent {
            // The lease expires and the events return; a long outage drops them instead of keeping them forever.
            if lines.iter().any(|line| line.attempt < MAX_ATTEMPTS) {
                continue;
            }
            tracing::warn!(
                events = lines.len(),
                attempts = MAX_ATTEMPTS,
                "Dropping ntfy admin feed events"
            );
        }
        for line in &lines {
            acknowledge(pool, line.event, line.lease).await?;
        }
    }
    Ok(())
}

/// A changed lease means another poll owns the event now and will post it.
async fn acknowledge(pool: &PgPool, event: Uuid, lease: Uuid) -> Result<(), sqlx::Error> {
    outbox::acknowledge(pool, CONSUMER, event, lease)
        .await
        .map(|_| ())
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|value| value.parse().ok())
}

fn body(lines: &[Line]) -> String {
    let bullet = if lines.len() > 1 { "• " } else { "" };
    let mut body = lines
        .iter()
        .take(MAX_LINES)
        .map(|line| format!("{bullet}{}", line.text))
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > MAX_LINES {
        body.push_str(&format!("\n… and {} more", lines.len() - MAX_LINES));
    }
    body
}

fn message(
    feed: &Feed,
    resource: &str,
    action: &str,
    lines: &[Line],
) -> (String, String, String, &'static str) {
    let base = delivery::public_url();
    if resource == "users" {
        let title = if lines.len() == 1 {
            "User management".to_owned()
        } else {
            format!("{} user management changes", lines.len())
        };
        let topic = feed.users.clone().unwrap_or_default();
        return (topic, title, format!("{base}/users"), "busts_in_silhouette");
    }
    let target = feed
        .catalog
        .iter()
        .find(|c| c.resource == resource)
        .expect("messages are keyed by configured resources");
    let single = lines.len() == 1;
    let title = if single {
        format!("{} {action}", target.singular)
    } else {
        format!("{} {} {action}", lines.len(), target.plural)
    };
    let mut click = format!("{base}{}", target.path);
    if single
        && action != "deleted"
        && let Some(id) = lines[0].aggregate
    {
        click.push_str(&format!("/{id}"));
    }
    let tag = match action {
        "created" => "heavy_plus_sign",
        "updated" => "pencil2",
        _ => "wastebasket",
    };
    (target.topic.clone(), title, click, tag)
}

/// `None` for private resources: personal inventory stays out of the admin feed.
async fn catalog_line(pool: &PgPool, event: &Value) -> Result<Option<String>, sqlx::Error> {
    let Some(id) = uuid(&event["aggregateId"]) else {
        return Ok(None);
    };
    let row: Option<(String, Option<String>)> = if event["aggregateType"] == "items" {
        sqlx::query_as("SELECT name,sku FROM items WHERE id=$1 AND access_policy_id IS NULL")
            .bind(id)
            .fetch_optional(pool)
            .await?
    } else {
        sqlx::query_as(
            "SELECT name,NULL::text FROM assemblies WHERE id=$1 AND access_policy_id IS NULL",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?
    };
    let Some((name, sku)) = row else {
        return Ok(None);
    };
    let sku = sku.map(|sku| format!(" ({sku})")).unwrap_or_default();
    Ok(Some(format!(
        "{}{sku}{}",
        clip(&name),
        by(pool, event).await?
    )))
}

async fn user_line(pool: &PgPool, event: &Value) -> Result<Option<String>, sqlx::Error> {
    let payload = &event["payload"];
    let user = name(pool, uuid(&event["aggregateId"])).await?;
    let reason = match &payload["reason"] {
        Value::Null => String::new(),
        Value::String(reason) => format!(" — {}", clip(reason)),
        other => format!(" — {}", clip(&other.to_string())),
    };
    Ok(match event["type"].as_str().unwrap_or_default() {
        "user.created" => Some(format!("New account: {user} ({})", join(&payload["roles"]))),
        "user.pseudonymized" => Some(format!(
            "Account pseudonymized: {user}{}{reason}",
            by(pool, event).await?
        )),
        "user.changed" if payload["after"].is_object() && payload["before"].is_object() => {
            let (before, after) = (&payload["before"], &payload["after"]);
            Some(if before["active"] != after["active"] {
                let state = if after["active"] == Value::Bool(true) {
                    "Account reactivated: "
                } else {
                    "Account deactivated: "
                };
                format!("{state}{user}{}{reason}", by(pool, event).await?)
            } else {
                format!(
                    "Access changed: {user} → roles {}, factions {}{}{reason}",
                    join(&after["roles"]),
                    join(&after["factions"]),
                    by(pool, event).await?
                )
            })
        }
        _ => None,
    })
}

async fn by(pool: &PgPool, event: &Value) -> Result<String, sqlx::Error> {
    Ok(match uuid(&event["actorId"]) {
        Some(actor) => format!(" · by {}", name(pool, Some(actor)).await?),
        None => String::new(),
    })
}

async fn name(pool: &PgPool, id: Option<Uuid>) -> Result<String, sqlx::Error> {
    let Some(id) = id else {
        return Ok("unknown user".into());
    };
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM app_users WHERE id=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(name.map_or_else(|| "unknown user".into(), |name| clip(&name)))
}

fn join(values: &Value) -> String {
    match values.as_array() {
        Some(list) if !list.is_empty() => list
            .iter()
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => "none".into(),
    }
}

fn clip(value: &str) -> String {
    if value.chars().count() <= 80 {
        value.to_owned()
    } else {
        format!("{}…", value.chars().take(79).collect::<String>())
    }
}
