//! Operational reports (Quarkus contract): report-specific rows built from current facts, stored as one
//! generation, then filtered, authorized per row for the reader and paged.

use std::collections::HashMap;

use crate::operations::contracts::Role;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::operations::kernel::{Actor, Ctx};
use crate::operations::{
    auth::{self},
    events::records,
    kernel::Failure,
    kernel::like_pattern,
    kernel::timestamp,
    maintenance::schedules,
    stock::custody,
};
use crate::platform::api::business_timezone;
use crate::reporting::api;

/// Exports stay bounded at 25,000 rows, as in Quarkus; generated reports use `REPORT_MAX_OUTPUT_ROWS`.
const MAX_EXPORT: i64 = 25_000;
const FRESH_FOR: i64 = 300_000;
const FILTERS: [&str; 9] = [
    "itemId",
    "eventId",
    "locationId",
    "siteId",
    "category",
    "status",
    "from",
    "to",
    "search",
];
const DEFINITIONS: [(&str, &str); 8] = [
    (
        "events",
        "One row per event/item, including planned-only items. Planned is total forecast; requested is active order demand. Handed over is historical deployment and survives returns. Outstanding = handed over minus good/damaged returns, consumption and write-offs. Missing remains outstanding. Date filter uses event start date.",
    ),
    (
        "availability",
        "Current bulk/lot positions and individual serialized assets by actual location. Available is unrestricted organization stock; private/external or commitment-required stock needs event-specific planning and is zero here. Ownership is separate from physical on-hand. Available excludes reservations, damage, quarantine, unusable lots, blocked maintenance and items held by an open contributor damage report. Transit and custody (including pending checks) are separate from on-hand. Unlocated legacy quantities are shown as unassigned with zero location availability until reconciled. Inactive locations remain traceable. Date is snapshot date, not historical stock.",
    ),
    (
        "returns",
        "Unresolved custody by item/person/order/asset. Pending acknowledgement is a subset of outstanding, never subtracted twice. Missing is still outstanding. Date is event end date where attributable; otherwise unknown. This is an unresolved worklist, not historical custody at a selected date.",
    ),
    (
        "repairs",
        "Open repair cases, excluding returned-to-service and written-off cases, plus unresolved damage incidents not yet assigned a repair case. Repaired and verified cases remain in backlog until release. Quantity is the originating damage quantity for cases and unresolved quantity for incidents. Date is case/incident creation date.",
    ),
    (
        "maintenance",
        "Active schedules with unknown/due/warning/healthy status at generation. Calendar warning windows are days; meter windows use hours or checkout count. Missing meter evidence is unknown, not zero. Date is next calendar due date; meter schedules have no calendar date.",
    ),
    (
        "purchases",
        "One row per supplier purchase line, including drafts and cancelled orders. Ordered is recorded line quantity; received is delivered quantity. Open delivery excludes draft/cancelled/closed purchases. Value cents = ordered quantity × unit price cents, not paid cost. Filter status before comparing committed spend. Date is order date.",
    ),
    (
        "counts",
        "Completed counts only (posted/cancelled), so reports cannot reveal expected quantities during a blind count. Original count, recount, approved count and signed variance are retained separately. Date is completion date, or last update for cancelled sessions. Only posted variances changed stock.",
    ),
    (
        "movements",
        "Immutable consumed and written-off transactions, one row per ledger record. Reversals retain their negative quantities. Unassigned historical events are not guessed. Date is the transaction occurrence date in the business time zone. Group by month and type for trends.",
    ),
];

fn definition(name: &str) -> Result<&'static str, Failure> {
    DEFINITIONS
        .iter()
        .find(|(report, _)| *report == name)
        .map(|(_, text)| *text)
        .ok_or(Failure::NotFound)
}

fn require_warehouse(ctx: &Ctx) -> Result<(), Failure> {
    ctx.actor.require(Role::WarehouseCrew)
}

pub(crate) async fn definitions(ctx: &Ctx) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    Ok(Value::Object(
        DEFINITIONS
            .iter()
            .map(|(name, text)| ((*name).to_string(), json!(text)))
            .collect(),
    ))
}

