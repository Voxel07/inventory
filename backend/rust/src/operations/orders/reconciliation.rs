//! Order return reconciliation shared by direct commands, full returns and warehouse review.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::fulfilment;
use crate::operations::{
    contracts::{InventoryOrder, OrderLine, Role},
    kernel::{Ctx, Failure, optional_note, runtime_recorded},
    stock::ledger::{self, Movement},
    storage::locations,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Reconciliation {
    pub(super) lines: BTreeMap<Uuid, ReturnLine>,
    pub(super) assets: Option<BTreeMap<Uuid, AssetReturn>>,
    pub(super) idempotency_key: Option<Uuid>,
    pub(super) notes: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReturnLine {
    #[serde(default)]
    pub(super) returned: i32,
    #[serde(default)]
    pub(super) missing: i32,
    #[serde(default)]
    pub(super) damaged: i32,
    #[serde(default)]
    pub(super) written_off: i32,
    pub(super) operating_hours: Option<f64>,
    pub(super) notes: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AssetReturn {
    pub(super) outcome: Outcome,
    pub(super) operating_hours: Option<f64>,
    pub(super) notes: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    ReturnedGood,
    ReturnedDamaged,
    Missing,
    WrittenOff,
    // Known API enum values which cannot be submitted as an asset return outcome.
    Consumed,
    ReturnedLate,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::ReturnedGood => "returned_good",
            Self::ReturnedDamaged => "returned_damaged",
            Self::Missing => "missing",
            Self::WrittenOff => "written_off",
            Self::Consumed => "consumed",
            Self::ReturnedLate => "returned_late",
        }
    }

    fn physical(self) -> bool {
        matches!(
            self,
            Self::ReturnedGood | Self::ReturnedDamaged | Self::ReturnedLate
        )
    }
}

pub(super) fn outstanding(line: &OrderLine) -> i32 {
    line.picked_up - line.received_back - line.consumed - line.damaged - line.written_off
}

#[derive(sqlx::FromRow)]
struct ReturnItem {
    name: String,
    tracking_mode: String,
    consumable: bool,
    tracks_runtime: bool,
    meter: f64,
    destination: Option<Uuid>,
    private: bool,
}

#[derive(sqlx::FromRow)]
struct AssignedAsset {
    id: Uuid,
    item_id: Uuid,
    order_line_id: Uuid,
    reconciled: bool,
    active: bool,
    asset_code: String,
    availability_status: String,
    condition_status: String,
    current_location_id: Option<Uuid>,
    meter: f64,
}

async fn assigned_assets(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
) -> Result<BTreeMap<Uuid, AssignedAsset>, sqlx::Error> {
    let assets = sqlx::query_as::<_, AssignedAsset>(
        "SELECT a.id,a.item_id,x.order_line_id,x.reconciled,a.active,a.asset_code,a.availability_status,
                a.condition_status,a.current_location_id,a.operating_hours::double precision AS meter
         FROM order_line_asset_assignments x JOIN asset_instances a ON a.id=x.asset_instance_id
         WHERE x.order_id=$1 ORDER BY a.id FOR UPDATE OF a",
    )
    .bind(order)
    .fetch_all(&mut **tx)
    .await?;
    Ok(assets.into_iter().map(|asset| (asset.id, asset)).collect())
}

pub(super) async fn full_return(
    tx: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    note: &str,
) -> Result<Reconciliation, Failure> {
    fulfilment::lock_items(tx, order).await?;
    let mut lines = BTreeMap::<Uuid, ReturnLine>::new();
    for line in order.lines.iter().filter(|line| outstanding(line) > 0) {
        let summary = lines.entry(line.item_id).or_default();
        summary.returned += outstanding(line);
        summary.notes = Some(note.to_owned());
    }
    let assets = assigned_assets(tx, order.id)
        .await?
        .into_values()
        .filter(|asset| {
            !asset.reconciled
                && matches!(
                    asset.availability_status.as_str(),
                    "in_custody" | "in_field" | "lost"
                )
        })
        .map(|asset| {
            (
                asset.id,
                AssetReturn {
                    outcome: Outcome::ReturnedGood,
                    operating_hours: None,
                    notes: Some(note.to_owned()),
                },
            )
        })
        .collect();
    Ok(Reconciliation {
        lines,
        assets: Some(assets),
        idempotency_key: None,
        notes: Some(note.to_owned()),
    })
}

struct ReturnCommand<'a> {
    ctx: &'a Ctx,
    order: &'a InventoryOrder,
    movement: fulfilment::OrderMovement,
    handover: Uuid,
    key: Uuid,
    now: i64,
}

