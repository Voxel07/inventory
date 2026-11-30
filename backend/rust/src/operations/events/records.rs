use crate::operations::contracts::EventInput;
use crate::operations::contracts::EventOccurrence;
use crate::operations::contracts::EventStatus;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::Page;
use crate::operations::kernel::catalog_changed;
use crate::operations::kernel::timestamp;
use crate::operations::kernel::validated_text;
use serde::Deserialize;
use serde_json::Value;
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::Transaction;
use sqlx::types::Json as SqlJson;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use uuid::Uuid;

const COLUMNS: &str = "id, event_type, name, start_date, end_date, status, notes";

type EventRow = (Uuid, String, String, i64, i64, String, Option<String>);

fn event(
    (id, event_type, name, start_date, end_date, status, notes): EventRow,
) -> Result<EventOccurrence, Failure> {
    let status = match status.as_str() {
        "planned" => EventStatus::Planned,
        "completed" => EventStatus::Completed,
        "cancelled" => EventStatus::Cancelled,
        _ => return Err(Failure::Conflict("Event has an unsupported status")),
    };
    Ok(EventOccurrence {
        id,
        event_type,
        name,
        start_date,
        end_date,
        status,
        notes,
    })
}

pub(crate) async fn types(pool: &PgPool) -> Result<Vec<String>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT event_type FROM event_occurrences UNION SELECT event_type FROM factions ORDER BY event_type",
    ).fetch_all(pool).await?)
}

pub(crate) async fn save_in(
    ctx: &Ctx,
    transaction: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
    input: EventInput,
) -> Result<EventOccurrence, Failure> {
    let event_type = normalize_type(&input.event_type)?;
    let start = input.start_date;
    let end = input.end_date.unwrap_or(start);
    if !calendar_date(start) || !calendar_date(end) {
        return Err(Failure::Invalid(
            "Event dates must be calendar dates at midnight UTC".into(),
        ));
    }
    if end < start {
        return Err(Failure::Invalid(
            "Event end date cannot be before its start date".into(),
        ));
    }
    let name = optional_text(input.name, "Event name")?;
    let notes = optional_text(input.notes, "Notes")?;
    let now = timestamp(transaction).await?;
    let (row, action) = if let Some(id) = id {
        let sql = format!(
            "UPDATE event_occurrences SET event_type = $2, name = COALESCE($3, name), start_date = $4,
                 end_date = $5, status = COALESCE($6, status), notes = $7, updated_at = $8
             WHERE id = $1 RETURNING {COLUMNS}"
        );
        let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(event_type)
            .bind(name)
            .bind(start)
            .bind(end)
            .bind(input.status.map(EventStatus::as_str))
            .bind(notes)
            .bind(now)
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or(Failure::NotFound)?;
        (row, "updated")
    } else {
        let id = Uuid::new_v4();
        let name = match name {
            Some(name) => name,
            None => {
                let year: i32 = sqlx::query_scalar(
                    "SELECT extract(year FROM to_timestamp($1::bigint::double precision / 1000) AT TIME ZONE 'UTC')::integer",
                ).bind(start).fetch_one(&mut **transaction).await?;
                validated_text(&format!("{event_type} {year}"), 255, "Event name")?
            }
        };
        let sql = format!(
            "INSERT INTO event_occurrences (id, event_type, name, start_date, end_date, status,
                notes, created_at, updated_at, planned_quantities, used_quantities)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8, '{{}}', '{{}}') RETURNING {COLUMNS}"
        );
        let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(event_type)
            .bind(name)
            .bind(start)
            .bind(end)
            .bind(input.status.unwrap_or_default().as_str())
            .bind(notes)
            .bind(now)
            .fetch_one(&mut **transaction)
            .await?;
        (row, "created")
    };
    let result = event(row)?;
    catalog_changed(ctx, transaction, "events", result.id, action, now).await?;
    Ok(result)
}

pub(crate) async fn delete(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut transaction = pool.begin().await?;
    let now = timestamp(&mut transaction).await?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM event_occurrences WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(Failure::NotFound)?;
    sqlx::query("DELETE FROM planning_overrides WHERE event_id = $1")
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("DELETE FROM event_occurrences WHERE id = $1")
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                Failure::Conflict("Event cannot be deleted while operational records reference it")
            }
            _ => Failure::Database(error),
        })?;
    catalog_changed(ctx, &mut transaction, "events", id, "deleted", now).await?;
    transaction.commit().await?;
    Ok(())
}

pub(crate) fn normalize_type(value: &str) -> Result<String, Failure> {
    validated_text(&value.to_uppercase(), 255, "Event type")
}

fn optional_text(value: Option<String>, label: &str) -> Result<Option<String>, Failure> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|value| validated_text(&value, 255, label))
        .transpose()
}

