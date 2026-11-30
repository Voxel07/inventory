//! External equipment: ownership profiles, provider commitments, event availability and loan arrangements.
//! Commitments record a provider's consent for a pool; loans evidence collection and return by completed transfers.

use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    kernel::CalendarDate, kernel::Failure, kernel::like_pattern, kernel::timestamp,
    maintenance::schedules,
};
use crate::platform::api::business_timezone;

async fn today(connection: &mut PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT ((now() AT TIME ZONE $1)::date - DATE '1970-01-01')::bigint * 86400000",
    )
    .bind(business_timezone())
    .fetch_one(connection)
    .await
}

fn blank(value: Option<&str>) -> bool {
    value.is_none_or(|value| value.trim().is_empty())
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
}

fn text(value: Option<&str>, field: &str, max: usize) -> Result<String, Failure> {
    let value = value.unwrap_or_default();
    if value.trim().is_empty() {
        return Err(Failure::Validation(format!("{field}: must not be blank")));
    }
    if value.chars().count() > max {
        return Err(Failure::Validation(format!(
            "{field}: must be at most {max} characters"
        )));
    }
    Ok(value.trim().to_string())
}

/// Physical stock state as the shared catalog stock function reports it.
struct Stock {
    available: i64,
    reserved: i64,
    checked_out: i64,
}

async fn stock(connection: &mut PgConnection, item: Uuid) -> Result<Stock, sqlx::Error> {
    let (available, reserved, checked_out): (i64, i64, i64) =
        sqlx::query_as("SELECT available,reserved,checked_out FROM rust_item_stock($1)")
            .bind(item)
            .fetch_one(connection)
            .await?;
    Ok(Stock {
        available,
        reserved,
        checked_out,
    })
}

struct ItemFacts {
    private: bool,
    ownership: String,
    policy: String,
    serialized: bool,
    consumable: bool,
}

impl ItemFacts {
    /// Privacy is enforced by resource access; account-owned inventory has no commitment gate.
    fn freely_available(&self) -> bool {
        self.private || self.ownership == "organization" && self.policy == "available"
    }
}

async fn facts(connection: &mut PgConnection, item: Uuid) -> Result<ItemFacts, Failure> {
    let (private, ownership, policy, serialized, consumable): (bool, String, String, bool, bool) =
        sqlx::query_as(
            "SELECT access_policy_id IS NOT NULL,ownership_type,availability_policy,tracking_mode='serialized',
               inventory_role='consumable' FROM items WHERE id=$1",
        )
        .bind(item)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(ItemFacts {
        private,
        ownership,
        policy,
        serialized,
        consumable,
    })
}

struct Commitment {
    quantity: i64,
    asset_ids: Vec<String>,
    available_from: i64,
    available_until: i64,
    loan: Option<LoanState>,
}

struct LoanState {
    collected: i64,
    returned: i64,
    collected_assets: Vec<String>,
    returned_assets: Vec<String>,
    provider: Uuid,
}

impl Commitment {
    fn eligible_assets(&self) -> Vec<String> {
        match &self.loan {
            None => self.asset_ids.clone(),
            Some(loan) => loan
                .collected_assets
                .iter()
                .filter(|id| !loan.returned_assets.contains(id))
                .cloned()
                .collect(),
        }
    }

    fn eligible_quantity(&self) -> i64 {
        self.loan
            .as_ref()
            .map_or(self.quantity, |loan| loan.collected - loan.returned)
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

const COMMITMENT_FIELDS: &str =
    "c.quantity,c.asset_ids,c.available_from,c.available_until,l.collected,
    l.returned,l.collected_assets,l.returned_assets,l.provider_location_id";
const COMMITMENT_SOURCE: &str =
    "equipment_commitments c LEFT JOIN loan_arrangements l ON l.commitment_id=c.id";
const COMMITMENT_ORDER: &str = "c.available_from DESC,c.created_at DESC,c.id DESC";

#[derive(sqlx::FromRow)]
struct CommitmentRow {
    quantity: i32,
    asset_ids: Value,
    available_from: i64,
    available_until: i64,
    collected: Option<i32>,
    returned: Option<i32>,
    collected_assets: Option<Value>,
    returned_assets: Option<Value>,
    provider_location_id: Option<Uuid>,
}

impl From<CommitmentRow> for Commitment {
    fn from(row: CommitmentRow) -> Self {
        Self {
            quantity: i64::from(row.quantity),
            asset_ids: strings(&row.asset_ids),
            available_from: row.available_from,
            available_until: row.available_until,
            loan: row.provider_location_id.map(|provider| LoanState {
                collected: i64::from(row.collected.unwrap_or(0)),
                returned: i64::from(row.returned.unwrap_or(0)),
                collected_assets: row
                    .collected_assets
                    .as_ref()
                    .map(strings)
                    .unwrap_or_default(),
                returned_assets: row
                    .returned_assets
                    .as_ref()
                    .map(strings)
                    .unwrap_or_default(),
                provider,
            }),
        }
    }
}

/// The newest uncancelled commitment that covers the event (or today) and is bound to it or to no event.
async fn matching(
    connection: &mut PgConnection,
    item: Uuid,
    event: Option<Uuid>,
) -> Result<Option<Commitment>, Failure> {
    let (from, until) = match event {
        Some(event) => sqlx::query_as::<_, (i64, i64)>(
            "SELECT start_date,end_date FROM event_occurrences WHERE id=$1",
        )
        .bind(event)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Failure::NotFound)?,
        None => {
            let today = today(&mut *connection).await?;
            (today, today)
        }
    };
    let sql = format!(
        "SELECT {COMMITMENT_FIELDS} FROM {COMMITMENT_SOURCE}
         WHERE c.item_id=$1 AND NOT c.cancelled AND (c.event_id IS NULL OR c.event_id=$2)
           AND c.available_from<=$3 AND c.available_until>=$4
         ORDER BY {COMMITMENT_ORDER} LIMIT 1"
    );
    let row: Option<CommitmentRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(item)
        .bind(event)
        .bind(from)
        .bind(until)
        .fetch_optional(connection)
        .await?;
    Ok(row.map(Commitment::from))
}

#[derive(sqlx::FromRow)]
struct ScopedCommitment {
    item_id: Uuid,
    event_id: Option<Uuid>,
    #[sqlx(flatten)]
    facts: CommitmentRow,
}

pub(crate) struct PlanningCommitments(
    std::collections::HashMap<Uuid, Vec<(Option<Uuid>, Commitment)>>,
);

pub(crate) async fn planning_commitments(
    connection: &mut PgConnection,
    events: &[Uuid],
    latest_start: i64,
    earliest_end: i64,
) -> Result<PlanningCommitments, Failure> {
    let sql = format!(
        "SELECT c.item_id,c.event_id,{COMMITMENT_FIELDS} FROM {COMMITMENT_SOURCE}
         JOIN items i ON i.id=c.item_id
         WHERE i.active AND i.access_policy_id IS NULL AND i.availability_policy='commitment_required'
           AND NOT c.cancelled AND (c.event_id IS NULL OR c.event_id=ANY($1))
           AND c.available_from<=$2 AND c.available_until>=$3
         ORDER BY c.item_id,{COMMITMENT_ORDER}"
    );
    let rows: Vec<ScopedCommitment> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(events)
        .bind(latest_start)
        .bind(earliest_end)
        .fetch_all(connection)
        .await?;
    let mut commitments = std::collections::HashMap::<_, Vec<_>>::new();
    for row in rows {
        commitments
            .entry(row.item_id)
            .or_default()
            .push((row.event_id, row.facts.into()));
    }
    Ok(PlanningCommitments(commitments))
}

impl PlanningCommitments {
    fn for_window(
        &self,
        item: Uuid,
        event: Option<Uuid>,
        from: i64,
        until: i64,
    ) -> Option<&Commitment> {
        self.0.get(&item)?.iter().find_map(|(bound, commitment)| {
            ((bound.is_none() || *bound == event)
                && commitment.available_from <= from
                && commitment.available_until >= until)
                .then_some(commitment)
        })
    }
}

fn eligibility_sql() -> String {
    let blocking = schedules::blocking_predicate();
    format!(
        "NOT EXISTS(SELECT 1 FROM member_requests r WHERE r.item_id=i.id AND r.kind='damage'
              AND r.status<>'resolved' AND r.damage_report_id IS NULL)
            AND NOT i.out_of_service AND NOT ({blocking})"
    )
}