/// Calendar date (midnight UTC epoch ms) of an instant in the business time zone.
const LOCAL_DATE: &str =
    "((to_timestamp({}/1000.0) AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint*86400000";
const TODAY: &str = "((now() AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint*86400000";
const TREE: &str = "WITH RECURSIVE tree AS (
    SELECT id,id root_id,name root_name FROM storage_locations WHERE parent_location_id IS NULL
    UNION ALL SELECT l.id,t.root_id,t.root_name FROM storage_locations l JOIN tree t ON l.parent_location_id=t.id)";

fn local_date(expression: &str) -> String {
    LOCAL_DATE.replace("{}", expression)
}

fn item_json(alias: &str) -> String {
    format!(
        "jsonb_build_object('itemId',{alias}.id,'item',coalesce({alias}.name,'Unknown item'),'category',{alias}.category)"
    )
}

/// Location, its site (top-level location) and whether it is active; `Unassigned` without a location.
fn location_json(alias: &str, tree: &str) -> String {
    format!("jsonb_build_object('locationId',{alias}.id,'location',coalesce({alias}.name,'Unassigned'),
        'siteId',{tree}.root_id,'site',coalesce({tree}.root_name,'Unassigned'),'locationActive',coalesce({alias}.active,false))")
}

/// Freely usable stock: private (resource access decides) or unrestricted organization equipment.
const FREELY: &str = "(i.access_policy_id IS NOT NULL OR i.ownership_type='organization' AND i.availability_policy='available')";