pub(super) async fn apply(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    order: &InventoryOrder,
    input: Reconciliation,
    key: Uuid,
    now: i64,
) -> Result<(), Failure> {
    let assets = input.assets.unwrap_or_default();
    if !(1..=2000).contains(&input.lines.len()) || assets.len() > 2000 {
        return Err(Failure::Invalid(
            "Enter a return outcome for 1 to 2000 items and at most 2000 assets".into(),
        ));
    }
    if !matches!(order.status.as_str(), "picked_up" | "partially_returned") {
        return Err(Failure::Conflict(
            "Order must be picked up before returns can be recorded",
        ));
    }
    fulfilment::lock_items(tx, order).await?;
    let assigned = assigned_assets(tx, order.id).await?;
    for id in assets.keys() {
        let asset = assigned.get(id).ok_or_else(|| {
            Failure::Invalid(format!("Asset is not assigned to this order: {id}"))
        })?;
        if !input.lines.contains_key(&asset.item_id) {
            return Err(Failure::Invalid(format!(
                "Asset outcome has no matching item return line: {id}"
            )));
        }
    }
    let notes = return_note(input.notes.as_deref())?;
    let handover =
        fulfilment::record_handover(ctx, tx, order.id, "checkin", key, notes.as_deref(), now)
            .await?;
    let command = ReturnCommand {
        ctx,
        order,
        handover,
        key,
        now,
        movement: fulfilment::OrderMovement::load(ctx, tx, order.id).await?,
    };
    for (id, mut summary) in input.lines {
        let item: ReturnItem = sqlx::query_as(
            "SELECT name,tracking_mode,inventory_role='consumable' AS consumable,tracks_runtime,
                current_operating_hours::double precision AS meter,
                coalesce(return_location_id,storage_location_id) AS destination,access_policy_id IS NOT NULL AS private
             FROM items WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false)",
        )
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::NotFound)?;
        let relevant: Vec<_> = order
            .lines
            .iter()
            .filter(|line| line.item_id == id)
            .collect();
        if !relevant.iter().any(|line| line.picked_up > 0) {
            return Err(Failure::Invalid(
                "Item was not handed over on this order".into(),
            ));
        }
        summary.notes = return_note(summary.notes.as_deref())?;
        validate_summary(ctx, &item, &summary, &relevant)?;
        if item.tracking_mode == "serialized" {
            command
                .serialized(tx, &item, id, &summary, &relevant, &assets, &assigned)
                .await?;
        } else {
            command.bulk(tx, &item, id, &summary, relevant).await?;
        }
    }
    let status = if fulfilment::has_outstanding(tx, order.id).await? {
        "partially_returned"
    } else {
        "returned"
    };
    sqlx::query("UPDATE orders SET status=$2,returned_by=$3,updated_at=$4 WHERE id=$1")
        .bind(order.id)
        .bind(status)
        .bind(ctx.actor_id())
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn return_note(value: Option<&str>) -> Result<Option<String>, Failure> {
    optional_note(value.unwrap_or_default(), 255, "Return notes")
}

fn validate_summary(
    ctx: &Ctx,
    item: &ReturnItem,
    summary: &ReturnLine,
    relevant: &[&OrderLine],
) -> Result<(), Failure> {
    let counts = [
        summary.returned,
        summary.damaged,
        summary.written_off,
        summary.missing,
    ];
    if counts.iter().any(|&count| count < 0) {
        return Err(Failure::Invalid(
            "Return quantities must be non-negative".into(),
        ));
    }
    if item.consumable {
        return Err(Failure::Invalid(format!(
            "{} is a consumable: it was consumed at pickup and is not returned",
            item.name
        )));
    }
    if summary.written_off > 0 {
        require_write_off(ctx, summary.notes.as_deref(), &item.name)?;
    }
    if counts.into_iter().map(i64::from).sum::<i64>()
        > relevant
            .iter()
            .map(|line| i64::from(outstanding(line)))
            .sum()
    {
        return Err(Failure::Invalid(format!(
            "Return quantities exceed outstanding quantity for {}",
            item.name
        )));
    }
    Ok(())
}