/// Item-level eligibility: no open contributor damage report and no blocking maintenance.
async fn eligible(connection: &mut PgConnection, item: Uuid) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "SELECT {} FROM items i LEFT JOIN asset_instances a ON false WHERE i.id=$1",
        eligibility_sql()
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(item)
        .fetch_one(connection)
        .await
}

/// Free and reserved usable assets, optionally limited to agreed identities and excluding a provider's place.
async fn usable_assets(
    connection: &mut PgConnection,
    item: Uuid,
    ids: Option<&[String]>,
    excluded_location: Option<Uuid>,
) -> Result<(i64, i64), sqlx::Error> {
    let blocking = schedules::blocking_predicate();
    let sql = format!(
        "SELECT count(*) FILTER (WHERE a.availability_status='available' AND NOT a.out_of_service),
            count(*) FILTER (WHERE a.availability_status IN ('reserved','staged'))
         FROM asset_instances a JOIN items i ON i.id=a.item_id
         WHERE a.item_id=$1 AND a.active AND a.availability_status NOT IN ('lost','written_off')
           AND a.condition_status NOT IN ('damaged','unsafe','lost') AND NOT ({blocking})
           AND ($2::text[] IS NULL OR a.id::text=ANY($2))
           AND ($3::uuid IS NULL OR a.current_location_id IS DISTINCT FROM $3)"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(item)
        .bind(ids)
        .bind(excluded_location)
        .fetch_one(connection)
        .await
}

/// Units of the item usable for the event (or, without one, today). Event-less catalog totals deliberately
/// exclude event-bound offers. `own` is the reservation the caller already holds.
pub(crate) async fn available(
    connection: &mut PgConnection,
    item: Uuid,
    event: Option<Uuid>,
    own: i64,
) -> Result<i64, Failure> {
    if !eligible(&mut *connection, item).await? {
        return Ok(0);
    }
    let facts = facts(&mut *connection, item).await?;
    let state = stock(&mut *connection, item).await?;
    let commitment = if !facts.freely_available() && facts.policy == "commitment_required" {
        matching(connection, item, event).await?
    } else {
        None
    };
    available_with_facts(connection, item, own, &facts, &state, commitment.as_ref()).await
}

pub(crate) struct PlanningStock {
    pub(crate) on_hand: i64,
    pub(crate) in_transit: i64,
    pub(crate) total_owned: i64,
    state: Stock,
    facts: ItemFacts,
    eligible: bool,
}

impl PlanningStock {
    pub(crate) fn freely_available(&self) -> bool {
        self.facts.freely_available()
    }

    pub(crate) fn physical(&self) -> (i64, i64) {
        (self.state.available, self.state.reserved)
    }

    pub(crate) async fn available(
        &self,
        connection: &mut PgConnection,
        item: Uuid,
        (event, from, until): (Option<Uuid>, i64, i64),
        own: i64,
        commitments: &PlanningCommitments,
    ) -> Result<i64, Failure> {
        if !self.eligible {
            return Ok(0);
        }
        let commitment = commitments.for_window(item, event, from, until);
        available_with_facts(connection, item, own, &self.facts, &self.state, commitment).await
    }
}

/// Stock and eligibility share the planning report's snapshot across all of its event dates.
pub(crate) async fn planning_stock(
    connection: &mut PgConnection,
) -> Result<std::collections::HashMap<Uuid, PlanningStock>, Failure> {
    type Row = (
        Uuid,
        bool,
        String,
        String,
        bool,
        bool,
        bool,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    );
    let sql = format!(
        "SELECT i.id,i.access_policy_id IS NOT NULL,i.ownership_type,i.availability_policy,
                i.tracking_mode='serialized',i.inventory_role='consumable',{},
                s.on_hand,s.in_transit,s.total_owned,s.available,s.reserved,s.checked_out
         FROM items i LEFT JOIN asset_instances a ON false
         CROSS JOIN LATERAL rust_item_stock(i.id) s WHERE i.active",
        eligibility_sql()
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(connection)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                private,
                ownership,
                policy,
                serialized,
                consumable,
                eligible,
                on_hand,
                in_transit,
                total_owned,
                available,
                reserved,
                checked_out,
            )| {
                (
                    id,
                    PlanningStock {
                        on_hand,
                        in_transit,
                        total_owned,
                        eligible,
                        state: Stock {
                            available,
                            reserved,
                            checked_out,
                        },
                        facts: ItemFacts {
                            private,
                            ownership,
                            policy,
                            serialized,
                            consumable,
                        },
                    },
                )
            },
        )
        .collect())
}

