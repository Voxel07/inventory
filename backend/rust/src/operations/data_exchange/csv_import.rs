//! CSV import (Quarkus contract): the browser parses and previews the file; the upload is a plan of rows that
//! becomes ordered, durable work. A background worker runs one step at a time as the requesting account, through
//! the same domain services as interactive use. The worker checkpoints each step under a fenced lease.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json as SqlJson};
use uuid::Uuid;

use super::csv_api::Api;
use crate::operations::kernel::{Actor, Ctx};
use crate::operations::{
    auth::{self},
    kernel::Failure,
    kernel::timestamp,
};

const SECTIONS: [&str; 9] = [
    "parsedItems",
    "parsedAssemblies",
    "parsedEvents",
    "parsedOrders",
    "parsedGeneralOrders",
    "parsedReturns",
    "parsedCheckouts",
    "parsedOperations",
    "newFactions",
];
const COUNTS: [&str; 9] = [
    "successItems",
    "updatedItems",
    "successAssemblies",
    "successEvents",
    "successOrders",
    "successGeneralOrders",
    "successReturns",
    "successCheckouts",
    "successOperations",
];

const VIEW: &str = "jsonb_build_object('id',id,'filename',filename,'status',status,
    'progress',CASE WHEN total_steps=0 THEN 100 ELSE (cursor::bigint*100/total_steps)::int END,
    'totalRows',total_rows,'processedRows',processed_rows,'result',result,'createdAt',created_at,'updatedAt',updated_at)
    FROM csv_import_jobs";

/// Stable command key in the CSV namespace (name-based, version 5 layout).
fn command(name: &str) -> Uuid {
    let digest = Sha256::digest(format!("inventory-csv:{name}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 15) | 80;
    bytes[8] = (bytes[8] & 63) | 128;
    Uuid::from_bytes(bytes)
}

fn status(row: &Value) -> &str {
    row["status"].as_str().unwrap_or_default()
}

/// Turns the selected preview into ordered, durable work.
fn plan_work(plan: &Value) -> Result<(Vec<Value>, Value, i32), Failure> {
    if plan.to_string().len() > 8_000_000 {
        return Err(Failure::Invalid(
            "Import exceeds the 8 MB upload limit".into(),
        ));
    }
    let tab = plan["tabType"].as_str().unwrap_or_default();
    if !matches!(tab, "items" | "assemblies" | "combined") {
        return Err(Failure::Invalid("Unknown import type".into()));
    }
    let mut result = Map::new();
    for count in COUNTS {
        result.insert(count.into(), json!(0));
    }
    let mut errors = Vec::new();
    for key in SECTIONS {
        let Some(rows) = plan[key].as_array().filter(|rows| rows.len() <= 50_000) else {
            return Err(Failure::Invalid(format!("Invalid import section: {key}")));
        };
        for row in rows {
            if !row.is_object() {
                return Err(Failure::Invalid("Invalid import row".into()));
            }
            if status(row) == "error" {
                errors.push(json!(format!(
                    "{key} ({}): {}",
                    text(&row["index"]),
                    text(&row["statusMessage"])
                )));
            }
        }
    }
    result.insert("errors".into(), Value::Array(errors));
    let mut work = Vec::new();
    let add = |work: &mut Vec<Value>, kind: &str, row: &Value, counted: bool| {
        work.push(json!({"kind":kind,"counted":counted,"row":row}));
    };
    let valid = |row: &Value| status(row) == "valid";
    let rows = |key: &str| plan[key].as_array().cloned().unwrap_or_default();
    for row in rows("newFactions") {
        add(&mut work, "faction", &row, false);
    }
    let update = plan["updateExistingItems"].as_bool().unwrap_or(false);
    if tab != "assemblies" {
        for row in rows("parsedItems") {
            if matches!(status(&row), "valid" | "warning") || status(&row) == "duplicate" && update
            {
                let mut data = row.clone();
                data["autoCreateLocations"] =
                    json!(plan["autoCreateLocations"].as_bool().unwrap_or(false));
                let skip = row["isExisting"].as_bool().unwrap_or(false) && !update;
                add(&mut work, if skip { "skip" } else { "item" }, &data, true);
            }
        }
    }
    if tab != "items" {
        for row in rows("parsedAssemblies").iter().filter(|row| valid(row)) {
            add(&mut work, "assembly", row, true);
        }
    }
    if tab == "combined" {
        for row in rows("parsedEvents").iter().filter(|row| valid(row)) {
            add(&mut work, "event", row, true);
        }
        let (mut history, mut remaining) = (Vec::new(), Vec::new());
        let mut workflows = false;
        for row in rows("parsedOperations").iter().filter(|row| valid(row)) {
            let operation = row["operation"].as_str().unwrap_or_default();
            workflows |= !matches!(
                operation,
                "stock" | "damage" | "repair" | "repair_transition"
            ) || row["data"]["occurredAt"].as_i64().unwrap_or(0) == 0
                && !(operation == "stock" && row["data"]["transactionType"] == "adjusted");
            add(
                if workflows {
                    &mut remaining
                } else {
                    &mut history
                },
                "operation",
                row,
                true,
            );
        }
        work.extend(history);
        for (key, kind) in [
            ("parsedOrders", "order"),
            ("parsedGeneralOrders", "generalOrder"),
        ] {
            for row in rows(key).iter().filter(|row| valid(row)) {
                add(&mut work, kind, row, true);
            }
        }
        for row in rows("parsedReturns")
            .iter()
            .filter(|row| valid(row) && row["targetStatus"] == "accepted")
        {
            add(&mut work, "return", row, true);
        }
        for row in rows("parsedCheckouts").iter().filter(|row| valid(row)) {
            add(&mut work, "checkout", row, true);
        }
        work.extend(remaining);
        for row in rows("parsedEvents")
            .iter()
            .filter(|row| valid(row) && row["data"]["status"] == "completed")
        {
            add(&mut work, "closeEvent", row, false);
        }
    }
    let counted = work.iter().filter(|step| step["counted"] == true).count();
    if counted == 0 || work.len() > 100_000 {
        return Err(Failure::Invalid(
            "Import must contain between 1 and 100000 entries".into(),
        ));
    }
    Ok((work, Value::Object(result), counted as i32))
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Upload {
    command_id: Option<Uuid>,
    filename: Option<String>,
    timezone: Option<String>,
    plan: Option<Value>,
}

pub(crate) async fn upload(ctx: &Ctx, pool: &PgPool, input: Upload) -> Result<Value, Failure> {
    let (Some(command_id), Some(plan)) = (input.command_id, input.plan.filter(Value::is_object))
    else {
        return Err(Failure::Validation(
            "commandId, plan: must not be null".into(),
        ));
    };
    let filename = input
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Failure::Validation("filename: must not be blank".into()))?
        .to_string();
    let timezone = input
        .timezone
        .as_deref()
        .map(str::trim)
        .filter(|zone| !zone.is_empty() && zone.len() <= 64)
        .ok_or_else(|| Failure::Validation("timezone: must not be blank".into()))?
        .to_string();
    let actor = ctx.actor.clone();
    if !actor.creates_inventory() {
        return Err(Failure::Forbidden(
            "Read-only accounts cannot add inventory",
        ));
    }
    let mut tx = pool.begin().await?;
    crate::operations::kernel::commands::lock(&mut tx, command_id).await?;
    let existing: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id,requested_by FROM csv_import_jobs WHERE command_id=$1")
            .bind(command_id)
            .fetch_optional(&mut *tx)
            .await?;
    let id = match existing {
        Some((_, owner)) if owner != ctx.actor_id() => return Err(Failure::NotFound),
        Some((id, _)) => id,
        None => {
            let valid_zone: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_timezone_names WHERE name=$1)")
                    .bind(&timezone)
                    .fetch_one(&mut *tx)
                    .await?;
            if !valid_zone {
                return Err(Failure::Invalid("Invalid import timezone".into()));
            }
            let (work, result, rows) = plan_work(&plan)?;
            let now = timestamp(&mut tx).await?;
            let id = Uuid::new_v4();
            let authorization =
                json!({"roles":actor.account.roles,"factions":actor.account.factions});
            sqlx::query(
                "INSERT INTO csv_import_jobs (id,requested_by,authenticated_by,access_revision,command_id,filename,status,
                   total_rows,total_steps,timezone,work,context,result,authorization_context,created_at,updated_at)
                 SELECT $1,u.id,$13,u.access_revision,$2,$3,'queued',$4,$5,$6,$7,$8,$9,$10,$11,$11 FROM app_users u WHERE u.id=$12",
            )
            .bind(id).bind(command_id).bind(&filename).bind(rows).bind(work.len() as i32).bind(&timezone)
            .bind(Value::Array(work)).bind(json!({"autoCreateLocations":plan["autoCreateLocations"].as_bool().unwrap_or(false)}))
            .bind(result).bind(authorization).bind(now).bind(ctx.actor_id()).bind(ctx.signed_in_id())
            .execute(&mut *tx).await?;
            id
        }
    };
    let sql = format!("SELECT {VIEW} WHERE id=$1");
    let view: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(view)
}

