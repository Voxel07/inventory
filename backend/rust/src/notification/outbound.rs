//! Durable, at-least-once notification delivery: the webhook gateway (by email), the recipient's own webhook and
//! ntfy topic. Each channel's acknowledgement is stored, so a retry only posts to channels that failed. The gateway
//! deduplicates the notification UUID; personal webhooks receive it as `Idempotency-Key` too. Channels the
//! recipient set up themselves say what happened and link to it; the shared gateway keeps generic sign-in text.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::delivery;

const SUBJECT: &str = "Inventory notification";
const TEXT: &str = "You have an inventory notification. Sign in to review your current tasks.";
const NOW: &str = "(extract(epoch FROM now())*1000)::bigint";

/// A leased delivery.
pub(crate) struct Delivery {
    pub(crate) id: Uuid,
    lease: Uuid,
    pub(crate) recipient: Uuid,
    pub(crate) order: Option<Uuid>,
    pub(crate) item: Option<Uuid>,
    delivered: BTreeSet<String>,
    kind: String,
    payload: Value,
}

/// Where the recipient may be reached; `allowed` is false when the account or resource is no longer theirs.
pub(crate) struct Recipient {
    pub(crate) allowed: bool,
    pub(crate) email: Option<String>,
    pub(crate) ntfy_topic: Option<String>,
    pub(crate) webhook_url: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Sent,
    Retry,
    Skipped,
}

pub(crate) async fn claim(pool: &PgPool) -> Result<Option<Delivery>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let sql = format!(
        "SELECT id,delivery_attempts,recipient_id,order_id,delivered_channels,type,payload FROM notifications
         WHERE delivery_status IN ('pending','retry','sending') AND coalesce(next_delivery_at,created_at)<={NOW}
           AND (delivery_lease_until IS NULL OR delivery_lease_until<{NOW})
         ORDER BY created_at,id FOR UPDATE SKIP LOCKED LIMIT 20"
    );
    let rows: Vec<(Uuid, i32, Uuid, Option<Uuid>, Value, String, Value)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_all(&mut *tx)
            .await?;
    for (id, attempts, recipient, order, delivered, kind, payload) in rows {
        if attempts >= 8 {
            sqlx::query("UPDATE notifications SET delivery_status='failed',last_delivery_error='Delivery attempts exhausted' WHERE id=$1")
                .bind(id).execute(&mut *tx).await?;
            continue;
        }
        let item = match payload.get("itemId").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => match value.as_str().and_then(|text| text.parse().ok()) {
                Some(item) => Some(item),
                None => {
                    sqlx::query("UPDATE notifications SET delivery_status='skipped' WHERE id=$1")
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    continue;
                }
            },
        };
        let lease = Uuid::new_v4();
        let sql = format!(
            "UPDATE notifications SET delivery_attempts=delivery_attempts+1,delivery_status='sending',delivery_lease=$2,
               delivery_lease_until={NOW}+120000 WHERE id=$1"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(lease)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let delivered = delivered
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        return Ok(Some(Delivery {
            id,
            lease,
            recipient,
            order,
            item,
            delivered,
            kind,
            payload,
        }));
    }
    tx.commit().await?;
    Ok(None)
}