async fn available_with_facts(
    connection: &mut PgConnection,
    item: Uuid,
    own: i64,
    facts: &ItemFacts,
    state: &Stock,
    commitment: Option<&Commitment>,
) -> Result<i64, Failure> {
    if facts.freely_available() {
        if !facts.serialized {
            return Ok(state.available + own);
        }
        let (free, reserved) = usable_assets(&mut *connection, item, None, None).await?;
        return Ok(free + own.min(reserved));
    }
    let Some(commitment) = commitment else {
        return Ok(0);
    };
    if facts.serialized {
        let ids = commitment.eligible_assets();
        let provider = commitment.loan.as_ref().map(|loan| loan.provider);
        let (free, reserved) = usable_assets(&mut *connection, item, Some(&ids), provider).await?;
        return Ok(free + own.min(reserved));
    }
    let consumed: i64 = if facts.consumable {
        sqlx::query_scalar(
            "SELECT coalesce(sum(quantity),0)::bigint FROM stock_transactions WHERE item_id=$1 AND type='consumed'
               AND ((to_timestamp(created_at/1000.0) AT TIME ZONE $3)::date - DATE '1970-01-01')::bigint*86400000>=$2",
        )
        .bind(item)
        .bind(commitment.available_from)
        .bind(business_timezone())
        .fetch_one(&mut *connection)
        .await?
    } else {
        0
    };
    let foreign_reserved = (state.reserved - own).max(0);
    let mut physical = state.available + own;
    if let Some(loan) = &commitment.loan {
        let internal: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(greatest(quantity_on_hand-quantity_damaged-quantity_quarantined,0)),0)::bigint
             FROM inventory_positions WHERE item_id=$1 AND location_id<>$2",
        )
        .bind(item)
        .bind(loan.provider)
        .fetch_one(&mut *connection)
        .await?;
        physical = physical.min((internal - foreign_reserved).max(0));
    }
    Ok(physical.min(
        (commitment.eligible_quantity() - state.checked_out - consumed - foreign_reserved).max(0),
    ))
}

/// Release reservations and reconcile custody, transfers and missing units before an agreement changes.
async fn require_idle(connection: &mut PgConnection, item: Uuid) -> Result<(), Failure> {
    let state = stock(&mut *connection, item).await?;
    let (busy, missing, transit): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM asset_instances WHERE item_id=$1 AND active AND availability_status NOT IN
              ('available','damaged','in_repair','in_maintenance','written_off')),
            EXISTS(SELECT 1 FROM order_lines WHERE item_id=$1 AND missing_quantity>0),
            EXISTS(SELECT 1 FROM inventory_positions WHERE item_id=$1 AND quantity_in_transit>0)",
    )
    .bind(item)
    .fetch_one(&mut *connection)
    .await?;
    if state.reserved > 0 || state.checked_out > 0 || busy {
        return Err(Failure::Conflict(
            "Release reservations and reconcile custody/transfers before changing this agreement",
        ));
    }
    if missing || transit {
        return Err(Failure::Conflict(
            "Resolve missing or in-transit equipment first",
        ));
    }
    Ok(())
}

/// The item for an equipment read or (locked) command; private items need the actor's access.
async fn item(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
    lock: bool,
) -> Result<(), Failure> {
    let sql = format!(
        "SELECT id FROM items WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false){}",
        if lock { " FOR UPDATE" } else { "" }
    );
    sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(())
}

async fn require_edit(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<(), Failure> {
    let (private, editable): (bool, bool) = sqlx::query_as(
        "SELECT access_policy_id IS NOT NULL,rust_policy_visible(access_policy_id,$2,true) FROM items WHERE id=$1",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_one(connection)
    .await?;
    if private {
        if !editable {
            return Err(Failure::Forbidden("You cannot edit this item"));
        }
        return Ok(());
    }
    ctx.actor.require(Role::WarehouseCrew)
}

async fn revision(
    connection: &mut PgConnection,
    id: Uuid,
    expected: Option<i64>,
) -> Result<(), Failure> {
    let current: i64 = sqlx::query_scalar("SELECT equipment_revision FROM items WHERE id=$1")
        .bind(id)
        .fetch_one(connection)
        .await?;
    if expected != Some(current) {
        return Err(Failure::Conflict(
            "Equipment agreement changed; reload before saving",
        ));
    }
    Ok(())
}

const COMMITMENT_VIEW: &str = "jsonb_build_object('id',c.id,'eventId',c.event_id,'eventName',e.name,'quantity',c.quantity,
    'assetIds',c.asset_ids,'availableFrom',c.available_from,'availableUntil',c.available_until,
    'pickupDetails',c.pickup_details,'returnDue',c.return_due,'returnDetails',c.return_details,'notes',c.notes,
    'status',CASE WHEN c.cancelled THEN 'cancelled' WHEN c.available_until<$2 THEN 'expired'
      WHEN c.available_from>$2 THEN 'scheduled' ELSE 'active' END,
    'cancellationReason',c.cancellation_reason,'recordedBy',u.name)";

async fn commitment_view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let today = today(&mut *connection).await?;
    let sql = format!(
        "SELECT {COMMITMENT_VIEW} FROM equipment_commitments c LEFT JOIN event_occurrences e ON e.id=c.event_id
         JOIN app_users u ON u.id=c.recorded_by WHERE c.id=$1"
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(today)
        .fetch_one(connection)
        .await?)
}