pub(crate) async fn recent(ctx: &Ctx, pool: &PgPool) -> Result<Vec<Value>, Failure> {
    let sql = format!(
        "SELECT {VIEW} WHERE requested_by=$1 AND authenticated_by=$2 ORDER BY created_at DESC,id DESC LIMIT 20"
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ctx.signed_in_id())
        .fetch_all(pool)
        .await?)
}

pub(crate) async fn job(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {VIEW} WHERE id=$1 AND requested_by=$2 AND authenticated_by=$3");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .bind(ctx.signed_in_id())
        .fetch_optional(pool)
        .await?
        .ok_or(Failure::NotFound)
}

pub(crate) fn launch(pool: PgPool) {
    tokio::spawn(async move {
        loop {
            match step(&pool).await {
                Ok(true) => continue,
                Ok(false) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                Err(error) => {
                    tracing::error!(%error, "CSV import step failed");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    });
}

/// A row failure: its message is checkpointed; a forbidden row stops the job.
pub(super) struct RowError {
    pub(super) message: String,
    pub(super) forbidden: bool,
    pub(super) retryable: bool,
}

impl From<Failure> for RowError {
    fn from(error: Failure) -> Self {
        fn retryable(error: &Failure) -> bool {
            match error {
                Failure::Database(sqlx::Error::Database(error)) => error
                    .code()
                    .is_none_or(|code| !code.starts_with("22") && !code.starts_with("23")),
                Failure::Database(_) | Failure::Unavailable(_) | Failure::BadGateway(_) => true,
                Failure::Batch { cause, .. } => retryable(cause),
                _ => false,
            }
        }
        let retryable = retryable(&error);
        let (status, message) = error.response_parts();
        Self {
            forbidden: matches!(status.as_u16(), 401 | 403),
            retryable,
            message,
        }
    }
}

fn bad(message: impl Into<String>) -> RowError {
    RowError {
        message: message.into(),
        forbidden: false,
        retryable: false,
    }
}

struct Job {
    pool: PgPool,
    context: Value,
    result: Value,
    id: Uuid,
    cursor: i32,
    timezone: String,
    created: i64,
}

async fn step(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let lease = Uuid::new_v4();
    type Claim = (
        Uuid,
        i32,
        i32,
        SqlJson<Value>,
        Uuid,
        i64,
        Value,
        Value,
        String,
        i64,
        Uuid,
        Value,
    );
    let claim: Option<Claim> = sqlx::query_as(
        "WITH next AS (
           SELECT id FROM csv_import_jobs WHERE status IN ('queued','running')
             AND coalesce(lease_until,0)<=(extract(epoch FROM now())*1000)::bigint
           ORDER BY created_at,id LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         UPDATE csv_import_jobs j SET status='running',lease=$1,lease_until=(extract(epoch FROM now())*1000)::bigint+900000
         FROM next WHERE j.id=next.id
         RETURNING j.id,cursor,total_steps,work->cursor,requested_by,access_revision,context,result,timezone,created_at,authenticated_by,
           authorization_context",
    )
    .bind(lease)
    .fetch_optional(pool)
    .await?;
    let Some((
        id,
        cursor,
        total,
        SqlJson(work),
        owner,
        revision,
        context,
        result,
        timezone,
        created,
        signed_in,
        authorization,
    )) = claim
    else {
        return Ok(false);
    };
    let account_sql = format!(
        "SELECT {} FROM app_users WHERE id=$1 AND active AND access_revision=$2",
        auth::ACCOUNT_COLUMNS
    );
    let account = sqlx::query_as(sqlx::AssertSqlSafe(account_sql))
        .bind(owner)
        .bind(revision)
        .fetch_optional(pool)
        .await?
        .and_then(|row| auth::account(row).ok());
    // An impersonated import stays authorized only while impersonation is enabled and the signed-in
    // account is still an active administrator, as Quarkus rechecks for every step.
    let impersonator = if signed_in == owner {
        Ok(None)
    } else {
        let admin: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active AND role='admin')",
        )
        .bind(signed_in)
        .fetch_one(pool)
        .await?;
        if admin && auth::impersonation_enabled() {
            Ok(Some(signed_in))
        } else {
            Err("Import impersonation is no longer authorized")
        }
    };
    let checked = match (account, impersonator) {
        (Some(account), Ok(impersonator)) => projected(account, &authorization)
            .map(|(account, preview)| (account, impersonator, preview)),
        (None, _) => Err("The submitting account's access changed"),
        (Some(_), Err(reason)) => Err(reason),
    };
    let (account, impersonator, preview) = match checked {
        Ok(checked) => checked,
        Err(reason) => {
            sqlx::query("UPDATE csv_import_jobs SET status='failed',result=jsonb_set(result,'{errors}',
                (result->'errors')||jsonb_build_array($3::text)),
                updated_at=(extract(epoch FROM now())*1000)::bigint,lease=NULL,lease_until=NULL WHERE id=$1 AND lease=$2")
                .bind(id).bind(lease).bind(reason).execute(pool).await?;
            return Ok(true);
        }
    };
    // A job submitted under a role preview runs on that preview's connections (`auth::preview`).
    let preview_pool = preview
        .then(|| auth::preview::pool(account.id, account.role))
        .flatten();
    let pool = preview_pool.as_ref().unwrap_or(pool);
    let mut job = Job {
        pool: pool.clone(),
        context,
        result,
        id,
        cursor,
        timezone,
        created,
    };
    let ctx = Ctx::new(Actor {
        development: account.id == auth::SEED_OPERATOR,
        account,
        impersonator,
    });
    let api = Api {
        ctx: &ctx,
        pool,
        job: id,
        lease,
        location_refs: Default::default(),
    };
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(840),
        apply(&api, &mut job, &work),
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) if !outcome.as_ref().is_err_and(|error| error.retryable) => outcome,
        _ => {
            sqlx::query("UPDATE csv_import_jobs SET lease=NULL,lease_until=(extract(epoch FROM now())*1000)::bigint+2000
                         WHERE id=$1 AND lease=$2")
                .bind(id).bind(lease).execute(pool).await?;
            tracing::warn!("CSV import step will retry after an infrastructure failure");
            return Ok(true);
        }
    };
    let counted = work["counted"] == true;
    let mut status = if cursor + 1 == total {
        "completed"
    } else {
        "running"
    };
    if let Err(error) = outcome {
        let reference = work["row"]["index"]
            .as_i64()
            .map_or_else(|| "reference".to_string(), |index| index.to_string());
        if let Some(errors) = job.result["errors"].as_array_mut() {
            errors.push(json!(format!(
                "{} ({reference}): {}",
                text(&work["kind"]),
                error.message
            )));
        }
        if error.forbidden {
            status = "failed";
        }
    }
    let advance = status != "failed";
    sqlx::query(
        "UPDATE csv_import_jobs SET status=$2,cursor=cursor+$3,processed_rows=processed_rows+$4,context=$5,result=$6,
         updated_at=(extract(epoch FROM now())*1000)::bigint,lease=NULL,lease_until=NULL
         WHERE id=$1 AND lease=$7 AND cursor=$8",
    )
    .bind(id).bind(status).bind(i32::from(advance)).bind(i32::from(advance && counted)).bind(&job.context)
    .bind(&job.result).bind(lease).bind(cursor).execute(pool).await?;
    Ok(true)
}

