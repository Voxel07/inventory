//! Staged uploads, authorized downloads and vendor documents.

use crate::operations::contracts::Role;
use futures_util::{TryStreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::blobs::api as blobs;
use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::timestamp};

pub(crate) fn max_upload_bytes() -> usize {
    std::env::var("MEDIA_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10_485_760)
}

fn max_staged_per_user() -> i64 {
    std::env::var("MEDIA_MAX_STAGED_PER_USER")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(50)
}

/// An uploaded file.
pub(crate) struct Part {
    pub(crate) filename: Option<String>,
    pub(crate) content: Vec<u8>,
}

/// Stages an uploaded file and returns its key.
pub(crate) async fn upload(ctx: &Ctx, pool: &PgPool, part: Part) -> Result<Value, Failure> {
    if part.content.len() > max_upload_bytes() {
        return Err(Failure::TooLarge("The file is too large"));
    }
    let Some(content_type) = blobs::sniff(&part.content) else {
        return Err(Failure::UnsupportedMediaType(
            "Only WebP, PNG and JPEG images and PDF documents can be uploaded",
        ));
    };
    let staged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_media_objects WHERE uploader_id=$1 AND resource_type IS NULL",
    )
    .bind(ctx.actor_id())
    .fetch_one(pool)
    .await?;
    if staged >= max_staged_per_user() {
        return Err(Failure::TooMany(
            "Too many pending uploads; attach or delete existing uploads first",
        ));
    }
    let year: i32 = sqlx::query_scalar("SELECT extract(year FROM now() AT TIME ZONE 'UTC')::int")
        .fetch_one(pool)
        .await?;
    let key = blobs::allocate_key(
        &blobs::file_name(part.filename.as_deref(), content_type),
        year,
    );
    blobs::put(&key, &part.content)
        .await
        .map_err(|_| Failure::Unavailable("Media storage is unavailable"))?;
    let registered = sqlx::query(
        "INSERT INTO inventory_media_objects (id,created_at,updated_at,object_key,uploader_id)
         VALUES ($1,(extract(epoch FROM now())*1000)::bigint,(extract(epoch FROM now())*1000)::bigint,$2,$3)",
    )
    .bind(Uuid::new_v4())
    .bind(&key)
    .bind(ctx.actor_id())
    .execute(pool)
    .await;
    if let Err(error) = registered {
        forget(&key).await;
        return Err(error.into());
    }
    Ok(json!({"key":key,"url":null}))
}

struct MediaObject {
    id: Uuid,
    uploader: Uuid,
    resource_type: Option<String>,
    resource_id: Option<Uuid>,
    purging: bool,
}

