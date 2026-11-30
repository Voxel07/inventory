//! Person-scoped relational export and deliberate pseudonymization; stock facts retain their actor UUIDs.

use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::integration::api;
use crate::notification::api as notices;
use crate::operations::kernel::Ctx;
use crate::operations::{accounts::lifecycle, kernel::Failure, kernel::timestamp};

const MAX_BYTES: usize = 25 * 1024 * 1024;
const MAX_ROWS: usize = 25_000;
const README: &str = "Person-scoped inventory export. Actor UUIDs link historical facts. Media rows are a manifest; authenticated media endpoints provide the attached files. Free text containing a person's name without a relational link requires a separate review.\n";

/// Minimal ZIP archive writer (stored entries, UTF-8 names).
struct Zip {
    data: Vec<u8>,
    central: Vec<u8>,
    entries: u16,
}

impl Zip {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            central: Vec::new(),
            entries: 0,
        }
    }

    fn add(&mut self, name: &str, content: &[u8]) -> Result<(), Failure> {
        if self.data.len() + content.len() > MAX_BYTES {
            return Err(Failure::TooLarge(
                "Person export exceeds 25 MiB; use an operator-assisted export",
            ));
        }
        let crc = crc32fast::hash(content);
        let offset = self.data.len() as u32;
        let size = content.len() as u32;
        let name = name.as_bytes();
        let mut header = Vec::with_capacity(30 + name.len());
        header.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        header.extend_from_slice(&20u16.to_le_bytes()); // version needed
        header.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        header.extend_from_slice(&0u16.to_le_bytes()); // stored
        header.extend_from_slice(&0u16.to_le_bytes()); // time
        header.extend_from_slice(&0x0021u16.to_le_bytes()); // date 1980-01-01
        header.extend_from_slice(&crc.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&(name.len() as u16).to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        header.extend_from_slice(name);
        self.data.extend_from_slice(&header);
        self.data.extend_from_slice(content);
        self.central
            .extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        self.central.extend_from_slice(&20u16.to_le_bytes()); // made by
        self.central.extend_from_slice(&header[4..30]);
        self.central.extend_from_slice(&0u16.to_le_bytes()); // comment
        self.central.extend_from_slice(&0u16.to_le_bytes()); // disk
        self.central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        self.central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        self.central.extend_from_slice(&offset.to_le_bytes());
        self.central.extend_from_slice(name);
        self.entries += 1;
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        let offset = self.data.len() as u32;
        let size = self.central.len() as u32;
        self.data.extend_from_slice(&self.central);
        self.data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.data.extend_from_slice(&0u16.to_le_bytes());
        self.data.extend_from_slice(&0u16.to_le_bytes());
        self.data.extend_from_slice(&self.entries.to_le_bytes());
        self.data.extend_from_slice(&self.entries.to_le_bytes());
        self.data.extend_from_slice(&size.to_le_bytes());
        self.data.extend_from_slice(&offset.to_le_bytes());
        self.data.extend_from_slice(&0u16.to_le_bytes());
        self.data
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
}

fn ndjson(
    rows: &[Value],
    total: &mut usize,
    remaining_bytes: &mut usize,
) -> Result<Vec<u8>, Failure> {
    let mut output = Vec::new();
    for row in rows {
        *total += 1;
        if *total > MAX_ROWS {
            return Err(Failure::TooLarge(
                "Person export exceeds its safe size; use an operator-assisted export",
            ));
        }
        let line = row.to_string();
        *remaining_bytes = remaining_bytes
            .checked_sub(line.len() + 1)
            .ok_or(Failure::TooLarge(
                "Person export exceeds 25 MiB; use an operator-assisted export",
            ))?;
        output.extend_from_slice(line.as_bytes());
        output.push(b'\n');
    }
    Ok(output)
}

pub(crate) async fn export(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
) -> Result<crate::operations::kernel::Download, Failure> {
    ctx.actor.require(Role::Admin)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM app_users WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    // Every table that references an account, found from the schema's foreign keys.
    let references: Vec<(String, Vec<String>, Vec<String>)> = sqlx::query_as(
        "WITH refs AS (
           SELECT fk.conrelid, array_agg(DISTINCT a.attname::text ORDER BY a.attname::text) AS columns
           FROM pg_catalog.pg_constraint fk
           JOIN pg_catalog.pg_attribute a ON a.attrelid=fk.conrelid AND a.attnum=ANY(fk.conkey)
           WHERE fk.contype='f' AND fk.confrelid='app_users'::regclass
           GROUP BY fk.conrelid
         )
         SELECT t.relname::text,refs.columns,ARRAY(
           SELECT a.attname::text FROM pg_catalog.pg_constraint pk
           CROSS JOIN LATERAL unnest(pk.conkey) WITH ORDINALITY AS k(attnum,ordinal)
           JOIN pg_catalog.pg_attribute a ON a.attrelid=pk.conrelid AND a.attnum=k.attnum
           WHERE pk.contype='p' AND pk.conrelid=t.oid ORDER BY k.ordinal
         )
         FROM refs JOIN pg_catalog.pg_class t ON t.oid=refs.conrelid
         JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
         WHERE n.nspname=current_schema() AND t.relname NOT IN ('revoked_sessions','notifications','app_users')
         ORDER BY t.relname",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut stores = vec![(
        "app_users".to_owned(),
        vec!["id".to_owned()],
        vec!["id".to_owned()],
    )];
    stores.extend(references);
    let mut entries = Vec::new();
    let mut total = 0;
    let mut remaining_bytes = MAX_BYTES - README.len();
    for (table, columns, keys) in &stores {
        if !identifier(table) || columns.iter().chain(keys).any(|column| !identifier(column)) {
            return Err(Failure::Unavailable("Invalid schema identifier"));
        }
        let predicate = columns
            .iter()
            .map(|column| format!("r.{column}=$1"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let order = if keys.is_empty() {
            "to_jsonb(r)::text".into()
        } else {
            keys.iter()
                .map(|key| format!("r.{key}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let sql = format!(
            "SELECT to_jsonb(r) FROM {table} r WHERE {predicate} ORDER BY {order} LIMIT $2"
        );
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind((MAX_ROWS - total + 1) as i64)
            .fetch_all(&mut *tx)
            .await?;
        entries.push((
            format!("{table}.ndjson"),
            ndjson(&rows, &mut total, &mut remaining_bytes)?,
        ));
    }
    let notifications = notices::personal_data(&mut tx, id, (MAX_ROWS - total + 1) as i64).await?;
    entries.push((
        "notifications.ndjson".into(),
        ndjson(&notifications, &mut total, &mut remaining_bytes)?,
    ));
    let attendees: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM event_attendees r WHERE r.person_id IN (SELECT id FROM event_people WHERE user_id=$1)
         ORDER BY r.id LIMIT $2",
    )
    .bind(id)
    .bind((MAX_ROWS - total + 1) as i64)
    .fetch_all(&mut *tx)
    .await?;
    entries.push((
        "event_attendees.ndjson".into(),
        ndjson(&attendees, &mut total, &mut remaining_bytes)?,
    ));
    tx.commit().await?;
    let mut zip = Zip::new();
    zip.add("README.txt", README.as_bytes())?;
    for (name, content) in entries {
        zip.add(&name, &content)?;
    }
    Ok(crate::operations::kernel::Download {
        name: format!("inventory-person-{id}.zip"),
        content_type: "application/zip",
        body: zip.finish(),
    })
}

#[derive(Deserialize)]
pub(crate) struct EraseInput {
    revision: Option<i64>,
    reason: Option<String>,
}

pub(crate) async fn pseudonymize(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: EraseInput,
) -> Result<(), Failure> {
    let Some(revision) = input.revision else {
        return Err(Failure::Validation("revision: must not be null".into()));
    };
    let reason = input.reason.as_deref().map(str::trim).unwrap_or_default();
    if reason.is_empty() {
        return Err(Failure::Validation("reason: must not be blank".into()));
    }
    if reason.chars().count() > 1000 {
        return Err(Failure::Validation(
            "reason: must be at most 1000 characters".into(),
        ));
    }
    ctx.actor.require(Role::Admin)?;
    let mut tx = pool.begin().await?;
    let (keepers, resources): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM storage_locations WHERE keeper_user_id=$1),
            (SELECT count(*) FROM inventory_access_policies p WHERE p.owner_user_id=$1 AND (
               EXISTS(SELECT 1 FROM items i WHERE i.access_policy_id=p.id)
               OR EXISTS(SELECT 1 FROM storage_locations l WHERE l.access_policy_id=p.id)
               OR EXISTS(SELECT 1 FROM assemblies a WHERE a.access_policy_id=p.id)))
            + (SELECT count(*) FROM inventory_access_groups WHERE owner_user_id=$1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let custody = crate::operations::stock::custody::balances(ctx, &mut tx, Some(id)).await?;
    if !custody.is_empty() || keepers > 0 || resources > 0 {
        return Err(Failure::Conflict(
            "Resolve custody, keeper assignments and private ownership before pseudonymization",
        ));
    }
    lifecycle::set_status(ctx, &mut tx, id, false, revision, reason).await?;
    let now = timestamp(&mut tx).await?;
    let alias = format!("Former member {}", &id.to_string()[..8]);
    sqlx::query(
        "UPDATE app_users SET name=$2,email='',ntfy_topic=NULL,webhook_url=NULL,mobile_navigation=NULL,
           factions='[]',role='tenant',roles='[\"tenant\"]',updated_at=$3 WHERE id=$1",
    )
    .bind(id)
    .bind(&alias)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE event_people SET name=$2,updated_at=$3 WHERE user_id=$1")
        .bind(id)
        .bind(&alias)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE event_attendees SET notes=NULL WHERE person_id IN (SELECT id FROM event_people WHERE user_id=$1)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    for sql in [
        "DELETE FROM inventory_access_grants WHERE user_id=$1",
        "DELETE FROM inventory_access_group_members WHERE user_id=$1",
        "DELETE FROM action_reminders WHERE user_id=$1",
    ] {
        sqlx::query(sql).bind(id).execute(&mut *tx).await?;
    }
    notices::erase(&mut tx, id).await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "user",
            aggregate_id: id,
            event_type: "user.pseudonymized",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"reason":reason,"retained":"Historical actor UUIDs and external identity blocking key"}),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