fn id(value: &Value) -> Result<Option<Uuid>, RowError> {
    match value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        None => Ok(None),
        Some(text) => text
            .parse()
            .map(Some)
            .map_err(|_| bad(format!("Invalid reference: {text}"))),
    }
}

fn remember(job: &mut Job, section: &str, key: &str, value: &Value) {
    if !job.context[section].is_object() {
        job.context[section] = json!({});
    }
    job.context[section][key] = value.clone();
}

fn increment(job: &mut Job, field: &str) {
    job.result[field] = json!(job.result[field].as_i64().unwrap_or(0) + 1);
}

async fn item_id(api: &Api<'_>, job: &Job, reference: &Value) -> Result<Uuid, RowError> {
    let alias = &job.context["items"][text(reference)];
    let item = id(if alias.is_null() { reference } else { alias })?
        .ok_or_else(|| bad("Item reference is missing"))?;
    api.require_item(item).await?;
    Ok(item)
}

fn integer(value: &Value) -> Result<i64, RowError> {
    value
        .as_i64()
        .filter(|number| i32::try_from(*number).is_ok())
        .ok_or_else(|| bad("CSV quantities must be whole numbers in the supported range"))
}

async fn quantities(api: &Api<'_>, job: &Job, components: &Value) -> Result<Value, RowError> {
    let mut result = Map::new();
    let Some(components) = components.as_array() else {
        return Ok(Value::Object(result));
    };
    if components.len() > 2000 {
        return Err(bad("Provide at most 2000 components"));
    }
    for component in components {
        let key = item_id(api, job, &component["itemId"]).await?.to_string();
        let quantity = integer(&component["quantity"])?;
        if quantity <= 0 {
            return Err(bad("Component quantity must be positive"));
        }
        let total = result.get(&key).and_then(Value::as_i64).unwrap_or(0) + quantity;
        result.insert(key, json!(total));
    }
    Ok(Value::Object(result))
}