async fn object(
    connection: &mut sqlx::PgConnection,
    key: &str,
    lock: bool,
) -> Result<MediaObject, Failure> {
    if !blobs::valid_key(key) {
        return Err(Failure::Invalid("Invalid media key".into()));
    }
    let sql = format!(
        "SELECT id,uploader_id,resource_type,resource_id,purge_lease IS NOT NULL FROM inventory_media_objects
         WHERE object_key=$1{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row: (Uuid, Uuid, Option<String>, Option<Uuid>, bool) =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(key)
            .fetch_optional(connection)
            .await?
            .ok_or(Failure::NotFound)?;
    Ok(MediaObject {
        id: row.0,
        uploader: row.1,
        resource_type: row.2,
        resource_id: row.3,
        purging: row.4,
    })
}

fn require_staged(ctx: &Ctx, object: &MediaObject) -> Result<(), Failure> {
    if object.resource_type.is_some() || object.purging || object.uploader != ctx.actor_id() {
        return Err(Failure::NotFound);
    }
    Ok(())
}

async fn require_read(ctx: &Ctx, pool: &PgPool, key: &str) -> Result<(), Failure> {
    let mut connection = pool.acquire().await?;
    let value = object(&mut connection, key, false).await?;
    let (Some(kind), Some(id)) = (value.resource_type.as_deref(), value.resource_id) else {
        return require_staged(ctx, &value);
    };
    let me = ctx.actor_id();
    let visible: Option<bool> = match kind {
        "items" => {
            sqlx::query_scalar("SELECT rust_policy_visible(access_policy_id,$2,false) FROM items WHERE id=$1")
                .bind(id)
                .bind(me)
                .fetch_optional(&mut *connection)
                .await?
        }
        "locations" => {
            sqlx::query_scalar(
                "SELECT rust_policy_visible(access_policy_id,$2,false) FROM storage_locations WHERE id=$1",
            )
            .bind(id)
            .bind(me)
            .fetch_optional(&mut *connection)
            .await?
        }
        "returns" => {
            sqlx::query_scalar(
                "SELECT rust_policy_visible(i.access_policy_id,$2,false) FROM return_submissions r
                 JOIN items i ON i.id=r.item_id WHERE r.id=$1",
            )
            .bind(id)
            .bind(me)
            .fetch_optional(&mut *connection)
            .await?
        }
        "maintenance" => {
            sqlx::query_scalar(
                "SELECT rust_policy_visible(i.access_policy_id,$2,false) FROM maintenance_records r
                 JOIN items i ON i.id=r.item_id WHERE r.id=$1",
            )
            .bind(id)
            .bind(me)
            .fetch_optional(&mut *connection)
            .await?
        }
        "assemblies" => {
            sqlx::query_scalar(
                "SELECT a.active AND rust_policy_visible(a.access_policy_id,$2,false) AND NOT EXISTS(
                   SELECT 1 FROM assembly_items c JOIN items i ON i.id=c.item_id WHERE c.assembly_id=a.id
                   AND (NOT i.active OR NOT rust_policy_visible(i.access_policy_id,$2,false)))
                 FROM assemblies a WHERE a.id=$1",
            )
            .bind(id)
            .bind(me)
            .fetch_optional(&mut *connection)
            .await?
        }
        "handovers" => {
            let admin = ctx.actor.account.role == Role::Admin;
            sqlx::query_scalar(
                "SELECT inventory_resource_visible('order',h.order_id,$2,$3,true) FROM custody_handovers h WHERE h.id=$1",
            )
            .bind(id)
            .bind(me)
            .bind(admin)
            .fetch_optional(&mut *connection)
            .await?
        }
        "vendor-documents" => Some(ctx.actor.account.role >= Role::WarehouseCrew),
        _ => None,
    };
    if visible != Some(true) {
        return Err(Failure::NotFound);
    }
    Ok(())
}

/// A stored media object the caller may read.
pub(crate) struct MediaFile {
    pub(crate) content: Vec<u8>,
    pub(crate) content_type: &'static str,
    /// Images are shown inline; other files are downloaded.
    pub(crate) inline: bool,
}

pub(crate) async fn download(ctx: &Ctx, pool: &PgPool, key: String) -> Result<MediaFile, Failure> {
    require_read(ctx, pool, &key).await?;
    let content = blobs::read(&key).await.map_err(|_| Failure::NotFound)?;
    let content_type = blobs::content_type_of(&key);
    Ok(MediaFile {
        content,
        content_type,
        inline: blobs::is_image(content_type),
    })
}

pub(crate) async fn delete_staged(ctx: &Ctx, pool: &PgPool, key: String) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    let value = object(&mut tx, &key, true).await?;
    require_staged(ctx, &value)?;
    if !blobs::is_staged_key(&key) {
        return Err(Failure::Invalid(
            "Only staged uploads can be deleted".into(),
        ));
    }
    discard(&mut tx, &key).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) struct Attachment {
    key: String,
    staged: Option<(Uuid, String)>,
}

/// Copies a staged upload with a durable cleanup intent and no resource transaction.
pub(crate) async fn prepare_attachment(
    ctx: &Ctx,
    pool: &PgPool,
    key: &str,
    directory: &str,
) -> Result<Attachment, Failure> {
    let staged = if blobs::is_staged_key(key) {
        let original = {
            let mut connection = pool.acquire().await?;
            object(&mut connection, key, false).await?
        };
        require_staged(ctx, &original)?;
        let extension = key.rfind('.').map_or(".bin", |dot| &key[dot..]);
        let destination = format!("{directory}/{}{extension}", Uuid::new_v4());
        reserve_attachment(pool, &destination).await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            blobs::copy(key, &destination),
        )
        .await
        .map_err(|_| Failure::Unavailable("Media storage is unavailable"))?
        .map_err(|_| Failure::Unavailable("Media storage is unavailable"))?;
        Some((original.id, destination))
    } else {
        None
    };
    Ok(Attachment {
        key: key.to_owned(),
        staged,
    })
}