async fn view(connection: &mut PgConnection, item: Uuid) -> Result<Value, Failure> {
    let today = today(&mut *connection).await?;
    let sql = format!(
        "SELECT jsonb_build_object('itemId',i.id,'ownershipType',i.ownership_type,'ownerName',i.owner_name,
            'keeperName',i.keeper_name,'keeperContact',i.keeper_contact,
            'availabilityPolicy',CASE WHEN i.access_policy_id IS NULL THEN i.availability_policy ELSE 'available' END,
            'revision',i.equipment_revision,
            'commitments',CASE WHEN i.access_policy_id IS NOT NULL THEN '[]'::jsonb ELSE coalesce((
              SELECT jsonb_agg({COMMITMENT_VIEW} ORDER BY c.available_from DESC,c.created_at DESC)
              FROM equipment_commitments c LEFT JOIN event_occurrences e ON e.id=c.event_id
              JOIN app_users u ON u.id=c.recorded_by WHERE c.item_id=i.id),'[]') END)
         FROM items i WHERE i.id=$1"
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(item)
        .bind(today)
        .fetch_one(connection)
        .await?)
}

async fn audit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    action: &str,
    detail: Value,
    now: i64,
) -> Result<(), Failure> {
    sqlx::query(
        "UPDATE items SET equipment_revision=equipment_revision+1,updated_at=$2 WHERE id=$1",
    )
    .bind(item)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    api::record(
        tx,
        api::Event {
            aggregate_type: "item",
            aggregate_id: item,
            event_type: &format!("equipment.{action}"),
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: detail,
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn profile(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    let mut connection = pool.acquire().await?;
    item(ctx, &mut connection, id, false).await?;
    view(&mut connection, id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileInput {
    ownership_type: Option<String>,
    owner_name: Option<String>,
    keeper_name: Option<String>,
    keeper_contact: Option<String>,
    availability_policy: Option<String>,
    revision: Option<i64>,
    reason: Option<String>,
}

pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: ProfileInput,
) -> Result<Value, Failure> {
    let (Some(ownership), Some(policy), Some(expected)) = (
        input.ownership_type.as_deref(),
        input.availability_policy.as_deref(),
        input.revision,
    ) else {
        return Err(Failure::Validation(
            "ownershipType, availabilityPolicy, revision: must not be null".into(),
        ));
    };
    if !matches!(ownership, "organization" | "private_owner" | "external")
        || !matches!(policy, "available" | "commitment_required" | "unavailable")
    {
        return Err(Failure::Validation(
            "ownershipType, availabilityPolicy: invalid value".into(),
        ));
    }
    let reason = text(input.reason.as_deref(), "reason", 255)?;
    let mut tx = pool.begin().await?;
    item(ctx, &mut tx, id, true).await?;
    require_edit(ctx, &mut tx, id).await?;
    revision(&mut tx, id, Some(expected)).await?;
    let now = timestamp(&mut tx).await?;
    let before = view(&mut tx, id).await?;
    let (keeper, contact) = (clean(input.keeper_name), clean(input.keeper_contact));
    let private: bool =
        sqlx::query_scalar("SELECT access_policy_id IS NOT NULL FROM items WHERE id=$1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if private {
        if ownership != "private_owner" || policy != "available" {
            return Err(Failure::Invalid(
                "Privately owned items use public/private sharing, without commitments".into(),
            ));
        }
        sqlx::query("UPDATE items SET keeper_name=$2,keeper_contact=$3 WHERE id=$1")
            .bind(id)
            .bind(keeper)
            .bind(contact)
            .execute(&mut *tx)
            .await?;
    } else {
        let owner = clean(input.owner_name);
        if ownership != "organization" && (owner.is_none() || policy == "available") {
            return Err(Failure::Invalid(
                "Private/external equipment needs an owner and an explicit commitment or unavailable policy"
                    .into(),
            ));
        }
        let (current_ownership, current_owner, current_policy): (String, Option<String>, String) =
            sqlx::query_as(
                "SELECT ownership_type,owner_name,availability_policy FROM items WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if current_ownership != ownership || current_owner != owner || current_policy != policy {
            require_idle(&mut tx, id).await?;
            let today = today(&mut tx).await?;
            let open: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM equipment_commitments WHERE item_id=$1 AND NOT cancelled AND available_until>=$2)",
            )
            .bind(id)
            .bind(today)
            .fetch_one(&mut *tx)
            .await?;
            if open {
                return Err(Failure::Conflict(
                    "Cancel current and future commitments before changing ownership or availability policy",
                ));
            }
        }
        sqlx::query(
            "UPDATE items SET ownership_type=$2,owner_name=$3,keeper_name=$4,keeper_contact=$5,availability_policy=$6
             WHERE id=$1",
        )
        .bind(id)
        .bind(ownership)
        .bind(owner)
        .bind(keeper)
        .bind(contact)
        .bind(policy)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE items SET equipment_revision=equipment_revision+1 WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let after = view(&mut tx, id).await?;
    sqlx::query("UPDATE items SET equipment_revision=equipment_revision-1 WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(
        ctx,
        &mut tx,
        id,
        "profile_changed",
        json!({"reason":reason,"before":before,"after":after}),
        now,
    )
    .await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitmentInput {
    event_id: Option<Uuid>,
    #[serde(default)]
    quantity: i32,
    asset_ids: Option<Vec<Uuid>>,
    available_from: Option<CalendarDate>,
    available_until: Option<CalendarDate>,
    pickup_details: Option<String>,
    return_due: Option<CalendarDate>,
    return_details: Option<String>,
    notes: Option<String>,
    revision: Option<i64>,
}

pub(crate) async fn commit(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: CommitmentInput,
) -> Result<Value, Failure> {
    let (Some(from), Some(until), Some(expected)) =
        (input.available_from, input.available_until, input.revision)
    else {
        return Err(Failure::Validation(
            "availableFrom, availableUntil, revision: must not be null".into(),
        ));
    };
    if input.quantity < 1 {
        return Err(Failure::Validation(
            "quantity: must be greater than or equal to 1".into(),
        ));
    }
    let pickup = text(input.pickup_details.as_deref(), "pickupDetails", 255)?;
    let notes = text(input.notes.as_deref(), "notes", 255)?;
    let (from, until, due) = (from.0, until.0, input.return_due.map(|date| date.0));
    let mut tx = pool.begin().await?;
    item(ctx, &mut tx, id, true).await?;
    require_edit(ctx, &mut tx, id).await?;
    revision(&mut tx, id, Some(expected)).await?;
    let facts = facts(&mut tx, id).await?;
    if facts.private {
        return Err(Failure::Invalid(
            "Privately owned items do not use commitments".into(),
        ));
    }
    if facts.policy != "commitment_required" {
        return Err(Failure::Conflict(
            "Select commitment required before recording an offer",
        ));
    }
    let today = today(&mut tx).await?;
    if until < from || until < today {
        return Err(Failure::Invalid(
            "Commitment needs an ordered, current or future date range".into(),
        ));
    }
    if let Some(event) = input.event_id {
        let (start, end): (i64, i64) =
            sqlx::query_as("SELECT start_date,end_date FROM event_occurrences WHERE id=$1")
                .bind(event)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Failure::NotFound)?;
        if from > start || until < end {
            return Err(Failure::Invalid(
                "Commitment must cover the entire event".into(),
            ));
        }
    }
    if !facts.consumable && (due.is_none() || blank(input.return_details.as_deref()))
        || due.is_some_and(|due| due < until)
    {
        return Err(Failure::Invalid(
            "Returnable equipment needs return instructions and a due date on or after the commitment ends"
                .into(),
        ));
    }
    // One overlapping offer per pool avoids promising the same units to multiple events.
    let end = due.unwrap_or(until);
    let overlap: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM equipment_commitments WHERE item_id=$1 AND NOT cancelled
           AND $2<=coalesce(return_due,available_until) AND $3>=available_from)",
    )
    .bind(id)
    .bind(from)
    .bind(end)
    .fetch_one(&mut *tx)
    .await?;
    if overlap {
        return Err(Failure::Conflict(
            "This stock pool already has an overlapping commitment (including its return window)",
        ));
    }
    require_idle(&mut tx, id).await?;
    if i64::from(input.quantity) > stock(&mut tx, id).await?.available {
        return Err(Failure::Conflict(
            "Commitment exceeds usable physical stock",
        ));
    }
    let assets = input.asset_ids.unwrap_or_default();
    if facts.serialized {
        let distinct: std::collections::BTreeSet<_> = assets.iter().collect();
        if assets.len() != input.quantity as usize || distinct.len() != assets.len() {
            return Err(Failure::Invalid(
                "Select the exact committed assets, once each".into(),
            ));
        }
        let ids: Vec<String> = assets.iter().map(Uuid::to_string).collect();
        let (usable, _) = usable_assets(&mut tx, id, Some(&ids), None).await?;
        if usable != assets.len() as i64 {
            return Err(Failure::Conflict(
                "Committed asset is not available for this item",
            ));
        }
    } else if !assets.is_empty() {
        return Err(Failure::Invalid(
            "Only serialized equipment can select assets".into(),
        ));
    }
    let now = timestamp(&mut tx).await?;
    let commitment = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO equipment_commitments (id,created_at,updated_at,item_id,event_id,quantity,asset_ids,
           available_from,available_until,pickup_details,return_due,return_details,notes,recorded_by)
         VALUES ($1,$2,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(commitment)
    .bind(now)
    .bind(id)
    .bind(input.event_id)
    .bind(input.quantity)
    .bind(json!(assets.iter().map(Uuid::to_string).collect::<Vec<_>>()))
    .bind(from)
    .bind(until)
    .bind(pickup)
    .bind(due)
    .bind(clean(input.return_details))
    .bind(notes)
    .bind(ctx.actor_id())
    .execute(&mut *tx)
    .await?;
    let detail = commitment_view(&mut tx, commitment).await?;
    audit(
        ctx,
        &mut tx,
        id,
        "committed",
        json!({"commitment":detail}),
        now,
    )
    .await?;
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CancelInput {
    revision: Option<i64>,
    reason: Option<String>,
}

pub(crate) async fn cancel(
    ctx: &Ctx,
    pool: &PgPool,
    (id, commitment): (Uuid, Uuid),
    input: CancelInput,
) -> Result<Value, Failure> {
    let Some(expected) = input.revision else {
        return Err(Failure::Validation("revision: must not be null".into()));
    };
    let reason = text(input.reason.as_deref(), "reason", 255)?;
    let mut tx = pool.begin().await?;
    item(ctx, &mut tx, id, true).await?;
    require_edit(ctx, &mut tx, id).await?;
    revision(&mut tx, id, Some(expected)).await?;
    let cancelled: bool = sqlx::query_scalar(
        "SELECT cancelled FROM equipment_commitments WHERE id=$1 AND item_id=$2 FOR UPDATE",
    )
    .bind(commitment)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    if !cancelled {
        require_idle(&mut tx, id).await?;
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM loan_arrangements WHERE commitment_id=$1 AND collected>returned)",
        )
        .bind(commitment)
        .fetch_one(&mut *tx)
        .await?;
        if held {
            return Err(Failure::Conflict(
                "Return collected equipment to the provider before cancellation",
            ));
        }
        let now = timestamp(&mut tx).await?;
        sqlx::query(
            "UPDATE equipment_commitments SET cancelled=true,cancellation_reason=$2,updated_at=$3 WHERE id=$1",
        )
        .bind(commitment)
        .bind(&reason)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        audit(
            ctx,
            &mut tx,
            id,
            "commitment_cancelled",
            json!({"commitmentId":commitment.to_string(),"reason":reason}),
            now,
        )
        .await?;
    }
    let result = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailabilityQuery {
    event_id: Option<Uuid>,
}

/// Restricted (private/external or commitment-gated) items: usable units, eligible assets, pickup today.
pub(crate) async fn availability(
    ctx: &Ctx,
    pool: &PgPool,
    query: AvailabilityQuery,
) -> Result<Value, Failure> {
    let mut connection = pool.acquire().await?;
    if let Some(event) = query.event_id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM event_occurrences WHERE id=$1")
            .bind(event)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or(Failure::NotFound)?;
    }
    let items: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM items WHERE active AND rust_policy_visible(access_policy_id,$1,false)
           AND NOT (access_policy_id IS NOT NULL OR ownership_type='organization' AND availability_policy='available')
         ORDER BY id",
    )
    .bind(ctx.actor_id())
    .fetch_all(&mut *connection)
    .await?;
    let today = today(&mut connection).await?;
    let mut result = Map::new();
    for item in items {
        let commitment = matching(&mut connection, item, query.event_id).await?;
        let pickup = commitment
            .as_ref()
            .is_some_and(|c| c.available_from <= today && today <= c.available_until);
        let assets = commitment
            .as_ref()
            .map(Commitment::eligible_assets)
            .unwrap_or_default();
        let units = available(&mut connection, item, query.event_id, 0).await?;
        result.insert(
            item.to_string(),
            json!({"available":units,"assetIds":assets,"pickupAllowed":pickup}),
        );
    }
    Ok(Value::Object(result))
}