fn require_write_off(ctx: &Ctx, notes: Option<&str>, unit: &str) -> Result<(), Failure> {
    ctx.actor.require(Role::Admin)?;
    if notes.is_none() {
        return Err(Failure::Invalid(format!(
            "Write-off reason is required for {unit}"
        )));
    }
    Ok(())
}

struct LineProgress<'a> {
    line: &'a OrderLine,
    outstanding: i32,
    missing: i32,
}

impl ReturnCommand<'_> {
    async fn bulk(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        item: &ReturnItem,
        id: Uuid,
        summary: &ReturnLine,
        lines: Vec<&OrderLine>,
    ) -> Result<(), Failure> {
        let reading = validate_reading(
            item,
            &item.name,
            item.meter,
            summary.operating_hours,
            summary.returned > 0 || summary.damaged > 0,
        )?;
        let mut lines: Vec<_> = lines
            .into_iter()
            .map(|line| LineProgress {
                line,
                outstanding: outstanding(line),
                missing: line.missing,
            })
            .collect();
        let notes = summary.notes.as_deref();
        for (quantity, outcome) in [
            (summary.written_off, Outcome::WrittenOff),
            (summary.returned, Outcome::ReturnedGood),
            (summary.damaged, Outcome::ReturnedDamaged),
        ] {
            let mut remaining = quantity;
            let missing_first = outcome == Outcome::WrittenOff;
            for resolve_missing in [missing_first, !missing_first] {
                for progress in &mut lines {
                    if remaining == 0 {
                        break;
                    }
                    let capacity = if resolve_missing {
                        progress.missing
                    } else {
                        progress.outstanding - progress.missing
                    };
                    let take = remaining.min(capacity);
                    if take <= 0 {
                        continue;
                    }
                    let recorded = if resolve_missing && outcome == Outcome::ReturnedGood {
                        Outcome::ReturnedLate
                    } else {
                        outcome
                    };
                    progress.outstanding -= take;
                    let missing_delta = if resolve_missing { -take } else { 0 };
                    progress.missing += missing_delta;
                    self.line(
                        tx,
                        progress.line,
                        None,
                        recorded,
                        take,
                        missing_delta,
                        notes,
                    )
                    .await?;
                    remaining -= take;
                }
            }
            if remaining > 0 {
                return Err(Failure::Invalid(format!(
                    "Return quantities exceed outstanding quantity for {}",
                    item.name
                )));
            }
        }

        let mut missing_to_record =
            summary.missing - lines.iter().map(|line| line.missing).sum::<i32>();
        if missing_to_record < 0 {
            return Err(Failure::Invalid("Missing quantity is the current unresolved total and cannot be reduced without an outcome".into()));
        }
        for progress in &lines {
            let newly_missing = missing_to_record.min(progress.outstanding - progress.missing);
            if newly_missing > 0 {
                self.line(
                    tx,
                    progress.line,
                    None,
                    Outcome::Missing,
                    newly_missing,
                    newly_missing,
                    notes,
                )
                .await?;
                missing_to_record -= newly_missing;
            }
        }
        if missing_to_record > 0 {
            return Err(Failure::Invalid(format!(
                "Missing quantity exceeds outstanding quantity for {}",
                item.name
            )));
        }
        for (quantity, outcome) in [
            (summary.returned, Outcome::ReturnedGood),
            (summary.damaged, Outcome::ReturnedDamaged),
            (summary.written_off, Outcome::WrittenOff),
        ] {
            if quantity <= 0 {
                continue;
            }
            let before = ledger::available(tx, id).await?;
            let destination = if outcome.physical() {
                item.destination
            } else {
                None
            };
            if let Some(location) = destination {
                lock_destination(self.ctx, tx, location, item.private).await?;
            }
            let allocation = ledger::settle_order_issue(
                tx,
                self.order.id,
                id,
                quantity,
                destination,
                item.tracking_mode == "lot_tracked",
                self.now,
            )
            .await?;
            let damaged_notes = if outcome == Outcome::ReturnedDamaged {
                Some(match notes {
                    Some(notes) => format!("Returned damaged: {notes}")
                        .chars()
                        .take(255)
                        .collect::<String>(),
                    None => "Returned damaged: null".to_owned(),
                })
            } else {
                None
            };
            let mut movement = Movement::new(
                id,
                movement_kind(outcome),
                quantity,
                self.movement.actor,
                self.now,
            );
            movement.source = self.movement.pickup;
            movement.destination = destination;
            movement.custody_write_off = outcome == Outcome::WrittenOff;
            movement.position_quantities = Some(json!(allocation.positions));
            movement.issue_quantities = Some(json!(allocation.issues));
            movement.availability_before = Some(before);
            movement.notes = damaged_notes.as_deref().or(notes);
            self.book(tx, movement).await?;
            if outcome == Outcome::ReturnedDamaged {
                let description = format!(
                    "Damage recorded during the return of {}",
                    self.movement.label
                );
                self.damage(
                    tx,
                    id,
                    None,
                    quantity,
                    notes.unwrap_or(&description),
                    &allocation.positions,
                )
                .await?;
            }
        }
        if let Some(after) = reading {
            record_reading(
                self.ctx,
                tx,
                id,
                None,
                self.order.event_id,
                Some(self.order.id),
                item.meter,
                after,
                None,
                self.now,
            )
            .await?;
        }
        Ok(())
    }

    async fn serialized(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        item: &ReturnItem,
        id: Uuid,
        summary: &ReturnLine,
        lines: &[&OrderLine],
        outcomes: &BTreeMap<Uuid, AssetReturn>,
        assigned: &BTreeMap<Uuid, AssignedAsset>,
    ) -> Result<(), Failure> {
        let mut returned = 0;
        let mut damaged = 0;
        let mut written_off = 0;
        let mut missing = lines.iter().map(|line| line.missing).sum::<i32>();
        for (asset_id, input) in outcomes {
            let asset = &assigned[asset_id];
            if asset.item_id != id {
                continue;
            }
            let was_missing = asset.availability_status == "lost";
            if asset.reconciled {
                return Err(Failure::Conflict(
                    "Asset has already been reconciled on this order",
                ));
            }
            if !asset.active
                || !matches!(
                    asset.availability_status.as_str(),
                    "in_custody" | "in_field" | "returned_pending_check" | "lost"
                )
            {
                return Err(Failure::ConflictText(format!(
                    "Asset {} is not outstanding on this order",
                    asset.asset_code
                )));
            }
            let input_notes = return_note(input.notes.as_deref())?;
            let notes = input_notes.as_deref().or(summary.notes.as_deref());
            let reading = validate_reading(
                item,
                &asset.asset_code,
                asset.meter,
                input.operating_hours,
                input.outcome.physical(),
            )?;
            let (outcome, state, condition) = match input.outcome {
                Outcome::ReturnedGood => {
                    returned += 1;
                    let condition = if asset.condition_status == "lost" {
                        "fair"
                    } else {
                        &asset.condition_status
                    };
                    let state = if matches!(condition, "damaged" | "unsafe") {
                        "damaged"
                    } else {
                        "available"
                    };
                    let outcome = if was_missing {
                        Outcome::ReturnedLate
                    } else {
                        Outcome::ReturnedGood
                    };
                    (outcome, state, condition)
                }
                Outcome::ReturnedDamaged => {
                    damaged += 1;
                    (Outcome::ReturnedDamaged, "damaged", "damaged")
                }
                Outcome::Missing => {
                    if was_missing {
                        return Err(Failure::Invalid(format!(
                            "Asset {} is already missing",
                            asset.asset_code
                        )));
                    }
                    (Outcome::Missing, "lost", "lost")
                }
                Outcome::WrittenOff => {
                    require_write_off(self.ctx, notes, &asset.asset_code)?;
                    written_off += 1;
                    (
                        Outcome::WrittenOff,
                        "written_off",
                        asset.condition_status.as_str(),
                    )
                }
                _ => {
                    return Err(Failure::Invalid(format!(
                        "Unsupported serialized asset return outcome {}",
                        input.outcome.name()
                    )));
                }
            };
            let line = lines
                .iter()
                .copied()
                .find(|line| line.id == asset.order_line_id)
                .ok_or(Failure::Conflict(
                    "Assigned asset does not match an order line",
                ))?;
            let missing_delta = i32::from(outcome == Outcome::Missing) - i32::from(was_missing);
            missing += missing_delta;
            let destination = if outcome.physical() {
                item.destination
            } else {
                None
            };
            if let Some(location) = destination {
                lock_destination(self.ctx, tx, location, item.private).await?;
            }
            let before = ledger::available(tx, id).await?;
            sqlx::query("UPDATE asset_instances SET availability_status=$2,condition_status=$3,
                current_location_id=$4,current_custodian_id=NULL,active=$5,version=version+1,updated_at=$6 WHERE id=$1")
                .bind(asset_id).bind(state).bind(condition).bind(destination).bind(outcome != Outcome::WrittenOff)
                .bind(self.now).execute(&mut **tx).await?;
            if outcome != Outcome::Missing {
                sqlx::query(
                    "UPDATE order_line_asset_assignments SET reconciled=true,updated_at=$3
                    WHERE order_id=$1 AND asset_instance_id=$2",
                )
                .bind(self.order.id)
                .bind(asset_id)
                .bind(self.now)
                .execute(&mut **tx)
                .await?;
            }
            self.line(tx, line, Some(*asset_id), outcome, 1, missing_delta, notes)
                .await?;

            let mut movement =
                Movement::new(id, movement_kind(outcome), 1, self.movement.actor, self.now);
            movement.asset = Some(*asset_id);
            movement.source = asset.current_location_id.or(self.movement.pickup);
            movement.destination = destination;
            movement.custody_write_off = outcome == Outcome::WrittenOff;
            movement.availability_before = Some(before);
            movement.notes = notes;
            self.book(tx, movement).await?;
            if outcome == Outcome::ReturnedDamaged {
                self.damage(
                    tx,
                    id,
                    Some(*asset_id),
                    1,
                    notes.unwrap_or("Damage recorded during order return"),
                    &BTreeMap::new(),
                )
                .await?;
            }
            if let Some(after) = reading {
                record_reading(
                    self.ctx,
                    tx,
                    id,
                    Some(*asset_id),
                    self.order.event_id,
                    Some(self.order.id),
                    asset.meter,
                    after,
                    input_notes.as_deref(),
                    self.now,
                )
                .await?;
            }
        }
        if (returned, damaged, written_off, missing)
            != (
                summary.returned,
                summary.damaged,
                summary.written_off,
                summary.missing,
            )
        {
            return Err(Failure::Invalid(format!(
                "Serialized return quantities must match the submitted per-asset outcomes for {}",
                item.name
            )));
        }
        Ok(())
    }

    async fn line(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        line: &OrderLine,
        asset: Option<Uuid>,
        outcome: Outcome,
        quantity: i32,
        missing_delta: i32,
        notes: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE order_lines SET returned_quantity=returned_quantity+$2,
            damaged_quantity=damaged_quantity+$3,written_off_quantity=written_off_quantity+$4,
            missing_quantity=missing_quantity+$5,updated_at=$6 WHERE id=$1",
        )
        .bind(line.id)
        .bind(
            if matches!(outcome, Outcome::ReturnedGood | Outcome::ReturnedLate) {
                quantity
            } else {
                0
            },
        )
        .bind(if outcome == Outcome::ReturnedDamaged {
            quantity
        } else {
            0
        })
        .bind(if outcome == Outcome::WrittenOff {
            quantity
        } else {
            0
        })
        .bind(missing_delta)
        .bind(self.now)
        .execute(&mut **tx)
        .await?;
        fulfilment::record_reconciliation(
            self.ctx,
            tx,
            self.order.id,
            line,
            asset,
            outcome.name(),
            quantity,
            self.key,
            notes,
            self.now,
        )
        .await?;
        if outcome.physical() {
            fulfilment::handover_line(tx, self.handover, line, asset, quantity, notes, self.now)
                .await?;
        }
        Ok(())
    }

    async fn book(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        movement: Movement<'_>,
    ) -> Result<(), sqlx::Error> {
        let reason = format!("Order return {}", self.movement.label);
        self.movement
            .book(
                tx,
                Movement {
                    order: Some(self.order.id),
                    reason: Some(&reason),
                    ..movement
                },
                self.key,
            )
            .await
    }

    async fn damage(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        item: Uuid,
        asset: Option<Uuid>,
        quantity: i32,
        description: &str,
        positions: &BTreeMap<Uuid, i32>,
    ) -> Result<(), sqlx::Error> {
        for (&position, &held) in positions {
            ledger::hold_damaged(tx, position, held, self.now).await?;
        }
        sqlx::query("INSERT INTO damage_reports(id,item_id,asset_instance_id,order_id,reporter_id,quantity,
            repaired_quantity,written_off_quantity,safety_impact,severity,status,description,position_quantities,created_at,updated_at)
            VALUES($1,$2,$3,$4,$5,$6,0,0,false,'high','reported',$7,$8,$9,$9)")
            .bind(Uuid::new_v4()).bind(item).bind(asset).bind(self.order.id).bind(self.ctx.actor_id()).bind(quantity)
            .bind(description).bind(sqlx::types::Json(positions)).bind(self.now).execute(&mut **tx).await?;
        Ok(())
    }
}

