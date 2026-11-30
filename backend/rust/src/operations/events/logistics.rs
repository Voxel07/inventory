use std::collections::HashSet;

use crate::operations::contracts::{
    AttendeeInput, CateringSettings, EventAccount, EventDirectoryEntry, EventPerson,
    EventPersonInput, TimelineInput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::{Ctx, commands};
use crate::operations::{
    kernel::Failure, kernel::like_pattern, kernel::timestamp, kernel::validated_text,
};

const DAY: i64 = 86_400_000;

#[derive(Deserialize)]
pub(crate) struct PeopleQuery {
    #[serde(default)]
    search: String,
}

pub(crate) async fn people(
    pool: &PgPool,
    query: PeopleQuery,
) -> Result<Vec<EventDirectoryEntry>, Failure> {
    let search = query.search.trim();
    if search.chars().count() > 255 {
        return Err(Failure::Invalid(
            "Search must be at most 255 characters".into(),
        ));
    }
    let rows = sqlx::query_as::<_, (Uuid, String, Option<Uuid>, Option<String>, i64)>(
        "SELECT p.id, p.name, p.user_id, u.name,
                (SELECT count(*) FROM event_attendees a WHERE a.person_id = p.id)
         FROM event_people p LEFT JOIN app_users u ON u.id = p.user_id
         WHERE p.name ILIKE '%' || $1 || '%' OR u.name ILIKE '%' || $1 || '%'
         ORDER BY lower(p.name), p.id",
    )
    .bind(like_pattern(search))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, user_id, user_name, attendances)| EventDirectoryEntry {
                person: EventPerson { id, name },
                user_id,
                user_name,
                attendances,
            },
        )
        .collect())
}

pub(crate) async fn accounts(ctx: &Ctx, pool: &PgPool) -> Result<Vec<EventAccount>, Failure> {
    ctx.actor
        .require(crate::operations::contracts::Role::Admin)?;
    let rows = sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
        "SELECT u.id, u.name, p.id FROM app_users u
         LEFT JOIN event_people p ON p.user_id = u.id
         ORDER BY lower(u.name), u.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, linked_person_id)| EventAccount {
            id,
            name,
            linked_person_id,
        })
        .collect())
}

pub(crate) async fn add_person(
    ctx: &Ctx,
    pool: &PgPool,
    body: Result<EventPersonInput, Failure>,
) -> Result<Value, Failure> {
    let id = save_person(ctx, pool, None, body?).await?;
    person_response(pool, id).await
}

pub(crate) async fn update_person(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    body: Result<EventPersonInput, Failure>,
) -> Result<Value, Failure> {
    save_person(ctx, pool, Some(id), body?).await?;
    person_response(pool, id).await
}

async fn save_person(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: EventPersonInput,
) -> Result<Uuid, Failure> {
    let name = validated_text(&input.name, 255, "Person name")?;
    let mut tx = pool.begin().await?;
    if let Some(user_id) = input.user_id {
        let account = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM app_users WHERE id = $1 AND active FOR SHARE",
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        if account.is_none() {
            return Err(Failure::Invalid("Choose an active account".into()));
        }
    }
    let now = timestamp(&mut tx).await?;
    let person = id.unwrap_or_else(Uuid::new_v4);
    let sql = if id.is_some() {
        "UPDATE event_people SET name = $2, user_id = $3, updated_at = $4 WHERE id = $1"
    } else {
        "INSERT INTO event_people (id, name, user_id, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)"
    };
    let result = sqlx::query(sql)
        .bind(person)
        .bind(name)
        .bind(input.user_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                Failure::Conflict("This account is already linked to an event person")
            }
            _ => Failure::Database(error),
        })?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    finish_directory(ctx, tx, person, now).await?;
    Ok(person)
}

pub(crate) async fn remove_person(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let result = sqlx::query("DELETE FROM event_people WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                Failure::Conflict("This person still attends an event")
            }
            _ => Failure::Database(error),
        })?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    finish_directory(ctx, tx, id, now).await?;
    Ok(())
}

