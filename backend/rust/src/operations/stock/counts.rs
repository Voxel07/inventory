//! Inventory counts (Quarkus contract): scope snapshot at creation, count and optional recount, approval by a
//! different administrator for organization variances, and posting of the approved quantities.

use std::collections::{HashMap, HashSet};

use crate::operations::contracts::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::stock::ledger::{self, Movement};
use crate::operations::{kernel::Failure, kernel::like_pattern, kernel::timestamp};
use crate::platform::api::business_timezone;

const STATES: [&str; 7] = [
    "draft",
    "counting",
    "awaiting_recount",
    "awaiting_approval",
    "approved",
    "posted",
    "cancelled",
];

/// Blind counts reveal expected quantities only at review, after the recount observation.
/// A count session as the API returns it.
#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CountSession {
    pub(crate) id: Uuid,
    pub(crate) session_number: String,
    pub(crate) location_id: Option<Uuid>,
    pub(crate) category: Option<String>,
    pub(crate) item_id: Option<Uuid>,
    pub(crate) blind_count: bool,
    pub(crate) status: String,
    pub(crate) created_by_id: Uuid,
    pub(crate) approved_by_id: Option<Uuid>,
    pub(crate) started_at: Option<i64>,
    pub(crate) completed_at: Option<i64>,
    pub(crate) approved_at: Option<i64>,
    pub(crate) notes: Option<String>,
    #[sqlx(skip)]
    pub(crate) lines: Vec<CountLine>,
}

/// One counted position of a session.
#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CountLine {
    #[serde(skip)]
    count_session_id: Uuid,
    pub(crate) id: Uuid,
    pub(crate) item_id: Uuid,
    pub(crate) item_name: String,
    pub(crate) asset_instance_id: Option<Uuid>,
    pub(crate) asset_code: Option<String>,
    pub(crate) lot_id: Option<Uuid>,
    pub(crate) location_id: Uuid,
    /// Hidden while a blind count is being counted.
    pub(crate) expected_quantity: Option<i32>,
    pub(crate) counted_quantity: Option<i32>,
    pub(crate) recounted_quantity: Option<i32>,
    pub(crate) approved_quantity: Option<i32>,
    pub(crate) variance_quantity: Option<i32>,
    pub(crate) counted_by_id: Option<Uuid>,
    pub(crate) notes: Option<String>,
}

const SESSION: &str = "SELECT c.id,c.session_number,c.location_id,c.category,c.item_id,c.blind_count,c.status,
    c.created_by AS created_by_id,c.approved_by AS approved_by_id,c.started_at,c.completed_at,c.approved_at,c.notes
    FROM inventory_count_sessions c";

/// The sessions with their lines, in line creation order.
async fn with_lines(
    connection: &mut PgConnection,
    mut sessions: Vec<CountSession>,
) -> Result<Vec<CountSession>, Failure> {
    let ids: Vec<Uuid> = sessions.iter().map(|session| session.id).collect();
    let lines: Vec<CountLine> = sqlx::query_as(
        "SELECT l.count_session_id,l.id,i.id AS item_id,i.name AS item_name,l.asset_instance_id,a.asset_code,l.lot_id,
            l.location_id,l.expected_quantity,l.counted_quantity,l.recounted_quantity,l.approved_quantity,
            l.variance_quantity,l.counted_by AS counted_by_id,l.notes
         FROM inventory_count_lines l JOIN items i ON i.id=l.item_id LEFT JOIN asset_instances a ON a.id=l.asset_instance_id
         WHERE l.count_session_id=ANY($1) ORDER BY l.created_at,l.id",
    )
    .bind(&ids)
    .fetch_all(&mut *connection)
    .await?;
    for mut line in lines {
        let Some(session) = sessions
            .iter_mut()
            .find(|session| session.id == line.count_session_id)
        else {
            continue;
        };
        if session.blind_count
            && matches!(
                session.status.as_str(),
                "draft" | "counting" | "awaiting_recount"
            )
        {
            line.expected_quantity = None;
        }
        session.lines.push(line);
    }
    Ok(sessions)
}

