use crate::operations::contracts::{Vendor, VendorInput};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::{Page, Paged};
use crate::operations::{
    kernel::Failure, kernel::like_pattern, kernel::timestamp, kernel::validated_text,
};

const VENDOR_VIEW: &str = "jsonb_build_object('id',id,'name',name,'contactPerson',contact_person,'email',email,
    'phone',phone,'address',address,'website',website,'paymentNotes',payment_notes,'preferredVendor',preferred_vendor,
    'internalNotes',internal_notes,'active',active,'sourceHost',source_host)";

/// One page of vendors for warehouse staff.
pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    search: &str,
    status: Option<&str>,
    page: Page,
) -> Result<Paged, Failure> {
    ctx.actor
        .require(crate::operations::contracts::Role::WarehouseCrew)?;
    let (limit, offset) = page.bounds()?;
    let rows = vendors(pool, search, status, limit, offset).await?;
    Ok(page.paged(rows.into_iter().map(|row| serde_json::json!(row)).collect()))
}

pub(crate) async fn vendors(
    pool: &PgPool,
    search: &str,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Vendor>, Failure> {
    let status = status.filter(|status| !status.trim().is_empty());
    if status.is_some_and(|status| !matches!(status, "active" | "inactive" | "preferred")) {
        return Err(Failure::Invalid("Unknown supplier status".into()));
    }
    let sql = format!(
        "SELECT {VENDOR_VIEW} FROM vendors
         WHERE ($1='' OR concat_ws(' ',name,contact_person,email,phone,source_host) ILIKE '%'||$1||'%')
           AND ($2::text IS NULL OR $2='active' AND active OR $2='inactive' AND NOT active
             OR $2='preferred' AND active AND preferred_vendor)
         ORDER BY active DESC,preferred_vendor DESC,name,id LIMIT $3 OFFSET $4"
    );
    let rows = sqlx::query_scalar::<_, sqlx::types::Json<Vendor>>(sqlx::AssertSqlSafe(sql))
        .bind(like_pattern(search))
        .bind(status)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

pub(crate) async fn save_vendor(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: VendorInput,
) -> Result<Vendor, Failure> {
    ctx.actor
        .require(crate::operations::contracts::Role::WarehouseCrew)?;
    if input.name.trim().is_empty() {
        return Err(Failure::Validation("name: must not be blank".into()));
    }
    let name = validated_text(&input.name, 255, "Vendor name")?;
    let optional = |value: Option<String>, field| {
        value
            .map(|value| {
                if value.chars().count() > 255 {
                    Err(Failure::Validation(format!(
                        "{field}: must be at most 255 characters"
                    )))
                } else {
                    Ok(value)
                }
            })
            .transpose()
    };
    let contact = optional(input.contact_person, "contactPerson")?;
    let email = optional(input.email, "email")?;
    let phone = optional(input.phone, "phone")?;
    let address = optional(input.address, "address")?;
    let website = optional(input.website, "website")?;
    let payment = optional(input.payment_notes, "paymentNotes")?;
    let notes = optional(input.internal_notes, "internalNotes")?;
    let mut transaction = pool.begin().await?;
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM vendors WHERE lower(name)=lower($1) AND ($2::uuid IS NULL OR id<>$2))",
    )
    .bind(&name)
    .bind(id)
    .fetch_one(&mut *transaction)
    .await?;
    if duplicate {
        return Err(Failure::Conflict("Vendor name already exists"));
    }
    let now = timestamp(&mut transaction).await?;
    let target = id.unwrap_or_else(Uuid::new_v4);
    let sql = if id.is_some() {
        format!("UPDATE vendors SET name=$2,contact_person=$3,email=$4,phone=$5,address=$6,website=$7,payment_notes=$8,
           preferred_vendor=$9,internal_notes=$10,active=coalesce($11,active),updated_at=$12
         WHERE id=$1 RETURNING {VENDOR_VIEW}")
    } else {
        format!("INSERT INTO vendors (id,name,contact_person,email,phone,address,website,payment_notes,preferred_vendor,
           internal_notes,active,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,coalesce($11,true),$12,$12) RETURNING {VENDOR_VIEW}")
    };
    let row = sqlx::query_scalar::<_, sqlx::types::Json<Vendor>>(sqlx::AssertSqlSafe(sql))
        .bind(target)
        .bind(name)
        .bind(contact)
        .bind(email)
        .bind(phone)
        .bind(address)
        .bind(website)
        .bind(payment)
        .bind(input.preferred_vendor)
        .bind(notes)
        .bind(input.active)
        .bind(now)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                Failure::Conflict("Vendor name already exists")
            }
            _ => Failure::Database(error),
        })?
        .ok_or(Failure::NotFound)?;
    api::record(
        &mut transaction,
        api::Event {
            aggregate_type: "vendor",
            aggregate_id: target,
            event_type: if id.is_some() {
                "vendor.updated"
            } else {
                "vendor.created"
            },
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"name":row.0.name}),
            occurred_at: now,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(row.0)
}

pub(crate) async fn retire_vendor(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    let now = timestamp(&mut tx).await?;
    let name: String = sqlx::query_scalar(
        "UPDATE vendors SET active=false,updated_at=$2 WHERE id=$1 RETURNING name",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::NotFound)?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "vendor",
            aggregate_id: id,
            event_type: "vendor.retired",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"name":name}),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