fn source(name: &str) -> Result<String, Failure> {
    let blocked = schedules::blocking_predicate();
    let item = item_json("i");
    let sql = match name {
        "events" => {
            let facts = records::FACTS.replace("rust_policy_visible(i.access_policy_id,$1,false)", "true");
            let metrics = "array['requested','prepared','handedOver','returned','consumed','damaged','missing','writtenOff','outstanding']";
            format!(
                "SELECT jsonb_build_object('id',e.id||':'||x.id,'eventId',e.id,'event',e.name,'date',e.start_date,
                   'status',e.status,'planned',coalesce((facts.planned->>x.id)::int,0))
                   || {item}
                   || (SELECT jsonb_object_agg(m,coalesce((facts.quantities->m->>x.id)::int,0)) FROM unnest({metrics}) m)
                 FROM event_occurrences e {facts} CROSS JOIN LATERAL jsonb_array_elements_text(facts.ids) x(id)
                 LEFT JOIN items i ON i.id=x.id::uuid WHERE $1::text IS NOT NULL ORDER BY e.id,x.id"
            )
        }
        "availability" => {
            let location = location_json("l", "t");
            // Item-level eligibility: open contributor damage, out of service, or blocking item maintenance.
            let usable = |blocking: &str| {
                format!(
                    "(NOT EXISTS(SELECT 1 FROM member_requests r WHERE r.item_id=i.id AND r.kind='damage' AND r.status<>'resolved'
                       AND r.damage_report_id IS NULL) AND NOT i.out_of_service AND NOT ({blocking}))"
                )
            };
            let position_usable = usable(&blocked);
            let item_usable = usable(&blocked.replace("a.id", "NULL::uuid"));
            format!(
                "{TREE}, allocated AS MATERIALIZED (
                   SELECT f.* FROM (
                     SELECT DISTINCT p.item_id FROM inventory_positions p JOIN items i ON i.id=p.item_id
                     WHERE i.tracking_mode<>'serialized'
                   ) ids CROSS JOIN LATERAL rust_fefo_positions(ids.item_id) f
                 )
                 SELECT jsonb_build_object('id',p.id,'date',{TODAY},'tracking',i.tracking_mode,'lot',lot.lot_number,
                   'onHand',p.quantity_on_hand,'reserved',coalesce(f.reserved,0),'damaged',p.quantity_damaged,
                   'quarantined',p.quantity_quarantined,'inTransit',p.quantity_in_transit,'ownership',i.ownership_type,
                   'owner',i.owner_name,
                   'available',CASE WHEN {FREELY} AND {position_usable} AND NOT (i.tracking_mode='lot_tracked' AND p.lot_id IS NULL)
                     THEN coalesce(f.available,0) ELSE 0 END) || {item} || {location}
                 FROM inventory_positions p JOIN items i ON i.id=p.item_id LEFT JOIN inventory_lots lot ON lot.id=p.lot_id
                 JOIN storage_locations l ON l.id=p.location_id LEFT JOIN tree t ON t.id=l.id
                 LEFT JOIN asset_instances a ON false
                 LEFT JOIN allocated f ON f.position_id=p.id
                 WHERE i.tracking_mode<>'serialized'
                 UNION ALL
                 SELECT jsonb_build_object('id',i.id||':unlocated','date',{TODAY},'tracking',i.tracking_mode,
                   'status','location_reconciliation_required','ownership',i.ownership_type,'owner',i.owner_name,
                   'onHand',u.unlocated,'available',0) || {item}
                   || jsonb_build_object('locationId',null,'location','Unassigned','siteId',null,'site','Unassigned','locationActive',false)
                 FROM items i CROSS JOIN LATERAL (SELECT greatest(0,s.on_hand-coalesce((SELECT sum(p.quantity_on_hand)
                   FROM inventory_positions p WHERE p.item_id=i.id),0))::bigint unlocated FROM rust_item_stock(i.id) s) u
                 WHERE i.tracking_mode<>'serialized' AND u.unlocated>0
                 UNION ALL
                 SELECT jsonb_build_object('id',a.id,'date',{TODAY},'tracking','serialized','asset',a.asset_code,
                   'status',a.availability_status,'ownership',i.ownership_type,'owner',i.owner_name,
                   'onHand',CASE WHEN c.counted AND c.held THEN 1 ELSE 0 END,
                   'available',CASE WHEN c.counted AND c.held AND NOT c.damaged AND a.availability_status='available'
                     AND l.id IS NOT NULL AND {FREELY} AND {item_usable} AND NOT a.out_of_service
                     AND a.condition_status NOT IN ('damaged','unsafe','lost') AND NOT ({blocked}) THEN 1 ELSE 0 END,
                   'reserved',CASE WHEN c.counted AND c.held AND a.availability_status IN ('reserved','staged') THEN 1 ELSE 0 END,
                   'damaged',CASE WHEN c.counted AND c.held AND c.damaged THEN 1 ELSE 0 END,
                   'inTransit',CASE WHEN c.counted AND a.availability_status='in_transit' THEN 1 ELSE 0 END,
                   'outstanding',CASE WHEN c.counted AND a.availability_status IN ('in_custody','in_field','returned_pending_check')
                     THEN 1 ELSE 0 END) || {item} || {location}
                 FROM asset_instances a JOIN items i ON i.id=a.item_id
                 LEFT JOIN storage_locations l ON l.id=a.current_location_id LEFT JOIN tree t ON t.id=l.id
                 CROSS JOIN LATERAL (SELECT a.active AND a.availability_status NOT IN ('lost','written_off')
                     AND a.condition_status<>'lost' counted,
                   a.availability_status NOT IN ('in_transit','in_custody','in_field','returned_pending_check') held,
                   a.availability_status IN ('damaged','in_repair') OR a.condition_status IN ('damaged','unsafe') damaged) c"
            )
        }
        "repairs" => {
            let location = location_json("l", "t");
            format!(
                "{TREE}
                 SELECT jsonb_build_object('id',c.id,'date',{created},'status',c.status,'quantity',d.quantity,
                   'owner',o.name,'vendor',v.name,'asset',a.asset_code,'safetyImpact',c.safety_impact,
                   'partsAndCostNotes',c.parts_and_cost_notes,'verification',c.verification_result,'assemblyId',d.assembly_id)
                   || {item} || CASE WHEN a.id IS NULL THEN '{{}}'::jsonb ELSE {location} END
                 FROM repair_cases c JOIN damage_reports d ON d.id=c.damage_report_id LEFT JOIN items i ON i.id=d.item_id
                 LEFT JOIN asset_instances a ON a.id=c.asset_instance_id LEFT JOIN storage_locations l ON l.id=a.current_location_id
                 LEFT JOIN tree t ON t.id=l.id LEFT JOIN app_users o ON o.id=c.repair_owner_id LEFT JOIN vendors v ON v.id=c.repair_vendor_id
                 WHERE c.status NOT IN ('returned_to_service','written_off')
                 UNION ALL
                 SELECT jsonb_build_object('id',d.id,'date',{reported},'status','awaiting_triage',
                   'quantity',greatest(0,d.quantity-d.repaired_quantity-d.written_off_quantity),'assembly',s.name,
                   'safetyImpact',d.safety_impact,'notes',d.description,'assemblyId',d.assembly_id)
                   || {item} || CASE WHEN a.id IS NULL THEN '{{}}'::jsonb ELSE {location} END
                 FROM damage_reports d LEFT JOIN items i ON i.id=d.item_id LEFT JOIN assemblies s ON s.id=d.assembly_id
                 LEFT JOIN asset_instances a ON a.id=d.asset_instance_id LEFT JOIN storage_locations l ON l.id=a.current_location_id
                 LEFT JOIN tree t ON t.id=l.id
                 WHERE NOT EXISTS(SELECT 1 FROM repair_cases c WHERE c.damage_report_id=d.id)
                   AND d.status NOT IN ('resolved','returned_to_service','written_off')
                   AND d.quantity>d.repaired_quantity+d.written_off_quantity",
                created = local_date("c.created_at"),
                reported = local_date("d.created_at"),
            )
        }
        "maintenance" => {
            let location = location_json("l", "t");
            let meter = schedules::METER;
            format!(
                "{TREE}
                 SELECT jsonb_build_object('id',s.id,'date',CASE WHEN s.next_due_at IS NULL THEN NULL ELSE {due} END,
                   'status',CASE WHEN s.interval_type='date' THEN CASE WHEN s.next_due_at IS NULL THEN 'unknown'
                       WHEN s.next_due_at<=(extract(epoch FROM now())*1000) THEN 'due' WHEN s.warning_window IS NULL THEN 'unknown'
                       WHEN s.next_due_at-(extract(epoch FROM now())*1000)<=s.warning_window*86400000 THEN 'warning' ELSE 'healthy' END
                     ELSE CASE WHEN ({meter}) IS NULL OR s.next_due_value IS NULL THEN 'unknown'
                       WHEN ({meter})>=s.next_due_value THEN 'due' WHEN s.warning_window IS NULL THEN 'unknown'
                       WHEN ({meter})+s.warning_window>=s.next_due_value THEN 'warning' ELSE 'healthy' END END,
                   'type',s.maintenance_type,'interval',s.interval_type,'nextDue',s.next_due_value,
                   'meter',CASE WHEN s.interval_type='date' THEN NULL ELSE ({meter}) END,
                   'warningWindow',s.warning_window,'blocking',s.checkout_blocking,'asset',a.asset_code,'responsible',r.name)
                   || {item} || CASE WHEN a.id IS NULL THEN '{{}}'::jsonb ELSE {location} END
                 FROM maintenance_schedules s JOIN items i ON i.id=s.item_id LEFT JOIN asset_instances a ON a.id=s.asset_instance_id
                 LEFT JOIN storage_locations l ON l.id=a.current_location_id LEFT JOIN tree t ON t.id=l.id
                 LEFT JOIN app_users r ON r.id=s.responsible_person_id WHERE s.active
                 UNION ALL
                 SELECT jsonb_build_object('id',i.id||':safety','date',NULL,'status','out_of_service','type','safety_hold',
                   'interval','condition','blocking',true) || {item} || {location}
                 FROM items i LEFT JOIN storage_locations l ON l.id=i.storage_location_id LEFT JOIN tree t ON t.id=l.id
                 WHERE i.active AND i.out_of_service
                 UNION ALL
                 SELECT jsonb_build_object('id',a.id||':safety','date',NULL,'status','out_of_service','type','safety_hold',
                   'interval','condition','blocking',true,'asset',a.asset_code) || {item} || {location}
                 FROM asset_instances a JOIN items i ON i.id=a.item_id LEFT JOIN storage_locations l ON l.id=a.current_location_id
                 LEFT JOIN tree t ON t.id=l.id
                 WHERE i.active AND i.tracking_mode='serialized' AND a.active AND a.out_of_service",
                due = local_date("s.next_due_at"),
            )
        }
        "purchases" => format!(
            "SELECT jsonb_build_object('id',q.id,'date',o.order_date,'month',to_char(to_timestamp(o.order_date/1000) AT TIME ZONE 'UTC','YYYY-MM'),
               'purchase',o.order_number,'supplier',v.name,'eventId',o.event_occurrence_id,'status',o.status,
               'expectedDelivery',o.expected_delivery_date,'ordered',q.ordered_quantity,'received',q.received_quantity,
               'openDelivery',CASE WHEN o.status IN ('ordered','partially_received') THEN greatest(0,q.ordered_quantity-q.received_quantity) ELSE 0 END,
               'valueCents',q.ordered_quantity::bigint*q.unit_price_cents) || {item}
             FROM purchase_order_lines q JOIN purchase_orders o ON o.id=q.purchase_order_id JOIN vendors v ON v.id=o.vendor_id
             JOIN items i ON i.id=q.item_id WHERE $1::text IS NOT NULL"
        ),
        "counts" => {
            let location = location_json("l", "t");
            format!(
                "{TREE}
                 SELECT jsonb_build_object('id',q.id,'date',{done},'session',c.session_number,'status',c.status,
                   'expected',q.expected_quantity,'counted',q.counted_quantity,'recounted',q.recounted_quantity,
                   'approved',q.approved_quantity,'variance',q.variance_quantity) || {item} || {location}
                 FROM inventory_count_lines q JOIN inventory_count_sessions c ON c.id=q.count_session_id
                 JOIN items i ON i.id=q.item_id LEFT JOIN storage_locations l ON l.id=q.location_id LEFT JOIN tree t ON t.id=l.id
                 WHERE c.status IN ('posted','cancelled')",
                done = local_date("coalesce(c.completed_at,c.updated_at)"),
            )
        }
        "movements" => {
            let location = location_json("l", "t");
            format!(
                "{TREE}
                 SELECT jsonb_build_object('id',x.id,'date',{date},
                   'month',to_char((to_timestamp(x.occurred_at/1000.0) AT TIME ZONE $1)::date,'YYYY-MM'),
                   'status',x.type,'quantity',x.quantity,'eventId',x.event_occurrence_id,
                   'event',coalesce(e.name,'Unassigned historical movement'),'reason',x.reason,'actor',u.name)
                   || {item} || {location}
                 FROM stock_transactions x JOIN items i ON i.id=x.item_id JOIN app_users u ON u.id=x.user_id
                 LEFT JOIN event_occurrences e ON e.id=x.event_occurrence_id
                 LEFT JOIN storage_locations l ON l.id=x.source_location_id LEFT JOIN tree t ON t.id=l.id
                 WHERE x.type IN ('consumed','written_off')",
                date = local_date("x.occurred_at"),
            )
        }
        _ => return Err(Failure::NotFound),
    };
    Ok(sql)
}