fn normalize_location(value: &str) -> String {
    value
        .split(['/', '>', '\\'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" / ")
        .to_lowercase()
}

/// Id, full code, path and (unique) name of every active location.
async fn location_index(api: &Api<'_>) -> Result<Map<String, Value>, RowError> {
    let locations = api.locations().await?;
    let mut index = Map::new();
    let mut names: Map<String, Value> = Map::new();
    for location in &locations {
        let id = json!(location.id);
        index.insert(text(&id), id.clone());
        index.insert(location.full_code.to_lowercase(), id.clone());
        index.insert(normalize_location(&location.hierarchy_path), id.clone());
        let name = location.name.trim().to_lowercase();
        let entry = if names.contains_key(&name) {
            Value::Null
        } else {
            id.clone()
        };
        names.insert(name, entry);
    }
    for (name, id) in names {
        if !id.is_null() {
            index.entry(name).or_insert(id);
        }
    }
    Ok(index)
}

async fn location_path(
    api: &Api<'_>,
    segments: &[Value],
    create: bool,
) -> Result<Option<Uuid>, RowError> {
    if segments.len() > 16 {
        return Err(bad("Storage location paths allow at most 16 levels"));
    }
    let mut index = location_index(api).await?;
    let mut parent: Option<Uuid> = None;
    let mut path = Vec::new();
    for segment in segments {
        path.push(text(segment));
        let key = normalize_location(&path.join(" / "));
        if let Some(known) = index.get(&key) {
            parent = id(known)?;
            continue;
        }
        if !create {
            return Err(bad(format!("Storage location not found: {key}")));
        }
        let mut data = json!({"name":text(segment)});
        if let Some(parent) = parent {
            data["parentLocationId"] = json!(parent);
        }
        let created = api.create_location(&data).await?;
        parent = id(&created["id"])?;
        index.insert(key, created["id"].clone());
    }
    Ok(parent)
}

async fn apply(api: &Api<'_>, job: &mut Job, step: &Value) -> Result<(), RowError> {
    let row = &step["row"];
    match step["kind"].as_str().unwrap_or_default() {
        "skip" => Ok(()),
        "faction" => faction(api, job, row).await,
        "item" => item(api, job, row).await,
        "assembly" => {
            let mut data = object(&row["data"])?;
            data["itemQuantities"] = quantities(api, job, &row["components"]).await?;
            api.create_assembly(key(job, "assembly"), &data).await?;
            increment(job, "successAssemblies");
            Ok(())
        }
        "event" => event(api, job, row, false).await,
        "closeEvent" => event(api, job, row, true).await,
        "order" => order(api, job, row, "faction").await,
        "generalOrder" => order(api, job, row, "general").await,
        "return" => standalone_return(api, job, row).await,
        "checkout" => checkout(api, job, row).await,
        "operation" => {
            operation(api, job, row).await?;
            increment(job, "successOperations");
            Ok(())
        }
        _ => Err(bad("Unknown CSV import step")),
    }
}

fn object(value: &Value) -> Result<Value, RowError> {
    if value.is_object() {
        Ok(value.clone())
    } else {
        Err(bad("Import data must be an object"))
    }
}

async fn faction(api: &Api<'_>, job: &mut Job, row: &Value) -> Result<(), RowError> {
    let event_type = text(&row["eventType"]);
    let known = api.factions(&event_type).await?;
    let name = text(&row["name"]);
    let saved = match known.as_array().and_then(|rows| {
        rows.iter().find(|faction| {
            text(&faction["name"])
                .trim()
                .eq_ignore_ascii_case(name.trim())
        })
    }) {
        Some(faction) => faction["id"].clone(),
        None => api.create_faction(row).await?["id"].clone(),
    };
    remember(job, "factions", &text(&row["id"]), &saved);
    Ok(())
}

async fn item(api: &Api<'_>, job: &mut Job, row: &Value) -> Result<(), RowError> {
    let mut data = object(&row["data"])?;
    if let Some(segments) = row["storageLocationPath"].as_array()
        && text(&row["storageLocationId"]).trim().is_empty()
        && let Some(location) = location_path(
            api,
            segments,
            row["autoCreateLocations"].as_bool().unwrap_or(false),
        )
        .await?
    {
        data["storageLocation"] = json!(location);
    }
    let existing = row["isExisting"].as_bool().unwrap_or(false);
    let codes = row["assetCodes"].as_array().cloned().unwrap_or_default();
    let lots = row["lots"].as_array().cloned().unwrap_or_default();
    if existing {
        if let Some(fields) = data.as_object_mut() {
            fields.remove("amount");
        }
    } else if !codes.is_empty() || !lots.is_empty() {
        data["amount"] = json!(0);
    }
    let mut entry = json!({"item":data});
    if existing {
        entry["id"] = row["existingId"].clone();
    }
    if row["assetCodes"].is_array() {
        entry["assetCodes"] = row["assetCodes"].clone();
    }
    let saved = api
        .save_items(key(job, "item"), &json!({"items":[entry]}))
        .await?;
    let saved = saved
        .as_array()
        .and_then(|rows| rows.first().cloned())
        .ok_or_else(|| bad("Item was not saved"))?;
    let item = text(&saved["id"]);
    remember(
        job,
        "items",
        &format!("csv-new-{}", text(&row["index"])),
        &saved["id"],
    );
    let home = saved["storageLocation"].as_str().map(str::to_string);
    for source in lots {
        let mut lot = object(&source)?;
        let quantity = lot
            .as_object_mut()
            .and_then(|fields| fields.remove("quantity"))
            .unwrap_or(Value::Null);
        let number = text(&lot["lotNumber"]);
        let known = api.lots(&number).await?.into_iter().find(|candidate| {
            text(&candidate["itemId"]) == item
                && text(&candidate["lotNumber"]).eq_ignore_ascii_case(&number)
        });
        let mut transaction = json!({"itemId":item,"transactionType":"adjusted","reason":"CSV lot opening stock",
            "quantityChanged":integer(&quantity)?});
        if let Some(home) = &home {
            transaction["locationId"] = json!(home);
        }
        match known {
            Some(lot) => transaction["lotId"] = lot["id"].clone(),
            None => transaction["newLot"] = lot.clone(),
        }
        let identity = json!(["lot-opening-stock", item, number, home]);
        transaction["idempotencyKey"] = json!(command(&identity.to_string()));
        api.create_movement(&transaction).await?;
    }
    increment(
        job,
        if existing {
            "updatedItems"
        } else {
            "successItems"
        },
    );
    Ok(())
}

async fn events_of(api: &Api<'_>, event_type: &str) -> Result<Vec<Value>, RowError> {
    api.events(event_type).await
}

async fn event(api: &Api<'_>, job: &mut Job, row: &Value, close: bool) -> Result<(), RowError> {
    let mut data = object(&row["data"])?;
    let date = if data["startDate"].is_number() {
        data["startDate"].clone()
    } else {
        data["eventDate"].clone()
    };
    data["startDate"] = date.clone();
    if !data["endDate"].is_number() {
        data["endDate"] = date.clone();
    }
    data["plannedQuantities"] = quantities(api, job, &row["plannedItems"]).await?;
    data["usedQuantities"] = quantities(api, job, &row["usedItems"]).await?;
    let existing = events_of(api, &text(&data["eventType"]))
        .await?
        .into_iter()
        .find(|event| event["startDate"] == date);
    if close {
        // A failed opening step must not close an unrelated existing event.
        let saved = &job.context["events"][text(&row["index"])];
        if saved.is_null() {
            return Ok(());
        }
        let Some(event) = existing.filter(|event| event["id"] == *saved) else {
            return Err(bad("Imported event no longer exists"));
        };
        if row["usedItems"].as_array().is_none_or(Vec::is_empty)
            && let Some(fields) = data.as_object_mut()
        {
            fields.remove("usedQuantities");
        }
        api.save_event(key(job, "event"), id(&event["id"])?, &data)
            .await?;
        return Ok(());
    }
    if data["status"] == "completed" {
        data["status"] = json!("planned");
    }
    let target = existing
        .as_ref()
        .map(|event| id(&event["id"]))
        .transpose()?
        .flatten();
    let saved = api.save_event(key(job, "event"), target, &data).await?;
    logistics(api, job, &text(&saved["id"]), row).await?;
    remember(job, "events", &text(&row["index"]), &saved["id"]);
    increment(job, "successEvents");
    Ok(())
}

async fn logistics(api: &Api<'_>, job: &Job, event: &str, row: &Value) -> Result<(), RowError> {
    if let Some(sources) = row["attendees"].as_array().filter(|rows| !rows.is_empty()) {
        let mut people = api.people().await?;
        let mut attendees = api
            .attendees(event)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        for (index, source) in sources.iter().enumerate() {
            let mut data = object(source)?;
            let name = text(&data["personName"]);
            let matches: Vec<&Value> = people
                .iter()
                .filter(|person| {
                    text(&person["name"])
                        .trim()
                        .eq_ignore_ascii_case(name.trim())
                })
                .collect();
            if matches.len() > 1 {
                return Err(bad(format!("Ambiguous attendee name: {name}")));
            }
            let person = matches.first().map(|person| (*person).clone());
            if let Some(person) = &person {
                data["personId"] = person["id"].clone();
                data["personUserId"] = person["userId"].clone();
                data["personName"] = person["name"].clone();
            }
            if let Some(roles) = data["roles"].as_array_mut() {
                for role in roles {
                    let alias = &job.context["factions"][text(&role["factionId"])];
                    if alias.is_string() {
                        role["factionId"] = alias.clone();
                    }
                }
            }
            let known = person.as_ref().and_then(|person| {
                attendees
                    .iter()
                    .find(|attendee| attendee["person"]["id"] == person["id"])
                    .cloned()
            });
            let saved = api
                .save_attendee(
                    event,
                    known.as_ref().and_then(|row| row["id"].as_str()),
                    &data,
                    key(job, &format!("attendee:{index}")),
                )
                .await?;
            attendees.retain(|attendee| attendee["id"] != saved["id"]);
            attendees.push(saved.clone());
            if person.is_none() {
                people.push(saved["person"].clone());
            }
        }
    }
    if let Some(sources) = row["timeline"].as_array().filter(|rows| !rows.is_empty()) {
        let mut timeline = api
            .timeline(event)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        for (index, source) in sources.iter().enumerate() {
            let known = timeline
                .iter()
                .find(|entry| {
                    entry["category"] == source["category"]
                        && entry["title"] == source["title"]
                        && entry["startsAt"] == source["startsAt"]
                })
                .cloned();
            let saved = api
                .save_timeline(
                    event,
                    known.as_ref().and_then(|row| row["id"].as_str()),
                    source,
                    key(job, &format!("timeline:{index}")),
                )
                .await?;
            timeline.retain(|entry| entry["id"] != saved["id"]);
            timeline.push(saved);
        }
    }
    Ok(())
}

fn key(job: &Job, action: &str) -> Uuid {
    command(&format!("{}:{}:{action}", job.id, job.cursor))
}

async fn transition(
    api: &Api<'_>,
    job: &Job,
    row: &Value,
    kind: &str,
    order: &Value,
    status: &str,
) -> Result<Value, RowError> {
    let mut data = json!({"idempotencyKey":key(job, &format!("transition:{status}"))});
    if status == "ready" && row["pickupPoint"].is_object() {
        data["pickupLatitude"] = row["pickupPoint"]["latitude"].clone();
        data["pickupLongitude"] = row["pickupPoint"]["longitude"].clone();
    }
    api.transition_order(kind, text(&order["id"]), status, &data)
        .await
}

async fn prepare_order(
    api: &Api<'_>,
    job: &Job,
    kind: &str,
    order: &Value,
    quantities: &Value,
) -> Result<Value, RowError> {
    let mut assignments = Map::new();
    for (item, quantity) in quantities.as_object().into_iter().flatten() {
        let detail = api.item(item).await?;
        if detail["trackingMode"] != "serialized" {
            continue;
        }
        let needed = quantity.as_i64().unwrap_or(0) as usize;
        let available: Vec<Value> = api
            .item_assets(item)
            .await?
            .into_iter()
            .filter(|asset| asset["availabilityStatus"] == "available")
            .take(needed)
            .map(|asset| asset["id"].clone())
            .collect();
        if available.len() < needed {
            return Err(bad("Not enough available assets"));
        }
        assignments.insert(item.clone(), Value::Array(available));
    }
    let data = json!({"preparedQuantities":quantities,"assetAssignments":assignments,"idempotencyKey":key(job, "prepare")});
    api.prepare_order(kind, text(&order["id"]), &data).await
}

async fn return_quantities(
    api: &Api<'_>,
    job: &Job,
    kind: &str,
    id: &str,
    quantities: &Value,
    cumulative: bool,
) -> Result<Value, RowError> {
    if quantities.as_object().is_none_or(Map::is_empty) {
        return Err(bad("Returned quantities are missing"));
    }
    let order = api.order(kind, id).await?;
    let (mut lines, mut assets) = (Map::new(), Map::new());
    for (item, quantity) in quantities.as_object().into_iter().flatten() {
        let mut quantity = quantity.as_i64().unwrap_or(0);
        // Order preview rows describe the desired total; standalone return rows are individual movements.
        if cumulative {
            quantity -= order["returnedQuantities"][item].as_i64().unwrap_or(0);
        }
        if quantity <= 0 {
            continue;
        }
        let count = |field: &str| order[field][item].as_i64().unwrap_or(0);
        let outstanding = count("handedOverQuantities")
            - count("returnedQuantities")
            - count("consumedQuantities")
            - count("damagedQuantities")
            - count("writtenOffQuantities");
        let mut missing = count("missingQuantities");
        if let Some(assigned) = order["assetAssignments"][item].as_array() {
            let states = api.item_assets(item).await?;
            let mut selected = 0;
            for asset in assigned {
                if selected >= quantity {
                    break;
                }
                let id = if kind == "faction" {
                    &asset["id"]
                } else {
                    asset
                };
                let state = states
                    .iter()
                    .find(|candidate| candidate["id"] == *id)
                    .and_then(|candidate| candidate["availabilityStatus"].as_str());
                if matches!(state, Some("in_field" | "in_custody" | "lost")) {
                    assets.insert(text(id), json!({"outcome":"returned_good"}));
                    selected += 1;
                    missing -= i64::from(state == Some("lost"));
                }
            }
        } else {
            missing = missing.min((outstanding - quantity).max(0));
        }
        lines.insert(
            item.clone(),
            json!({"returned":quantity,"damaged":0,"missing":missing,"writtenOff":0}),
        );
    }
    if lines.is_empty() {
        return Ok(order);
    }
    api.return_order(
        kind,
        id,
        &json!({"lines":lines,"assets":assets,"idempotencyKey":key(job, "return")}),
    )
    .await
}

fn status_of(order: &Value) -> String {
    text(&order["status"])
}

async fn order(api: &Api<'_>, job: &mut Job, row: &Value, kind: &str) -> Result<(), RowError> {
    let mut data = object(&row["data"])?;
    let quantities = quantities(api, job, &row["requestedItems"]).await?;
    data["requestedQuantities"] = quantities.clone();
    let create_key = key(job, "create");
    let draft_key = key(job, "update-draft");
    let prior = match api
        .imported_order(kind, create_key, "order.created")
        .await?
    {
        Some(order) => Some(order),
        None if kind == "faction" => {
            api.imported_order(kind, draft_key, "order.draft_updated")
                .await?
        }
        None => None,
    };
    data["idempotencyKey"] = json!(create_key);
    let mut order = if let Some(order) = prior {
        order
    } else if kind == "faction" {
        let event_type = text(&data["eventType"]).trim().to_uppercase();
        let existing = api.orders("faction").await?.into_iter().find(|order| {
            order["eventType"] == event_type
                && text(&order["faction"]).eq_ignore_ascii_case(&text(&data["faction"]))
                && order["eventDate"] == data["eventDate"]
                && text(&order["notes"]).trim() == text(&data["notes"]).trim()
        });
        match existing {
            Some(existing) => {
                let mut order = api.order("faction", text(&existing["id"])).await?;
                if status_of(&order) == "preparing" {
                    order = transition(api, job, row, kind, &order, "submitted").await?;
                }
                if matches!(status_of(&order).as_str(), "draft" | "submitted") {
                    order = api
                        .update_order("faction", text(&order["id"]), &data, draft_key)
                        .await?;
                }
                order
            }
            None => api.create_order("faction", &data).await?,
        }
    } else {
        let event_type = text(&row["eventType"]);
        let date = row["eventDate"].clone();
        let event = match events_of(api, &event_type).await?.into_iter().find(|event| event["startDate"] == date) {
            Some(event) => event,
            None => api.save_event(key(job, "general-event"), None, &json!({"eventType":event_type,"startDate":date,"endDate":date,"status":"planned"})).await?,
        };
        data["eventOccurrenceId"] = event["id"].clone();
        let existing = api.orders("general").await?.into_iter().find(|order| {
            text(&order["name"]).eq_ignore_ascii_case(&text(&data["name"]))
                && order["eventOccurrenceId"] == event["id"]
        });
        match existing {
            Some(existing) => api.order("general", text(&existing["id"])).await?,
            None => api.create_order("general", &data).await?,
        }
    };
    let target = text(&row["targetStatus"]);
    // Resume existing orders too; a prior import may have stopped before its requested lifecycle finished.
    if target != "draft" && status_of(&order) == "draft" {
        order = transition(api, job, row, kind, &order, "submitted").await?;
    }
    let later = |states: &[&str]| states.contains(&target.as_str());
    if later(&[
        "ready",
        "picked_up",
        "returned",
        "closed",
        "partially_returned",
    ]) {
        if status_of(&order) == "submitted" {
            order = prepare_order(api, job, kind, &order, &quantities).await?;
        }
        if status_of(&order) == "preparing" {
            order = transition(api, job, row, kind, &order, "ready").await?;
        }
    }
    if later(&["picked_up", "returned", "closed", "partially_returned"])
        && status_of(&order) == "ready"
    {
        order = transition(api, job, row, kind, &order, "picked_up").await?;
    }
    let id = text(&order["id"]);
    let outstanding = matches!(
        status_of(&order).as_str(),
        "picked_up" | "partially_returned"
    );
    if kind == "faction" && later(&["returned", "closed"]) && outstanding {
        order = api
            .return_all(&id, &json!({"idempotencyKey":key(job, "return-all")}))
            .await?;
    } else if (kind == "faction" && target == "partially_returned"
        || kind == "general"
            && later(&["partially_returned", "returned", "closed"])
            && row["returnedItems"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()))
        && outstanding
    {
        let returned = quantities_owned(api, job, &row["returnedItems"]).await?;
        order = return_quantities(api, job, kind, &id, &returned, true).await?;
    }
    if target == "closed" && status_of(&order) == "returned" {
        order = transition(api, job, row, kind, &order, "closed").await?;
    }
    // The domain completes consumable-only orders at pickup.
    if !(target == "picked_up" && status_of(&order) == "returned") && status_of(&order) != target {
        return Err(bad(format!(
            "Order status is {}, expected {target}",
            status_of(&order)
        )));
    }
    increment(
        job,
        if kind == "faction" {
            "successOrders"
        } else {
            "successGeneralOrders"
        },
    );
    Ok(())
}

async fn quantities_owned(api: &Api<'_>, job: &Job, components: &Value) -> Result<Value, RowError> {
    quantities(api, job, components).await
}

/// A stable movement marker: replays find the movement and skip it.
fn marker(row: &Value, item: Uuid, kind: &str) -> String {
    let mut identity = row.clone();
    identity["itemId"] = json!(item);
    if let Some(fields) = identity.as_object_mut() {
        fields.remove("status");
        fields.remove("statusMessage");
    }
    format!("CSV {kind} {}", command(&identity.to_string()))
}

async fn previous(
    api: &Api<'_>,
    row: &Value,
    item: Uuid,
    kind: &str,
) -> Result<Vec<Value>, RowError> {
    let marker = marker(row, item, kind);
    Ok(api
        .movements(item, kind, &marker)
        .await?
        .into_iter()
        .filter(|tx| text(&tx["notes"]).contains(&marker))
        .collect())
}

async fn transact(
    api: &Api<'_>,
    row: &Value,
    item: Uuid,
    quantity: i64,
    asset: Option<&Value>,
    kind: &str,
) -> Result<(), RowError> {
    let marker = marker(row, item, kind);
    let asset_text = asset.map_or_else(|| "null".to_string(), text);
    let mut data = json!({"itemId":item,"quantityChanged":quantity,"transactionType":kind,"reason":format!("CSV import {kind}"),
        "notes":format!("{marker}: {}", text(&row["notes"])),"idempotencyKey":command(&format!("{marker}:{asset_text}"))});
    if let Some(asset) = asset {
        data["assetInstanceId"] = asset.clone();
    }
    for field in ["eventType", "faction"] {
        if row[field].is_string() {
            data[field] = row[field].clone();
        }
    }
    api.create_movement(&data).await?;
    Ok(())
}

async fn standalone_return(api: &Api<'_>, job: &mut Job, row: &Value) -> Result<(), RowError> {
    let item = item_id(api, job, &row["itemId"]).await?;
    let quantity = integer(&row["quantity"])?;
    let general = text(&row["generalOrderName"]);
    if !general.trim().is_empty() {
        let mut matching = Vec::new();
        for order in api.orders("general").await? {
            if !text(&order["name"]).eq_ignore_ascii_case(&general) {
                continue;
            }
            if let Some(date) = row["date"].as_i64() {
                let event = api.event(text(&order["eventOccurrenceId"])).await?;
                if event["startDate"].as_i64() != Some(date) {
                    continue;
                }
            }
            matching.push(order);
        }
        if matching.len() != 1 {
            return Err(bad("General order not found or ambiguous"));
        }
        let order = &matching[0];
        if matches!(status_of(order).as_str(), "returned" | "closed") {
            return Ok(());
        }
        return_quantities(
            api,
            job,
            "general",
            &text(&order["id"]),
            &json!({(item.to_string()):quantity}),
            false,
        )
        .await?;
    } else if api.item(item).await?["trackingMode"] == "serialized" {
        let assets = api.item_assets(item).await?;
        let codes = row["assetCodes"].as_array().cloned().unwrap_or_default();
        if codes.len() as i64 != quantity {
            return Err(bad("Asset codes must match the return quantity"));
        }
        let mut recorded = false;
        for code in codes {
            let asset = assets
                .iter()
                .find(|candidate| text(&candidate["assetCode"]).eq_ignore_ascii_case(&text(&code)))
                .ok_or_else(|| bad(format!("Asset not found: {}", text(&code))))?;
            if asset["availabilityStatus"] == "available" {
                continue;
            }
            transact(api, row, item, 1, Some(&asset["id"]), "checkin").await?;
            recorded = true;
        }
        if !recorded {
            return Ok(());
        }
    } else {
        if !previous(api, row, item, "checkin").await?.is_empty() {
            return Ok(());
        }
        if api.item(item).await?["stock"]["checkedOut"]
            .as_i64()
            .unwrap_or(0)
            == 0
        {
            return Ok(());
        }
        transact(api, row, item, quantity, None, "checkin").await?;
    }
    increment(job, "successReturns");
    Ok(())
}

async fn checkout(api: &Api<'_>, job: &mut Job, row: &Value) -> Result<(), RowError> {
    let item = item_id(api, job, &row["itemId"]).await?;
    let quantity = integer(&row["quantity"])?;
    let imported = previous(api, row, item, "checkout").await?;
    let already: i64 = imported
        .iter()
        .map(|tx| tx["quantityChanged"].as_i64().unwrap_or(0))
        .sum();
    if already >= quantity {
        return Ok(());
    }
    if api.item(item).await?["trackingMode"] == "serialized" {
        let assets = api.item_assets(item).await?;
        let codes = row["assetCodes"].as_array().cloned().unwrap_or_default();
        let selected: Vec<Value> = if codes.is_empty() {
            assets
                .iter()
                .filter(|asset| asset["availabilityStatus"] == "available")
                .take((quantity - already) as usize)
                .cloned()
                .collect()
        } else {
            let mut selected = Vec::new();
            for code in &codes {
                selected.push(
                    assets
                        .iter()
                        .find(|asset| text(&asset["assetCode"]).eq_ignore_ascii_case(&text(code)))
                        .cloned()
                        .ok_or_else(|| bad(format!("Asset not found: {}", text(code))))?,
                );
            }
            selected
        };
        let expected = if codes.is_empty() {
            quantity - already
        } else {
            quantity
        };
        let booked = |asset: &Value| {
            imported
                .iter()
                .any(|tx| tx["assetInstanceId"] == asset["id"])
        };
        let mut distinct: Vec<String> = selected.iter().map(|asset| text(&asset["id"])).collect();
        distinct.sort();
        distinct.dedup();
        if selected.len() as i64 != expected
            || distinct.len() as i64 != expected
            || selected
                .iter()
                .any(|asset| asset["availabilityStatus"] != "available" && !booked(asset))
        {
            return Err(bad("Not enough matching available assets"));
        }
        for asset in selected.iter().filter(|asset| !booked(asset)) {
            transact(api, row, item, 1, Some(&asset["id"]), "checkout").await?;
        }
    } else {
        transact(api, row, item, quantity, None, "checkout").await?;
    }
    increment(job, "successCheckouts");
    Ok(())
}

/// Resolves `@item:`, `@location:`, `@event:`, `@row:`, `@date:`/`@datetime:` references and German dates.
fn resolve<'a>(
    api: &'a Api<'a>,
    job: &'a Job,
    node: &'a Value,
    field: Option<&'a str>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RowError>> + Send + 'a>> {
    Box::pin(async move {
        match node {
            Value::Object(fields) => {
                let mut result = Map::new();
                for (key, value) in fields {
                    result.insert(key.clone(), resolve(api, job, value, Some(key)).await?);
                }
                Ok(Value::Object(result))
            }
            Value::Array(values) => {
                let mut result = Vec::new();
                for value in values {
                    result.push(resolve(api, job, value, None).await?);
                }
                Ok(Value::Array(result))
            }
            Value::String(value) => resolve_text(api, job, value, field).await,
            other => Ok(other.clone()),
        }
    })
}

fn date_field(field: Option<&str>, extra: bool) -> bool {
    field.is_some_and(|field| {
        ["Date", "availableFrom", "availableUntil", "returnDue"]
            .iter()
            .any(|suffix| field.ends_with(suffix))
            || extra
                && ["occurredAt", "nextDueAt", "receivedAt"]
                    .iter()
                    .any(|suffix| field.ends_with(suffix))
    })
}

fn german_date(value: &str) -> Result<i64, RowError> {
    chrono::NaiveDate::parse_from_str(value, "%d.%m.%Y")
        .map(|date| {
            date.and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp_millis()
        })
        .map_err(|_| bad(format!("Invalid CSV date: {value}")))
}

async fn resolve_text(
    api: &Api<'_>,
    job: &Job,
    value: &str,
    field: Option<&str>,
) -> Result<Value, RowError> {
    if value.trim().is_empty() && date_field(field, true) {
        return Ok(Value::Null);
    }
    if date_field(field, false)
        && value.len() == 10
        && value.as_bytes().get(2) == Some(&b'.')
        && value.as_bytes().get(5) == Some(&b'.')
    {
        return Ok(json!(german_date(value)?));
    }
    if !value.starts_with('@') {
        return Ok(json!(value));
    }
    let resolved: Option<String> = if let Some(needle) = value.strip_prefix("@item:") {
        let needle = needle.trim().to_lowercase();
        api.item_reference(&needle).await?.map(|id| id.to_string())
    } else if let Some(reference) = value.strip_prefix("@location:") {
        match location_index(api)
            .await?
            .get(&normalize_location(reference))
        {
            Some(location) => Some(text(location)),
            None if job.context["autoCreateLocations"] == true => {
                let segments: Vec<Value> = reference
                    .split(['/', '>', '\\'])
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(|part| json!(part))
                    .collect();
                if segments.len() > 1 {
                    location_path(api, &segments, true)
                        .await?
                        .map(|id| id.to_string())
                } else {
                    None
                }
            }
            None => None,
        }
    } else if let Some(reference) = value.strip_prefix("@event:") {
        match reference.split_once(':') {
            Some((event_type, date)) => {
                let date = german_date(date)?;
                events_of(api, event_type)
                    .await?
                    .into_iter()
                    .find(|event| event["startDate"].as_i64() == Some(date))
                    .map(|event| text(&event["id"]))
            }
            None => None,
        }
    } else if let Some(name) = value.strip_prefix("@row:") {
        job.context["outputs"][name].as_str().map(str::to_string)
    } else if let Some(offset) = value
        .strip_prefix("@date:")
        .or_else(|| value.strip_prefix("@datetime:"))
    {
        let Ok(offset) = offset.parse::<i32>() else {
            return Ok(json!(value));
        };
        // The day is taken in the import's time zone; dates are UTC midnight, date-times local noon.
        let millis: i64 = sqlx::query_scalar(
            "SELECT CASE WHEN $4 THEN (extract(epoch FROM ((day+time '12:00') AT TIME ZONE $2))*1000)::bigint
                    ELSE (extract(epoch FROM day::timestamp AT TIME ZONE 'UTC')*1000)::bigint END
             FROM (SELECT (to_timestamp($1/1000.0) AT TIME ZONE $2)::date+$3 AS day) d",
        )
        .bind(job.created).bind(&job.timezone).bind(offset).bind(value.starts_with("@datetime:"))
        .fetch_one(&job.pool).await.map_err(Failure::from)?;
        return Ok(json!(millis));
    } else {
        return Ok(json!(value));
    };
    resolved
        .map(Value::String)
        .ok_or_else(|| bad(format!("Reference could not be resolved: {value}")))
}

async fn operation(api: &Api<'_>, job: &mut Job, row: &Value) -> Result<(), RowError> {
    let mut data = object(&resolve(api, job, &row["data"], None).await?)?;
    let name = text(&row["name"]);
    let operation_key = command(&name);
    data["idempotencyKey"] = json!(operation_key);
    let result: Value = match row["operation"].as_str().unwrap_or_default() {
        "stock" => {
            let item = id(&data["itemId"])?.ok_or_else(|| bad("Item reference is missing"))?;
            let number = data["newLot"]["lotNumber"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text(&data["lotNumber"]));
            if !number.trim().is_empty() {
                let lot = api.lots(&number).await?.into_iter().find(|lot| {
                    lot["itemId"] == json!(item)
                        && text(&lot["lotNumber"]).eq_ignore_ascii_case(&number)
                });
                match lot {
                    Some(lot) => {
                        data["lotId"] = lot["id"].clone();
                        if let Some(fields) = data.as_object_mut() {
                            fields.remove("newLot");
                        }
                    }
                    None if !data["newLot"].is_object() => {
                        return Err(bad(format!("Inventory lot not found: {number}")));
                    }
                    None => {}
                }
            }
            api.create_movement(&data).await?["id"].clone()
        }
        "damage" => api.create_damage(&data).await?["id"].clone(),
        "repair" => api.create_repair(&data).await?["id"].clone(),
        "repair_transition" => {
            let repair_id = text(&data["repairId"]);
            let repair = api
                .repairs()
                .await?
                .into_iter()
                .find(|repair| text(&repair["id"]) == repair_id)
                .ok_or_else(|| bad("Repair case not found"))?;
            let stages = [
                "reported",
                "triaged",
                "awaiting_repair",
                "in_repair",
                "repaired",
                "verified",
                "returned_to_service",
            ];
            let (current, target) = (status_of(&repair), text(&data["status"]));
            let position = |status: &str| stages.iter().position(|stage| *stage == status);
            let complete = current == target
                || position(&target).is_some_and(|target| {
                    position(&current).is_some_and(|current| current > target)
                })
                || current == "written_off"
                    && matches!(target.as_str(), "triaged" | "awaiting_repair" | "in_repair");
            if complete {
                repair["id"].clone()
            } else {
                api.transition_repair(&repair_id, &data).await?["id"].clone()
            }
        }
        "maintenance" => {
            let existing = api.schedules().await?.into_iter().find(|entry| {
                entry["itemId"] == data["itemId"]
                    && entry["assetInstanceId"]
                        == data.get("assetInstanceId").cloned().unwrap_or(Value::Null)
                    && entry["maintenanceType"] == data["maintenanceType"]
                    && entry["intervalType"] == data["intervalType"]
            });
            match existing {
                Some(schedule) => schedule["id"].clone(),
                None => api.create_schedule(&data).await?["id"].clone(),
            }
        }
        "purchase" => {
            let vendor_name = text(&data["vendorName"]);
            let vendor = match api
                .vendors(&vendor_name)
                .await?
                .into_iter()
                .find(|vendor| text(&vendor["name"]) == vendor_name)
            {
                Some(vendor) => vendor,
                None => api.create_vendor(&json!({"name":vendor_name})).await?,
            };
            data["vendorId"] = vendor["id"].clone();
            let number = text(&data["orderNumber"]);
            let mut order = match api
                .purchase_orders(Some(&number))
                .await?
                .into_iter()
                .find(|order| text(&order["orderNumber"]) == number)
            {
                Some(order) => order,
                None => api.create_purchase_order(&data).await?,
            };
            if data["status"] == "ordered" && order["status"] == "draft" {
                order = api
                    .transition_purchase_order(text(&order["id"]), &json!({"status":"ordered"}))
                    .await?;
            }
            order["id"].clone()
        }
        "receipt" => {
            let order_id = text(&data["purchaseOrderId"]);
            let order = api
                .purchase_orders(None)
                .await?
                .into_iter()
                .find(|order| text(&order["id"]) == order_id)
                .ok_or_else(|| bad("Purchase order not found"))?;
            if let Some(lines) = data["lines"].as_array_mut() {
                for line in lines {
                    let target = order["lines"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|entry| entry["itemId"] == line["itemId"])
                        .ok_or_else(|| bad("Received item is missing from the purchase order"))?;
                    line["purchaseOrderLineId"] = target["id"].clone();
                }
            }
            api.receive_goods(&data).await?["id"].clone()
        }
        "equipment" => {
            let item = text(&data["itemId"]);
            let profile = api.equipment(&item).await?;
            data["revision"] = profile["revision"].clone();
            let changed = data
                .as_object()
                .into_iter()
                .flatten()
                .any(|(field, value)| {
                    !matches!(
                        field.as_str(),
                        "itemId" | "reason" | "revision" | "idempotencyKey"
                    ) && profile[field] != *value
                });
            if changed {
                api.update_equipment(&item, &data).await?;
            }
            json!(item)
        }
        "commitment" => {
            let item = text(&data["itemId"]);
            let profile = api.equipment(&item).await?;
            data["revision"] = profile["revision"].clone();
            let commitments = profile["commitments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let existing = commitments.iter().find(|entry| {
                entry["status"] != "cancelled"
                    && entry["availableFrom"] == data["availableFrom"]
                    && entry["availableUntil"] == data["availableUntil"]
                    && entry["quantity"] == data["quantity"]
                    && entry["eventId"] == data.get("eventId").cloned().unwrap_or(Value::Null)
            });
            match existing {
                Some(entry) => entry["id"].clone(),
                None => {
                    let saved = api.commit_equipment(&item, &data).await?;
                    saved["commitments"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|entry| commitments.iter().all(|prior| prior["id"] != entry["id"]))
                        .map(|entry| entry["id"].clone())
                        .ok_or_else(|| bad("Commitment not found"))?
                }
            }
        }
        "loan" => {
            match api
                .loans()
                .await?
                .into_iter()
                .find(|loan| loan["commitmentId"] == data["commitmentId"])
            {
                Some(loan) => loan["id"].clone(),
                None => api.create_loan(&data).await?["id"].clone(),
            }
        }
        "loan_collect" => {
            let loan_id = text(&data["loanId"]);
            let loan = api
                .loans()
                .await?
                .into_iter()
                .find(|loan| text(&loan["id"]) == loan_id)
                .ok_or_else(|| bad("Loan agreement not found"))?;
            data["revision"] = loan["revision"].clone();
            if loan["collected"].as_i64() >= loan["quantity"].as_i64() {
                loan["id"].clone()
            } else {
                api.collect_loan(&loan_id, &data, key(job, "loan-collect"))
                    .await?["id"]
                    .clone()
            }
        }
        "transfer" => {
            let mut transfer = api.create_transfer(&data).await?;
            if data["status"] == "received" {
                let id = text(&transfer["id"]);
                if matches!(status_of(&transfer).as_str(), "requested" | "picking") {
                    transfer = api.dispatch_transfer(&id,
                        &json!({"idempotencyKey":command(&format!("{name}:dispatch")),"notes":data.get("notes").cloned().unwrap_or(Value::Null)})).await?;
                }
                if status_of(&transfer) == "in_transit" {
                    let lines: Vec<Value> = transfer["lines"].as_array().into_iter().flatten().map(|line|
                        json!({"transferLineId":line["id"],"receivedQuantity":line["pickedQuantity"],"discrepancyQuantity":0})).collect();
                    transfer = api.receive_transfer(&id,
                        &json!({"idempotencyKey":command(&format!("{name}:receive")),"lines":lines,"notes":data.get("notes").cloned().unwrap_or(Value::Null)})).await?;
                }
            }
            transfer["id"].clone()
        }
        "count" => {
            let number = text(&data["sessionNumber"]);
            match api
                .counts(&number)
                .await?
                .into_iter()
                .find(|count| text(&count["sessionNumber"]) == number)
            {
                Some(count) => count["id"].clone(),
                None => api.create_count(&data).await?["id"].clone(),
            }
        }
        "member_request" => {
            data["commandId"] = json!(operation_key);
            api.member_request(&data).await?["id"].clone()
        }
        "member_return" => {
            let custody = api.member_custody().await?;
            let item = text(&data["itemId"]);
            let quantity = data["quantity"].as_i64().unwrap_or(0);
            let row = custody
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| {
                    text(&entry["itemId"]) == item
                        && entry["checkedOut"].as_i64().unwrap_or(0) >= quantity
                })
                .cloned()
                .ok_or_else(|| bad("No own custody found for this return"))?;
            data["custodyKey"] = row["key"].clone();
            data["commandId"] = json!(operation_key);
            if !row["assetInstanceId"].is_null() {
                data["assetId"] = row["assetInstanceId"].clone();
            }
            api.member_return(&data).await?["id"].clone()
        }
        _ => return Err(bad("Unknown CSV operation")),
    };
    remember(job, "outputs", &name, &result);
    Ok(())
}

/// The account a job runs as: the stored one while its roles and factions still match the submission,
/// or, for a development administrator's role preview, the submitted projection (`true`). Anything else
/// stops the import, as in Quarkus.
fn projected(
    account: crate::operations::contracts::Account,
    authorization: &Value,
) -> Result<(crate::operations::contracts::Account, bool), &'static str> {
    use crate::operations::contracts::Role;
    let roles: Vec<Role> =
        serde_json::from_value(authorization["roles"].clone()).unwrap_or_default();
    let factions: Vec<String> =
        serde_json::from_value(authorization["factions"].clone()).unwrap_or_default();
    let same_roles = roles.iter().collect::<std::collections::BTreeSet<_>>()
        == account
            .roles
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
    if same_roles && factions == account.factions {
        return Ok((account, false));
    }
    let development = std::env::var("RUST_DEV_AUTH").as_deref() == Ok("true");
    let Some(role) = roles.iter().max().copied() else {
        return Err("Import authorization no longer matches the submitting account");
    };
    if !development || account.role != Role::Admin {
        return Err("Import authorization no longer matches the submitting account");
    }
    Ok((
        crate::operations::contracts::Account {
            role,
            roles,
            factions,
            ..account
        },
        true,
    ))
}
