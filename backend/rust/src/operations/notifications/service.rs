//! In-app notices, personal delivery settings and the live action inbox.

use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::notification::api as notices;
use crate::operations::kernel::Ctx;
use crate::operations::{
    kernel::Failure, kernel::timestamp, maintenance::schedules, stock::custody,
};
use crate::platform::api::business_timezone;

const DAY: i64 = 86_400_000;
/// Lots whose expiry falls within this window appear as warehouse tasks.
const LOT_EXPIRY_WARNING_DAYS: i64 = 30;

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    #[serde(default)]
    unread: bool,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: ListQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = crate::operations::kernel::Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let rows = notices::for_recipient(pool, ctx.actor_id(), query.unread, offset, limit).await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize, Default)]
pub(crate) struct ReadAllInput {
    pub(crate) before: Option<i64>,
}

/// Marks the caller's notifications read, optionally only those created before `before`.
pub(crate) async fn read_all(
    ctx: &Ctx,
    pool: &PgPool,
    before: Option<i64>,
) -> Result<Value, Failure> {
    let count = notices::mark_all_read(pool, ctx.actor_id(), before).await?;
    Ok(json!({"count":count}))
}

pub(crate) async fn unread_count(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    Ok(json!({"count":notices::unread_count(pool, ctx.actor_id()).await?}))
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    notices::mark_read(pool, ctx.actor_id(), id)
        .await?
        .ok_or(Failure::NotFound)
}

async fn channels(ctx: &Ctx, pool: &PgPool) -> Result<(Option<String>, Option<String>), Failure> {
    Ok(
        sqlx::query_as("SELECT ntfy_topic,webhook_url FROM app_users WHERE id=$1")
            .bind(ctx.actor_id())
            .fetch_one(pool)
            .await?,
    )
}

fn settings_view(topic: Option<String>, webhook: Option<String>) -> Value {
    json!({"ntfyServer":notices::delivery::ntfy_public_url(),"ntfyTopic":topic,"webhookUrl":webhook})
}

pub(crate) async fn settings(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    let (topic, webhook) = channels(ctx, pool).await?;
    Ok(settings_view(topic, webhook))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsInput {
    ntfy_topic: Option<String>,
    webhook_url: Option<String>,
}

pub(crate) async fn update_settings(
    ctx: &Ctx,
    pool: &PgPool,
    input: SettingsInput,
) -> Result<Value, Failure> {
    let topic = input.ntfy_topic.filter(|topic| !topic.trim().is_empty());
    if topic
        .as_deref()
        .is_some_and(|topic| !notices::delivery::valid_topic(topic))
    {
        return Err(Failure::Validation(
            "ntfyTopic: must match \"[A-Za-z0-9_-]{1,64}|\"".into(),
        ));
    }
    if input
        .webhook_url
        .as_ref()
        .is_some_and(|url| url.chars().count() > 2048)
    {
        return Err(Failure::Validation(
            "webhookUrl: must be at most 2048 characters".into(),
        ));
    }
    let webhook = match input.webhook_url.filter(|url| !url.trim().is_empty()) {
        Some(url) => Some(
            notices::delivery::validate_webhook(&url)
                .await
                .map_err(|message| Failure::Invalid(message.into()))?,
        ),
        None => None,
    };
    if topic
        .as_deref()
        .is_some_and(notices::delivery::reserved_topic)
    {
        return Err(Failure::Invalid(
            "This ntfy topic is reserved for administrator notifications".into(),
        ));
    }
    let (topic, webhook): (Option<String>, Option<String>) = sqlx::query_as(
        "UPDATE app_users SET ntfy_topic=$2,webhook_url=$3,
           updated_at=(extract(epoch FROM clock_timestamp())*1000)::bigint
         WHERE id=$1 RETURNING ntfy_topic,webhook_url",
    )
    .bind(ctx.actor_id())
    .bind(topic)
    .bind(webhook)
    .fetch_one(pool)
    .await?;
    Ok(settings_view(topic, webhook))
}

pub(crate) async fn webhook_test(ctx: &Ctx, pool: &PgPool) -> Result<(), Failure> {
    let Some(url) = channels(ctx, pool).await?.1 else {
        return Err(Failure::Invalid("Save a webhook URL first".into()));
    };
    let link = format!("{}/profile", notices::delivery::public_url());
    match notices::delivery::publish_webhook(
        &url,
        Uuid::new_v4(),
        "Inventory test notification",
        "Your webhook notifications are set up correctly.",
        &link,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(message) => Err(Failure::BadGateway(message)),
    }
}

pub(crate) async fn ntfy_test(ctx: &Ctx, pool: &PgPool) -> Result<(), Failure> {
    let topic = channels(ctx, pool).await?.0;
    if !notices::delivery::ntfy_enabled() {
        return Err(Failure::Invalid(
            "ntfy is not configured for this deployment".into(),
        ));
    }
    let Some(topic) = topic else {
        return Err(Failure::Invalid("Save an ntfy topic first".into()));
    };
    if notices::delivery::reserved_topic(&topic) {
        return Err(Failure::Invalid(
            "This ntfy topic is reserved for administrator notifications".into(),
        ));
    }
    match notices::delivery::publish_ntfy(
        &topic,
        "Inventory test notification",
        "Your ntfy notifications are set up correctly.",
        None,
        &["white_check_mark"],
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Failure::BadGateway(
            "The ntfy server rejected the test notification".into(),
        )),
        Err(_) => Err(Failure::BadGateway("The ntfy server is unavailable".into())),
    }
}