/// The returns worklist: every unresolved custody balance with its event date and expected return place.
async fn returns_rows(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Vec<Value>, Failure> {
    let balances = custody::snapshot(ctx, tx, None, true).await?;
    if balances.len() as i64 > crate::platform::api::settings::report_output_rows() {
        return Err(Failure::TooLarge("Report exceeds its row budget"));
    }
    let reference =
        |row: &Value, field: &str| row[field].as_str().and_then(|id| id.parse::<Uuid>().ok());
    let items: Vec<_> = balances
        .iter()
        .map(|balance| reference(balance, "itemId").unwrap_or_default())
        .collect();
    let events: Vec<_> = balances
        .iter()
        .filter_map(|balance| reference(balance, "eventOccurrenceId"))
        .collect();
    type ReturnFacts = (Uuid, String, String, Option<Uuid>, Option<String>);
    let facts: Vec<ReturnFacts> = sqlx::query_as(
        "SELECT i.id,i.name,i.category,l.id,l.name FROM items i
         LEFT JOIN storage_locations l ON l.id=coalesce(i.return_location_id,i.storage_location_id)
         WHERE i.id=ANY($1)",
    )
    .bind(&items)
    .fetch_all(&mut **tx)
    .await?;
    let facts: HashMap<_, _> = facts
        .into_iter()
        .map(|(item, name, category, home, home_name)| (item, (name, category, home, home_name)))
        .collect();
    let dates: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id,end_date FROM event_occurrences WHERE id=ANY($1)")
            .bind(&events)
            .fetch_all(&mut **tx)
            .await?;
    let dates: HashMap<_, _> = dates.into_iter().collect();
    let mut rows = Vec::with_capacity(balances.len());
    for (balance, item) in balances.into_iter().zip(items) {
        let (name, category, home, home_name) = facts.get(&item).ok_or(sqlx::Error::RowNotFound)?;
        let event = reference(&balance, "eventOccurrenceId");
        let end = event.and_then(|id| dates.get(&id));
        rows.push(json!({"id":balance["key"],"person":balance["person"],"eventId":event,"event":balance["event"],
            "date":end,"outstanding":balance["checkedOut"],"pendingAcknowledgement":balance["pendingQuantity"],
            "orderId":balance["orderId"],"orderKind":balance["orderKind"],"assetId":balance["assetInstanceId"],
            "expectedReturnLocation":home_name,"locationId":home,"itemId":item,"item":name,"category":category}));
    }
    Ok(rows)
}

/// Tables each report reads: only their writes (and a new business day) make a generation stale.
fn source_tables(name: &str) -> &'static [&'static str] {
    match name {
        "events" => &[
            "items",
            "event_occurrences",
            "orders",
            "order_lines",
            "stock_transactions",
        ],
        "availability" => &[
            "items",
            "storage_locations",
            "asset_instances",
            "inventory_positions",
            "inventory_lots",
            "stock_transactions",
            "stock_reservations",
            "damage_reports",
            "maintenance_schedules",
            "equipment_commitments",
            "loan_arrangements",
            "member_requests",
        ],
        "returns" => &[
            "items",
            "storage_locations",
            "orders",
            "order_lines",
            "order_line_asset_assignments",
            "stock_transactions",
            "return_submissions",
            "event_occurrences",
            "app_users",
        ],
        "repairs" => &[
            "assemblies",
            "items",
            "storage_locations",
            "asset_instances",
            "repair_cases",
            "damage_reports",
            "vendors",
            "app_users",
        ],
        "maintenance" => &[
            "items",
            "storage_locations",
            "asset_instances",
            "maintenance_schedules",
            "stock_transactions",
            "app_users",
        ],
        "purchases" => &[
            "items",
            "vendors",
            "purchase_orders",
            "purchase_order_lines",
            "event_occurrences",
        ],
        "counts" => &[
            "items",
            "storage_locations",
            "inventory_count_sessions",
            "inventory_count_lines",
        ],
        "movements" => &[
            "items",
            "storage_locations",
            "stock_transactions",
            "app_users",
            "event_occurrences",
        ],
        _ => &[],
    }
}