/// Every line's item and place must be editable by the actor.
const OPERABLE: &str = "NOT EXISTS (SELECT 1 FROM inventory_count_lines l JOIN items i ON i.id=l.item_id
    JOIN storage_locations p ON p.id=l.location_id WHERE l.count_session_id=c.id
      AND NOT (rust_policy_visible(i.access_policy_id,$1,true) AND rust_policy_visible(p.access_policy_id,$1,true)))";

async fn view(connection: &mut PgConnection, id: Uuid) -> Result<CountSession, Failure> {
    let sql = format!("{SESSION} WHERE c.id=$1");
    let session = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *connection)
        .await?;
    with_lines(connection, vec![session])
        .await?
        .pop()
        .ok_or(Failure::NotFound)
}

pub(crate) fn optional_text(value: Option<String>, field: &str) -> Result<Option<String>, Failure> {
    match value {
        Some(value) if value.chars().count() > 255 => Err(Failure::Validation(format!(
            "{field}: must be at most 255 characters"
        ))),
        other => Ok(other),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Filters {
    #[serde(default)]
    search: String,
    status: Option<String>,
    location_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    filters: Filters,
) -> Result<crate::operations::kernel::Paged<CountSession>, Failure> {
    let status = filters
        .status
        .as_deref()
        .filter(|status| !status.trim().is_empty());
    if status
        .is_some_and(|status| !STATES.contains(&status) && !matches!(status, "open" | "history"))
    {
        return Err(Failure::Invalid("Unknown count status".into()));
    }
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let staff = ctx.actor.account.role >= Role::WarehouseCrew;
    let sql = format!(
        "{SESSION}
         LEFT JOIN storage_locations scope ON scope.id=c.location_id LEFT JOIN items subject ON subject.id=c.item_id
         WHERE NOT EXISTS (SELECT 1 FROM inventory_count_lines l JOIN items i ON i.id=l.item_id
             JOIN storage_locations p ON p.id=l.location_id WHERE l.count_session_id=c.id
             AND (NOT rust_policy_visible(i.access_policy_id,$1,false) OR NOT rust_policy_visible(p.access_policy_id,$1,false)
               OR NOT $2 AND (i.access_policy_id IS NULL OR p.access_policy_id IS NULL)))
           AND (CASE WHEN $3::text IS NULL THEN true WHEN $3='open' THEN c.status NOT IN ('posted','cancelled')
             WHEN $3='history' THEN c.status IN ('posted','cancelled') ELSE c.status=$3 END)
           AND ($4='' OR concat_ws(' ',c.session_number,scope.name,subject.name) ILIKE '%'||$4||'%'
             OR EXISTS (SELECT 1 FROM inventory_count_lines l JOIN items i ON i.id=l.item_id
               LEFT JOIN asset_instances a ON a.id=l.asset_instance_id LEFT JOIN inventory_lots lot ON lot.id=l.lot_id
               WHERE l.count_session_id=c.id AND concat_ws(' ',i.name,i.sku,a.asset_code,lot.lot_number) ILIKE '%'||$4||'%'))
           AND ($5::uuid IS NULL OR c.location_id=$5
             OR EXISTS (SELECT 1 FROM inventory_count_lines l WHERE l.count_session_id=c.id AND l.location_id=$5))
         ORDER BY c.created_at DESC,c.id DESC LIMIT $6 OFFSET $7"
    );
    let mut connection = pool.acquire().await?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(staff)
        .bind(status)
        .bind(like_pattern(filters.search.trim()))
        .bind(filters.location_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *connection)
        .await?;
    Ok(page.paged(with_lines(&mut connection, rows).await?))
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<CountSession, Failure> {
    let mut connection = pool.acquire().await?;
    let sql = format!("{SESSION} WHERE c.id=$2 AND {OPERABLE}");
    let session: CountSession = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Failure::NotFound)?;
    with_lines(&mut connection, vec![session])
        .await?
        .pop()
        .ok_or(Failure::NotFound)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CountInput {
    session_number: Option<String>,
    location_id: Option<Uuid>,
    category: Option<String>,
    item_id: Option<Uuid>,
    #[serde(default)]
    blind_count: bool,
    notes: Option<String>,
}

async fn record(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    event: &str,
    payload: Value,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "inventory_count",
            aggregate_id: id,
            event_type: event,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload,
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    input: CountInput,
) -> Result<CountSession, Failure> {
    let notes = optional_text(input.notes, "notes")?;
    let category = optional_text(input.category, "category")?
        .map(|category| category.trim().to_string())
        .filter(|category| !category.is_empty());
    let mut tx = pool.begin().await?;
    if let Some(location) = input.location_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM storage_locations WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false)")
            .bind(location)
            .bind(ctx.actor_id())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    if let Some(item) = input.item_id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM items WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false)",
        )
        .bind(item)
        .bind(ctx.actor_id())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    }
    let id = Uuid::new_v4();
    let number = match input
        .session_number
        .as_deref()
        .map(str::trim)
        .filter(|number| !number.is_empty())
    {
        Some(number) => crate::operations::kernel::validated_text(number, 255, "Session number")?,
        None => {
            let year: i32 =
                sqlx::query_scalar("SELECT extract(year FROM now() AT TIME ZONE $1)::int")
                    .bind(business_timezone())
                    .fetch_one(&mut *tx)
                    .await?;
            format!(
                "COUNT-{year}-{}",
                id.simple().to_string()[..8].to_ascii_uppercase()
            )
        }
    };
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM inventory_count_sessions WHERE session_number=$1)",
    )
    .bind(&number)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Err(Failure::Conflict("Count session number already exists"));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "INSERT INTO inventory_count_sessions (id,session_number,location_id,item_id,category,blind_count,status,
           created_by,notes,started_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,'counting',$7,$8,$9,$9,$9)",
    )
    .bind(id)
    .bind(&number)
    .bind(input.location_id)
    .bind(input.item_id)
    .bind(&category)
    .bind(input.blind_count)
    .bind(ctx.actor_id())
    .bind(notes)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // Snapshot of the scope: bulk/lot positions and active serialized assets in the place and below it.
    let lines = sqlx::query(
        "WITH RECURSIVE subtree AS (SELECT id FROM storage_locations WHERE id=$2
           UNION ALL SELECT l.id FROM storage_locations l JOIN subtree s ON l.parent_location_id=s.id)
         INSERT INTO inventory_count_lines (id,count_session_id,item_id,location_id,lot_id,asset_instance_id,
           expected_quantity,expected_asset_version,expected_asset_state,created_at,updated_at)
         SELECT gen_random_uuid(),$1,p.item_id,p.location_id,p.lot_id,NULL,p.quantity_on_hand,NULL,NULL,$6,$6
         FROM inventory_positions p JOIN items i ON i.id=p.item_id JOIN storage_locations l ON l.id=p.location_id
         WHERE i.tracking_mode<>'serialized' AND rust_policy_visible(i.access_policy_id,$5,false)
           AND rust_policy_visible(l.access_policy_id,$5,false)
           AND ($2::uuid IS NULL OR p.location_id IN (SELECT id FROM subtree)) AND ($3::uuid IS NULL OR p.item_id=$3)
           AND ($4::text IS NULL OR lower(i.category)=lower($4))
         UNION ALL
         SELECT gen_random_uuid(),$1,a.item_id,a.current_location_id,NULL,a.id,1,a.version,a.availability_status,$6,$6
         FROM asset_instances a JOIN items i ON i.id=a.item_id JOIN storage_locations l ON l.id=a.current_location_id
         WHERE a.active AND i.tracking_mode='serialized' AND rust_policy_visible(i.access_policy_id,$5,false)
           AND rust_policy_visible(l.access_policy_id,$5,false)
           AND ($2::uuid IS NULL OR a.current_location_id IN (SELECT id FROM subtree)) AND ($3::uuid IS NULL OR a.item_id=$3)
           AND ($4::text IS NULL OR lower(i.category)=lower($4))",
    )
    .bind(id)
    .bind(input.location_id)
    .bind(input.item_id)
    .bind(&category)
    .bind(ctx.actor_id())
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    require_operation(ctx, &mut tx, id).await?;
    if input.item_id.is_none() && input.location_id.is_none() {
        ctx.actor.require(Role::WarehouseCrew)?;
    }
    if lines == 0 {
        return Err(Failure::Conflict(
            "No inventory matches the requested count scope",
        ));
    }
    record(
        ctx,
        &mut tx,
        id,
        "count.created",
        json!({"sessionNumber":number,"lineCount":lines}),
        now,
    )
    .await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