/// Deep link into the personal equipment overview: section plus the task row to focus.
fn equipment(section: &str, focus: &str) -> String {
    let mut encoded = String::new();
    for byte in focus.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*') {
            encoded.push(byte as char);
        } else if byte == b' ' {
            encoded.push('+');
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("/?equipment={section}&focus={encoded}")
}

/// Live, recipient-scoped tasks. Completed work disappears without a stale notification queue.
pub(crate) async fn live_actions(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Vec<Value>, Failure> {
    let actor = ctx.actor.clone();
    if actor.account.role == Role::Tenant {
        return Ok(Vec::new());
    }
    let me = actor.account.id;
    let warehouse = actor.account.role >= Role::WarehouseCrew;
    let admin = actor.account.role == Role::Admin;
    let today: i64 = sqlx::query_scalar(
        "SELECT ((now() AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint * $2",
    )
    .bind(business_timezone())
    .bind(DAY)
    .fetch_one(&mut **tx)
    .await?;
    let local_date =
        "((to_timestamp({}/1000.0) AT TIME ZONE $4)::date - DATE '1970-01-01')::bigint*86400000";
    let attention = schedules::attention_sql();
    let sql = format!(
        "SELECT jsonb_build_object('key','pickup:'||o.id,'kind','pickup','title',o.order_code,'detail',o.collector_name,
            'due',o.requested_pickup_date,'path','/orders/faction/'||o.id)
         FROM orders o WHERE o.kind='faction' AND o.status='ready' AND ($2 OR o.created_by=$1)
           AND inventory_resource_visible('order',o.id,$1,$3,true)
         UNION ALL
         SELECT jsonb_build_object('key','pickup:'||o.id,'kind','pickup','title',o.name,'detail',o.purpose,
            'due',e.start_date,'path','/orders?tab=general')
         FROM orders o LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id
         WHERE o.kind='general' AND o.status='ready' AND ($2 OR o.created_by=$1)
           AND inventory_resource_visible('order',o.id,$1,$3,true)
         UNION ALL
         SELECT jsonb_build_object('key','ack:'||r.id,'kind','acknowledgement','title',i.name,
            'detail',r.quantity||' · '||u.name,'due',{created},
            'section',CASE WHEN $2 THEN null ELSE 'returns' END,'focus',r.id::text,'path','/returns')
         FROM return_submissions r JOIN items i ON i.id=r.item_id JOIN app_users u ON u.id=r.returned_for_user_id
         WHERE r.status='pending' AND ($2 OR r.returned_for_user_id=$1) AND rust_policy_visible(i.access_policy_id,$1,false)
         UNION ALL
         SELECT jsonb_build_object('key','receipt:'||p.id,'kind','receipt','title',p.order_number,'detail',v.name,
            'due',p.expected_delivery_date,'path','/operations?tab=receipts')
         FROM purchase_orders p JOIN vendors v ON v.id=p.vendor_id
         WHERE $2 AND p.status IN ('ordered','partially_received')
           AND inventory_resource_visible('purchase',p.id,$1,$3,true)
         UNION ALL
         SELECT jsonb_build_object('key','lot:'||l.id,'kind','expiring_lot','title',i.name,'detail',l.lot_number,
            'due',l.expiry_date,'path','/operations?tab=lots')
         FROM inventory_lots l JOIN items i ON i.id=l.item_id
         WHERE $2 AND l.status='available' AND l.expiry_date<=$5 AND rust_policy_visible(i.access_policy_id,$1,false)
         UNION ALL
         SELECT jsonb_build_object('key','maintenance:'||s.id,'kind','maintenance','title',i.name,
            'detail',s.maintenance_type||coalesce(' · '||a.asset_code,''),
            'due',CASE WHEN s.next_due_at IS NULL THEN null ELSE {next_due} END,
            'path',CASE WHEN $2 THEN '/maintenance?tab=schedules' WHEN a.id IS NULL THEN '/items/'||i.id
              ELSE '/items/'||i.id||'/assets/'||a.id END)
         FROM maintenance_schedules s JOIN items i ON i.id=s.item_id
           LEFT JOIN asset_instances a ON a.id=s.asset_instance_id
         WHERE s.active AND ($2 OR s.responsible_person_id=$1) AND ({attention})<>'current'
           AND rust_policy_visible(i.access_policy_id,$1,false)
         UNION ALL
         SELECT jsonb_build_object('key','request:'||r.id,'kind',r.kind,'title',i.name,'detail',u.name||' · '||r.notes,
            'due',null,'section','requests','focus',r.id::text)
         FROM member_requests r JOIN items i ON i.id=r.item_id JOIN app_users u ON u.id=r.requester_id
         WHERE r.status<>'resolved' AND ($2 OR r.requester_id=$1) AND rust_policy_visible(i.access_policy_id,$1,false)
         UNION ALL
         SELECT jsonb_build_object('key','loan:'||l.id,
            'kind',CASE WHEN l.collected<c.quantity THEN 'collection' ELSE 'provider_return' END,
            'title',l.provider||' · '||i.name,'detail',(l.collected-l.returned)||' / '||c.quantity,
            'due',CASE WHEN l.collected<c.quantity THEN c.available_from ELSE c.return_due END,'path','/operations?tab=loans')
         FROM loan_arrangements l JOIN equipment_commitments c ON c.id=l.commitment_id JOIN items i ON i.id=c.item_id
           JOIN storage_locations p ON p.id=l.provider_location_id
         WHERE $2 AND NOT c.cancelled AND l.returned<>c.quantity
           AND rust_policy_visible(i.access_policy_id,$1,false) AND rust_policy_visible(p.access_policy_id,$1,false)",
        created = local_date.replace("{}", "r.created_at"),
        next_due = local_date.replace("{}", "s.next_due_at"),
    );
    let mut rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(me)
        .bind(warehouse)
        .bind(admin)
        .bind(business_timezone())
        .bind(today + LOT_EXPIRY_WARNING_DAYS * DAY)
        .fetch_all(&mut **tx)
        .await?;
    let balances = custody::balances(ctx, &mut *tx, (!warehouse).then_some(me)).await?;
    let events: Vec<Uuid> = balances
        .iter()
        .filter_map(|balance| balance["eventOccurrenceId"].as_str()?.parse().ok())
        .collect();
    let ends: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id,end_date FROM event_occurrences WHERE id=ANY($1)")
            .bind(&events)
            .fetch_all(&mut **tx)
            .await?;
    for balance in balances {
        let Some(event) = balance["eventOccurrenceId"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            continue;
        };
        let Some(&(_, end)) = ends.iter().find(|(id, _)| *id == event) else {
            continue;
        };
        if end >= today {
            continue;
        }
        let key = balance["key"].as_str().unwrap_or_default().to_string();
        rows.push(json!({"key":format!("return:{key}"),"kind":"overdue_return",
            "title":balance["name"],"detail":format!("{} · {}",
                balance["person"].as_str().unwrap_or_default(), balance["checkedOut"]),
            "due":end,"path":if warehouse { "/checked-out".to_string() } else { equipment("custody", &key) }}));
    }
    for row in &mut rows {
        let fields = row.as_object_mut().expect("action object");
        let section = fields.remove("section");
        let focus = fields.remove("focus");
        if let (Some(Value::String(section)), Some(Value::String(focus))) = (section, focus) {
            fields.insert("path".into(), Value::String(equipment(&section, &focus)));
        }
    }
    Ok(rows)
}

