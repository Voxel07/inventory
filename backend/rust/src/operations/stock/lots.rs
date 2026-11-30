use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    access::sharing, catalog::items, kernel::Failure, kernel::Page, kernel::like_pattern,
    kernel::timestamp, kernel::validated_text,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PositionQuery {
    #[serde(default)]
    pub(crate) page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    pub(crate) size: u32,
    pub(crate) item_id: Option<Uuid>,
    pub(crate) location_id: Option<Uuid>,
}

pub(crate) async fn check_visible_location(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Option<Uuid>,
) -> Result<(), Failure> {
    if let Some(id) = id {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM storage_locations WHERE id=$1
            AND rust_policy_visible(access_policy_id,$2,false))",
        )
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_one(connection)
        .await?;
        if !present {
            return Err(Failure::NotFound);
        }
    }
    Ok(())
}

pub(crate) async fn positions(
    ctx: &Ctx,
    pool: &PgPool,
    query: PositionQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    check_visible_location(ctx, &mut tx, query.location_id).await?;
    let rows=sqlx::query_scalar("WITH page AS MATERIALIZED (
        SELECT p.*,i.name,i.access_policy_id as policy,i.availability_policy,i.out_of_service,
               l.access_policy_id as location_policy
        FROM inventory_positions p JOIN items i ON i.id=p.item_id JOIN storage_locations l ON l.id=p.location_id
        WHERE ($2::uuid IS NULL OR p.item_id=$2) AND ($3::uuid IS NULL OR p.location_id=$3)
          AND rust_policy_visible(i.access_policy_id,$1,false) AND rust_policy_visible(l.access_policy_id,$1,false)
        ORDER BY lower(i.name),l.full_code,p.lot_id,p.id LIMIT $4 OFFSET $5
    ), allocated AS MATERIALIZED (
        SELECT f.* FROM (SELECT distinct item_id FROM page) v CROSS JOIN LATERAL rust_fefo_positions(v.item_id) f
    ) SELECT jsonb_build_object('id',p.id,'itemId',p.item_id,'itemName',p.name,'locationId',p.location_id,'lotId',p.lot_id,
       'quantityOnHand',p.quantity_on_hand,'quantityReserved',f.reserved,'quantityDamaged',p.quantity_damaged,
       'quantityQuarantined',p.quantity_quarantined,'quantityInTransit',p.quantity_in_transit,
       'availableQuantity',case when p.availability_policy='available' and not p.out_of_service then f.available else 0 end,
       'transferableQuantity',f.available,'lastCountedAt',(p.last_counted_at),'version',p.version,
       '_private',p.policy is not null or p.location_policy is not null)
       FROM page p JOIN allocated f ON f.position_id=p.id JOIN storage_locations l ON l.id=p.location_id
       ORDER BY lower(p.name),l.full_code,p.lot_id,p.id")
       .bind(ctx.actor_id()).bind(query.item_id).bind(query.location_id).bind(limit).bind(offset).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(page.paged(rows))
}

const LOT_VIEW:&str="jsonb_build_object('id',lot.id,'itemId',i.id,'itemName',i.name,'itemSku',i.sku,'itemActive',i.active,
    'lotNumber',lot.lot_number,'expiryDate',(lot.expiry_date),'status',lot.status,
    'createdAt',(lot.created_at),'updatedAt',(lot.updated_at),'stock',stock.positions,
    'empty',stock.positions='[]'::jsonb,'_private',i.access_policy_id is not null or stock.private)";

fn lot_stock(allocation: &str) -> String {
    format!("cross join lateral (
    select coalesce(jsonb_agg(jsonb_build_object('locationId',l.id,'locationName',l.name,'onHand',p.quantity_on_hand,
           'available',f.available,'reserved',f.reserved,'damaged',p.quantity_damaged,'quarantined',p.quantity_quarantined,
           'inTransit',p.quantity_in_transit) order by lower(l.name),l.id),'[]') as positions,
      coalesce(bool_or(l.access_policy_id is not null),false) as private
    from inventory_positions p join storage_locations l on l.id=p.location_id
      join {allocation} f on f.position_id=p.id
    where p.lot_id=lot.id and (p.quantity_on_hand>0 or p.quantity_in_transit>0)
      and rust_policy_visible(l.access_policy_id,$1,false)
) stock")
}

/// Lot listing filters.
pub(crate) struct LotFilter {
    pub(crate) page: Page,
    pub(crate) ids: Vec<Uuid>,
    pub(crate) location: Option<Uuid>,
    pub(crate) search: String,
    pub(crate) status: Option<String>,
}