async fn finish_directory(
    ctx: &Ctx,
    mut tx: Transaction<'_, Postgres>,
    id: Uuid,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "event_person",
            aggregate_id: id,
            event_type: "event_logistics.changed",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({ "section": "people" }),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

fn merge_periods(mut periods: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    periods.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in periods {
        if let Some(previous) = merged.last_mut().filter(|period| start <= period.1 + 1) {
            previous.1 = previous.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn food_stamps(
    arrives_at: Option<i64>,
    leaves_at: Option<i64>,
    periods: &[(i64, i64)],
    catering: &CateringSettings,
) -> (i64, i64) {
    let (Some(arrival), Some(departure)) = (arrives_at, leaves_at) else {
        return (0, 0);
    };
    let arrival = arrival.div_euclid(DAY);
    let departure = departure.div_euclid(DAY);
    let mut main = 0;
    let mut breakfast = 0;
    for &(start, end) in periods {
        let first_day = arrival.max(start);
        let last_day = departure.min(end);
        if first_day > last_day {
            continue;
        }
        let days = last_day - first_day + 1;
        let opening = i64::from(first_day == start);
        let closing = i64::from(last_day == end && start != end);
        main += (days - opening - closing) * i64::from(catering.daily_main_meal_stamps)
            + opening * i64::from(catering.first_day_main_meal_stamps);
        breakfast += (days - opening) * i64::from(catering.daily_breakfast_stamps);
    }
    (main, breakfast)
}

pub(crate) async fn update_catering(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    body: Result<CateringSettings, Failure>,
) -> Result<Value, Failure> {
    let input = body?;
    if [
        input.daily_main_meal_stamps,
        input.daily_breakfast_stamps,
        input.first_day_main_meal_stamps,
    ]
    .iter()
    .any(|value| !(0..=1000).contains(value))
    {
        return Err(Failure::Invalid(
            "Stamp amounts must be between 0 and 1000".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let result = sqlx::query(
        "UPDATE event_occurrences SET daily_main_meal_stamps = $2, daily_breakfast_stamps = $3,
             first_day_main_meal_stamps = $4, updated_at = $5 WHERE id = $1",
    )
    .bind(event)
    .bind(input.daily_main_meal_stamps)
    .bind(input.daily_breakfast_stamps)
    .bind(input.first_day_main_meal_stamps)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    finish(ctx, tx, event, "catering", now).await?;
    catering_response(pool, event).await
}

pub(crate) async fn add_attendee(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    body: Result<AttendeeInput, Failure>,
) -> Result<Value, Failure> {
    save_attendee(ctx, pool, event, None, body?, None).await
}

pub(crate) async fn update_attendee(
    ctx: &Ctx,
    pool: &PgPool,
    (event, id): (Uuid, Uuid),
    body: Result<AttendeeInput, Failure>,
) -> Result<Value, Failure> {
    save_attendee(ctx, pool, event, Some(id), body?, None).await
}

pub(crate) async fn save_attendee(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    id: Option<Uuid>,
    mut input: AttendeeInput,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    let name = validated_text(&input.person_name, 255, "Person name")?;
    let notes = optional_text(input.notes, 2000, "Notes")?;
    validate_times(input.arrives_at, input.leaves_at)?;
    if !(1..=20).contains(&input.roles.len()) {
        return Err(Failure::Invalid("Choose between 1 and 20 roles".into()));
    }
    let mut tx = pool.begin().await?;
    let action = "csv.event_attendee";
    let scope = json!(event);
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
        if let Some(result) = commands::result(ctx, &mut tx, key, action, &scope).await? {
            return Ok(result);
        }
    }
    let active_factions = sqlx::query_scalar::<_, Uuid>(
        "SELECT f.id FROM factions f JOIN event_occurrences e ON e.event_type = f.event_type
         WHERE e.id = $1 AND f.is_active",
    );
    lock_event(&mut tx, event).await?;
    let active_factions = active_factions.bind(event).fetch_all(&mut *tx).await?;
    let mut seen = HashSet::new();
    for role in &mut input.roles {
        role.assignment = optional_text(role.assignment.take(), 255, "Work assignment")?;
        let valid = match role.role.as_str() {
            "faction_leader" | "faction_deputy" | "faction_hq_crew" => {
                role.faction_id
                    .is_some_and(|id| active_factions.contains(&id))
                    && role.assignment.is_none()
            }
            "as_held" => role.faction_id.is_none() && role.assignment.is_none(),
            "event_crew" => role.faction_id.is_none(),
            _ => false,
        };
        if !valid || !seen.insert((role.role.clone(), role.faction_id)) {
            return Err(Failure::Invalid(
                "Roles must be unique and use the event's factions where required".into(),
            ));
        }
    }

    let now = timestamp(&mut tx).await?;
    let person = if let Some(id) = id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT person_id FROM event_attendees WHERE id = $1 AND event_id = $2",
        )
        .bind(id)
        .bind(event)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?
    } else {
        input.person_id.unwrap_or_else(Uuid::new_v4)
    };
    if id.is_some() || input.person_id.is_some() {
        let person_exists =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM event_people WHERE id = $1 FOR UPDATE")
                .bind(person)
                .fetch_optional(&mut *tx)
                .await?;
        if person_exists.is_none() {
            return Err(Failure::NotFound);
        }
        if id.is_some() {
            sqlx::query(
                "UPDATE event_people SET name = $2, updated_at = $3 WHERE id = $1 AND name <> $2",
            )
            .bind(person)
            .bind(name)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
    } else {
        sqlx::query(
            "INSERT INTO event_people (id, name, created_at, updated_at) VALUES ($1, $2, $3, $3)",
        )
        .bind(person)
        .bind(name)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    let attendee = id.unwrap_or_else(Uuid::new_v4);
    if id.is_some() {
        sqlx::query(
            "UPDATE event_attendees SET arrives_at = $3, leaves_at = $4, food_stamps_issued = $5,
                 notes = $6, updated_at = $7 WHERE id = $1 AND event_id = $2",
        )
        .bind(attendee)
        .bind(event)
        .bind(input.arrives_at)
        .bind(input.leaves_at)
        .bind(input.food_stamps_issued)
        .bind(notes)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM event_attendee_roles WHERE attendee_id = $1")
            .bind(attendee)
            .execute(&mut *tx)
            .await?;
    } else {
        let result = sqlx::query(
            "INSERT INTO event_attendees (id, event_id, person_id, arrives_at, leaves_at,
                food_stamps_issued, notes, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
             ON CONFLICT (event_id, person_id) DO NOTHING",
        )
        .bind(attendee)
        .bind(event)
        .bind(person)
        .bind(input.arrives_at)
        .bind(input.leaves_at)
        .bind(input.food_stamps_issued)
        .bind(notes)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(Failure::Conflict("This person already attends the event"));
        }
    }
    for role in input.roles {
        sqlx::query("INSERT INTO event_attendee_roles (attendee_id, role, faction_id, assignment) VALUES ($1, $2, $3, $4)")
            .bind(attendee).bind(role.role).bind(role.faction_id).bind(role.assignment)
            .execute(&mut *tx).await?;
    }
    record_change(ctx, &mut tx, event, "attendees", now).await?;
    let result = attendee_response(&mut tx, event, attendee).await?;
    if let Some(key) = command {
        commands::record(ctx, &mut tx, key, action, scope, &result, now).await?;
    }
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn remove_attendee(
    ctx: &Ctx,
    pool: &PgPool,
    (event, id): (Uuid, Uuid),
) -> Result<(), Failure> {
    remove(
        ctx,
        pool,
        event,
        id,
        "DELETE FROM event_attendees WHERE event_id = $1 AND id = $2",
        "attendees",
    )
    .await
}

pub(crate) async fn add_timeline(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    body: Result<TimelineInput, Failure>,
) -> Result<Value, Failure> {
    save_timeline(ctx, pool, event, None, body?, None).await
}

pub(crate) async fn update_timeline(
    ctx: &Ctx,
    pool: &PgPool,
    (event, id): (Uuid, Uuid),
    body: Result<TimelineInput, Failure>,
) -> Result<Value, Failure> {
    save_timeline(ctx, pool, event, Some(id), body?, None).await
}

pub(crate) async fn save_timeline(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    id: Option<Uuid>,
    input: TimelineInput,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    validate_times(Some(input.starts_at), input.ends_at)?;
    // Bean-validation patterns of the Quarkus `TimelineInput`.
    if !matches!(
        input.category.as_str(),
        "in_game" | "preparation" | "catering"
    ) {
        return Err(Failure::Validation(
            "category: must match \"in_game|preparation|catering\"".into(),
        ));
    }
    if !matches!(
        input.status.as_str(),
        "planned" | "in_progress" | "completed"
    ) {
        return Err(Failure::Validation(
            "status: must match \"planned|in_progress|completed\"".into(),
        ));
    }
    let entry = id.unwrap_or_else(Uuid::new_v4);
    let title = validated_text(&input.title, 255, "Title")?;
    let owner = optional_text(input.owner, 255, "Owner")?;
    let location = optional_text(input.location, 255, "Location")?;
    let description = optional_text(input.description, 2000, "Description")?;
    let mut tx = pool.begin().await?;
    let action = "csv.event_timeline";
    let scope = json!(event);
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
        if let Some(result) = commands::result(ctx, &mut tx, key, action, &scope).await? {
            return Ok(result);
        }
    }
    lock_event(&mut tx, event).await?;
    let now = timestamp(&mut tx).await?;
    let sql = if id.is_some() {
        "UPDATE event_timeline_entries SET category = $3, title = $4, starts_at = $5, ends_at = $6,
             owner = $7, location = $8, status = $9, description = $10, updated_at = $11
         WHERE id = $1 AND event_id = $2"
    } else {
        "INSERT INTO event_timeline_entries (id, event_id, category, title, starts_at, ends_at,
            owner, location, status, description, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)"
    };
    let result = sqlx::query(sql)
        .bind(entry)
        .bind(event)
        .bind(input.category)
        .bind(title)
        .bind(input.starts_at)
        .bind(input.ends_at)
        .bind(owner)
        .bind(location)
        .bind(input.status)
        .bind(description)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    record_change(ctx, &mut tx, event, "timeline", now).await?;
    let result = timeline_response(&mut tx, event, entry).await?;
    if let Some(key) = command {
        commands::record(ctx, &mut tx, key, action, scope, &result, now).await?;
    }
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn remove_timeline(
    ctx: &Ctx,
    pool: &PgPool,
    (event, id): (Uuid, Uuid),
) -> Result<(), Failure> {
    remove(
        ctx,
        pool,
        event,
        id,
        "DELETE FROM event_timeline_entries WHERE event_id = $1 AND id = $2",
        "timeline",
    )
    .await
}

async fn remove(
    ctx: &Ctx,
    pool: &PgPool,
    event: Uuid,
    id: Uuid,
    sql: &'static str,
    section: &str,
) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    lock_event(&mut tx, event).await?;
    let now = timestamp(&mut tx).await?;
    let result = sqlx::query(sql)
        .bind(event)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    finish(ctx, tx, event, section, now).await?;
    Ok(())
}

async fn lock_event(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<(), Failure> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM event_occurrences WHERE id = $1 FOR UPDATE")
        .bind(event)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(())
}

async fn finish(
    ctx: &Ctx,
    mut tx: Transaction<'_, Postgres>,
    event: Uuid,
    section: &str,
    now: i64,
) -> Result<(), Failure> {
    record_change(ctx, &mut tx, event, section, now).await?;
    tx.commit().await?;
    Ok(())
}

/// `event_logistics.changed` on the event, naming the changed `section` (`catering`, `attendees`,
/// `timeline`), as in Quarkus.
async fn record_change(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    section: &str,
    now: i64,
) -> Result<(), Failure> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "event",
            aggregate_id: event,
            event_type: "event_logistics.changed",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({ "eventId": event, "section": section }),
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

fn optional_text(
    value: Option<String>,
    limit: usize,
    label: &str,
) -> Result<Option<String>, Failure> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|value| validated_text(&value, limit, label))
        .transpose()
}

fn validate_times(start: Option<i64>, end: Option<i64>) -> Result<(), Failure> {
    if start
        .into_iter()
        .chain(end)
        .any(|value| !(-62_135_596_800_000..=253_402_300_799_999).contains(&value))
    {
        return Err(Failure::Invalid(
            "Enter valid event-local dates and times".into(),
        ));
    }
    if start.zip(end).is_some_and(|(start, end)| end < start) {
        return Err(Failure::Invalid(
            "End time cannot be before start time".into(),
        ));
    }
    Ok(())
}

// Quarkus `EventLogisticsResource` projections.

async fn person_response(pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    let row: Value = sqlx::query_scalar("SELECT jsonb_build_object('id',p.id,'name',p.name,'userId',p.user_id,
        'userName',u.name,'attendances',(SELECT count(*) FROM event_attendees a WHERE a.person_id=p.id))
        FROM event_people p LEFT JOIN app_users u ON u.id=p.user_id WHERE p.id=$1")
        .bind(id).fetch_optional(pool).await?.ok_or(Failure::NotFound)?;
    Ok(json!(row))
}

async fn catering_settings(pool: &PgPool, event: Uuid) -> Result<Value, Failure> {
    sqlx::query_scalar("SELECT jsonb_build_object('dailyMainMealStamps',daily_main_meal_stamps,
        'dailyBreakfastStamps',daily_breakfast_stamps,'firstDayMainMealStamps',first_day_main_meal_stamps)
        FROM event_occurrences WHERE id=$1").bind(event).fetch_optional(pool).await?.ok_or(Failure::NotFound)
}

async fn catering_response(pool: &PgPool, event: Uuid) -> Result<Value, Failure> {
    Ok(json!(catering_settings(pool, event).await?))
}

pub(crate) async fn catering(pool: &PgPool, event: Uuid) -> Result<Value, Failure> {
    catering_response(pool, event).await
}

const TIMELINE_VIEW: &str = "jsonb_build_object('id',t.id,'eventId',t.event_id,'category',t.category,'title',t.title,
    'startsAt',t.starts_at,'endsAt',t.ends_at,'owner',t.owner,'location',t.location,'status',t.status,
    'description',t.description)";

pub(crate) async fn timeline(pool: &PgPool, event: Uuid) -> Result<Value, Failure> {
    catering_settings(pool, event).await?;
    let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {TIMELINE_VIEW} FROM event_timeline_entries t WHERE t.event_id=$1 ORDER BY t.starts_at,t.id")))
        .bind(event).fetch_all(pool).await?;
    Ok(json!(rows))
}

async fn timeline_response(
    connection: &mut PgConnection,
    event: Uuid,
    id: Uuid,
) -> Result<Value, Failure> {
    let row: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {TIMELINE_VIEW} FROM event_timeline_entries t WHERE t.event_id=$1 AND t.id=$2"
    )))
    .bind(event)
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?
    .ok_or(Failure::NotFound)?;
    Ok(json!(row))
}