pub(crate) fn calendar_date(date: i64) -> bool {
    (-62_135_596_800_000..=253_402_214_400_000).contains(&date) && date.rem_euclid(86_400_000) == 0
}

const VIEW: &str = "jsonb_build_object('id',e.id,'created',(e.created_at),'updated',(e.updated_at),
    'eventType',e.event_type,'name',e.name,'eventDate',(e.start_date),
    'startDate',(e.start_date),'endDate',(e.end_date),'status',e.status,
    'notes',e.notes,'orderDeadline',(e.order_deadline),'plannedQuantities',facts.planned,
    'usedQuantities',facts.used,'itemNames',facts.names,'itemIds',facts.ids,
    'quantities',facts.quantities,'_private',facts.private)";
/// Quarkus `EventMetricsService`: order lines of non-cancelled orders and direct movements of the event give
/// nine per-item metrics; an open event reports handed-over units as used, a completed one its frozen usage.
pub(crate) const FACTS:&str="cross join lateral (
    with metric as (
      select l.item_id,m.name,m.q from order_lines l join orders o on o.id=l.order_id
        cross join lateral (values ('requested',l.requested_quantity),('prepared',l.prepared_quantity),
          ('handedOver',l.handed_over_quantity),('returned',l.returned_quantity),('consumed',l.consumed_quantity),
          ('damaged',l.damaged_quantity),('missing',l.missing_quantity),('writtenOff',l.written_off_quantity)) m(name,q)
        where o.event_occurrence_id=e.id and o.status<>'cancelled'
      union all
      select t.item_id,case t.type when 'checkout' then 'handedOver' when 'checkin' then 'returned' when 'consumed' then 'consumed'
          when 'written_off' then case when t.custody_write_off then 'writtenOff' end end,t.quantity
        from stock_transactions t where t.event_occurrence_id=e.id and t.order_id is null
          and (t.related_entity_type is null or t.related_entity_type in ('restock','direct_checkout'))
    ), totals as (
      select m.name,m.item_id,sum(m.q)::int q from metric m join items i on i.id=m.item_id
      where m.name is not null and rust_policy_visible(i.access_policy_id,$1,false) group by m.name,m.item_id
    ), outstanding as (
      select h.item_id,greatest(0,h.q-coalesce(sum(o.q) filter(where o.name in ('returned','consumed','damaged','writtenOff')),0))::int q
      from totals h left join totals o on o.item_id=h.item_id where h.name='handedOver' group by h.item_id,h.q
    ), planned as (
      select i.id,(e.planned_quantities->>i.id::text)::int q from items i
      where e.planned_quantities ? i.id::text and rust_policy_visible(i.access_policy_id,$1,false)
    ), used as (
      select i.id,(e.used_quantities->>i.id::text)::int q from items i
      where e.status='completed' and e.used_quantities ? i.id::text and rust_policy_visible(i.access_policy_id,$1,false)
      union all select item_id,q from totals where name='handedOver' and e.status<>'completed'
    ), ids as (
      select id from planned union select id from used union select item_id from totals where name='requested'
    )
    select coalesce((select jsonb_object_agg(id,q) from planned),'{}') planned,
      coalesce((select jsonb_object_agg(id,q) from used),'{}') used,
      coalesce((select jsonb_object_agg(i.id,i.name) from ids join items i on i.id=ids.id),'{}') names,
      coalesce((select jsonb_agg(id::text order by id::text) from ids),'[]') ids,
      (select jsonb_object_agg(n.name,coalesce((select jsonb_object_agg(t.item_id,t.q) from totals t where t.name=n.name),'{}'))
         from unnest(array['requested','prepared','handedOver','returned','consumed','damaged','missing','writtenOff']) n(name))
        || jsonb_build_object('outstanding',coalesce((select jsonb_object_agg(item_id,q) from outstanding),'{}')) quantities,
      coalesce((select bool_or(i.access_policy_id is not null) from ids join items i on i.id=ids.id),false) private
) facts";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    event_type: Option<String>,
    status: Option<EventStatus>,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: EventQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "WITH page AS MATERIALIZED (SELECT * FROM event_occurrences
        WHERE ($2::text IS NULL OR event_type=$2) AND ($3::text IS NULL OR status=$3)
        ORDER BY start_date DESC,id DESC LIMIT $4 OFFSET $5)
      SELECT {VIEW} FROM page e {FACTS} ORDER BY e.start_date DESC,e.id DESC"
    );
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(
            query
                .event_type
                .as_deref()
                .map(normalize_type)
                .transpose()?,
        )
        .bind(query.status.map(EventStatus::as_str))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