async fn reserve_attachment(pool: &PgPool, destination: &str) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO media_cleanup_jobs (object_key,available_at)
         VALUES ($1,(extract(epoch FROM clock_timestamp())*1000)::bigint+300000)",
    )
    .bind(destination)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finish_attachment(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    original: Uuid,
    destination: &str,
    directory: &str,
    record: Uuid,
) -> Result<(), Failure> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM app_users WHERE id=$1 AND active AND access_revision=$2 FOR SHARE",
    )
    .bind(ctx.actor_id())
    .bind(ctx.actor.account.access_revision)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::Forbidden("Your inventory access changed"))?;
    let value = object(tx, key, true).await?;
    require_staged(ctx, &value)?;
    if value.id != original {
        return Err(Failure::NotFound);
    }
    let reserved = sqlx::query(
        "DELETE FROM media_cleanup_jobs WHERE object_key=$1 AND lease IS NULL
           AND available_at>(extract(epoch FROM clock_timestamp())*1000)::bigint",
    )
    .bind(destination)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1;
    if !reserved {
        return Err(Failure::Unavailable(
            "Media attachment expired before it could be saved",
        ));
    }
    bind_attachment(tx, key, destination, directory, record).await?;
    sqlx::query(
        "INSERT INTO media_cleanup_jobs (object_key,available_at)
         VALUES ($1,(extract(epoch FROM clock_timestamp())*1000)::bigint+60000)
         ON CONFLICT (object_key) DO NOTHING",
    )
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn bind_attachment(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    destination: &str,
    resource_type: &str,
    resource_id: Uuid,
) -> Result<(), Failure> {
    sqlx::query(
        "UPDATE inventory_media_objects SET object_key=$2,resource_type=$3,resource_id=$4,
           updated_at=(extract(epoch FROM now())*1000)::bigint WHERE object_key=$1",
    )
    .bind(key)
    .bind(destination)
    .bind(resource_type)
    .bind(resource_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Binds a prepared upload or verifies that an existing attachment belongs to this record.
pub(crate) async fn attach_to_record(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    attachment: &Attachment,
    directory: &str,
    record: Uuid,
) -> Result<String, Failure> {
    if let Some((original, destination)) = &attachment.staged {
        finish_attachment(
            ctx,
            tx,
            &attachment.key,
            *original,
            destination,
            directory,
            record,
        )
        .await?;
        return Ok(destination.clone());
    }
    let value = object(tx, &attachment.key, false).await?;
    if value.resource_type.as_deref() != Some(directory) || value.resource_id != Some(record) {
        return Err(Failure::Invalid(
            "Media belongs to a different resource".into(),
        ));
    }
    Ok(attachment.key.clone())
}

/// Forgets a superseded attachment; the cleanup job deletes its object after this transaction commits.
pub(crate) async fn discard(tx: &mut Transaction<'_, Postgres>, key: &str) -> Result<(), Failure> {
    sqlx::query("DELETE FROM inventory_media_objects WHERE object_key=$1")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO media_cleanup_jobs (object_key,available_at) VALUES ($1,(extract(epoch FROM now())*1000)::bigint)
         ON CONFLICT (object_key) DO NOTHING",
    )
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Removes staged copies of attached uploads (`media` worker job).
pub(crate) async fn cleanup(pool: &PgPool) -> Result<(), Failure> {
    let claims: Vec<(String, Uuid)> = sqlx::query_as(
        "WITH ready AS (
           SELECT j.object_key FROM media_cleanup_jobs j
           WHERE j.available_at<=(extract(epoch FROM now())*1000)::bigint
             AND coalesce(j.lease_until,0)<=(extract(epoch FROM now())*1000)::bigint
             AND NOT EXISTS (SELECT 1 FROM inventory_media_objects m WHERE m.object_key=j.object_key)
           ORDER BY j.available_at,j.object_key LIMIT 500 FOR UPDATE SKIP LOCKED
         )
         UPDATE media_cleanup_jobs j SET lease=gen_random_uuid(),lease_until=(extract(epoch FROM now())*1000)::bigint+300000
         FROM ready WHERE j.object_key=ready.object_key RETURNING j.object_key,j.lease",
    )
    .fetch_all(pool)
    .await?;
    stream::iter(claims.into_iter().map(Ok::<_, Failure>))
        .try_for_each_concurrent(16, |(key, lease)| async move {
            if delete_blob(&key).await {
                sqlx::query("DELETE FROM media_cleanup_jobs WHERE object_key=$1 AND lease=$2")
                    .bind(key)
                    .bind(lease)
                    .execute(pool)
                    .await?;
            }
            Ok(())
        })
        .await?;
    Ok(())
}

const DOCUMENT_VIEW: &str = "jsonb_build_object('id',id,'vendorId',vendor_id,'purchaseOrderId',purchase_order_id,
    'goodsReceiptId',goods_receipt_id,'documentType',document_type,'originalFilename',original_filename,
    'mimeType',mime_type,'objectStorageKey',object_storage_key,'fileSize',file_size,'checksum',checksum,
    'documentDate',document_date,'referenceNumber',reference_number,'totalAmountCents',total_amount_cents,
    'currency',currency,'uploadedById',uploaded_by,'uploadedAt',uploaded_at,'retentionUntil',retention_until,
    'notes',notes)";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DocumentFilters {
    vendor_id: Option<Uuid>,
    purchase_order_id: Option<Uuid>,
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
}