/// Attendees with their food-stamp entitlement, as the Quarkus `AttendeeResponse`.
async fn attendee_views(
    connection: &mut PgConnection,
    event: Uuid,
    only: Option<Uuid>,
) -> Result<Vec<Value>, Failure> {
    let (start, end, main, breakfast, opening) = sqlx::query_as::<_, (i64, i64, i32, i32, i32)>(
        "SELECT start_date, end_date, daily_main_meal_stamps, daily_breakfast_stamps,
                first_day_main_meal_stamps FROM event_occurrences WHERE id = $1",
    )
    .bind(event)
    .fetch_optional(&mut *connection)
    .await?
    .ok_or(Failure::NotFound)?;
    let catering = CateringSettings {
        daily_main_meal_stamps: main,
        daily_breakfast_stamps: breakfast,
        first_day_main_meal_stamps: opening,
    };
    let catering_periods: Vec<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT starts_at, ends_at FROM event_timeline_entries WHERE event_id=$1 AND category='catering'")
        .bind(event).fetch_all(&mut *connection).await?;
    let standard = (start.div_euclid(DAY), end.div_euclid(DAY));
    let crew_periods = merge_periods(
        std::iter::once(standard)
            .chain(
                catering_periods
                    .iter()
                    .map(|(from, to)| (from.div_euclid(DAY), to.unwrap_or(*from).div_euclid(DAY))),
            )
            .collect(),
    );
    let rows: Vec<(Value, Option<i64>, Option<i64>, bool)> = sqlx::query_as(
        "SELECT jsonb_build_object('id',a.id,'eventId',a.event_id,
           'person',jsonb_build_object('id',p.id,'name',p.name,'userId',p.user_id,'userName',u.name),
           'roles',(SELECT coalesce(jsonb_agg(jsonb_build_object('role',r.role,'factionId',r.faction_id,'factionName',f.name,
               'assignment',r.assignment) ORDER BY r.role,r.faction_id),'[]'::jsonb)
             FROM event_attendee_roles r LEFT JOIN factions f ON f.id=r.faction_id WHERE r.attendee_id=a.id),
           'arrivesAt',a.arrives_at,'leavesAt',a.leaves_at,'foodStampsIssued',a.food_stamps_issued,'notes',a.notes),
           a.arrives_at,a.leaves_at,
           EXISTS(SELECT 1 FROM event_attendee_roles r WHERE r.attendee_id=a.id AND r.role='event_crew')
         FROM event_attendees a JOIN event_people p ON p.id=a.person_id LEFT JOIN app_users u ON u.id=p.user_id
         WHERE a.event_id=$1 AND ($2::uuid IS NULL OR a.id=$2) ORDER BY lower(p.name),a.id")
        .bind(event).bind(only).fetch_all(&mut *connection).await?;
    Ok(rows
        .into_iter()
        .map(|(mut row, arrives, leaves, crew)| {
            let periods = if crew {
                crew_periods.as_slice()
            } else {
                std::slice::from_ref(&standard)
            };
            let (main, breakfast) = food_stamps(arrives, leaves, periods, &catering);
            row["mainMealStamps"] = json!(main);
            row["breakfastStamps"] = json!(breakfast);
            row
        })
        .collect())
}

pub(crate) async fn attendees(pool: &PgPool, event: Uuid) -> Result<Value, Failure> {
    Ok(json!(
        attendee_views(&mut *pool.acquire().await?, event, None).await?
    ))
}

async fn attendee_response(
    connection: &mut PgConnection,
    event: Uuid,
    id: Uuid,
) -> Result<Value, Failure> {
    let row = attendee_views(connection, event, Some(id))
        .await?
        .pop()
        .ok_or(Failure::NotFound)?;
    Ok(json!(row))
}