async fn source_token(
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (now() AT TIME ZONE $2)::date::text||coalesce((SELECT string_agg('|'||name||':'||revision||':'||epoch,'' ORDER BY name)
           FROM (SELECT name,sum(revision) revision,min(epoch::text) epoch FROM source_revisions WHERE name=ANY($1) GROUP BY name) r),'')",
    )
    .bind(source_tables(name))
    .bind(business_timezone())
    .fetch_one(&mut **tx)
    .await
}

/// Builds a new generation of the report (the job lease keeps builds of one report exclusive).
async fn build(ctx: &Ctx, tx: &mut Transaction<'_, Postgres>, name: &str) -> Result<(), Failure> {
    let token = source_token(tx, name).await?;
    let started = timestamp(tx).await?;
    let rows: Value = if name == "returns" {
        Value::Array(returns_rows(ctx, tx).await?)
    } else {
        let sql = format!(
            "SELECT coalesce(jsonb_agg(row),'[]') FROM ({} LIMIT $2) built(row)",
            source(name)?
        );
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(business_timezone())
            .bind(crate::platform::api::settings::report_output_rows().saturating_add(1))
            .fetch_one(&mut **tx)
            .await?
    };
    if rows.as_array().is_some_and(|rows| {
        rows.len() as i64 > crate::platform::api::settings::report_output_rows()
    }) {
        return Err(Failure::TooLarge("Report exceeds its row budget"));
    }
    let generated: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&mut **tx)
            .await?;
    api::write(tx, name, &token, started, generated.max(started), rows).await?;
    Ok(())
}

