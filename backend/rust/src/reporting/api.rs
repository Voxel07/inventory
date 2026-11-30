//! Report generations and rebuild jobs. Rows are stored as built; every read authorizes each row for the reader.

use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub(crate) struct Header {
    pub(crate) started_at: i64,
    pub(crate) generated_at: i64,
    pub(crate) token: String,
}

pub(crate) async fn header(
    conn: &mut PgConnection,
    name: &str,
) -> Result<Option<Header>, sqlx::Error> {
    let row = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT started_at,generated_at,source_token FROM operational_reports
         WHERE name=$1 AND generated_at IS NOT NULL AND source_token IS NOT NULL",
    )
    .bind(name)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(started_at, generated_at, token)| Header {
        started_at,
        generated_at,
        token,
    }))
}

pub(crate) async fn write(
    conn: &mut PgConnection,
    name: &str,
    token: &str,
    started: i64,
    generated: i64,
    rows: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO operational_reports(name,version,started_at,generated_at,source_token,report_rows)
        VALUES ($1,1,$2,$3,$4,$5) ON CONFLICT(name) DO UPDATE SET version=operational_reports.version+1,
        started_at=EXCLUDED.started_at,generated_at=EXCLUDED.generated_at,source_token=EXCLUDED.source_token,
        report_rows=EXCLUDED.report_rows")
        .bind(name).bind(started).bind(generated).bind(token).bind(rows).execute(conn).await?;
    Ok(())
}

/// Equality filters (`itemId`, `eventId`, `locationId`, `siteId`, `category`, `status`), the date range on
/// `date`, and a case-insensitive search over every value (`search` is an escaped LIKE pattern).
pub(crate) struct Filters {
    pub(crate) equal: Map<String, Value>,
    pub(crate) from: Option<i64>,
    pub(crate) to: Option<i64>,
    pub(crate) search: String,
}

pub(crate) struct Page {
    pub(crate) total: i64,
    pub(crate) rows: Value,
    pub(crate) monthly_totals: Value,
}

/// One page of the stored rows the reader may see; monthly totals for item-filtered purchase/movement reports.
pub(crate) async fn rows(
    conn: &mut PgConnection,
    name: &str,
    filters: &Filters,
    actor: Uuid,
    admin: bool,
    offset: i64,
    limit: i64,
) -> Result<Page, sqlx::Error> {
    let fields: &[&str] = match name {
        "purchases" => &["ordered", "received", "openDelivery", "valueCents"],
        "movements" => &["quantity"],
        _ => &[],
    };
    let totals = filters.equal.contains_key("itemId") && !fields.is_empty();
    let sums = fields
        .iter()
        .map(|field| format!("'{field}',sum(coalesce((value->>'{field}')::numeric,0))::bigint"))
        .collect::<Vec<_>>()
        .join(",");
    let monthly = if totals {
        format!(
            "coalesce((SELECT jsonb_agg(t.total ORDER BY t.key) FROM (
               SELECT (value->>'month')||':'||(value->>'status') AS key,
                 jsonb_build_object('month',value->>'month','status',value->>'status',{sums}) AS total
               FROM visible GROUP BY value->>'month',value->>'status') t),'[]')"
        )
    } else {
        "'[]'::jsonb".to_string()
    };
    let sql = format!(
        "WITH filtered AS MATERIALIZED (
           SELECT s.value,s.ordinal,
             (s.value->>'itemId')::uuid AS item,
             (s.value->>'locationId')::uuid AS location,
             (s.value->>'siteId')::uuid AS site,
             (s.value->>'orderId')::uuid AS ord,
             (s.value->>'assemblyId')::uuid AS assembly
           FROM operational_reports r
           CROSS JOIN LATERAL jsonb_array_elements(r.report_rows) WITH ORDINALITY s(value,ordinal)
           WHERE r.name=$1
             AND NOT EXISTS (SELECT 1 FROM jsonb_each_text($2) f WHERE s.value->>f.key IS DISTINCT FROM f.value)
             AND ($3::bigint IS NULL OR (s.value->>'date')::bigint>=$3)
             AND ($4::bigint IS NULL OR (s.value->>'date')::bigint<=$4)
             AND ($5='' OR EXISTS (SELECT 1 FROM jsonb_each_text(s.value) x WHERE lower(x.value) LIKE '%'||$5||'%'))
         ), refs AS MATERIALIZED (
             SELECT ref.kind,ref.id FROM filtered f
             CROSS JOIN LATERAL (VALUES ('item',f.item),('location',f.location),
               ('location',f.site),('order',f.ord),('assembly',f.assembly)) ref(kind,id)
             WHERE NOT $7 AND ref.id IS NOT NULL
             GROUP BY ref.kind,ref.id
         ), denied AS MATERIALIZED (
           SELECT kind,id FROM refs WHERE NOT inventory_resource_visible(kind,id,$6,false,true)
         ), visible AS MATERIALIZED (
           SELECT f.value,f.ordinal FROM filtered f
           LEFT JOIN denied i ON i.kind='item' AND i.id=f.item
           LEFT JOIN denied l ON l.kind='location' AND l.id=f.location
           LEFT JOIN denied s ON s.kind='location' AND s.id=f.site
           LEFT JOIN denied o ON o.kind='order' AND o.id=f.ord
           LEFT JOIN denied a ON a.kind='assembly' AND a.id=f.assembly
           WHERE i.id IS NULL AND l.id IS NULL AND s.id IS NULL AND o.id IS NULL AND a.id IS NULL
         )
         SELECT (SELECT count(*) FROM visible),
           coalesce((SELECT jsonb_agg(p.value ORDER BY p.ordinal) FROM
             (SELECT value,ordinal FROM visible ORDER BY ordinal OFFSET $8 LIMIT $9) p),'[]'),
           {monthly}"
    );
    let (total, rows, monthly_totals): (i64, Value, Value) =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(name)
            .bind(Value::Object(filters.equal.clone()))
            .bind(filters.from)
            .bind(filters.to)
            .bind(filters.search.to_lowercase())
            .bind(actor)
            .bind(admin)
            .bind(offset)
            .bind(limit)
            .fetch_one(conn)
            .await?;
    Ok(Page {
        total,
        rows,
        monthly_totals,
    })
}