/// Checkout gate for restricted equipment: an open contributor damage report blocks it, and private/external or
/// commitment-gated stock needs a commitment that permits pickup today for the event and covers the quantity.
pub(crate) async fn require_pickup(
    connection: &mut PgConnection,
    item: Uuid,
    event: Option<Uuid>,
    asset: Option<Uuid>,
    quantity: i64,
) -> Result<(), Failure> {
    let damaged: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM member_requests WHERE item_id=$1 AND kind='damage' AND status<>'resolved'
           AND damage_report_id IS NULL)",
    )
    .bind(item)
    .fetch_one(&mut *connection)
    .await?;
    if damaged {
        return Err(Failure::Conflict(
            "Warehouse must review the open contributor damage report before checkout",
        ));
    }
    if facts(&mut *connection, item).await?.freely_available() {
        return Ok(());
    }
    let today = today(&mut *connection).await?;
    let commitment = matching(&mut *connection, item, event).await?;
    let Some(commitment) = commitment.filter(|c| {
        c.eligible_quantity() > 0 && c.available_from <= today && today <= c.available_until
    }) else {
        return Err(Failure::Conflict(
            "No equipment commitment permits pickup today for this event/date range",
        ));
    };
    if let Some(asset) = asset
        && !commitment.eligible_assets().contains(&asset.to_string())
    {
        let code: String = sqlx::query_scalar("SELECT asset_code FROM asset_instances WHERE id=$1")
            .bind(asset)
            .fetch_one(&mut *connection)
            .await?;
        return Err(Failure::ConflictText(format!(
            "Asset {code} is not committed for this event/date range"
        )));
    }
    let units = available(&mut *connection, item, event, 0).await?;
    if quantity > units {
        return Err(Failure::ConflictText(format!(
            "Only {units} units are available for this commitment/event"
        )));
    }
    Ok(())
}