async fn require_operation(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    let sql = format!("SELECT {OPERABLE} FROM inventory_count_sessions c WHERE c.id=$2");
    let allowed: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    if !allowed {
        return Err(Failure::Forbidden(
            "You cannot edit all items and places of this count",
        ));
    }
    Ok(())
}

/// Locks the session and checks the actor may operate on every line.
async fn locked(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(String, String), Failure> {
    let row: (String, String) = sqlx::query_as(
        "SELECT status,session_number FROM inventory_count_sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)?;
    require_operation(ctx, tx, id).await?;
    Ok(row)
}

async fn finish(mut tx: Transaction<'_, Postgres>, id: Uuid) -> Result<CountSession, Failure> {
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize, Default)]
pub(crate) struct CommandInput {
    pub(crate) notes: Option<String>,
}

async fn set_notes(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    notes: Option<&str>,
    now: i64,
) -> Result<(), Failure> {
    sqlx::query(
        "UPDATE inventory_count_sessions SET notes=coalesce($2,notes),updated_at=$3 WHERE id=$1",
    )
    .bind(id)
    .bind(notes)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn start(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: CommandInput,
) -> Result<CountSession, Failure> {
    let mut tx = pool.begin().await?;
    let (status, _) = locked(ctx, &mut tx, id).await?;
    if status != "counting" {
        if status != "draft" {
            return Err(Failure::Conflict("Inventory count cannot be started"));
        }
        let now = timestamp(&mut tx).await?;
        sqlx::query(
            "UPDATE inventory_count_sessions SET status='counting',started_at=$2 WHERE id=$1",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        set_notes(&mut tx, id, input.notes.as_deref(), now).await?;
    }
    finish(tx, id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LineInput {
    line_id: Option<Uuid>,
    #[serde(default)]
    quantity: i32,
    notes: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct SubmissionInput {
    #[serde(default)]
    lines: Vec<LineInput>,
    notes: Option<String>,
}

pub(crate) async fn submit(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: SubmissionInput,
) -> Result<CountSession, Failure> {
    submission(ctx, pool, id, input, false).await
}

pub(crate) async fn recount(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: SubmissionInput,
) -> Result<CountSession, Failure> {
    submission(ctx, pool, id, input, true).await
}

/// Records counted (or recounted) quantities; a complete count with variance asks for a recount first.
pub(crate) async fn submission(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: SubmissionInput,
    recount: bool,
) -> Result<CountSession, Failure> {
    if input.lines.is_empty() || input.lines.len() > 2000 {
        return Err(Failure::Validation(
            "lines: size must be between 1 and 2000".into(),
        ));
    }
    if input
        .lines
        .iter()
        .any(|line| line.line_id.is_none() || line.quantity < 0)
    {
        return Err(Failure::Validation(
            "lines: lineId is required and quantity must be greater than or equal to 0".into(),
        ));
    }
    let notes = optional_text(input.notes, "notes")?;
    let mut tx = pool.begin().await?;
    let (status, number) = locked(ctx, &mut tx, id).await?;
    if status
        != if recount {
            "awaiting_recount"
        } else {
            "counting"
        }
    {
        return Err(Failure::Conflict(
            "Inventory count is not ready for this submission",
        ));
    }
    let now = timestamp(&mut tx).await?;
    let targets: Vec<_> = input
        .lines
        .iter()
        .map(|line| line.line_id.expect("validated"))
        .collect();
    let locked: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id,asset_instance_id IS NOT NULL FROM inventory_count_lines
         WHERE count_session_id=$1 AND id=ANY($2) ORDER BY id FOR UPDATE",
    )
    .bind(id)
    .bind(&targets)
    .fetch_all(&mut *tx)
    .await?;
    let locked: HashMap<_, _> = locked.into_iter().collect();
    let mut seen = HashSet::new();
    let mut quantities = Vec::with_capacity(targets.len());
    let mut line_notes = Vec::with_capacity(targets.len());
    for (line, target) in input.lines.into_iter().zip(&targets) {
        if !seen.insert(*target) {
            return Err(Failure::Invalid("A count line can occur only once".into()));
        }
        let serialized = locked
            .get(target)
            .copied()
            .ok_or_else(|| Failure::Invalid("Count line does not belong to session".into()))?;
        if serialized && line.quantity > 1 {
            return Err(Failure::Invalid(
                "Serialized asset count must be zero or one".into(),
            ));
        }
        quantities.push(line.quantity);
        line_notes.push(optional_text(line.notes, "lines[].notes")?);
    }
    let column = if recount {
        "recounted_quantity"
    } else {
        "counted_quantity"
    };
    let update = format!(
        "UPDATE inventory_count_lines l SET {column}=submitted.quantity,counted_by=$4,notes=submitted.note,updated_at=$5
         FROM unnest($1::uuid[],$2::int[],$3::text[]) AS submitted(id,quantity,note)
         WHERE l.id=submitted.id"
    );
    sqlx::query(sqlx::AssertSqlSafe(update))
        .bind(&targets)
        .bind(&quantities)
        .bind(&line_notes)
        .bind(ctx.actor_id())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let sql = format!(
        "SELECT bool_and({column} IS NOT NULL),coalesce(bool_or({column} IS NOT NULL AND {column}<>expected_quantity),false)
         FROM inventory_count_lines WHERE count_session_id=$1"
    );
    let (complete, variance): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if complete {
        let next = if !recount && variance {
            "awaiting_recount"
        } else {
            "awaiting_approval"
        };
        sqlx::query("UPDATE inventory_count_sessions SET status=$2,completed_at=$3 WHERE id=$1")
            .bind(id)
            .bind(next)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    set_notes(&mut tx, id, notes.as_deref(), now).await?;
    let event = if !complete {
        "count.progress_saved"
    } else if recount {
        "count.recounted"
    } else {
        "count.counted"
    };
    record(
        ctx,
        &mut tx,
        id,
        event,
        json!({"sessionNumber":number,"variance":variance,"complete":complete}),
        now,
    )
    .await?;
    finish(tx, id).await
}

pub(crate) async fn approve(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: CommandInput,
) -> Result<CountSession, Failure> {
    let mut tx = pool.begin().await?;
    let (status, number) = locked(ctx, &mut tx, id).await?;
    if status != "awaiting_approval" {
        return Err(Failure::Conflict(
            "Inventory count is not awaiting approval",
        ));
    }
    let organization: bool = sqlx::query_scalar(
        "SELECT coalesce(bool_or(i.access_policy_id IS NULL OR p.access_policy_id IS NULL),false)
         FROM inventory_count_lines l JOIN items i ON i.id=l.item_id JOIN storage_locations p ON p.id=l.location_id
         WHERE l.count_session_id=$1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if organization {
        ctx.actor.require(Role::Admin)?;
    }
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM inventory_count_lines WHERE count_session_id=$1
           AND coalesce(recounted_quantity,counted_quantity) IS NULL)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if missing {
        return Err(Failure::Conflict("Count line has no submitted quantity"));
    }
    let own_variance: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM inventory_count_lines WHERE count_session_id=$1 AND counted_by=$2
           AND coalesce(recounted_quantity,counted_quantity)<>expected_quantity)",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_one(&mut *tx)
    .await?;
    if organization && own_variance {
        return Err(Failure::Forbidden(
            "A different administrator must approve a count variance",
        ));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE inventory_count_lines SET approved_quantity=coalesce(recounted_quantity,counted_quantity),
           variance_quantity=coalesce(recounted_quantity,counted_quantity)-expected_quantity,updated_at=$2
         WHERE count_session_id=$1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE inventory_count_sessions SET status='approved',approved_by=$2,approved_at=$3 WHERE id=$1")
        .bind(id)
        .bind(ctx.actor_id())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    set_notes(&mut tx, id, input.notes.as_deref(), now).await?;
    record(
        ctx,
        &mut tx,
        id,
        "count.approved",
        json!({"sessionNumber":number}),
        now,
    )
    .await?;
    finish(tx, id).await
}

type PostLine = (
    Uuid,
    Uuid,
    String,
    bool,
    String,
    Uuid,
    Option<Uuid>,
    Option<Uuid>,
    i32,
    Option<i32>,
    Option<i32>,
    Option<i64>,
    Option<String>,
);

pub(crate) async fn post_count(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: CommandInput,
) -> Result<CountSession, Failure> {
    let mut tx = pool.begin().await?;
    let (status, number) = locked(ctx, &mut tx, id).await?;
    if status == "posted" {
        return finish(tx, id).await;
    }
    if status != "approved" {
        return Err(Failure::Conflict("Inventory count is not approved"));
    }
    let lines: Vec<PostLine> = sqlx::query_as(
        "SELECT l.id,i.id,i.name,i.active,i.tracking_mode,l.location_id,l.lot_id,l.asset_instance_id,l.expected_quantity,
           l.approved_quantity,l.variance_quantity,l.expected_asset_version,l.expected_asset_state
         FROM inventory_count_lines l JOIN items i ON i.id=l.item_id WHERE l.count_session_id=$1 ORDER BY l.created_at,l.id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // All item locks precede asset/position locks, in a stable order.
    let items: Vec<Uuid> = lines.iter().map(|line| line.1).collect();
    sqlx::query("SELECT id FROM items WHERE id=ANY($1) ORDER BY id FOR UPDATE")
        .bind(&items)
        .execute(&mut *tx)
        .await?;
    let now = timestamp(&mut tx).await?;
    for (
        line,
        item,
        name,
        active,
        tracking,
        location,
        lot,
        asset,
        expected,
        approved,
        variance,
        version,
        state,
    ) in lines
    {
        let approved = approved.ok_or(Failure::Conflict("Count line has no submitted quantity"))?;
        if let Some(asset) = asset {
            let current: Option<(bool, Uuid, Option<Uuid>, i64, String, Option<Uuid>)> = sqlx::query_as(
                "SELECT active,item_id,current_location_id,version,availability_status,current_custodian_id
                 FROM asset_instances WHERE id=$1 FOR UPDATE",
            )
            .bind(asset)
            .fetch_optional(&mut *tx)
            .await?;
            let unchanged = current.as_ref().is_some_and(
                |(asset_active, owner, place, current_version, current_state, _)| {
                    active
                        && tracking == "serialized"
                        && *asset_active
                        && *owner == item
                        && *place == Some(location)
                        && version == Some(*current_version)
                        && state.as_deref() == Some(current_state.as_str())
                },
            );
            if !unchanged {
                return Err(Failure::ConflictText(format!(
                    "Asset changed after the count snapshot; create a fresh count for {name}"
                )));
            }
            if approved == 0 {
                let (_, _, _, _, current_state, custodian) = current.expect("checked");
                let held: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM order_line_asset_assignments WHERE asset_instance_id=$1 AND NOT reconciled)",
                )
                .bind(asset)
                .fetch_one(&mut *tx)
                .await?;
                if custodian.is_some()
                    || held
                    || !matches!(
                        current_state.as_str(),
                        "available" | "damaged" | "in_repair" | "in_maintenance"
                    )
                {
                    return Err(Failure::Conflict(
                        "Reserved or outstanding assets require reconciliation before count adjustment",
                    ));
                }
                sqlx::query(
                    "UPDATE asset_instances SET availability_status='lost',condition_status='lost',version=version+1,updated_at=$2 WHERE id=$1",
                )
                .bind(asset)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        } else {
            let position: Option<(Uuid, i32, i32, i32)> = sqlx::query_as(
                "SELECT id,quantity_on_hand,quantity_damaged,quantity_quarantined FROM inventory_positions
                 WHERE item_id=$1 AND location_id=$2 AND lot_id IS NOT DISTINCT FROM $3 FOR UPDATE",
            )
            .bind(item)
            .bind(location)
            .bind(lot)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((position, on_hand, damaged, quarantined)) =
                position.filter(|p| p.1 == expected)
            else {
                return Err(Failure::ConflictText(format!(
                    "Inventory changed after the count snapshot for {name}"
                )));
            };
            let reserved: i64 = sqlx::query_scalar(
                "SELECT coalesce((SELECT reserved FROM rust_fefo_positions($1) WHERE position_id=$2),0)",
            )
            .bind(item)
            .bind(position)
            .fetch_one(&mut *tx)
            .await?;
            if !active
                || tracking == "serialized"
                || i64::from(approved) < reserved + i64::from(damaged) + i64::from(quarantined)
            {
                return Err(Failure::ConflictText(format!(
                    "Count adjustment would remove reserved or held inventory for {name}"
                )));
            }
            let _ = on_hand;
            ledger::set_counted(&mut tx, position, approved, now).await?;
        }
        if let Some(variance) = variance.filter(|variance| *variance != 0) {
            let (source, destination) = if variance < 0 {
                (Some(location), None)
            } else {
                (None, Some(location))
            };
            let reason = format!("Inventory count {number}");
            ledger::record(
                &mut tx,
                &Movement {
                    asset,
                    lot,
                    source,
                    destination,
                    related: Some(("inventory_count", id)),
                    reason: Some(&reason),
                    ..Movement::new(item, "adjusted", variance, ctx.actor_id(), now)
                },
            )
            .await?;
            api::record(
                &mut tx,
                api::Event {
                    aggregate_type: "item",
                    aggregate_id: item,
                    event_type: "stock.changed",
                    actor: ctx.actor_id(),
                    impersonator: ctx.impersonator(),
                    command: None,
                    payload: json!({"itemId":item,"type":"adjusted","quantity":variance}),
                    occurred_at: now,
                },
            )
            .await?;
        }
        let _ = line;
    }
    sqlx::query("UPDATE inventory_count_sessions SET status='posted' WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    set_notes(&mut tx, id, input.notes.as_deref(), now).await?;
    record(
        ctx,
        &mut tx,
        id,
        "count.posted",
        json!({"sessionNumber":number}),
        now,
    )
    .await?;
    finish(tx, id).await
}

pub(crate) async fn cancel(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: CommandInput,
) -> Result<CountSession, Failure> {
    let mut tx = pool.begin().await?;
    let (status, number) = locked(ctx, &mut tx, id).await?;
    if status == "cancelled" {
        return finish(tx, id).await;
    }
    if status == "posted" {
        return Err(Failure::Conflict("Posted counts cannot be cancelled"));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE inventory_count_sessions SET status='cancelled' WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    set_notes(&mut tx, id, input.notes.as_deref(), now).await?;
    record(
        ctx,
        &mut tx,
        id,
        "count.cancelled",
        json!({"sessionNumber":number}),
        now,
    )
    .await?;
    finish(tx, id).await
}