const JOB: &str = "jsonb_build_object('state',status,'attempts',attempts,'requestedAt',requested_at,'error',last_error)";

const NOW: &str = "(extract(epoch FROM now())*1000)::bigint";

/// Queues a rebuild; a running or pending job is kept, a failed one is restarted only on request (`force`).
pub(crate) async fn enqueue(
    pool: &PgPool,
    name: &str,
    actor: Uuid,
    force: bool,
) -> Result<Value, sqlx::Error> {
    let sql = format!(
        "INSERT INTO report_rebuild_jobs(name,status,requested_by,requested_at,available_at,attempts)
         VALUES ($1,'pending',$2,{NOW},{NOW},0)
         ON CONFLICT(name) DO UPDATE SET status='pending',requested_by=excluded.requested_by,requested_at={NOW},
           available_at={NOW},attempts=0,last_error=null,lease=null,lease_until=null
         WHERE report_rebuild_jobs.status='completed' OR ($3 AND report_rebuild_jobs.status='failed')"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(name)
        .bind(actor)
        .bind(force)
        .execute(pool)
        .await?;
    job_status(&mut *pool.acquire().await?, name).await
}

/// A leased job: its name, lease and requester.
pub(crate) struct Claim {
    pub(crate) name: String,
    pub(crate) lease: Uuid,
    pub(crate) requested_by: Uuid,
    attempt: i32,
}

pub(crate) async fn claim(pool: &PgPool) -> Result<Option<Claim>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let sql = format!(
        "SELECT name,requested_by,attempts FROM report_rebuild_jobs
         WHERE status IN ('pending','retry','running') AND available_at<={NOW} AND (lease_until IS NULL OR lease_until<{NOW})
         ORDER BY requested_at,name FOR UPDATE SKIP LOCKED LIMIT 1"
    );
    let Some((name, requested_by, attempts)): Option<(String, Uuid, i32)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(None);
    };
    let attempt = attempts + 1;
    if attempt > 8 {
        sqlx::query("UPDATE report_rebuild_jobs SET status='failed',last_error='Report attempts exhausted',lease=null,lease_until=null WHERE name=$1")
            .bind(&name).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(None);
    }
    let lease = Uuid::new_v4();
    let sql = format!(
        "UPDATE report_rebuild_jobs SET status='running',attempts=$2,lease=$3,lease_until={NOW}+600000 WHERE name=$1"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&name)
        .bind(attempt)
        .bind(lease)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(Claim {
        name,
        lease,
        requested_by,
        attempt,
    }))
}

/// Fences the claim inside the generation-replacing transaction; false when another worker took over.
pub(crate) async fn owns(conn: &mut PgConnection, claim: &Claim) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, i32>("SELECT 1 FROM report_rebuild_jobs WHERE name=$1 AND lease=$2 AND status='running' FOR UPDATE")
        .bind(&claim.name).bind(claim.lease).fetch_optional(conn).await?.is_some())
}

pub(crate) async fn complete(conn: &mut PgConnection, claim: &Claim) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE report_rebuild_jobs SET status='completed',lease=null,lease_until=null,last_error=null WHERE name=$1")
        .bind(&claim.name).execute(conn).await?;
    Ok(())
}

/// Drops a request whose requester lost access; the next authorized stale read queues a fresh one.
pub(crate) async fn release(pool: &PgPool, claim: &Claim) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM report_rebuild_jobs WHERE name=$1 AND lease=$2 AND status='running'")
        .bind(&claim.name)
        .bind(claim.lease)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn failed(
    pool: &PgPool,
    claim: &Claim,
    permanent: bool,
) -> Result<(), sqlx::Error> {
    let status = if permanent || claim.attempt >= 8 {
        "failed"
    } else {
        "retry"
    };
    let delay = 300.min(1i64 << claim.attempt.min(8));
    let error = if permanent {
        "Report source exceeds its configured row budget"
    } else {
        "Report rebuild failed; retry scheduled"
    };
    let sql = format!(
        "UPDATE report_rebuild_jobs SET status=$3,available_at={NOW}+$4*1000,last_error=$5,lease=null,lease_until=null
         WHERE name=$1 AND lease=$2 AND status='running'"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&claim.name)
        .bind(claim.lease)
        .bind(status)
        .bind(delay)
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn job_status(conn: &mut PgConnection, name: &str) -> Result<Value, sqlx::Error> {
    let sql = format!("SELECT {JOB} FROM report_rebuild_jobs WHERE name=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(name)
        .fetch_optional(conn)
        .await?
        .unwrap_or_else(|| json!({"state":"idle","attempts":0,"requestedAt":null,"error":null})))
}