pub(crate) async fn inbox(ctx: &Ctx, pool: &PgPool) -> Result<Vec<Value>, Failure> {
    let mut tx = pool.begin().await?;
    let mut rows = live_actions(ctx, &mut tx).await?;
    let reminders: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT action_key,remind_at FROM action_reminders WHERE user_id=$1")
            .bind(ctx.actor_id())
            .fetch_all(&mut *tx)
            .await?;
    for row in &mut rows {
        let key = row["key"].as_str().unwrap_or_default();
        let remind = reminders
            .iter()
            .find(|(action, _)| action == key)
            .and_then(|(_, at)| *at);
        row["remindAt"] = json!(remind);
    }
    rows.sort_by(|a, b| {
        let due = |row: &Value| row["due"].as_i64().unwrap_or(i64::MAX);
        due(a)
            .cmp(&due(b))
            .then_with(|| a["key"].as_str().cmp(&b["key"].as_str()))
    });
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            json!({"key":row["key"],"kind":row["kind"],"title":row["title"],"detail":row["detail"],
                    "due":row["due"],"path":row["path"],"remindAt":row["remindAt"]})
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReminderInput {
    key: Option<String>,
    remind_at: Option<i64>,
}

pub(crate) async fn remind(ctx: &Ctx, pool: &PgPool, input: ReminderInput) -> Result<(), Failure> {
    let Some(key) = input.key else {
        return Err(Failure::Validation("key: must not be null".into()));
    };
    if key.chars().count() > 255 {
        return Err(Failure::Validation(
            "key: must be at most 255 characters".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM app_users WHERE id=$1 FOR UPDATE")
        .bind(ctx.actor_id())
        .execute(&mut *tx)
        .await?;
    if !live_actions(ctx, &mut tx)
        .await?
        .iter()
        .any(|action| action["key"].as_str() == Some(key.as_str()))
    {
        return Err(Failure::NotFound);
    }
    let now = timestamp(&mut tx).await?;
    if input
        .remind_at
        .is_some_and(|at| at < now || at > now + 30 * DAY)
    {
        return Err(Failure::Invalid(
            "Choose a reminder within the next 30 days".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO action_reminders (id,created_at,updated_at,user_id,action_key,remind_at)
         VALUES ($1,$2,$2,$3,$4,$5)
         ON CONFLICT (user_id,action_key) DO UPDATE SET remind_at=excluded.remind_at,updated_at=excluded.updated_at",
    )
    .bind(Uuid::new_v4())
    .bind(now)
    .bind(ctx.actor_id())
    .bind(key)
    .bind(input.remind_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Due reminders become one notice each (`reminders` worker job).
pub(crate) async fn deliver_reminders(pool: &PgPool) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    let due: Vec<(Uuid, Uuid, i64, bool)> = sqlx::query_as(
        "SELECT r.id,r.user_id,r.remind_at,u.active FROM action_reminders r JOIN app_users u ON u.id=r.user_id
         WHERE r.remind_at<=(extract(epoch FROM now())*1000)::bigint
         ORDER BY r.remind_at FOR UPDATE OF r SKIP LOCKED LIMIT 100",
    )
    .fetch_all(&mut *tx)
    .await?;
    let now = timestamp(&mut tx).await?;
    for (id, user, at, active) in due {
        if active {
            notices::enqueue(
                &mut tx,
                user,
                None,
                "action_reminder",
                Some(format!("reminder:{id}:{at}")),
                json!({"path":"/","reminder":true}),
                now,
            )
            .await?;
        }
        sqlx::query("UPDATE action_reminders SET remind_at=NULL,updated_at=$2 WHERE id=$1")
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// One generic daily notice for currently authorized pickup, overdue-order, expiry or maintenance work
/// (`digests` worker job, hourly; the per-day dedupe key makes later runs of the day no-ops). Same
/// recipient rules as the Quarkus `NotificationTaskService.digest`.
pub(crate) async fn deliver_digests(pool: &PgPool) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(659743253)")
        .fetch_one(&mut *tx)
        .await?;
    if !locked {
        return Ok(());
    }
    // Business dates are midnight-UTC epoch milliseconds of the local calendar day.
    let (today, warning, label): (i64, i64, String) = sqlx::query_as(
        "SELECT (extract(epoch FROM d)*1000)::bigint,(extract(epoch FROM d+30)*1000)::bigint,d::text
         FROM (SELECT (now() AT TIME ZONE $1)::date AS d) day",
    )
    .bind(business_timezone())
    .fetch_one(&mut *tx)
    .await?;
    let key = format!("daily:{label}");
    let now = timestamp(&mut tx).await?;
    let mut after = Uuid::nil();
    loop {
        let recipients: Vec<Uuid> = sqlx::query_scalar(
            "SELECT u.id FROM app_users u WHERE u.active=true AND u.role<>'tenant'
             AND (
               EXISTS(SELECT 1 FROM orders o LEFT JOIN event_occurrences e ON e.id=o.event_occurrence_id
                 WHERE (u.role IN ('warehouse_crew','admin') OR o.created_by=u.id)
                 AND (o.status='ready' OR e.end_date<$2 AND EXISTS(SELECT 1 FROM order_lines line WHERE line.order_id=o.id
                   AND line.handed_over_quantity-line.returned_quantity-line.damaged_quantity-line.consumed_quantity-line.written_off_quantity>0))
                 AND inventory_resource_visible('order',o.id,u.id,u.role='admin',true))
               OR u.role IN ('warehouse_crew','admin') AND EXISTS(SELECT 1 FROM inventory_lots l WHERE l.status='available' AND l.expiry_date<=$3
                 AND inventory_resource_visible('item',l.item_id,u.id,u.role='admin',true))
               OR EXISTS(SELECT 1 FROM maintenance_schedules s JOIN items i ON i.id=s.item_id LEFT JOIN asset_instances a ON a.id=s.asset_instance_id
                 WHERE s.active=true AND (u.role IN ('warehouse_crew','admin') OR s.responsible_person_id=u.id)
                 AND (s.warning_window IS NULL OR s.interval_type='date' AND (s.next_due_at IS NULL OR s.next_due_at<=(extract(epoch FROM now())*1000)::bigint+s.warning_window*86400000::bigint)
                   OR s.interval_type='operating_hours' AND (s.next_due_value IS NULL OR coalesce(a.operating_hours,i.current_operating_hours)+s.warning_window>=s.next_due_value)
                   OR s.interval_type='usage_count' AND (s.next_due_value IS NULL OR (SELECT coalesce(sum(sign(t.quantity)),0) FROM stock_transactions t
                     WHERE t.item_id=s.item_id AND t.type='checkout' AND (s.asset_instance_id IS NULL OR t.asset_instance_id=s.asset_instance_id))+s.warning_window>=s.next_due_value))
                 AND inventory_resource_visible('item',s.item_id,u.id,u.role='admin',true))
             ) AND u.id>$1 ORDER BY u.id LIMIT 200",
        )
        .bind(after)
        .bind(today)
        .bind(warning)
        .fetch_all(&mut *tx)
        .await?;
        for recipient in &recipients {
            notices::enqueue(
                &mut tx,
                *recipient,
                None,
                "action_digest",
                Some(key.clone()),
                json!({"path":"/","reminder":true}),
                now,
            )
            .await?;
        }
        match recipients.last() {
            Some(last) if recipients.len() == 200 => after = *last,
            _ => break,
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Notification delivery worker: resolves each claimed notice's recipient against the current account and resource
/// access (never cached permissions), then posts it to the recipient's channels.
pub(crate) async fn deliver_notifications(pool: &PgPool) -> Result<(), sqlx::Error> {
    for _ in 0..20 {
        let Some(delivery) = notices::outbound::claim(pool).await? else {
            return Ok(());
        };
        match recipient(pool, delivery.recipient, delivery.order, delivery.item).await {
            Ok(recipient) => notices::outbound::deliver(pool, delivery, recipient).await?,
            Err(error) => {
                tracing::warn!(delivery = %delivery.id, %error, "Notification recipient lookup failed; delivery will retry");
                notices::outbound::retry(pool, &delivery).await?;
            }
        }
    }
    Ok(())
}

async fn recipient(
    pool: &PgPool,
    id: Uuid,
    order: Option<Uuid>,
    item: Option<Uuid>,
) -> Result<notices::outbound::Recipient, sqlx::Error> {
    let row: Option<(bool, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT u.active
              AND ($2::uuid IS NULL OR inventory_resource_visible('order',$2,u.id,u.role='admin',u.role<>'tenant'))
              AND ($3::uuid IS NULL OR inventory_resource_visible('item',$3,u.id,u.role='admin',u.role<>'tenant')),
                nullif(btrim(u.email),''),u.ntfy_topic,u.webhook_url
         FROM app_users u WHERE u.id=$1",
    )
    .bind(id)
    .bind(order)
    .bind(item)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((true, email, ntfy_topic, webhook_url)) => notices::outbound::Recipient {
            allowed: true,
            email,
            ntfy_topic,
            webhook_url,
        },
        _ => notices::outbound::Recipient {
            allowed: false,
            email: None,
            ntfy_topic: None,
            webhook_url: None,
        },
    })
}
