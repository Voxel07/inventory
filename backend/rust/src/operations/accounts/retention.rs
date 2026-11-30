//! Bounded expiry of transient personal data (`retention` worker job, daily). Business history keeps
//! its deliberate, indefinite retention. Same rules as the Quarkus `PersonalDataRetentionService`:
//! delivered notifications and spent reminders after 180 days, and attendees without an account
//! become "Former attendee …" 730 days after their last event. Each limit is configurable
//! (`INVENTORY_RETENTION_NOTIFICATIONS_DAYS`, `…_REMINDERS_DAYS`, `…_UNLINKED_ATTENDEES_DAYS`); 0 disables it.

use sqlx::PgPool;
use uuid::Uuid;

pub(crate) struct Limits {
    notifications_days: i64,
    reminders_days: i64,
    attendee_days: i64,
}

fn days(name: &str, default: i64) -> Result<i64, String> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(value) if value.trim().is_empty() => Ok(default),
        Ok(value) => value
            .trim()
            .parse()
            .map_err(|_| format!("{name} must be a whole number of days")),
    }
}

pub(crate) fn configure() -> Result<Limits, String> {
    Ok(Limits {
        notifications_days: days("INVENTORY_RETENTION_NOTIFICATIONS_DAYS", 180)?,
        reminders_days: days("INVENTORY_RETENTION_REMINDERS_DAYS", 180)?,
        attendee_days: days("INVENTORY_RETENTION_UNLINKED_ATTENDEES_DAYS", 730)?,
    })
}

/// One pass in one transaction; every step handles at most 1000 rows, like Quarkus.
pub(crate) async fn purge(pool: &PgPool, limits: &Limits) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    if limits.notifications_days > 0 {
        crate::notification::api::purge(&mut tx, limits.notifications_days).await?;
    }
    if limits.reminders_days > 0 {
        sqlx::query(
            "DELETE FROM action_reminders WHERE id IN (SELECT id FROM action_reminders
               WHERE remind_at IS NULL AND updated_at<(extract(epoch FROM now())*1000)::bigint-$1::bigint*86400000
               ORDER BY updated_at LIMIT 1000)",
        )
        .bind(limits.reminders_days)
        .execute(&mut *tx)
        .await?;
    }
    if limits.attendee_days > 0 {
        // The cutoff is midnight of the business day `attendee_days` ago, as an epoch-millisecond date.
        let people: Vec<Uuid> = sqlx::query_scalar(
            "SELECT p.id FROM event_people p WHERE p.user_id IS NULL AND p.name NOT LIKE 'Former attendee %'
               AND EXISTS(SELECT 1 FROM event_attendees a WHERE a.person_id=p.id)
               AND NOT EXISTS(SELECT 1 FROM event_attendees a JOIN event_occurrences e ON e.id=a.event_id
                 WHERE a.person_id=p.id AND e.end_date>=
                   (extract(epoch FROM ((now() AT TIME ZONE $1)::date-$2::int))*1000)::bigint)
             ORDER BY p.id LIMIT 1000",
        )
        .bind(crate::platform::api::business_timezone())
        .bind(limits.attendee_days)
        .fetch_all(&mut *tx)
        .await?;
        for id in people {
            let alias = format!("Former attendee {}", &id.to_string()[..8]);
            sqlx::query(
                "UPDATE event_people SET name=$2,updated_at=(extract(epoch FROM now())*1000)::bigint WHERE id=$1",
            )
            .bind(id)
            .bind(alias)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE event_attendees SET notes=NULL WHERE person_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await
}