async fn view(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {VIEW} FROM event_occurrences e {FACTS} WHERE e.id=$2");
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    view(ctx, &mut *pool.acquire().await?, id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    event_type: String,
    name: Option<String>,
    start_date: crate::operations::kernel::CalendarDate,
    end_date: Option<crate::operations::kernel::CalendarDate>,
    status: Option<EventStatus>,
    notes: Option<String>,
    planned_quantities: Option<BTreeMap<Uuid, i32>>,
    used_quantities: Option<BTreeMap<Uuid, i32>>,
    order_deadline: Option<i64>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: Input) -> Result<Value, Failure> {
    save(ctx, pool, None, input, None).await
}
pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Input,
) -> Result<Value, Failure> {
    save(ctx, pool, Some(id), input, None).await
}

pub(crate) async fn save_import(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: Input,
    command: Uuid,
) -> Result<Value, Failure> {
    save(ctx, pool, id, input, Some(command)).await
}

async fn save(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: Input,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    use crate::operations::kernel::commands;
    let mut tx = pool.begin().await?;
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
        if let Some(id) = commands::result(ctx, &mut tx, key, "csv.event", &Value::Null).await? {
            return view(ctx, &mut tx, id).await;
        }
    }
    let mut item_ids = BTreeSet::new();
    for quantities in [&input.planned_quantities, &input.used_quantities]
        .into_iter()
        .flatten()
    {
        if quantities.len() > 2000 || quantities.values().any(|&quantity| quantity < 0) {
            return Err(Failure::Invalid("Invalid event item quantities".into()));
        }
        item_ids.extend(quantities.keys().copied());
    }
    let distinct = item_ids.len();
    let visible: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE id=ANY($1) AND active
         AND rust_policy_visible(access_policy_id,$2,false)",
    )
    .bind(item_ids.into_iter().collect::<Vec<_>>())
    .bind(ctx.actor_id())
    .fetch_one(&mut *tx)
    .await?;
    if visible != distinct as i64 {
        return Err(Failure::NotFound);
    }
    let row = save_in(
        ctx,
        &mut tx,
        id,
        EventInput {
            event_type: input.event_type,
            name: input.name,
            start_date: input.start_date.0,
            end_date: input.end_date.map(|date| date.0),
            status: input.status,
            notes: input.notes,
        },
    )
    .await?;
    sqlx::query(
        "UPDATE event_occurrences SET planned_quantities=coalesce($2,planned_quantities),
        used_quantities=coalesce($3,used_quantities),order_deadline=$4 WHERE id=$1",
    )
    .bind(row.id)
    .bind(input.planned_quantities.map(SqlJson))
    .bind(input.used_quantities.map(SqlJson))
    .bind(input.order_deadline)
    .execute(&mut *tx)
    .await?;
    let result = view(ctx, &mut tx, row.id).await?;
    if let Some(key) = command {
        let now = timestamp(&mut tx).await?;
        commands::record(ctx, &mut tx, key, "csv.event", Value::Null, &row.id, now).await?;
    }
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn remove(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    delete(ctx, pool, id).await?;
    Ok(())
}

const FACTION: &str = "jsonb_build_object('id',id,'created',(created_at),'updated',(updated_at),
    'eventType',event_type,'name',name,'slug',slug,'active',is_active)";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FactionQuery {
    event_type: Option<String>,
}

pub(crate) async fn factions(pool: &PgPool, query: FactionQuery) -> Result<Vec<Value>, Failure> {
    let sql = format!(
        "SELECT {FACTION} FROM factions WHERE ($1::text IS NULL OR event_type=$1) ORDER BY event_type,lower(name),id"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(
            query
                .event_type
                .as_deref()
                .map(normalize_type)
                .transpose()?,
        )
        .fetch_all(pool)
        .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FactionInput {
    event_type: String,
    name: String,
    slug: Option<String>,
    active: Option<bool>,
}

pub(crate) async fn create_faction(
    ctx: &Ctx,
    pool: &PgPool,
    input: FactionInput,
) -> Result<Value, Failure> {
    let event_type = normalize_type(&input.event_type)?;
    let name = validated_text(&input.name, 255, "Faction name")?;
    let slug = input
        .slug
        .unwrap_or_else(|| {
            name.split(|ch: char| !ch.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join("-")
        })
        .trim()
        .to_lowercase();
    if slug.is_empty()
        || slug.len() > 255
        || !slug
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(Failure::Invalid("Invalid faction slug".into()));
    }
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let id = Uuid::new_v4();
    let sql = format!(
        "INSERT INTO factions(id,event_type,name,slug,is_active,created_at,updated_at)
        VALUES($1,$2,$3,$4,$5,$6,$6) RETURNING {FACTION}"
    );
    let value = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(event_type)
        .bind(name)
        .bind(slug)
        .bind(input.active.unwrap_or(true))
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| {
            if e.as_database_error()
                .is_some_and(|db| db.is_unique_violation())
            {
                Failure::Conflict("This faction slug is already used for the event type")
            } else {
                e.into()
            }
        })?;
    catalog_changed(ctx, &mut tx, "factions", id, "created", now).await?;
    tx.commit().await?;
    Ok(value)
}