/// Report worker: builds queued generations as the requester's last authorized request.
pub(crate) fn launch(pool: PgPool) {
    tokio::spawn(async move {
        loop {
            // Each attempt runs in its own task: a failing build must not stop the worker.
            match tokio::spawn({
                let pool = pool.clone();
                async move { run_one(&pool).await }
            })
            .await
            {
                Ok(Ok(true)) => continue,
                Ok(Ok(false)) => {}
                Ok(Err(error)) => tracing::error!(%error, "Report rebuild failed"),
                Err(error) => tracing::error!(%error, "Report rebuild task failed"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
}

async fn run_one(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let Some(claim) = api::claim(pool).await? else {
        return Ok(false);
    };
    // Not a report failure: other readers must not inherit a request its requester may no longer make.
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active AND role IN ('warehouse_crew','admin'))",
    )
    .bind(claim.requested_by)
    .fetch_one(pool)
    .await?;
    if !allowed {
        api::release(pool, &claim).await?;
        return Ok(true);
    }
    let mut tx = pool.begin().await?;
    if !api::owns(&mut tx, &claim).await? {
        return Ok(true);
    }
    let account_sql = format!(
        "SELECT {} FROM app_users WHERE id=$1 AND active",
        auth::ACCOUNT_COLUMNS
    );
    let account = sqlx::query_as(sqlx::AssertSqlSafe(account_sql))
        .bind(claim.requested_by)
        .fetch_optional(&mut *tx)
        .await?
        .and_then(|row| auth::account(row).ok());
    let Some(account) = account else {
        tx.rollback().await?;
        api::release(pool, &claim).await?;
        return Ok(true);
    };
    let ctx = Ctx::new(Actor {
        development: account.id == auth::SEED_OPERATOR,
        account,
        impersonator: None,
    });
    match build(&ctx, &mut tx, &claim.name).await {
        Ok(()) => {
            api::complete(&mut tx, &claim).await?;
            tx.commit().await?;
        }
        Err(error) => {
            tx.rollback().await?;
            tracing::error!(name = %claim.name, ?error, "Report rebuild failed");
            api::failed(pool, &claim, matches!(error, Failure::TooLarge(_))).await?;
        }
    }
    Ok(true)
}

struct Read {
    filters: api::Filters,
    page: i64,
    size: i64,
}

fn parse(query: &HashMap<String, String>, paged: bool) -> Result<Read, Failure> {
    let mut equal = Map::new();
    let (mut from, mut to, mut search) = (None, None, String::new());
    for (key, value) in query {
        if matches!(key.as_str(), "page" | "size" | "generation") {
            continue;
        }
        // Like the Quarkus resource, parameters other than the report filters are ignored.
        if !FILTERS.contains(&key.as_str()) {
            continue;
        }
        if value.trim().is_empty() {
            continue;
        }
        if value.chars().count() > 255 {
            return Err(Failure::Validation(format!(
                "{key}: must be at most 255 characters"
            )));
        }
        match key.as_str() {
            "from" | "to" => {
                let date: i64 = value
                    .parse()
                    .ok()
                    .filter(|date: &i64| date.rem_euclid(86_400_000) == 0)
                    .ok_or_else(|| {
                        Failure::Invalid("Use midnight UTC epoch milliseconds for dates".into())
                    })?;
                if key == "from" {
                    from = Some(date)
                } else {
                    to = Some(date)
                }
            }
            "search" => search = like_pattern(value),
            _ => {
                equal.insert(key.clone(), Value::String(value.clone()));
            }
        }
    }
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(Failure::Invalid(
            "Start date must not follow end date".into(),
        ));
    }
    let number = |key: &str, default: i64| {
        query.get(key).map_or(Ok(default), |value| {
            value
                .parse::<i64>()
                .map_err(|_| Failure::Invalid("Invalid report page bounds".into()))
        })
    };
    let (page, size) = (number("page", 0)?, number("size", 100)?);
    if paged && (!(0..=100_000).contains(&page) || !(1..=200).contains(&size)) {
        return Err(Failure::Invalid("Invalid report page bounds".into()));
    }
    Ok(Read {
        filters: api::Filters {
            equal,
            from,
            to,
            search,
        },
        page,
        size,
    })
}

async fn view(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
    read: &Read,
    stale: bool,
    offset: i64,
    limit: i64,
) -> Result<Value, Failure> {
    let actor = ctx.actor.clone();
    let header = api::header(tx, name).await?;
    let page = match &header {
        Some(_) => {
            api::rows(
                tx,
                name,
                &read.filters,
                ctx.actor_id(),
                actor.account.role == Role::Admin,
                offset,
                limit,
            )
            .await?
        }
        None => api::Page {
            total: 0,
            rows: json!([]),
            monthly_totals: json!([]),
        },
    };
    let job = api::job_status(tx, name).await?;
    Ok(json!({"name":name,"definition":definition(name)?,
        "startedAt":header.as_ref().map(|h| h.started_at),"generatedAt":header.as_ref().map(|h| h.generated_at),
        "stale":stale,"total":page.total,"rows":page.rows,"monthlyTotals":page.monthly_totals,"job":job}))
}

async fn fresh(tx: &mut Transaction<'_, Postgres>, name: &str) -> Result<bool, Failure> {
    let header = api::header(tx, name).await?;
    let now = timestamp(tx).await?;
    let token = source_token(tx, name).await?;
    Ok(header.is_some_and(|h| h.token == token && now - h.generated_at <= FRESH_FOR))
}

/// Reads one page; a missing or outdated generation is rebuilt first.
pub(crate) async fn show(
    ctx: &Ctx,
    pool: &PgPool,
    name: String,
    query: HashMap<String, String>,
) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    definition(&name)?;
    let read = parse(&query, true)?;
    let mut tx = pool.begin().await?;
    let stale = !fresh(&mut tx, &name).await?;
    let mut result = view(
        ctx,
        &mut tx,
        &name,
        &read,
        stale,
        read.page * read.size,
        read.size,
    )
    .await?;
    tx.commit().await?;
    // Queue only after the read transaction ended: a stale read never holds two pooled connections.
    if stale {
        result["job"] = api::enqueue(pool, &name, ctx.actor_id(), false).await?;
    }
    Ok(result)
}

pub(crate) async fn rebuild(ctx: &Ctx, pool: &PgPool, name: String) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    definition(&name)?;
    Ok(api::enqueue(pool, &name, ctx.actor_id(), true).await?)
}