pub(crate) async fn documents(
    ctx: &Ctx,
    pool: &PgPool,
    filters: DocumentFilters,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let page = crate::operations::kernel::Page::new(filters.page, filters.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {DOCUMENT_VIEW} FROM vendor_documents WHERE ($1::uuid IS NULL OR vendor_id=$1)
           AND ($2::uuid IS NULL OR purchase_order_id=$2) ORDER BY uploaded_at DESC,id DESC LIMIT $3 OFFSET $4"
    );
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(filters.vendor_id)
        .bind(filters.purchase_order_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DocumentInput {
    vendor_id: Option<Uuid>,
    purchase_order_id: Option<Uuid>,
    goods_receipt_id: Option<Uuid>,
    document_type: Option<String>,
    original_filename: Option<String>,
    staged_object_key: Option<String>,
    document_date: Option<crate::operations::kernel::CalendarDate>,
    reference_number: Option<String>,
    total_amount_cents: Option<i64>,
    currency: Option<String>,
    retention_until: Option<crate::operations::kernel::CalendarDate>,
    notes: Option<String>,
}

async fn validate_document_target(
    connection: &mut sqlx::PgConnection,
    vendor: Uuid,
    input: &DocumentInput,
) -> Result<(), Failure> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM vendors WHERE id=$1")
        .bind(vendor)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Failure::NotFound)?;
    if let Some(order) = input.purchase_order_id {
        let owner: Uuid = sqlx::query_scalar("SELECT vendor_id FROM purchase_orders WHERE id=$1")
            .bind(order)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or(Failure::NotFound)?;
        if owner != vendor {
            return Err(Failure::Invalid(
                "Purchase order does not belong to vendor".into(),
            ));
        }
    }
    if let Some(receipt) = input.goods_receipt_id {
        let (order, owner): (Uuid, Uuid) = sqlx::query_as(
            "SELECT p.id,p.vendor_id FROM goods_receipts r JOIN purchase_orders p ON p.id=r.purchase_order_id WHERE r.id=$1",
        )
        .bind(receipt)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Failure::NotFound)?;
        if owner != vendor {
            return Err(Failure::Invalid(
                "Goods receipt does not belong to vendor".into(),
            ));
        }
        if input.purchase_order_id.is_some_and(|po| po != order) {
            return Err(Failure::Invalid(
                "Goods receipt does not belong to purchase order".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn attach_document(
    ctx: &Ctx,
    pool: &PgPool,
    input: DocumentInput,
) -> Result<Value, Failure> {
    let (Some(vendor), Some(kind)) = (input.vendor_id, input.document_type.as_deref()) else {
        return Err(Failure::Validation(
            "vendorId, documentType: must not be null".into(),
        ));
    };
    if !matches!(
        kind,
        "invoice" | "delivery_note" | "quote" | "warranty" | "certificate" | "other"
    ) {
        return Err(Failure::Validation("documentType: invalid value".into()));
    }
    let filename = input
        .original_filename
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.chars().count() <= 255)
        .ok_or_else(|| Failure::Validation("originalFilename: must not be blank".into()))?
        .to_string();
    let staged = input
        .staged_object_key
        .clone()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| Failure::Validation("stagedObjectKey: must not be blank".into()))?;
    if input.total_amount_cents.is_some_and(|cents| cents < 0) {
        return Err(Failure::Validation(
            "totalAmountCents: must be greater than or equal to 0".into(),
        ));
    }
    let currency = input
        .currency
        .as_deref()
        .map(str::trim)
        .filter(|currency| !currency.is_empty());
    if currency.is_some_and(|currency| {
        currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic())
    }) {
        return Err(Failure::Validation(
            "currency: must match \"[A-Za-z]{3}|\"".into(),
        ));
    }
    ctx.actor.require(Role::WarehouseCrew)?;
    let original = {
        let mut connection = pool.acquire().await?;
        validate_document_target(&mut connection, vendor, &input).await?;
        object(&mut connection, &staged, false).await?
    };
    require_staged(ctx, &original)?;
    if !blobs::is_staged_key(&staged) {
        return Err(Failure::Invalid(
            "Only staged uploads can be attached as vendor documents".into(),
        ));
    }
    let id = Uuid::new_v4();
    let destination = format!(
        "vendor-documents/{id}/{}",
        blobs::safe_filename(Some(&filename))
    );
    reserve_attachment(pool, &destination).await?;
    let (size, checksum) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let bytes = blobs::read(&staged).await?;
        let checksum = format!("{:x}", Sha256::digest(&bytes));
        blobs::put(&destination, &bytes).await?;
        Ok::<_, std::io::Error>((bytes.len() as i64, checksum))
    })
    .await
    .map_err(|_| Failure::Unavailable("Media storage is unavailable"))?
    .map_err(|_| Failure::Unavailable("Media storage is unavailable"))?;
    let mut tx = pool.begin().await?;
    validate_document_target(&mut tx, vendor, &input).await?;
    finish_attachment(
        ctx,
        &mut tx,
        &staged,
        original.id,
        &destination,
        "vendor-documents",
        id,
    )
    .await?;
    let now = timestamp(&mut tx).await?;
    let sql = format!(
        "INSERT INTO vendor_documents (id,vendor_id,purchase_order_id,goods_receipt_id,document_type,original_filename,
           mime_type,object_storage_key,file_size,checksum,document_date,reference_number,total_amount_cents,currency,
           uploaded_by,uploaded_at,retention_until,notes,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$16,$16) RETURNING {DOCUMENT_VIEW}"
    );
    let view: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(vendor)
        .bind(input.purchase_order_id)
        .bind(input.goods_receipt_id)
        .bind(kind)
        .bind(&filename)
        .bind(blobs::content_type_of(&staged))
        .bind(&destination)
        .bind(size)
        .bind(checksum)
        .bind(input.document_date.map(|date| date.0))
        .bind(input.reference_number)
        .bind(input.total_amount_cents)
        .bind(currency.map(str::to_ascii_uppercase))
        .bind(ctx.actor_id())
        .bind(now)
        .bind(input.retention_until.map(|date| date.0))
        .bind(input.notes)
        .fetch_one(&mut *tx)
        .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "vendor_document",
            aggregate_id: id,
            event_type: "vendor_document.attached",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"vendorId":vendor.to_string(),"documentType":kind}),
            occurred_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(view)
}