fn movement_kind(outcome: Outcome) -> &'static str {
    if outcome.physical() {
        "checkin"
    } else {
        outcome.name()
    }
}

pub(super) async fn lock_destination(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    location: Uuid,
    private: bool,
) -> Result<(), Failure> {
    locations::lock_for_catalog(ctx, tx, location, private).await?;
    let active: bool = sqlx::query_scalar(
        "WITH RECURSIVE path AS (
            SELECT id,parent_location_id,active FROM storage_locations WHERE id=$1
            UNION SELECT l.id,l.parent_location_id,l.active FROM storage_locations l JOIN path p ON l.id=p.parent_location_id
         ) SELECT bool_and(active) FROM path",
    )
    .bind(location)
    .fetch_one(&mut **tx)
    .await?;
    if !active {
        return Err(Failure::Conflict(
            "Stock location or one of its ancestors is inactive",
        ));
    }
    Ok(())
}

fn validate_reading(
    item: &ReturnItem,
    unit: &str,
    before: f64,
    reading: Option<f64>,
    physical: bool,
) -> Result<Option<f64>, Failure> {
    if let Some(reading) = reading {
        if reading < before {
            return Err(Failure::Invalid(format!(
                "The meter reading for {unit} cannot be lower than {before:.2}"
            )));
        }
        if !reading.is_finite()
            || reading >= 1e10
            || (reading - (reading * 100.0).round() / 100.0).abs() > f64::EPSILON
        {
            return Err(Failure::Invalid(
                "Operating hours exceed the supported precision or range".into(),
            ));
        }
        Ok(Some(reading))
    } else if item.tracks_runtime && physical {
        Err(Failure::Invalid(format!(
            "Record the hours run before returning {unit} to stock"
        )))
    } else {
        Ok(None)
    }
}