pub(crate) async fn job(ctx: &Ctx, pool: &PgPool, name: String) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    definition(&name)?;
    Ok(api::job_status(&mut *pool.acquire().await?, &name).await?)
}

/// Every matching row of one generation (at most 25,000); the generation must still be current.
pub(crate) async fn export(
    ctx: &Ctx,
    pool: &PgPool,
    name: String,
    query: HashMap<String, String>,
) -> Result<Value, Failure> {
    require_warehouse(ctx)?;
    definition(&name)?;
    let read = parse(&query, false)?;
    let Some(generation) = query
        .get("generation")
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return Err(Failure::Invalid(
            "Export requires a report generation".into(),
        ));
    };
    let mut tx = pool.begin().await?;
    let header = api::header(&mut tx, &name).await?;
    if header.as_ref().map(|h| h.generated_at) != Some(generation) {
        return Err(Failure::Conflict(
            "Report generation changed during export; restart the export",
        ));
    }
    let stale = !fresh(&mut tx, &name).await?;
    let result = view(ctx, &mut tx, &name, &read, stale, 0, MAX_EXPORT + 1).await?;
    if result["total"].as_i64().unwrap_or(0) > MAX_EXPORT {
        return Err(Failure::TooLarge(
            "Report export exceeds 25,000 rows; narrow the filters",
        ));
    }
    tx.commit().await?;
    Ok(result)
}