const LOAN_VIEW: &str = "jsonb_build_object('id',l.id,'itemId',i.id,'item',i.name,'commitmentId',c.id,
    'providerLocationId',l.provider_location_id,'kind',l.kind,'provider',l.provider,'contact',l.contact,'terms',l.terms,
    'quantity',c.quantity,'collected',l.collected,'returned',l.returned,
    'assetCodes',coalesce((SELECT jsonb_agg(coalesce(a.asset_code,ids.value) ORDER BY ids.position)
      FROM jsonb_array_elements_text(c.asset_ids) WITH ORDINALITY ids(value,position)
      LEFT JOIN asset_instances a ON a.id::text=ids.value),'[]'),
    'collectionDate',c.available_from,'availableUntil',c.available_until,'returnDue',c.return_due,
    'status',CASE WHEN c.cancelled THEN 'cancelled' WHEN l.returned=c.quantity THEN 'returned'
      WHEN l.returned>0 THEN 'partially_returned' WHEN l.collected=c.quantity THEN 'collected'
      WHEN l.collected>0 THEN 'partially_collected' ELSE 'agreed' END,
    'revision',l.revision,'history',l.history)
    FROM loan_arrangements l JOIN equipment_commitments c ON c.id=l.commitment_id
    JOIN items i ON i.id=c.item_id JOIN storage_locations p ON p.id=l.provider_location_id";