pub(crate) async fn lots(
    ctx: &Ctx,
    pool: &PgPool,
    filter: LotFilter,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let LotFilter {
        page,
        ids,
        location,
        search,
        status,
    } = filter;
    let invalid = || Failure::Invalid("Invalid lot filter".into());
    if ids.len() > 200 || search.len() > 255 {
        return Err(invalid());
    }
    let (limit, offset) = page.bounds()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    check_visible_location(ctx, &mut tx, location).await?;
    let sql=format!("WITH selected AS MATERIALIZED (
        SELECT lot.* FROM inventory_lots lot JOIN items i ON i.id=lot.item_id
        WHERE rust_policy_visible(i.access_policy_id,$1,false)
          AND (cardinality($2::uuid[])=0 OR i.id=ANY($2))
          AND ($3::uuid IS NULL OR EXISTS(SELECT 1 FROM inventory_positions p WHERE p.lot_id=lot.id
              AND p.location_id=$3 AND (p.quantity_on_hand>0 OR p.quantity_in_transit>0)))
          AND ($4='' OR lot.lot_number ILIKE '%'||$4||'%' OR i.name ILIKE '%'||$4||'%' OR i.sku ILIKE '%'||$4||'%')
          AND ($5::text IS NULL OR lot.status=$5)
        ORDER BY lot.expiry_date NULLS LAST,lower(i.name),lower(lot.lot_number),lot.id LIMIT $6 OFFSET $7
    ), allocated AS MATERIALIZED (
        SELECT f.* FROM (SELECT DISTINCT item_id FROM selected) ids
        CROSS JOIN LATERAL rust_fefo_positions(ids.item_id) f
    ) SELECT {LOT_VIEW} FROM selected lot JOIN items i ON i.id=lot.item_id {stock}
      ORDER BY lot.expiry_date NULLS LAST,lower(i.name),lower(lot.lot_number),lot.id",
      stock=lot_stock("allocated"));
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ids)
        .bind(location)
        .bind(like_pattern(search.trim()))
        .bind(status)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(page.paged(rows))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LotInput {
    lot_number: String,
    expiry_date: Option<crate::operations::kernel::CalendarDate>,
    status: Option<String>,
}

impl LotInput {
    /// Lot numbers are unique per item regardless of case.
    pub(crate) fn number_key(&self) -> String {
        self.lot_number.trim().to_lowercase()
    }

    fn fields(self) -> Result<(String, Option<i64>, String), Failure> {
        let number = validated_text(&self.lot_number, 255, "Lot number")?;
        let expiry = self.expiry_date.map(|date| date.0);
        let status = self.status.unwrap_or_else(|| "available".into());
        if !matches!(
            status.as_str(),
            "available" | "hold" | "recalled" | "expired" | "depleted"
        ) {
            return Err(Failure::Invalid("Invalid lot status".into()));
        }
        Ok((number, expiry, status))
    }
}

/// Opening stock of a new lot-tracked item forms its first lot (`<SKU>-L001`, expiring on the best-before date).
pub(crate) async fn opening_lot(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    sku: &str,
    expiry: Option<i64>,
    now: i64,
) -> Result<Uuid, Failure> {
    let input = LotInput {
        lot_number: format!("{sku}-L001"),
        expiry_date: expiry.map(crate::operations::kernel::CalendarDate),
        status: None,
    };
    // Quarkus records the opening lot with the item, without an `inventory_lot.created` event.
    insert_lot(tx, item, input, now).await.map(|(id, _)| id)
}

pub(crate) async fn create_lot(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    input: LotInput,
    now: i64,
) -> Result<Uuid, Failure> {
    let (id, number) = insert_lot(tx, item, input, now).await?;
    lot_event(
        ctx,
        tx,
        id,
        "inventory_lot.created",
        json!({"itemId": item, "lotNumber": number}),
        now,
    )
    .await?;
    Ok(id)
}

async fn insert_lot(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    input: LotInput,
    now: i64,
) -> Result<(Uuid, String), Failure> {
    let id = Uuid::new_v4();
    let (number, expiry, status) = input.fields()?;
    sqlx::query(
        "INSERT INTO inventory_lots(id,item_id,lot_number,expiry_date,status,created_at,updated_at)
        VALUES($1,$2,$3,$4,$5,$6,$6)",
    )
    .bind(id)
    .bind(item)
    .bind(&number)
    .bind(expiry)
    .bind(&status)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(lot_error)?;
    Ok((id, number))
}

pub(crate) async fn update_lot(
    ctx: &Ctx,
    pool: &PgPool,
    lot: Uuid,
    input: LotInput,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    sharing::lock_changes(&mut tx).await?;
    let (item, previous): (Uuid, String) =
        sqlx::query_as("SELECT item_id,status FROM inventory_lots WHERE id=$1")
            .bind(lot)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?;
    items::lock_item_edit(ctx, &mut tx, item).await?;
    let (number, expiry, status) = input.fields()?;
    let now = timestamp(&mut tx).await?;
    sqlx::query("UPDATE inventory_lots SET lot_number=$2,expiry_date=$3,status=$4,updated_at=$5 WHERE id=$1")
        .bind(lot).bind(&number).bind(expiry).bind(&status).bind(now).execute(&mut *tx).await.map_err(lot_error)?;
    lot_event(
        ctx,
        &mut tx,
        lot,
        "inventory_lot.updated",
        json!({"itemId": item, "lotNumber": number, "status": status, "previousStatus": previous}),
        now,
    )
    .await?;
    let sql = format!(
        "SELECT {LOT_VIEW} FROM inventory_lots lot JOIN items i ON i.id=lot.item_id {stock} WHERE lot.id=$2",
        stock = lot_stock("rust_fefo_positions(i.id)")
    );
    let result = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(lot)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result)
}

fn lot_error(error: sqlx::Error) -> Failure {
    if error
        .as_database_error()
        .is_some_and(|e| e.is_unique_violation())
    {
        Failure::Conflict("This item already has that lot number")
    } else {
        error.into()
    }
}

/// `inventory_lot.created {itemId, lotNumber}` or `inventory_lot.updated {…, status, previousStatus}`.
async fn lot_event(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    kind: &str,
    payload: Value,
    now: i64,
) -> Result<(), sqlx::Error> {
    api::record(
        tx,
        api::Event {
            aggregate_type: "inventory_lot",
            aggregate_id: id,
            event_type: kind,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload,
            occurred_at: now,
        },
    )
    .await
}