async fn finish(
    pool: &PgPool,
    delivery: &Delivery,
    outcome: Outcome,
    delivered: &BTreeSet<String>,
) -> Result<(), sqlx::Error> {
    let status = match outcome {
        Outcome::Sent => "'sent'",
        Outcome::Skipped => "'skipped'",
        Outcome::Retry => "CASE WHEN delivery_attempts>=8 THEN 'failed' ELSE 'retry' END",
    };
    let sql = format!(
        "UPDATE notifications SET delivery_status={status},delivered_at=CASE WHEN $3 THEN {NOW} END,
           last_delivery_error=CASE WHEN $4 THEN 'Not every channel acknowledged delivery' END,delivered_channels=$5,
           next_delivery_at={NOW}+least(3600,30*(1<<least(delivery_attempts,7)))*1000,delivery_lease=null,
           delivery_lease_until=null,updated_at={NOW}
         WHERE id=$1 AND delivery_lease=$2 AND delivery_status='sending'"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery.id)
        .bind(delivery.lease)
        .bind(outcome == Outcome::Sent)
        .bind(outcome == Outcome::Retry)
        .bind(json!(delivered))
        .execute(pool)
        .await?;
    Ok(())
}

/// Releases a claim whose recipient could not be resolved; it is retried later.
pub(crate) async fn retry(pool: &PgPool, delivery: &Delivery) -> Result<(), sqlx::Error> {
    finish(pool, delivery, Outcome::Retry, &delivery.delivered).await
}

/// What happened, for channels the recipient chose: the in-app inbox's title, details and target.
struct Notice {
    title: String,
    body: String,
    path: String,
}

fn text<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn details(payload: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| text(payload, key))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn notice(kind: &str, payload: &Value, order: Option<Uuid>) -> Notice {
    let code = text(payload, "orderCode");
    let title = match kind {
        "action_reminder" => "Reminder: an inventory task is due".to_string(),
        "action_digest" => "Open inventory tasks need attention".to_string(),
        "item_request_declined" => text(payload, "requestName").map_or_else(
            || "One of your requests was declined".to_string(),
            |name| format!("Your request \"{name}\" was declined"),
        ),
        "item_requested" => {
            let item = text(payload, "itemName").unwrap_or("Your item");
            text(payload, "requesterName").map_or_else(
                || format!("{item} was requested"),
                |requester| format!("{requester} requested {item}"),
            )
        }
        "order_items_assigned" => code.map_or_else(
            || "Prepare ordered items".to_string(),
            |code| format!("Prepare items for order {code}"),
        ),
        "order_group_ready" => code.map_or_else(
            || "Your items are ready for pickup".to_string(),
            |code| format!("Your items for order {code} are ready for pickup"),
        ),
        "order_ready" => code.map_or_else(
            || "Order is ready for pickup".to_string(),
            |code| format!("Order {code} is ready for pickup"),
        ),
        _ => "Inventory notification".to_string(),
    };
    let body = match kind {
        "action_reminder" => "Open the app to see the task you set a reminder for.".to_string(),
        "action_digest" => {
            "Pickups, overdue returns, expiring lots or maintenance are waiting for you."
                .to_string()
        }
        "item_requested" => details(payload, &["reference"]),
        "item_request_declined" => details(payload, &["reason", "reference"]),
        "order_items_assigned" | "order_group_ready" => {
            match payload["groupCount"].as_i64().filter(|count| *count > 0) {
                Some(1) => "1 pickup group".to_string(),
                Some(count) => format!("{count} pickup groups"),
                None => String::new(),
            }
        }
        "order_ready" => details(payload, &["collectorName", "pickupLocation"]),
        _ => details(payload, &["faction", "groupNames", "pickupLocation"]),
    };
    let path = match (kind, text(payload, "path")) {
        ("action_reminder" | "action_digest", _) => "/".to_string(),
        (_, Some(path))
            if path.starts_with("/orders?")
                || path.starts_with("/items/")
                || path.starts_with("/orders/") =>
        {
            path.to_string()
        }
        _ => order.map_or_else(
            || "/".to_string(),
            |order| format!("/orders/faction/{order}"),
        ),
    };
    Notice {
        body: if body.is_empty() { title.clone() } else { body },
        title,
        path,
    }
}

fn gateway_endpoint() -> Option<reqwest::Url> {
    let value = std::env::var("INVENTORY_NOTIFICATION_WEBHOOK_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())?;
    let url = reqwest::Url::parse(value.trim()).ok()?;
    let local = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    (url.scheme() == "https" || url.scheme() == "http" && local).then_some(url)
}

async fn send_gateway(url: reqwest::Url, delivery: &Delivery, email: &str) -> Result<bool, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| "client".to_string())?;
    let mut request = client
        .post(url)
        .header("Idempotency-Key", delivery.id.to_string())
        .json(&json!({"id":delivery.id,"recipient":email,"subject":SUBJECT,"text":TEXT,"url":delivery::public_url()}));
    if let Ok(token) = std::env::var("INVENTORY_NOTIFICATION_WEBHOOK_TOKEN")
        && !token.trim().is_empty()
    {
        request = request.bearer_auth(token.trim());
    }
    let response = request
        .send()
        .await
        .map_err(|_| "request failed".to_string())?;
    Ok(response.status().is_success())
}

/// Posts one claimed delivery to every channel that has not acknowledged it yet.
pub(crate) async fn deliver(
    pool: &PgPool,
    delivery: Delivery,
    recipient: Recipient,
) -> Result<(), sqlx::Error> {
    let notice = notice(&delivery.kind, &delivery.payload, delivery.order);
    let link = format!(
        "{}{}",
        delivery::public_url().trim_end_matches('/'),
        notice.path
    );
    let mut channels = Vec::new();
    if let (Some(url), Some(email)) = (gateway_endpoint(), recipient.email.as_deref()) {
        channels.push(("gateway", Some(url), email.to_string()));
    }
    if let Some(webhook) = &recipient.webhook_url {
        channels.push(("webhook", None, webhook.clone()));
    }
    if delivery::ntfy_enabled()
        && let Some(topic) = &recipient.ntfy_topic
    {
        channels.push(("ntfy", None, topic.clone()));
    }
    if !recipient.allowed || channels.is_empty() {
        return finish(pool, &delivery, Outcome::Skipped, &delivery.delivered).await;
    }
    let mut delivered = delivery.delivered.clone();
    for (channel, url, target) in &channels {
        if delivered.contains(*channel) {
            continue;
        }
        let acknowledged = match *channel {
            "gateway" => send_gateway(url.clone().expect("gateway URL"), &delivery, target).await,
            "webhook" => {
                delivery::publish_webhook(target, delivery.id, &notice.title, &notice.body, &link)
                    .await
                    .map(|()| true)
            }
            _ => {
                delivery::publish_ntfy(
                    target,
                    &notice.title,
                    &notice.body,
                    Some(&link),
                    &["package"],
                )
                .await
            }
        };
        match acknowledged {
            Ok(true) => {
                delivered.insert((*channel).to_string());
            }
            // Never log response bodies or URLs: they can carry webhook secrets.
            Ok(false) => {
                tracing::warn!(delivery = %delivery.id, %channel, "Notification channel did not acknowledge delivery")
            }
            Err(reason) => {
                tracing::warn!(delivery = %delivery.id, %channel, %reason, "Notification channel failed")
            }
        }
    }
    let sent = channels
        .iter()
        .all(|(channel, _, _)| delivered.contains(*channel));
    finish(
        pool,
        &delivery,
        if sent { Outcome::Sent } else { Outcome::Retry },
        &delivered,
    )
    .await
}