pub(super) async fn record_reading(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    asset: Option<Uuid>,
    event: Option<Uuid>,
    order: Option<Uuid>,
    before: f64,
    after: f64,
    notes: Option<&str>,
    now: i64,
) -> Result<(), sqlx::Error> {
    if after == before {
        return Ok(());
    }
    if let Some(asset) = asset {
        sqlx::query("UPDATE asset_instances SET operating_hours=$2::double precision::numeric,updated_at=$3 WHERE id=$1")
            .bind(asset).bind(after).bind(now).execute(&mut **tx).await?;
    } else {
        sqlx::query("UPDATE items SET current_operating_hours=$2::double precision::numeric,updated_at=$3 WHERE id=$1")
            .bind(item).bind(after).bind(now).execute(&mut **tx).await?;
    }
    let hours = ((after * 100.0).round() - (before * 100.0).round()) / 100.0;
    sqlx::query("INSERT INTO runtime_entries (id,item_id,asset_instance_id,event_occurrence_id,order_id,recorded_by_id,
        hours,reading_after,source,recorded_at,notes,created_at,updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7::double precision::numeric,$8::double precision::numeric,'return_check',$9,$10,$9,$9)")
        .bind(Uuid::new_v4()).bind(item).bind(asset).bind(event).bind(order).bind(ctx.actor_id())
        .bind(hours).bind(after).bind(now).bind(notes).execute(&mut **tx).await?;
    runtime_recorded(ctx, tx, item, asset, hours, "return_check", now).await
}