async fn loan_view(connection: &mut PgConnection, id: Uuid) -> Result<Value, Failure> {
    let sql = format!("SELECT {LOAN_VIEW} WHERE l.id=$1");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(connection)
        .await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoanFilters {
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
    filters: LoanFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let status = filters
        .status
        .as_deref()
        .filter(|status| !status.trim().is_empty());
    if status.is_some_and(|status| !matches!(status, "open" | "history" | "collect" | "return")) {
        return Err(Failure::Invalid("Unknown loan task".into()));
    }
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {LOAN_VIEW}
         WHERE rust_policy_visible(i.access_policy_id,$1,false) AND rust_policy_visible(p.access_policy_id,$1,false)
           AND ($2='' OR concat_ws(' ',i.name,i.sku,l.provider,l.contact) ILIKE '%'||$2||'%')
           AND ($3::uuid IS NULL OR l.provider_location_id=$3)
           AND ($4::text IS NULL
             OR $4='open' AND NOT c.cancelled AND l.returned<c.quantity
             OR $4='history' AND (c.cancelled OR l.returned=c.quantity)
             OR $4='collect' AND NOT c.cancelled AND l.collected<c.quantity
             OR $4='return' AND NOT c.cancelled AND l.returned<l.collected)
         ORDER BY c.return_due NULLS LAST,l.created_at DESC,l.id DESC LIMIT $5 OFFSET $6"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(like_pattern(filters.search.trim()))
        .bind(filters.location_id)
        .bind(status)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

async fn history(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    loan: Uuid,
    item: Uuid,
    action: &str,
    notes: &str,
    now: i64,
) -> Result<(), Failure> {
    let actor = ctx.actor.account.name.clone();
    let entry = json!({"action":action,"at":now,"actor":actor,"notes":notes});
    sqlx::query(
        "UPDATE loan_arrangements SET history=history||jsonb_build_array($2::jsonb),updated_at=$3 WHERE id=$1",
    )
    .bind(loan)
    .bind(&entry)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    api::record(
        tx,
        api::Event {
            aggregate_type: "loan_arrangement",
            aggregate_id: loan,
            event_type: &format!("loan.{action}"),
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"itemId":item.to_string(),"entry":entry}),
            occurred_at: now,
        },
    )
    .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoanInput {
    commitment_id: Option<Uuid>,
    provider_location_id: Option<Uuid>,
    kind: Option<String>,
    provider: Option<String>,
    contact: Option<String>,
    terms: Option<String>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: LoanInput) -> Result<Value, Failure> {
    let (Some(commitment), Some(location)) = (input.commitment_id, input.provider_location_id)
    else {
        return Err(Failure::Validation(
            "commitmentId, providerLocationId: must not be null".into(),
        ));
    };
    let kind = text(input.kind.as_deref(), "kind", 255)?;
    let provider = text(input.provider.as_deref(), "provider", 255)?;
    let contact = text(input.contact.as_deref(), "contact", 255)?;
    let terms = text(input.terms.as_deref(), "terms", 2000)?;
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    let item: Uuid = sqlx::query_scalar("SELECT item_id FROM equipment_commitments WHERE id=$1")
        .bind(commitment)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    sqlx::query("SELECT 1 FROM items WHERE id=$1 FOR UPDATE")
        .bind(item)
        .execute(&mut *tx)
        .await?;
    let today = today(&mut tx).await?;
    let usable: bool = sqlx::query_scalar(
        "SELECT NOT c.cancelled AND c.return_due IS NOT NULL AND i.inventory_role<>'consumable'
           AND i.ownership_type<>'organization' AND c.available_until>=$2
         FROM equipment_commitments c JOIN items i ON i.id=c.item_id WHERE c.id=$1",
    )
    .bind(commitment)
    .bind(today)
    .fetch_one(&mut *tx)
    .await?;
    if !usable {
        return Err(Failure::Conflict(
            "Use a current returnable private/external commitment",
        ));
    }
    require_idle(&mut tx, item).await?;
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM loan_arrangements WHERE commitment_id=$1)")
            .bind(commitment)
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(Failure::Conflict("Commitment already has an arrangement"));
    }
    if !matches!(kind.as_str(), "borrow" | "rental") {
        return Err(Failure::Invalid("Choose borrow or rental".into()));
    }
    let active: Option<bool> =
        sqlx::query_scalar("SELECT active FROM storage_locations WHERE id=$1")
            .bind(location)
            .fetch_optional(&mut *tx)
            .await?;
    if active != Some(true) {
        return Err(Failure::Invalid("Active provider location required".into()));
    }
    let now = timestamp(&mut tx).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO loan_arrangements (id,created_at,updated_at,commitment_id,provider_location_id,kind,provider,contact,terms)
         VALUES ($1,$2,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(id)
    .bind(now)
    .bind(commitment)
    .bind(location)
    .bind(&kind)
    .bind(&provider)
    .bind(&contact)
    .bind(&terms)
    .execute(&mut *tx)
    .await?;
    history(ctx, &mut tx, id, item, "agreed", &terms, now).await?;
    sqlx::query("UPDATE items SET equipment_revision=equipment_revision+1 WHERE id=$1")
        .bind(item)
        .execute(&mut *tx)
        .await?;
    let view = loan_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

/// Locks the arrangement and its item; the client's revision must still be current.
async fn locked(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    expected: Option<i64>,
) -> Result<(Uuid, Uuid), Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let (commitment, item): (Uuid, Uuid) = sqlx::query_as(
        "SELECT c.id,c.item_id FROM loan_arrangements l JOIN equipment_commitments c ON c.id=l.commitment_id WHERE l.id=$1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::NotFound)?;
    sqlx::query("SELECT 1 FROM items WHERE id=$1 FOR UPDATE")
        .bind(item)
        .execute(&mut **tx)
        .await?;
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM loan_arrangements WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    if expected != Some(revision) {
        return Err(Failure::Conflict("Arrangement changed; reload"));
    }
    Ok((commitment, item))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Movement {
    transfer_id: Option<Uuid>,
    revision: Option<i64>,
    notes: Option<String>,
}

pub(crate) async fn collect(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Movement,
) -> Result<Value, Failure> {
    movement(ctx, pool, id, input, false, None).await
}

pub(crate) async fn collect_for_import(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Movement,
    command: Uuid,
) -> Result<Value, Failure> {
    movement(ctx, pool, id, input, false, Some(command)).await
}

pub(crate) async fn give_back(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Movement,
) -> Result<Value, Failure> {
    movement(ctx, pool, id, input, true, None).await
}

/// Records a completed transfer from (collection) or back to (return) the agreed provider location.
async fn movement(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Movement,
    returning: bool,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    use crate::operations::kernel::commands;
    let Some(transfer) = input.transfer_id else {
        return Err(Failure::Validation("transferId: must not be null".into()));
    };
    if input.revision.is_none() {
        return Err(Failure::Validation("revision: must not be null".into()));
    }
    let notes = text(input.notes.as_deref(), "notes", 255)?;
    let mut tx = pool.begin().await?;
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
    }
    let (commitment, item) = locked(ctx, &mut tx, id, input.revision).await?;
    let payload = json!([id, transfer]);
    if let Some(key) = command
        && commands::result::<()>(ctx, &mut tx, key, "csv.loan_collection", &payload)
            .await?
            .is_some()
    {
        return loan_view(&mut tx, id).await;
    }
    type LoanRow = (
        Value,
        bool,
        i32,
        i32,
        i32,
        Value,
        Value,
        Value,
        Uuid,
        i64,
        i64,
        i64,
    );
    let (transfers, cancelled, quantity, collected, returned, assets, taken, given, provider, created, from, until): LoanRow =
        sqlx::query_as(
            "SELECT l.transfer_ids,c.cancelled,c.quantity,l.collected,l.returned,c.asset_ids,l.collected_assets,
               l.returned_assets,l.provider_location_id,l.created_at,c.available_from,c.available_until
             FROM loan_arrangements l JOIN equipment_commitments c ON c.id=l.commitment_id WHERE l.id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let transfer_text = transfer.to_string();
    if strings(&transfers).contains(&transfer_text) {
        return Err(Failure::Conflict("Transfer already recorded"));
    }
    if cancelled {
        return Err(Failure::Conflict("Arrangement is cancelled"));
    }
    let row: Option<(String, i64, Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT status,created_at,source_location_id,destination_location_id,transfer_number
         FROM inventory_transfers WHERE id=$1",
    )
    .bind(transfer)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, transfer_created, source, destination, number)) = row else {
        return Err(Failure::Conflict(
            "Use a completed transfer created for this arrangement",
        ));
    };
    if status != "received" || transfer_created < created {
        return Err(Failure::Conflict(
            "Use a completed transfer created for this arrangement",
        ));
    }
    if (if returning { destination } else { source }) != provider {
        return Err(Failure::Conflict(
            "Transfer must use the agreed provider location",
        ));
    }
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM loan_arrangements WHERE transfer_ids ? $1)",
    )
    .bind(&transfer_text)
    .fetch_one(&mut *tx)
    .await?;
    if shared {
        return Err(Failure::Conflict(
            "Transfer already belongs to an arrangement",
        ));
    }
    let lines: Vec<(Uuid, i32, i32, i32, Option<Uuid>)> = sqlx::query_as(
        "SELECT item_id,requested_quantity,received_quantity,discrepancy_quantity,asset_instance_id
         FROM inventory_transfer_lines WHERE transfer_id=$1",
    )
    .bind(transfer)
    .fetch_all(&mut *tx)
    .await?;
    if lines.is_empty()
        || lines
            .iter()
            .any(|(line_item, requested, received, discrepancy, _)| {
                *line_item != item || *discrepancy > 0 || received != requested
            })
    {
        return Err(Failure::Conflict(
            "Transfer must contain only this item, fully received without discrepancies",
        ));
    }
    let moved: i32 = lines.iter().map(|line| line.2).sum();
    let limit = if returning {
        collected - returned
    } else {
        quantity - collected
    };
    if moved < 1 || moved > limit {
        return Err(Failure::Conflict(
            "Transfer exceeds remaining agreement quantity",
        ));
    }
    let today = today(&mut tx).await?;
    if !returning && (today < from || today > until) {
        return Err(Failure::Conflict("Collection is outside the agreed dates"));
    }
    if returning {
        require_idle(&mut tx, item).await?;
    }
    let ids: Vec<String> = lines
        .iter()
        .filter_map(|line| line.4.map(|asset| asset.to_string()))
        .collect();
    let (agreed, taken, given) = (strings(&assets), strings(&taken), strings(&given));
    if ids.iter().any(|asset| {
        !agreed.contains(asset)
            || if returning {
                !taken.contains(asset) || given.contains(asset)
            } else {
                taken.contains(asset)
            }
    }) {
        return Err(Failure::Conflict(
            "Transfer assets do not match outstanding agreement identities",
        ));
    }
    let now = timestamp(&mut tx).await?;
    let sql = if returning {
        "UPDATE loan_arrangements SET returned=returned+$2,returned_assets=returned_assets||$3,
           transfer_ids=transfer_ids||jsonb_build_array($4::text),revision=revision+1,updated_at=$5 WHERE id=$1"
    } else {
        "UPDATE loan_arrangements SET collected=collected+$2,collected_assets=collected_assets||$3,
           transfer_ids=transfer_ids||jsonb_build_array($4::text),revision=revision+1,updated_at=$5 WHERE id=$1"
    };
    sqlx::query(sql)
        .bind(id)
        .bind(moved)
        .bind(json!(ids))
        .bind(&transfer_text)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE items SET equipment_revision=equipment_revision+1 WHERE id=$1")
        .bind(item)
        .execute(&mut *tx)
        .await?;
    let _ = commitment;
    history(
        ctx,
        &mut tx,
        id,
        item,
        if returning { "returned" } else { "collected" },
        &format!("{moved} · {number} · {notes}"),
        now,
    )
    .await?;
    let view = loan_view(&mut tx, id).await?;
    if let Some(key) = command {
        commands::record(ctx, &mut tx, key, "csv.loan_collection", payload, &(), now).await?;
    }
    tx.commit().await?;
    Ok(view)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Extension {
    available_until: Option<CalendarDate>,
    return_due: Option<CalendarDate>,
    revision: Option<i64>,
    reason: Option<String>,
}