/// Deletes staged uploads older than the configured age (`media` worker job).
/// Deletes uploads never attached to a resource within `max_age` (`MEDIA_STAGED_MAX_AGE`).
pub(crate) async fn purge_staged(
    pool: &PgPool,
    max_age: std::time::Duration,
) -> Result<(), Failure> {
    let max_age = i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX);
    let claims: Vec<(String, Uuid)> = sqlx::query_as(
        "UPDATE inventory_media_objects SET purge_lease=gen_random_uuid(),
           purge_lease_until=(extract(epoch FROM now())*1000)::bigint+300000
         WHERE id IN (SELECT id FROM inventory_media_objects WHERE resource_type IS NULL
           AND created_at<(extract(epoch FROM now())*1000)::bigint-$1::bigint
           AND (purge_lease_until IS NULL OR purge_lease_until<(extract(epoch FROM now())*1000)::bigint)
           ORDER BY created_at,id LIMIT 500 FOR UPDATE SKIP LOCKED) RETURNING object_key,purge_lease",
    )
    .bind(max_age)
    .fetch_all(pool)
    .await?;
    stream::iter(claims.into_iter().map(Ok::<_, Failure>))
        .try_for_each_concurrent(16, |(key, lease)| async move {
        if delete_blob(&key).await {
            sqlx::query(
                "DELETE FROM inventory_media_objects WHERE object_key=$1 AND resource_type IS NULL AND purge_lease=$2",
            )
            .bind(&key)
            .bind(lease)
            .execute(pool)
            .await?;
        }
            Ok(())
        })
        .await?;
    Ok(())
}

/// Deletes a stored object that no record refers to any more; a failure leaves it for the media cleanup.
async fn forget(key: &str) {
    if let Err(error) = blobs::delete(key).await {
        tracing::warn!(key, %error, "Deleting an unreferenced media object failed");
    }
}

/// Cleanup claims outlive a bounded deletion attempt. A failure leaves the claim for retry.
async fn delete_blob(key: &str) -> bool {
    match tokio::time::timeout(std::time::Duration::from_secs(5), blobs::delete(key)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::warn!(%error, "Media cleanup failed");
            false
        }
        Err(_) => {
            tracing::warn!("Media cleanup timed out");
            false
        }
    }
}