fn iso(date: i64) -> String {
    chrono::DateTime::from_timestamp_millis(date)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub(crate) async fn extend(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Extension,
) -> Result<Value, Failure> {
    let (Some(until), Some(due), Some(_)) =
        (input.available_until, input.return_due, input.revision)
    else {
        return Err(Failure::Validation(
            "availableUntil, returnDue, revision: must not be null".into(),
        ));
    };
    let reason = text(input.reason.as_deref(), "reason", 255)?;
    let (until, due) = (until.0, due.0);
    let mut tx = pool.begin().await?;
    let (commitment, item) = locked(ctx, &mut tx, id, input.revision).await?;
    let (cancelled, quantity, returned, current_until, current_due, from): (bool, i32, i32, i64, Option<i64>, i64) =
        sqlx::query_as(
            "SELECT c.cancelled,c.quantity,l.returned,c.available_until,c.return_due,c.available_from
             FROM loan_arrangements l JOIN equipment_commitments c ON c.id=l.commitment_id WHERE l.id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let today = today(&mut tx).await?;
    if cancelled
        || returned == quantity
        || until < current_until
        || current_due.is_some_and(|current| due < current)
        || due < until
        || until < today
    {
        return Err(Failure::Conflict(
            "Extension must keep or lengthen both dates on an open arrangement",
        ));
    }
    let overlap: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM equipment_commitments WHERE item_id=$1 AND id<>$2 AND NOT cancelled
           AND available_from<=$3 AND coalesce(return_due,available_until)>=$4)",
    )
    .bind(item)
    .bind(commitment)
    .bind(due)
    .bind(from)
    .fetch_one(&mut *tx)
    .await?;
    if overlap {
        return Err(Failure::Conflict("Extension overlaps another commitment"));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE equipment_commitments SET available_until=$2,return_due=$3,updated_at=$4 WHERE id=$1",
    )
    .bind(commitment)
    .bind(until)
    .bind(due)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE loan_arrangements SET revision=revision+1 WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE items SET equipment_revision=equipment_revision+1 WHERE id=$1")
        .bind(item)
        .execute(&mut *tx)
        .await?;
    let before = format!(
        "{} / {}",
        iso(current_until),
        current_due.map(iso).unwrap_or_else(|| "null".into())
    );
    history(
        ctx,
        &mut tx,
        id,
        item,
        "extended",
        &format!("{before} → {} / {} · {reason}", iso(until), iso(due)),
        now,
    )
    .await?;
    let view = loan_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}
